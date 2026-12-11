use super::{Web, Workspace, authorized, decode_pictures, error};
use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
};
use freehand_rs::{
    config, context,
    session::{self, Session},
    snapshots,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    convert::Infallible,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

fn result(value: anyhow::Result<Value>) -> Response {
    match value {
        Ok(value) => Json(value).into_response(),
        Err(problem) => error(StatusCode::BAD_REQUEST, &problem.to_string()),
    }
}

fn find(web: &Web, id: &str) -> anyhow::Result<session::Info> {
    let entry = session::find(&web.home, &web.cwd, Some(id))?;
    anyhow::ensure!(
        entry.id == id && entry.cwd == web.cwd,
        "session is not in this workspace"
    );
    Ok(entry)
}

#[derive(Deserialize)]
pub(super) struct Action {
    session: String,
    action: String,
    title: Option<String>,
    model: Option<String>,
    connection: Option<String>,
    effort: Option<String>,
    on: Option<bool>,
    turn: Option<usize>,
    format: Option<String>,
    what: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    force: bool,
}

async fn change(web: &Web, action: Action) -> anyhow::Result<Value> {
    if action.action == "restore" {
        anyhow::ensure!(
            session::trash_list(&web.home)?
                .into_iter()
                .any(|row| row.id == action.session && row.cwd == web.cwd),
            "session is not in this workspace"
        );
        session::restore_trashed(&web.home, &action.session)?;
        return Ok(json!({"id":action.session}));
    }
    let selected = find(web, &action.session)?;
    let mut target = Session::open(&web.home, selected)?;
    match action.action.as_str() {
        "export" => {
            let format = action.format.as_deref().unwrap_or("md");
            let items = target.history_items()?;
            match format {
                "md" => {
                    return Ok(json!({"contents":crate::markdown(&items),"extension":format}));
                }
                "html" => {
                    return Ok(json!({"contents":crate::html_export(&items),"extension":format}));
                }
                _ => anyhow::bail!("unknown export format"),
            }
        }
        "context" => return Ok(context::info(&target)),
        "diff" => {
            let id = action.title.as_deref();
            let patch: String = snapshots::diff(&target, id)
                .await?
                .chars()
                .take(400_000)
                .collect();
            return Ok(json!({"patch":patch}));
        }
        "snapshots" => {
            return Ok(
                json!({"snapshots":snapshots::list(&target)?,"turns":target.rewind_points()?,
            "recover_conversation":target.has_rewind_backup(),"recover_files":snapshots::can_put_back(&target)}),
            );
        }
        "snapshot-paths" => {
            let id = action
                .title
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("choose a snapshot"))?;
            let _workspace = web
                .workspace
                .try_read()
                .map_err(|_| anyhow::anyhow!("workspace is running"))?;
            let paths = snapshots::changed_paths(&target, id).await?;
            return Ok(json!({"paths":paths}));
        }
        "fork" => {
            let cut = match action.turn {
                Some(turn) => target.user_boundary(turn + 1).unwrap_or(target.items.len()),
                None => target.items.len(),
            };
            return Ok(json!({"id":target.fork_at(cut)?.info.id}));
        }
        "delete" => {
            target.trash()?;
            return Ok(json!({"ok":true}));
        }
        "rename" => {
            target.rename(action.title.as_deref().unwrap_or_default())?;
            return Ok(json!({"id":target.info.id}));
        }
        "pin" => target.info.pinned = action.on.unwrap_or(true),
        "archive" => target.info.archived = action.on.unwrap_or(true),
        "model" => {
            let mut cfg = if let Some(id) = action.connection {
                freehand_rs::connections::pick(&web.home, &id, target.config.trusted)?.0
            } else {
                target.config.clone()
            };
            if let Some(model) = action
                .model
                .filter(|value| !value.trim().is_empty() && value.len() <= 256)
            {
                cfg.context_window = freehand_rs::models::context_window(&web.home, &model);
                cfg.model = model;
            }
            if let Some(effort) = action.effort {
                anyhow::ensure!(
                    ["none", "low", "medium", "high", "xhigh", "max"].contains(&effort.as_str()),
                    "invalid effort"
                );
                cfg.reasoning_effort = Some(effort);
            }
            if cfg.context_window.is_none() {
                cfg.context_window = freehand_rs::models::context_window(&web.home, &cfg.model);
            }
            target.switch_config(cfg)?;
            return Ok(json!({"id":target.info.id,"model":target.config.model}));
        }
        "rewind" => {
            let _workspace = web
                .workspace
                .try_write()
                .map_err(|_| anyhow::anyhow!("workspace is running"))?;
            let what = action.what.as_deref().unwrap_or("conversation");
            anyhow::ensure!(
                ["conversation", "code", "both"].contains(&what),
                "choose what to rewind"
            );
            let conversation = if what != "code" {
                let turn = action
                    .turn
                    .ok_or_else(|| anyhow::anyhow!("choose a message"))?;
                Some(target.plan_rewind(turn)?)
            } else {
                None
            };
            if what != "conversation" {
                snapshots::restore(
                    &target,
                    action.title.as_deref(),
                    &action.paths,
                    action.force,
                )
                .await?;
            }
            if let Some(plan) = conversation {
                target.rewind_conversation(plan)?;
            }
            return Ok(json!({"id":target.info.id}));
        }
        "put-back" => {
            let _workspace = web
                .workspace
                .try_write()
                .map_err(|_| anyhow::anyhow!("workspace is running"))?;
            match action.what.as_deref() {
                Some("code") => snapshots::put_back(&target).await?,
                Some("conversation") => target.put_conversation_back()?,
                _ => anyhow::bail!("choose what to put back"),
            }
            return Ok(json!({"id":target.info.id}));
        }
        _ => anyhow::bail!("unknown session action"),
    }
    target.save()?;
    Ok(json!({"id":target.info.id}))
}

pub(super) async fn session_action(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(action): Json<Action>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result(change(&web, action).await)
}

#[derive(Deserialize)]
pub(super) struct Search {
    #[serde(default)]
    q: String,
    #[serde(default)]
    trash: bool,
}

pub(super) async fn search(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(query): Query<Search>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        let q: String = query.q.trim().to_lowercase().chars().take(200).collect();
        let rows = if query.trash {
            session::trash_list(&web.home)?
        } else {
            session::list(&web.home, Some(&web.cwd))?
        };
        let mut hits = Vec::new();
        for row in rows.into_iter().filter(|row| row.cwd == web.cwd).take(500) {
            let title = row.title.as_deref().unwrap_or_default();
            let mut snippet = None;
            if !q.is_empty() && !title.to_lowercase().contains(&q) && !row.id.contains(&q) {
                if query.trash {
                    continue;
                }
                let history =
                    crate::workbench::history(&web.home, &web.cwd, &row.id).unwrap_or_default();
                snippet = history["messages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|value| value["text"].as_str())
                    .find(|text| text.to_lowercase().contains(&q))
                    .map(|text| text.chars().take(240).collect::<String>());
                if snippet.is_none() {
                    continue;
                }
            }
            hits.push(json!({"id":row.id,"title":title,"snippet":snippet,"pinned":row.pinned,"archived":row.archived}));
            if hits.len() >= 40 {
                break;
            }
        }
        Ok(json!({"hits":hits}))
    })())
}

const READ_SESSIONS: &str = "rust_read_sessions";

fn finished(status: &str) -> bool {
    matches!(status, "done" | "error" | "context_full") || status.starts_with("stopped_")
}

pub(super) async fn activity(State(web): State<Web>, headers: HeaderMap) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        let seen = config::document(&web.home)?
            .remove(READ_SESSIONS)
            .unwrap_or_default();
        let projects = known_projects(&web);
        let sessions = session::list(&web.home, None)?;
        let states = web.projects.lock().unwrap();
        let mut unread = 0;
        let mut items = Vec::new();
        for row in sessions.into_iter().filter(|row| !row.archived) {
            let Some(project) = projects.iter().find(|project| project.path == row.cwd) else {
                continue;
            };
            let running = states
                .get(&row.cwd)
                .is_some_and(|state| state.job.lock().unwrap().active.contains_key(&row.id));
            let unseen = !running
                && finished(&row.status)
                && row.calls > 0
                && seen[&row.id] != json!(row.calls);
            unread += usize::from(unseen);
            if items.len() < 100 {
                items.push(json!({"id":row.id,"title":row.title,"project":project.name,"workspace":project.path,
                    "updated":row.updated,"status":row.status,"running":running,"unread":unseen}));
            }
        }
        Ok(json!({"sessions":items,"unread":unread}))
    })())
}

#[derive(Deserialize)]
pub(super) struct ReadSession {
    session: String,
}

pub(super) async fn mark_read(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(input): Json<ReadSession>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        let selected = find(&web, &input.session)?;
        if !finished(&selected.status) || selected.calls == 0 {
            return Ok(json!({"read":false}));
        }
        config::edit_document(&web.home, |document| {
            let entry = document.entry(READ_SESSIONS).or_insert_with(|| json!({}));
            if !entry.is_object() {
                *entry = json!({});
            }
            entry[&input.session] = json!(selected.calls);
            Ok(())
        })?;
        Ok(json!({"read":true}))
    })())
}

pub(super) async fn completions(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(query): Query<Search>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    let list: Vec<_> = if let Some(prefix) = query.q.strip_prefix('/') {
        freehand_rs::commands::available(&web.home, &web.cwd, web.cfg.trusted)
            .into_keys()
            .filter(|command| command.starts_with(prefix))
            .take(12)
            .map(|name| format!("/{name}"))
            .collect()
    } else if let Some(prefix) = query.q.strip_prefix('@') {
        crate::workbench::file_matches(&web.cwd, &web.home, prefix)
            .into_iter()
            .map(|path| format!("@{path}"))
            .collect()
    } else {
        Vec::new()
    };
    Json(json!({"results":list})).into_response()
}

#[derive(Deserialize)]
pub(super) struct DraftQuery {
    session: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Draft {
    session: Option<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    images: Vec<super::Picture>,
}

fn draft_path(web: &Web, selected: Option<&str>) -> anyhow::Result<PathBuf> {
    let key = format!(
        "{:x}",
        Sha256::digest(web.cwd.as_os_str().as_encoded_bytes())
    );
    let dir = web.home.join("rust-drafts").join(key);
    let name = if let Some(id) = selected.filter(|id| !id.is_empty()) {
        find(web, id)?.id
    } else {
        "new".into()
    };
    Ok(dir.join(format!("{name}.json")))
}

pub(super) async fn draft(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(query): Query<DraftQuery>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        let path = draft_path(&web, query.session.as_deref())?;
        let draft = match fs::read(path) {
            Ok(raw) => serde_json::from_slice::<Draft>(&raw)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Draft::default(),
            Err(error) => return Err(error.into()),
        };
        Ok(serde_json::to_value(draft)?)
    })())
}

pub(super) async fn save_draft(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(draft): Json<Draft>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        anyhow::ensure!(draft.text.len() <= 256 * 1024, "draft exceeds 256 KB");
        decode_pictures(&draft.images)?;
        let path = draft_path(&web, draft.session.as_deref())?;
        session::private_dir(path.parent().unwrap_or(Path::new(".")))?;
        session::write_json(&path, &draft)?;
        Ok(json!({"ok":true}))
    })())
}

const SETTINGS: &[&str] = &[
    "progress_updates",
    "status_line",
    "auto_resume_usage_limit",
    "snapshots",
    "web_theme",
    "model",
    "reasoning_effort",
    "service_tier",
    "reasoning_summary",
    "next_question",
    "session_titles",
    "max_cost_usd",
];

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct ProjectEntry {
    pub path: PathBuf,
    name: String,
    standalone: bool,
}

pub(super) fn known_projects(web: &Web) -> Vec<ProjectEntry> {
    let mut rows: Vec<ProjectEntry> = config::document(&web.home)
        .ok()
        .and_then(|settings| {
            serde_json::from_value(settings.get("rust_web_projects")?.clone()).ok()
        })
        .unwrap_or_default();
    if !rows.iter().any(|row| row.path == web.primary_cwd) {
        rows.insert(
            0,
            ProjectEntry {
                name: web
                    .primary_cwd
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                path: web.primary_cwd.clone(),
                standalone: false,
            },
        );
    }
    rows
}

pub(super) async fn projects(State(web): State<Web>, headers: HeaderMap) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    let rows = known_projects(&web);
    let states = web.projects.lock().unwrap();
    let entries: Vec<_> = rows
        .iter()
        .map(|row| {
            let busy = if row.path == web.cwd {
                web.job.lock().unwrap().busy()
            } else {
                states
                    .get(&row.path)
                    .is_some_and(|project| project.job.lock().unwrap().busy())
            };
            json!({"path":row.path,"name":row.name,"standalone":row.standalone,"busy":busy})
        })
        .collect();
    Json(json!({"projects":entries,"cwd":web.cwd})).into_response()
}

#[derive(Deserialize)]
pub(super) struct ProjectInput {
    action: String,
    path: Option<PathBuf>,
    branch: Option<String>,
    base: Option<String>,
    #[serde(default)]
    confirm: bool,
}

async fn edit(web: &Web, input: ProjectInput) -> anyhow::Result<Value> {
    let mut standalone = false;
    let path = match input.action.as_str() {
        "open" | "hide" => {
            let path = input
                .path
                .ok_or_else(|| anyhow::anyhow!("choose a project folder"))?
                .canonicalize()?;
            anyhow::ensure!(path.is_dir(), "choose an existing directory");
            path
        }
        "standalone" => {
            standalone = true;
            let path = web
                .home
                .join("rust-workspaces")
                .join(uuid::Uuid::new_v4().simple().to_string());
            session::private_dir(&path)?;
            path.canonicalize()?
        }
        "worktree" => {
            let cwd = input.path.as_ref().unwrap_or(&web.cwd).canonicalize()?;
            anyhow::ensure!(
                known_projects(web).iter().any(|entry| entry.path == cwd),
                "open the project first"
            );
            let branch = input
                .branch
                .as_deref()
                .filter(|branch| !branch.trim().is_empty())
                .ok_or_else(|| anyhow::anyhow!("enter a branch name"))?;
            freehand_rs::worktree::create(&web.home, &cwd, branch, input.base.as_deref())
                .await?
                .canonicalize()?
        }
        "remove-worktree" => {
            anyhow::ensure!(input.confirm, "confirm removing the clean worktree");
            let target = input
                .path
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("choose a worktree"))?
                .canonicalize()?;
            anyhow::ensure!(
                target != web.primary_cwd,
                "cannot remove the service's project"
            );
            let target_project = web
                .projects
                .lock()
                .unwrap()
                .entry(target.clone())
                .or_default()
                .clone();
            let _target = target_project
                .workspace
                .try_write()
                .map_err(|_| anyhow::anyhow!("worktree is running"))?;
            #[cfg(unix)]
            anyhow::ensure!(
                !target_project.terminals.running(),
                "close the worktree's terminals first"
            );
            freehand_rs::worktree::remove(&web.home, &web.cwd, &target).await?;
            target
        }
        _ => anyhow::bail!("unknown project action"),
    };
    config::edit_document(&web.home, |document| {
        let mut rows: Vec<ProjectEntry> = document
            .get("rust_web_projects")
            .cloned()
            .and_then(|rows| serde_json::from_value(rows).ok())
            .unwrap_or_default();
        if matches!(input.action.as_str(), "hide" | "remove-worktree") {
            rows.retain(|row| row.path != path);
        } else if !rows.iter().any(|row| row.path == path) {
            rows.push(ProjectEntry {
                name: if standalone {
                    "No project".into()
                } else {
                    path.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                },
                path: path.clone(),
                standalone,
            });
        }
        document.insert("rust_web_projects".into(), serde_json::to_value(rows)?);
        Ok(())
    })?;
    Ok(json!({"path":path}))
}

pub(super) async fn edit_project(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(input): Json<ProjectInput>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result(edit(&web, input).await)
}

pub(super) fn selected_config(web: &Web) -> config::Config {
    let mut cfg = web.cfg.clone();
    let Ok(settings) = config::document(&web.home) else {
        return cfg;
    };
    if let Ok(Some(trusted)) = config::project_trust(&web.home, &web.cwd) {
        cfg.trusted = trusted;
    }
    if let Some(id) = settings.get("active_connection").and_then(Value::as_str) {
        if let Ok((active, _)) = freehand_rs::connections::pick(&web.home, id, cfg.trusted) {
            cfg = active.interactive(true);
        }
    }
    cfg.runtime.progress_updates = settings
        .get("progress_updates")
        .and_then(Value::as_bool)
        .or(cfg.runtime.progress_updates);
    cfg.runtime.status_line = settings
        .get("status_line")
        .and_then(Value::as_bool)
        .or(cfg.runtime.status_line);
    cfg.auto_resume_usage_limit = settings
        .get("auto_resume_usage_limit")
        .and_then(Value::as_bool)
        .unwrap_or(cfg.auto_resume_usage_limit);
    cfg.snapshots = settings
        .get("snapshots")
        .and_then(Value::as_bool)
        .unwrap_or(cfg.snapshots);
    cfg.runtime.max_cost_usd = settings
        .get("max_cost_usd")
        .and_then(Value::as_f64)
        .or(cfg.runtime.max_cost_usd);
    if let Some(model) = settings
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty() && *model != cfg.model)
    {
        cfg.model = model.into();
        cfg.context_window = freehand_rs::models::context_window(&web.home, model);
    }
    if let Some(value) = settings.get("reasoning_effort").and_then(Value::as_str) {
        cfg.reasoning_effort = Some(value.into());
    }
    if let Some(value) = settings.get("service_tier").and_then(Value::as_str) {
        cfg.request.service_tier = Some(value.into());
    }
    if let Some(value) = settings.get("reasoning_summary").and_then(Value::as_str) {
        cfg.request.reasoning_summary = Some(value.into());
    }
    cfg
}

pub(super) async fn settings(Workspace(web): Workspace, headers: HeaderMap) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        let values = config::document(&web.home)?;
        let mut settings: serde_json::Map<_, _> = SETTINGS
            .iter()
            .filter_map(|key| Some(((*key).into(), values.get(*key)?.clone())))
            .collect();
        let cfg = selected_config(&web);
        settings.insert("trusted".into(), json!(cfg.trusted));
        settings.insert("model".into(), json!(cfg.model));
        settings.entry("session_titles").or_insert(json!("auto"));
        settings.insert("reasoning_effort".into(), json!(cfg.reasoning_effort));
        Ok(Value::Object(settings))
    })())
}

#[derive(Deserialize)]
pub(super) struct Trust {
    trusted: bool,
}

pub(super) async fn trust(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(input): Json<Trust>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result(
        config::set_project_trust(&web.home, &web.cwd, input.trusted).map(|()| json!({"ok":true})),
    )
}

#[derive(Deserialize)]
pub(super) struct Setting {
    key: String,
    value: Value,
}

pub(super) async fn set_setting(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(update): Json<Setting>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        anyhow::ensure!(
            SETTINGS.contains(&update.key.as_str()),
            "setting is not editable here"
        );
        let value = &update.value;
        let valid = match update.key.as_str() {
            "web_theme" => matches!(value.as_str(), Some("dark" | "light" | "system")),
            "reasoning_effort" => matches!(
                value.as_str(),
                Some("none" | "low" | "medium" | "high" | "xhigh" | "max")
            ),
            "reasoning_summary" => matches!(value.as_str(), Some("auto" | "concise" | "detailed")),
            "session_titles" => matches!(value.as_str(), Some("auto" | "off")),
            "max_cost_usd" => value
                .as_f64()
                .is_some_and(|value| value.is_finite() && value >= 0.0),
            "service_tier" | "model" => value
                .as_str()
                .is_some_and(|s| !s.trim().is_empty() && s.len() <= 256),
            _ => value.is_boolean(),
        };
        anyhow::ensure!(valid || value.is_null(), "invalid setting value");
        config::edit_document(&web.home, |data| {
            if update.value.is_null() {
                data.remove(&update.key);
            } else {
                data.insert(update.key, update.value);
            }
            Ok(())
        })?;
        Ok(json!({"ok":true}))
    })())
}

#[derive(Deserialize)]
pub(super) struct UsageQuery {
    days: Option<f64>,
}

pub(super) async fn usage(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(query): Query<UsageQuery>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result(crate::maintenance::stats(
        &web.home,
        &web.cwd,
        false,
        query.days.unwrap_or(7.0),
        true,
    ))
}

static PLAN_LIMITS: tokio::sync::Mutex<Option<(Instant, Value)>> =
    tokio::sync::Mutex::const_new(None);
static INSTALLING_LIMITS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Deserialize)]
pub(super) struct LimitQuery {
    fresh: Option<bool>,
}

pub(super) async fn limits(
    State(web): State<Web>,
    headers: HeaderMap,
    Query(query): Query<LimitQuery>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    let mut cache = PLAN_LIMITS.lock().await;
    if let Some((stamp, value)) = cache.as_ref() {
        if query.fresh != Some(true) && stamp.elapsed() < Duration::from_secs(60) {
            return Json(value.clone()).into_response();
        }
    }
    let mut value = crate::limits::read().await;
    value["checked"] = json!(session::now());
    *cache = Some((Instant::now(), value.clone()));
    Json(value).into_response()
}

#[derive(Deserialize)]
pub(super) struct InstallLimits {
    confirmed: bool,
}

pub(super) async fn install_limits(
    State(web): State<Web>,
    headers: HeaderMap,
    Json(input): Json<InstallLimits>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    if !input.confirmed {
        return error(
            StatusCode::BAD_REQUEST,
            "confirm the Codex CLI installation",
        );
    }
    let Ok(_install) = INSTALLING_LIMITS.try_lock() else {
        return error(StatusCode::CONFLICT, "Codex CLI is already being installed");
    };
    let value = crate::limits::install().await;
    *PLAN_LIMITS.lock().await = None;
    Json(value).into_response()
}

#[derive(Deserialize)]
pub(super) struct CopyFiles {
    destination: PathBuf,
    paths: Vec<String>,
}

pub(super) async fn copy_files(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(input): Json<CopyFiles>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        let destination = input.destination.canonicalize()?;
        anyhow::ensure!(
            known_projects(&web)
                .iter()
                .any(|project| project.path == destination),
            "open the destination project first"
        );
        let _workspace = web
            .workspace
            .try_write()
            .map_err(|_| anyhow::anyhow!("workspace is running"))?;
        let target = web
            .projects
            .lock()
            .unwrap()
            .entry(destination.clone())
            .or_default()
            .workspace
            .clone();
        let _target = target
            .try_write()
            .map_err(|_| anyhow::anyhow!("destination workspace is running"))?;
        let copied = crate::workbench::copy_files(&web.cwd, &destination, &web.home, &input.paths)?;
        Ok(json!({"copied":copied}))
    })())
}

#[derive(Deserialize)]
pub(super) struct Auxiliary {
    session: String,
    kind: Option<String>,
}

pub(super) async fn suggestion(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(input): Json<Auxiliary>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result(
        async {
            let kind = input.kind.as_deref().unwrap_or("suggestion");
            let config = config::document(&web.home)?;
            let enabled = if kind == "title" {
                config.get("session_titles").and_then(Value::as_str) != Some("off")
            } else {
                kind == "suggestion"
                    && config.get("next_question").and_then(Value::as_bool) == Some(true)
            };
            if !enabled {
                return Ok(json!({"text":null}));
            }
            let selected = find(&web, &input.session)?;
            let calls = selected.calls;
            if selected.status != "done" || (kind == "title" && selected.title_set_by_user) {
                return Ok(json!({"text":null}));
            }
            let dir = web.home.join("rust-sessions").join(&input.session);
            let path = dir.join(format!("{kind}.json"));
            let guard = session::private_file(&dir.join(format!("{kind}.lock")), false)?;
            if let Err(problem) = fs2::FileExt::try_lock_exclusive(&guard) {
                if problem.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
                    return Ok(json!({"pending":true}));
                }
                return Err(problem.into());
            }
            let cached: Value = fs::read(&path)
                .ok()
                .and_then(|raw| serde_json::from_slice(&raw).ok())
                .unwrap_or_default();
            if cached["call"] == json!(calls) || (kind == "title" && cached["call"].is_number()) {
                return Ok(cached);
            }
            let cfg: config::Config = serde_json::from_slice(&fs::read(dir.join("config.json"))?)?;
            let history = crate::workbench::history(&web.home, &web.cwd, &input.session)?;
            let rows = history["messages"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            let history = freehand_rs::suggestion::prompt(rows, kind);
            let answer = tokio::time::timeout(
                Duration::from_secs(15),
                freehand_rs::suggestion::complete(
                    &web.home,
                    cfg,
                    &web.store,
                    &web.http,
                    kind,
                    &history,
                    &input.session,
                ),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .filter(|answer| !answer.is_empty());
            let current = find(&web, &input.session)?;
            if current.calls != calls || current.status != "done" {
                return Ok(json!({"text":null}));
            }
            let record = json!({"call":calls,"text":answer});
            if kind == "title" {
                if let Some(title) = &answer {
                    let initial_title = selected.title.as_deref().unwrap_or_default();
                    if !current.title_set_by_user && current.title.as_deref() == Some(initial_title)
                    {
                        if let Ok(mut session) = Session::open(&web.home, current) {
                            if !session.info.title_set_by_user && session.info.calls == calls {
                                session.info.title = Some(title.clone());
                                session.save()?;
                            }
                        }
                    }
                }
            }
            session::write_json(&path, &record)?;
            Ok(record)
        }
        .await,
    )
}

#[derive(Deserialize)]
pub(super) struct ModelQuery {
    connection: Option<String>,
}

pub(super) async fn models(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(query): Query<ModelQuery>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    let (config, saved) = if let Some(id) = query.connection {
        match freehand_rs::connections::pick(&web.home, &id, web.cfg.trusted) {
            Ok(profile) => profile,
            Err(problem) => return error(StatusCode::BAD_REQUEST, &problem.to_string()),
        }
    } else {
        (selected_config(&web), None)
    };
    if let Some(models) = saved {
        let models: Vec<_> = models
            .into_iter()
            .map(|name| json!({"slug":name}))
            .collect();
        return Json(json!({"models":models,"saved":true})).into_response();
    }
    let response = if config.provider == config::Provider::Copilot {
        freehand_rs::copilot::invoke(&web.home, "models", json!({}), |_| {}).await
    } else {
        freehand_rs::models::discover(&web.home, &web.http, &web.store, &config)
            .await
            .map(|models| json!({"models":models}))
    };
    result(response)
}

pub(super) async fn connections(Workspace(web): Workspace, headers: HeaderMap) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result(freehand_rs::connections::list(&web.home))
}

#[derive(Deserialize)]
pub(super) struct ConnectionInput {
    #[serde(flatten)]
    change: freehand_rs::connections::Change,
    key: Option<String>,
    #[serde(default)]
    confirm: bool,
}

pub(super) async fn connection(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(input): Json<ConnectionInput>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result(
        async {
            if input.change.operation == "delete" {
                anyhow::ensure!(input.confirm, "confirm connection removal");
            }
            if let Some(key) = &input.key {
                anyhow::ensure!(
                    input.change.operation == "save"
                        && !key.trim().is_empty()
                        && key.len() <= 20_000,
                    "invalid API key"
                );
            }
            let id = freehand_rs::connections::change(&web.home, input.change)?;
            if let Some(key) = input.key {
                let (cfg, _) = freehand_rs::connections::pick(&web.home, &id, web.cfg.trusted)?;
                anyhow::ensure!(
                    cfg.provider != config::Provider::Copilot
                        && matches!(cfg.auth, config::Auth::ApiKey | config::Auth::Auto),
                    "this connection does not use an API key"
                );
                web.store
                    .save_key(&cfg.api_key_env, Some(key.trim()))
                    .await?;
            }
            Ok(json!({"id":id,"ok":true}))
        }
        .await,
    )
}

pub(super) async fn auth_status(Workspace(web): Workspace, headers: HeaderMap) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result(web.store.status())
}

#[derive(Deserialize)]
pub(super) struct AuthInput {
    action: String,
    service: String,
    key: Option<String>,
    name: Option<String>,
    #[serde(default)]
    allow_plaintext: bool,
}

pub(super) async fn auth(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(input): Json<AuthInput>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result(
        async {
            match (input.action.as_str(), input.service.as_str()) {
                ("login", "chatgpt") => {
                    web.store.login(1455, false, false).await?;
                }
                ("logout", "chatgpt") => {
                    web.store.logout().await?;
                }
                ("login", "copilot") => {
                    freehand_rs::copilot::login(&web.home, input.allow_plaintext, false, false)
                        .await?;
                }
                ("logout", "copilot") => {
                    let state =
                        freehand_rs::copilot::invoke(&web.home, "logout", json!({}), |_| {})
                            .await?;
                    freehand_rs::copilot::remember(&web.home, &state)?;
                }
                ("login" | "logout", service) => {
                    let name = match input.name.as_deref() {
                        Some(name) => name,
                        None => freehand_rs::services::get(service)?.key,
                    };
                    freehand_rs::services::validate_key_name(name)?;
                    let key = if input.action == "login" {
                        Some(
                            input
                                .key
                                .as_deref()
                                .map(str::trim)
                                .filter(|key| !key.is_empty() && key.len() <= 20_000)
                                .ok_or_else(|| anyhow::anyhow!("enter an API key"))?,
                        )
                    } else {
                        None
                    };
                    web.store.save_key(name, key).await?;
                }
                _ => anyhow::bail!("unknown sign-in action"),
            }
            web.store.status()
        }
        .await,
    )
}

#[derive(Deserialize)]
pub(super) struct ToolsQuery {
    server: Option<String>,
}

pub(super) async fn tools(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(input): Query<ToolsQuery>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result(async {
        let mut servers = freehand_rs::mcp::servers(&web.home)?;
        if let Some(server) = input.server {
            let spec = servers.remove(&server).ok_or_else(|| anyhow::anyhow!("unknown MCP server"))?;
            let mut connection = freehand_rs::mcp::Connection::open(web.http.clone(), spec, Duration::from_secs(30)).await?;
            return Ok(json!({"tools":connection.tools().await?}));
        }
        let names: Vec<_> = servers.into_iter().map(|(name, spec)| json!({"name":name,"kind":if spec.url.is_some(){"http"}else{"stdio"}})).collect();
        let skills: Vec<_> = freehand_rs::commands::skills(&web.home, &web.cwd, web.cfg.trusted).iter()
            .map(|skill| json!({"name":skill.name,"description":skill.description,"path":skill.path,
                "personal":skill.path.starts_with(web.home.join("skills"))})).collect();
        Ok(json!({"servers":names,"skills":skills}))
    }.await)
}

#[derive(Deserialize)]
pub(super) struct ToolsInput {
    action: String,
    name: String,
    text: Option<String>,
    spec: Option<freehand_rs::mcp::Spec>,
    #[serde(default)]
    confirm: bool,
}

pub(super) async fn tool_settings(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(input): Json<ToolsInput>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        anyhow::ensure!(
            !input.name.is_empty()
                && input.name.len() <= 100
                && input.name.as_bytes()[0].is_ascii_alphanumeric()
                && input
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)),
            "invalid tool name"
        );
        match input.action.as_str() {
            "mcp-save" => {
                let spec = input
                    .spec
                    .ok_or_else(|| anyhow::anyhow!("give an MCP server address or command"))?;
                anyhow::ensure!(
                    spec.url()?.is_some()
                        ^ spec
                            .command
                            .as_ref()
                            .is_some_and(|cmd| !cmd.trim().is_empty()),
                    "choose one MCP transport"
                );
                freehand_rs::mcp::edit(&web.home, &input.name, Some(&spec))?;
            }
            "mcp-remove" => {
                anyhow::ensure!(input.confirm, "confirm MCP server removal");
                freehand_rs::mcp::edit(&web.home, &input.name, None)?;
            }
            "skill-read" | "skill-save" | "skill-remove" => {
                let file = web.home.join("skills").join(&input.name).join("SKILL.md");
                let exists = file.exists();
                if input.action == "skill-read" {
                    anyhow::ensure!(file.metadata()?.len() <= 256_000, "skill is too large");
                    return Ok(json!({"text":fs::read_to_string(&file)?}));
                }
                if input.action == "skill-remove" {
                    anyhow::ensure!(exists && input.confirm, "confirm skill removal");
                    fs::remove_file(file)?;
                } else {
                    anyhow::ensure!(
                        !exists || input.confirm,
                        "confirm replacing the existing skill"
                    );
                    let text = input
                        .text
                        .as_deref()
                        .filter(|value| !value.trim().is_empty() && value.len() <= 256_000)
                        .ok_or_else(|| anyhow::anyhow!("enter skill text up to 256 KB"))?;
                    let folder = file
                        .parent()
                        .ok_or_else(|| anyhow::anyhow!("invalid skill folder"))?;
                    if folder.exists() {
                        anyhow::ensure!(
                            !folder.symlink_metadata()?.file_type().is_symlink(),
                            "skill folder is a symlink"
                        );
                    }
                    session::private_dir(folder)?;
                    session::write_atomic(&file, text.as_bytes())?;
                }
            }
            _ => anyhow::bail!("unknown tools operation"),
        }
        Ok(json!({"ok":true}))
    })())
}

#[derive(Deserialize)]
pub(super) struct Cursor {
    #[serde(default)]
    after: u64,
    session: Option<String>,
}

pub(super) async fn events(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(cursor): Query<Cursor>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    let header = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());
    let stream = futures_util::stream::unfold(
        (
            web,
            cursor.session,
            header.unwrap_or(cursor.after),
            Instant::now(),
        ),
        |(web, selected, mut after, start)| async move {
            while start.elapsed() < Duration::from_secs(60)
                && !web.closing.load(std::sync::atomic::Ordering::Acquire)
            {
                let next = {
                    let job = web.job.lock().unwrap();
                    job.events
                        .iter()
                        .find(|(seq, event)| {
                            *seq > after
                                && selected
                                    .as_deref()
                                    .is_none_or(|s| event["session"].as_str() == Some(s))
                        })
                        .cloned()
                };
                if let Some((seq, value)) = next {
                    after = seq;
                    return Some((
                        Ok::<_, Infallible>(
                            Event::default().id(seq.to_string()).data(value.to_string()),
                        ),
                        (web, selected, after, start),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            None
        },
    );
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

#[cfg(unix)]
#[derive(Deserialize)]
pub(super) struct TerminalRead {
    id: Option<String>,
    #[serde(default)]
    after: u64,
}

#[cfg(unix)]
pub(super) async fn terminals(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(input): Query<TerminalRead>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    if let Some(id) = input.id {
        result(web.terminals.read(&id, input.after))
    } else {
        Json(web.terminals.list()).into_response()
    }
}

#[cfg(unix)]
#[derive(Deserialize)]
pub(super) struct TerminalInput {
    action: String,
    id: Option<String>,
    text: Option<String>,
    cols: Option<u16>,
    rows: Option<u16>,
}

#[cfg(unix)]
pub(super) async fn terminal(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(input): Json<TerminalInput>,
) -> Response {
    use crate::pty::Control;
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        let cols = input.cols.unwrap_or(100);
        let rows = input.rows.unwrap_or(30);
        if input.action == "start" {
            let _gate = web.lifecycle.lock().unwrap();
            let _workspace = web
                .workspace
                .try_read()
                .map_err(|_| anyhow::anyhow!("workspace is in use"))?;
            anyhow::ensure!(
                !web.closing.load(std::sync::atomic::Ordering::Acquire),
                "the service is restarting"
            );
            return Ok(json!({"id":web.terminals.start(&web.cwd, cols, rows)?}));
        }
        let id = input
            .id
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("select a terminal"))?;
        let action = match input.action.as_str() {
            "send" => {
                let text = input.text.unwrap_or_default();
                anyhow::ensure!(text.len() <= 64_000, "terminal input is too large");
                Control::Send(text)
            }
            "resize" => Control::Resize(cols, rows),
            "stop" => Control::Stop,
            _ => anyhow::bail!("unknown terminal action"),
        };
        web.terminals.tell(id, action)?;
        Ok(json!({"ok":true}))
    })())
}
