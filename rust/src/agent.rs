use crate::{
    auth::{Kind, Store},
    provider::{self, ApiError, Reply},
    session::{Session, now, private_dir},
    snapshots::{self, Pending},
    tool, usage,
};
use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};

pub struct Agent {
    pub session: Session,
    pub store: Store,
    pub http: Client,
}

#[derive(Default)]
pub struct Steering {
    rx: Option<tokio::sync::mpsc::Receiver<String>>,
    pub(crate) queued: Vec<String>,
    http_only: bool,
}

impl Steering {
    pub fn channel(
        config: &crate::config::Config,
    ) -> (Option<tokio::sync::mpsc::Sender<String>>, Self) {
        if config.can_steer() {
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            (
                Some(tx),
                Self {
                    rx: Some(rx),
                    ..Self::default()
                },
            )
        } else {
            (None, Self::default())
        }
    }

    pub(crate) async fn receive(&mut self) {
        let Some(rx) = &mut self.rx else {
            std::future::pending().await
        };
        if let Some(text) = rx.recv().await {
            self.queued.push(text);
        } else {
            self.rx = None;
        }
    }

    fn drain(&mut self) {
        if let Some(rx) = &mut self.rx {
            while let Ok(text) = rx.try_recv() {
                self.queued.push(text);
            }
        }
    }

    fn close(&mut self) {
        if let Some(rx) = &mut self.rx {
            rx.close();
        }
        self.drain();
    }

    pub(crate) fn consumed(&mut self, used: &[usize]) {
        self.queued = std::mem::take(&mut self.queued)
            .into_iter()
            .enumerate()
            .filter_map(|(index, text)| (!used.contains(&index)).then_some(text))
            .collect();
    }

    fn save(&mut self, session: &mut Session) -> Result<()> {
        self.drain();
        if !self.queued.is_empty() {
            session.items.extend(
                self.queued
                    .drain(..)
                    .map(|text| provider::user_body(session.config.provider, &text, &[])),
            );
            session.save()?;
        }
        Ok(())
    }
}

impl Agent {
    pub async fn run(
        &mut self,
        input: Option<(&str, &[PathBuf])>,
        event: impl FnMut(Value),
    ) -> Result<String> {
        self.run_with_cancel(input, event, async {
            tokio::signal::ctrl_c().await.context("listen for Ctrl-C")
        })
        .await
    }

    pub async fn run_with_cancel(
        &mut self,
        input: Option<(&str, &[PathBuf])>,
        event: impl FnMut(Value),
        cancelled: impl std::future::Future<Output = Result<()>>,
    ) -> Result<String> {
        self.run_steerable(input, event, cancelled, Steering::default())
            .await
    }

    pub async fn run_steerable(
        &mut self,
        input: Option<(&str, &[PathBuf])>,
        event: impl FnMut(Value),
        cancelled: impl std::future::Future<Output = Result<()>>,
        steering: Steering,
    ) -> Result<String> {
        let input = if let Some((text, images)) = input {
            Some((
                text,
                provider::user(self.session.config.provider, text, images)?,
            ))
        } else {
            None
        };
        self.run_item_with_steering(input, event, cancelled, steering)
            .await
    }

    pub async fn run_item(
        &mut self,
        input: Option<(&str, Value)>,
        event: impl FnMut(Value),
        cancelled: impl std::future::Future<Output = Result<()>>,
    ) -> Result<String> {
        self.run_item_with_steering(input, event, cancelled, Steering::default())
            .await
    }

    async fn run_item_with_steering(
        &mut self,
        input: Option<(&str, Value)>,
        mut event: impl FnMut(Value),
        cancelled: impl std::future::Future<Output = Result<()>>,
        mut steering: Steering,
    ) -> Result<String> {
        let cfg = self.session.config.clone();
        self.session.reload_items()?;
        provider::repair(cfg.provider, &mut self.session.items);
        if let Some((text, user)) = input {
            self.session.items.push(user);
            if self.session.info.title.is_none() {
                self.session.info.title = Some(text.chars().take(100).collect());
            }
        } else if !self.session.info.unfinished {
            bail!("this session has no unfinished turn");
        }
        self.session.info.unfinished = true;
        self.session.info.status = "running".into();
        self.session.save()?;
        event(json!({"type":"session", "id":self.session.info.id}));
        let mut snapshot = None;
        let result = tokio::select! {
            result = self.turn(&mut event, &mut snapshot, &mut steering) => result,
            interrupted = cancelled => match interrupted {
                Ok(()) => Err(anyhow::anyhow!("interrupted by user")),
                Err(error) => Err(error),
            },
        };
        steering.close();
        if let Some(snapshot) = snapshot {
            match tokio::time::timeout(Duration::from_secs(40), snapshot.finish(&self.session))
                .await
            {
                Ok(Ok(Some(id))) => event(json!({"type":"snapshot", "id":id})),
                Ok(Ok(None)) => (),
                _ => event(
                    json!({"type":"snapshot_error", "message":"Could not finish turn snapshot"}),
                ),
            }
        }
        let api_error = result
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<ApiError>());
        let usage_limit = api_error.is_some_and(ApiError::plan_limit);
        let context_full = api_error.is_some_and(ApiError::context_full);
        self.session.info.status = if result.is_ok() {
            "done"
        } else if usage_limit {
            "stopped_usage_limit"
        } else if context_full {
            "context_full"
        } else {
            "error"
        }
        .into();
        provider::repair(cfg.provider, &mut self.session.items);
        let waiting_message = !steering.queued.is_empty();
        steering.save(&mut self.session)?;
        self.session.info.unfinished = result.is_err() || waiting_message;
        self.session.save()?;
        if context_full {
            return result.context(
                "context window is full; inspect or trim the session with `freehand-rs context`",
            );
        }
        result
    }

    async fn turn(
        &mut self,
        event: &mut impl FnMut(Value),
        snapshot: &mut Option<Pending>,
        steering: &mut Steering,
    ) -> Result<String> {
        let mut checked_snapshot = false;
        let cfg = self.session.config.clone();
        let logs = self.session.dir.join("outputs");
        let mut text = String::new();
        for _ in 0..cfg.max_turns {
            self.session.reload_items()?;
            self.session.info.calls += 1;
            let turn = self.session.info.calls;
            let reply = self.model_call(turn, event, steering).await?;
            self.session.trace(
                &json!({"type":"response", "call":turn, "output":reply.items, "usage":reply.usage}),
            )?;
            if !reply.text.is_empty() {
                event(json!({"type":"text", "text":reply.text}));
                text = reply.text;
            }
            self.session.items.extend(reply.items);
            self.session.save()?;
            for (index, call) in reply.calls.iter().enumerate() {
                if cfg.snapshots && !checked_snapshot && call.name == "bash" {
                    checked_snapshot = true;
                    let label = self.session.info.title.as_deref().unwrap_or("turn");
                    match tokio::time::timeout(
                        Duration::from_secs(40),
                        snapshots::Pending::start(&self.session, label),
                    )
                    .await
                    {
                        Ok(Ok(checkpoint)) => *snapshot = Some(checkpoint),
                        Ok(Err(error)) => {
                            return Err(error)
                                .context("could not start turn snapshot; Bash was not run");
                        }
                        Err(_) => bail!("starting the turn snapshot timed out; Bash was not run"),
                    }
                }
                private_dir(&logs)?;
                let path = logs.join(format!("{turn}-{}.txt", index + 1));
                event(json!({"type":"tool_start", "name":call.name, "args":call.args}));
                let result = tool::run(
                    call,
                    &self.session.info.cwd,
                    &path,
                    cfg.bash_timeout_s,
                    &cfg.api_key_env,
                    self.session.acp_mcp.as_deref(),
                )
                .await;
                self.session
                    .items
                    .push(provider::tool_result(cfg.provider, &call.id, &result));
                self.session.save()?;
                event(json!({"type":"tool_end", "name":call.name, "result":result}));
            }
            if reply.calls.is_empty() && !reply.incomplete {
                steering.drain();
                if steering.queued.is_empty() {
                    return Ok(text);
                }
            }
        }
        bail!("max_turns={} reached", cfg.max_turns)
    }

    async fn model_call(
        &mut self,
        turn: usize,
        event: &mut impl FnMut(Value),
        steering: &mut Steering,
    ) -> Result<Reply> {
        let cfg = self.session.config.clone();
        let mut refreshed = false;
        let mut force_refresh = false;
        let mut regular = 0_u32;
        let mut usage_waited = 0.0;
        let mut total_waited = 0.0;
        let mut usage_retries = 0;
        let mut initial_auth = None;
        loop {
            steering.save(&mut self.session)?;
            let credential = self.store.credential(&cfg, force_refresh).await?;
            force_refresh = false;
            let identity = (credential.kind, credential.subject.as_deref());
            let first =
                initial_auth.get_or_insert_with(|| (identity.0, identity.1.map(str::to_owned)));
            if (first.0, first.1.as_deref()) != identity {
                bail!(
                    "authentication method or account changed during retry; resume the session manually"
                );
            }
            let body = provider::request(
                &cfg,
                &self.session.items,
                &self.session.prompt,
                &self.session.info.id,
                credential.kind == Kind::Chatgpt,
            );
            self.session
                .trace(&json!({"type":"request", "call":turn, "body":body}))?;
            event(json!({"type":"model_call", "turn":turn}));
            let transport = if !steering.http_only && steering.rx.is_some() {
                match provider::ws::send(&cfg, &credential, &body, steering, |delta| {
                    event(json!({"type":"text_delta","text":delta}))
                })
                .await
                {
                    Err(error) if error.downcast_ref::<ApiError>().is_none() => {
                        steering.http_only = true;
                        event(
                            json!({"type":"transport_fallback","reason":"WebSocket unavailable; continuing over HTTP"}),
                        );
                        continue;
                    }
                    result => result,
                }
            } else if cfg.provider == crate::config::Provider::Copilot {
                let home = self
                    .session
                    .dir
                    .parent()
                    .and_then(std::path::Path::parent)
                    .context("missing Freehand home")?;
                provider::send_copilot(home, body).await
            } else {
                provider::send(&self.http, &cfg, &credential, &body).await
            };
            let error = match transport {
                Ok(reply) => return Ok(reply),
                Err(error) => error,
            };
            self.session
                .trace(&json!({"type":"error", "call":turn, "message":error.to_string()}))?;
            let api = error.downcast_ref::<ApiError>();
            if api.is_some_and(|e| e.status == 401)
                && matches!(credential.kind, Kind::Chatgpt | Kind::Google)
                && !refreshed
            {
                force_refresh = true;
                refreshed = true;
                continue;
            }
            if let Some(limit) = api.filter(|e| e.plan_limit()) {
                if limit.status == 429
                    && credential.kind == Kind::Chatgpt
                    && cfg.auto_resume_usage_limit
                {
                    if let Some(wait) =
                        usage::plan(limit, now(), usage_waited, total_waited, cfg.retry_budget_s)
                    {
                        usage_retries += 1;
                        self.session.info.status = "waiting_usage_limit".into();
                        self.session.save()?;
                        event(
                            json!({"type":"retry", "layer":"usage_limit", "reason":"ChatGPT plan usage limit reached",
                            "wait_s":wait.seconds, "retry_at":now()+wait.seconds, "scheduled":wait.scheduled, "attempt":usage_retries}),
                        );
                        tokio::time::sleep(Duration::from_secs_f64(wait.seconds)).await;
                        usage_waited += wait.seconds;
                        total_waited += wait.seconds;
                        self.session.info.status = "running".into();
                        continue;
                    }
                }
                return Err(error);
            }
            let retryable = api.is_some_and(|e| {
                !matches!(
                    e.code(),
                    Some("insufficient_quota" | "quota_exceeded" | "billing_hard_limit_reached")
                ) && (matches!(e.status, 408 | 409 | 500..=599)
                    || e.status == 429
                        && (e.retry_after.is_some()
                            || matches!(
                                e.code(),
                                Some("rate_limit_exceeded" | "rate_limit_error")
                            )))
            }) || error
                .downcast_ref::<reqwest::Error>()
                .is_some_and(|e| e.is_timeout() || e.is_connect() || e.is_body());
            if !retryable || regular >= 5 {
                return Err(error);
            }
            let wait = api
                .and_then(|error| error.retry_after)
                .unwrap_or(0.2 * 2_f64.powi(regular as i32));
            if wait > 24.0 * 3600.0
                || cfg
                    .retry_budget_s
                    .is_some_and(|budget| wait + total_waited > budget)
            {
                return Err(error);
            }
            regular += 1;
            event(
                json!({"type":"retry", "layer":"request", "reason":error.to_string(), "wait_s":wait,
                "retry_at":now()+wait,"attempt":regular,"max_retries":5}),
            );
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
            total_waited += wait;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Settings};
    use axum::{
        Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::post,
    };
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn plan_limit_polls_then_waits_for_a_reported_reset_without_rerunning_bash() {
        type Requests = Arc<Mutex<Vec<Value>>>;
        async fn fake(
            State(requests): State<Requests>,
            Json(req): Json<Value>,
        ) -> impl IntoResponse {
            let mut requests = requests.lock().unwrap();
            requests.push(req);
            match requests.len() {
                1 => (
                    StatusCode::OK,
                    Json(
                        json!({"output":[{"type":"function_call","call_id":"first","name":"bash",
                    "arguments":"{\"command\":\"echo once >> count.txt\"}"}]}),
                    ),
                ),
                2 => (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"type":"usage_limit_reached"}})),
                ),
                3 => (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"type":"usage_limit_reached","resets_in_seconds":125}})),
                ),
                _ => (
                    StatusCode::OK,
                    Json(
                        json!({"output":[{"type":"message","role":"assistant","content":[{"text":"done"}]}]}),
                    ),
                ),
            }
        }
        let requests = Requests::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}/v1", listener.local_addr().unwrap());
        let router = Router::new()
            .route("/v1/responses", post(fake))
            .with_state(requests.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let folder = tempfile::tempdir().unwrap();
        let cfg = Config::new(
            Settings::default(),
            Settings {
                api_base: Some(api_base),
                ..Settings::default()
            },
            false,
        )
        .unwrap();
        let http = Client::builder().no_proxy().build().unwrap();
        let mut store = Store::new(folder.path(), http.clone());
        store.fake_chatgpt = true;
        let session = Session::create(folder.path(), folder.path().into(), cfg).unwrap();
        let mut agent = Agent {
            session,
            store,
            http,
        };
        let mut waits = Vec::new();
        let mut paused_at = None;
        let result = agent
            .run_with_cancel(
                Some(("count", &[])),
                |event| {
                    if event["layer"] == "usage_limit" {
                        let seconds = event["wait_s"].as_f64().unwrap();
                        waits.push((seconds, event["scheduled"].as_bool().unwrap()));
                        tokio::time::pause();
                        paused_at = Some((tokio::time::Instant::now(), seconds));
                    } else if event["type"] == "model_call" {
                        if let Some((start, seconds)) = paused_at.take() {
                            assert!(start.elapsed() >= Duration::from_secs_f64(seconds));
                            tokio::time::resume();
                        }
                    }
                },
                std::future::pending(),
            )
            .await
            .unwrap();
        assert_eq!(result, "done");
        assert_eq!(waits, vec![(60.0, false), (125.0, true)]);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[1], requests[2]);
        assert_eq!(requests[2], requests[3]);
        assert_eq!(
            std::fs::read_to_string(folder.path().join("count.txt")).unwrap(),
            "once\n"
        );
        server.abort();
    }

    #[tokio::test]
    async fn plan_limit_can_be_cancelled_and_does_not_wait_if_disabled_or_over_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        let requests = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/v1/responses",
                post(|State(requests): State<Arc<AtomicUsize>>| async move {
                    requests.fetch_add(1, Ordering::Relaxed);
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({"error":{"type":"usage_limit_reached"}})),
                    )
                }),
            )
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for (auto_resume, budget, expected_status) in [
            (true, None, "error"),
            (false, None, "stopped_usage_limit"),
            (true, Some(59.0), "stopped_usage_limit"),
        ] {
            requests.store(0, Ordering::Relaxed);
            let home = tempfile::tempdir().unwrap();
            let cfg = Config::new(
                Settings {
                    api_base: Some(api_base.clone()),
                    auto_resume_usage_limit: Some(auto_resume),
                    retry_budget_s: budget,
                    ..Settings::default()
                },
                Settings::default(),
                false,
            )
            .unwrap();
            let http = Client::builder().no_proxy().build().unwrap();
            let mut store = Store::new(home.path(), http.clone());
            store.fake_chatgpt = true;
            let session = Session::create(home.path(), home.path().into(), cfg).unwrap();
            let mut agent = Agent {
                session,
                store,
                http,
            };
            let notify = Notify::new();
            let mut waits = 0;
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                agent.run_with_cancel(
                    Some(("test", &[])),
                    |event| {
                        if event["layer"] == "usage_limit" {
                            waits += 1;
                            notify.notify_one();
                        }
                    },
                    async {
                        notify.notified().await;
                        Ok(())
                    },
                ),
            )
            .await
            .expect("usage limit test timed out")
            .unwrap_err();
            assert_eq!(requests.load(Ordering::Relaxed), 1);
            assert_eq!(waits, usize::from(expected_status == "error"));
            if expected_status == "error" {
                assert_eq!(result.to_string(), "interrupted by user");
            } else {
                assert!(
                    result
                        .downcast_ref::<ApiError>()
                        .is_some_and(ApiError::plan_limit)
                );
            }
            let id = agent.session.info.id.clone();
            drop(agent);
            let persisted = crate::session::find(home.path(), home.path(), Some(&id)).unwrap();
            assert_eq!(persisted.status, expected_status);
            assert!(persisted.unfinished);
        }
        server.abort();
    }
}
