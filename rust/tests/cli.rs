//! Cross the executable boundary to test exit codes, emitted events, and durable session changes.
//! Provider replies are scripted on loopback so failures and retries can be checked deterministically.

use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Server {
    url: String,
    task: thread::JoinHandle<Vec<Value>>,
}

fn request(connection: &mut TcpStream) -> (String, Value) {
    read_request(connection, |_| {})
}

fn read_request(connection: &mut TcpStream, mut inspect: impl FnMut(&str)) -> (String, Value) {
    // Windows inherits the listener's nonblocking mode; the reader relies on the timeout below.
    connection.set_nonblocking(false).unwrap();
    connection
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut br = BufReader::new(connection);
    let mut method = String::new();
    br.read_line(&mut method).unwrap();
    let mut len = 0;
    loop {
        let mut line = String::new();
        br.read_line(&mut line).unwrap();
        if line.trim().is_empty() {
            break;
        }
        inspect(&line);
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            len = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; len];
    br.read_exact(&mut body).unwrap();
    (
        method,
        serde_json::from_slice(&body).unwrap_or_else(|_| json!(String::from_utf8_lossy(&body))),
    )
}

fn reply(connection: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    write!(
        connection,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
        Connection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn server(expected_path: &str, replies: Vec<(&'static str, &'static str, String)>) -> Server {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let expected_path = format!("POST {expected_path}");
    let task = thread::spawn(move || {
        let mut requests = vec![];
        let until = Instant::now() + Duration::from_secs(10);
        for (status, content_type, body) in replies {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until =>
                    {
                        thread::sleep(Duration::from_millis(10))
                    }
                    Err(e) => panic!("mock server did not get expected request: {e}"),
                }
            };
            let (method, data) = request(&mut stream);
            assert!(
                method.starts_with(&expected_path),
                "actual request: {method}"
            );
            requests.push(data);
            reply(&mut stream, status, content_type, &body);
        }
        requests
    });
    Server { url, task }
}

fn cmd(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_crabhand"));
    cmd.current_dir(dir)
        .env("FREEHAND_HOME", dir.join("home"))
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("FREEHAND_AUTH_BASE")
        .env("NO_PROXY", "127.0.0.1");
    cmd
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| format!("data: {e}\r\n\r\n"))
        .collect()
}

#[test]
fn cli_reports_the_crabhand_name() {
    let temp = tempfile::tempdir().unwrap();
    let version = cmd(temp.path()).arg("--version").output().unwrap();
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8(version.stdout).unwrap().trim(),
        concat!("crabhand ", env!("CARGO_PKG_VERSION")),
    );
}

fn responses(item: Value) -> String {
    sse(&[
        json!({"type":"response.output_item.done", "output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"status":"completed","output":[],"usage":{"input_tokens":7,"output_tokens":3}}}),
    ])
}

#[test]
fn cli_rejects_empty_tasks_and_unknown_session_ids_without_creating_sessions() {
    let temp = tempfile::tempdir().unwrap();
    for task in ["", "  ", "-"] {
        let output = cmd(temp.path())
            .args(["--auth", "none", "-p", task, "--json"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("No task"));
    }
    let output = cmd(temp.path())
        .args(["--resume", "missing-session", "-p", "hello"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("crabhand sessions --all"));
    assert!(!temp.path().join("home/rust-sessions").exists());
}

#[test]
fn cli_print_reads_stdin_and_resumes_the_latest_session_without_prompting() {
    let temp = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        ["first answer", "second answer", "third answer"]
            .map(|answer| ("200 OK", "text/event-stream", responses(message(answer))))
            .into(),
    );
    let mut child = cmd(temp.path())
        .args([
            "--api-base",
            &mock.url,
            "--auth",
            "none",
            "-c",
            "-p",
            " - ",
            "--json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            b"first from stdin
",
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let events = |out: std::process::Output| {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    assert!(String::from_utf8_lossy(&output.stderr).contains("starting a new one"));
    let first = events(output);
    assert_eq!(first[0]["resumed"], false);
    assert_eq!(first.last().unwrap()["summary"], "first answer");
    for (selector, task, answer) in [
        ("--resume", "second task", "second answer"),
        ("--continue", "third task", "third answer"),
    ] {
        let mut invocation = cmd(temp.path());
        if selector == "--resume" {
            invocation.args([
                "--model",
                "temporary",
                "--provider",
                "anthropic",
                "--api-base",
                "http://127.0.0.1:1/v1",
                "--api-key-env",
                "OTHER",
                "--auth",
                "api-key",
            ]);
        }
        let output = invocation
            .args([selector, "-p", task, "--json"])
            .output()
            .unwrap();
        if selector == "--resume" {
            assert!(String::from_utf8_lossy(&output.stderr).contains(
                "Ignored for a resumed session: --provider, --api-base, --api-key-env, --auth."
            ));
        }
        let continued = events(output);
        assert_eq!(continued[0]["id"], first[0]["id"]);
        assert_eq!(continued[0]["resumed"], true);
        assert_eq!(continued.last().unwrap()["status"], "replied");
        assert_eq!(continued.last().unwrap()["summary"], answer);
    }
    let requests = mock.task.join().unwrap();
    assert_eq!(requests[1]["model"], "temporary");
    assert_eq!(requests[2]["model"], requests[0]["model"]);
    let users: Vec<_> = requests[2]["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["role"] == "user")
        .map(|item| {
            freehand_rs::instructions::user_text(item["content"][0]["text"].as_str().unwrap())
        })
        .collect();
    assert_eq!(users, ["first from stdin", "second task", "third task"]);
}

#[test]
fn cli_sessions_reports_empty_lists() {
    let temp = tempfile::tempdir().unwrap();
    for (args, expected) in [
        (&["sessions"][..], "No sessions here yet."),
        (&["sessions", "--all"][..], "No sessions yet."),
    ] {
        let output = cmd(temp.path()).args(args).output().unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    }
}

#[test]
fn cli_sessions_export_selects_html_by_extension() {
    use freehand_rs::{config::Config, session::Session};

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut session = Session::create(&home, temp.path().canonicalize().unwrap(), cfg).unwrap();
    session.items.push(message("<example>"));
    session.save().unwrap();
    let id = session.info.id.clone();
    drop(session);

    for (name, html) in [
        ("notes.html", true),
        ("notes.HTM", true),
        ("notes.HTML", true),
        ("notes.md", false),
    ] {
        let out = cmd(temp.path())
            .args(["sessions", "export", &id, "-o", name])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            format!("Exported to {name}")
        );
        let text = std::fs::read_to_string(temp.path().join(name)).unwrap();
        assert_eq!(text.starts_with("<!doctype html>"), html);
        assert!(text.contains(if html { "&lt;example&gt;" } else { "<example>" }));
    }
}

#[test]
fn session_login_and_logout_keep_secret_input_out_of_the_conversation() {
    let temp = tempfile::tempdir().unwrap();
    let run = |input: &str| {
        let mut child = cmd(temp.path())
            .arg("--line")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        [out.stdout, out.stderr].concat()
    };
    let sentinel = "offline-input-that-must-not-be-echoed";
    let output = String::from_utf8(run(&format!("/login openai\n{sentinel}\n/quit\n"))).unwrap();
    assert!(output.contains("API key saved"));
    assert!(!output.contains(sentinel));
    let status = || {
        let out = cmd(temp.path()).arg("status").output().unwrap();
        assert!(out.status.success());
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(status()["api_keys_saved"], json!(["OPENAI_API_KEY"]));
    let output = String::from_utf8(run("/logout\n/quit\n")).unwrap();
    assert!(output.contains("Removed saved credentials"));
    assert_eq!(status()["api_keys_saved"], json!([]));
    let dir = temp.path().join("home/rust-sessions");
    for row in std::fs::read_dir(dir).unwrap() {
        let transcript = std::fs::read(row.unwrap().path().join("transcript.json")).unwrap();
        assert!(!String::from_utf8_lossy(&transcript).contains(sentinel));
    }
}

#[test]
fn native_resume_switches_provider_and_preserves_tool_history() {
    let home = tempfile::tempdir().unwrap();
    let first = server(
        "/v1/responses",
        vec![
            (
                "200 OK",
                "text/event-stream",
                responses(json!({"type":"function_call","call_id":"call_first",
            "name":"bash","arguments":r#"{"command":"echo result-42"}"#})),
            ),
            (
                "200 OK",
                "text/event-stream",
                responses(message("First reply")),
            ),
        ],
    );
    let output = cmd(home.path())
        .args([
            "--api-base",
            &first.url,
            "--auth",
            "none",
            "-p",
            "First question",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(first.task.join().unwrap().len(), 2);
    let sessions = home.path().join("home/rust-sessions");
    let dir = std::fs::read_dir(&sessions)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let response =
        json!({"content":[{"type":"text","text":"Second reply"}],"stop_reason":"end_turn"})
            .to_string();
    let second = server(
        "/v1/messages",
        vec![
            ("200 OK", "application/json", response.clone()),
            ("200 OK", "application/json", response),
        ],
    );
    let output = cmd(home.path())
        .args([
            "--continue",
            "--switch-connection",
            "--provider",
            "anthropic",
            "--api-base",
            &second.url,
            "--auth",
            "none",
            "--no-stream",
            "-p",
            "Second question",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = cmd(home.path())
        .args(["--continue", "--no-stream", "-p", "Third question"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = second.task.join().unwrap();
    let history = &calls[0]["messages"];
    assert_eq!(history[1]["content"][0]["type"], "tool_use");
    assert_eq!(history[2]["content"][0]["tool_use_id"], "call_first");
    assert!(
        history[2]["content"][0]["content"]
            .as_str()
            .unwrap()
            .contains("result-42")
    );
    assert!(calls[1]["messages"].to_string().contains("Second reply"));
    assert_eq!(std::fs::read_dir(sessions).unwrap().count(), 1);
    assert!(!dir.join("connection-change.json").exists());
}

fn message(text: &str) -> Value {
    json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]})
}

#[test]
fn api_rejected_edit_is_recovered_without_discarding_the_users_latest_message() {
    let temp = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        vec![
            (
                "200 OK",
                "text/event-stream",
                responses(message("accepted reply")),
            ),
            (
                "400 Bad Request",
                "application/json",
                json!({"error":{"message":"invalid message in edited transcript"}}).to_string(),
            ),
            (
                "200 OK",
                "text/event-stream",
                responses(message("recovered")),
            ),
        ],
    );
    let run = |args: &[&str]| {
        let out = cmd(temp.path()).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let initial = run(&[
        "--api-base",
        &mock.url,
        "--auth",
        "none",
        "-p",
        "first",
        "--json",
    ]);
    let event: Value = serde_json::from_str(initial.lines().next().unwrap()).unwrap();
    let id = event["id"].as_str().unwrap();
    let transcript = temp
        .path()
        .join("home/rust-sessions")
        .join(id)
        .join("transcript.json");
    let before = freehand_rs::session::read_items(transcript.parent().unwrap())
        .unwrap()
        .len();
    let raw = std::fs::read_to_string(&transcript)
        .unwrap()
        .replace("accepted reply", "invalid edit");
    std::fs::write(transcript, raw).unwrap();
    let result = run(&["-c", "-p", "follow up", "--json"]);
    let edits: Vec<Value> = result
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["type"] == "context_edit")
        .collect();
    assert_eq!(edits.len(), 2);
    assert_eq!(edits[0]["when"], "between turns");
    assert_eq!(edits[0]["before"], before);
    assert_eq!(edits[0]["after"], before);
    assert_eq!(edits[1]["reason"], "transcript_revert");
    let calls = mock.task.join().unwrap();
    assert!(calls[1]["input"].to_string().contains("invalid edit"));
    let recovered = calls[2]["input"].to_string();
    assert!(recovered.contains("follow up") && recovered.contains("accepted reply"));
    assert!(!recovered.contains("invalid edit"));
}

#[test]
fn native_sessions_can_be_forked_exported_and_recovered() {
    let temp = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        vec![(
            "200 OK",
            "text/event-stream",
            responses(message("<script>unsafe</script>")),
        )],
    );
    let run = |args: &[&str]| {
        let out = cmd(temp.path()).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let result = run(&[
        "--api-base",
        &mock.url,
        "--auth",
        "none",
        "-p",
        "first",
        "--json",
    ]);
    mock.task.join().unwrap();
    let event: Value = serde_json::from_str(result.lines().next().unwrap()).unwrap();
    let original = event["id"].as_str().unwrap();
    assert!(run(&["trace", "--verify", original]).contains("Verified 1 requests"));
    assert!(run(&["trace", "--request", "1", original]).contains("\"input\""));
    let branch = server(
        "/v1/responses",
        vec![(
            "200 OK",
            "text/event-stream",
            responses(message("on branch")),
        )],
    );
    let forked = run(&[
        "--api-base",
        &branch.url,
        "--switch-connection",
        "-c",
        "--fork",
        "-p",
        "branch message",
        "--json",
    ]);
    let forked: Value = serde_json::from_str(forked.lines().next().unwrap()).unwrap();
    assert_ne!(forked["id"], original);
    assert_eq!(forked["resumed"], true);
    assert!(
        branch.task.join().unwrap()[0]["input"]
            .to_string()
            .contains("unsafe")
    );
    assert!(!run(&["sessions", "export", original]).contains("branch message"));
    let copy = run(&["sessions", "fork", original]);
    let copy = copy.trim();
    assert_ne!(original, copy);
    run(&["sessions", "rename", copy, "My copy"]);
    assert!(run(&["sessions", "list", "--limit", "1"]).contains("My copy"));
    let html = run(&["sessions", "export", copy, "--html"]);
    assert!(html.contains("&lt;script&gt;unsafe&lt;/script&gt;"));
    assert!(!html.contains("<script>"));
    run(&["sessions", "rm", copy, "--yes"]);
    assert!(run(&["sessions", "trash"]).contains(copy));
    assert!(run(&["gc", "--days", "0", "--dry-run"]).contains(copy));
    run(&["sessions", "restore", copy]);
    assert!(run(&["sessions"]).contains(copy));
}

#[test]
#[cfg(unix)]
fn bash_lifecycle_hooks_and_environment_policy_use_user_settings() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("config.json"), json!({
        "hooks":{
            "on_session_start":"cat > started.json",
            "pre_bash":["cat > before.json", "test ! -e before.json || { echo Policy-blocked >&2; exit 1; }"],
            "post_turn":"cat > ended.json"
        },
        "shell_environment_policy":{"ignore_default_excludes":false,"set":{"PORT_TEST_VALUE":"local"}},
        "status_line":false,
    }).to_string()).unwrap();
    let run = |command: &str, path: &str| {
        let mock = server(
            "/v1/responses",
            vec![
                (
                    "200 OK",
                    "text/event-stream",
                    responses(json!({"type":"function_call","call_id":"one","name":"bash",
                "arguments":json!({"command":command}).to_string()})),
                ),
                ("200 OK", "text/event-stream", responses(message("done"))),
            ],
        );
        let result = cmd(temp.path())
            .env("PORT_TEST_SECRET", "test-placeholder")
            .args(["--api-base", &mock.url, "--auth", "none", "-p", "test"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let requests = mock.task.join().unwrap();
        let reply = requests[1]["input"].as_array().unwrap().last().unwrap()["output"]
            .as_str()
            .unwrap();
        assert!(reply.contains(path), "{reply}");
    };
    run("touch blocked", "Policy-blocked");
    assert!(!temp.path().join("blocked").exists());
    for name in ["started.json", "before.json", "ended.json"] {
        assert!(temp.path().join(name).is_file());
    }
    std::fs::write(home.join("config.json"), json!({
        "shell_environment_policy":{"ignore_default_excludes":false,"set":{"PORT_TEST_VALUE":"local"}},
        "hooks":{"post_bash":"cat > after.json"},"status_line":false
    }).to_string()).unwrap();
    run(
        "test -z \"$PORT_TEST_SECRET\" && echo \"$PORT_TEST_VALUE\"",
        "local\n\n[exit 0 · ",
    );
    assert!(temp.path().join("after.json").is_file());
}

#[test]
fn optional_compaction_archives_old_context_without_adding_tools_to_summary() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("AGENTS.md"), "User instructions for this test.").unwrap();
    std::fs::write(
        home.join("config.json"),
        json!({
            "compaction":{"enabled":true,"threshold_tokens":400,"keep_recent_tokens":25},
            "status_line":false
        })
        .to_string(),
    )
    .unwrap();
    let mock = server(
        "/v1/responses",
        vec![
            (
                "200 OK",
                "text/event-stream",
                responses(message(&"old details ".repeat(200))),
            ),
            (
                "200 OK",
                "text/event-stream",
                responses(message("summary of prior work")),
            ),
            ("200 OK", "text/event-stream", responses(message("done"))),
        ],
    );
    let run = |args: &[&str]| {
        let output = cmd(temp.path()).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    run(&[
        "--api-base",
        &mock.url,
        "--auth",
        "none",
        "-p",
        "first request",
    ]);
    let continued = run(&["-c", "-p", "keep this request", "--json"]);
    let events = String::from_utf8(continued.stdout).unwrap();
    assert!(events.contains("\"type\":\"compaction\""), "{events}");
    let requests = mock.task.join().unwrap();
    assert!(
        requests[0]["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("<user_instructions")
    );
    assert_eq!(requests[1]["tools"], json!([]));
    let items = requests[2]["input"].as_array().unwrap();
    assert!(
        items[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("summary of prior work")
    );
    assert_eq!(
        items.last().unwrap()["content"][0]["text"],
        "keep this request"
    );
    let info =
        freehand_rs::session::find(&home, &temp.path().canonicalize().unwrap(), None).unwrap();
    let mut saved = freehand_rs::session::Session::open(&home, info).unwrap();
    let compacted = saved.items.clone();
    let history = saved.history_items().unwrap();
    assert_eq!(saved.rewind_points().unwrap()[0]["archived"], true);
    saved
        .rewind_conversation(saved.plan_rewind(0).unwrap())
        .unwrap();
    assert!(saved.items.is_empty());
    assert!(saved.history_items().unwrap().is_empty());
    saved.put_conversation_back().unwrap();
    assert_eq!(saved.items, compacted);
    assert_eq!(saved.history_items().unwrap(), history);
}

#[test]
fn interrupted_stream_retries_and_emits_deltas_without_saving_partial_text() {
    let temp = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        vec![
            (
                "200 OK",
                "text/event-stream",
                sse(&[json!({"type":"response.output_text.delta","delta":"partial"})]),
            ),
            (
                "200 OK",
                "text/event-stream",
                sse(&[
                    json!({"type":"response.reasoning_summary_text.delta","delta":"summary"}),
                    json!({"type":"response.output_text.delta","delta":"final"}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[message("final")]}}),
                ]),
            ),
        ],
    );
    let home = temp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join("config.json"),
        json!({
            "reasoning_summary":"concise","service_tier":"priority","parallel_tool_calls":false,
            "prompt_cache_key":false,"stream_max_retries":1,"request_max_retries":0
        })
        .to_string(),
    )
    .unwrap();
    let out = cmd(temp.path())
        .args([
            "--api-base",
            &mock.url,
            "--auth",
            "none",
            "-p",
            "test",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let events: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "text" && e["delta"] == "partial")
    );
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "reasoning" && e["delta"] == "summary")
    );
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "retry" && e["layer"] == "stream")
    );
    assert_eq!(events.last().unwrap()["summary"], "final");
    let requests = mock.task.join().unwrap();
    assert_eq!(requests[0], requests[1]);
    assert_eq!(requests[0]["reasoning"]["summary"], "concise");
    assert_eq!(requests[0]["service_tier"], "priority");
    assert_eq!(requests[0]["parallel_tool_calls"], false);
    assert!(requests[0].get("prompt_cache_key").is_none());
    let id = events[0]["id"].as_str().unwrap();
    let transcript =
        std::fs::read_to_string(home.join("rust-sessions").join(id).join("transcript.json"))
            .unwrap();
    assert!(!transcript.contains("partial"));
}

#[test]
fn chat_gateway_retries_without_stream_options_and_preserves_explicit_fields() {
    let temp = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/chat/completions",
        vec![
            (
                "400 Bad Request",
                "application/json",
                json!({"error":{"message":"stream_options is unsupported"}}).to_string(),
            ),
            (
                "200 OK",
                "application/json",
                json!({"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}).to_string(),
            ),
        ],
    );
    let home = temp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("config.json"), json!({
        "provider":"openai-chat","model":"deepseek-v4-pro","reasoning_effort":"none","request_extra":{"temperature":0.1}
    }).to_string()).unwrap();
    let out = cmd(temp.path())
        .args(["--api-base", &mock.url, "--auth", "none", "-p", "test"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = mock.task.join().unwrap();
    assert_eq!(requests[0]["stream_options"]["include_usage"], true);
    assert!(requests[1].get("stream_options").is_none());
    assert_eq!(requests[1]["thinking"]["type"], "disabled");
    assert_eq!(requests[1]["temperature"], 0.1);
}

#[test]
fn responses_retry_does_not_repeat_a_tool_and_can_continue_session() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let tool = json!({"type":"function_call","id":"fc1","call_id":"call1","name":"bash",
        "arguments":"{\"command\":\"echo once >> count.txt\"}"});
    let mock = server(
        "/v1/responses",
        vec![
            ("200 OK", "text/event-stream", responses(tool)),
            (
                "429 Too Many Requests",
                "application/json",
                json!({"error":{"code":"rate_limit_exceeded"}}).to_string(),
            ),
            (
                "200 OK",
                "text/event-stream",
                responses(message("completed")),
            ),
            (
                "200 OK",
                "text/event-stream",
                responses(message("continued")),
            ),
        ],
    );
    let out = cmd(root)
        .args([
            "--api-base",
            &mock.url,
            "--auth",
            "none",
            "--model",
            "fake",
            "-p",
            "do task",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(events.iter().any(|event| event["type"] == "retry"));
    assert_eq!(events.last().unwrap()["summary"], "completed");
    assert!(!events.iter().any(|event| event["type"] == "snapshot"));
    let tool = events
        .iter()
        .find(|event| event["type"] == "tool_end")
        .unwrap();
    assert_eq!(tool["name"], "bash");
    assert!(tool.get("args").is_none());
    let retry = events
        .iter()
        .find(|event| event["type"] == "retry")
        .unwrap();
    assert_eq!(retry["status"], 429);
    let out = cmd(root)
        .args(["-c", "-p", "what next?", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let output = String::from_utf8(out.stdout).unwrap();
    let summary: Value = serde_json::from_str(output.lines().last().unwrap()).unwrap();
    assert_eq!(summary["summary"], "continued");
    assert_eq!(summary["usage"]["tool_calls"], 1);
    assert_eq!(summary["usage"]["model_calls"], 3);
    assert_eq!(
        std::fs::read_to_string(root.join("count.txt")).unwrap(),
        "once\n"
    );
    let requests = mock.task.join().unwrap();
    assert_eq!(requests[1], requests[2]);
    assert!(
        requests[3]["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "function_call_output")
    );
    let stats = cmd(root).arg("stats").output().unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&stats.stdout).unwrap()["input_tokens"],
        21
    );
}

#[test]
fn exhaustion_never_runs_partial_calls_or_retries_permanent_errors() {
    let call = json!({"type":"function_call","name":"bash","call_id":"partial",
        "arguments":json!({"command":"touch should-not-exist"}).to_string()});
    for (status, mime, body) in [
        (
            "200 OK",
            "text/event-stream",
            sse(&[json!({"type":"response.incomplete","response":{
            "status":"incomplete","incomplete_details":{"reason":"model_context_window_exceeded"},
            "output":[call],"usage":{"input_tokens":37}}})]),
        ),
        (
            "503 Service Unavailable",
            "application/json",
            json!({"error":{"code":"context_length_exceeded"}}).to_string(),
        ),
        (
            "200 OK",
            "text/event-stream",
            sse(&[json!({"type":"error","code":"credit_balance_exhausted"})]),
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let mock = server("/v1/responses", vec![(status, mime, body.clone())]);
        let output = cmd(temp.path())
            .args([
                "--api-base",
                &mock.url,
                "--auth",
                "none",
                "-p",
                "test",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(mock.task.join().unwrap().len(), 1);
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            !text.contains(r#""type":"retry""#) && !text.contains("tool_start"),
            "{text}"
        );
        assert!(!temp.path().join("should-not-exist").exists());
        if body.contains("partial") {
            let stats = cmd(temp.path()).arg("stats").output().unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&stats.stdout).unwrap()["input_tokens"],
                37
            );
        }
    }
}

#[test]
fn api_key_quota_error_is_not_polled_and_a_pending_turn_can_be_retried() {
    let temp = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        vec![
            (
                "200 OK",
                "text/event-stream",
                sse(&[
                    json!({"type":"response.failed","response":{"error":{"type":"usage_limit_reached"}}}),
                ]),
            ),
            ("200 OK", "text/event-stream", responses(message("resumed"))),
        ],
    );
    let first = cmd(temp.path())
        .args([
            "--api-base",
            &mock.url,
            "--auth",
            "api-key",
            "--api-key-env",
            "OPENAI_API_KEY",
            "-p",
            "test",
            "--json",
        ])
        .env("OPENAI_API_KEY", "test-placeholder")
        .output()
        .unwrap();
    assert!(!first.status.success());
    let text = String::from_utf8(first.stdout).unwrap();
    assert!(!text.contains("\"type\":\"retry\""));
    let resumed = cmd(temp.path())
        .arg("--resume-pending")
        .env("OPENAI_API_KEY", "test-placeholder")
        .output()
        .unwrap();
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert_eq!(resumed.stdout, b"resumed\n");
    let hits = mock.task.join().unwrap();
    assert_eq!(hits[0], hits[1]);
}

#[test]
fn chat_and_anthropic_parse_streaming_text() {
    let temp = tempfile::tempdir().unwrap();
    for (provider, path, events) in [
        (
            "openai-chat",
            "/v1/chat/completions",
            vec![
                json!({"choices":[{"delta":{"content":"hello "}}]}),
                json!({"choices":[{"delta":{"content":"there"},"finish_reason":"stop"}]}),
            ],
        ),
        (
            "anthropic",
            "/v1/messages",
            vec![
                json!({"type":"message_start","message":{"usage":{"input_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello there"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_stop"}),
            ],
        ),
    ] {
        let mock = server(path, vec![("200 OK", "text/event-stream", sse(&events))]);
        let out = cmd(temp.path())
            .args([
                "--provider",
                provider,
                "--model",
                "local",
                "--api-base",
                &mock.url,
                "--auth",
                "none",
                "-p",
                "say hello",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{provider}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, b"hello there\n");
        let requests = mock.task.join().unwrap();
        assert_eq!(requests[0]["stream"], true);
    }
}

#[test]
fn chat_stream_keeps_indexed_reasoning_and_signed_tool_calls() {
    let temp = tempfile::tempdir().unwrap();
    let first = sse(&[
        json!({"choices":[{"delta":{"reasoning":"Think first",
            "reasoning_details":[{"index":0,"type":"reasoning.text","text":"partA"}]}}]}),
        json!({"choices":[{"delta":{"reasoning_details":[{"index":0,"type":"reasoning.text","text":"partB"}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{
            "index":0,"id":"call_gem","function":{"name":"ba","arguments":"{\"com"},
            "extra_content":{"google":{"thought_signature":"fixture-signature"}}
        }]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{
            "index":0,"function":{"name":"sh","arguments":"mand\": \"pwd\"}"}
        }]},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":1200,"completion_tokens":45,"cost":0.0042,
            "prompt_tokens_details":{"cached_tokens":900}}}),
    ]);
    let final_reply =
        sse(&[json!({"choices":[{"delta":{"content":"Checked"},"finish_reason":"stop"}]})]);
    let mock = server(
        "/v1/chat/completions",
        vec![
            ("200 OK", "text/event-stream", first),
            ("200 OK", "text/event-stream", final_reply),
        ],
    );
    let output = cmd(temp.path())
        .args([
            "--provider",
            "openai-chat",
            "--api-base",
            &mock.url,
            "--model",
            "offline-gateway",
            "--auth",
            "none",
            "-p",
            "Check this",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = mock.task.join().unwrap();
    let messages = requests[1]["messages"].as_array().unwrap();
    let sent = messages
        .iter()
        .find(|message| message["tool_calls"].is_array())
        .unwrap();
    assert_eq!(sent["reasoning_content"], "Think first");
    assert_eq!(sent["reasoning_details"][0]["text"], "partApartB");
    assert_eq!(
        sent["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
        "fixture-signature"
    );
    assert_eq!(
        sent["tool_calls"][0]["function"],
        json!({"name":"bash","arguments":"{\"command\": \"pwd\"}"})
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let result: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(result["usage"]["cached_tokens"], 900);
    assert_eq!(result["usage"]["cost_usd"], 0.0042);
}

#[test]
fn streamed_chat_refusal_finishes_without_retrying_an_empty_reply() {
    let dir = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/chat/completions",
        vec![(
            "200 OK",
            "text/event-stream",
            sse(&[json!({"choices":[{"delta":{"refusal":"Declined."},"finish_reason":"stop"}]})]),
        )],
    );
    let output = cmd(dir.path())
        .args([
            "--provider",
            "openai-chat",
            "--model",
            "local",
            "--api-base",
            &mock.url,
            "--auth",
            "none",
            "-p",
            "Check this",
            "--json",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let result: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(
        result["status"],
        "stopped_refusal",
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(result["usage"]["model_calls"], 1);
    assert_eq!(mock.task.join().unwrap().len(), 1);
}

#[tokio::test]
async fn browser_api_denies_missing_key_and_runs_a_task() {
    let temp = tempfile::tempdir().unwrap();
    let commands = temp.path().join("home/commands");
    std::fs::create_dir_all(&commands).unwrap();
    std::fs::write(commands.join("check.md"), "Check $ARGUMENTS.").unwrap();
    let mock = server(
        "/v1/responses",
        vec![
            (
                "200 OK",
                "text/event-stream",
                responses(
                    json!({"type":"function_call", "call_id":"t1", "name":"bash",
                "arguments":json!({"command":"echo web > web.txt"}).to_string()}),
                ),
            ),
            (
                "200 OK",
                "text/event-stream",
                responses(message("web worked")),
            ),
            (
                "200 OK",
                "text/event-stream",
                responses(message("Can you verify it?")),
            ),
        ],
    );
    let mut child = cmd(temp.path())
        .args([
            "--api-base",
            &mock.url,
            "--auth",
            "none",
            "web",
            "--no-browser",
        ])
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let stderr = child.stderr.take().unwrap();
    let _child = Kill(child);
    let line = BufReader::new(stderr).lines().next().unwrap().unwrap();
    let (url, token) = line
        .strip_prefix("Freehand Rust browser UI: ")
        .unwrap()
        .split_once('#')
        .unwrap();
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let api = format!("{url}api/status");
    let denied = http.get(&api).send().await.unwrap();
    assert_eq!(denied.status(), 403);
    let out = http
        .post(format!("{url}api/run"))
        .header("x-freehand-token", token)
        .json(&json!({"text":"/check the website","images":[{"name":"site.png","data":"iVBORw0KGgo="}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(out.status(), 202);
    let started: Value = out.json().await.unwrap();
    let sid = started["session"].as_str().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let status: Value = http
            .get(&api)
            .header("x-freehand-token", token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if status["busy"] == false {
            assert!(
                status["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|e| e["text"] == "web worked")
            );
            let event = status["events"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["type"] == "user")
                .unwrap();
            let key = event["image_keys"][0].as_str().unwrap();
            assert_eq!(key.len(), 64);
            assert!(!event.to_string().contains("iVBOR"));
            let preview = format!("{url}api/history/image?session={sid}&key={key}");
            assert_eq!(http.get(&preview).send().await.unwrap().status(), 403);
            let picture: Value = http
                .get(&preview)
                .header("x-freehand-token", token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(picture["data"], "iVBORw0KGgo=");
            break;
        }
        assert!(Instant::now() < until);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let dir = temp.path().join("home/rust-sessions").join(sid);
    for file in [
        "transcript.json",
        "transcript.last_good.json",
        "trace.jsonl",
    ] {
        let stored = std::fs::read_to_string(dir.join(file)).unwrap();
        assert!(
            !stored.contains("iVBORw0KGgo=") && stored.contains("freehand-image:"),
            "{file}"
        );
    }
    let trace = |args: &[&str]| {
        cmd(temp.path())
            .arg("trace")
            .args(args)
            .arg(sid)
            .output()
            .unwrap()
    };
    assert!(trace(&["--verify"]).status.success());
    let request: Value = serde_json::from_slice(&trace(&["--request", "2"]).stdout).unwrap();
    assert_eq!(
        request["input"][0]["content"][1]["image_url"],
        "data:image/png;base64,iVBORw0KGgo="
    );
    let history: Value = http
        .get(format!("{url}api/history?session={sid}"))
        .header("x-freehand-token", token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        history["messages"][0]["images"][0],
        "data:image/png;base64,iVBORw0KGgo="
    );
    let files = format!("{url}api/workbench/files");
    assert_eq!(http.get(&files).send().await.unwrap().status(), 403);
    let listing: Value = http
        .get(&files)
        .header("x-freehand-token", token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        listing["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["name"] == "web.txt")
    );
    let history: Value = http
        .get(format!("{url}api/history?session={sid}"))
        .header("x-freehand-token", token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        history["messages"].as_array().unwrap().last().unwrap()["text"],
        "web worked"
    );
    let snapshot = format!("{url}api/snapshots?session={sid}");
    assert_eq!(http.get(&snapshot).send().await.unwrap().status(), 403);
    let diff: Value = http
        .get(&snapshot)
        .header("x-freehand-token", token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(diff["patch"].as_str().unwrap().contains("+web"));
    let action = |body: Value| {
        http.post(format!("{url}api/sessions"))
            .header("x-freehand-token", token)
            .json(&body)
    };
    let review: Value = action(json!({"session":sid,"action":"snapshots"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let checkpoint = review["snapshots"][0]["id"].as_str().unwrap();
    assert_eq!(review["snapshots"][0]["turn"], 0);
    assert_eq!(review["turns"][0]["text"], "Check the website.");
    let files: Value = action(json!({"session":sid,"action":"snapshot-paths","title":checkpoint}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(files["paths"], json!(["web.txt"]));
    assert_eq!(files["files"][0]["conflict"], false);
    let fork: Value = action(json!({"session":sid,"action":"fork","turn":0}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let fork_info: Value = action(json!({"session":fork["id"],"action":"snapshots"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fork_info["snapshots"][0]["id"], checkpoint);
    let compaction = json!({"enabled":true,"threshold_tokens":10000,"keep_recent_tokens":2000});
    let saved: Value =
        action(json!({"session":fork["id"],"action":"compaction","compaction":compaction}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(saved["compaction"]["threshold_tokens"], 10000);
    let rewound: Value = action(
        json!({"session":sid,"action":"rewind","turn":0,"what":"both",
        "title":checkpoint,"paths":["web.txt"]}),
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(rewound["text"], "Check the website.");
    assert_eq!(rewound["images"][0]["data"], "iVBORw0KGgo=");
    assert!(!temp.path().join("web.txt").exists());
    let empty: Value = http
        .get(format!("{url}api/history?session={sid}"))
        .header("x-freehand-token", token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty["messages"], json!([]));
    for what in ["code", "conversation"] {
        action(json!({"session":sid,"action":"put-back","what":what}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(temp.path().join("web.txt")).unwrap(),
        "web\n"
    );
    let out = http
        .post(format!("{url}api/snapshots/undo"))
        .header("x-freehand-token", token)
        .json(&json!({"session":sid}))
        .send()
        .await
        .unwrap();
    assert_eq!(out.status(), 200);
    assert!(!temp.path().join("web.txt").exists());
    http.post(format!("{url}api/settings"))
        .header("x-freehand-token", token)
        .json(&json!({"key":"next_question","value":true}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    for _ in 0..2 {
        let suggestion: Value = http
            .post(format!("{url}api/suggestion"))
            .header("x-freehand-token", token)
            .json(&json!({"session":sid}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(suggestion["text"], "Can you verify it?");
    }
    let calls = mock.task.join().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2]["tools"], json!([]));
    assert!(
        calls[2]["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("web worked")
    );
    assert_eq!(
        freehand_rs::instructions::user_text(
            calls[0]["input"][0]["content"][0]["text"].as_str().unwrap()
        ),
        "Check the website."
    );
}

#[tokio::test]
async fn browser_runs_two_sessions_in_one_project_and_stops_only_the_selected_turn() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
    use std::sync::Arc;
    use tokio::{net::TcpListener as AsyncListener, sync::Semaphore, time::timeout};

    let temp = tempfile::tempdir().unwrap();
    let listener = AsyncListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let release = Arc::new(Semaphore::new(0));
    let (models, mut calls) = tokio::sync::mpsc::unbounded_channel();
    let mock = {
        let release = release.clone();
        Router::new().route(
            "/v1/responses",
            post(move |Json(body): Json<Value>| {
                let release = release.clone();
                models.send(body["model"].clone()).unwrap();
                async move {
                    release.acquire().await.unwrap().forget();
                    if body.to_string().contains("Fail this turn") {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"error":{"message":"test failure"}})),
                        )
                            .into_response();
                    }
                    let text = if body.to_string().contains("Second task") {
                        "Second completed"
                    } else {
                        "First completed"
                    };
                    (
                        [("content-type", "text/event-stream")],
                        responses(message(text)),
                    )
                        .into_response()
                }
            }),
        )
    };
    let backend = tokio::spawn(async { axum::serve(listener, mock).await.unwrap() });
    let home = temp.path().join("home");
    freehand_rs::config::edit_document(&home, |settings| {
        settings.insert("api_base".into(), json!(url));
        settings.insert("auth".into(), json!("none"));
        Ok(())
    })
    .unwrap();
    let mut child = cmd(temp.path())
        .args(["web", "--no-browser"])
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let stderr = child.stderr.take().unwrap();
    let _child = Kill(child);
    let line = BufReader::new(stderr).lines().next().unwrap().unwrap();
    let (url, token) = line
        .strip_prefix("Freehand Rust browser UI: ")
        .unwrap()
        .split_once('#')
        .unwrap();
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let send = |path: &str, body: Option<Value>| {
        let url = format!("{url}api/{path}");
        let request = match body {
            Some(body) => http.post(url).json(&body),
            None => http.get(url),
        };
        request.header("x-freehand-token", token)
    };
    let mut sessions = Vec::new();
    for text in ["First task", "Second task"] {
        let accepted = send("run", Some(json!({"text":text})))
            .send()
            .await
            .unwrap();
        assert_eq!(accepted.status(), 202);
        let value: Value = accepted.json().await.unwrap();
        sessions.push(value["session"].as_str().unwrap().to_owned());
    }
    let original = timeout(Duration::from_secs(5), calls.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), calls.recv())
            .await
            .unwrap()
            .unwrap(),
        original
    );
    let view = || async {
        send("status", None)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    assert_eq!(
        view().await["active_sessions"].as_object().unwrap().len(),
        2
    );
    assert_eq!(
        send("shutdown", Some(json!({})))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    let [first, second] = sessions.as_slice() else {
        unreachable!()
    };
    // Both calls are in flight. Only the second session should change, before its queued turn.
    assert_ne!(original, "next-model");
    let queued = json!({"session":second,"queue":true,"text":"Follow up on second"});
    assert_eq!(
        send("run", Some(queued)).send().await.unwrap().status(),
        202
    );
    for model in ["intermediate", "next-model"] {
        let action = json!({"session":second,"action":"model","model":model});
        let selected: Value = send("sessions", Some(action))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(selected["pending"], true);
        assert_eq!(selected["model"], model);
    }
    let active = view().await;
    assert_eq!(
        active["active_sessions"][second]["pending_model"],
        "next-model"
    );
    assert!(
        freehand_rs::config::settings(&home)
            .unwrap()
            .model
            .is_none()
    );
    assert!(active["active_sessions"][first]["pending_model"].is_null());
    let pending = json!({"session":first,"queue":true,"text":"Unstarted follow-up",
        "images":[{"name":"queued.png","data":"iVBORw0KGgo="}]});
    assert_eq!(
        send("run", Some(pending)).send().await.unwrap().status(),
        202
    );
    assert_eq!(
        send(&format!("stop?session={first}"), Some(json!({})))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    timeout(Duration::from_secs(5), async {
        loop {
            let current = view().await;
            if current["active_sessions"][first].is_null() {
                assert_eq!(current["active_sessions"][second]["steerable"], true);
                assert_eq!(current["returned"], json!([first]));
                assert_eq!(current["queued"].as_array().unwrap().len(), 1);
                assert_eq!(current["queued"][0]["session"], *second);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    // A rejected merge must leave the entire queue available for the next claim.
    let full = json!({"session":first,"text":"x".repeat(256*1024)});
    assert!(
        !send("queue/return", Some(full))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    assert_eq!(view().await["returned"], json!([first]));
    let current_draft = json!({"session":first,"text":"Keep this draft"});
    let returned: Value = send("queue/return", Some(current_draft.clone()))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        returned["draft"]["text"],
        "Unstarted follow-up\n\nKeep this draft"
    );
    assert_eq!(returned["draft"]["images"][0]["name"], "queued.png");
    let saved: Value = send(&format!("draft?session={first}"), None)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(returned["draft"], saved);
    let claimed: Value = send("queue/return", Some(current_draft))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(claimed["claimed"], 0);
    release.add_permits(3);
    timeout(Duration::from_secs(5), async {
        loop {
            let current = view().await;
            if current["busy"] == false {
                let events = current["events"].as_array().unwrap();
                assert!(events.iter().any(
                    |event| event["session"] == *second && event["text"] == "Second completed"
                ));
                assert!(
                    !events
                        .iter()
                        .any(|event| event["session"] == *first
                            && event["text"] == "First completed")
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(calls.try_recv().unwrap(), "next-model");
    assert_eq!(
        freehand_rs::config::settings(&home)
            .unwrap()
            .model
            .as_deref(),
        Some("next-model")
    );
    let settings: Value = send(&format!("settings?session={second}"), None)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(settings["model"], "next-model");
    let unchanged: Value = send(&format!("settings?session={first}"), None)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unchanged["model"], original);
    let activity = || async {
        send("activity", None)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    assert!(
        activity().await["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == *second && row["unread"] == true)
    );
    assert!(
        view().await["unread_sessions"]
            .as_array()
            .unwrap()
            .contains(&json!(second))
    );
    let mark: Value = send("activity", Some(json!({"session":second})))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(mark["read"], true);
    assert!(
        !view().await["unread_sessions"]
            .as_array()
            .unwrap()
            .contains(&json!(second))
    );
    assert!(
        !activity().await["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == *second && row["unread"] == true)
    );
    while let Ok(permit) = release.try_acquire() {
        permit.forget();
    }
    let failed: Value = send("run", Some(json!({"text":"Fail this turn"})))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let failed = failed["session"].as_str().unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), calls.recv())
            .await
            .unwrap()
            .unwrap(),
        "next-model"
    );
    assert_eq!(
        send(
            "run",
            Some(json!({"session":failed,"queue":true,"text":"Unstarted after failure"}))
        )
        .send()
        .await
        .unwrap()
        .status(),
        202
    );
    release.add_permits(1);
    timeout(Duration::from_secs(5), async {
        loop {
            if view().await["returned"] == json!([failed]) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let returned: Value = send("queue/return", Some(json!({"session":failed,"text":""})))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(returned["draft"]["text"], "Unstarted after failure");
    backend.abort();
}

#[tokio::test]
#[cfg(unix)]
async fn browser_creates_github_pr_via_cli_and_falls_back_when_unavailable() {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let project = root.join("project");
    let bare = root.join("remote.git");
    let bin = root.join("bin");
    fs::create_dir(&project).unwrap();
    fs::create_dir(&bin).unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&project)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-b", "trunk"]);
    git(&["init", "--bare", bare.to_str().unwrap()]);
    git(&["config", "user.email", "test@example.test"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "commit.gpgsign", "false"]);
    git(&["commit", "--allow-empty", "-m", "Base"]);
    git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/owner/project.git",
    ]);
    git(&[
        "remote",
        "set-url",
        "--push",
        "origin",
        bare.to_str().unwrap(),
    ]);
    git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/trunk",
    ]);
    let git_path = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    assert!(git_path.status.success());
    symlink(
        String::from_utf8(git_path.stdout).unwrap().trim(),
        bin.join("git"),
    )
    .unwrap();
    let gh = bin.join("gh");
    fs::write(
        &gh,
        r#"#!/bin/sh
if [ "$1" = --version ]; then exit 0; fi
[ "$GH_PROMPT_DISABLED" = 1 ] || exit 20
printf '%s\n' "$@" > "$GH_TEST_ARGS"
printf '%s\n' 'https://github.com/owner/project/pull/42'
"#,
    )
    .unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o700)).unwrap();
    let arguments = root.join("arguments");
    let mut child = cmd(&project)
        .env("FREEHAND_HOME", root.join("home"))
        .env("PATH", &bin)
        .env("GH_TEST_ARGS", &arguments)
        .args(["--auth", "none", "web", "--no-open"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let stderr = child.stderr.take().unwrap();
    let _child = Kill(child);
    let line = BufReader::new(stderr).lines().next().unwrap().unwrap();
    let (url, token) = line
        .strip_prefix("Freehand Rust browser UI: ")
        .unwrap()
        .split_once('#')
        .unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let create = |fields: Value| {
        client
            .post(format!("{url}api/workbench/git"))
            .header("x-freehand-token", token)
            .json(&fields)
            .send()
    };
    assert_eq!(
        create(json!({"action":"create-pr","confirm":true}))
            .await
            .unwrap()
            .status(),
        400
    );
    git(&["switch", "-c", "feature/part"]);
    git(&["commit", "--allow-empty", "-m", "Feature"]);
    assert_eq!(
        create(json!({"action":"create-pr"}))
            .await
            .unwrap()
            .status(),
        400
    );
    assert!(!arguments.exists());
    assert!(git(&["ls-remote", bare.to_str().unwrap()]).is_empty());
    let reply: Value = create(
        json!({"action":"create-pr","confirm":true,"title":"My title","body":"Line one\nLine two"}),
    )
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(
        reply,
        json!({"url":"https://github.com/owner/project/pull/42","created":true})
    );
    assert_eq!(
        fs::read_to_string(&arguments).unwrap(),
        concat!(
            "pr\ncreate\n--repo\ngithub.com/owner/project\n",
            "--head\nfeature/part\n--base\ntrunk\n--title\nMy title\n--body\nLine one\nLine two\n"
        )
    );
    let remote_ref = || {
        git(&[
            "ls-remote",
            bare.to_str().unwrap(),
            "refs/heads/feature/part",
        ])
    };
    assert!(remote_ref().starts_with(git(&["rev-parse", "HEAD"]).trim()));
    git(&["commit", "--allow-empty", "-m", "More"]);
    create(json!({"action":"create-pr","confirm":true}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(remote_ref().starts_with(git(&["rev-parse", "HEAD"]).trim()));
    assert!(
        fs::read_to_string(&arguments)
            .unwrap()
            .ends_with("--fill\n")
    );
    git(&["push", "origin", "HEAD:refs/heads/mirrored/name"]);
    git(&[
        "config",
        "branch.feature/part.merge",
        "refs/heads/mirrored/name",
    ]);
    fs::write(project.join("included.txt"), "include this change\n").unwrap();
    assert_eq!(
        create(json!({"action":"create-pr","message":"Stage all"}))
            .await
            .unwrap()
            .status(),
        400
    );
    assert!(git(&["status", "--porcelain"]).contains("?? included.txt"));
    create(json!({"action":"create-pr","confirm":true,"title":"Mirrored","message":"Stage all"}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(
        fs::read_to_string(&arguments)
            .unwrap()
            .contains("--head\nmirrored/name\n")
    );
    assert_eq!(git(&["show", "HEAD:included.txt"]), "include this change\n");
    assert!(
        git(&[
            "ls-remote",
            bare.to_str().unwrap(),
            "refs/heads/mirrored/name"
        ])
        .starts_with(git(&["rev-parse", "HEAD"]).trim())
    );
    fs::remove_file(gh).unwrap();
    let fallback: Value = create(json!({"action":"create-pr","confirm":true}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        fallback,
        json!({"url":"https://github.com/owner/project/compare/trunk...mirrored%2Fname?expand=1",
        "created":false})
    );
}

#[tokio::test]
#[cfg(unix)]
async fn browser_projects_have_independent_drafts_git_and_terminal_output() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let project = root.join("second");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("test.csv"), "one,\"two,three\"\n").unwrap();
    assert!(
        Command::new("git")
            .arg("init")
            .current_dir(&project)
            .output()
            .unwrap()
            .status
            .success()
    );
    let mut child = cmd(&root)
        // Interactive shell plugins may prepend escape sequences to the script's output.
        .env("SHELL", "/bin/sh")
        .args(["--auth", "none", "web", "--no-open"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let stderr = child.stderr.take().unwrap();
    let _child = Kill(child);
    let line = BufReader::new(stderr).lines().next().unwrap().unwrap();
    let (url, token) = line
        .strip_prefix("Freehand Rust browser UI: ")
        .unwrap()
        .split_once('#')
        .unwrap();
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let send = |path: &str, body: Option<Value>, second: bool| {
        let endpoint = format!("{url}api/{path}");
        let mut req = if let Some(body) = body {
            http.post(endpoint).json(&body)
        } else {
            http.get(endpoint)
        };
        req = req.header("x-freehand-token", token);
        if second {
            req = req.header("x-freehand-workspace", project.to_str().unwrap());
        }
        req
    };
    assert_eq!(
        send("status", None, true).send().await.unwrap().status(),
        404
    );
    send(
        "projects",
        Some(json!({"action":"open","path":project})),
        false,
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
    // The default workspace uses the server's original Web instance, even after a trust edit.
    std::fs::create_dir_all(root.join(".freehand/skills/project-notes")).unwrap();
    std::fs::write(
        root.join(".freehand/skills/project-notes/SKILL.md"),
        "Notes",
    )
    .unwrap();
    std::fs::create_dir_all(root.join(".freehand/commands")).unwrap();
    std::fs::write(root.join(".freehand/commands/project-demo.md"), "Demo").unwrap();
    for trusted in [true, false] {
        send("trust", Some(json!({"trusted":trusted})), false)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let commands: Value = send("completions?q=%2Fproject-demo", None, false)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            commands["results"]
                .as_array()
                .unwrap()
                .contains(&json!("/project-demo")),
            trusted
        );
        let tools: Value = send("tools", None, false)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            tools["skills"]
                .as_array()
                .unwrap()
                .iter()
                .any(|skill| skill["name"] == "project-notes"),
            trusted
        );
    }
    send("draft", Some(json!({"text":"worktree draft"})), true)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let default: Value = send("draft", None, false)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(default["text"], "");
    let saved: Value = send("draft", None, true)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(saved["text"], "worktree draft");
    let csv: Value = send("workbench/file?path=test.csv", None, true)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(csv["rows"], json!([["one", "two,three"]]));
    let path: Value = send(
        "workbench/file-action",
        Some(json!({"action":"path","path":"test.csv"})),
        true,
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(path["path"], json!(project.join("test.csv")));
    let denied = send(
        "workbench/file-action",
        Some(json!({"action":"reveal","path":"../home"})),
        true,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(denied.status(), 400);
    let copy = || {
        send(
            "workbench/copy-files",
            Some(json!({"destination":root,"paths":["test.csv"]})),
            true,
        )
    };
    assert_eq!(copy().send().await.unwrap().status(), 200);
    assert_eq!(
        std::fs::read_to_string(root.join("test.csv")).unwrap(),
        "one,\"two,three\"\n"
    );
    assert_eq!(copy().send().await.unwrap().status(), 400);
    let stage = send(
        "workbench/git",
        Some(json!({"action":"stage","path":"test.csv"})),
        true,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(stage.status(), 200);
    let standalone: Value = send("projects", Some(json!({"action":"standalone"})), false)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let folder = Path::new(standalone["path"].as_str().unwrap());
    let folder_id = folder.file_name().unwrap().to_str().unwrap();
    std::fs::write(folder.join("artifact"), "content").unwrap();
    let catalog: Value = send("workspaces", None, false)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(catalog["workspaces"][0]["bytes"], 7);
    let cfg =
        freehand_rs::config::Config::new(Default::default(), Default::default(), false).unwrap();
    let owned =
        freehand_rs::session::Session::create(&root.join("home"), project.clone(), cfg).unwrap();
    let sid = owned.info.id.clone();
    owned.trash().unwrap();
    let purge = |title| {
        send(
            "sessions",
            Some(json!({"action":"purge","session":sid,"title":title})),
            true,
        )
    };
    assert_eq!(purge("incorrect").send().await.unwrap().status(), 400);
    assert_eq!(purge(&sid).send().await.unwrap().status(), 200);
    let move_to = root.join("new-project");
    let op = |action, confirm| {
        send(
            "workspaces",
            Some(json!({"action":action,"id":folder_id,"confirm":confirm,
        "destination":move_to})),
            false,
        )
    };
    assert_eq!(op("move", "incorrect").send().await.unwrap().status(), 400);
    assert_eq!(op("move", folder_id).send().await.unwrap().status(), 200);
    assert_eq!(
        std::fs::read_to_string(move_to.join("artifact")).unwrap(),
        "content"
    );
    assert!(folder.is_dir());
    assert_eq!(op("remove", folder_id).send().await.unwrap().status(), 200);
    assert!(!folder.exists());

    // The PTY may echo the command before the first shell prompt appears.
    let command = "echo; echo $((9+7)); exit";
    assert_eq!(
        send(
            "workbench/scripts",
            Some(json!({"items":[{"name":"Total","command":command}]})),
            true
        )
        .send()
        .await
        .unwrap()
        .status(),
        200
    );
    let start: Value = send(
        "workbench/terminals",
        Some(json!({"action":"start","script":0,"text":command})),
        true,
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    let id = start["id"].as_str().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let terminal: Value = send(&format!("workbench/terminals?id={id}"), None, true)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if terminal["running"] == false {
            assert!(
                terminal["text"]
                    .as_str()
                    .unwrap()
                    .split(['\r', '\n'])
                    .any(|line| line == "16"),
                "{terminal}"
            );
            break;
        }
        assert!(Instant::now() < until, "workspace terminal did not exit");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[test]
fn headless_slash_commands_use_session_project_trust() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join(".freehand/commands")).unwrap();
    std::fs::write(
        root.join(".freehand/commands/notes.md"),
        "Write notes on $ARGUMENTS.",
    )
    .unwrap();
    let mock = server(
        "/v1/responses",
        vec![
            (
                "200 OK",
                "text/event-stream",
                responses(message("untrusted")),
            ),
            ("200 OK", "text/event-stream", responses(message("trusted"))),
            ("200 OK", "text/event-stream", responses(message("resumed"))),
        ],
    );
    for flags in [&[][..], &["--trust-project"][..]] {
        let out = cmd(root)
            .args([
                "--api-base",
                &mock.url,
                "--auth",
                "none",
                "-p",
                "/notes releases",
            ])
            .args(flags)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let home = root.join("home");
    let session = freehand_rs::session::find(&home, &root.canonicalize().unwrap(), None).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let resumed = cmd(root)
        .current_dir(elsewhere.path())
        .args(["--resume", &session.id, "-p", "/notes saved-workdir"])
        .output()
        .unwrap();
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let requests = mock.task.join().unwrap();
    assert!(
        requests[2]["input"]
            .to_string()
            .contains("Write notes on saved-workdir.")
    );
    assert_eq!(
        freehand_rs::instructions::user_text(
            requests[0]["input"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
        ),
        "/notes releases"
    );
    assert_eq!(
        freehand_rs::instructions::user_text(
            requests[1]["input"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
        ),
        "Write notes on releases."
    );
}

#[test]
#[cfg(unix)]
fn snapshots_undo_a_bash_turn_without_touching_the_index_or_later_edits() {
    let sandbox = tempfile::tempdir().unwrap();
    let root = sandbox.path();
    let git = |args: &[&str]| {
        let result = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    };
    git(&["init", "-q"]);
    std::fs::write(root.join("story.txt"), "before\n2\n3\n4\n5\n6\n7\n8\n").unwrap();
    std::fs::write(root.join(".gitignore"), "ignored\n").unwrap();
    std::fs::write(root.join("ignored"), "keep original ignored file").unwrap();
    std::fs::write(root.join("binary"), [0, 1, 2]).unwrap();
    git(&["add", "story.txt"]);
    let index = std::fs::read(root.join(".git/index")).unwrap();
    let script = "printf 'after\\n2\\n3\\n4\\n5\\n6\\n7\\n8\\n' > story.txt; printf ignored > ignored; \
        printf '\\000\\011' > binary; printf new > new.txt";
    let command = json!({"type":"function_call","id":"fc1","call_id":"call1","name":"bash",
        "arguments":json!({"command":script}).to_string()});
    let mock = server(
        "/v1/responses",
        vec![
            ("200 OK", "text/event-stream", responses(command)),
            ("200 OK", "text/event-stream", responses(message("done"))),
        ],
    );
    let out = cmd(root)
        .args([
            "--api-base",
            &mock.url,
            "--auth",
            "none",
            "--snapshots",
            "-p",
            "edit",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("\"type\":\"snapshot\""),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let mut line = cmd(root)
        .args(["-c", "--line"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    line.stdin
        .take()
        .unwrap()
        .write_all(b"/undo\n\n/quit\n")
        .unwrap();
    let line = line.wait_with_output().unwrap();
    assert!(line.status.success());
    let output = String::from_utf8_lossy(&line.stdout);
    assert!(output.contains("Undo these changes?"));
    assert!(output.contains("story.txt"));
    assert!(output.contains("Kept the files."));
    assert!(
        std::fs::read_to_string(root.join("story.txt"))
            .unwrap()
            .starts_with("after\n")
    );
    let diff = cmd(root).args(["snapshots", "diff"]).output().unwrap();
    assert!(
        diff.status.success(),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let patch = String::from_utf8_lossy(&diff.stdout);
    assert!(patch.contains("-before\n+after"));
    assert!(patch.contains("GIT binary patch"));
    assert!(!patch.contains("ignored"));
    std::fs::write(root.join("story.txt"), "conflict\n2\n3\n4\n5\n6\n7\n8\n").unwrap();
    let undo = cmd(root).args(["snapshots", "undo"]).output().unwrap();
    assert!(!undo.status.success());
    assert!(String::from_utf8_lossy(&undo.stderr).contains("no files were changed"));
    assert!(root.join("new.txt").exists());
    std::fs::write(
        root.join("story.txt"),
        "after\n2\n3\n4\n5\n6\n7\nlater edit\n",
    )
    .unwrap();
    let undo = cmd(root).args(["snapshots", "undo"]).output().unwrap();
    assert!(
        undo.status.success(),
        "{}",
        String::from_utf8_lossy(&undo.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(root.join("story.txt")).unwrap(),
        "before\n2\n3\n4\n5\n6\n7\nlater edit\n"
    );
    assert_eq!(std::fs::read(root.join("binary")).unwrap(), [0, 1, 2]);
    assert_eq!(
        std::fs::read_to_string(root.join("ignored")).unwrap(),
        "ignored"
    );
    assert!(!root.join("new.txt").exists());
    assert_eq!(std::fs::read(root.join(".git/index")).unwrap(), index);
    assert_eq!(mock.task.join().unwrap().len(), 2);
}

#[test]
fn gc_cleans_old_outputs_and_unowned_snapshot_repositories_without_deleting_history() {
    use freehand_rs::{config::Config, session, snapshots};
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let home = cwd.join("home");
    let session = session::Session::create(
        &home,
        cwd.clone(),
        Config::new(Default::default(), Default::default(), false).unwrap(),
    )
    .unwrap();
    let path = session.dir.clone();
    drop(session);
    let info = path.join("session.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&info).unwrap()).unwrap();
    record["updated"] = json!(1);
    fs::write(&info, record.to_string()).unwrap();
    let output = path.join("outputs/1.txt");
    fs::create_dir(output.parent().unwrap()).unwrap();
    fs::write(&output, "old output").unwrap();
    let store = |workspace: &Path| {
        let parent = home
            .join("rust-snapshots")
            .join(snapshots::store_key(workspace));
        fs::create_dir_all(parent.join("git")).unwrap();
        session::write_json(&parent.join("workspace.json"), &workspace).unwrap();
        parent.join("git")
    };
    let owned = store(&cwd);
    let orphan = store(&cwd.join("gone"));
    let trace = home.join("rust-trace/old-trace");
    fs::create_dir_all(&trace).unwrap();
    let gc = |dry| {
        let mut process = cmd(&cwd);
        process.args(["gc", "--days", "0"]);
        if dry {
            process.arg("--dry-run");
        }
        let out = process.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    gc(true);
    assert!(output.exists() && orphan.exists() && trace.exists());
    gc(false);
    assert!(!output.exists() && !orphan.exists() && !trace.exists());
    assert!(owned.exists() && path.join("transcript.json").is_file());
}

#[test]
#[cfg(unix)]
fn full_screen_terminal_runs_a_prompt_and_leaves_alternate_screen() {
    use std::{
        fs::File,
        io::ErrorKind,
        os::fd::{AsRawFd, FromRawFd},
    };
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("sample image.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    let (go, wait) = std::sync::mpsc::channel();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = thread::spawn(move || {
        let next_turn = || loop {
            let (mut conn, _) = listener.accept().unwrap();
            let (method, body) = request(&mut conn);
            if !method.starts_with("GET /v1/models ") {
                assert!(method.starts_with("POST /v1/responses "));
                break (conn, body);
            }
            reply(&mut conn, "200 OK", "application/json", r#"{"data":[]}"#);
        };
        let (mut conn, first) = next_turn();
        wait.recv_timeout(Duration::from_secs(10)).unwrap();
        reply(
            &mut conn,
            "200 OK",
            "text/event-stream",
            &responses(message("viewport reply")),
        );
        let (mut conn, next) = next_turn();
        reply(
            &mut conn,
            "200 OK",
            "text/event-stream",
            &responses(message("follow-up reply")),
        );
        let (mut conn, proposed) = next_turn();
        assert_eq!(proposed["tools"], json!([]));
        reply(
            &mut conn,
            "200 OK",
            "text/event-stream",
            &responses(message("Verify the change")),
        );
        [first, next]
    });
    let mut master = -1;
    let mut slave = -1;
    let mut size = libc::winsize {
        ws_row: 24,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the two writable descriptors are initialized by openpty, and the window size lives through the call.
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::addr_of_mut!(size),
        )
    };
    assert_eq!(result, 0);
    // SAFETY: openpty returned two new, owned descriptors.
    let mut master = unsafe { File::from_raw_fd(master) };
    let slave = unsafe { File::from_raw_fd(slave) };
    // SAFETY: fcntl only changes the master's file status flags.
    assert_ne!(
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
        -1
    );
    let bin = root.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    if cfg!(target_os = "linux") {
        use std::os::unix::fs::PermissionsExt;
        let clipboard = bin.join("wl-paste");
        std::fs::write(
            &clipboard,
            b"#!/bin/sh
cat 'sample image.png'
",
        )
        .unwrap();
        std::fs::set_permissions(clipboard, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut child = cmd(root.path())
        .env("PATH", path)
        .env("VISUAL", r#"sh -c 'printf "from editor\n" >> "$1"' --"#)
        .env("TERM", "xterm")
        .args(["--api-base", &url, "--auth", "none"])
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave)
        .spawn()
        .unwrap();
    fn screen(master: &mut File, rendered: &mut Vec<u8>, marker: &[u8]) -> bool {
        let end = Instant::now() + Duration::from_secs(5);
        let mut buffer = [0; 8192];
        while Instant::now() < end {
            match master.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => rendered.extend_from_slice(&buffer[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => (),
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) => panic!("read terminal: {e}"),
            }
            if rendered.windows(marker.len()).any(|chunk| chunk == marker) {
                return true;
            }
            thread::sleep(Duration::from_millis(15));
        }
        false
    }
    let mut rendered = Vec::new();
    let started = screen(&mut master, &mut rendered, b"Ask anything")
        && screen(&mut master, &mut rendered, "⠈⠳⣄⡀⢀⣀⡤⠞⠁".as_bytes())
        && screen(&mut master, &mut rendered, b"\x1b[1mCrabHand")
        && screen(
            &mut master,
            &mut rendered,
            concat!("  v", env!("CARGO_PKG_VERSION")).as_bytes(),
        );
    let shortcuts = started
        && master.write_all(b"?").is_ok()
        && screen(&mut master, &mut rendered, b"search history")
        && master.write_all(b"\x1b").is_ok();
    rendered.clear();
    let edited = shortcuts
        && screen(&mut master, &mut rendered, b"Ask anything")
        && master.write_all(b"/zzzz\r").is_ok()
        && screen(&mut master, &mut rendered, b"No command /zzzz.")
        && master.write_all(b"\x03").is_ok()
        && master.write_all(b"/help\r").is_ok()
        && screen(&mut master, &mut rendered, b"Ctrl+G edits draft")
        && master.write_all(b"\x12help").is_ok()
        && screen(&mut master, &mut rendered, b"Search input history")
        && master.write_all(b"\r\x03").is_ok()
        && master.write_all(b"\x1bpoffline-choice\r").is_ok()
        && screen(&mut master, &mut rendered, b"offline-choice")
        && master.write_all(b"!!printf private-local\r").is_ok()
        && screen(&mut master, &mut rendered, b"private-local")
        && master
            .write_all(b"\x1b[200~from draft\n\x1b[201~\x1b[A\x1b[B\x07")
            .is_ok()
        && screen(&mut master, &mut rendered, b"Draft updated");
    let attached = edited
        && (!cfg!(target_os = "linux")
            || (master.write_all(b"\x16").is_ok()
                && screen(&mut master, &mut rendered, b"Clipboard image attached")));
    rendered.clear();
    let running = attached
        && master
            .write_all(b"\x1b[200~from terminal\nwith image \x1b[201~@sam")
            .is_ok()
        && screen(&mut master, &mut rendered, b"sample image.png")
        && master.write_all(b"\t\r").is_ok()
        && screen(&mut master, &mut rendered, b"Starting");
    rendered.clear();
    let private = running
        && master.write_all(b"!!printf private-%s active\r").is_ok()
        && screen(&mut master, &mut rendered, b"private-active");
    rendered.clear();
    let shared = private
        && master.write_all(b"!printf shared-%s active\r").is_ok()
        && screen(&mut master, &mut rendered, b"shared-active");
    rendered.clear();
    let answered = shared
        && go.send(()).is_ok()
        && screen(&mut master, &mut rendered, b"viewport reply")
        && screen(&mut master, &mut rendered, b"follow-up reply")
        && screen(&mut master, &mut rendered, b"Worked for");
    rendered.clear();
    let found = answered
        && master.write_all(b"/next\r").is_ok()
        && screen(&mut master, &mut rendered, b"Verify the change")
        && master.write_all(b"\t!").is_ok()
        && screen(&mut master, &mut rendered, b"Verify the change!")
        && master.write_all(b"\x03").is_ok()
        && master.write_all(b"\x06viewport").is_ok()
        && screen(&mut master, &mut rendered, b"Find conversation")
        && master.write_all(b"\x1b").is_ok();
    rendered.clear();
    let quit = found
        && screen(&mut master, &mut rendered, b"Ask anything")
        && master.write_all(b"/quit\r").is_ok()
        // Drain the final redraw before waiting so a small PTY buffer cannot block exit.
        && screen(&mut master, &mut rendered, b"Session saved");
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = if quit {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                break child.wait().unwrap();
            }
            thread::sleep(Duration::from_millis(15));
        }
    } else {
        let _ = child.kill();
        child.wait().unwrap()
    };
    assert!(
        started && answered && quit && status.success(),
        "{}",
        String::from_utf8_lossy(&rendered)
    );
    assert!(String::from_utf8_lossy(&rendered).contains("\x1b[?1049l"));
    let calls = task.join().unwrap();
    assert!(calls[1]["input"].to_string().contains("shared-active"));
    assert!(!calls[1]["input"].to_string().contains("private-active"));
    assert_eq!(calls[0]["model"], "offline-choice");
    assert!(!calls[0]["input"].to_string().contains("private-local"));
    if cfg!(target_os = "linux") {
        assert_eq!(calls[0]["input"][0]["content"].as_array().unwrap().len(), 3);
    }
    let text = calls[0]["input"][0]["content"][0]["text"].as_str().unwrap();
    assert_eq!(
        freehand_rs::instructions::user_text(text),
        "from draft\nfrom editor\nfrom terminal\nwith image @'sample image.png'"
    );
    assert_eq!(calls[0]["input"][0]["content"][1]["type"], "input_image");
    assert!(
        calls[0]["input"][0]["content"][1]["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
}

#[test]
fn interactive_export_uses_markdown_for_markdown_extensions_and_html_by_default() {
    let sandbox = tempfile::tempdir().unwrap();
    let root = sandbox.path();
    let mock = server(
        "/v1/responses",
        vec![(
            "200 OK",
            "text/event-stream",
            responses(message("Reply <&>")),
        )],
    );
    let initial = cmd(root)
        .args(["--api-base", &mock.url, "--auth", "none", "-p", "Export me"])
        .output()
        .unwrap();
    assert!(initial.status.success(), "{initial:?}");
    assert_eq!(mock.task.join().unwrap().len(), 1);

    let sessions = cmd(root).args(["sessions", "list"]).output().unwrap();
    assert!(sessions.status.success(), "{sessions:?}");
    let text = String::from_utf8(sessions.stdout).unwrap();
    let id = text.split_whitespace().next().unwrap();
    let cli = cmd(root).args(["sessions", "export", id]).output().unwrap();
    assert!(cli.status.success(), "{cli:?}");

    let mut interactive = cmd(root)
        .args(["-c", "--line"])
        .env("HOME", root)
        .env("USERPROFILE", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    interactive
        .stdin
        .take()
        .unwrap()
        .write_all(b"/export notes.md\n/export ~/second.MARKDOWN\n/export\n/quit\n")
        .unwrap();
    let result = interactive.wait_with_output().unwrap();
    assert!(result.status.success(), "{result:?}");
    for filename in ["notes.md", "second.MARKDOWN"] {
        assert_eq!(std::fs::read(root.join(filename)).unwrap(), cli.stdout);
    }
    let html = std::fs::read_to_string(root.join(format!("freehand-{id}.html"))).unwrap();
    assert!(html.starts_with("<!doctype html>"));
    assert!(html.contains("Reply &lt;&amp;&gt;"));
}

#[cfg(unix)]
#[test]
fn terminal_auto_reset_shares_account_consent_with_cli_and_can_disable_offline() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let codex = root.join("codex");
    std::fs::write(&codex, r#"#!/bin/sh
while read -r request; do
    case "$request" in
        *'"initialize"'*) echo '{"id":0,"result":{}}';;
        *'"account/read"'*) echo '{"id":1,"result":{"account":{"type":"chatgpt"},"userId":"test-user"}}';;
        *'"account/rateLimits/read"'*)
            echo '{"id":2,"result":{"accountId":"test-workspace","rateLimitResetCredits":{"availableCount":0}}}';;
    esac
done
"#).unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = cmd(root)
        .arg("--line")
        .env("PATH", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/auto-reset on\n/auto-reset\n/exit\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("0 available"));
    let status = cmd(root)
        .arg("auto-reset")
        .env("PATH", root)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("auto-reset: on"));
    let settings = std::fs::read_to_string(root.join("home/config.json")).unwrap();
    assert!(!settings.contains("test-user") && !settings.contains("test-workspace"));
    std::fs::remove_file(codex).unwrap();
    let off = cmd(root).args(["auto-reset", "off"]).output().unwrap();
    assert!(off.status.success());
    assert!(String::from_utf8_lossy(&off.stdout).contains("auto-reset: off"));
}

#[test]
fn a_custom_service_does_not_receive_the_providers_implicit_api_key() {
    let temp = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_request(&mut stream, |line| {
            assert!(!line.to_lowercase().starts_with("authorization:"))
        });
        reply(&mut stream, "401 Unauthorized", "application/json", "{}");
    });
    let output = cmd(temp.path())
        .args(["--api-base", &address, "-p", "local only"])
        .env("OPENAI_API_KEY", "local-placeholder")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--api-key-env"));
    task.join().unwrap();
}

#[test]
fn next_prompt_is_optional_and_never_submits_itself_or_adds_a_user_turn() {
    let temp = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        [
            "main reply",
            "Try another test",
            "!not a prompt",
            "last reply",
        ]
        .map(|text| ("200 OK", "text/event-stream", responses(message(text))))
        .into(),
    );
    let mut child = cmd(temp.path())
        .args(["--line", "--api-base", &mock.url, "--auth", "none"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/next status\n/next on\nfirst\n/next\n/next off\nsecond\n/exit\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    assert!(stdout.contains("Next: Try another test"));
    assert!(!stdout.contains("!not a prompt"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("No next prompt available"));
    let requests = mock.task.join().unwrap();
    assert_eq!(requests[1]["tools"], json!([]));
    assert!(requests[1]["input"].to_string().contains("main reply"));
    assert!(
        !requests[3]["input"]
            .to_string()
            .contains("Try another test")
    );
    assert_eq!(
        requests[3]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["role"] == "user")
            .count(),
        2
    );
}

#[test]
fn line_mode_does_not_forward_unsent_images_into_another_session() {
    let root = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        vec![("200 OK", "text/event-stream", responses(message("ok")))],
    );
    let mut child = cmd(root.path())
        .args([
            "--line",
            "--api-base",
            &mock.url,
            "--auth",
            "none",
            "--image",
            "absent.png",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/new\nnew message\n/exit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("images detached"));
    assert!(String::from_utf8_lossy(&out.stdout).contains("ok"));
    let calls = mock.task.join().unwrap();
    let user = calls[0]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["role"] == "user")
        .unwrap();
    let parts = user["content"].as_array().unwrap();
    assert!(parts.iter().any(|part| {
        part["text"]
            .as_str()
            .is_some_and(|s| s.contains("new message"))
    }));
    assert!(!parts.iter().any(|part| part["type"] == "input_image"));
}
