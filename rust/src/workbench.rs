use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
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

pub fn file_matches(cwd: &Path, home: &Path, query: &str) -> Vec<String> {
    let query: String = query.to_lowercase().chars().take(120).collect();
    let home = home.canonicalize().ok();
    let mut queue = std::collections::VecDeque::from([(cwd.to_owned(), 0)]);
    let mut matches = Vec::new();
    let mut checked = 0;
    while let Some((path, depth)) = queue.pop_front() {
        for file in fs::read_dir(path).into_iter().flatten().flatten() {
            let name = file.file_name();
            if !name.to_str().is_some_and(allowed) {
                continue;
            }
            checked += 1;
            if checked > 4_000 || matches.len() >= 30 {
                break;
            }
            let path = file.path();
            if home.as_ref() == Some(&path) {
                continue;
            }
            match file.file_type() {
                Ok(kind) if kind.is_dir() && depth < 8 => queue.push_back((path, depth + 1)),
                Ok(kind) if kind.is_file() => {
                    if let Some(relative) = path.strip_prefix(cwd).ok().and_then(Path::to_str) {
                        if relative.to_lowercase().contains(&query) {
                            matches.push(relative.to_owned());
                        }
                    }
                }
                _ => (),
            }
        }
        if checked > 4_000 || matches.len() >= 30 {
            break;
        }
    }
    matches.sort();
    matches.truncate(12);
    matches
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
    let own_workspace = home.as_ref().is_some_and(|home| {
        cwd.parent()
            .is_some_and(|root| root == home.join("rust-workspaces"))
            && cwd != home
    });
    ensure!(
        path.starts_with(cwd)
            && (own_workspace || home.as_ref().is_none_or(|home| !path.starts_with(home))),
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
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut data = read_file(
        &path,
        if ext == "pdf" {
            30_000_000
        } else {
            PREVIEW_LIMIT
        },
    )?;
    if let Some(kind) = freehand_rs::provider::image_mime(&data) {
        if data.len() > PREVIEW_LIMIT {
            data = read_file(&path, 8_000_000)?;
            ensure!(data.len() <= 8_000_000, "image is too large to preview");
        }
        return Ok(
            json!({"kind":"image","url":format!("data:{kind};base64,{}", STANDARD.encode(data))}),
        );
    }
    if ext == "pdf" && data.starts_with(b"%PDF-") {
        ensure!(data.len() <= 30_000_000, "PDF is too large to preview");
        return Ok(json!({"kind":"pdf","data":STANDARD.encode(data)}));
    }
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
    if matches!(ext.as_str(), "csv" | "tsv") {
        return Ok(
            json!({"kind":ext,"rows":table(text, if ext == "csv" { ',' } else { '\t' }),"truncated":truncated}),
        );
    }
    Ok(json!({"kind":"text","text":text,"truncated":truncated}))
}

fn read_file(path: &Path, limit: usize) -> Result<Vec<u8>> {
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
    file.take((limit + 1) as u64).read_to_end(&mut data)?;
    Ok(data)
}

fn table(input: &str, separator: char) -> Vec<Vec<String>> {
    let mut row = Vec::new();
    let mut rows = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = input.trim_start_matches('\u{feff}').chars().peekable();
    while let Some(ch) = chars.next() {
        if quoted {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push(ch);
                } else {
                    quoted = false;
                }
            } else {
                field.push(ch);
            }
        } else if field.is_empty() && ch == '"' {
            quoted = true;
        } else if ch == separator || ch == '\n' {
            if row.len() < 100 {
                row.push(std::mem::take(&mut field));
            }
            field.clear();
            if ch == '\n' {
                if let Some(last) = row.last_mut() {
                    if last.ends_with('\r') {
                        last.pop();
                    }
                }
                rows.push(std::mem::take(&mut row));
                if rows.len() == 1_000 {
                    return rows;
                }
            }
        } else {
            field.push(ch);
        }
    }
    if !row.is_empty() || !field.is_empty() {
        if row.len() < 100 {
            row.push(field);
        }
        rows.push(row);
    }
    rows
}

pub fn download(cwd: &Path, home: &Path, requested: &str) -> Result<Vec<u8>> {
    let (file, _) = inspect(cwd, home, requested)?;
    let data = read_file(&file, 40_000_000)?;
    ensure!(
        data.len() <= 40_000_000,
        "file is too large to download here"
    );
    Ok(data)
}

pub fn copy_files(source: &Path, target: &Path, home: &Path, paths: &[String]) -> Result<usize> {
    ensure!(
        !paths.is_empty() && paths.len() <= 100,
        "select between one and 100 files"
    );
    ensure!(source != target, "choose another project");
    let mut planned = Vec::new();
    let mut total = 0;
    for requested in paths {
        let (path, name) = inspect(source, home, requested)?;
        let dest = target.join(&name);
        ensure!(
            !dest.exists() && !planned.iter().any(|(prior, _)| *prior == dest),
            "a selected file already exists in the destination"
        );
        let parent = dest.parent().context("invalid destination path")?;
        let relative = parent.strip_prefix(target)?;
        let mut folder = target.to_owned();
        for component in relative.components() {
            folder.push(component);
            match folder.symlink_metadata() {
                Ok(meta) => ensure!(
                    meta.is_dir() && !meta.file_type().is_symlink(),
                    "invalid destination folder"
                ),
                Err(io) if io.kind() == std::io::ErrorKind::NotFound => (),
                Err(io) => return Err(io.into()),
            }
        }
        let data = read_file(&path, 20_000_000)?;
        ensure!(
            data.len() <= 20_000_000,
            "a selected file is larger than 20 MB"
        );
        total += data.len();
        ensure!(total <= 80_000_000, "the selected files exceed 80 MB");
        planned.push((dest, data));
    }
    let mut written = Vec::new();
    let result = (|| -> Result<()> {
        for (path, data) in planned {
            let parent = path.parent().context("invalid destination path")?;
            fs::create_dir_all(parent)?;
            ensure!(
                parent.canonicalize()?.starts_with(target),
                "destination folder changed"
            );
            let tmp = parent.join(format!(".freehand-copy-{}", uuid::Uuid::new_v4().simple()));
            freehand_rs::session::write_atomic(&tmp, &data)?;
            let installed = fs::hard_link(&tmp, &path);
            let _ = fs::remove_file(&tmp);
            installed?;
            written.push(path);
        }
        Ok(())
    })();
    if let Err(problem) = result {
        for path in written {
            let _ = fs::remove_file(path);
        }
        return Err(problem);
    }
    Ok(written.len())
}

pub async fn git(cwd: &Path) -> Result<Value> {
    git_action(
        cwd,
        GitInput {
            action: "status".into(),
            ..GitInput::default()
        },
    )
    .await
}

#[derive(Default, serde::Deserialize)]
pub struct GitInput {
    pub action: String,
    path: Option<String>,
    name: Option<String>,
    message: Option<String>,
    staged: Option<bool>,
}

pub async fn git_action(cwd: &Path, input: GitInput) -> Result<Value> {
    let path = || -> Result<&str> {
        let name = input
            .path
            .as_deref()
            .filter(|path| !path.is_empty())
            .context("choose a file")?;
        ensure!(
            Path::new(name)
                .components()
                .all(|c| matches!(c, Component::Normal(_))),
            "invalid relative Git path"
        );
        Ok(name)
    };
    let name = || -> Result<&str> {
        let value = input
            .name
            .as_deref()
            .filter(|name| {
                !name.is_empty()
                    && name.len() <= 240
                    && !name.starts_with('-')
                    && !name.chars().any(char::is_control)
            })
            .context("choose a Git name")?;
        Ok(value)
    };
    let message = || -> Result<&str> {
        input
            .message
            .as_deref()
            .filter(|message| !message.trim().is_empty() && message.len() <= 10_000)
            .context("enter a Git message")
    };
    let mut args = match input.action.as_str() {
        "status" => vec![
            "status",
            "--short",
            "--branch",
            "--ignore-submodules=all",
            "--untracked-files=normal",
        ],
        "branches" => vec!["branch", "--list", "--format=%(refname:short)"],
        "remotes" => vec!["remote"],
        "worktrees" => vec!["worktree", "list", "--porcelain"],
        "diff" => {
            let mut args = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color"];
            if input.staged.unwrap_or(false) {
                args.push("--cached");
            }
            args.push("--");
            if input.path.is_some() {
                args.push(path()?);
            }
            args
        }
        "show" => vec![
            "show",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            name()?,
            "--",
        ],
        "stage" => vec!["add", "--", path()?],
        "unstage" => vec!["restore", "--staged", "--", path()?],
        "commit" => vec!["commit", "-m", message()?],
        "switch" => vec!["switch", "--no-guess", "--", name()?],
        "branch" => vec!["switch", "-c", name()?],
        "delete-branch" => vec!["branch", "-d", "--", name()?],
        "merge" => vec!["merge", "--no-edit", "--", name()?],
        "fetch" => vec!["fetch", "--all"],
        "pull" => vec!["pull", "--ff-only"],
        "push" => vec!["push"],
        "stash-list" => vec!["stash", "list"],
        "stash" => vec!["stash", "push"],
        "stash-pop" => vec!["stash", "pop"],
        _ => anyhow::bail!("unknown Git action"),
    };
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .args([
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotePath=false",
        ])
        .args(args.drain(..))
        .stdin(Stdio::null())
        .kill_on_drop(true);
    for (name, _) in
        std::env::vars_os().filter(|(name, _)| name.to_string_lossy().starts_with("GIT_"))
    {
        cmd.env_remove(name);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    let out = timeout(Duration::from_secs(60), cmd.output())
        .await
        .context("Git command timed out")??;
    if !out.status.success() {
        let text: String = String::from_utf8_lossy(&out.stderr)
            .trim()
            .chars()
            .take(2_000)
            .collect();
        anyhow::bail!("Git command failed: {text}");
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(json!({"status":text.chars().take(PREVIEW_LIMIT).collect::<String>()}))
}

pub fn history(home: &Path, cwd: &Path, id: &str) -> Result<Value> {
    let selected = freehand_rs::session::find(home, cwd, Some(id))?;
    ensure!(
        selected.id == id && selected.cwd == cwd,
        "session is not in this workspace"
    );
    let dir = home.join("rust-sessions").join(id);
    let items =
        freehand_rs::context::history(&dir, &selected, freehand_rs::session::read_items(&dir)?)?;
    let mut messages = Vec::new();
    let mut available = 16_000_000;
    for item in items.iter().rev().take(120).rev() {
        let role = item["role"]
            .as_str()
            .unwrap_or(if item["type"] == "function_call_output" {
                "tool"
            } else {
                ""
            });
        let role = if role == "user"
            && item["content"].as_array().is_some_and(|blocks| {
                !blocks.is_empty() && blocks.iter().all(|block| block["type"] == "tool_result")
            }) {
            "tool"
        } else {
            role
        };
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
        if !text.is_empty() || role == "user" {
            let text = if role == "user" {
                freehand_rs::instructions::user_text(&text)
            } else {
                &text
            };
            if role == "user" && text.starts_with("[harness]") {
                continue;
            }
            let mut images = Vec::new();
            for block in item["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|_| role == "user")
            {
                let url = block["image_url"]
                    .as_str()
                    .or_else(|| block["image_url"]["url"].as_str())
                    .map(str::to_owned)
                    .or_else(|| {
                        let source = &block["source"];
                        Some(format!(
                            "data:{};base64,{}",
                            source["media_type"].as_str()?,
                            source["data"].as_str()?
                        ))
                    });
                if let Some(url) = url.filter(|url| {
                    url.len() <= available
                        && ["png", "jpeg", "gif", "webp"]
                            .iter()
                            .any(|kind| url.starts_with(&format!("data:image/{kind};base64,")))
                }) {
                    available -= url.len();
                    images.push(url);
                }
            }
            messages.push(json!({"role":role,"text":text.chars().take(8_000).collect::<String>(),"images":images}));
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
