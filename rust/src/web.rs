//! Loopback HTTP server and active-turn coordination. Authenticate service requests centrally
//! and scope jobs and events to the selected workspace.

#[path = "web_state.rs"]
mod state;

use anyhow::Result;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequestParts, Query, State},
    http::{HeaderMap, StatusCode, request::Parts},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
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
    collections::{BTreeMap, VecDeque},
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
    primary_cwd: PathBuf,
    cfg: Config,
    store: Store,
    http: reqwest::Client,
    job: Arc<Mutex<Job>>,
    workspace: Arc<tokio::sync::RwLock<()>>,
    projects: Arc<Mutex<BTreeMap<PathBuf, Project>>>,
    #[cfg(unix)]
    terminals: crate::pty::Terminals,
    activity: Arc<Mutex<Instant>>,
    shutdown: Arc<tokio::sync::Notify>,
    lifecycle: Arc<Mutex<()>>,
    closing: Arc<std::sync::atomic::AtomicBool>,
    background: bool,
}

#[derive(Clone, Default)]
struct Project {
    job: Arc<Mutex<Job>>,
    workspace: Arc<tokio::sync::RwLock<()>>,
    #[cfg(unix)]
    terminals: crate::pty::Terminals,
}

struct Workspace(Web);

impl FromRequestParts<Web> for Workspace {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, web: &Web) -> Result<Self, Self::Rejection> {
        let Some(header) = parts
            .headers
            .get("x-freehand-workspace")
            .and_then(|value| value.to_str().ok())
            .filter(|path| !path.is_empty())
        else {
            return Ok(Self(web.clone()));
        };
        if !authorized(web, &parts.headers) {
            return Err(error(StatusCode::FORBIDDEN, "invalid service token"));
        }
        let parsed = reqwest::Url::parse(&format!("http://localhost/?path={header}"))
            .map_err(|_| error(StatusCode::BAD_REQUEST, "invalid workspace"))?;
        let path = parsed
            .query_pairs()
            .find(|(key, _)| key == "path")
            .map(|(_, path)| PathBuf::from(path.as_ref()))
            .ok_or_else(|| error(StatusCode::BAD_REQUEST, "invalid workspace"))?;
        // Request scope changes the workspace view, not the shared authentication token or service identity.
        if path == web.cwd {
            return Ok(Self(web.clone()));
        }
        if !state::known_projects(web)
            .iter()
            .any(|entry| entry.path == path)
            || !path.is_dir()
        {
            return Err(error(StatusCode::NOT_FOUND, "workspace is not registered"));
        }
        let project = web
            .projects
            .lock()
            .unwrap()
            .entry(path.clone())
            .or_default()
            .clone();
        let mut scoped = web.clone();
        scoped.cfg.trusted =
            freehand_rs::config::project_trusted(&web.home, &path).unwrap_or(false);
        scoped.cwd = path;
        scoped.job = project.job;
        scoped.workspace = project.workspace;
        #[cfg(unix)]
        {
            scoped.terminals = project.terminals;
        }
        Ok(Self(scoped))
    }
}

#[derive(Default)]
struct Job {
    active: BTreeMap<String, Running>,
    queued: BTreeMap<String, VecDeque<Queued>>,
    returned: BTreeMap<String, VecDeque<Queued>>,
    events: VecDeque<(u64, Value)>,
    seq: u64,
}

struct ModelSelection {
    config: Config,
    remember_model: bool,
    remember_effort: bool,
}

impl ModelSelection {
    fn apply(self, session: &mut Session) -> Result<()> {
        session.switch_choice(self.config, self.remember_model, self.remember_effort)
    }
}

struct Running {
    questions: Option<freehand_rs::questions::Questions>,
    pending: Option<ModelSelection>,
    started: u64,
    turn_started: std::time::Instant,
    stop: Option<oneshot::Sender<()>>,
    steer: Option<tokio::sync::mpsc::Sender<String>>,
}

impl Job {
    fn busy(&self) -> bool {
        !self.active.is_empty()
    }

    fn latest(&self) -> Option<(&String, &Running)> {
        self.active
            .iter()
            .max_by_key(|(_, running)| running.started)
    }

    fn push(&mut self, session: &str, mut value: Value) {
        self.seq += 1;
        value["sequence"] = json!(self.seq);
        value["at"] = json!(session::now());
        if value.get("session").is_none() {
            value["session"] = json!(session);
        }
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
    pub json: bool,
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
    // Use a fragment for foreground browser launches so the token is not sent as part of the initial HTTP URL.
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let url = format!("http://{host}/#{token}");
    let primary = Project::default();
    let projects = BTreeMap::from([(cwd.clone(), primary.clone())]);
    let web = Web {
        host,
        token,
        home,
        primary_cwd: cwd.clone(),
        cwd,
        cfg,
        store,
        http,
        job: primary.job,
        workspace: primary.workspace,
        projects: Arc::new(Mutex::new(projects)),
        #[cfg(unix)]
        terminals: primary.terminals,
        activity: Arc::new(Mutex::new(Instant::now())),
        shutdown: Arc::default(),
        lifecycle: Arc::default(),
        closing: Arc::default(),
        background: options.daemon,
    };
    let router = Router::new()
        .route("/", get(page))
        .route("/app.js", get(script))
        .route("/markdown.js", get(markdown_script))
        .route("/terminal.js", get(terminal_script))
        .route("/api/status", get(status))
        .route("/api/ping", get(ping))
        .route("/api/shutdown", post(shutdown))
        .route(
            "/api/run",
            post(run).layer(DefaultBodyLimit::max(44 * 1024 * 1024)),
        )
        .route("/api/stop", post(stop))
        .route("/api/steer", post(steer))
        .route("/api/workbench/files", get(files))
        .route("/api/workbench/file", get(file))
        .route("/api/workbench/download", get(download))
        .route("/api/workbench/file-action", post(file_action))
        .route("/api/workbench/git", get(git).post(git_action))
        .route("/api/history", get(history))
        .route("/api/history/image", get(sent_image))
        .route("/api/events", get(state::events))
        .route("/api/sessions", post(state::session_action))
        .route("/api/search", get(state::search))
        .route("/api/activity", get(state::activity).post(state::mark_read))
        .route(
            "/api/draft",
            get(state::draft)
                .post(state::save_draft)
                .layer(DefaultBodyLimit::max(44 * 1024 * 1024)),
        )
        .route(
            "/api/settings",
            get(state::settings).post(state::set_setting),
        )
        .route("/api/models", get(state::models))
        .route(
            "/api/connections",
            get(state::connections).post(state::connection),
        )
        .route("/api/auth", get(state::auth_status).post(state::auth))
        .route("/api/tools", get(state::tools).post(state::tool_settings))
        .route("/api/suggestion", post(state::suggestion))
        .route("/api/completions", get(state::completions))
        .route("/api/usage", get(state::usage))
        .route(
            "/api/limits",
            get(state::limits).post(state::install_limits),
        )
        .route(
            "/api/limits/reset-automation",
            post(state::set_reset_automation),
        )
        .route("/api/trust", post(state::trust))
        .route("/api/workbench/copy-files", post(state::copy_files))
        .route(
            "/api/projects",
            get(state::projects).post(state::edit_project),
        )
        .route(
            "/api/workspaces",
            get(state::workspaces).post(state::change_workspace),
        )
        .route(
            "/api/workbench/scripts",
            get(state::scripts).post(state::save_scripts),
        )
        .route("/api/answer", post(answer_question))
        .route("/api/queue/remove", post(remove_queued))
        .route(
            "/api/queue/return",
            post(state::return_queue).layer(DefaultBodyLimit::max(44 * 1024 * 1024)),
        )
        .route("/api/snapshots", get(snapshot_diff))
        .route("/api/snapshots/undo", post(snapshot_undo));
    #[cfg(unix)]
    let router = router.route(
        "/api/workbench/terminals",
        get(state::terminals).post(state::terminal),
    );
    let router = router.with_state(web.clone());
    let endpoint = if options.daemon {
        let url = format!("http://{}/?token={}", web.host, web.token);
        Some(crate::web_daemon::publish(&web.home, &web.cwd, url)?)
    } else if options.json {
        println!(
            "{}",
            json!({"url":url,"backend":"rust","version":env!("CARGO_PKG_VERSION")})
        );
        None
    } else {
        eprintln!("Freehand Rust browser UI: {url}");
        if !options.no_browser {
            open_browser(&url);
        }
        None
    };
    let _codex_reset = crate::codex_reset::start(&web.home);
    let idle = web.clone();
    let result = axum::serve(listener, router).with_graceful_shutdown(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => (),
            _ = idle.shutdown.notified() => (),
            _ = async {
                if !idle.background { std::future::pending::<()>().await; }
                let limit = std::env::var("FREEHAND_WEB_IDLE_S").ok()
                    .and_then(|s| s.parse::<f64>().ok())
                    .and_then(|s| Duration::try_from_secs_f64(s).ok())
                    .filter(|d| !d.is_zero())
                    .unwrap_or(Duration::from_secs(600));
                let interval = (limit / 2).clamp(Duration::from_millis(50), Duration::from_secs(30));
                loop {
                    tokio::time::sleep(interval).await;
                    if idle.activity.lock().unwrap().elapsed() > limit && mark_closing(&idle) {
                        break;
                    }
                }
            } => (),
        }
        idle.closing.store(true, std::sync::atomic::Ordering::Release);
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

fn mark_closing(web: &Web) -> bool {
    let _gate = web.lifecycle.lock().unwrap();
    if busy(web) {
        return false;
    }
    web.closing
        .store(true, std::sync::atomic::Ordering::Release);
    true
}

fn error(code: StatusCode, message: &str) -> Response {
    (code, Json(json!({"error":message}))).into_response()
}

fn host(web: &Web, headers: &HeaderMap) -> bool {
    headers.get("host").and_then(|v| v.to_str().ok()) == Some(web.host.as_str())
}

// Check Host alongside the token so requests addressed to another host are rejected even if they reach loopback.
fn service_token_matches(web: &Web, headers: &HeaderMap) -> bool {
    let token = headers
        .get("x-freehand-token")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())?
                .strip_prefix("Bearer ")
        });
    host(web, headers) && token == Some(web.token.as_str())
}

fn authorized(web: &Web, headers: &HeaderMap) -> bool {
    let valid = service_token_matches(web, headers);
    if valid {
        *web.activity.lock().unwrap() = Instant::now();
    }
    valid
}

async fn ping(State(web): State<Web>, headers: HeaderMap) -> Response {
    if !service_token_matches(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    Json(
        json!({"busy":busy(&web),"backend":"rust","pid":std::process::id(),
        "version":env!("CARGO_PKG_VERSION"),"build":crate::web_daemon::build()}),
    )
    .into_response()
}

fn busy(web: &Web) -> bool {
    let primary = web.job.lock().unwrap().busy();
    let projects = web.projects.lock().unwrap();
    if primary
        || projects
            .values()
            .any(|project| project.job.lock().unwrap().busy())
    {
        return true;
    }
    #[cfg(unix)]
    return web.terminals.running() || projects.values().any(|project| project.terminals.running());
    #[cfg(not(unix))]
    false
}

async fn shutdown(State(web): State<Web>, headers: HeaderMap) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    if !mark_closing(&web) {
        return error(StatusCode::CONFLICT, "workspace is still in use");
    }
    web.shutdown.notify_one();
    Json(json!({"ok":true})).into_response()
}

async fn page(State(web): State<Web>, headers: HeaderMap) -> Response {
    if !host(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid host");
    }
    ([
        ("cache-control", "no-store"), ("referrer-policy", "no-referrer"),
        ("content-security-policy", "default-src 'none'; script-src 'self'; connect-src 'self'; img-src 'self' data: blob:; style-src 'unsafe-inline'; frame-src http://127.0.0.1:* blob:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"),
    ], Html(include_str!("web.html"))).into_response()
}

async fn script(State(web): State<Web>, headers: HeaderMap) -> Response {
    javascript(
        &web,
        &headers,
        concat!(include_str!("web_locale.js"), "\n", include_str!("web.js")),
    )
}

async fn markdown_script(State(web): State<Web>, headers: HeaderMap) -> Response {
    javascript(&web, &headers, include_str!("../../src/freehand/web/md.js"))
}

async fn terminal_script(State(web): State<Web>, headers: HeaderMap) -> Response {
    javascript(
        &web,
        &headers,
        include_str!("../../src/freehand/web/terminal.js"),
    )
}

fn javascript(web: &Web, headers: &HeaderMap, asset: &'static str) -> Response {
    if !host(web, headers) {
        return error(StatusCode::FORBIDDEN, "invalid host");
    }
    (
        [
            ("content-type", "application/javascript; charset=utf-8"),
            ("cache-control", "no-store"),
        ],
        asset,
    )
        .into_response()
}

#[derive(Deserialize)]
struct Cursor {
    #[serde(default)]
    after: u64,
}

async fn status(
    Workspace(web): Workspace,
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
    let seen = state::read_sessions(&web.home).ok();
    let job = web.job.lock().unwrap();
    let unread: Vec<_> = sessions
        .iter()
        .filter(|row| {
            !job.active.contains_key(&row.id)
                && seen.as_ref().is_some_and(|s| state::unread(row, s))
        })
        .map(|row| &row.id)
        .collect();
    let events: Vec<_> = job
        .events
        .iter()
        .filter(|(seq, _)| *seq > query.after)
        .map(|(_, event)| event)
        .collect();
    let queue: Vec<_> = job
        .queued
        .iter()
        .flat_map(|(session, queue)| {
            queue
                .iter()
                .map(move |item| json!({"id":item.id,"text":item.text,"session":session}))
        })
        .collect();
    let active: BTreeMap<_, _> = job
        .active
        .iter()
        .map(|(session, running)| {
            let pending = running.pending.as_ref().map(|next| &next.config.model);
            (
                session,
                json!({"steerable":running.steer.is_some(),"pending_model":pending,
                    "elapsed_s":running.turn_started.elapsed().as_secs(),
                    "question":running.questions.as_ref().and_then(|q| q.pending())}),
            )
        })
        .collect();
    let latest = job.latest();
    let returned: Vec<_> = job.returned.keys().collect();
    Json(json!({"busy":job.busy(),"steerable":latest.is_some_and(|(_, running)| running.steer.is_some()),
        "active_session":latest.map(|(id, _)| id),"active_sessions":active,"unread_sessions":unread,
        "events":events,"sessions":sessions,"queued":queue,"returned":returned})).into_response()
}

#[derive(Deserialize)]
struct Input {
    text: Option<String>,
    session: Option<String>,
    #[serde(default)]
    retry: bool,
    #[serde(default)]
    queue: bool,
    #[serde(default)]
    images: Vec<Picture>,
}

#[derive(Clone, Deserialize, serde::Serialize)]
struct Picture {
    data: String,
    name: Option<String>,
}

struct Queued {
    id: String,
    text: String,
    images: Vec<(&'static str, Vec<u8>)>,
    names: Vec<Option<String>>,
}

impl Queued {
    fn pictures(&self) -> Vec<Picture> {
        self.images
            .iter()
            .zip(&self.names)
            .map(|((_, data), name)| Picture {
                data: STANDARD.encode(data),
                name: name.clone(),
            })
            .collect()
    }
}

fn decode_pictures(pictures: &[Picture]) -> Result<Vec<(&'static str, Vec<u8>)>> {
    anyhow::ensure!(pictures.len() <= 8, "attach at most eight images");
    pictures
        .iter()
        .map(|picture| {
            let data = STANDARD.decode(&picture.data)?;
            anyhow::ensure!(
                data.len() <= freehand_rs::attachments::OUTPUT_MAX,
                "each image must be at most 4 MB"
            );
            let kind = freehand_rs::provider::image_mime(&data)
                .ok_or_else(|| anyhow::anyhow!("unsupported image format"))?;
            Ok((kind, data))
        })
        .collect()
}

async fn run(Workspace(web): Workspace, headers: HeaderMap, Json(input): Json<Input>) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "open the URL printed by Freehand");
    }
    let text = input.text.unwrap_or_default();
    if text.len() > 256 * 1024
        || (input.retry && input.session.is_none())
        || (!input.retry && text.trim().is_empty() && input.images.is_empty())
        || (input.retry && (!input.images.is_empty() || input.queue))
    {
        return error(
            StatusCode::BAD_REQUEST,
            "a task is required, or choose a session to retry",
        );
    }
    let images = match decode_pictures(&input.images) {
        Ok(images) => images,
        Err(error_message) => return error(StatusCode::BAD_REQUEST, &error_message.to_string()),
    };
    let _gate = web.lifecycle.lock().unwrap();
    if web.closing.load(std::sync::atomic::Ordering::Acquire) {
        return error(StatusCode::CONFLICT, "the service is restarting");
    }
    if input.queue {
        let mut job = web.job.lock().unwrap();
        if let Some(selected) = input
            .session
            .as_ref()
            .filter(|id| job.active.contains_key(*id))
        {
            let returned = job.returned.get(selected).map_or(0, VecDeque::len);
            let queue = job.queued.entry(selected.clone()).or_default();
            if queue.len() + returned >= 8 {
                return error(StatusCode::CONFLICT, "the queue already has eight messages");
            }
            let id = Uuid::new_v4().simple().to_string();
            queue.push_back(Queued {
                id: id.clone(),
                text,
                images,
                names: input
                    .images
                    .into_iter()
                    .map(|picture| picture.name)
                    .collect(),
            });
            return (
                StatusCode::ACCEPTED,
                Json(json!({"session":selected,"queue_id":id})),
            )
                .into_response();
        }
    }
    let mut job = web.job.lock().unwrap();
    if input
        .session
        .as_ref()
        .is_some_and(|id| job.active.contains_key(id))
    {
        return error(StatusCode::CONFLICT, "this session is already running");
    }
    let selected = match input.session {
        Some(id) => session::find(&web.home, &web.cwd, Some(&id)).and_then(|s| {
            if s.cwd != web.cwd {
                anyhow::bail!("session does not belong to this working directory");
            }
            let mut session = Session::open(&web.home, s)?;
            session.config.snapshots = state::selected_config(&web).snapshots;
            Ok((session.config.clone(), Some(session)))
        }),
        None => Ok((state::selected_config(&web), None)),
    };
    let (cfg, selected) = match selected {
        Ok(value) => value,
        Err(error_message) => return error(StatusCode::BAD_REQUEST, &error_message.to_string()),
    };
    let Ok(workspace) = web.workspace.clone().try_read_owned() else {
        return error(
            StatusCode::CONFLICT,
            "the workspace is in use by an exclusive operation",
        );
    };
    let session = selected.map_or_else(|| Session::create(&web.home, web.cwd.clone(), cfg), Ok);
    let session = match session {
        Ok(s) => s,
        Err(e) => return error(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    let id = session.info.id.clone();
    if input.retry && !session.info.unfinished {
        return error(StatusCode::CONFLICT, "this session has no unfinished turn");
    }
    let (stop, mut cancel) = oneshot::channel();
    let (send, mut steering) = Steering::interactive(&session.config);
    let questions_enabled = freehand_rs::config::document(&web.home)
        .ok()
        .is_some_and(|doc| doc.get("request_user_input") != Some(&Value::Bool(false)));
    steering.questions = questions_enabled.then(Default::default);
    let steerable = true;
    let started = job.seq;
    job.active.insert(
        id.clone(),
        Running {
            questions: steering.questions.clone(),
            pending: None,
            started,
            turn_started: std::time::Instant::now(),
            steer: Some(send),
            stop: Some(stop),
        },
    );
    if input.retry {
        job.push(&id, json!({"type":"user","text":"(retry unfinished turn)"}));
    }
    let shared = web.job.clone();
    let running = id.clone();
    tokio::spawn(async move {
        let _workspace = workspace;
        let mut agent = Agent {
            session,
            store: web.store,
            http: web.http,
        };
        let mut next = (!input.retry).then(|| Queued {
            id: String::new(),
            text,
            images,
            names: input
                .images
                .into_iter()
                .map(|picture| picture.name)
                .collect(),
        });
        let mut steering = steering;
        loop {
            let result = async {
                let mut prepared = None;
                let expanded;
                let item = if let Some(message) = &next {
                    let cfg = &agent.session.config;
                    expanded = commands::expand(
                        agent.session.home(),
                        &agent.session.info.cwd,
                        cfg.trusted,
                        &message.text,
                    )
                    .unwrap_or_else(|| message.text.clone());
                    let text = expanded.trim();
                    let images =
                        freehand_rs::attachments::fit(message.images.clone(), cfg.image_budget())
                            .await?;
                    let (user, keys) =
                        freehand_rs::image_blobs::web_message(&agent.session, text, &images)?;
                    prepared = Some(json!({"type":"user","text":text,"image_keys":keys}));
                    Some((text, user))
                } else {
                    None
                };
                agent
                    .run_item_with_steering(
                        item,
                        |e| {
                            let mut job = shared.lock().unwrap();
                            // The session event follows the durable save. Earlier failures
                            // must return the original text and attachments, not a retry.
                            if e["type"] == "session"
                                && let Some(user) = prepared.take()
                            {
                                next = None;
                                job.push(&running, user);
                            }
                            job.push(&running, e);
                        },
                        async {
                            (&mut cancel).await?;
                            Ok(())
                        },
                        steering,
                    )
                    .await
            }
            .await;
            let mut job = shared.lock().unwrap();
            let failure = result.err().map(|e| e.to_string());
            if let Some(unsent) = next.take() {
                job.returned
                    .entry(running.clone())
                    .or_default()
                    .push_back(unsent);
            }
            // Apply before constructing the next message or its steering channel.
            let pending = job
                .active
                .get_mut(&running)
                .and_then(|active| active.pending.take());
            let model_error = pending
                .and_then(|next| next.apply(&mut agent.session).err())
                .map(|e| format!("Could not change model: {e}"));
            job.push(
                &running,
                json!({"type":"result","status":agent.session.info.status,"error":failure,"model_error":model_error}),
            );
            if failure.is_none()
                && model_error.is_none()
                && job
                    .active
                    .get(&running)
                    .is_some_and(|active| active.stop.is_some())
            {
                if let Some(message) = job
                    .queued
                    .get_mut(&agent.session.info.id)
                    .and_then(VecDeque::pop_front)
                {
                    let (send, mut channel) = Steering::interactive(&agent.session.config);
                    channel.questions = questions_enabled.then(Default::default);
                    if let Some(active) = job.active.get_mut(&running) {
                        active.questions = channel.questions.clone();
                        active.steer = Some(send);
                        active.turn_started = std::time::Instant::now();
                    }
                    steering = channel;
                    next = Some(message);
                    continue;
                }
            }
            // Release the session lock before another request can observe an idle session.
            drop(agent);
            job.active.remove(&running);
            if let Some(mut queue) = job
                .queued
                .remove(&running)
                .filter(|queue| !queue.is_empty())
            {
                job.returned
                    .entry(running.clone())
                    .or_default()
                    .append(&mut queue);
            }
            break;
        }
    });
    (
        StatusCode::ACCEPTED,
        Json(json!({"session":id,"steerable":steerable})),
    )
        .into_response()
}

#[derive(Deserialize)]
struct QuestionAnswer {
    session: String,
    request_id: String,
    answers: Vec<String>,
    skip: bool,
}

async fn answer_question(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(input): Json<QuestionAnswer>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    let mut job = web.job.lock().unwrap();
    let Some((questions, steer)) = job
        .active
        .get(&input.session)
        .and_then(|r| r.questions.as_ref().zip(r.steer.as_ref()))
    else {
        return error(StatusCode::CONFLICT, "question expired");
    };
    match questions.answer(
        &input.request_id,
        (!input.skip).then_some(input.answers),
        steer,
    ) {
        Ok(_) => {
            job.push(
                &input.session,
                json!({"type":"answered","request_id":input.request_id}),
            );
            Json(json!({"ok":true})).into_response()
        }
        Err(e) => error(StatusCode::CONFLICT, &e.to_string()),
    }
}

#[derive(Deserialize)]
struct QueueTarget {
    id: String,
}

async fn remove_queued(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(target): Json<QueueTarget>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    let mut job = web.job.lock().unwrap();
    let item = job.queued.values_mut().find_map(|queue| {
        let index = queue.iter().position(|item| item.id == target.id)?;
        queue.remove(index)
    });
    let Some(item) = item else {
        return error(StatusCode::NOT_FOUND, "message already sent or removed");
    };
    job.queued.retain(|_, queue| !queue.is_empty());
    Json(json!({"text":item.text,"images":item.pictures()})).into_response()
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
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(query): Query<FileQuery>,
) -> Response {
    workbench_json(&web, &headers, || {
        crate::workbench::files(&web.cwd, &web.home, &query.path)
    })
}

async fn file(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(query): Query<FileQuery>,
) -> Response {
    workbench_json(&web, &headers, || {
        crate::workbench::preview(&web.cwd, &web.home, &query.path)
    })
}

async fn download(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(query): Query<FileQuery>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    match crate::workbench::download(&web.cwd, &web.home, &query.path) {
        Ok(data) => (
            [
                ("content-type", "application/octet-stream"),
                ("content-disposition", "attachment"),
                ("content-security-policy", "sandbox; default-src 'none'"),
                ("x-content-type-options", "nosniff"),
            ],
            data,
        )
            .into_response(),
        Err(problem) => error(StatusCode::BAD_REQUEST, &problem.to_string()),
    }
}

async fn git(Workspace(web): Workspace, headers: HeaderMap) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    panel_response(crate::workbench::git(&web.cwd, &web.home).await)
}

async fn file_action(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(input): Json<crate::workbench::FileAction>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    panel_response(crate::workbench::file_action(&web.cwd, &web.home, input).await)
}

async fn git_action(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(input): Json<crate::workbench::GitInput>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    let Ok(_workspace) = web.workspace.try_write() else {
        return error(
            StatusCode::CONFLICT,
            "wait until the current task has finished",
        );
    };
    panel_response(crate::workbench::git_action(&web.cwd, &web.home, input).await)
}

#[derive(Deserialize)]
struct SentImage {
    session: String,
    key: String,
}

async fn sent_image(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(query): Query<SentImage>,
) -> Response {
    workbench_json(&web, &headers, || {
        let selected = state::find(&web, &query.session)?;
        let dir = web.home.join("rust-sessions").join(selected.id);
        let bytes = freehand_rs::image_blobs::load(&dir, &query.key)?;
        Ok(json!({"data":STANDARD.encode(bytes)}))
    })
}

async fn history(
    Workspace(web): Workspace,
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
    Workspace(web): Workspace,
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
    let can_send = job
        .active
        .get(&input.session)
        .and_then(|turn| turn.steer.as_ref())
        .is_some_and(|tx| tx.try_send(text.to_owned()).is_ok());
    if !can_send {
        return error(
            StatusCode::CONFLICT,
            "this turn cannot accept another steering message",
        );
    }
    job.push(&input.session, json!({"type":"user", "text":text}));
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
    if web.job.lock().unwrap().active.contains_key(&target.session) {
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
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(target): Query<SnapshotTarget>,
) -> Response {
    let session = match snapshot_session(&web, &headers, target) {
        Ok(session) => session,
        Err(error) => return *error,
    };
    let Ok(_workspace) = web.workspace.try_read() else {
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
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(target): Json<SnapshotTarget>,
) -> Response {
    let session = match snapshot_session(&web, &headers, target) {
        Ok(session) => session,
        Err(error) => return *error,
    };
    let Ok(_workspace) = web.workspace.try_write() else {
        return error(StatusCode::CONFLICT, "the workspace is already in use");
    };
    match snapshots::undo(&session).await {
        Ok(id) => Json(json!({"snapshot":id})).into_response(),
        Err(e) => error(StatusCode::CONFLICT, &e.to_string()),
    }
}

#[derive(Deserialize)]
struct StopTarget {
    session: Option<String>,
}

async fn stop(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(target): Query<StopTarget>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "open the URL printed by Freehand");
    }
    let mut job = web.job.lock().unwrap();
    let session = target
        .session
        .or_else(|| job.latest().map(|(id, _)| id.clone()));
    if let Some(active) = session.and_then(|id| job.active.get_mut(&id)) {
        active.steer = None;
        if let Some(stop) = active.stop.take() {
            let _ = stop.send(());
        }
    }
    StatusCode::NO_CONTENT.into_response()
}
