use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command, time::timeout};

const PREVIEW_LIMIT: usize = 128_000;

fn allowed(name: &str) -> bool {
    !name.starts_with('.') && !matches!(name, "node_modules" | "__pycache__" | "target")
}

fn inspect(cwd: &Path, home: &Path, requested: &str) -> Result<(PathBuf, PathBuf)> {
    let relative = Path::new(requested);
    let mut path = cwd.to_owned();
    let home = home.canonicalize().ok();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            anyhow::bail!("only workspace-relative paths are supported");
        };
        ensure!(
            name.to_str().is_some_and(allowed),
            "hidden or generated files are not previewed"
        );
        path.push(name);
        let meta = path.symlink_metadata()?;
        ensure!(
            !meta.file_type().is_symlink(),
            "symbolic links are not previewed"
        );
    }
    let path = path.canonicalize()?;
    ensure!(
        path.starts_with(cwd) && home.as_ref().is_none_or(|home| !path.starts_with(home)),
        "path is outside the workspace or inside the Freehand data directory"
    );
    Ok((path, relative.to_owned()))
}

pub fn files(cwd: &Path, home: &Path, path: &str) -> Result<Value> {
    let (directory, relative) = inspect(cwd, home, path)?;
    let excluded = home.canonicalize().ok();
    let mut entries = Vec::new();
    let mut truncated = false;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let Some(name) = entry
            .file_name()
            .to_str()
            .filter(|name| allowed(name))
            .map(str::to_owned)
        else {
            continue;
        };
        let kind = entry.file_type()?;
        if !kind.is_file() && !kind.is_dir() {
            continue;
        }
        if excluded.as_ref().is_some_and(|home| entry.path() == *home) {
            continue;
        }
        if entries.len() >= 600 {
            truncated = true;
            break;
        }
        entries.push((!kind.is_dir(), name));
    }
    entries.sort_unstable();
    let files: Vec<_> = entries
        .into_iter()
        .map(|(file, name)| {
            json!({"name":name, "path":relative.join(&name),
        "kind":if file { "file" } else { "directory" }})
        })
        .collect();
    Ok(json!({"files":files,"path":relative,"truncated":truncated}))
}

pub fn preview(cwd: &Path, home: &Path, path: &str) -> Result<Value> {
    let (path, _) = inspect(cwd, home, path)?;
    ensure!(path.is_file(), "choose a file to preview");
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "only regular files are previewed"
    );
    let mut data = Vec::new();
    file.take((PREVIEW_LIMIT + 1) as u64)
        .read_to_end(&mut data)?;
    ensure!(!data.contains(&0), "binary preview is not supported");
    let truncated = data.len() > PREVIEW_LIMIT;
    data.truncate(PREVIEW_LIMIT);
    let text = match std::str::from_utf8(&data) {
        Ok(text) => text,
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&data[..e.valid_up_to()])?
        }
        Err(e) => return Err(e).context("file is not UTF-8 text"),
    };
    Ok(json!({"text":text,"truncated":truncated}))
}

pub async fn git(cwd: &Path) -> Result<Value> {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotePath=false",
            "status",
            "--short",
            "--branch",
            "--ignore-submodules=all",
            "--untracked-files=normal",
        ])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    for (name, _) in
        std::env::vars_os().filter(|(name, _)| name.to_string_lossy().starts_with("GIT_"))
    {
        cmd.env_remove(name);
    }
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    let out = timeout(Duration::from_secs(5), cmd.output())
        .await
        .context("Git status timed out")??;
    ensure!(
        out.status.success(),
        "this folder is not an available Git worktree"
    );
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(json!({"status":text.chars().take(PREVIEW_LIMIT).collect::<String>()}))
}

pub fn history(home: &Path, cwd: &Path, id: &str) -> Result<Value> {
    let selected = freehand_rs::session::find(home, cwd, Some(id))?;
    ensure!(
        selected.id == id && selected.cwd == cwd,
        "session is not in this workspace"
    );
    let items = freehand_rs::session::read_items(&home.join("rust-sessions").join(id))?;
    let mut messages = Vec::new();
    for item in items.iter().rev().take(120).rev() {
        let role = item["role"]
            .as_str()
            .unwrap_or(if item["type"] == "function_call_output" {
                "tool"
            } else {
                ""
            });
        if !matches!(role, "user" | "assistant" | "tool") {
            continue;
        }
        let mut text = item["content"]
            .as_str()
            .or_else(|| item["output"].as_str())
            .unwrap_or_default()
            .to_owned();
        for part in item["content"].as_array().into_iter().flatten() {
            if let Some(line) = part["text"].as_str().or_else(|| part["content"].as_str()) {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(line);
            }
        }
        if !text.is_empty() {
            messages.push(json!({"role":role,"text":text.chars().take(8_000).collect::<String>()}));
        }
    }
    Ok(json!({"messages":messages}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_is_limited_to_workspace_text() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let home = root.join("home");
        fs::create_dir(&home).unwrap();
        fs::write(root.join("visible.txt"), "hello").unwrap();
        fs::write(root.join("binary"), [0, 1, 2]).unwrap();
        fs::write(home.join("private"), "not visible").unwrap();
        assert_eq!(
            preview(&root, &home, "visible.txt").unwrap()["text"],
            "hello"
        );
        for path in ["..", "home/private", ".git/config", "binary"] {
            assert!(preview(&root, &home, path).is_err());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&home, root.join("link")).unwrap();
            assert!(preview(&root, &home, "link/private").is_err());
        }
        let files = files(&root, &home, "").unwrap();
        assert_eq!(files["files"].as_array().unwrap().len(), 2);
    }
}
