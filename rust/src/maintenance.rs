use anyhow::{Result, ensure};
use freehand_rs::usage::{Total, from_wire};
use freehand_rs::{config::Config, services, session};
use serde_json::Value;
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::{
    env, fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

fn on_path(name: &str) -> bool {
    env::var_os("PATH").is_some_and(|value| {
        env::split_paths(&value).any(|dir| {
            dir.join(name).is_file() || (cfg!(windows) && dir.join(format!("{name}.exe")).is_file())
        })
    })
}

fn size(path: &Path) -> u64 {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return 0;
    };
    if metadata.is_dir() {
        fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| size(&entry.path()))
            .sum()
    } else {
        metadata.len()
    }
}

pub fn doctor(home: &Path, cwd: &Path, cfg: &Config, credentials: &Value) -> bool {
    println!(
        "Freehand Rust {} ({})",
        env!("CARGO_PKG_VERSION"),
        env::consts::OS
    );
    println!(
        "Working directory: {}\nHome: {}\nProvider: {:?}",
        cwd.display(),
        home.display(),
        cfg.provider
    );
    let bash = on_path("bash");
    let configured = credentials["chatgpt"] == true
        || credentials["api_keys_saved"]
            .as_array()
            .is_some_and(|keys| keys.iter().any(|key| key == &cfg.api_key_env))
        || env::var_os(&cfg.api_key_env).is_some_and(|value| !value.is_empty());
    println!(
        "Git on PATH: {}\nBash on PATH: {bash}\nCredentials configured: {configured}",
        on_path("git")
    );
    let proxies: Vec<_> = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY"]
        .into_iter()
        .filter(|key| env::var_os(key).is_some())
        .collect();
    println!("Proxy variables set: {}", proxies.join(", "));
    println!(
        "Editor configured: {}\nNode on PATH: {}",
        env::var_os("VISUAL")
            .or_else(|| env::var_os("EDITOR"))
            .is_some(),
        on_path("node")
    );
    let mut private = true;
    for name in ["auth.json", "rust-web"] {
        if let Ok(meta) = fs::metadata(home.join(name)) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = meta.permissions().mode() & 0o777;
                println!("{name}: mode {mode:o}");
                private &= mode & 0o077 == 0;
            }
            #[cfg(not(unix))]
            let _ = (&mut private, meta);
        }
    }
    for name in ["rust-sessions", "rust-trash", "rust-snapshots", "rust-web"] {
        println!("{name}: {} bytes", size(&home.join(name)));
    }
    bash && private
        && (configured
            || matches!(
                cfg.auth,
                freehand_rs::config::Auth::None | freehand_rs::config::Auth::Google
            ))
}

fn was_modified(path: &Path) -> Option<f64> {
    fs::symlink_metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|age| age.as_secs_f64())
}

pub fn collect_trash(home: &Path, days: f64, dry: bool) -> Result<()> {
    ensure!(
        days.is_finite() && days >= 0.0,
        "--days must be non-negative and finite"
    );
    let cutoff = session::now() - days * 86400.0;
    let root = home.join("rust-trash");
    let mut total = 0;
    for row in session::trash_list(home)? {
        let dir = root.join(row.id);
        let time = was_modified(&dir.join(".trashed-at")).or_else(|| was_modified(&dir));
        if time.is_some_and(|time| time < cutoff) {
            let file = session::private_file(&dir.join("session.lock"), false)?;
            if fs2::FileExt::try_lock_exclusive(&file).is_err() {
                continue;
            }
            let bytes = size(&dir);
            if !dry {
                let staged = root.join(format!(".gc-{}", uuid::Uuid::new_v4()));
                fs::rename(&dir, &staged)?;
                drop(file);
                fs::remove_dir_all(staged)?;
            }
            println!(
                "{} {} ({bytes} bytes)",
                if dry { "Would remove" } else { "Removed" },
                dir.display()
            );
            total += bytes;
        }
    }
    let active = session::list(home, None)?;
    for row in &active {
        let dir = home.join("rust-sessions").join(&row.id);
        let outputs = dir.join("outputs");
        if row.updated >= cutoff || !outputs.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let lock = session::private_file(&dir.join("session.lock"), false)?;
        if fs2::FileExt::try_lock_exclusive(&lock).is_err() {
            continue;
        }
        total += collect_path(&outputs, dry)?;
    }
    let owners = active
        .into_iter()
        .chain(session::trash_list(home)?)
        .map(|row| freehand_rs::snapshots::store_key(&row.cwd))
        .collect::<HashSet<_>>();
    for entry in fs::read_dir(home.join("rust-snapshots"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let parent = entry.path();
        let git = parent.join("git");
        if !git.symlink_metadata().is_ok_and(|m| m.is_dir())
            || was_modified(&git).is_none_or(|time| time >= cutoff)
        {
            continue;
        }
        let Some(key) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if owners.contains(&key) || key.len() != 32 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let marker = parent.join("workspace.json");
        let valid = match fs::read(&marker) {
            Ok(raw) => serde_json::from_slice::<PathBuf>(&raw)
                .is_ok_and(|cwd| freehand_rs::snapshots::store_key(&cwd) == key),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                git.join("config").is_file()
            }
            Err(_) => false,
        };
        if !valid {
            continue;
        }
        let lock = session::private_file(&parent.join("snapshot.lock"), false)?;
        if fs2::FileExt::try_lock_exclusive(&lock).is_ok() {
            total += collect_path(&git, dry)?;
        }
    }
    // Current traces live under the session and are collected with it. Pick up old stand-alone trace directories too.
    let ids = session::list(home, None)?
        .into_iter()
        .chain(session::trash_list(home)?)
        .map(|s| s.id)
        .collect::<HashSet<_>>();
    for entry in fs::read_dir(home.join("rust-trace"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if entry.file_type()?.is_dir()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|id| !ids.contains(id))
        {
            total += collect_path(&entry.path(), dry)?;
        }
    }
    println!("{} {total} bytes", if dry { "Would free" } else { "Freed" });
    Ok(())
}

fn collect_path(path: &Path, dry: bool) -> Result<u64> {
    let bytes = size(path);
    if !dry {
        fs::remove_dir_all(path)?;
    }
    println!(
        "{} {} ({bytes} bytes)",
        if dry { "Would remove" } else { "Removed" },
        path.display()
    );
    Ok(bytes)
}

pub fn credential_names(status: &Value) -> Vec<String> {
    let mut names: Vec<_> = services::key_names()
        .filter(|name| env::var_os(name).is_some_and(|value| !value.is_empty()))
        .map(str::to_owned)
        .collect();
    names.extend(
        status["api_keys_saved"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned),
    );
    names.sort();
    names.dedup();
    names
}

pub async fn check(
    home: &Path,
    cfg: Config,
    store: freehand_rs::auth::Store,
    http: reqwest::Client,
) -> Result<()> {
    use freehand_rs::agent::Agent;
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let owner = Cleanup(
        home.join("rust-checks")
            .join(uuid::Uuid::new_v4().simple().to_string()),
    );
    let cwd = owner.0.join("work");
    session::private_dir(&cwd)?;
    let proof = uuid::Uuid::new_v4().simple().to_string();
    session::write_atomic(&cwd.join("check_token.txt"), proof.as_bytes())?;
    let session = session::Session::create(&owner.0, cwd, cfg)?;
    let mut agent = Agent {
        session,
        store,
        http,
    };
    let mut tool_worked = false;
    let prompt = concat!(
        "This is a connectivity check of the Freehand harness. Call the bash tool with command ",
        "'echo freehand-check && cat check_token.txt' right now, then reply with its output."
    );
    agent
        .run(Some((prompt, &[])), |event| {
            if event["type"] == "tool_end" {
                tool_worked |= event["result"]
                    .as_str()
                    .is_some_and(|result| result.contains(&proof));
            }
        })
        .await?;
    ensure!(
        tool_worked,
        "the model did not complete the Bash round trip"
    );
    println!("Provider replied and the Bash round trip succeeded.");
    Ok(())
}

fn lines(file: &Path) -> impl Iterator<Item = Value> {
    fs::File::open(file)
        .ok()
        .into_iter()
        .flat_map(|file| BufReader::new(file).lines())
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str(&line).ok())
}

fn files(root: &Path, depth: usize, target: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() && depth > 0 => files(&path, depth - 1, target),
            Ok(kind) if kind.is_file() && path.extension().is_some_and(|ext| ext == "jsonl") => {
                target.push(path)
            }
            _ => (),
        }
    }
}

fn external_usage(groups: &mut BTreeMap<(String, String), Total>, root: &Path, days: f64) {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        - days * 86400.0;
    let mut paths = Vec::new();
    files(&root.join(".codex/sessions"), 5, &mut paths);
    for file in paths.drain(..) {
        if was_modified(&file).is_none_or(|date| date < since)
            || !file
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("rollout-"))
        {
            continue;
        }
        let mut model = String::new();
        let mut total = None;
        let mut calls = 0;
        for row in lines(&file) {
            let payload = &row["payload"];
            if row["type"] == "turn_context" {
                if let Some(value) = payload["model"].as_str() {
                    model = value.into();
                }
            }
            if row["type"] == "event_msg" && payload["type"] == "token_count" {
                if let Some(usage) = payload["info"]
                    .get("total_token_usage")
                    .filter(|v| v.is_object())
                {
                    let mut value = from_wire(usage);
                    value.cached_tokens = usage["cached_input_tokens"].as_u64().unwrap_or_default();
                    value.cache_write_tokens = usage["cache_write_input_tokens"]
                        .as_u64()
                        .unwrap_or_default();
                    total = Some(value);
                }
                calls += 1;
            }
        }
        if let Some(mut total) = total {
            total.calls = calls;
            total.unpriced_calls = calls;
            groups
                .entry(("Codex".into(), model))
                .or_default()
                .add(&total);
        }
    }
    files(&root.join(".claude/projects"), 2, &mut paths);
    let mut seen = HashSet::new();
    for file in paths {
        if was_modified(&file).is_none_or(|date| date < since) {
            continue;
        }
        for row in lines(&file).filter(|row| row["type"] == "assistant") {
            let message = &row["message"];
            let id = message["id"].as_str();
            let request_id = row["requestId"].as_str();
            if !message["usage"].is_object()
                || (id.is_some()
                    && !seen.insert((
                        id.unwrap_or_default().to_owned(),
                        request_id.unwrap_or_default().to_owned(),
                    )))
            {
                continue;
            }
            let mut total = from_wire(&message["usage"]);
            total.unpriced_calls = 1;
            groups
                .entry((
                    "Claude Code".into(),
                    message["model"].as_str().unwrap_or_default().into(),
                ))
                .or_default()
                .add(&total);
        }
    }
}

pub fn stats(home: &Path, cwd: &Path, all: bool, days: f64, by_model: bool) -> Result<Value> {
    ensure!(
        days.is_finite() && days >= 0.0,
        "--days must be non-negative and finite"
    );
    let since = session::now() - days * 86400.0;
    let sessions = session::list(home, if all { None } else { Some(cwd) })?;
    let mut totals = Total::default();
    let mut groups: BTreeMap<(String, String), Total> = BTreeMap::new();
    let mut count = 0;
    for selected in sessions.iter().filter(|row| row.updated >= since) {
        count += 1;
        let dir = home.join("rust-sessions").join(&selected.id);
        let cfg: Value = fs::read(dir.join("config.json"))
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        for call in lines(&dir.join("trace.jsonl")).filter(|row| row["type"] == "response") {
            if call["time"].as_f64().is_some_and(|time| time < since) {
                continue;
            }
            let total = serde_json::from_value::<Total>(call["accounting"].clone())
                .unwrap_or_else(|_| from_wire(&call["usage"]));
            let model = call["model"]
                .as_str()
                .or_else(|| cfg["model"].as_str())
                .unwrap_or_default();
            totals.add(&total);
            groups
                .entry(("Freehand".into(), model.into()))
                .or_default()
                .add(&total);
        }
    }
    if let Some(root) = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
    {
        external_usage(&mut groups, &root, days);
    }
    let mut split: BTreeMap<(String, String), Total> = BTreeMap::new();
    for ((tool, model), value) in groups {
        split
            .entry((tool, if by_model { model } else { String::new() }))
            .or_default()
            .add(&value);
    }
    let groups: Vec<_> = split
        .into_iter()
        .map(|((tool, model), total)| json!({"tool":tool,"model":model,"usage":total}))
        .collect();
    let mut result = serde_json::to_value(totals)?;
    result["sessions"] = json!(count);
    result["groups"] = json!(groups);
    Ok(result)
}
