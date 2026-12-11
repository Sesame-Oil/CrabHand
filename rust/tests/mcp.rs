use serde_json::{Value, json};
#[cfg(unix)]
use std::{fs, io::Write, process::Stdio};
use std::{path::Path, process::Command};

fn cmd(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand-rs"));
    cmd.current_dir(root)
        .env("FREEHAND_HOME", root)
        .env("NO_PROXY", "127.0.0.1")
        .arg("mcp");
    cmd
}

#[test]
#[cfg(unix)]
fn stdio_handshake_pagination_and_tool_results() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("config.json"), r#"{"unrecognized":{"value":42}}"#).unwrap();
    let script = r#"
        read -r request
        [[ $request == *'"method":"initialize"'* && $DEMO_LABEL == expanded ]] || exit 9
        printf '%s\n' 'MCP boot message' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18"}}'
        read -r initialized
        [[ $initialized == *'"method":"notifications/initialized"'* ]] || exit 10
        read -r request
        if [[ $request == *'"method":"tools/list"'* ]]; then
            printf '%s\n' '{"jsonrpc":"2.0","id":"p","method":"ping"}'
            read -r ping
            [[ $ping == *'"id":"p"'* && $ping == *'"result":{}'* ]] || exit 11
            echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"first"}],"nextCursor":"next"}}'
            read -r page
            [[ $page == *'"cursor":"next"'* ]] || exit 12
            echo '{"jsonrpc":"2.0","id":3,"result":{"tools":[{"name":"second","inputSchema":{"type":"object"}}]}}'
        elif [[ $request == *'"method":"tools/call"'* && $request == *'"value":3'* ]]; then
            echo '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"three"}]}}'
        else
            echo '{"jsonrpc":"2.0","id":2,"result":{"isError":true,"content":[{"type":"text","text":"bad"}]}}'
        fi
    "#;
    let out = cmd(root)
        .args([
            "add",
            "example",
            "--env",
            "DEMO_LABEL=${MCP_TEST_LABEL}",
            "--",
            "bash",
            "-c",
            script,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let config: Value =
        serde_json::from_slice(&fs::read(root.join("config.json")).unwrap()).unwrap();
    assert_eq!(config["unrecognized"]["value"], 42);
    assert_eq!(
        config["mcp_servers"]["example"]["env"]["DEMO_LABEL"],
        "${MCP_TEST_LABEL}"
    );
    let output = cmd(root)
        .env("MCP_TEST_LABEL", "expanded")
        .args(["tools", "example", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let items: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(items[0]["name"], "first");
    assert_eq!(items[1]["inputSchema"]["type"], "object");

    let mut child = cmd(root)
        .env("MCP_TEST_LABEL", "expanded")
        .args(["call", "example", "second", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"value":3}"#)
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"three\n");
    let out = cmd(root)
        .env("MCP_TEST_LABEL", "expanded")
        .args(["call", "example", "second"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(out.stdout, b"bad\n");
    assert!(
        cmd(root)
            .args(["remove", "example"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(freehand_rs::mcp::servers(root).unwrap().is_empty());
}

#[tokio::test]
async fn http_negotiates_session_and_reads_multiline_events() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
    };
    let app = Router::new().route(
        "/mcp",
        post(|headers: HeaderMap, Json(msg): Json<Value>| async move {
            assert_eq!(headers["x-test-label"], "demo");
            if msg["method"] == "initialize" {
                assert!(!headers.contains_key("mcp-session-id"));
                return (
                    [("mcp-session-id", "session-id")],
                    Json(json!({"jsonrpc":"2.0", "id":msg["id"],
                "result":{"protocolVersion":"2025-03-26"}})),
                )
                    .into_response();
            }
            assert_eq!(headers["mcp-session-id"], "session-id");
            assert_eq!(headers["mcp-protocol-version"], "2025-03-26");
            if msg["method"] == "notifications/initialized" {
                return StatusCode::ACCEPTED.into_response();
            }
            assert_eq!(msg["method"], "tools/list");
            (
                [("content-type", "text/event-stream")],
                format!(
                    ": heartbeat\r\n\r\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{},\r\n\
             data: \"result\":{{\"tools\":[{{\"name\":\"weather\"}}]}}}}\r\n\r\n",
                    msg["id"]
                ),
            )
                .into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let temp = tempfile::tempdir().unwrap();
    let out = cmd(temp.path())
        .args([
            "add",
            "local",
            "--url",
            &url,
            "--header",
            "x-test-label=demo",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = tokio::task::spawn_blocking(move || {
        cmd(temp.path())
            .args(["tools", "local", "--json", "--timeout", "5"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()[0]["name"],
        "weather"
    );
    server.abort();
}

#[test]
#[cfg(unix)]
fn persistent_stdio_keeps_state_between_invocations() {
    let temp = tempfile::Builder::new().prefix("fh-mcp").tempdir().unwrap();
    let root = temp.path();
    let script = r#"
        read -r request
        echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18"}}'
        read -r initialized
        id=1
        while IFS= read -r request; do
            id=$((id + 1))
            printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}]}}\n' "$id" "$id"
        done
    "#;
    let out = cmd(root)
        .args([
            "add",
            "stateful",
            "--persistent",
            "--",
            "bash",
            "-c",
            script,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let one = cmd(root)
        .args(["call", "stateful", "count", "--timeout", "3"])
        .output()
        .unwrap();
    let two = cmd(root)
        .args(["call", "stateful", "count", "--timeout", "3"])
        .output()
        .unwrap();
    assert!(
        cmd(root)
            .args(["remove", "stateful"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        one.status.success(),
        "{}",
        String::from_utf8_lossy(&one.stderr)
    );
    assert!(
        two.status.success(),
        "{}",
        String::from_utf8_lossy(&two.stderr)
    );
    assert_eq!(one.stdout, b"2\n");
    assert_eq!(two.stdout, b"3\n");
}
