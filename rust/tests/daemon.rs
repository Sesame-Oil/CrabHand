use serde_json::Value;
use std::{path::Path, process::Command};

fn cmd(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand-rs"));
    cmd.current_dir(root)
        .env("FREEHAND_HOME", root.join("home"));
    cmd
}

#[tokio::test]
async fn daemon_reuses_an_authenticated_loopback_service_until_shutdown() {
    let temp = tempfile::tempdir().unwrap();
    let start = || {
        let out = cmd(temp.path())
            .args(["web", "--background"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let first = start();
    assert_eq!(first["backend"], "rust");
    let address = reqwest::Url::parse(first["url"].as_str().unwrap()).unwrap();
    assert_eq!(address.host_str(), Some("127.0.0.1"));
    let token = address.query_pairs().find(|(k, _)| k == "token").unwrap().1;
    assert!(start() == first, "the service should be reused");
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let ping = address.join("api/ping").unwrap();
    assert_eq!(client.get(ping.clone()).send().await.unwrap().status(), 403);
    assert_eq!(
        client
            .get(ping)
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let shutdown = address.join("api/shutdown").unwrap();
    assert_eq!(
        client
            .post(shutdown)
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}
