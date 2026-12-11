use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Notify,
    time::timeout,
};

struct Editor {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Editor {
    fn start(cwd: &Path, api: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_freehand-rs"))
            .current_dir(cwd)
            .env("FREEHAND_HOME", cwd.join("home"))
            .env("NO_PROXY", "127.0.0.1")
            .args(["--api-base", api, "--auth", "none", "--no-stream", "acp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    async fn send(&mut self, value: Value) {
        self.input
            .write_all(format!("{value}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn req(&mut self, id: u64, method: &str, params: Value) {
        self.send(json!({"jsonrpc":"2.0","method":method,"id":id,"params":params}))
            .await;
    }

    async fn next(&mut self) -> Value {
        let mut text = String::new();
        let count = timeout(Duration::from_secs(5), self.output.read_line(&mut text))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(count, 0);
        serde_json::from_str(&text).unwrap()
    }

    async fn close(self) {
        let Self {
            mut child,
            input,
            output: _,
        } = self;
        drop(input);
        let status = timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success());
    }
}

#[tokio::test]
async fn acp_create_prompt_cancel_and_replay() {
    let requested = Arc::new(Notify::new());
    let called = requested.clone();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(payload): Json<Value>| {
            let called = called.clone();
            async move {
                let user = payload["input"].as_array().unwrap().last().unwrap();
                if user["content"][0]["text"] == "wait" {
                    called.notify_one();
                    std::future::pending::<()>().await;
                }
                assert_eq!(user["content"][0]["text"], "question\n\nfile: example.txt");
                assert_eq!(
                    user["content"][1]["image_url"],
                    "data:image/png;base64,iVBORw0KGgo="
                );
                Json(
                    json!({"status":"completed","output":[{"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":"answer"}]}]}),
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}/v1", listener.local_addr().unwrap());
    let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let mut editor = Editor::start(&cwd, &api);
    editor.req(0, "session/new", json!({"cwd":cwd})).await;
    assert_eq!(editor.next().await["error"]["code"], -32600);
    editor
        .req(1, "initialize", json!({"protocolVersion":1}))
        .await;
    assert_eq!(editor.next().await["result"]["protocolVersion"], 1);
    editor
        .req(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await;
    let created = editor.next().await;
    let sid = created["result"]["sessionId"].as_str().unwrap();
    editor
        .req(
            3,
            "session/prompt",
            json!({"sessionId":sid,"prompt":[{"type":"image","mimeType":"image/jpeg",
        "data":"iVBORw0KGgo="}]}),
        )
        .await;
    assert_eq!(editor.next().await["error"]["code"], -32602);
    editor
        .req(
            4,
            "session/prompt",
            json!({"sessionId":sid,"prompt":[{"type":"text","text":"question"},
        {"type":"resource_link","name":"file","uri":"example.txt"},
        {"type":"image","mimeType":"image/png","data":"iVBORw0KGgo="}]}),
        )
        .await;
    let response = editor.next().await;
    assert_eq!(response["method"], "session/update");
    assert_eq!(response["params"]["update"]["content"]["text"], "answer");
    assert_eq!(editor.next().await["result"]["stopReason"], "end_turn");
    editor
        .req(
            5,
            "session/prompt",
            json!({"sessionId":sid,"prompt":[{"type":"text","text":"wait"}]}),
        )
        .await;
    timeout(Duration::from_secs(5), requested.notified())
        .await
        .unwrap();
    editor
        .req(
            6,
            "session/prompt",
            json!({"sessionId":sid,"prompt":[{"type":"text","text":"busy"}]}),
        )
        .await;
    assert_eq!(editor.next().await["error"]["code"], -32000);
    editor
        .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}))
        .await;
    let response = editor.next().await;
    assert_eq!(response["id"], 5);
    assert_eq!(response["result"]["stopReason"], "cancelled");
    editor.close().await;
    let mut editor = Editor::start(&cwd, &api);
    editor
        .req(7, "initialize", json!({"protocolVersion":1}))
        .await;
    assert_eq!(editor.next().await["id"], 7);
    editor
        .req(8, "session/load", json!({"sessionId":sid,"cwd":cwd}))
        .await;
    for kind in [
        "user_message_chunk",
        "user_message_chunk",
        "agent_message_chunk",
        "user_message_chunk",
    ] {
        assert_eq!(
            editor.next().await["params"]["update"]["sessionUpdate"],
            kind
        );
    }
    assert_eq!(editor.next().await["result"], json!({}));
    editor.close().await;
    mock.abort();
}
