//! Use temporary repositories to verify that worktree operations preserve dirty files and
//! abort only merges initiated by CrabHand.

use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Repo {
    root: PathBuf,
    home: PathBuf,
}

impl Repo {
    fn new(sandbox: &Path) -> Self {
        let repo = Self {
            root: sandbox.join("project with spaces"),
            home: sandbox.join("home"),
        };
        fs::create_dir_all(&repo.root).unwrap();
        repo.git(&repo.root, &["init", "--initial-branch=main"]);
        repo.git(&repo.root, &["config", "user.name", "Test Author"]);
        repo.git(&repo.root, &["config", "user.email", "author@example.test"]);
        repo.commit(&repo.root, "initial");
        repo
    }

    fn command(&self, exe: &str, cwd: &Path) -> Command {
        let mut cmd = Command::new(exe);
        cmd.current_dir(cwd)
            .env("FREEHAND_HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.home.join("unconfigured-git"));
        cmd
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        stdout(self.command("git", cwd).args(args).output().unwrap())
            .trim()
            .to_owned()
    }

    fn commit(&self, cwd: &Path, text: &str) {
        fs::write(cwd.join("file.txt"), text).unwrap();
        self.git(cwd, &["add", "--", "file.txt"]);
        self.git(cwd, &["commit", "-m", text]);
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_crabhand"), cwd)
            .arg("worktree")
            .args(args)
            .output()
            .unwrap()
    }
}

fn stdout(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn create_and_merge_leave_dirty_worktree_untouched() {
    let temp = tempfile::tempdir().unwrap();
    let repo = Repo::new(temp.path());
    let output = stdout(repo.run(&repo.root, &["new", "feature/notes", "--base", "main"]));
    let linked = Path::new(output.trim());
    assert!(linked.starts_with(repo.home.canonicalize().unwrap()));
    assert_eq!(
        repo.git(linked, &["branch", "--show-current"]),
        "feature/notes"
    );
    assert_eq!(repo.git(&repo.root, &["branch", "--show-current"]), "main");
    assert!(
        !repo
            .run(&repo.root, &["new", "feature/notes"])
            .status
            .success()
    );
    repo.commit(linked, "feature");
    fs::write(repo.root.join("file.txt"), "local edits").unwrap();
    assert!(!repo.run(linked, &["merge-back"]).status.success());
    assert_eq!(
        fs::read_to_string(repo.root.join("file.txt")).unwrap(),
        "local edits"
    );
    repo.git(&repo.root, &["restore", "--", "file.txt"]);
    let result: Value = serde_json::from_str(&stdout(repo.run(linked, &["merge-back"]))).unwrap();
    assert_eq!(result["into"], "main");
    assert_eq!(result["branch"], "feature/notes");
    assert_eq!(
        fs::read_to_string(repo.root.join("file.txt")).unwrap(),
        "feature"
    );
    let remove = || repo.run(&repo.root, &["remove", linked.to_str().unwrap(), "--yes"]);
    fs::write(linked.join("new file.txt"), "keep me").unwrap();
    assert!(!remove().status.success());
    assert!(linked.join("new file.txt").exists());
    fs::remove_file(linked.join("new file.txt")).unwrap();
    let config =
        freehand_rs::config::Config::new(Default::default(), Default::default(), false).unwrap();
    let session =
        freehand_rs::session::Session::create(&repo.home, linked.to_owned(), config).unwrap();
    assert!(!remove().status.success());
    session.trash().unwrap();
    assert!(remove().status.success());
    assert!(!linked.exists());
}

#[test]
fn conflict_aborts_only_the_merge_started_by_freehand() {
    let temp = tempfile::tempdir().unwrap();
    let repo = Repo::new(temp.path());
    let output = stdout(repo.run(&repo.root, &["new", "conflict"]));
    let linked = Path::new(output.trim());
    repo.commit(linked, "topic");
    repo.commit(&repo.root, "main");
    let before = repo.git(&repo.root, &["rev-parse", "HEAD"]);
    let out = repo.run(linked, &["merge-back"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("was aborted"));
    assert_eq!(before, repo.git(&repo.root, &["rev-parse", "HEAD"]));
    assert!(repo.git(&repo.root, &["status", "--porcelain"]).is_empty());

    let out = repo
        .command("git", &repo.root)
        .args(["merge", "conflict"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let in_progress = repo.git(&repo.root, &["rev-parse", "MERGE_HEAD"]);
    assert!(!repo.run(linked, &["merge-back"]).status.success());
    assert_eq!(
        repo.git(&repo.root, &["rev-parse", "MERGE_HEAD"]),
        in_progress
    );
}
