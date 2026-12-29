//! Use local catalog and provider replies to distinguish saved choices, live discovery, and
//! cached reasoning capabilities across connection switches.

use axum::{Json, Router, http::StatusCode, routing::get};
use freehand_rs::{config, session::Session};
use reqwest::{Client, RequestBuilder, header::HeaderMap};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

fn command(path: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_crabhand"));
    command
        .current_dir(path)
        .env("FREEHAND_HOME", path.join("home"))
        .env("NO_PROXY", "127.0.0.1");
    command
}

struct Web {
    child: Child,
    url: String,
    http: Client,
}

impl Web {
    fn start(path: &Path) -> Self {
        let mut web = Self {
            child: command(path)
                .args(["web", "--no-browser"])
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
            url: String::new(),
            http: Client::new(),
        };
        let mut line = String::new();
        BufReader::new(web.child.stderr.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let (url, token) = line
            .trim()
            .strip_prefix("Freehand Rust browser UI: ")
            .unwrap()
            .split_once('#')
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-freehand-token", token.parse().unwrap());
        web.url = url.to_owned();
        web.http = Client::builder()
            .default_headers(headers)
            .no_proxy()
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap();
        web
    }

    fn get(&self, path: &str) -> RequestBuilder {
        self.http.get(format!("{}{path}", self.url))
    }

    fn change(&self, body: Value) -> RequestBuilder {
        self.http
            .post(format!("{}api/connections", self.url))
            .json(&body)
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn reply(request: RequestBuilder, status: u16) -> Value {
    let response = request.send().await.unwrap();
    let actual = response.status().as_u16();
    let body: Value = response.json().await.unwrap();
    assert_eq!(actual, status, "{body}");
    body
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

fn profile(base: &str, id: Option<&str>, default: bool) -> Value {
    json!({"operation":"save","id":id,"name":"Local","default":default,
        "config":{"provider":"openai-chat","auth":"none","api_base":base,"model":"local"}})
}

#[test]
fn explicit_model_survives_restart_but_startup_overrides_do_not() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let home = root.join("home");
    config::edit_document(&home, |settings| {
        settings.insert("model".into(), json!("original"));
        settings.insert("api_base".into(), json!("http://127.0.0.1:1/v1"));
        settings.insert("auth".into(), json!("none"));
        settings.insert("custom".into(), json!(42));
        Ok(())
    })
    .unwrap();
    let run = |args: &[&str], input: &[u8]| {
        let mut child = command(root)
            .arg("--line")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        stderr.into_owned()
    };
    run(&[], b"/model chosen\n");
    assert!(run(&["--model", "temporary"], b"").contains("temporary"));
    run(
        &["--api-base", "http://127.0.0.1:2/v1"],
        b"/model other-endpoint\n",
    );
    assert!(run(&[], b"").contains("chosen"));
    assert_eq!(config::document(&home).unwrap()["custom"], 42);
}

#[test]
fn inactive_connection_cannot_replace_the_default_even_at_the_same_endpoint() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    for id in ["old", "new"] {
        let change = profile("http://127.0.0.1:1/v1", Some(id), true);
        freehand_rs::connections::change(home, serde_json::from_value(change).unwrap()).unwrap();
    }
    let old = freehand_rs::connections::pick(home, "old", false).unwrap();
    let mut session = Session::create(home, home.to_owned(), old.clone()).unwrap();
    let next = freehand_rs::models::selection(home, old, Some("session-only"), None).unwrap();
    let before = config::document(home).unwrap();
    session.switch_model(next).unwrap();
    assert_eq!(session.config.model, "session-only");
    assert_eq!(config::document(home).unwrap(), before);
}

#[tokio::test]
async fn saved_models_follow_connection_identity_and_live_refresh_bypasses_the_list() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("home");
    let hits = Arc::new(AtomicUsize::new(0));
    let requests = hits.clone();
    let base = serve(Router::new().route(
        "/v1/models",
        get(move || async move {
            requests.fetch_add(1, Ordering::SeqCst);
            Json(json!({"data":[{"id":"from-provider"}]}))
        }),
    ))
    .await;
    let endpoint = format!("{base}/v1");
    let web = Web::start(&root);
    let first = reply(web.change(profile(&endpoint, None, true)), 200).await;
    let cid = first["id"].as_str().unwrap();
    let other = reply(web.change(profile(&endpoint, None, false)), 200).await;
    let other_id = other["id"].as_str().unwrap();
    for (id, names) in [
        (cid, json!([" z ", "local", "z", ""])),
        (other_id, json!(["other-only"])),
    ] {
        reply(
            web.change(json!({"operation":"models","id":id,"models":names})),
            200,
        )
        .await;
    }

    let cfg = config::Config::new(
        config::settings(&home).unwrap(),
        config::Settings::default(),
        false,
    )
    .unwrap();
    let session = Session::create(&home, root.clone(), cfg).unwrap();
    let stored = std::fs::read_to_string(session.dir.join("config.json")).unwrap();
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored["connection_id"], cid);
    assert!(stored.get("models").is_none());
    let saved = json!([{"slug":"z"},{"slug":"local"}]);
    let session_path = format!("api/models?session={}", session.info.id);
    let active = reply(web.get("api/models"), 200).await;
    assert_eq!(active["models"], saved);
    assert_eq!(active["current"], "local");
    assert_eq!(reply(web.get(&session_path), 200).await["models"], saved);
    assert_eq!(
        reply(web.get(&format!("api/models?connection={other_id}")), 200).await["models"],
        json!([{"slug":"other-only"}]),
    );

    let terminal = tokio::task::spawn_blocking({
        let root = root.clone();
        move || {
            let mut cli = command(&root)
                .arg("--line")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            cli.stdin.take().unwrap().write_all(b"/model\n").unwrap();
            cli.wait_with_output().unwrap()
        }
    })
    .await
    .unwrap();
    assert!(terminal.status.success());
    assert!(
        String::from_utf8(terminal.stdout)
            .unwrap()
            .contains("z\nlocal")
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let live = reply(
        web.get(&format!("api/models?connection={cid}&live=true")),
        200,
    )
    .await;
    assert_eq!(live["models"][0]["slug"], "from-provider");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    reply(
        web.change(json!({"operation":"models","id":cid,"models":["new-pinned"]})),
        200,
    )
    .await;
    assert_eq!(
        reply(web.get("api/models"), 200).await["models_scope"],
        active["models_scope"]
    );
    reply(
        web.change(profile(&format!("{base}/moved/v1"), Some(cid), false)),
        200,
    )
    .await;
    let changed = reply(web.get("api/models"), 200).await;
    assert_eq!(changed["models"], json!([{"slug":"new-pinned"}]));
    assert_ne!(changed["models_scope"], active["models_scope"]);
    let old_session = reply(web.get(&session_path), 200).await;
    assert_eq!(old_session["models"][0]["slug"], "from-provider");
    assert_eq!(old_session["models_scope"], active["models_scope"]);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn model_list_validation_and_discovery_errors_match_python_contracts() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("home");
    let base = serve(Router::new().route(
        "/v1/models",
        get(|| async { (StatusCode::NOT_FOUND, "fixture-private-response") }),
    ))
    .await;
    let web = Web::start(&root);
    let created = reply(web.change(profile(&format!("{base}/v1"), None, true)), 200).await;
    let cid = created["id"].as_str().unwrap();
    let save = |models| web.change(json!({"operation":"models","id":cid,"models":models}));
    for (input, expected) in [
        (json!([42]), "list of model IDs"),
        (json!(["m".repeat(1001)]), "got 1001"),
        (json!(["bad\nid"]), "without control characters"),
        (
            json!(
                (0..1000)
                    .map(|n| format!("{n:03}{}", "x".repeat(97)))
                    .collect::<Vec<_>>()
            ),
            "100000",
        ),
    ] {
        let error = reply(save(input), 400).await;
        assert!(
            error["error"].as_str().unwrap().contains(expected),
            "{error}"
        );
    }
    reply(
        web.change(json!({"operation":"models","id":"missing","models":["x"]})),
        404,
    )
    .await;
    reply(save(json!(["valid"])), 200).await;
    reply(save(json!([])), 200).await;
    assert!(
        config::document(&home).unwrap()["connections"][cid]
            .get("models")
            .is_none()
    );
    config::edit_document(&home, |document| {
        document.get_mut("connections").unwrap()[cid]["models"] = json!("hand-edited");
        Ok(())
    })
    .unwrap();
    let overview = reply(web.get("api/connections"), 200).await;
    let selected = overview["connections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == cid)
        .unwrap();
    assert!(selected["models"].is_null());
    reply(
        web.change(profile(&format!("{base}/v1"), Some(cid), false)),
        200,
    )
    .await;
    assert!(
        config::document(&home).unwrap()["connections"][cid]
            .get("models")
            .is_none()
    );
    let error = reply(web.get("api/models"), 502).await;
    assert_eq!(error["code"], "discovery_unsupported");
    assert!(!error.to_string().contains("fixture-private-response"));
    let cli = tokio::task::spawn_blocking(move || command(&root).arg("models").output().unwrap())
        .await
        .unwrap();
    assert!(!cli.status.success());
    assert!(cli.stdout.is_empty());
    let stderr = String::from_utf8(cli.stderr).unwrap();
    assert_eq!(stderr.trim(), error["error"].as_str().unwrap());
    assert!(!stderr.contains("fixture-private-response"));

    let variable = format!("MISSING_MODEL_KEY_{}", uuid::Uuid::new_v4().simple());
    reply(
        web.change(json!({"operation":"save","name":"Anthropic","default":true,
        "config":{"provider":"anthropic","auth":"api_key","api_key_env":variable}})),
        200,
    )
    .await;
    let error = reply(web.get("api/models"), 502).await;
    assert_eq!(error["code"], "discovery_credentials");
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains("crabhand login anthropic")
    );
    assert!(error["error"].as_str().unwrap().contains(&variable));
}

#[tokio::test]
async fn a_gateway_profile_keeps_its_saved_list_across_provider_routes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let web = Web::start(&root);
    let base = serve(Router::new().route(
        "/v1/models",
        get(|| async { Json(json!({"data":[{"id":"live-gateway"}]})) }),
    ))
    .await;
    let profile = reply(web.change(json!({"operation":"save","name":"Gateway","default":true,
        "config":{"provider":"openai-responses","model":"claude-test","gateway":{"api_base":format!("{base}/v1")}}})), 200).await;
    let cid = profile["id"].as_str().unwrap();
    reply(
        web.change(json!({"operation":"models","id":cid,"models":["claude-test","gpt-test"]})),
        200,
    )
    .await;
    let home = root.join("home");
    let cfg = config::Config::new(
        config::settings(&home).unwrap(),
        config::Settings::default(),
        false,
    )
    .unwrap();
    assert_eq!(cfg.provider, config::Provider::Anthropic);
    let session = Session::create(&home, root, cfg).unwrap();
    let picker = reply(
        web.get(&format!("api/models?session={}", session.info.id)),
        200,
    )
    .await;
    assert_eq!(
        picker["models"],
        json!([{"slug":"claude-test"},{"slug":"gpt-test"}])
    );
    let info = session.info.clone();
    drop(session);
    let request = web
        .http
        .post(format!("{}api/sessions", web.url))
        .json(&json!({"session":info.id,"action":"model","model":"gpt-test"}));
    assert_eq!(reply(request, 200).await["model"], "gpt-test");
    let config = config::Config::new(
        config::settings(&home).unwrap(),
        config::Settings::default(),
        false,
    )
    .unwrap();
    let switched = freehand_rs::session::read_config(&home, &info).unwrap();
    assert_eq!(switched.provider, config::Provider::OpenaiResponses);
    assert_eq!(switched.api_base, format!("{base}/v1"));
    let current = reply(web.get(&format!("api/models?session={}", info.id)), 200).await;
    assert_eq!(current["models_scope"], picker["models_scope"]);
    assert_eq!(current["current"], "gpt-test");
    assert_eq!(config.model, "gpt-test");
    assert_eq!(config.provider, config::Provider::OpenaiResponses);
    let saved = config::document(&home).unwrap();
    assert_eq!(saved["connections"][cid]["config"]["model"], "gpt-test");
    assert_eq!(
        saved["connections"][cid]["models"],
        json!(["claude-test", "gpt-test"])
    );
}

#[tokio::test]
async fn offered_efforts_follow_the_connection_and_fit_when_switching_models() {
    use axum::routing::post;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("home");
    let endpoint = serve(Router::new().route("/v1/chat/completions", post(|| async {
        Json(json!({"choices":[{"message":{"role":"assistant","content":"Ready"},"finish_reason":"stop"}]}))
    }))).await;
    let web = Web::start(&root);
    let created = reply(
        web.change(json!({
            "operation":"save","name":"Fixture","default":true,
            "config":{"provider":"openai-chat","auth":"none","api_base":format!("{endpoint}/v1"),
                     "model":"fixture-first","reasoning_effort":"medium"}
        })),
        200,
    )
    .await;
    let cid = created["id"].as_str().unwrap();
    std::fs::write(
        home.join("models.json"),
        json!({"efforts":{"127.0.0.1":{
            "fixture-first":"low high max","fixture-toggle":"none high","fixture-fixed":""
        }}})
        .to_string(),
    )
    .unwrap();
    reply(web.change(json!({
        "operation":"models","id":cid,"models":["fixture-first","fixture-toggle","fixture-fixed"]
    })), 200).await;
    let settings = reply(web.get("api/settings"), 200).await;
    assert_eq!(settings["efforts"], json!(["low", "high", "max"]));
    assert_eq!(settings["reasoning_effort"], "high");
    let list = reply(web.get("api/models"), 200).await;
    assert_eq!(list["efforts"]["fixture-fixed"], json!([]));
    let invalid = web
        .http
        .post(format!("{}api/settings", web.url))
        .json(&json!({"key":"reasoning_effort","value":"medium"}));
    reply(invalid, 409).await;

    let cli_root = root.clone();
    let rejected = tokio::task::spawn_blocking(move || {
        command(&cli_root)
            .args(["--effort", "medium", "-p", "Check this"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(rejected.status.code(), Some(2));
    assert!(
        String::from_utf8(rejected.stderr)
            .unwrap()
            .contains("low, high, max")
    );
    assert!(!home.join("rust-sessions").exists());

    let mut cfg = config::Config::new(
        config::settings(&home).unwrap(),
        config::Settings::default(),
        false,
    )
    .unwrap();
    freehand_rs::models::fit_effort(&home, &mut cfg);
    let session = Session::create(&home, root, cfg).unwrap();
    let sid = session.info.id.clone();
    drop(session);
    let action = |value| {
        web.http
            .post(format!("{}api/sessions", web.url))
            .json(&value)
    };
    reply(
        action(json!({"session":sid,"action":"model","effort":"max"})),
        200,
    )
    .await;
    let saved: Value =
        serde_json::from_slice(&std::fs::read(home.join("config.json")).unwrap()).unwrap();
    assert_eq!(saved["reasoning_effort"], "max");
    assert_eq!(
        saved["connections"][&cid]["config"]["reasoning_effort"],
        "max"
    );
    let changed = reply(
        action(json!({"session":sid,"action":"model","model":"fixture-toggle"})),
        200,
    )
    .await;
    assert_eq!(changed["reasoning_effort"], "high");
    let settings = reply(web.get(&format!("api/settings?session={sid}")), 200).await;
    assert_eq!(settings["efforts"], json!(["none", "high"]));
    assert_eq!(settings["model"], "fixture-toggle");
}

#[tokio::test]
async fn synced_efforts_survive_a_live_model_refresh() {
    let temp = tempfile::tempdir().unwrap();
    let http = Client::builder().no_proxy().build().unwrap();
    let app = Router::new()
        .route("/catalog", get(|| async {
            Json(json!({"fixture":{"api":"https://svc.example/v1","models":{"m":{
                "limit":{"context":1000,"output":100},"reasoning_options":[{"type":"toggle"}]
            }}}}))
        }))
        .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"m"}]})) }));
    let app = app.route(
        "/catalog-without-efforts",
        get(|| async {
            Json(
                json!({"fixture":{"api":"https://svc.example/v1","models":{"m":{
                    "limit":{"context":1000,"output":100}
                }}}}),
            )
        }),
    );
    let endpoint = serve(app).await;
    let home = temp.path();
    assert_eq!(
        freehand_rs::models::sync(home, &http, Some(&format!("{endpoint}/catalog")))
            .await
            .unwrap(),
        1
    );
    let settings: config::Settings = serde_json::from_value(json!({
        "provider":"openai-chat","auth":"none","api_base":"https://svc.example/v1","model":"m"
    }))
    .unwrap();
    let cfg = config::Config::new(settings, config::Settings::default(), false).unwrap();
    assert_eq!(freehand_rs::models::efforts(home, &cfg), ["none", "high"]);
    freehand_rs::models::sync(
        home,
        &http,
        Some(&format!("{endpoint}/catalog-without-efforts")),
    )
    .await
    .unwrap();
    assert_eq!(freehand_rs::models::efforts(home, &cfg), ["none", "high"]);
    let mut local = cfg.clone();
    local.api_base = format!("{endpoint}/v1");
    let store = freehand_rs::auth::Store::new(home, http.clone());
    freehand_rs::models::discover(home, &http, &store, &local)
        .await
        .unwrap();
    assert_eq!(freehand_rs::models::efforts(home, &cfg), ["none", "high"]);
    assert_eq!(
        freehand_rs::models::efforts(home, &local),
        ["low", "medium", "high", "xhigh", "max"]
    );
}

#[test]
fn python_model_options_do_not_bleed_across_switches_or_resume() {
    let home = tempfile::tempdir().unwrap();
    let settings = json!({
        "model":"blue", "api_base":"http://127.0.0.1:1/v1", "auth":"none",
        "reasoning_effort":"medium", "context_window":64000, "max_output_tokens":8000,
        "request_extra":{"base":true},"service_tier":"default",
        "model_options":{
            "blue":{"context_window":12000,"max_output_tokens":1024,"reasoning_effort":"low",
                "request_extra":{"special":1},"service_tier":"priority"},
            "red":{"context_window":null}
        }
    });
    let build = |overrides| {
        config::Config::new(
            serde_json::from_value(settings.clone()).unwrap(),
            overrides,
            false,
        )
        .unwrap()
    };
    let cfg = build(Default::default());
    assert_eq!(cfg.context_window, Some(12000));
    assert_eq!(cfg.max_output_tokens, Some(1024));
    assert_eq!(cfg.reasoning_effort.as_deref(), Some("low"));
    assert_eq!(cfg.request.service_tier.as_deref(), Some("priority"));
    assert_eq!(json!(cfg.request.request_extra), json!({"special":1}));
    let saved = serde_json::to_value(&cfg).unwrap();
    let resumed = serde_json::from_value(saved).unwrap();
    let next = freehand_rs::models::selection(home.path(), resumed, Some("red"), None).unwrap();
    assert_eq!(next.context_window, Some(64000));
    assert_eq!(next.max_output_tokens, Some(8000));
    assert_eq!(next.reasoning_effort.as_deref(), Some("medium"));
    assert_eq!(next.request.service_tier.as_deref(), Some("default"));
    assert_eq!(json!(next.request.request_extra), json!({"base":true}));
    let forced = build(config::Settings {
        reasoning_effort: Some("high".into()),
        ..Default::default()
    });
    assert_eq!(forced.reasoning_effort.as_deref(), Some("high"));
}

#[tokio::test]
async fn web_interface_settings_and_advanced_profile_round_trip() {
    let root = tempfile::tempdir().unwrap();
    let web = Web::start(root.path());
    let set = |key: &str, value: Value| {
        web.http
            .post(format!("{}api/settings", web.url))
            .json(&json!({"key":key,"value":value}))
    };
    for (key, value) in [
        ("notify", json!("system")),
        ("show_thinking", json!("full")),
        ("web_theme", json!("light")),
        ("progress_updates", json!(false)),
        ("next_question", json!(true)),
    ] {
        assert_eq!(
            reply(set(key, value.clone()), 200).await["values"][key],
            value
        );
        let current = reply(web.get("api/settings"), 200).await;
        assert_eq!(current[key], value);
        assert_eq!(current["values"][key], value);
        reply(set(key, json!("invalid")), 400).await;
        assert_eq!(
            reply(set(key, Value::Null), 200).await["values"][key],
            Value::Null
        );
    }
    let mut data = profile("http://127.0.0.1:1/v1", None, true);
    data["config"]["model_options"] =
        json!({"local":{"context_window":70000,"reasoning_effort":"low"}});
    data["config"]["bash_timeout_s"] = json!(60);
    reply(web.change(data.clone()), 200).await;
    let cfg = config::Config::new(
        config::settings(&root.path().join("home")).unwrap(),
        Default::default(),
        false,
    )
    .unwrap();
    assert_eq!(cfg.context_window, Some(70000));
    assert_eq!(cfg.bash_timeout_s, 60);
    assert_eq!(
        reply(web.get("api/settings"), 200).await["reasoning_effort"],
        "low"
    );
    for invalid in [
        json!({"context_window":0}),
        json!({"api_base":"invalid"}),
        json!({"service_tier":"bad tier"}),
    ] {
        data["config"]["model_options"]["local"] = invalid;
        reply(web.change(data.clone()), 400).await;
    }
}

#[test]
fn context_windows_follow_python_for_gateway_names_and_exact_cache_hits() {
    let home = tempfile::tempdir().unwrap();
    let lookup = |model| freehand_rs::models::context_window(home.path(), model);
    for line in include_str!("../../docs/parity/context-windows.csv")
        .lines()
        .skip(1)
    {
        let mut row = line.split(',');
        let model = row.next().unwrap();
        let expected = row.next().unwrap().parse().unwrap();
        assert_eq!(lookup(model), Some(expected), "{model}");
    }
    assert_eq!(lookup("gpt-6.999-unknown"), None);
    freehand_rs::session::write_json(
        &home.path().join("models.json"),
        &json!({"models":{
            "gpt-6-astra":{"context_window":12345}, "bad/gpt-6-astra":{"context_window":0}
        }}),
    )
    .unwrap();
    assert_eq!(lookup("gpt-6-astra"), Some(12345));
    assert_eq!(lookup("vendor/gpt-6-astra"), Some(272000));
    assert_eq!(lookup("bad/gpt-6-astra"), Some(272000));
}

#[test]
fn effort_alone_does_not_persist_a_startup_model_or_change_an_unrelated_profile() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    freehand_rs::session::private_dir(&home).unwrap();
    let path = home.join("config.json");
    freehand_rs::session::write_json(&path, &json!({"model":"global","auth":"none","reasoning_effort":"high",
        "active_connection":"first","connections":{"first":{"config":{}},"second":{"config":{"model":"second"}}}
    })).unwrap();
    let mut cli = command(root.path())
        .args(["--line", "--model", "temporary"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    cli.stdin
        .take()
        .unwrap()
        .write_all(b"/effort low\n/new\n/status\n/exit\n")
        .unwrap();
    let result = cli.wait_with_output().unwrap();
    assert!(result.status.success());
    assert!(String::from_utf8_lossy(&result.stdout).contains("\"reasoning_effort\": \"low\""));
    let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(saved["model"], "global");
    assert_eq!(saved["reasoning_effort"], "low");
    assert_eq!(
        saved["connections"]["first"]["config"]["reasoning_effort"],
        "low"
    );
    assert_eq!(
        saved["connections"]["second"]["config"],
        json!({"model":"second"})
    );
}

#[tokio::test]
async fn web_rejects_anonymous_anthropic_and_oversize_connection_options() {
    let root = tempfile::tempdir().unwrap();
    let web = Web::start(root.path());
    let mut data = profile("http://127.0.0.1:1/v1", None, true);
    data["config"]["provider"] = json!("anthropic");
    data["config"]["auth"] = json!("none");
    reply(web.change(data.clone()), 400).await;
    data["config"]["auth"] = json!("api-key");
    data["config"]["request_extra"] = json!({"note":"x".repeat(100000)});
    reply(web.change(data), 400).await;
}

#[tokio::test]
async fn models_accepts_service_address_and_explicit_key_variable_after_subcommand() {
    let root = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/v1/models",
        get(|req: axum::http::HeaderMap| async move {
            assert!(req.contains_key("authorization"));
            Json(json!({"data":[{"id":"local-choice"}]}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let child = command(root.path())
        .args([
            "models",
            "--api-base",
            &url,
            "--api-key-env",
            "LOCAL_MODELS",
        ])
        .env("LOCAL_MODELS", "local-placeholder")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let result = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
        .await
        .unwrap();
    assert!(result.status.success());
    assert!(String::from_utf8_lossy(&result.stdout).contains("local-choice"));
    server.abort();
}

#[tokio::test]
async fn browser_search_includes_older_replies_and_excludes_tool_output() {
    use freehand_rs::{config::Config, session::Session};
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut session = Session::create(&home, root.path().canonicalize().unwrap(), cfg).unwrap();
    session.items = vec![
        json!({"role":"tool","content":"toolresult"}),
        json!({"role":"user","content":[{"type":"tool_result","text":"toolresult"}]}),
        json!({"role":"assistant","content":format!("{}긴답변 here", "너".repeat(600))}),
    ];
    session
        .items
        .extend((0..150).map(|_| json!({"role":"assistant","content":"more"})));
    session.save().unwrap();
    let web = Web::start(root.path());
    for q in ["", "toolresult"] {
        assert_eq!(
            reply(web.get("api/search").query(&[("q", q)]), 200).await["hits"],
            json!([])
        );
    }
    let found = reply(web.get("api/search").query(&[("q", "긴답변")]), 200).await;
    assert_eq!(
        found["hits"][0]["snippet"],
        format!("…{}긴답변 here", "너".repeat(40))
    );
}

#[test]
fn model_selection_preserves_explicit_effort_without_options_and_rereads_updated_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let cfg = config::Config::new(Default::default(), Default::default(), false).unwrap();
    let cfg = freehand_rs::models::selection(home, cfg, Some("local-start"), Some("low")).unwrap();
    for value in [10000, 20000] {
        let data = json!({"models":{"local-next":{"context_window":value}}});
        freehand_rs::session::write_json(&home.join("models.json"), &data).unwrap();
        let next =
            freehand_rs::models::selection(home, cfg.clone(), Some("local-next"), None).unwrap();
        assert_eq!(next.context_window, Some(value));
        assert_eq!(next.reasoning_effort.as_deref(), Some("low"));
    }
}

#[test]
#[ignore = "manual benchmark with the same bundled catalog before and after a change"]
fn measure_catalog_selection() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    std::fs::write(
        home.join("models.json"),
        include_bytes!("../../src/freehand/model-metadata.json"),
    )
    .unwrap();
    let cfg = config::Config::new(Default::default(), Default::default(), false).unwrap();
    let mut samples = [0u128; 11];
    for elapsed in &mut samples {
        let start = std::time::Instant::now();
        let selected =
            freehand_rs::models::selection(home, cfg.clone(), Some("gpt-6-astra"), None).unwrap();
        *elapsed = start.elapsed().as_micros();
        assert!(selected.context_window.is_some());
    }
    samples.sort_unstable();
    println!("selection: {} μs", samples[5]);
}

#[tokio::test]
async fn browser_browse_and_manual_unread_round_trip() {
    use freehand_rs::{config::Config, session::Session};
    let root = tempfile::tempdir().unwrap();
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut session = Session::create(
        &root.path().join("home"),
        root.path().canonicalize().unwrap(),
        cfg,
    )
    .unwrap();
    session.info.calls = 1;
    session.info.status = "done".into();
    session.save().unwrap();
    let web = Web::start(root.path());
    let hits = reply(web.get("api/search?browse=true"), 200).await;
    assert_eq!(hits["hits"][0]["id"], session.info.id);
    assert_eq!(
        reply(web.get("api/search?browse=true&offset=1"), 200).await["hits"],
        json!([])
    );
    for unread in [false, true] {
        let request = web
            .http
            .post(format!("{}api/activity", web.url))
            .json(&json!({"session":session.info.id,"unread":unread}));
        assert_eq!(reply(request, 200).await["read"], !unread);
        let activity = reply(web.get("api/activity"), 200).await;
        assert_eq!(activity["running"], 0);
        assert_eq!(activity["sessions"][0]["unread"], unread);
    }
}

#[tokio::test]
async fn browser_renames_project_without_moving_the_workspace() {
    let root = tempfile::tempdir().unwrap();
    let web = Web::start(root.path());
    let path = root.path().canonicalize().unwrap();
    let rename = |name| {
        web.http
            .post(format!("{}api/projects", web.url))
            .json(&json!({"action":"rename","path":path,"name":name}))
    };
    reply(rename("   "), 400).await;
    reply(rename("새 이름"), 200).await;
    let data = reply(web.get("api/projects"), 200).await;
    assert_eq!(data["projects"][0]["name"], "새 이름");
    assert_eq!(data["projects"][0]["path"], json!(path));
    assert!(path.is_dir());
}

#[tokio::test]
async fn failed_attachment_save_returns_original_message_once_without_starting_a_model_call() {
    let root = tempfile::tempdir().unwrap();
    let cfg = config::Config::new(Default::default(), Default::default(), false).unwrap();
    let mut session = Session::create(
        &root.path().join("home"),
        root.path().canonicalize().unwrap(),
        cfg,
    )
    .unwrap();
    let timestamp = session.info.last_message;
    session.info.status = "done".into();
    session.save().unwrap();
    assert_eq!(session.info.last_message, timestamp);
    let id = session.info.id.clone();
    std::fs::write(session.dir.join("image-blobs"), "not a directory").unwrap();
    drop(session);
    let web = Web::start(root.path());
    let post =
        |path: &str, body: Value| web.http.post(format!("{}api/{path}", web.url)).json(&body);
    reply(post("run", json!({"session":id,"retry":true})), 409).await;
    let images = json!([{"name":"원본.png","data":"iVBORw0KGgo="}]);
    reply(
        post(
            "run",
            json!({"session":id,"text":"original","images":images}),
        ),
        202,
    )
    .await;
    for _ in 0..100 {
        let state = reply(web.get("api/status"), 200).await;
        if state["returned"] == json!([id]) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let recover = || post("queue/return", json!({"session":id,"text":"later"}));
    let data = reply(recover(), 200).await;
    assert_eq!(data["draft"]["text"], "original\n\nlater");
    assert_eq!(data["draft"]["images"], images);
    assert_eq!(reply(recover(), 200).await["claimed"], 0);
}

#[tokio::test]
async fn browser_explicit_answer_releases_question_and_switch_disables_it() {
    use axum::routing::post;
    let root = tempfile::tempdir().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mock = Router::new().route("/v1/responses",post(move |Json(body):Json<Value>| {
        tx.send(body.clone()).unwrap();
        async move {
            let ask = body["tools"].as_array().unwrap().iter().any(|t| t["name"] == "request_user_input")
                && !body["input"].to_string().contains("function_call_output");
            let output = if ask {
                json!({"type":"function_call","call_id":"choice","name":"request_user_input",
                    "arguments":json!({"questions":[{"question":"DB?","options":["Postgres","SQLite"]}],
                        "wait":true}).to_string()})
            } else {json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]})};
            let event = json!({"type":"response.completed","response":{"status":"completed","output":[output]}});
            ([("content-type","text/event-stream")],format!("data: {event}\n\n"))
        }
    }));
    let base = serve(mock).await;
    config::edit_document(&root.path().join("home"), |doc| {
        doc.insert("api_base".into(), json!(format!("{base}/v1")));
        doc.insert("auth".into(), json!("none"));
        doc.insert("snapshots".into(), json!(false));
        Ok(())
    })
    .unwrap();
    let web = Web::start(root.path());
    let send =
        |path: &str, body: Value| web.http.post(format!("{}api/{path}", web.url)).json(&body);
    let first = reply(send("run", json!({"text":"Choose DB"})), 202).await;
    let id = first["session"].as_str().unwrap();
    let question = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let state = reply(web.get("api/status"), 200).await;
            let group = &state["active_sessions"][id]["question"];
            if group.is_object() {
                break group.clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(question["questions"][0]["question"], "DB?");
    let answer = |request_id: Value| {
        send(
            "answer",
            json!({"session":id,"request_id":request_id,
        "answers":["SQLite"],"skip":false}),
        )
    };
    reply(answer(json!("stale")), 409).await;
    reply(answer(question["request_id"].clone()), 200).await;
    let _ = rx.recv().await.unwrap();
    let follow = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        follow["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["type"] == "function_call_output"
                && v["output"].as_str().unwrap().contains("SQLite"))
    );
    for (key, value) in [
        ("request_user_input", json!(false)),
        ("web_language", json!("ko")),
    ] {
        reply(send("settings", json!({"key":key,"value":value})), 200).await;
    }
    assert_eq!(
        reply(web.get("api/settings"), 200).await["web_language"],
        "ko"
    );
    reply(send("run", json!({"text":"no questions"})), 202).await;
    let next = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next["tools"].as_array().unwrap().len(), 1);
}
