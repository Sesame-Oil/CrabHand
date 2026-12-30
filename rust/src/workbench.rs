//! Workspace-scoped file and Git operations used by the browser. Resolve requested paths and
//! Git actions on the server instead of treating the browser's input as trusted local paths.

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

// Resolve existing symlinks before allowing a requested file to reach the preview or action handlers.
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
    let own_workspace = home
        .as_ref()
        .is_some_and(|home| freehand_rs::session::managed_workspace(home, cwd));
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

#[derive(serde::Deserialize)]
pub struct FileAction {
    pub path: String,
    pub action: String,
    pub editor: Option<String>,
}

pub async fn file_action(cwd: &Path, home: &Path, input: FileAction) -> Result<Value> {
    let (path, _) = inspect(cwd, home, &input.path)?;
    let action = input.action.as_str();
    if action == "path" {
        return Ok(json!({"path":path}));
    }
    let editor = input.editor.as_deref().unwrap_or("code");
    let app = match editor {
        "code" => "Visual Studio Code",
        "cursor" => "Cursor",
        "windsurf" => "Windsurf",
        "zed" => "Zed",
        _ => anyhow::bail!("choose a supported editor"),
    };
    let mut command = match action {
        "reveal" if cfg!(target_os = "macos") => {
            let mut command = Command::new("/usr/bin/open");
            command.arg("-R").arg(&path);
            command
        }
        "reveal" if cfg!(windows) => {
            let mut command = Command::new("explorer.exe");
            command.arg("/select,").arg(&path);
            command
        }
        "reveal" => {
            let mut command = Command::new("xdg-open");
            command.arg(
                path.parent()
                    .filter(|parent| parent.starts_with(cwd))
                    .unwrap_or(cwd),
            );
            command
        }
        "editor" => {
            let data = read_file(&path, 4_096)?;
            let is_text = std::str::from_utf8(&data)
                .err()
                .is_none_or(|error| error.error_len().is_none());
            ensure!(!data.contains(&0) && is_text, "choose a text file");
            let mut command = if cfg!(target_os = "macos") {
                let mut command = Command::new("/usr/bin/open");
                command.args(["-a", app]);
                command
            } else {
                Command::new(editor)
            };
            command.arg(&path);
            command
        }
        "open" | "preview" => {
            let ext = path
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let data = read_file(&path, 64)?;
            let image = matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp")
                && freehand_rs::provider::image_mime(&data).is_some();
            let media = image || (ext == "pdf" && data.starts_with(b"%PDF-"));
            ensure!(
                media
                    || (action == "open"
                        && matches!(ext.as_str(), "txt" | "md" | "csv" | "tsv" | "log")),
                "choose a supported document or image"
            );
            ensure!(
                action != "preview" || cfg!(target_os = "macos"),
                "Preview is available on macOS"
            );
            let mut command = if cfg!(target_os = "macos") {
                let mut command = Command::new("/usr/bin/open");
                if action == "preview" {
                    command.args(["-a", "Preview"]);
                }
                command
            } else if cfg!(windows) {
                Command::new("explorer.exe")
            } else {
                Command::new("xdg-open")
            };
            command.arg(&path);
            command
        }
        _ => anyhow::bail!("unknown file action"),
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let status = timeout(Duration::from_secs(10), command.status())
        .await
        .context("the application did not respond")?
        .context("the application could not be opened")?;
    ensure!(status.success(), "the application could not open this file");
    Ok(json!({"ok":true}))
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

pub async fn git(cwd: &Path, home: &Path) -> Result<Value> {
    git_action(
        cwd,
        home,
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
    #[serde(default)]
    paths: Vec<String>,
    name: Option<String>,
    message: Option<String>,
    title: Option<String>,
    body: Option<String>,
    staged: Option<bool>,
    target: Option<String>,
    #[serde(default)]
    untracked: bool,
    url: Option<String>,
    #[serde(default)]
    confirm: bool,
}

fn git_path(name: &str) -> Result<&str> {
    ensure!(!name.is_empty() && !name.contains('\0'), "choose a file");
    ensure!(
        Path::new(name)
            .components()
            .all(|c| matches!(c, Component::Normal(_))),
        "invalid relative Git path"
    );
    Ok(name)
}

async fn git_changes(cwd: &Path) -> Result<Value> {
    let prefix = git_command(cwd, "git", &["rev-parse", "--show-prefix"]).await?;
    let prefix = prefix.strip_suffix('\n').unwrap_or(&prefix);
    let status = git_output(
        cwd,
        "git",
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--ignore-submodules=all",
            "--untracked-files=all",
            "--",
            ".",
        ],
        false,
    )
    .await?;
    let mut fields = status.split(|byte| *byte == 0);
    let mut files = Vec::new();
    for _ in 0..600 {
        let Some(row) = fields.next().filter(|row| row.len() >= 4) else {
            break;
        };
        let (index, worktree) = (row[0] as char, row[1] as char);
        let from = if matches!(index, 'R' | 'C') || matches!(worktree, 'R' | 'C') {
            fields
                .next()
                .and_then(|path| std::str::from_utf8(path).ok())
                .and_then(|path| path.strip_prefix(prefix))
        } else {
            None
        };
        if let Some(path) = std::str::from_utf8(&row[3..])
            .ok()
            .and_then(|path| path.strip_prefix(prefix))
        {
            files.push(json!({"index":index,"worktree":worktree,"path":path,"from":from}));
        }
    }
    Ok(json!({"files":files,"truncated":fields.next().is_some_and(|row| !row.is_empty())}))
}

pub async fn git_action(cwd: &Path, home: &Path, input: GitInput) -> Result<Value> {
    let path = || git_path(input.path.as_deref().unwrap_or_default());
    let paths = || -> Result<Vec<&str>> {
        if input.paths.is_empty() {
            return Ok(vec![path()?]);
        }
        ensure!(
            input.paths.len() <= 600 && input.path.is_none(),
            "choose up to 600 files"
        );
        input.paths.iter().map(|name| git_path(name)).collect()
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
    if matches!(
        input.action.as_str(),
        "pr" | "create-pr" | "view-pr" | "push" | "push-target"
    ) {
        return branch_action(cwd, home, &input).await;
    }
    if input.action == "changes" {
        return git_changes(cwd).await;
    }
    let mut differences_only = false;
    let args = match input.action.as_str() {
        "status" => vec![
            "status",
            "--short",
            "--branch",
            "--ignore-submodules=all",
            "--untracked-files=normal",
        ],
        "branches" => vec!["branch", "--list", "--format=%(refname:short)"],
        "remotes" => vec!["remote"],
        "remote-add" | "remote-set" => {
            let url = input
                .url
                .as_deref()
                .filter(|url| {
                    !url.is_empty()
                        && url.len() < 2_048
                        && !url.starts_with('-')
                        && !url.chars().any(char::is_whitespace)
                })
                .context("enter a Git remote URL")?;
            ensure!(
                remote_url_allowed(url),
                "use an HTTPS or SSH Git remote URL"
            );
            vec![
                "remote",
                if input.action == "remote-add" {
                    "add"
                } else {
                    "set-url"
                },
                name()?,
                url,
            ]
        }
        "remote-remove" => {
            ensure!(input.confirm, "confirm removing the remote");
            vec!["remote", "remove", name()?]
        }
        "worktrees" => vec!["worktree", "list", "--porcelain"],
        "diff" => {
            let mut args = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color"];
            if input.untracked {
                let path = path()?;
                let file = cwd.join(path);
                ensure!(
                    file.symlink_metadata()?.is_file() && file.canonicalize()?.starts_with(cwd),
                    "choose a regular workspace file"
                );
                ensure!(
                    file.metadata()?.len() <= 1_000_000,
                    "the untracked file is too large to diff"
                );
                ensure!(
                    git_command(cwd, "git", &["ls-files", "--", path])
                        .await?
                        .is_empty(),
                    "choose an untracked file"
                );
                differences_only = true;
                args.extend(["--no-index", "--", "/dev/null", path]);
            } else {
                if input.staged.unwrap_or(false) {
                    args.push("--cached");
                }
                args.push("--");
                if input.path.is_some() || !input.paths.is_empty() {
                    args.extend(paths()?);
                }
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
        "stage" => [vec!["add", "--"], paths()?].concat(),
        "unstage" => {
            let paths = paths()?;
            let unborn = git_command(cwd, "git", &["rev-parse", "--verify", "HEAD"])
                .await
                .is_err();
            let args = if unborn {
                vec!["rm", "--cached", "--"]
            } else {
                vec!["restore", "--staged", "--"]
            };
            [args, paths].concat()
        }
        "discard" => {
            ensure!(input.confirm, "confirm discarding unstaged changes");
            let paths = paths()?;
            let tracked = git_command(
                cwd,
                "git",
                &[vec!["ls-files", "-z", "--"], paths.clone()].concat(),
            )
            .await?;
            let tracked: std::collections::HashSet<_> = tracked.split('\0').collect();
            ensure!(
                paths.iter().all(|path| tracked.contains(path)),
                "only tracked files can be discarded"
            );
            [vec!["restore", "--worktree", "--"], paths].concat()
        }
        "commit" => vec!["commit", "-m", message()?],
        "switch" => vec!["switch", "--no-guess", "--", name()?],
        "branch" => vec!["switch", "-c", name()?],
        "delete-branch" => vec!["branch", "-d", "--", name()?],
        "merge" => vec!["merge", "--no-edit", "--", name()?],
        "fetch" => vec!["fetch", "--all"],
        "pull" => vec!["pull", "--ff-only"],
        "stash-list" => vec!["stash", "list"],
        "stash" => vec!["stash", "push", "--include-untracked"],
        "stash-pop" => vec!["stash", "pop"],
        _ => anyhow::bail!("unknown Git action"),
    };
    let output = git_output(cwd, "git", &args, differences_only).await?;
    let truncated = output.len() > PREVIEW_LIMIT;
    let text = String::from_utf8_lossy(&output[..output.len().min(PREVIEW_LIMIT)]);
    Ok(json!({"status":text,"truncated":truncated}))
}

fn remote_url_allowed(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| {
        matches!(url.scheme(), "https" | "ssh" | "http")
            && url.has_host()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && (url.scheme() == "ssh" || url.username().is_empty())
    }) || url.split_once(':').is_some_and(|(host, path)| {
        host.split_once('@').is_some_and(|(user, host)| {
            !user.is_empty()
                && !host.is_empty()
                && !path.is_empty()
                && user
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || ".-".contains(c))
        })
    })
}

fn repository_url(raw: &str) -> Option<String> {
    let path = if let Some(path) = raw.strip_prefix("git@github.com:") {
        path
    } else if let Some(path) = raw.strip_prefix("ssh://git@github.com/") {
        path
    } else {
        raw.strip_prefix("https://github.com/")?
    };
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    let (owner, repo) = path.split_once('/')?;
    if [owner, repo].iter().any(|part| {
        part.is_empty()
            || *part == "."
            || *part == ".."
            || !part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
    }) {
        return None;
    }
    Some(format!("https://github.com/{owner}/{repo}"))
}

async fn branch_action(cwd: &Path, home: &Path, input: &GitInput) -> Result<Value> {
    if input.action == "create-pr" {
        ensure!(
            input.confirm,
            "confirm creating a pull request and pushing if needed"
        );
    }
    let branch = git_command(cwd, "git", &["branch", "--show-current"]).await?;
    let branch = branch.trim();
    ensure!(!branch.is_empty(), "switch to a branch first");
    ensure!(!branch.starts_with('-'), "invalid branch name");
    let remotes = git_command(cwd, "git", &["remote"]).await?;
    let remote = remotes
        .lines()
        .find(|name| *name == "origin")
        .or_else(|| remotes.lines().next())
        .context("add a Git remote first")?;
    ensure!(!remote.starts_with('-'), "invalid remote name");
    if input.action == "view-pr" {
        let output = git_command(cwd, "gh", &["pr", "view", branch, "--json", "url"]).await?;
        let data: Value = serde_json::from_str(&output)?;
        let url = data["url"]
            .as_str()
            .context("GitHub CLI did not return a pull request URL")?;
        ensure!(
            reqwest::Url::parse(url).is_ok_and(|url| url.scheme() == "https"),
            "invalid pull request URL"
        );
        return Ok(json!({"url":url}));
    }
    if input.action == "create-pr" {
        return create_pr(cwd, home, input, branch, remote).await;
    }
    if matches!(input.action.as_str(), "push" | "push-target") {
        let head = format!("refs/heads/{branch}");
        let tracked = git_command(
            cwd,
            "git",
            &[
                "for-each-ref",
                "--format=%(upstream:remotename) %(upstream:remoteref)",
                &head,
            ],
        )
        .await?;
        let tracking = tracked.trim().split_once(' ');
        let (remote, upstream) = tracking.unwrap_or((remote, &head));
        // Creating a topic from origin/main sets its upstream to main, not its push destination.
        let redirect = upstream != head
            && !matches!(
                git_command(cwd, "git", &["config", "--get", "push.default"])
                    .await
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "upstream" | "tracking"
            );
        let destination = if redirect { head.as_str() } else { upstream };
        ensure!(
            remotes.lines().any(|r| r == remote) && !remote.starts_with('-'),
            "invalid push remote"
        );
        let name = destination
            .strip_prefix("refs/heads/")
            .context("upstream must be a branch")?;
        ensure!(
            !name.is_empty() && !name.starts_with('-'),
            "invalid upstream branch"
        );
        let urls = git_command(
            cwd,
            "git",
            &["remote", "get-url", "--push", "--all", remote],
        )
        .await?;
        ensure!(
            urls.lines().count() == 1,
            "choose a remote with one push URL"
        );
        // Bind the confirmation to the effective URL without exposing credentials in the UI.
        let target = freehand_rs::session::fingerprint(&(&head, remote, destination, urls))?;
        if input.action == "push-target" {
            return Ok(json!({"branch":branch,"remote":remote,"destination":name,"target":target}));
        }
        ensure!(
            input.confirm && input.target.as_ref() == Some(&target),
            "push target changed; confirm again"
        );
        let output = push_branch(
            cwd,
            remote,
            &head,
            destination,
            redirect || tracking.is_none(),
        )
        .await?;
        return Ok(json!({"status":output}));
    }
    let remote_head = format!("refs/remotes/{remote}/HEAD");
    let default = git_command(cwd, "git", &["symbolic-ref", "--short", &remote_head])
        .await
        .unwrap_or_default();
    let base = default
        .trim()
        .split_once('/')
        .map_or("main", |(_, base)| base);
    ensure!(
        branch != base,
        "switch to a feature branch to prepare a pull request"
    );
    let upstream = git_command(cwd, "git", &["rev-parse", "--abbrev-ref", "@{upstream}"])
        .await
        .is_ok();
    ensure!(upstream, "push this branch before preparing a pull request");
    let remote_url = git_command(cwd, "git", &["remote", "get-url", remote]).await?;
    let repo = repository_url(remote_url.trim())
        .context("a GitHub remote is required to open the compare page")?;
    Ok(compare_page(&repo, base, branch))
}

fn compare_page(repo: &str, base: &str, branch: &str) -> Value {
    let encode = |part: &str| {
        percent_encoding::utf8_percent_encode(part, percent_encoding::NON_ALPHANUMERIC).to_string()
    };
    json!({"url":format!("{repo}/compare/{}...{}?expand=1", encode(base), encode(branch)),"created":false})
}

async fn create_pr(
    cwd: &Path,
    home: &Path,
    input: &GitInput,
    branch: &str,
    default_remote: &str,
) -> Result<Value> {
    let title = input.title.as_deref().unwrap_or_default().trim();
    let body = input.body.as_deref().unwrap_or_default();
    ensure!(
        title.chars().count() <= 300 && body.chars().count() <= 20_000,
        "PR title or body is too long"
    );
    ensure!(
        body.trim().is_empty() || !title.is_empty(),
        "enter a title to use a custom PR body"
    );
    let head = format!("refs/heads/{branch}");
    let upstream = git_command(
        cwd,
        "git",
        &[
            "for-each-ref",
            "--format=%(upstream:remotename) %(upstream:remoteref)",
            &head,
        ],
    )
    .await?;
    let tracking = upstream.trim().split_once(' ');
    let remote = tracking.map_or(default_remote, |(remote, _)| remote);
    ensure!(!remote.starts_with('-'), "invalid remote name");
    let remote_url = git_command(cwd, "git", &["remote", "get-url", remote]).await?;
    let repo = repository_url(remote_url.trim())
        .context("configure a GitHub remote for this branch first")?;
    let gh_repo = repo.trim_start_matches("https://");
    let gh = match git_command(cwd, "gh", &["--version"]).await {
        Ok(_) => true,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            false
        }
        Err(error) => return Err(error),
    };
    let remote_prefix = format!("refs/remotes/{remote}/");
    let remote_head = format!("{remote_prefix}HEAD");
    let local_default = git_command(cwd, "git", &["symbolic-ref", "--quiet", &remote_head])
        .await
        .unwrap_or_default();
    let base = if let Some(base) = local_default.trim().strip_prefix(&remote_prefix) {
        base.to_owned()
    } else if gh {
        git_command(
            cwd,
            "gh",
            &[
                "repo",
                "view",
                gh_repo,
                "--json",
                "defaultBranchRef",
                "--jq",
                ".defaultBranchRef.name",
            ],
        )
        .await?
        .trim()
        .to_owned()
    } else {
        let branches = git_command(
            cwd,
            "git",
            &["branch", "--list", "--format=%(refname:short)"],
        )
        .await?;
        ["main", "master", "trunk"]
            .into_iter()
            .find(|name| branches.lines().any(|branch| branch == *name))
            .context("set the default remote branch or install the GitHub CLI")?
            .to_owned()
    };
    ensure!(
        !base.is_empty() && branch != base,
        "switch to a feature branch to create a pull request"
    );
    let remote_ref = tracking.map_or(head.as_str(), |(_, reference)| reference);
    let remote_branch = remote_ref
        .strip_prefix("refs/heads/")
        .context("upstream must be a branch")?;
    ensure!(
        remote_branch != base && !remote_branch.is_empty() && !remote_branch.starts_with('-'),
        "the upstream must be a feature branch"
    );
    if let Some(message) = input
        .message
        .as_deref()
        .filter(|message| !message.trim().is_empty())
    {
        ensure!(message.len() <= 10_000, "commit message is too long");
        let root = git_command(cwd, "git", &["rev-parse", "--show-toplevel"]).await?;
        let root = Path::new(root.strip_suffix('\n').unwrap_or(&root)).canonicalize()?;
        ensure!(
            !home
                .canonicalize()
                .unwrap_or_else(|_| home.to_owned())
                .starts_with(&root),
            "the repository contains Freehand data; stage and commit your files separately"
        );
        git_command(cwd, "git", &["add", "--all"]).await?;
        git_command(cwd, "git", &["commit", "-m", message]).await?;
    }
    let ahead = if tracking.is_some() {
        git_command(cwd, "git", &["rev-list", "--count", "@{upstream}..HEAD"])
            .await?
            .trim()
            .parse::<u64>()?
            > 0
    } else {
        true
    };
    if ahead {
        push_branch(cwd, remote, &head, remote_ref, tracking.is_none()).await?;
    }
    if !gh {
        return Ok(compare_page(&repo, &base, remote_branch));
    }
    let mut args = vec![
        "pr",
        "create",
        "--repo",
        gh_repo,
        "--head",
        remote_branch,
        "--base",
        &base,
    ];
    if title.is_empty() {
        args.push("--fill");
    } else {
        args.extend(["--title", title, "--body", body]);
    }
    let output = git_command(cwd, "gh", &args).await?;
    let prefix = format!("{repo}/pull/");
    let url = output
        .split_whitespace()
        .rev()
        .find(|url| {
            url.get(..prefix.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(&prefix))
                && !url[prefix.len()..].is_empty()
                && url[prefix.len()..].bytes().all(|c| c.is_ascii_digit())
        })
        .context("GitHub CLI did not return a pull request URL")?;
    Ok(json!({"url":url,"created":true}))
}

async fn push_branch(
    cwd: &Path,
    remote: &str,
    head: &str,
    destination: &str,
    track: bool,
) -> Result<String> {
    let refspec = format!("{head}:{destination}");
    let mirror = format!("remote.{remote}.mirror=false");
    let mut args = vec![
        "-c",
        &mirror,
        "push",
        "--no-follow-tags",
        "--recurse-submodules=no",
        "--receive-pack=git-receive-pack",
    ];
    if track {
        args.push("--set-upstream");
    }
    args.extend(["--", remote, &refspec]);
    git_command(cwd, "git", &args).await
}

async fn git_command(cwd: &Path, program: &str, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&git_output(cwd, program, args, false).await?).into_owned())
}

async fn git_output(
    cwd: &Path,
    program: &str,
    args: &[&str],
    differences_only: bool,
) -> Result<Vec<u8>> {
    let mut cmd = Command::new(program);
    cmd.current_dir(cwd)
        .args(if program == "git" {
            &[
                "--literal-pathspecs",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.quotePath=false",
            ][..]
        } else {
            &[]
        })
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    for (name, _) in
        std::env::vars_os().filter(|(name, _)| name.to_string_lossy().starts_with("GIT_"))
    {
        cmd.env_remove(name);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GH_PROMPT_DISABLED", "1");
    let out = timeout(Duration::from_secs(60), cmd.output())
        .await
        .context("Git command timed out")??;
    if !(out.status.success() || differences_only && out.status.code() == Some(1)) {
        let text: String = String::from_utf8_lossy(&out.stderr)
            .trim()
            .chars()
            .take(2_000)
            .collect();
        anyhow::bail!("Git command failed: {text}");
    }
    Ok(out.stdout)
}

pub fn image_parts(item: &Value) -> impl Iterator<Item = (&str, &str)> {
    item["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| {
            let url = block["image_url"]
                .as_str()
                .or_else(|| block["image_url"]["url"].as_str());
            let (mime, data) = url
                .and_then(|url| url.strip_prefix("data:")?.split_once(";base64,"))
                .or_else(|| {
                    Some((
                        block["source"]["media_type"].as_str()?,
                        block["source"]["data"].as_str()?,
                    ))
                })?;
            matches!(
                mime,
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            )
            .then_some((mime, data))
        })
}

pub fn history(home: &Path, cwd: &Path, id: &str) -> Result<Value> {
    let selected = freehand_rs::session::find(home, cwd, Some(id))?;
    ensure!(
        selected.id == id && selected.cwd == cwd,
        "session is not in this workspace"
    );
    let dir = home.join("rust-sessions").join(id);
    let mut items =
        freehand_rs::context::history(&dir, &selected, freehand_rs::session::read_items(&dir)?)?;
    let mut messages = Vec::new();
    let mut available = 16_000_000;
    let start = items.len().saturating_sub(120);
    for mut item in items.drain(start..) {
        if available > 0 {
            freehand_rs::image_blobs::expand(&dir, std::slice::from_mut(&mut item));
        }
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

    #[tokio::test]
    async fn branch_actions_check_repository_names_before_push_or_pr_lookup() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        git_command(root, "git", &["init", "-q"]).await.unwrap();
        git_command(root, "git", &["config", "remote.-invalid.url", "local"])
            .await
            .unwrap();
        for (branch, reason) in [
            ("-invalid", "invalid branch name"),
            ("main", "invalid remote name"),
        ] {
            let reference = format!("refs/heads/{branch}");
            git_command(root, "git", &["symbolic-ref", "HEAD", &reference])
                .await
                .unwrap();
            for action in ["push", "view-pr", "create-pr"] {
                let input =
                    serde_json::from_value(json!({"action":action, "confirm":true})).unwrap();
                let err = git_action(root, root, input).await.unwrap_err();
                assert_eq!(err.to_string(), reason);
            }
        }
    }

    #[tokio::test]
    async fn push_confirms_one_branch_and_rejects_a_changed_target() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        for args in [
            vec!["init", "-b", "main"],
            vec!["init", "--bare", "other.git"],
            vec![
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.test",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "test",
            ],
            vec!["branch", "extra"],
            vec!["remote", "add", "origin", "other.git"],
            vec!["config", "remote.origin.push", "refs/heads/*:refs/heads/*"],
        ] {
            git_command(cwd, "git", &args).await.unwrap();
        }
        let call = |input| git_action(cwd, cwd, serde_json::from_value(input).unwrap());
        let plan = call(json!({"action":"push-target"})).await.unwrap();
        let push = json!({"action":"push","confirm":true,"target":plan["target"]});
        call(push.clone()).await.unwrap();
        let refs = git_command(cwd, "git", &["ls-remote", "--heads", "origin"])
            .await
            .unwrap();
        assert_eq!(refs.lines().count(), 1);
        assert!(refs.contains("refs/heads/main"));
        git_command(cwd, "git", &["checkout", "-b", "topic", "origin/main"])
            .await
            .unwrap();
        git_command(cwd, "git", &["config", "push.default", "upstream"])
            .await
            .unwrap();
        assert_eq!(
            call(json!({"action":"push-target"})).await.unwrap()["destination"],
            "main"
        );
        git_command(cwd, "git", &["config", "push.default", "simple"])
            .await
            .unwrap();
        let topic = call(json!({"action":"push-target"})).await.unwrap();
        assert_eq!(topic["destination"], "topic");
        call(json!({"action":"push","confirm":true,"target":topic["target"]}))
            .await
            .unwrap();
        assert_eq!(
            git_command(cwd, "git", &["config", "branch.topic.merge"])
                .await
                .unwrap()
                .trim(),
            "refs/heads/topic"
        );
        git_command(cwd, "git", &["checkout", "main"])
            .await
            .unwrap();
        git_command(
            cwd,
            "git",
            &["remote", "set-url", "origin", "elsewhere.git"],
        )
        .await
        .unwrap();
        assert!(
            call(push)
                .await
                .unwrap_err()
                .to_string()
                .contains("target changed")
        );
    }

    #[test]
    fn github_comparison_uses_only_the_repository_remote() {
        for remote in [
            "git@github.com:owner/repository.git",
            "https://github.com/owner/repository",
            "ssh://git@github.com/owner/repository.git",
        ] {
            assert_eq!(
                repository_url(remote).as_deref(),
                Some("https://github.com/owner/repository")
            );
        }
        for invalid in [
            "https://github.com/../repository",
            "https://github.com/owner/repository?query",
            "https://github.com.example/owner/repository",
            "https://user@example.test/owner/repository",
        ] {
            assert!(repository_url(invalid).is_none());
        }
        assert!(!remote_url_allowed("ext::any-transport"));
        assert!(!remote_url_allowed("https://user:secret@example.test/repo"));
        assert!(remote_url_allowed("git@github.com:owner/repository.git"));
    }

    #[tokio::test]
    async fn review_lists_workspace_changes_and_discards_only_unstaged_tracked_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let cwd = root.join("sub");
        fs::create_dir(&cwd).unwrap();
        let git = async |args: &[&str]| git_command(&root, "git", args).await.unwrap();
        git(&["init", "-b", "main"]).await;
        git(&["config", "user.email", "test@example.test"]).await;
        git(&["config", "user.name", "Test"]).await;
        git(&["config", "commit.gpgsign", "false"]).await;
        fs::write(root.join("outside.txt"), "base\n").unwrap();
        fs::write(cwd.join("one file.txt"), "base\n").unwrap();
        fs::write(cwd.join("two.txt"), "base\n").unwrap();
        git(&["add", "."]).await;
        git(&["commit", "-m", "base"]).await;
        fs::write(root.join("outside.txt"), "outside change\n").unwrap();
        fs::write(cwd.join("one file.txt"), "staged\n").unwrap();
        fs::write(cwd.join("two.txt"), "also staged\n").unwrap();
        let call = |value| git_action(&cwd, &root, serde_json::from_value(value).unwrap());
        let tracked = json!(["one file.txt", "two.txt"]);
        call(json!({"action":"stage","paths":tracked}))
            .await
            .unwrap();
        fs::write(cwd.join("one file.txt"), "worktree\n").unwrap();
        fs::write(cwd.join("-new.txt"), "new text\n").unwrap();
        let changes = call(json!({"action":"changes"})).await.unwrap();
        assert_eq!(
            changes["files"],
            json!([
                {"index":"M","worktree":"M","path":"one file.txt","from":null},
                {"index":"M","worktree":" ","path":"two.txt","from":null},
                {"index":"?","worktree":"?","path":"-new.txt","from":null},
            ])
        );
        for (path, staged, untracked, addition) in [
            ("one file.txt", true, false, "+staged"),
            ("one file.txt", false, false, "+worktree"),
            ("-new.txt", false, true, "+new text"),
        ] {
            let diff =
                call(json!({"action":"diff","path":path,"staged":staged,"untracked":untracked}))
                    .await
                    .unwrap();
            assert!(
                diff["status"].as_str().unwrap().contains(addition),
                "{diff}"
            );
        }
        assert!(
            call(json!({"action":"discard","paths":tracked}))
                .await
                .is_err()
        );
        assert!(
            call(json!({"action":"discard","confirm":true,"paths":["one file.txt","-new.txt"]}))
                .await
                .is_err()
        );
        assert!(
            call(json!({"action":"discard","confirm":true,"paths":["../outside.txt"]}))
                .await
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(cwd.join("one file.txt")).unwrap(),
            "worktree\n"
        );
        call(json!({"action":"discard","confirm":true,"paths":tracked}))
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(cwd.join("one file.txt")).unwrap(),
            "staged\n"
        );
        assert_eq!(git(&["show", ":sub/one file.txt"]).await, "staged\n");
        call(json!({"action":"unstage","paths":tracked}))
            .await
            .unwrap();
        assert_eq!(git(&["show", ":sub/one file.txt"]).await, "base\n");
        assert_eq!(
            fs::read_to_string(cwd.join("one file.txt")).unwrap(),
            "staged\n"
        );
    }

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
        let linked = home.join("worktrees/project/branch");
        fs::create_dir_all(&linked).unwrap();
        fs::write(linked.join("note.txt"), "linked worktree").unwrap();
        assert_eq!(
            preview(&linked, &home, "note.txt").unwrap()["text"],
            "linked worktree"
        );
        assert!(preview(&home, &home, "private").is_err());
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
