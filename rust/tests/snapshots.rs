#![cfg(unix)]
use freehand_rs::{
    config::{Config, Settings},
    session::Session,
    snapshots::{self, Pending},
};
use std::fs;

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
