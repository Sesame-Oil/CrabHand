//! Session storage compatibility and local performance measurements. All data lives in a temporary home.
use freehand_rs::{
    config::Config,
    session::{self, Session},
};
use serde_json::{Value, json};
use std::{fs, hint::black_box, io::Write, path::Path, process::Command, time::Instant};

fn new_session(home: &Path) -> Session {
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    Session::create(home, home.to_owned(), cfg).unwrap()
}

fn metadata(home: &Path, id: &str, cwd: &Path, updated: usize) {
    let dir = home.join("rust-sessions").join(id);
    fs::create_dir_all(&dir).unwrap();
    let info = json!({"id":id,"cwd":cwd,"created":1,"updated":updated,"status":"done","calls":0});
    fs::write(dir.join("session.json"), info.to_string()).unwrap();
}

fn measure<T>(label: &str, iterations: u32, mut action: impl FnMut() -> T) {
    black_box(action());
    let mut times = [0; 11];
    for elapsed in &mut times {
        let start = Instant::now();
        for _ in 0..iterations {
            black_box(action());
        }
        *elapsed = start.elapsed().as_nanos() / u128::from(iterations);
    }
    times.sort_unstable();
    println!("{label}: {} ns", times[5]);
}

#[test]
#[ignore = "manual release benchmark; run alone with --ignored --nocapture"]
fn measure_session_storage() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let mut s = new_session(home);
    let id = s.info.id.clone();
    for index in 1..512 {
        metadata(home, &format!("1700000000-{index:032x}"), home, index);
    }
    for (kind, key) in [("exact", id.as_str()), ("prefix", &id[..22])] {
        measure(kind, 4, || {
            let row = session::find(home, home, Some(key)).unwrap();
            assert_eq!(row.id, id);
        });
    }
    let text = "한글 output sample\n".repeat(24);
    s.items = (0..2048)
        .map(|i| {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            json!({"role":role,"content":[{"type":"text","text":text}]})
        })
        .collect();
    let body = json!({"model":"example","messages":s.items});
    println!(
        "request bytes: {}",
        serde_json::to_vec(&body).unwrap().len()
    );
    measure("save", 1, || s.save().unwrap());
    measure("request_trace", 1, || {
        s.request_trace(1, &body, "turn").unwrap()
    });
    let info = s.info.clone();
    drop(s);
    measure("open", 1, || Session::open(home, info.clone()).unwrap());
}

#[test]
#[ignore = "manual release benchmark; isolated CLI and synthetic trace"]
fn measure_trace_stats() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let home = root.join("app");
    let s = new_session(&home);
    let item = json!({"role":"user","content":"한글 sample\n".repeat(24)});
    let request = json!({"type":"request","body":{"messages":vec![item; 1024]}}).to_string();
    let response = json!({"type":"response","model":"local","usage":{"input_tokens":123}});
    let mut trace = fs::File::create(s.dir.join("trace.jsonl")).unwrap();
    for _ in 0..64 {
        writeln!(trace, "{request}\n{response}").unwrap();
    }
    println!("trace bytes: {}", trace.metadata().unwrap().len());
    drop(trace);
    drop(s);
    measure("stats CLI", 1, || {
        let result = Command::new(env!("CARGO_BIN_EXE_crabhand"))
            .current_dir(&home)
            .env("HOME", root)
            .env("USERPROFILE", root)
            .env("FREEHAND_HOME", &home)
            .args(["stats", "--all"])
            .output()
            .unwrap();
        assert!(result.status.success());
        let report: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(report["input_tokens"], 64 * 123);
    });
}

#[test]
fn lookup_prefers_exact_ids_and_only_counts_valid_directories() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let other = home.join("elsewhere");
    metadata(home, "a", &other, 1);
    metadata(home, "abc", home, 2);
    metadata(home, "abd", home, 3);
    metadata(home, "abx-bad", home, 4);
    let sessions = home.join("rust-sessions");
    fs::rename(sessions.join("abx-bad"), sessions.join("abc-wrong-id")).unwrap();
    fs::create_dir(sessions.join("abc-invalid")).unwrap();
    fs::write(sessions.join("abc-invalid/session.json"), "{").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(sessions.join("abd"), sessions.join("abc-symlink")).unwrap();
    let find = |prefix| session::find(home, home, Some(prefix)).map(|info| info.id);
    assert_eq!(find("a").unwrap(), "a");
    assert_eq!(find("abc").unwrap(), "abc");
    assert!(
        find("ab")
            .unwrap_err()
            .to_string()
            .contains("more than one")
    );
    assert!(find("abc-").is_err());
    assert!(find("../rust-sessions/a").is_err());
    assert_eq!(session::find(home, home, None).unwrap().id, "abd");
    assert_eq!(session::find(home, &other, None).unwrap().id, "a");
    fs::remove_dir_all(sessions.join("abc")).unwrap();
    assert_eq!(find("ab").unwrap(), "abd");
}

#[test]
fn stored_transcript_and_buffered_trace_keep_legacy_bytes_and_hashes() {
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let mut s = new_session(root.path());
    let body = json!({"content":"\n한글 \"\\🦀".repeat(8192), "extra":[null,0.75,true]});
    s.items = vec![body.clone()];
    s.save().unwrap();
    let old_hash = |v: &Value| format!("{:x}", Sha256::digest(serde_json::to_vec(v).unwrap()));
    assert_eq!(
        serde_json::to_value(&s.info).unwrap()["transcript_hash"],
        old_hash(&json!(s.items))
    );
    let expected = serde_json::to_vec_pretty(&json!({"items":s.items})).unwrap();
    assert_eq!(fs::read(s.dir.join("transcript.json")).unwrap(), expected);
    let path = s.dir.join("trace.jsonl");
    s.request_trace(2, &body, "turn").unwrap();
    let request =
        json!({"body":body,"type":"request","purpose":"turn","call":2,"sha256":old_hash(&body)});
    assert_eq!(fs::read_to_string(&path).unwrap(), format!("{request}\n"));
    let response = json!({"type":"response","call":2});
    s.trace(&response).unwrap();
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        format!("{request}\n{response}\n")
    );
}

#[test]
fn trace_cli_counts_only_requests_and_checks_trailing_records() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let s = new_session(home);
    let id = s.info.id.clone();
    let file = s.dir.join("trace.jsonl");
    s.trace(&json!({"type":"request","body":{"old":true}}))
        .unwrap();
    s.trace(&json!({"type":"response"})).unwrap();
    s.request_trace(8, &json!({"new":true}), "turn").unwrap();
    drop(s);
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_crabhand"))
            .current_dir(home)
            .env("FREEHAND_HOME", home)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .arg("trace")
            .arg(&id)
            .args(args)
            .output()
            .unwrap()
    };
    let verified = run(&["--verify"]);
    assert!(verified.status.success());
    assert!(String::from_utf8_lossy(&verified.stdout).contains("Verified 1 requests. 1 older"));
    let result = run(&["--request", "2"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stdout).unwrap(),
        json!({"new":true})
    );
    assert!(!run(&["--request", "0"]).status.success());
    let mut append = fs::OpenOptions::new().append(true).open(file).unwrap();
    writeln!(append, "{}", json!({"type":"request","sha256":"wrong"})).unwrap();
    let invalid = run(&["--verify"]);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("request 3 differs"));
    writeln!(append, "{{").unwrap();
    let damaged = run(&["--request", "1"]);
    assert!(!damaged.status.success());
    assert!(damaged.stdout.is_empty());
}

#[test]
fn missing_counters_recover_output_numbers_and_keep_spending_unknown() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let s = new_session(home);
    let dir = s.dir.clone();
    let mut raw = serde_json::to_value(&s.info).unwrap();
    raw.as_object_mut().unwrap().remove("calls");
    raw.as_object_mut().unwrap().remove("usage");
    s.request_trace(8, &json!({}), "turn").unwrap();
    drop(s);
    fs::create_dir_all(dir.join("outputs")).unwrap();
    fs::write(dir.join("outputs/6-1.txt"), "original").unwrap();
    session::write_json(&dir.join("session.json"), &raw).unwrap();
    let s = Session::open(home, session::find(home, home, None).unwrap()).unwrap();
    assert_eq!(s.info.calls, 8);
    assert!(s.info.usage.unpriced_calls > 0);
    drop(s);
    fs::write(dir.join("outputs/11-2.txt"), "later").unwrap();
    let s = Session::open(home, session::find(home, home, None).unwrap()).unwrap();
    assert_eq!(s.info.calls, 11);
}

#[test]
fn broken_transcript_reopens_from_valid_backup_only() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let s = new_session(home);
    let dir = s.dir.clone();
    drop(s);
    fs::write(dir.join("transcript.json"), "{").unwrap();
    let backup = dir.join("transcript.last_good.json");
    session::write_json(&backup, &json!([1])).unwrap();
    let open = || Session::open(home, session::find(home, home, None).unwrap());
    assert!(open().is_err());
    let items = vec![json!({"role":"user", "content":"saved"})];
    session::write_json(&backup, &items).unwrap();
    let mut recovered = open().unwrap();
    recovered.reload_items().unwrap();
    assert_eq!(recovered.items, items);
    assert!(fs::read_dir(dir).unwrap().flatten().any(|e| {
        e.file_name()
            .to_string_lossy()
            .starts_with("transcript.damaged-")
    }));
}
