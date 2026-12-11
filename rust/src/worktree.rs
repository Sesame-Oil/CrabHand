//! Lifecycle for linked Git worktrees. Check repository state around creation, merge, and
//! removal so a convenience command does not discard unrelated local work.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{process::Command, time::timeout};
use uuid::Uuid;

async fn run<const N: usize>(cwd: &Path, args: [&OsStr; N]) -> Result<Output> {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .env("GIT_TERMINAL_PROMPT", "0");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
    ] {
        cmd.env_remove(key);
    }
    timeout(Duration::from_secs(120), cmd.output())
        .await
        .context("Git command timed out")?
        .context("could not run Git")
}

fn successful(output: Output) -> Result<String> {
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        let message: String = error.trim().chars().take(2000).collect();
        bail!("Git failed ({}): {message}", output.status);
    }
    String::from_utf8(output.stdout).context("Git output is not UTF-8")
}

async fn git<const N: usize>(cwd: &Path, args: [&str; N]) -> Result<String> {
    successful(run(cwd, args.map(OsStr::new)).await?)
}

async fn root(cwd: &Path) -> Result<PathBuf> {
    let path = git(cwd, ["rev-parse", "--show-toplevel"])
        .await
        .context("not a Git worktree")?;
    Path::new(path.trim_end_matches(['\r', '\n']))
        .canonicalize()
        .context("resolve Git worktree")
}

fn slug(name: &str) -> String {
    name.chars()
        .take(60)
        .map(|c| {
            if c.is_ascii_alphanumeric() || "_-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect()
}

pub async fn create(home: &Path, cwd: &Path, branch: &str, base: Option<&str>) -> Result<PathBuf> {
    let root = root(cwd).await?;
    let branch = branch.trim();
    ensure!(
        !branch.is_empty() && branch.len() <= 200 && !branch.starts_with('-'),
        "invalid branch name"
    );
    git(&root, ["check-ref-format", &format!("refs/heads/{branch}")])
        .await
        .context("invalid branch name")?;
    let base = base.unwrap_or("HEAD");
    let commit = git(
        &root,
        [
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{base}^{{commit}}"),
        ],
    )
    .await
    .context("base does not identify a commit")?;
    let repo = slug(
        &root
            .file_name()
            .unwrap_or_else(|| OsStr::new("repository"))
            .to_string_lossy(),
    );
    let parent = home.join("worktrees").join(repo);
    crate::session::private_dir(&parent)?;
    let path = parent
        .canonicalize()?
        .join(format!("{}-{}", slug(branch), Uuid::new_v4().simple()));
    successful(
        run(
            &root,
            [
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("-b"),
                OsStr::new(branch),
                OsStr::new("--"),
                path.as_os_str(),
                OsStr::new(commit.trim()),
            ],
        )
        .await?,
    )?;
    path.canonicalize().context("resolve new worktree")
}

async fn branch(root: &Path) -> Result<String> {
    let branch = git(root, ["symbolic-ref", "--quiet", "--short", "HEAD"])
        .await
        .context("not on a branch")?;
    Ok(branch.trim_end_matches(['\r', '\n']).into())
}

async fn git_path(root: &Path, marker: &str) -> Result<PathBuf> {
    let path = git(
        root,
        ["rev-parse", "--path-format=absolute", "--git-path", marker],
    )
    .await?;
    Ok(PathBuf::from(path.trim_end_matches(['\r', '\n'])))
}

async fn clean(root: &Path) -> Result<()> {
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
    ] {
        ensure!(
            !git_path(root, marker).await?.try_exists()?,
            "finish the Git operation already in progress in {}",
            root.display()
        );
    }
    let changes = git(root, ["status", "--porcelain=v1", "--untracked-files=no"]).await?;
    ensure!(
        changes.is_empty(),
        "commit or stash tracked changes in {} first",
        root.display()
    );
    Ok(())
}

// Check the worktrees before merging because a failed convenience operation must not absorb unrelated edits.
pub async fn merge_back(cwd: &Path) -> Result<Value> {
    let current = root(cwd).await?;
    let worktrees = git(&current, ["worktree", "list", "--porcelain", "-z"]).await?;
    let first = worktrees
        .split('\0')
        .next()
        .and_then(|line| line.strip_prefix("worktree "))
        .context("no main Git worktree found")?;
    let main = Path::new(first)
        .canonicalize()
        .context("resolve main Git worktree")?;
    ensure!(
        main != current,
        "this directory is not in a linked worktree"
    );
    ensure!(
        root(&main).await? == main,
        "main Git worktree is unavailable"
    );
    let lock =
        crate::session::private_file(&git_path(&main, "freehand-rs-worktree.lock").await?, false)?;
    fs2::FileExt::try_lock_exclusive(&lock)
        .context("another Freehand process is merging into the main worktree")?;
    let source = branch(&current).await?;
    let target = branch(&main).await?;
    ensure!(
        source != target,
        "the main worktree already has this branch checked out"
    );
    clean(&current).await?;
    clean(&main).await?;
    let source_ref = format!("refs/heads/{source}");
    let source_commit = git(&current, ["rev-parse", "--verify", &source_ref]).await?;
    let output = run(
        &main,
        ["merge", "--no-ff", "--no-edit", "--", &source_ref].map(OsStr::new),
    )
    .await?;
    let output = match successful(output) {
        Ok(output) => output,
        Err(error) => {
            let merging = run(
                &main,
                ["rev-parse", "--verify", "--quiet", "MERGE_HEAD"].map(OsStr::new),
            )
            .await?;
            if merging.status.success() && merging.stdout == source_commit.as_bytes() {
                git(&main, ["merge", "--abort"])
                    .await
                    .context("merge failed and could not be aborted")?;
                bail!("merge into {target} failed and was aborted: {error}");
            }
            return Err(error).with_context(|| format!("merge into {target} failed"));
        }
    };
    Ok(json!({"output":output, "into":target, "main":main, "branch":source}))
}

pub async fn remove(home: &Path, cwd: &Path, target: &Path) -> Result<()> {
    let cwd = root(cwd).await?;
    let target = target
        .canonicalize()
        .context("resolve worktree to remove")?;
    ensure!(cwd != target, "choose a different worktree");
    ensure!(
        crate::session::list(home, Some(&target))?.is_empty(),
        "move the worktree's sessions to Trash first"
    );
    let listing = git(&cwd, ["worktree", "list", "--porcelain", "-z"]).await?;
    ensure!(
        listing
            .split('\0')
            .skip(1)
            .filter_map(|entry| entry.strip_prefix("worktree "))
            .any(|path| Path::new(path)
                .canonicalize()
                .is_ok_and(|path| path == target)),
        "unknown linked worktree"
    );
    let dirty = git(
        &target,
        [
            "status",
            "--porcelain",
            "--ignored",
            "--untracked-files=all",
        ],
    )
    .await?;
    ensure!(
        dirty.is_empty(),
        "worktree has modified, untracked, or ignored files"
    );
    successful(
        run(
            &cwd,
            [
                OsStr::new("worktree"),
                OsStr::new("remove"),
                OsStr::new("--"),
                target.as_os_str(),
            ],
        )
        .await?,
    )?;
    Ok(())
}
