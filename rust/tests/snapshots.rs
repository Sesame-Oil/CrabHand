//! Use a real temporary Git workspace to check restore atomicity, per-file selection, and
//! recovery without depending on the developer's repository state.

#![cfg(unix)]
use freehand_rs::{
    config::{Config, Settings},
    session::Session,
    snapshots::{self, Pending},
};
use std::{fs, path::Path};

#[tokio::test]
async fn rewind_is_atomic_file_selection_is_consumed_and_force_is_recoverable() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("repo");
    fs::create_dir(&cwd).unwrap();
    let ctx = Session::create(
        &temp.path().join("state"),
        cwd.clone(),
        Config::new(Settings::default(), Settings::default(), false).unwrap(),
    )
    .unwrap();
    fs::write(cwd.join("one"), "one before\n").unwrap();
    fs::write(cwd.join("two"), "two before\n").unwrap();
    let first = Pending::start(&ctx, "first").await.unwrap();
    fs::write(cwd.join("one"), "one after\n").unwrap();
    let first = first.finish(&ctx).await.unwrap().unwrap();
    let second = Pending::start(&ctx, "second").await.unwrap();
    fs::write(cwd.join("two"), "two after\n").unwrap();
    fs::write(cwd.join("new"), "new\n").unwrap();
    second.finish(&ctx).await.unwrap().unwrap();
    fs::write(cwd.join("one"), "overlap\n").unwrap();
    let latest = snapshots::working_diff(&ctx, false, Path::new("two"))
        .await
        .unwrap();
    assert!(latest.contains("-two before\n+two after"));
    assert!(!latest.contains("diff --git a/one"));
    let entire = snapshots::working_diff(&ctx, true, Path::new(""))
        .await
        .unwrap();
    assert!(entire.contains("-one before\n+overlap"));
    assert!(entire.contains("-two before\n+two after"));
    assert!(
        snapshots::working_diff(&ctx, true, Path::new("../other"))
            .await
            .is_err()
    );
    assert!(
        snapshots::restore(&ctx, Some(&first), &[], false)
            .await
            .is_err()
    );
    assert_eq!(fs::read_to_string(cwd.join("two")).unwrap(), "two after\n");
    assert!(cwd.join("new").exists());
    snapshots::restore(&ctx, Some(&first), &["two".into()], false)
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(cwd.join("two")).unwrap(), "two before\n");
    assert!(cwd.join("new").exists());
    assert!(
        snapshots::restore(&ctx, Some(&first), &["two".into()], false)
            .await
            .is_err()
    );
    snapshots::restore(&ctx, Some(&first), &[], true)
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(cwd.join("one")).unwrap(), "one before\n");
    assert!(!cwd.join("new").exists());
    assert_eq!(snapshots::list(&ctx).unwrap().len(), 1);
    snapshots::undo(&ctx).await.unwrap();
    assert_eq!(fs::read_to_string(cwd.join("one")).unwrap(), "overlap\n");
    assert_eq!(fs::read_to_string(cwd.join("two")).unwrap(), "two before\n");
    assert!(cwd.join("new").exists());
}

#[tokio::test]
async fn preview_identifies_only_the_conflicting_file_and_fork_keeps_earlier_checkpoints() {
    use freehand_rs::{context, provider};
    use serde_json::json;
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("project");
    fs::create_dir(&cwd).unwrap();
    let mut ctx = Session::create(
        &temp.path().join("home"),
        cwd.clone(),
        Config::new(Settings::default(), Settings::default(), false).unwrap(),
    )
    .unwrap();
    let user =
        |label| provider::user_body(freehand_rs::config::Provider::OpenaiResponses, label, &[]);
    let middle = "padding\n".repeat(20);
    fs::write(cwd.join("a"), "base\n").unwrap();
    fs::write(cwd.join("b"), format!("base\n{middle}end\n")).unwrap();
    ctx.items.push(user("first"));
    ctx.save().unwrap();
    let first = Pending::start(&ctx, "first").await.unwrap();
    fs::write(cwd.join("a"), "agent\n").unwrap();
    fs::write(cwd.join("b"), format!("agent\n{middle}end\n")).unwrap();
    let first = first.finish(&ctx).await.unwrap().unwrap();
    ctx.items.push(user("second"));
    ctx.save().unwrap();
    let second = Pending::start(&ctx, "second").await.unwrap();
    fs::write(cwd.join("c"), "second\n").unwrap();
    second.finish(&ctx).await.unwrap();
    context::trim(&mut ctx, 1).unwrap();
    let fork = ctx.fork_after_turn(0).unwrap();
    assert_eq!(fork.history_items().unwrap(), vec![user("first")]);
    assert_eq!(
        snapshots::list(&fork)
            .unwrap()
            .iter()
            .map(|e| &e.id)
            .collect::<Vec<_>>(),
        vec![&first]
    );
    assert_eq!(snapshots::list(&ctx).unwrap().len(), 2);
    assert!(cwd.join("c").is_file());

    fs::write(cwd.join("a"), "person overlaps\n").unwrap();
    fs::write(cwd.join("b"), format!("agent\n{middle}person keeps\n")).unwrap();
    let preview =
        serde_json::to_value(snapshots::preview_restore(&ctx, &first).await.unwrap()).unwrap();
    assert_eq!(
        preview[0],
        json!({"path":"a","conflict":true,"keeps_edits":false,"blocked":false})
    );
    assert_eq!(
        preview[1],
        json!({"path":"b","conflict":false,"keeps_edits":true,"blocked":false})
    );
    snapshots::restore_selected(
        &ctx,
        Some(&first),
        &["a".into(), "b".into()],
        false,
        &["a".into()],
    )
    .await
    .unwrap();
    assert_eq!(fs::read_to_string(cwd.join("a")).unwrap(), "base\n");
    assert_eq!(
        fs::read_to_string(cwd.join("b")).unwrap(),
        format!("base\n{middle}person keeps\n")
    );
    let index = ctx.dir.join("snapshots.json");
    let retained = fs::read(&index).unwrap();
    fs::write(&index, "[]").unwrap();
    assert!(
        snapshots::put_back(&ctx)
            .await
            .unwrap_err()
            .to_string()
            .contains("new snapshots")
    );
    assert_eq!(fs::read_to_string(cwd.join("a")).unwrap(), "base\n");
    fs::write(&index, retained).unwrap();
    snapshots::put_back(&ctx).await.unwrap();
    assert_eq!(
        fs::read_to_string(cwd.join("a")).unwrap(),
        "person overlaps\n"
    );
}

#[tokio::test]
#[ignore = "local timing only: run in release mode without other tests"]
async fn measure_snapshot_capture() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("repo");
    fs::create_dir(&cwd).unwrap();
    let ctx = Session::create(
        &temp.path().join("state"),
        cwd.clone(),
        Config::new(Settings::default(), Settings::default(), false).unwrap(),
    )
    .unwrap();
    for dir in 0..100 {
        let sub = cwd.join(format!("module-{dir}"));
        fs::create_dir(&sub).unwrap();
        for file in 0..100 {
            fs::write(sub.join(format!("file-{file}")), format!("{dir}/{file}\n")).unwrap();
        }
    }
    drop(Pending::start(&ctx, "warmup").await.unwrap());
    let mut samples = [0; 5];
    for ms in &mut samples {
        let start = std::time::Instant::now();
        drop(Pending::start(&ctx, "measure").await.unwrap());
        *ms = start.elapsed().as_millis();
    }
    samples.sort_unstable();
    println!("10,000 files: {} ms", samples[2]);
}

#[tokio::test]
async fn capture_preserves_literal_paths_symlinks_and_exclusions() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("repo");
    fs::create_dir(&cwd).unwrap();
    let ctx = Session::create(
        &temp.path().join("state"),
        cwd.clone(),
        Config::new(Settings::default(), Settings::default(), false).unwrap(),
    )
    .unwrap();
    fs::write(cwd.join(".gitignore"), "ignored\n").unwrap();
    let pending = Pending::start(&ctx, "literal names").await.unwrap();
    for name in ["-dash", "a\nb", ":(glob)*", "spaces [1]", "ignored"] {
        fs::write(cwd.join(name), "text").unwrap();
    }
    fs::write(cwd.join("large"), vec![0; 10 * 1024 * 1024 + 1]).unwrap();
    symlink("ignored", cwd.join("link")).unwrap();
    let id = pending.finish(&ctx).await.unwrap().unwrap();
    assert_eq!(
        snapshots::changed_paths(&ctx, &id).await.unwrap(),
        ["-dash", ":(glob)*", "a\nb", "link", "spaces [1]"]
    );
    snapshots::undo(&ctx).await.unwrap();
    assert!(!cwd.join("link").is_symlink());
    assert!(!cwd.join("a\nb").exists());
    assert!(cwd.join("ignored").exists());
    assert!(cwd.join("large").exists());
}

#[tokio::test]
async fn ignore_changes_and_new_occupants_survive_undo() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    fs::create_dir(&cwd).unwrap();
    let cfg = Config::new(Settings::default(), Settings::default(), false).unwrap();
    let ctx = Session::create(&tmp.path().join("home"), cwd.clone(), cfg).unwrap();
    fs::write(cwd.join(".gitignore"), "private/\n").unwrap();
    fs::create_dir(cwd.join("private")).unwrap();
    fs::write(cwd.join("private/keep"), "mine").unwrap();
    let pending = Pending::start(&ctx, "ignore").await.unwrap();
    fs::remove_file(cwd.join(".gitignore")).unwrap();
    fs::write(cwd.join("download.part"), "partial").unwrap();
    fs::write(cwd.join("medium"), vec![0; 2 * 1024 * 1024]).unwrap();
    pending.finish(&ctx).await.unwrap();
    snapshots::undo(&ctx).await.unwrap();
    assert!(cwd.join("private/keep").exists());
    assert!(cwd.join("download.part").exists());
    assert!(!cwd.join("medium").exists());
    let file = cwd.join("deleted");
    fs::write(&file, "old").unwrap();
    let pending = Pending::start(&ctx, "remove").await.unwrap();
    fs::remove_file(&file).unwrap();
    pending.finish(&ctx).await.unwrap();
    fs::write(&file, "replacement").unwrap();
    assert!(snapshots::restore(&ctx, None, &[], true).await.is_err());
    assert_eq!(fs::read_to_string(&file).unwrap(), "replacement");
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    assert!(snapshots::restore(&ctx, None, &[], true).await.is_err());
    assert!(file.is_dir());
}

#[tokio::test]
async fn gc_reclaims_expired_refs_but_keeps_shared_trees() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir(&cwd).unwrap();
    let cfg = Config::new(Settings::default(), Settings::default(), false).unwrap();
    let old = Session::create(&home, cwd.clone(), cfg.clone()).unwrap();
    let edit = Pending::start(&old, "first").await.unwrap();
    fs::write(cwd.join("file"), "shared").unwrap();
    edit.finish(&old).await.unwrap();
    let dir = old.dir.clone();
    drop(old);
    let active = Session::create(&home, cwd.clone(), cfg).unwrap();
    let edit = Pending::start(&active, "second").await.unwrap();
    fs::write(cwd.join("file"), "later").unwrap();
    edit.finish(&active).await.unwrap();
    for name in ["session.json", "snapshots.json"] {
        let path = dir.join(name);
        let mut data: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        if name == "session.json" {
            data["updated"] = 1.into();
        } else {
            data[0]["time"] = 1.into();
        }
        fs::write(path, data.to_string()).unwrap();
    }
    assert_eq!(
        snapshots::collect_unused(&home, &cwd, true).await.unwrap(),
        1
    );
    assert!(dir.join("snapshots.json").exists());
    assert_eq!(
        snapshots::collect_unused(&home, &cwd, false).await.unwrap(),
        1
    );
    assert!(!dir.join("snapshots.json").exists());
    snapshots::undo(&active).await.unwrap();
    assert_eq!(fs::read_to_string(cwd.join("file")).unwrap(), "shared");
}

#[tokio::test]
async fn oversized_turn_does_not_offer_partial_undo() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    fs::create_dir(&cwd).unwrap();
    let cfg = Config::new(Settings::default(), Settings::default(), false).unwrap();
    let session = Session::create(&tmp.path().join("home"), cwd.clone(), cfg).unwrap();
    fs::write(cwd.join("initial"), "start").unwrap();
    let pending = Pending::start(&session, "budget").await.unwrap();
    for n in 0..10 {
        fs::File::create(cwd.join(n.to_string()))
            .unwrap()
            .set_len(10 * 1024 * 1024)
            .unwrap();
    }
    let error = pending.finish(&session).await.unwrap_err();
    assert!(error.to_string().contains("100 MiB"));
    assert!(snapshots::list(&session).unwrap().is_empty());
}
