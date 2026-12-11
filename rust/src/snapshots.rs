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

#[derive(Deserialize, Serialize)]
struct Boundary {
    tree: String,
    skipped: BTreeSet<String>,
}

#[derive(Deserialize, Serialize)]
pub struct Entry {
    pub id: String,
    pub time: f64,
    pub label: String,
    before: Boundary,
    after: Boundary,
}

struct Store {
    cwd: PathBuf,
    git_dir: PathBuf,
    storage_in_project: Option<PathBuf>,
    _lock: File,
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
            !cwd.starts_with(&home),
            "snapshots are disabled inside the Freehand data directory"
        );
        let storage_in_project = home.strip_prefix(&cwd).ok().map(Path::to_owned);
        let key = Sha256::digest(cwd.as_os_str().as_encoded_bytes());
        let key: String = key[..16].iter().map(|byte| format!("{byte:02x}")).collect();
        let parent = home.join("rust-snapshots").join(key);
        session::private_dir(&parent)?;
        let lock = session::private_file(&parent.join("snapshot.lock"), false)?;
        fs2::FileExt::try_lock_exclusive(&lock)
            .context("another snapshot-enabled session is active in this folder")?;
        let git_dir = parent.join("git");
        Ok(Self {
            cwd,
            git_dir,
            storage_in_project,
            _lock: lock,
        })
    }

    async fn git(&self, args: &[&str], input: Option<&[u8]>) -> Result<Output> {
        let mut git_dir = OsString::from("--git-dir=");
        git_dir.push(&self.git_dir);
        let mut work_tree = OsString::from("--work-tree=");
        work_tree.push(&self.cwd);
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
            .env("GIT_CONFIG_GLOBAL", self.git_dir.join("no-global-config"));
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
            self.checked(
                &[
                    "add",
                    "--force",
                    "--pathspec-from-file=-",
                    "--pathspec-file-nul",
                ],
                Some(&paths),
            )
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

    async fn patch(&self, entry: &Entry) -> Result<Vec<u8>> {
        let before = &entry.before.tree;
        let after = &entry.after.tree;
        ensure!(oid(before) && oid(after), "invalid snapshot tree ID");
        let args = ["diff", "--no-renames", "--no-ext-diff", "--no-textconv"];
        let names = self
            .checked(
                &[&args[..], &["--name-only", "-z", before, after]].concat(),
                None,
            )
            .await?;
        let mut paths = Vec::new();
        for raw in names.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            let path = std::str::from_utf8(raw)?;
            let relative = Path::new(path);
            if entry
                .before
                .skipped
                .iter()
                .chain(&entry.after.skipped)
                .any(|p| relative.starts_with(p))
            {
                continue;
            }
            paths.push(path);
        }
        let mut patch = Vec::new();
        for chunk in paths.chunks(100) {
            let changed = self
                .checked(
                    &[
                        &args[..],
                        &["--binary", "--full-index", before, after, "--"],
                        chunk,
                    ]
                    .concat(),
                    None,
                )
                .await?;
            patch.extend(changed);
        }
        Ok(patch)
    }
}

fn oid(tree: &str) -> bool {
    matches!(tree.len(), 40 | 64) && tree.bytes().all(|b| b.is_ascii_hexdigit())
}

pub struct Pending {
    store: Store,
    time: f64,
    label: String,
    before: Boundary,
}

impl Pending {
    pub async fn start(session: &Session, label: &str) -> Result<Self> {
        let store = Store::open(session)?;
        let time = session::now();
        store.initialize().await?;
        let before = store.capture().await?;
        Ok(Self {
            store,
            time,
            label: label.chars().take(100).collect(),
            before,
        })
    }

    pub async fn finish(self, session: &Session) -> Result<Option<String>> {
        let after = self.store.capture().await?;
        if self.before.tree == after.tree {
            return Ok(None);
        }
        let mut entries = list(session)?;
        let id = Uuid::new_v4().simple().to_string();
        entries.push(Entry {
            id: id.clone(),
            time: self.time,
            label: self.label,
            before: self.before,
            after,
        });
        session::write_json(&index(session), &entries)?;
        Ok(Some(id))
    }
}

fn index(session: &Session) -> PathBuf {
    session.dir.join("snapshots.json")
}

pub fn list(session: &Session) -> Result<Vec<Entry>> {
    match fs::read(index(session)) {
        Ok(data) => serde_json::from_slice(&data).context("read Rust snapshots"),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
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
    Ok(String::from_utf8_lossy(&store.patch(entry).await?).into_owned())
}

pub async fn undo(session: &Session) -> Result<String> {
    let mut entries = list(session)?;
    let entry = entries.pop().context("no turn snapshot to undo")?;
    let store = Store::open(session)?;
    let patch = store.patch(&entry).await?;
    if !patch.is_empty() {
        let summary = store
            .checked(&["apply", "--reverse", "--numstat", "-z"], Some(&patch))
            .await?;
        for row in summary.split(|b| *b == 0).filter(|row| !row.is_empty()) {
            let path = std::str::from_utf8(
                row.splitn(3, |b| *b == b'\t')
                    .nth(2)
                    .context("invalid patch path")?,
            )?;
            let relative = Path::new(path);
            for path in relative.ancestors().filter(|p| !p.as_os_str().is_empty()) {
                let target = git_path(&store.cwd, path)?;
                if target.is_symlink() {
                    ensure!(
                        path == relative,
                        "snapshot path is below a symbolic link: {}",
                        path.display()
                    );
                    break;
                }
                ensure!(
                    !target.join(OsStr::new(".git")).exists(),
                    "snapshot path is in a nested Git repository"
                );
            }
        }
        let check = store
            .git(
                &["apply", "--reverse", "--check", "--whitespace=nowarn"],
                Some(&patch),
            )
            .await?;
        ensure!(
            check.status.success(),
            "the turn's patch overlaps current edits; no files were changed"
        );
        store
            .checked(&["apply", "--reverse", "--whitespace=nowarn"], Some(&patch))
            .await?;
    }
    session::write_json(&index(session), &entries)?;
    Ok(entry.id)
}
