//! Durable session state shared across front ends. Store provider-native transcripts and keep
//! filesystem operations for save, fork, rewind, and trash in one place.

use crate::config::{Config, Provider};
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub const ACP_MCP_ENV: &str = "FREEHAND_RS_ACP_MCP";

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .with_context(|| format!("create {}", path.display()))
}

pub fn managed_workspace(home: &Path, path: &Path) -> bool {
    [("rust-workspaces", 1), ("worktrees", 2)]
        .into_iter()
        .any(|(directory, depth)| {
            path.strip_prefix(home.join(directory))
                .is_ok_and(|relative| relative.components().count() == depth)
        })
}

pub fn private_file(path: &Path, create_new: bool) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    if create_new {
        opts.create_new(true);
    } else {
        opts.create(true).truncate(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

// Replacing a sibling temporary file keeps readers from seeing a partially written session document.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_file_name(format!(".write-{}.tmp", Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = private_file(&tmp, true)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("write {}", path.display()))
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(value)?)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Info {
    pub id: String,
    pub cwd: PathBuf,
    pub created: f64,
    pub updated: f64,
    #[serde(default)]
    pub last_message: Option<f64>,
    pub status: String,
    #[serde(default)]
    pub calls: usize,
    #[serde(default)]
    pub tool_calls: usize,
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_set_by_user: bool,
    #[serde(default)]
    pub unfinished: bool,
    #[serde(default)]
    pub usage: crate::usage::Total,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) context_archives: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transcript_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    copilot_window: Option<CopilotWindow>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CopilotWindow {
    model: String,
    connection: Option<String>,
    limit: usize,
}

pub struct Session {
    pub dir: PathBuf,
    pub info: Info,
    pub config: Config,
    pub items: Vec<Value>,
    pub prompt: String,
    pub acp_mcp: Option<PathBuf>,
    pub acp_mcp_names: Vec<String>,
    pub(crate) transcript_backup: Option<Vec<Value>>,
    _lock: File,
}

#[derive(Serialize)]
struct Transcript<'a> {
    items: &'a [Value],
}

#[derive(Serialize, Deserialize)]
struct ConnectionChange {
    config: Config,
    info: Info,
    items: Vec<Value>,
    prompt: String,
}

#[derive(Serialize, Deserialize)]
struct ConversationBackup {
    items: Vec<Value>,
    info: Info,
    provider: Provider,
    retained: String,
    #[serde(default)]
    retained_archives: Option<Vec<String>>,
}

pub struct ConversationRewind {
    items: Vec<Value>,
    archives: Vec<String>,
}

impl ConnectionChange {
    fn apply(&self, dir: &Path) -> Result<()> {
        write_json(&dir.join("config.json"), &self.config)?;
        write_atomic(&dir.join("prompt.md"), self.prompt.as_bytes())?;
        write_json(
            &dir.join("transcript.json"),
            &Transcript { items: &self.items },
        )?;
        write_json(&dir.join("session.json"), &self.info)?;
        fs::remove_file(dir.join("connection-change.json"))?;
        Ok(())
    }
}

fn image_part(provider: Provider) -> &'static str {
    match provider.transcript() {
        Provider::Anthropic => "an image block",
        Provider::OpenaiChat => "an image_url part",
        _ => "an input_image part",
    }
}

fn root(home: &Path) -> PathBuf {
    home.join("rust-sessions")
}

// Windows cannot rename a directory containing an open file. Serialize opening a session
// with the short handoff from its lock file to the directory rename, not with the turn itself.
#[cfg(windows)]
fn move_guard(dir: &Path) -> Result<File> {
    let home = dir
        .parent()
        .and_then(Path::parent)
        .context("missing session home")?;
    let guard = private_file(&home.join(".session-move.lock"), false)?;
    FileExt::lock_exclusive(&guard)?;
    Ok(guard)
}

pub fn move_locked(dir: &Path, destination: &Path, lock: File) -> Result<()> {
    #[cfg(windows)]
    let _guard = move_guard(dir)?;
    #[cfg(windows)]
    drop(lock);
    fs::rename(dir, destination)?;
    #[cfg(not(windows))]
    drop(lock);
    Ok(())
}

pub fn lock(dir: &Path) -> Result<File> {
    #[cfg(windows)]
    let _guard = move_guard(dir)?;
    let file = private_file(&dir.join("session.lock"), false)?;
    FileExt::try_lock_exclusive(&file).context("another process is using this session")?;
    Ok(file)
}

pub fn list(home: &Path, cwd: Option<&Path>) -> Result<Vec<Info>> {
    list_directory(&root(home), cwd)
}

pub fn read_config(home: &Path, selected: &Info) -> Result<Config> {
    let path = root(home).join(&selected.id).join("config.json");
    let mut config: Config = serde_json::from_slice(&fs::read(path)?)?;
    config.upgrade_key();
    config.validate()?;
    Ok(config)
}

pub fn trash_list(home: &Path) -> Result<Vec<Info>> {
    list_directory(&home.join("rust-trash"), None)
}

fn list_directory(root: &Path, cwd: Option<&Path>) -> Result<Vec<Info>> {
    let mut infos = matching_directory(root, cwd, "")?;
    infos.sort_by(|a, b| b.updated.total_cmp(&a.updated));
    Ok(infos)
}

fn matching_directory(root: &Path, cwd: Option<&Path>, prefix: &str) -> Result<Vec<Info>> {
    let dirs = match fs::read_dir(root) {
        Ok(dirs) => dirs,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut infos = Vec::new();
    for entry in dirs {
        let entry = entry?;
        // Filter directory names before opening metadata. Never turn a caller's prefix into a path.
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(prefix) || !entry.file_type()?.is_dir() {
            continue;
        }
        if let Ok(bytes) = fs::read(entry.path().join("session.json")) {
            if let Ok(info) = serde_json::from_slice::<Info>(&bytes) {
                if name == info.id && cwd.is_none_or(|cwd| cwd == info.cwd) {
                    if name == prefix {
                        return Ok(vec![info]);
                    }
                    infos.push(info);
                }
            }
        }
    }
    Ok(infos)
}

#[derive(Debug)]
pub struct SessionLookupError(String);

impl std::fmt::Display for SessionLookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SessionLookupError {}

pub fn find(home: &Path, cwd: &Path, id: Option<&str>) -> Result<Info> {
    if let Some(id) = id {
        let mut matches = matching_directory(&root(home), None, id)?.into_iter();
        let first = matches
            .next()
            .ok_or_else(|| SessionLookupError(format!("no Rust session matches {id:?}")))?;
        if matches.next().is_some() {
            return Err(SessionLookupError(format!("more than one session matches {id:?}")).into());
        }
        return Ok(first);
    }
    list(home, Some(cwd))?
        .into_iter()
        .next()
        .context("no Rust sessions in this working directory yet")
}

impl Session {
    pub fn create(home: &Path, cwd: PathBuf, mut config: Config) -> Result<Self> {
        if config.context_window.is_none() {
            config.context_window = crate::models::catalog_window(home, &config);
        }
        let id = format!("{}-{}", now() as u64, Uuid::new_v4().simple());
        let dir = root(home).join(&id);
        private_dir(&dir)?;
        let lock = lock(&dir)?;
        let prompt = include_str!("../../src/freehand/prompt.md")
            .replace(
                "{transcript_path}",
                &dir.join("transcript.json").display().to_string(),
            )
            .replace("{image_part}", image_part(config.provider));
        let info = Info {
            id,
            cwd,
            created: now(),
            updated: now(),
            last_message: None,
            status: "idle".into(),
            calls: 0,
            tool_calls: 0,
            title: None,
            title_set_by_user: false,
            unfinished: false,
            usage: crate::usage::Total::default(),
            pinned: false,
            archived: false,
            context_archives: Vec::new(),
            transcript_hash: None,
            copilot_window: None,
        };
        write_json(&dir.join("config.json"), &config)?;
        write_atomic(&dir.join("prompt.md"), prompt.as_bytes())?;
        let mut session = Self {
            dir,
            info,
            config,
            items: vec![],
            prompt,
            acp_mcp: None,
            acp_mcp_names: Vec::new(),
            transcript_backup: None,
            _lock: lock,
        };
        session.save()?;
        Ok(session)
    }

    pub fn open(home: &Path, selected: Info) -> Result<Self> {
        let dir = root(home).join(&selected.id);
        let lock = lock(&dir)?;
        match fs::read(dir.join("connection-change.json")) {
            Ok(data) => {
                let change: ConnectionChange = serde_json::from_slice(&data)?;
                change.apply(&dir)?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        let raw: Value = serde_json::from_slice(&fs::read(dir.join("session.json"))?)?;
        let missing_calls = raw.get("calls").is_none();
        let missing_cost = !raw["usage"]["cost_usd"].is_number();
        let mut info: Info = serde_json::from_value(raw)?;
        let config = read_config(home, &selected)?;
        let prompt = fs::read_to_string(dir.join("prompt.md"))?;
        let items = open_items(&dir)?;
        if missing_calls {
            info.calls = recover_calls(&dir)?.max(info.usage.calls.try_into()?);
        }
        if missing_cost && (info.calls > 0 || items.iter().any(|item| item["role"] == "assistant"))
        {
            info.usage.unpriced_calls = info.usage.unpriced_calls.max(1);
        }
        let transcript_backup = if let Some(expected) = &info.transcript_hash {
            let actual = fingerprint(&items)?;
            if *expected != actual {
                fs::read(dir.join("transcript.last_good.json"))
                    .ok()
                    .and_then(|raw| serde_json::from_slice(&raw).ok())
            } else {
                None
            }
        } else {
            None
        };
        Ok(Self {
            dir,
            info,
            config,
            items,
            prompt,
            acp_mcp: None,
            acp_mcp_names: Vec::new(),
            transcript_backup,
            _lock: lock,
        })
    }

    pub(crate) fn record_copilot_window(&mut self, limit: usize) {
        self.info.copilot_window = Some(CopilotWindow {
            model: self.config.model.clone(),
            connection: self.config.connection_id.clone(),
            limit,
        });
    }

    pub fn context_window(&self) -> Option<usize> {
        // Keep the configured ceiling independent so a later SDK measurement can increase.
        let cfg = &self.config;
        if let Some(sample) = self.info.copilot_window.as_ref().filter(|sample| {
            cfg.provider == Provider::Copilot
                && cfg.model == sample.model
                && cfg.connection_id == sample.connection
                && sample.limit > 0
        }) {
            return Some(
                cfg.context_window
                    .filter(|n| *n > 0)
                    .unwrap_or(usize::MAX)
                    .min(sample.limit),
            );
        }
        cfg.context_window
    }

    pub fn save(&mut self) -> Result<()> {
        crate::image_blobs::capture(self)?;
        let previous = self.info.updated;
        self.info.updated = now();
        let transcript = Transcript { items: &self.items };
        let hash = fingerprint(transcript.items)?;
        if self.info.transcript_hash.as_ref() != Some(&hash) {
            self.info.last_message = Some(self.info.updated);
        } else {
            self.info.last_message.get_or_insert(previous);
        }
        self.info.transcript_hash = Some(hash);
        write_json(&self.dir.join("transcript.json"), &transcript)?;
        write_json(&self.dir.join("session.json"), &self.info)
    }

    pub fn save_config(&self) -> Result<()> {
        write_json(&self.dir.join("config.json"), &self.config)
    }

    /// Only explicit picker or /model choices become defaults, never startup overrides.
    pub fn switch_model(&mut self, config: Config) -> Result<()> {
        self.switch_choice(config, true, false)
    }

    pub fn switch_choice(&mut self, config: Config, model: bool, effort: bool) -> Result<()> {
        self.switch_config(config)?;
        if !model && !effort {
            return Ok(());
        }
        crate::connections::remember_choice(self.home(), &self.config, model, effort)
            .context("selection changed for this session, but could not save the default")
    }

    pub fn switch_config(&mut self, config: Config) -> Result<()> {
        config.validate()?;
        if config.provider.transcript() == self.config.provider.transcript() {
            write_json(&self.dir.join("config.json"), &config)?;
            self.config = config;
            return Ok(());
        }
        crate::image_blobs::capture(self)?;
        let items = crate::provider::convert(&self.items, self.config.provider, config.provider)?;
        let prompt = self.prompt.replace(
            image_part(self.config.provider),
            image_part(config.provider),
        );
        let mut info = self.info.clone();
        info.last_message.get_or_insert(info.updated);
        info.updated = now();
        info.transcript_hash = Some(fingerprint(&items)?);
        let change = ConnectionChange {
            config,
            info,
            items,
            prompt,
        };
        // Keep the converted state available if the process exits between file replacements.
        write_json(&self.dir.join("connection-change.json"), &change)?;
        change.apply(&self.dir)?;
        self.config = change.config;
        self.info = change.info;
        self.items = change.items;
        self.prompt = change.prompt;
        self.transcript_backup = None;
        Ok(())
    }

    pub fn user_boundary(&self, turn: usize) -> Option<usize> {
        self.items
            .iter()
            .enumerate()
            .filter(|(_, item)| crate::context::user_start(item))
            .nth(turn)
            .map(|(index, _)| index)
    }

    pub fn rewind_points(&self) -> Result<Vec<Value>> {
        let history = self.history_items()?;
        let archived = history
            .iter()
            .filter(|item| crate::context::user_start(item))
            .count()
            .saturating_sub(
                self.items
                    .iter()
                    .filter(|item| crate::context::user_start(item))
                    .count(),
            );
        Ok(history.iter().filter(|item| crate::context::user_start(item)).enumerate()
            .map(|(turn, item)| json!({"turn":turn,"archived":turn < archived,
                "text":crate::instructions::user_text(&crate::context::text(item)).chars().take(240).collect::<String>()}))
            .collect())
    }

    pub fn turn_item(&self, turn: usize) -> Result<Value> {
        let mut item = self
            .history_items()?
            .into_iter()
            .filter(crate::context::user_start)
            .nth(turn)
            .context("choose a conversation turn")?;
        crate::image_blobs::expand(&self.dir, std::slice::from_mut(&mut item));
        Ok(item)
    }

    pub fn turn_text(item: &Value) -> String {
        crate::instructions::user_text(&crate::context::text(item)).to_owned()
    }

    pub fn plan_rewind(&self, turn: usize) -> Result<ConversationRewind> {
        let (items, archives) = crate::context::rewind_prefix(self, turn)?;
        Ok(ConversationRewind { items, archives })
    }

    pub fn has_rewind_backup(&self) -> bool {
        self.dir.join("conversation-before-rewind.json").is_file()
    }

    pub fn rewind_conversation(&mut self, plan: ConversationRewind) -> Result<()> {
        let backup = ConversationBackup {
            items: self.items.clone(),
            info: self.info.clone(),
            provider: self.config.provider,
            retained: fingerprint(&plan.items)?,
            retained_archives: Some(plan.archives.clone()),
        };
        write_json(&self.dir.join("conversation-before-rewind.json"), &backup)?;
        self.items = plan.items;
        self.info.context_archives = plan.archives;
        self.info.unfinished = false;
        self.info.status = "idle".into();
        self.save()
    }

    pub fn put_conversation_back(&mut self) -> Result<()> {
        let path = self.dir.join("conversation-before-rewind.json");
        let backup: ConversationBackup =
            serde_json::from_slice(&fs::read(&path)?).context("read conversation recovery")?;
        anyhow::ensure!(
            self.config.provider.transcript() == backup.provider.transcript()
                && self.info.calls == backup.info.calls
                && backup.retained == fingerprint(&self.items)?
                && backup
                    .retained_archives
                    .as_ref()
                    .unwrap_or(&backup.info.context_archives)
                    == &self.info.context_archives,
            "the conversation changed after the rewind"
        );
        self.items = backup.items;
        self.info.context_archives = backup.info.context_archives;
        self.info.status = backup.info.status;
        self.info.unfinished = backup.info.unfinished;
        self.save()?;
        fs::remove_file(path)?;
        Ok(())
    }

    pub fn history_items(&self) -> Result<Vec<Value>> {
        crate::context::history(&self.dir, &self.info, self.items.clone())
    }

    pub fn rename(&mut self, title: &str) -> Result<()> {
        let title = title.trim();
        anyhow::ensure!(!title.is_empty(), "session title must not be empty");
        self.info.title = Some(title.chars().take(100).collect());
        self.info.title_set_by_user = true;
        self.save()
    }

    pub fn home(&self) -> &Path {
        self.dir
            .parent()
            .and_then(Path::parent)
            .expect("session path belongs to a Freehand home")
    }

    pub fn fork_at(&self, len: usize) -> Result<Self> {
        let items = self
            .items
            .get(..len)
            .context("invalid fork point")?
            .to_vec();
        self.fork_context(items, self.info.context_archives.clone(), None)
    }

    // Keep the archived prefix alongside the fork so a compacted session can still replay its earlier history.
    pub fn fork_after_turn(&self, turn: usize) -> Result<Self> {
        let count = self.rewind_points()?.len();
        anyhow::ensure!(turn < count, "choose a conversation turn");
        let next = turn + 1;
        let (items, archives) = if next == count {
            (self.items.clone(), self.info.context_archives.clone())
        } else {
            crate::context::rewind_prefix(self, next)?
        };
        self.fork_context(items, archives, Some(turn))
    }

    fn fork_context(
        &self,
        items: Vec<Value>,
        archives: Vec<String>,
        through: Option<usize>,
    ) -> Result<Self> {
        let mut copy = Self::create(self.home(), self.info.cwd.clone(), self.config.clone())?;
        let result = (|| -> Result<()> {
            copy.items = items;
            copy.info.title = self
                .info
                .title
                .as_ref()
                .map(|title| format!("{title} (branch)"));
            copy.info.title_set_by_user = copy.info.title.is_some();
            if !archives.is_empty() {
                private_dir(&copy.dir.join("context-archives"))?;
                for id in &archives {
                    let source = crate::context::archive_file(&self.dir, id)?;
                    let destination = crate::context::archive_file(&copy.dir, id)?;
                    write_atomic(&destination, &fs::read(source)?)?;
                }
                copy.info.context_archives = archives;
            }
            crate::image_blobs::copy(&self.dir, &copy)?;
            crate::snapshots::copy_index(self, &copy, through)?;
            copy.info.status = "idle".into();
            copy.save()
        })();
        if let Err(error) = result {
            let dir = copy.dir.clone();
            drop(copy);
            let _ = fs::remove_dir_all(dir);
            return Err(error);
        }
        Ok(copy)
    }

    pub fn trash(self) -> Result<()> {
        let trash = self.home().join("rust-trash");
        private_dir(&trash)?;
        write_atomic(&self.dir.join(".trashed-at"), b"")?;
        move_locked(&self.dir, &trash.join(&self.info.id), self._lock)
    }

    pub fn request_trace(&self, call: usize, body: &Value, purpose: &str) -> Result<()> {
        self.trace_body(call, body, purpose, None)
    }

    pub(crate) fn trace_body(
        &self,
        call: usize,
        body: &Value,
        purpose: &str,
        compact: Option<&Value>,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct Request<'a> {
            body: &'a Value,
            #[serde(skip_serializing_if = "Option::is_none")]
            image_refs: Option<bool>,
            call: usize,
            purpose: &'a str,
            sha256: String,
            r#type: &'static str,
        }
        self.trace(&Request {
            body: compact.unwrap_or(body),
            image_refs: compact.map(|_| true),
            call,
            purpose,
            sha256: fingerprint(body)?,
            r#type: "request",
        })
    }

    pub fn reload_items(&mut self) -> Result<()> {
        self.reload_with_counts().map(|_| ())
    }

    pub(crate) fn reload_with_counts(&mut self) -> Result<Option<(usize, usize)>> {
        let items = read_items(&self.dir)?;
        if items == self.items {
            return Ok(None);
        }
        let counts = (self.items.len(), items.len());
        self.transcript_backup
            .get_or_insert_with(|| std::mem::take(&mut self.items));
        self.items = items;
        Ok(Some(counts))
    }

    pub(crate) fn accept_items(&mut self) -> Result<()> {
        self.transcript_backup = None;
        write_json(&self.dir.join("transcript.last_good.json"), &self.items)
    }

    pub fn trace(&self, value: &impl Serialize) -> Result<()> {
        let path = self.dir.join("trace.jsonl");
        let mut file = private_file(&path, false)?;
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::End(0))?;
        let mut writer = BufWriter::new(file);
        serde_json::to_writer(&mut writer, value)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
        Ok(())
    }
}

pub fn restore_trashed(home: &Path, id: &str) -> Result<()> {
    let info = trash_list(home)?
        .into_iter()
        .find(|row| row.id == id)
        .context("no matching trashed Rust session")?;
    let former = home.join("rust-trash").join(&info.id);
    let lock = lock(&former)?;
    let target = root(home);
    private_dir(&target)?;
    anyhow::ensure!(
        !target.join(id).exists(),
        "there is already a Rust session with this ID"
    );
    move_locked(&former, &target.join(id), lock)
}

pub fn fingerprint<T: Serialize + ?Sized>(body: &T) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut writer = BufWriter::new(Sha256::new());
    serde_json::to_writer(&mut writer, body)?;
    let hash = writer.into_inner().map_err(|err| err.into_error())?;
    Ok(format!("{:x}", hash.finalize()))
}

pub fn purge_trashed(home: &Path, id: &str) -> Result<()> {
    let entry = trash_list(home)?
        .into_iter()
        .find(|row| row.id == id)
        .context("no matching Rust trash entry")?;
    let root = home.join("rust-trash");
    let source = root.join(entry.id);
    let lock = lock(&source)?;
    let deleting = root.join(format!(".purge-{}", Uuid::new_v4().simple()));
    move_locked(&source, &deleting, lock)?;
    fs::remove_dir_all(deleting)?;
    Ok(())
}

fn recover_calls(dir: &Path) -> Result<usize> {
    let mut highest = 0;
    match fs::read_dir(dir.join("outputs")) {
        Ok(entries) => {
            for entry in entries {
                let name = entry?.file_name();
                if let Some((turn, index)) = name
                    .to_string_lossy()
                    .strip_suffix(".txt")
                    .and_then(|s| s.split_once('-'))
                    && index.parse::<usize>().is_ok()
                    && let Ok(turn) = turn.parse::<usize>()
                {
                    highest = highest.max(turn);
                }
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    #[derive(Deserialize)]
    struct Record {
        call: usize,
    }
    match File::open(dir.join("trace.jsonl")) {
        Ok(file) => {
            for line in BufReader::new(file).split(b'\n') {
                if let Ok(record) = serde_json::from_slice::<Record>(&line?) {
                    highest = highest.max(record.call);
                }
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    anyhow::ensure!(highest < usize::MAX, "invalid recovered call number");
    Ok(highest)
}

fn open_items(dir: &Path) -> Result<Vec<Value>> {
    let error = match read_items(dir) {
        Ok(items) => return Ok(items),
        Err(e) => e,
    };
    let backup = fs::read(dir.join("transcript.last_good.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<Value>>(&bytes).ok())
        .filter(|items| items.iter().all(Value::is_object));
    let Some(items) = backup else {
        return Err(error);
    };
    // Preserve the broken edit before restoring the file that subsequent reloads read.
    let path = dir.join("transcript.json");
    match fs::read(&path) {
        Ok(raw) => write_atomic(
            &dir.join(format!("transcript.damaged-{}.json", Uuid::new_v4())),
            &raw,
        )?,
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    write_json(&path, &Transcript { items: &items })?;
    Ok(items)
}

pub fn read_items(dir: &Path) -> Result<Vec<Value>> {
    #[derive(Deserialize)]
    struct Transcript {
        items: Vec<Value>,
    }
    let data: Transcript = serde_json::from_slice(&fs::read(dir.join("transcript.json"))?)
        .context("invalid Rust session transcript")?;
    if !data.items.iter().all(Value::is_object) {
        bail!("transcript items must be JSON objects");
    }
    Ok(data.items)
}
