use crate::config::Config;
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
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
    pub status: String,
    pub calls: usize,
    pub title: Option<String>,
    #[serde(default)]
    pub unfinished: bool,
}

pub struct Session {
    pub dir: PathBuf,
    pub info: Info,
    pub config: Config,
    pub items: Vec<Value>,
    pub prompt: String,
    pub acp_mcp: Option<PathBuf>,
    _lock: File,
}

fn root(home: &Path) -> PathBuf {
    home.join("rust-sessions")
}

fn lock(dir: &Path) -> Result<File> {
    let file = private_file(&dir.join("session.lock"), false)?;
    FileExt::try_lock_exclusive(&file).context("another process is using this session")?;
    Ok(file)
}

pub fn list(home: &Path, cwd: Option<&Path>) -> Result<Vec<Info>> {
    let dirs = match fs::read_dir(root(home)) {
        Ok(dirs) => dirs,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut infos = Vec::new();
    for entry in dirs {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        if let Ok(bytes) = fs::read(entry.path().join("session.json")) {
            if let Ok(info) = serde_json::from_slice::<Info>(&bytes) {
                if entry.file_name().to_str() == Some(&info.id)
                    && cwd.is_none_or(|cwd| cwd == info.cwd)
                {
                    infos.push(info);
                }
            }
        }
    }
    infos.sort_by(|a, b| b.updated.total_cmp(&a.updated));
    Ok(infos)
}

pub fn find(home: &Path, cwd: &Path, id: Option<&str>) -> Result<Info> {
    let entries = list(home, if id.is_some() { None } else { Some(cwd) })?;
    if let Some(id) = id {
        if let Some(exact) = entries.iter().find(|s| s.id == id) {
            return Ok(exact.clone());
        }
        let mut matches = entries.into_iter().filter(|s| s.id.starts_with(id));
        let first = matches.next().context("no matching Rust session")?;
        if matches.next().is_some() {
            bail!("more than one session matches {id:?}");
        }
        return Ok(first);
    }
    entries
        .into_iter()
        .next()
        .context("no Rust sessions in this working directory yet")
}

impl Session {
    pub fn create(home: &Path, cwd: PathBuf, config: Config) -> Result<Self> {
        let id = format!("{}-{}", now() as u64, Uuid::new_v4().simple());
        let dir = root(home).join(&id);
        private_dir(&dir)?;
        let lock = lock(&dir)?;
        let mut prompt = include_str!("../../src/freehand/prompt.md")
            .replace(
                "{transcript_path}",
                &dir.join("transcript.json").display().to_string(),
            )
            .replace("{image_part}", "an input_image part");
        if config.trusted {
            for file in ["AGENTS.md", "CLAUDE.md"] {
                match fs::read_to_string(cwd.join(file)) {
                    Ok(text) => {
                        prompt.push_str(&format!("\n## Project instructions ({file})\n\n{text}\n"));
                        break;
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(err) => return Err(err).with_context(|| format!("read {file}")),
                }
            }
        }
        let info = Info {
            id,
            cwd,
            created: now(),
            updated: now(),
            status: "idle".into(),
            calls: 0,
            title: None,
            unfinished: false,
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
            _lock: lock,
        };
        session.save()?;
        Ok(session)
    }

    pub fn open(home: &Path, selected: Info) -> Result<Self> {
        let dir = root(home).join(selected.id);
        let lock = lock(&dir)?;
        let info = serde_json::from_slice(&fs::read(dir.join("session.json"))?)?;
        let config: Config = serde_json::from_slice(&fs::read(dir.join("config.json"))?)?;
        config.validate()?;
        let prompt = fs::read_to_string(dir.join("prompt.md"))?;
        let items = read_items(&dir)?;
        Ok(Self {
            dir,
            info,
            config,
            items,
            prompt,
            acp_mcp: None,
            _lock: lock,
        })
    }

    pub fn save(&mut self) -> Result<()> {
        self.info.updated = now();
        write_json(
            &self.dir.join("transcript.json"),
            &json!({"items": self.items}),
        )?;
        write_json(&self.dir.join("session.json"), &self.info)
    }

    pub fn reload_items(&mut self) -> Result<()> {
        self.items = read_items(&self.dir)?;
        Ok(())
    }

    pub fn trace(&self, value: &Value) -> Result<()> {
        let path = self.dir.join("trace.jsonl");
        let mut file = private_file(&path, false)?;
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::End(0))?;
        serde_json::to_writer(&mut file, value)?;
        file.write_all(b"\n")?;
        Ok(())
    }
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
