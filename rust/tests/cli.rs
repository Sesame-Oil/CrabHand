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
        ],
    );
    let mut child = cmd(temp.path())
        .args([
            "--api-base",
            &mock.url,
            "--auth",
            "none",
            "--snapshots",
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
            break;
        }
        assert!(Instant::now() < until);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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
    let out = http
        .post(format!("{url}api/snapshots/undo"))
        .header("x-freehand-token", token)
        .json(&json!({"session":sid}))
        .send()
        .await
        .unwrap();
    assert_eq!(out.status(), 200);
    assert!(!temp.path().join("web.txt").exists());
    let calls = mock.task.join().unwrap();
    assert_eq!(calls.len(), 2);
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
#[cfg(unix)]
fn full_screen_terminal_runs_a_prompt_and_leaves_alternate_screen() {
    use std::{
        fs::File,
        io::ErrorKind,
        os::fd::{AsRawFd, FromRawFd},
    };
    let root = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        vec![(
            "200 OK",
            "text/event-stream",
            responses(message("viewport reply")),
        )],
    );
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
            std::ptr::null(),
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
    let mut child = cmd(root.path())
        .env("TERM", "xterm")
        .args(["--api-base", &mock.url, "--auth", "none", "--tui"])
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
    let started = screen(&mut master, &mut rendered, b"Freehand Rust");
    let answered = started
        && master.write_all(b"from terminal\r").is_ok()
        && screen(&mut master, &mut rendered, b"viewport reply");
    let exited = answered
        && master.write_all(b"/quit\r").is_ok()
        && screen(&mut master, &mut rendered, b"\x1b[?1049l");
    if !exited {
        let _ = child.kill();
    }
    let status = child.wait().unwrap();
    assert!(
        started && answered && exited && status.success(),
        "{}",
        String::from_utf8_lossy(&rendered)
    );
    let calls = mock.task.join().unwrap();
    assert_eq!(calls[0]["input"][0]["content"][0]["text"], "from terminal");
}
