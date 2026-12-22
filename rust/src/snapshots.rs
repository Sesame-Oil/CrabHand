//! Turn-level file checkpoints using a private Git store. Rehearse restoration away from the
//! user's Git index so a conflicting path does not leave a partially applied restore plan.

use crate::session::{self, Session};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};
use uuid::Uuid;

const MAX_FILE: u64 = 1024 * 1024;
const EXCLUDES: &str = "node_modules/\n.venv/\nvenv/\n__pycache__/\n*.pyc\n.mypy_cache/\n.pytest_cache/\n\
    .ruff_cache/\n.tox/\n.DS_Store\n";
const ATTRIBUTES: &str = "* -text -filter -eol -crlf -ident -working-tree-encoding !diff\n";

#[derive(Clone, Deserialize, Serialize)]
struct Boundary {
    tree: String,
    skipped: BTreeSet<String>,
}

#[derive(Deserialize, Serialize)]
struct RestoreBackup {
    files: Entry,
    previous_index: Vec<Entry>,
    retained_index: String,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Entry {
    pub id: String,
    pub time: f64,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<usize>,
    before: Boundary,
    after: Boundary,
    #[serde(default)]
    restored: BTreeSet<String>,
}

struct Store {
    cwd: PathBuf,
    git_dir: PathBuf,
    storage_in_project: Option<PathBuf>,
    _lock: File,
}

impl Drop for Store {
    fn drop(&mut self) {
        // A concurrently spawning Git child can briefly inherit the lock descriptor before exec.
        let _ = fs2::FileExt::unlock(&self._lock);
    }
}

pub fn store_key(cwd: &Path) -> String {
    let key = Sha256::digest(cwd.as_os_str().as_encoded_bytes());
    key[..16].iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Concurrent turns stay runnable, but a whole-folder checkpoint cannot attribute their edits.
pub(crate) struct TurnLease {
    active: File,
    parent: PathBuf,
    stamp: Vec<u8>,
    isolated: bool,
}

impl TurnLease {
    pub(crate) fn start(session: &Session) -> Result<Self> {
        Self::start_at(session.home(), &session.info.cwd)
    }

    pub(crate) fn start_at(home: &Path, cwd: &Path) -> Result<Self> {
        let cwd = cwd.canonicalize()?;
        let parent = home.join("rust-snapshots").join(store_key(&cwd));
        session::private_dir(&parent)?;
        let gate = session::private_file(&parent.join("turn-start.lock"), false)?;
        fs2::FileExt::lock_exclusive(&gate)?;
        let active = session::private_file(&parent.join("active-turns.lock"), false)?;
        let isolated = match fs2::FileExt::try_lock_exclusive(&active) {
            Ok(()) => {
                fs2::FileExt::unlock(&active)?;
                true
            }
            Err(e) if e.raw_os_error() == fs2::lock_contended_error().raw_os_error() => false,
            Err(e) => return Err(e.into()),
        };
        fs2::FileExt::try_lock_shared(&active)?;
        if !isolated {
            session::write_atomic(&parent.join("overlap"), Uuid::new_v4().as_bytes())?;
        }
        let stamp = Self::stamp(&parent)?;
        // Do not leave a gate lock alive in a concurrently spawning Git child.
        fs2::FileExt::unlock(&gate)?;
        Ok(Self {
            active,
            parent,
            stamp,
            isolated,
        })
    }

    fn stamp(parent: &Path) -> Result<Vec<u8>> {
        match fs::read(parent.join("overlap")) {
            Ok(stamp) => Ok(stamp),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn reliable(&self) -> Result<()> {
        ensure!(
            self.isolated && self.stamp == Self::stamp(&self.parent)?,
            "no file checkpoint: another turn overlapped in this workspace"
        );
        Ok(())
    }
}

impl Drop for TurnLease {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.active);
    }
}

fn git_path(cwd: &Path, filename: &Path) -> Result<PathBuf> {
    ensure!(
        filename
            .components()
            .all(|c| matches!(c, Component::Normal(_))),
        "unsafe snapshot path"
    );
    Ok(cwd.join(filename))
}

#[cfg(windows)]
fn git_argument_path(path: &Path) -> std::borrow::Cow<'_, Path> {
    use std::path::Prefix;

    // Git for Windows can initialize a verbatim path but reject it on the next command.
    let mut parts = path.components();
    let mut root = match parts.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::VerbatimDisk(drive) => OsString::from(format!("{}:\\", char::from(drive))),
            Prefix::VerbatimUNC(server, share) => {
                let mut root = OsString::from(r"\\");
                root.push(server);
                root.push("\\");
                root.push(share);
                root.push("\\");
                root
            }
            _ => return path.into(),
        },
        _ => return path.into(),
    };
    parts.next();
    root.push(parts.as_path());
    PathBuf::from(root).into()
}

impl Store {
    fn open(session: &Session) -> Result<Self> {
        let cwd = session.info.cwd.canonicalize()?;
        let home = session
            .dir
            .parent()
            .and_then(Path::parent)
            .context("session has no Freehand home")?
            .canonicalize()?;
        let user = env::var_os("HOME")
            .or_else(|| env::var_os("USERPROFILE"))
            .and_then(|home| PathBuf::from(home).canonicalize().ok());
        ensure!(
            cwd.parent().is_some() && user.as_ref().is_none_or(|user| !user.starts_with(&cwd)),
            "snapshots are disabled for a home or root directory"
        );
        ensure!(
            !cwd.starts_with(&home) || session::managed_workspace(&home, &cwd),
            "snapshots are disabled inside the Freehand data directory"
        );
        let storage_in_project = home.strip_prefix(&cwd).ok().map(Path::to_owned);
        let parent = home.join("rust-snapshots").join(store_key(&cwd));
        session::private_dir(&parent)?;
        let lock = session::private_file(&parent.join("snapshot.lock"), false)?;
        fs2::FileExt::try_lock_exclusive(&lock)
            .context("another snapshot-enabled session is active in this folder")?;
        let marker = parent.join("workspace.json");
        if !marker.is_file() {
            session::write_json(&marker, &cwd)?;
        }
        let git_dir = parent.join("git");
        Ok(Self {
            cwd,
            git_dir,
            storage_in_project,
            _lock: lock,
        })
    }

    async fn git(&self, args: &[&str], input: Option<&[u8]>) -> Result<Output> {
        let (directory, workspace) = (&self.git_dir, &self.cwd);
        #[cfg(windows)]
        let (directory, workspace) = (git_argument_path(directory), git_argument_path(workspace));
        let mut git_dir = OsString::from("--git-dir=");
        git_dir.push(directory.as_os_str());
        let mut work_tree = OsString::from("--work-tree=");
        work_tree.push(workspace.as_os_str());
        let mut command = Command::new("git");
        command
            .current_dir(&self.cwd)
            .args([&git_dir, &work_tree])
            .args([
                "--literal-pathspecs",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.autocrlf=false",
                "-c",
                "core.quotePath=false",
                "-c",
                "core.filemode=true",
            ])
            .args(args)
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        for (key, _) in env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("GIT_")) {
            command.env_remove(key);
        }
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", directory.join("no-global-config"));
        let mut child = command.spawn().context("start Git snapshot command")?;
        let mut stdin = child.stdin.take();
        let result = timeout(Duration::from_secs(30), async {
            let output = child.wait_with_output();
            let write = async move {
                if let (Some(stdin), Some(data)) = (&mut stdin, input) {
                    stdin.write_all(data).await?;
                }
                Ok::<_, std::io::Error>(())
            };
            let (output, write) = tokio::join!(output, write);
            let output = output?;
            if output.status.success() {
                write?;
            }
            Ok::<_, std::io::Error>(output)
        })
        .await
        .context("Git snapshot command took more than 30 seconds")??;
        Ok(result)
    }

    async fn checked(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>> {
        let out = self.git(args, input).await?;
        if !out.status.success() {
            let error = String::from_utf8_lossy(&out.stderr);
            let message: String = error.trim().chars().take(500).collect();
            bail!("Git snapshot command failed: {message}");
        }
        Ok(out.stdout)
    }

    async fn initialize(&self) -> Result<()> {
        if !self.git_dir.join("HEAD").is_file() {
            self.checked(&["init", "--quiet", "--template="], None)
                .await?;
        }
        let info = self.git_dir.join("info");
        session::private_dir(&info)?;
        session::write_atomic(&info.join("exclude"), EXCLUDES.as_bytes())?;
        session::write_atomic(&info.join("attributes"), ATTRIBUTES.as_bytes())?;
        // The private index can only be used under this store's lock.
        match fs::remove_file(self.git_dir.join("index.lock")) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    async fn capture(&self) -> Result<Boundary> {
        self.checked(&["read-tree", "--empty"], None).await?;
        let all = self
            .checked(&["ls-files", "--others", "--exclude-standard", "-z"], None)
            .await?;
        let mut paths = Vec::new();
        let mut skipped = BTreeSet::new();
        for raw in all.split(|b| *b == 0).filter(|path| !path.is_empty()) {
            let path = std::str::from_utf8(raw).context("snapshots require UTF-8 file names")?;
            let relative = Path::new(path);
            let target = git_path(&self.cwd, relative)?;
            if self
                .storage_in_project
                .as_ref()
                .is_some_and(|root| relative.starts_with(root))
            {
                continue;
            }
            let meta = match target.symlink_metadata() {
                Ok(meta) => meta,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            if (meta.is_file() && meta.len() <= MAX_FILE) || meta.is_symlink() {
                paths.extend(raw);
                paths.push(0);
            } else {
                skipped.insert(path.trim_end_matches('/').to_owned());
            }
        }
        if !paths.is_empty() {
            // ls-files already resolved ignores and enumerated exact paths. Treating them as
            // pathspecs makes git add match each file against the entire list again.
            self.checked(&["update-index", "--add", "-z", "--stdin"], Some(&paths))
                .await?;
        }
        let tree = String::from_utf8(self.checked(&["write-tree"], None).await?)?
            .trim_end()
            .to_owned();
        ensure!(oid(&tree), "Git returned an invalid snapshot tree ID");
        self.checked(
            &["update-ref", &format!("refs/freehand/{tree}"), &tree],
            None,
        )
        .await?;
        Ok(Boundary { tree, skipped })
    }

    async fn changed(&self, before: &str, after: &str) -> Result<Vec<String>> {
        ensure!(oid(before) && oid(after), "invalid snapshot tree ID");
        let names = self
            .checked(
                &[
                    "diff",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--name-only",
                    "-z",
                    before,
                    after,
                ],
                None,
            )
            .await?;
        names
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| Ok(std::str::from_utf8(p)?.to_owned()))
            .collect()
    }

    async fn selected(&self, entry: &Entry, only: &[String]) -> Result<Vec<String>> {
        let mut paths = self.changed(&entry.before.tree, &entry.after.tree).await?;
        paths.retain(|path| {
            let relative = Path::new(path);
            (only.is_empty() || only.iter().any(|p| p == path))
                && !entry.restored.contains(path)
                && !entry
                    .before
                    .skipped
                    .iter()
                    .chain(&entry.after.skipped)
                    .any(|p| relative.starts_with(p))
        });
        Ok(paths)
    }

    async fn patch(&self, before: &str, after: &str, paths: &[String]) -> Result<Vec<u8>> {
        let mut patch = Vec::new();
        for chunk in paths.chunks(100) {
            let mut args = vec![
                "diff",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--binary",
                "--full-index",
                before,
                after,
                "--",
            ];
            args.extend(chunk.iter().map(String::as_str));
            patch.extend(self.checked(&args, None).await?);
        }
        Ok(patch)
    }

    async fn force_paths(&self, before: &str, paths: &[String]) -> Result<()> {
        let mut changes = Vec::new();
        for path in paths {
            let entry = self
                .checked(&["ls-tree", "-r", "-z", before, "--", path], None)
                .await?;
            let row = entry
                .split(|b| *b == 0)
                .find(|row| row.splitn(2, |b| *b == b'\t').nth(1) == Some(path.as_bytes()));
            if let Some(row) = row {
                changes.extend(row);
            } else {
                changes.extend(format!("0 {}\t{path}", "0".repeat(before.len())).as_bytes());
            }
            changes.push(0);
        }
        self.checked(&["update-index", "-z", "--index-info"], Some(&changes))
            .await?;
        Ok(())
    }

    fn check_paths(&self, paths: &[String]) -> Result<()> {
        for path in paths {
            let relative = Path::new(path);
            for path in relative.ancestors().filter(|p| !p.as_os_str().is_empty()) {
                let target = git_path(&self.cwd, path)?;
                if target.is_symlink() {
                    ensure!(
                        path == relative,
                        "snapshot path is below a symbolic link: {}",
                        path.display()
                    );
                    break;
                }
                match target.join(OsStr::new(".git")).symlink_metadata() {
                    Ok(_) => bail!("snapshot path is in a nested Git repository"),
                    Err(e)
                        if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(())
    }
}

fn oid(tree: &str) -> bool {
    matches!(tree.len(), 40 | 64) && tree.bytes().all(|b| b.is_ascii_hexdigit())
}

pub struct Pending {
    store: Store,
    time: f64,
    label: String,
    turn: Option<usize>,
    before: Boundary,
}

impl Pending {
    pub async fn start(session: &Session, label: &str) -> Result<Self> {
        Self::prepare(session, label)?.await
    }

    pub(crate) fn prepare(
        session: &Session,
        label: &str,
    ) -> Result<impl Future<Output = Result<Self>> + use<>> {
        let store = Store::open(session)?;
        let time = session::now();
        let turn = session
            .history_items()?
            .iter()
            .filter(|item| crate::context::user_start(item))
            .count()
            .checked_sub(1);
        let label = label.chars().take(100).collect();
        Ok(async move {
            store.initialize().await?;
            let before = store.capture().await?;
            Ok(Self {
                store,
                time,
                label,
                turn,
                before,
            })
        })
    }

    pub async fn finish(self, session: &Session) -> Result<Option<String>> {
        self.finish_turn(session, None).await
    }

    pub(crate) async fn finish_turn(
        self,
        session: &Session,
        lease: Option<&TurnLease>,
    ) -> Result<Option<String>> {
        let after = self.store.capture().await?;
        if self.before.tree == after.tree {
            return Ok(None);
        }
        if let Some(lease) = lease {
            lease.reliable()?;
        }
        let mut entries = list(session)?;
        let id = Uuid::new_v4().simple().to_string();
        entries.push(Entry {
            id: id.clone(),
            time: self.time,
            label: self.label,
            turn: self.turn,
            before: self.before,
            after,
            restored: BTreeSet::new(),
        });
        session::write_json(&index(session), &entries)?;
        Ok(Some(id))
    }
}

fn index(session: &Session) -> PathBuf {
    session.dir.join("snapshots.json")
}

fn backup_path(session: &Session) -> PathBuf {
    session.dir.join("files-before-rewind.json")
}

pub fn can_put_back(session: &Session) -> bool {
    backup_path(session).is_file()
}

pub fn list(session: &Session) -> Result<Vec<Entry>> {
    match fs::read(index(session)) {
        Ok(data) => serde_json::from_slice(&data).context("read Rust snapshots"),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn copy_index(
    source: &Session,
    destination: &Session,
    through: Option<usize>,
) -> Result<()> {
    // Forks share the same workspace and immutable snapshot trees, but not restore bookkeeping.
    let mut entries = list(source)?;
    if let Some(turn) = through {
        entries.retain(|entry| entry.turn.is_some_and(|at| at <= turn));
    }
    if !entries.is_empty() {
        session::write_json(&index(destination), &entries)?;
    }
    Ok(())
}

pub async fn diff(session: &Session, id: Option<&str>) -> Result<String> {
    let entries = list(session)?;
    let entry = if let Some(id) = id {
        entries.iter().find(|entry| entry.id == id)
    } else {
        entries.last()
    }
    .context("no matching turn snapshot")?;
    let store = Store::open(session)?;
    let paths = store.selected(entry, &[]).await?;
    Ok(String::from_utf8_lossy(
        &store
            .patch(&entry.before.tree, &entry.after.tree, &paths)
            .await?,
    )
    .into_owned())
}

/// Compare the current working tree to a saved turn without modifying the project's index.
pub async fn working_diff(session: &Session, all: bool, path: &Path) -> Result<String> {
    let entries = list(session)?;
    let entry = if all { entries.first() } else { entries.last() }
        .context("Nothing to compare with yet: the files are recorded when you send a message")?;
    let path = if path.is_absolute() {
        path.strip_prefix(&session.info.cwd)
            .context("choose a path inside this workspace")?
    } else {
        path
    };
    ensure!(
        path.components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
        "choose a path inside this workspace"
    );
    let filter: PathBuf = path
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .collect();
    let store = Store::open(session)?;
    let current = store.capture().await?;
    let mut paths = store.changed(&entry.before.tree, &current.tree).await?;
    paths.retain(|path| {
        let relative = Path::new(path);
        relative.starts_with(&filter)
            && !entry
                .before
                .skipped
                .iter()
                .chain(&current.skipped)
                .any(|skipped| relative.starts_with(skipped))
    });
    let patch = store
        .patch(&entry.before.tree, &current.tree, &paths)
        .await?;
    let which = if all && entries.len() > 1 {
        "your first message"
    } else {
        "your last message"
    };
    let scope = if filter.as_os_str().is_empty() {
        String::new()
    } else {
        format!(" in {}", filter.display())
    };
    if patch.is_empty() {
        return Ok(format!("No file changes since {which}{scope}."));
    }
    Ok(format!(
        "File changes since {which}{scope}:\n{}",
        String::from_utf8_lossy(&patch)
    ))
}

pub async fn changed_paths(session: &Session, id: &str) -> Result<Vec<String>> {
    let entries = list(session)?;
    let at = entries
        .iter()
        .position(|entry| entry.id == id)
        .context("no matching turn snapshot")?;
    let store = Store::open(session)?;
    let mut paths = BTreeSet::new();
    for entry in &entries[at..] {
        paths.extend(store.selected(entry, &[]).await?);
    }
    Ok(paths.into_iter().collect())
}

async fn reverse_patch(store: &Store, patch: &[u8]) -> Result<bool> {
    let reverse = ["apply", "--cached", "--reverse", "--whitespace=nowarn"];
    if store.git(&reverse, Some(patch)).await?.status.success() {
        return Ok(true);
    }
    Ok(store
        .git(&[&reverse[..], &["--3way"]].concat(), Some(patch))
        .await?
        .status
        .success())
}

#[derive(Serialize)]
pub struct PathPreview {
    pub path: String,
    pub conflict: bool,
    keeps_edits: bool,
    pub blocked: bool,
}

pub async fn preview_restore(session: &Session, id: &str) -> Result<Vec<PathPreview>> {
    let store = Store::open(session)?;
    let entries = list(session)?;
    let at = entries
        .iter()
        .position(|entry| entry.id == id)
        .context("no matching turn snapshot")?;
    store.initialize().await?;
    let current = store.capture().await?;
    let by_turn = {
        let mut by_turn = Vec::new();
        for entry in entries[at..].iter().rev() {
            by_turn.push((
                entry,
                store
                    .selected(entry, &[])
                    .await?
                    .into_iter()
                    .collect::<BTreeSet<_>>(),
            ));
        }
        by_turn
    };
    let paths: BTreeSet<_> = by_turn.iter().flat_map(|(_, paths)| paths.iter()).collect();
    let mut result = Vec::new();
    for path in paths {
        let blocked = store.check_paths(std::slice::from_ref(path)).is_err()
            || current
                .skipped
                .iter()
                .any(|skip| Path::new(path).starts_with(skip));
        let selected = std::slice::from_ref(path);
        let mut conflict = false;
        let mut keeps_edits = false;
        if !blocked {
            store.checked(&["read-tree", &current.tree], None).await?;
            for (entry, _) in by_turn.iter().filter(|(_, paths)| paths.contains(path)) {
                let simulated = String::from_utf8(store.checked(&["write-tree"], None).await?)?;
                keeps_edits |= !store
                    .patch(&entry.after.tree, simulated.trim(), selected)
                    .await?
                    .is_empty();
                let patch = store
                    .patch(&entry.before.tree, &entry.after.tree, selected)
                    .await?;
                if !reverse_patch(&store, &patch).await? {
                    conflict = true;
                    break;
                }
            }
        }
        result.push(PathPreview {
            path: path.clone(),
            conflict,
            keeps_edits: keeps_edits && !conflict,
            blocked,
        });
    }
    Ok(result)
}

pub async fn undo(session: &Session) -> Result<String> {
    restore(session, None, &[], false).await
}

pub async fn restore(
    session: &Session,
    id: Option<&str>,
    only: &[String],
    force: bool,
) -> Result<String> {
    restore_selected(session, id, only, force, &[]).await
}

pub async fn restore_selected(
    session: &Session,
    id: Option<&str>,
    only: &[String],
    force: bool,
    force_paths: &[String],
) -> Result<String> {
    ensure!(
        force_paths.iter().all(|p| only.contains(p)),
        "forced paths must also be selected"
    );
    let force_any = force || !force_paths.is_empty();
    let store = Store::open(session)?;
    let mut entries = list(session)?;
    let at = match id {
        Some(id) => entries.iter().position(|entry| entry.id == id),
        None => entries.len().checked_sub(1),
    }
    .context("no matching turn snapshot")?;
    let id = entries[at].id.clone();
    let previous_index = fs::read(index(session))?;
    store.initialize().await?;
    // Base the reverse patches on the current workspace so unrelated later edits can survive.
    let current = store.capture().await?;
    let mut changed = false;
    // Undo newest changes first in the private index, then apply a single checked patch to the workspace.
    for entry in entries[at..].iter_mut().rev() {
        let paths = store.selected(entry, only).await?;
        if paths.is_empty() {
            continue;
        }
        store.check_paths(&paths)?;
        ensure!(
            !paths.iter().any(|p| current
                .skipped
                .iter()
                .any(|skip| Path::new(p).starts_with(skip))),
            "a selected path now contains an excluded file or repository"
        );
        let (overwrite, preserve): (Vec<_>, Vec<_>) = paths
            .iter()
            .cloned()
            .partition(|p| force || force_paths.contains(p));
        if !preserve.is_empty() {
            let patch = store
                .patch(&entry.before.tree, &entry.after.tree, &preserve)
                .await?;
            ensure!(
                reverse_patch(&store, &patch).await?,
                "a turn's patch overlaps current edits; no files were changed"
            );
        }
        if !overwrite.is_empty() {
            store.force_paths(&entry.before.tree, &overwrite).await?;
        }
        entry.restored.extend(paths);
        changed = true;
    }
    ensure!(
        only.is_empty() || changed,
        "no selected file changes to restore"
    );
    let target = String::from_utf8(store.checked(&["write-tree"], None).await?)?
        .trim_end()
        .to_owned();
    let paths = store.changed(&current.tree, &target).await?;
    store.check_paths(&paths)?;
    let patch = store.patch(&current.tree, &target, &paths).await?;
    let mut recovery = None;
    if !patch.is_empty() {
        let check = store
            .git(&["apply", "--check", "--whitespace=nowarn"], Some(&patch))
            .await?;
        ensure!(
            check.status.success(),
            "files changed during restore; no files were changed by Freehand"
        );
        store
            .checked(
                &["update-ref", &format!("refs/freehand/{target}"), &target],
                None,
            )
            .await?;
        let entry = Entry {
            id: Uuid::new_v4().simple().to_string(),
            time: session::now(),
            label: "Put files back before restore".into(),
            turn: None,
            before: current,
            after: Boundary {
                tree: target,
                skipped: BTreeSet::new(),
            },
            restored: BTreeSet::new(),
        };
        // Keep the old index if Git fails, but retain the tree IDs of the attempted restore.
        session::write_json(&session.dir.join("force-recovery.json"), &entry)?;
        recovery = Some(entry);
        store
            .checked(&["apply", "--whitespace=nowarn"], Some(&patch))
            .await?;
    }
    if only.is_empty() {
        entries.truncate(at);
    }
    if let Some(files) = &recovery
        && force_any
    {
        entries.push(files.clone());
    }
    // Hash exactly what we persist. Parsing and reserializing a fractional timestamp
    // can change its last digit even when no checkpoint has been recorded.
    let retained = serde_json::to_vec_pretty(&entries)?;
    if let Some(files) = recovery {
        session::write_json(
            &backup_path(session),
            &RestoreBackup {
                files,
                previous_index: serde_json::from_slice(&previous_index)?,
                retained_index: format!("bytes:{:x}", Sha256::digest(&retained)),
            },
        )?;
    }
    session::write_atomic(&index(session), &retained)?;
    let _ = fs::remove_file(session.dir.join("force-recovery.json"));
    Ok(id)
}

pub async fn put_back(session: &Session) -> Result<()> {
    let store = Store::open(session)?;
    let backup: RestoreBackup =
        serde_json::from_slice(&fs::read(backup_path(session))?).context("read file recovery")?;
    let signature = if backup.retained_index.starts_with("bytes:") {
        format!("bytes:{:x}", Sha256::digest(fs::read(index(session))?))
    } else {
        // Recovery records from earlier versions hashed compact JSON instead.
        format!("{:x}", Sha256::digest(serde_json::to_vec(&list(session)?)?))
    };
    ensure!(
        signature == backup.retained_index,
        "new snapshots were recorded after the rewind"
    );
    let files = backup.files;
    let paths = store.changed(&files.after.tree, &files.before.tree).await?;
    store.check_paths(&paths)?;
    let patch = store
        .patch(&files.after.tree, &files.before.tree, &paths)
        .await?;
    let check = store
        .git(&["apply", "--check", "--whitespace=nowarn"], Some(&patch))
        .await?;
    ensure!(
        check.status.success(),
        "new edits overlap the files being put back"
    );
    store
        .checked(&["apply", "--whitespace=nowarn"], Some(&patch))
        .await?;
    session::write_json(&index(session), &backup.previous_index)?;
    fs::remove_file(backup_path(session))?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::{Config, Settings};

    #[tokio::test]
    async fn overlapping_turns_cannot_record_each_others_file_changes() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("project");
        fs::create_dir(&cwd).unwrap();
        let config = Config::new(Settings::default(), Settings::default(), false).unwrap();
        let session = Session::create(&temp.path().join("home"), cwd.clone(), config).unwrap();
        let first = TurnLease::start(&session).unwrap();
        let pending = Pending::start(&session, "first").await.unwrap();
        let overlapping = TurnLease::start(&session).unwrap();
        assert!(overlapping.reliable().is_err());
        fs::write(cwd.join("edited"), "ambiguous edits").unwrap();
        drop(overlapping);
        assert!(
            pending
                .finish_turn(&session, Some(&first))
                .await
                .unwrap_err()
                .to_string()
                .contains("overlapped")
        );
        assert!(list(&session).unwrap().is_empty());
        drop(first);
        let next = TurnLease::start(&session).unwrap();
        next.reliable().unwrap();
        let pending = Pending::start(&session, "next").await.unwrap();
        fs::write(cwd.join("edited"), "attributable edit").unwrap();
        assert!(
            pending
                .finish_turn(&session, Some(&next))
                .await
                .unwrap()
                .is_some()
        );
    }
}
