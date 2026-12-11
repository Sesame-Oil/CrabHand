use anyhow::Result;
use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use freehand_rs::{
    agent::{Agent, Steering},
    auth::{Store, open_browser},
    commands,
    config::Config,
    session::{self, Session},
    snapshots,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, sync::oneshot};
use uuid::Uuid;

#[derive(Clone)]
struct Web {
    host: String,
    token: String,
    home: PathBuf,
    cwd: PathBuf,
    cfg: Config,
    store: Store,
    http: reqwest::Client,
    job: Arc<Mutex<Job>>,
    workspace: Arc<tokio::sync::Mutex<()>>,
    activity: Arc<Mutex<Instant>>,
    shutdown: Arc<tokio::sync::Notify>,
    background: bool,
}

#[derive(Default)]
struct Job {
    busy: bool,
    stop: Option<oneshot::Sender<()>>,
    steer: Option<tokio::sync::mpsc::Sender<String>>,
    active_session: Option<String>,
    events: VecDeque<(u64, Value)>,
    seq: u64,
}

impl Job {
    fn push(&mut self, mut value: Value) {
        self.seq += 1;
        value["sequence"] = json!(self.seq);
        if self.events.len() == 256 {
            self.events.pop_front();
        }
        self.events.push_back((self.seq, value));
    }
}

pub struct Options {
    pub port: u16,
    pub no_browser: bool,
    pub daemon: bool,
}

pub async fn serve(
    home: PathBuf,
    cwd: PathBuf,
    cfg: Config,
    store: Store,
    http: reqwest::Client,
    options: Options,
) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", options.port)).await?;
    let host = listener.local_addr()?.to_string();
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let url = format!("http://{host}/#{token}");
    let web = Web {
        host,
        token,
        home,
        cwd,
        cfg,
        store,
        http,
        job: Arc::default(),
        workspace: Arc::default(),
        activity: Arc::new(Mutex::new(Instant::now())),
        shutdown: Arc::default(),
        background: options.daemon,
    };
    let router = Router::new()
        .route("/", get(page))
        .route("/app.js", get(script))
        .route("/api/status", get(status))
        .route("/api/ping", get(ping))
        .route("/api/shutdown", post(shutdown))
        .route("/api/run", post(run))
        .route("/api/stop", post(stop))
        .route("/api/steer", post(steer))
        .route("/api/workbench/files", get(files))
        .route("/api/workbench/file", get(file))
        .route("/api/workbench/git", get(git))
        .route("/api/history", get(history))
        .route("/api/snapshots", get(snapshot_diff))
        .route("/api/snapshots/undo", post(snapshot_undo))
        .with_state(web.clone());
    let endpoint = if options.daemon {
        let url = format!("http://{}/?token={}", web.host, web.token);
        Some(crate::web_daemon::publish(&web.home, &web.cwd, url)?)
    } else {
        eprintln!("Freehand Rust browser UI: {url}");
        if !options.no_browser {
            open_browser(&url);
        }
        None
    };
    let idle = web.clone();
    let result = axum::serve(listener, router).with_graceful_shutdown(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => (),
            _ = idle.shutdown.notified() => (),
            _ = async {
                if !idle.background { std::future::pending::<()>().await; }
                loop {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    if !idle.job.lock().unwrap().busy && idle.activity.lock().unwrap().elapsed() > Duration::from_secs(600) {
                        break;
                    }
                }
            } => (),
        }
    }).await;
    // The endpoint belongs to this instance only; never unlink a newer service's address.
    if let Some(file) = endpoint {
        if std::fs::read_to_string(&file)
            .ok()
            .is_some_and(|body| body.contains(&web.token))
        {
            let _ = std::fs::remove_file(file);
        }
    }
    result?;
    Ok(())
}

fn error(code: StatusCode, message: &str) -> Response {
    (code, Json(json!({"error":message}))).into_response()
}

fn host(web: &Web, headers: &HeaderMap) -> bool {
    headers.get("host").and_then(|v| v.to_str().ok()) == Some(web.host.as_str())
}

fn authorized(web: &Web, headers: &HeaderMap) -> bool {
    let token = headers
        .get("x-freehand-token")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())?
                .strip_prefix("Bearer ")
        });
    let valid = host(web, headers) && token == Some(web.token.as_str());
    if valid {
        *web.activity.lock().unwrap() = Instant::now();
    }
    valid
}

async fn ping(State(web): State<Web>, headers: HeaderMap) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    Json(json!({"busy":web.job.lock().unwrap().busy,"backend":"rust"})).into_response()
}

async fn shutdown(State(web): State<Web>, headers: HeaderMap) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    let Ok(_workspace) = web.workspace.try_lock() else {
        return error(StatusCode::CONFLICT, "workspace is still in use");
    };
    web.shutdown.notify_one();
    Json(json!({"ok":true})).into_response()
}

async fn page(State(web): State<Web>, headers: HeaderMap) -> Response {
    if !host(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid host");
    }
    ([
        ("cache-control", "no-store"), ("referrer-policy", "no-referrer"),
        ("content-security-policy", "default-src 'none'; script-src 'self'; connect-src 'self'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"),
    ], Html(include_str!("web.html"))).into_response()
}

async fn script(State(web): State<Web>, headers: HeaderMap) -> Response {
    if !host(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid host");
    }
    (
        [
            ("content-type", "application/javascript; charset=utf-8"),
            ("cache-control", "no-store"),
        ],
        include_str!("web.js"),
    )
        .into_response()
}

#[derive(Deserialize)]
struct Cursor {
    #[serde(default)]
    after: u64,
}

async fn status(
    State(web): State<Web>,
    headers: HeaderMap,
    Query(query): Query<Cursor>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "open the URL printed by Freehand");
    }
    let sessions = match session::list(&web.home, Some(&web.cwd)) {
        Ok(s) => s,
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "could not list sessions"),
    };
    let job = web.job.lock().unwrap();
    let events: Vec<_> = job
        .events
        .iter()
        .filter(|(seq, _)| *seq > query.after)
        .map(|(_, event)| event)
        .collect();
    Json(json!({"busy":job.busy, "steerable":job.steer.is_some(), "active_session":job.active_session,
        "events":events, "sessions":sessions})).into_response()
}

#[derive(Deserialize)]
struct Input {
    text: Option<String>,
    session: Option<String>,
    #[serde(default)]
    retry: bool,
}

async fn run(State(web): State<Web>, headers: HeaderMap, Json(input): Json<Input>) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "open the URL printed by Freehand");
    }
    let text = input.text.unwrap_or_default();
    if text.len() > 256 * 1024
        || (input.retry && input.session.is_none())
        || (!input.retry && text.trim().is_empty())
    {
        return error(
            StatusCode::BAD_REQUEST,
            "a task is required, or choose a session to retry",
        );
    }
    let Ok(workspace) = web.workspace.clone().try_lock_owned() else {
        return error(StatusCode::CONFLICT, "the workspace is already in use");
    };
    let mut job = web.job.lock().unwrap();
    if job.busy {
        return error(StatusCode::CONFLICT, "a task is already running");
    }
    let session = match input.session {
        Some(id) => session::find(&web.home, &web.cwd, Some(&id)).and_then(|s| {
            if s.cwd != web.cwd {
                anyhow::bail!("session does not belong to this working directory");
            }
            Session::open(&web.home, s)
        }),
        None => Session::create(&web.home, web.cwd.clone(), web.cfg.clone()),
    };
    let session = match session {
        Ok(s) => s,
        Err(e) => return error(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    let id = session.info.id.clone();
    let text = commands::expand(&web.home, &session.info.cwd, session.config.trusted, &text)
        .unwrap_or(text);
    let (stop, cancel) = oneshot::channel();
    let (send, steering) = Steering::channel(&session.config);
    let steerable = send.is_some();
    job.active_session = Some(id.clone());
    job.steer = send;
    job.busy = true;
    job.stop = Some(stop);
    job.push(json!({"type":"user", "text":if input.retry { "(retry unfinished turn)" } else { text.trim() }}));
    let shared = web.job.clone();
    tokio::spawn(async move {
        let _workspace = workspace;
        let mut agent = Agent {
            session,
            store: web.store,
            http: web.http,
        };
        let prompt = (!input.retry).then_some((text.trim(), &[][..]));
        let result = agent
            .run_steerable(
                prompt,
                |e| shared.lock().unwrap().push(e),
                async {
                    cancel.await?;
                    Ok(())
                },
                steering,
            )
            .await;
        let mut job = shared.lock().unwrap();
        job.busy = false;
        job.stop = None;
        job.steer = None;
        job.active_session = None;
        let failure = result.err().map(|e| e.to_string());
        job.push(json!({"type":"result", "status":agent.session.info.status, "error":failure}));
    });
    (
        StatusCode::ACCEPTED,
        Json(json!({"session":id,"steerable":steerable})),
    )
        .into_response()
}

#[derive(Deserialize)]
struct FileQuery {
    #[serde(default)]
    path: String,
}

fn workbench_json(web: &Web, headers: &HeaderMap, get: impl FnOnce() -> Result<Value>) -> Response {
    if !authorized(web, headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    panel_response(get())
}

fn panel_response(result: Result<Value>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, &e.to_string()),
    }
}

async fn files(
    State(web): State<Web>,
    headers: HeaderMap,
    Query(query): Query<FileQuery>,
) -> Response {
    workbench_json(&web, &headers, || {
        crate::workbench::files(&web.cwd, &web.home, &query.path)
    })
}

async fn file(
    State(web): State<Web>,
    headers: HeaderMap,
    Query(query): Query<FileQuery>,
) -> Response {
    workbench_json(&web, &headers, || {
        crate::workbench::preview(&web.cwd, &web.home, &query.path)
    })
}

async fn git(State(web): State<Web>, headers: HeaderMap) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    panel_response(crate::workbench::git(&web.cwd).await)
}

async fn history(
    State(web): State<Web>,
    headers: HeaderMap,
    Query(query): Query<SnapshotTarget>,
) -> Response {
    workbench_json(&web, &headers, || {
        crate::workbench::history(&web.home, &web.cwd, &query.session)
    })
}

#[derive(Deserialize)]
struct SteeringInput {
    session: String,
    text: String,
}

async fn steer(
    State(web): State<Web>,
    headers: HeaderMap,
    Json(input): Json<SteeringInput>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "open the URL printed by Freehand");
    }
    let text = input.text.trim();
    if text.is_empty() || text.len() > 64_000 {
        return error(
            StatusCode::BAD_REQUEST,
            "enter a steering message of at most 64 KB",
        );
    }
    let mut job = web.job.lock().unwrap();
    if job.active_session.as_ref() != Some(&input.session)
        || job
            .steer
            .as_ref()
            .is_none_or(|tx| tx.try_send(text.to_owned()).is_err())
    {
        return error(
            StatusCode::CONFLICT,
            "this turn cannot accept another steering message",
        );
    }
    job.push(json!({"type":"user", "text":text}));
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize)]
struct SnapshotTarget {
    session: String,
}

fn snapshot_session(
    web: &Web,
    headers: &HeaderMap,
    target: SnapshotTarget,
) -> Result<Session, Box<Response>> {
    if !authorized(web, headers) {
        return Err(Box::new(error(
            StatusCode::FORBIDDEN,
            "open the URL printed by Freehand",
        )));
    }
    if web.job.lock().unwrap().busy {
        return Err(Box::new(error(
            StatusCode::CONFLICT,
            "wait until the current task has finished",
        )));
    }
    let entry = session::find(&web.home, &web.cwd, Some(&target.session))
        .ok()
        .filter(|s| s.cwd == web.cwd && s.id == target.session);
    let entry = entry.ok_or_else(|| {
        Box::new(error(
            StatusCode::NOT_FOUND,
            "no matching session in this directory",
        ))
    })?;
    Session::open(&web.home, entry)
        .map_err(|_| Box::new(error(StatusCode::CONFLICT, "session is not available")))
}

async fn snapshot_diff(
    State(web): State<Web>,
    headers: HeaderMap,
    Query(target): Query<SnapshotTarget>,
) -> Response {
    let session = match snapshot_session(&web, &headers, target) {
        Ok(session) => session,
        Err(error) => return *error,
    };
    let Ok(_workspace) = web.workspace.try_lock() else {
        return error(StatusCode::CONFLICT, "the workspace is already in use");
    };
    match snapshots::diff(&session, None).await {
        Ok(patch) => {
            const LIMIT: usize = 400_000;
            let mut end = patch.len().min(LIMIT);
            while !patch.is_char_boundary(end) {
                end -= 1;
            }
            Json(json!({"patch":&patch[..end], "truncated":end < patch.len()})).into_response()
        }
        Err(e) => error(StatusCode::CONFLICT, &e.to_string()),
    }
}

async fn snapshot_undo(
    State(web): State<Web>,
    headers: HeaderMap,
    Json(target): Json<SnapshotTarget>,
) -> Response {
    let session = match snapshot_session(&web, &headers, target) {
        Ok(session) => session,
        Err(error) => return *error,
    };
    let Ok(_workspace) = web.workspace.try_lock() else {
        return error(StatusCode::CONFLICT, "the workspace is already in use");
    };
    match snapshots::undo(&session).await {
        Ok(id) => Json(json!({"snapshot":id})).into_response(),
        Err(e) => error(StatusCode::CONFLICT, &e.to_string()),
    }
}

async fn stop(State(web): State<Web>, headers: HeaderMap) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "open the URL printed by Freehand");
    }
    let mut job = web.job.lock().unwrap();
    job.steer = None;
    if let Some(stop) = job.stop.take() {
        let _ = stop.send(());
    }
    StatusCode::NO_CONTENT.into_response()
}
