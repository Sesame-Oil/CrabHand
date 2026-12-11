//! Exercise the background service through its launcher. An endpoint is reusable only if its
//! health check and build identity still match the new client.

use serde_json::Value;
use std::{path::Path, process::Command};

fn cmd(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_crabhand"));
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
    assert_eq!(first["reused"], false);
    let address = reqwest::Url::parse(first["url"].as_str().unwrap()).unwrap();
    assert_eq!(address.host_str(), Some("127.0.0.1"));
    let token = address.query_pairs().find(|(k, _)| k == "token").unwrap().1;
    let reused = start();
    assert_eq!(reused["reused"], true);
    assert!(
        reused["url"] == first["url"],
        "the service should be reused"
    );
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

#[tokio::test]
async fn starting_a_new_build_replaces_the_idle_daemon() {
    let temp = tempfile::tempdir().unwrap();
    let start = |build: &str| {
        let out = cmd(temp.path())
            .env("FREEHAND_RUST_WEB_BUILD", build)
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
    let first = start("previous-test-build");
    let second = start("next-test-build");
    assert!(first["url"] != second["url"]);
    let reused = start("next-test-build");
    assert_eq!(reused["reused"], true);
    assert!(reused["url"] == second["url"]);
    let address = reqwest::Url::parse(second["url"].as_str().unwrap()).unwrap();
    let token = address
        .query_pairs()
        .find(|(key, _)| key == "token")
        .unwrap()
        .1;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let health: Value = http
        .get(address.join("api/ping").unwrap())
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["build"], "next-test-build");
    http.post(address.join("api/shutdown").unwrap())
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
}
