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
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand-rs"));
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

fn responses(item: Value) -> String {
    sse(&[
        json!({"type":"response.output_item.done", "output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"status":"completed","output":[],"usage":{"input_tokens":7,"output_tokens":3}}}),
    ])
}

fn message(text: &str) -> Value {
    json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]})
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
    let out = cmd(root).args(["-c", "-p", "what next?"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"continued\n");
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

#[tokio::test]
async fn browser_api_denies_missing_key_and_runs_a_task() {
    let temp = tempfile::tempdir().unwrap();
    let commands = temp.path().join("home/commands");
    std::fs::create_dir_all(&commands).unwrap();
    std::fs::write(commands.join("check.md"), "Check $ARGUMENTS.").unwrap();
    let mock = server(
        "/v1/responses",
        vec![(
            "200 OK",
            "text/event-stream",
            responses(message("web worked")),
        )],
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
        .json(&json!({"text":"/check the website"}))
        .send()
        .await
        .unwrap();
    assert_eq!(out.status(), 202);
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
            break;
        }
        assert!(Instant::now() < until);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let calls = mock.task.join().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0]["input"][0]["content"][0]["text"],
        "Check the website."
    );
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
    let requests = mock.task.join().unwrap();
    assert_eq!(
        requests[0]["input"][0]["content"][0]["text"],
        "/notes releases"
    );
    assert_eq!(
        requests[1]["input"][0]["content"][0]["text"],
        "Write notes on releases."
    );
}
