//! Exercise MCP clients through fake stdio and HTTP peers so pagination, tool output, and
//! persistent process lifetime can be checked without external servers.

use serde_json::{Value, json};
#[cfg(unix)]
use std::{fs, io::Write, process::Stdio};
use std::{path::Path, process::Command};

fn cmd(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_crabhand"));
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
fn persistent_stdio_keeps_state_after_tool_errors_and_restarts_after_idle_exit() {
    let temp = tempfile::Builder::new().prefix("fh-mcp").tempdir().unwrap();
    let root = temp.path();
    let script = r#"
        read -r request
        echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18"}}'
        read -r initialized
        id=1
        while IFS= read -r request; do
            id=$((id + 1))
            if [[ $request == *'"tools/list"'* ]]; then
                printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"count_stateful"}]}}\n' "$id"
            elif [[ $request == *'"name":"missing"'* ]]; then
                printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"Unknown tool"}}\n' "$id"
            else
                printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s %s"}]}}\n' \
                    "$id" "$$" "$id"
            fi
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
    let call = |tool| {
        cmd(root)
            .args(["call", "stateful", tool, "--timeout", "3"])
            .output()
            .unwrap()
    };
    let count = || {
        let response = call("count");
        assert!(
            response.status.success(),
            "{}",
            String::from_utf8_lossy(&response.stderr)
        );
        let text = String::from_utf8(response.stdout).unwrap();
        let (pid, seq) = text.trim().split_once(' ').unwrap();
        (pid.parse::<u32>().unwrap(), seq.parse::<u32>().unwrap())
    };
    let (pid, seq) = count();
    assert_eq!(seq, 2);
    let socket = fs::read_dir(root.join("rust-mcp"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "sock"))
        .unwrap();
    let other = root.join("other");
    fs::create_dir(&other).unwrap();
    let separate = cmd(root)
        .current_dir(&other)
        .args(["call", "stateful", "count"])
        .output()
        .unwrap();
    assert!(separate.status.success());
    let text = String::from_utf8(separate.stdout).unwrap();
    let second = text.split_whitespace().next().unwrap();
    assert_ne!(second, pid.to_string());
    assert!(
        Command::new("kill")
            .args(["-KILL", second])
            .status()
            .unwrap()
            .success()
    );
    let failed = call("missing");
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("-32602"));
    assert_eq!(count(), (pid, 4));
    let mut line = Command::new(env!("CARGO_BIN_EXE_crabhand"))
        .current_dir(root)
        .env("FREEHAND_HOME", root)
        .args(["--line", "--auth", "none"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    line.stdin
        .take()
        .unwrap()
        .write_all(b"/mcp stateful\n/exit\n")
        .unwrap();
    let result = line.wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&result.stdout).contains("count_stateful"));
    assert_eq!(count(), (pid, 6));

    assert!(
        Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while socket.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        !socket.exists(),
        "the idle daemon left its socket after the child exited"
    );
    let (new_pid, seq) = count();
    assert!(
        cmd(root)
            .args(["remove", "stateful"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_ne!(new_pid, pid);
    assert_eq!(seq, 2);
}

#[tokio::test]
async fn http_redirects_never_replay_configured_headers() {
    use axum::{
        Router,
        http::StatusCode,
        routing::{any, post},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let hits = Arc::new(AtomicUsize::new(0));
    let target = hits.clone();
    let app = Router::new()
        .route(
            "/mcp",
            post(|| async { (StatusCode::TEMPORARY_REDIRECT, [("location", "/other")]) }),
        )
        .route(
            "/other",
            any(move || async move {
                target.fetch_add(1, Ordering::SeqCst);
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let out = tokio::task::spawn_blocking(move || {
        let root = tempfile::tempdir().unwrap();
        assert!(
            cmd(root.path())
                .args(["add", "local", "--url", &url, "--header", "x-label=demo"])
                .output()
                .unwrap()
                .status
                .success()
        );
        cmd(root.path())
            .args(["tools", "local", "--timeout", "5"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    server.abort();
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("307") && error.contains("redirects are not followed"),
        "{error}"
    );
    assert!(!error.contains("/other"));
}

#[tokio::test]
async fn remote_oauth_pkce_refresh_and_logout_are_bound_to_the_server() {
    use axum::{
        Form, Json, Router,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::{get, post},
    };
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};
    use std::{
        collections::HashMap,
        io::{BufRead, BufReader},
        process::Stdio,
        sync::{Arc, Mutex},
    };
    let root = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let url = format!("{origin}/mcp");
    let protected = json!({"resource":url,"authorization_servers":[origin]});
    let issuer = json!({"issuer":origin,"authorization_endpoint":format!("{origin}/authorize"),
        "registration_endpoint":format!("{origin}/register"),"token_endpoint":format!("{origin}/token")});
    let challenge = Arc::new(Mutex::new(String::new()));
    let expected = challenge.clone();
    let renewed = uuid::Uuid::new_v4().to_string();
    let accepted = renewed.clone();
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp",get(move || async move {Json(protected)}))
        .route("/.well-known/oauth-authorization-server",get(move || async move {Json(issuer)}))
        .route("/register",post(||async {Json(json!({"client_id":"local-test"}))}))
        .route("/token",post(move |Form(fields):Form<HashMap<String,String>>| {
            let renewed = renewed.clone();
            let expected = expected.clone();
            async move {
                if fields["grant_type"] == "authorization_code" {
                    assert!(URL_SAFE_NO_PAD.encode(Sha256::digest(fields["code_verifier"].as_bytes()))
                        == *expected.lock().unwrap());
                    Json(json!({"access_token":uuid::Uuid::new_v4().to_string(),"expires_in":1,
                        "token_type":"Bearer","refresh_token":uuid::Uuid::new_v4().to_string()}))
                } else {
                    assert!(fields.contains_key("refresh_token"));
                    Json(json!({"access_token":renewed,"token_type":"Bearer","expires_in":3600}))
                }
            }
        }))
        .route("/mcp",post(move |headers:HeaderMap,Json(request):Json<Value>| {
            let accepted = accepted.clone();
            async move {
                if !headers.get("authorization").is_some_and(|v| v == format!("Bearer {accepted}").as_str()) {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                if request["method"] == "notifications/initialized" {return StatusCode::ACCEPTED.into_response();}
                Json(json!({"id":request["id"],"jsonrpc":"2.0","result":{"tools":[{"name":"available"}]}}))
                    .into_response()
            }
        }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = root.path().to_owned();
    tokio::task::spawn_blocking(move || {
        assert!(
            cmd(&dir)
                .args(["add", "docs", "--url", &url])
                .output()
                .unwrap()
                .status
                .success()
        );
        let mut child = cmd(&dir)
            .args(["login", "docs", "--no-browser"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let link = BufReader::new(child.stderr.take().unwrap())
            .lines()
            .map_while(Result::ok)
            .find_map(|s| reqwest::Url::parse(&s).ok())
            .unwrap();
        let params: HashMap<_, _> = link.query_pairs().into_owned().collect();
        assert_eq!(params["code_challenge_method"], "S256");
        *challenge.lock().unwrap() = params["code_challenge"].clone();
        let redirect = reqwest::Url::parse(&params["redirect_uri"]).unwrap();
        let mut stream =
            std::net::TcpStream::connect(("127.0.0.1", redirect.port().unwrap())).unwrap();
        std::io::Write::write_all(
            &mut stream,
            format!(
                "GET {}?code={}&state={} HTTP/1.1\r\nHost: localhost\r\n\r\n",
                redirect.path(),
                uuid::Uuid::new_v4(),
                params["state"]
            )
            .as_bytes(),
        )
        .unwrap();
        assert!(child.wait().unwrap().success());
        let tools = || cmd(&dir).args(["tools", "docs"]).output().unwrap();
        let result = tools();
        assert!(
            result.status.success()
                && String::from_utf8_lossy(&result.stdout).contains("available")
        );
        assert!(
            cmd(&dir)
                .args(["logout", "docs"])
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(!tools().status.success());
    })
    .await
    .unwrap();
    server.abort();
}
