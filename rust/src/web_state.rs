//! Web workbench state and settings handlers. Keep persistent user data here rather than relying
//! on a browser tab to own projects, drafts, or session metadata.

use super::{Web, Workspace, authorized, decode_pictures, error};
use anyhow::Context;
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
        Err(problem) if problem.is::<freehand_rs::connections::UnknownConnection>() => {
            error(StatusCode::NOT_FOUND, &problem.to_string())
        }
        Err(problem) if problem.is::<freehand_rs::models::UnsupportedEffort>() => {
            error(StatusCode::CONFLICT, &problem.to_string())
        }
        Err(problem) => error(StatusCode::BAD_REQUEST, &problem.to_string()),
    }
}

pub(super) fn find(web: &Web, id: &str) -> anyhow::Result<session::Info> {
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
    compaction: Option<context::Compaction>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    force_paths: Vec<String>,
}

fn change_model(web: &Web, selected: session::Info, action: Action) -> anyhow::Result<Value> {
    let select = |base: config::Config,
                  prior: Option<&super::ModelSelection>|
     -> anyhow::Result<super::ModelSelection> {
        let cfg = match &action.connection {
            Some(id) => freehand_rs::connections::pick(&web.home, id, base.trusted)?,
            None => base,
        };
        let config = freehand_rs::models::selection(
            &web.home,
            cfg,
            action.model.as_deref(),
            action.effort.as_deref(),
        )?;
        Ok(super::ModelSelection {
            config,
            // An effort-only edit keeps the queued choice; switching connections replaces it.
            remember_model: action.model.is_some()
                || (prior.is_some_and(|p| p.remember_model) && action.connection.is_none()),
            remember_effort: action.effort.is_some()
                || (prior.is_some_and(|p| p.remember_effort) && action.connection.is_none()),
        })
    };
    let reply = |cfg: &config::Config, pending: bool| json!({"id":action.session,"model":cfg.model,"reasoning_effort":cfg.reasoning_effort,"pending":pending});
    // Serialize with the handoff between turns. Only the worker may edit a running session.
    let mut job = web.job.lock().unwrap();
    if let Some(running) = job.active.get_mut(&selected.id) {
        let next = match &running.pending {
            Some(prev) => select(prev.config.clone(), Some(prev))?,
            None => select(session::read_config(&web.home, &selected)?, None)?,
        };
        return Ok(reply(&running.pending.insert(next).config, true));
    }
    drop(job);
    let mut target = Session::open(&web.home, selected)?;
    select(target.config.clone(), None)?.apply(&mut target)?;
    Ok(reply(&target.config, false))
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
    if action.action == "purge" {
        anyhow::ensure!(
            action.title.as_deref() == Some(&action.session),
            "type the session ID to confirm"
        );
        anyhow::ensure!(
            session::trash_list(&web.home)?
                .iter()
                .any(|row| row.id == action.session && row.cwd == web.cwd),
            "session is not in this workspace's Trash"
        );
        session::purge_trashed(&web.home, &action.session)?;
        return Ok(json!({"ok":true}));
    }
    let selected = find(web, &action.session)?;
    if action.action == "model" {
        return change_model(web, selected, action);
    }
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
        "compaction" => {
            if let Some(cfg) = action.compaction {
                validate_compaction(&cfg)?;
                target.config.runtime.compaction = Some(cfg);
                target.save_config()?;
            }
            return Ok(json!({"compaction":target.config.runtime.compaction}));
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
            let files = snapshots::preview_restore(&target, id).await?;
            let paths: Vec<_> = files.iter().map(|file| &file.path).collect();
            return Ok(json!({"paths":paths,"files":files}));
        }
        "fork" => {
            let fork = if let Some(turn) = action.turn {
                target.fork_after_turn(turn)?
            } else {
                target.fork_at(target.items.len())?
            };
            return Ok(json!({"id":fork.info.id}));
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
                Some((target.plan_rewind(turn)?, target.turn_item(turn)?))
            } else {
                None
            };
            if what != "conversation" {
                snapshots::restore_selected(
                    &target,
                    action.title.as_deref(),
                    &action.paths,
                    action.force,
                    &action.force_paths,
                )
                .await?;
            }
            if let Some((plan, item)) = conversation {
                let text = Session::turn_text(&item);
                let images: Vec<_> = crate::workbench::image_parts(&item).enumerate().map(|(i, (mime, data))|
                    json!({"data":data,"name":format!("Rewound image {}.{}", i + 1, &mime[6..])})).collect();
                target.rewind_conversation(plan)?;
                return Ok(json!({"id":target.info.id,"text":text,"images":images}));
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
    browse: bool,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    q: String,
    #[serde(default)]
    trash: bool,
}

fn excerpt(item: &Value, query: &str) -> Option<String> {
    let user = match item["role"].as_str()? {
        "user" => true,
        "assistant" => false,
        _ => return None,
    };
    let mut text = String::new();
    if let Some(value) = item["content"].as_str() {
        text.push_str(value);
    } else {
        for block in item["content"].as_array()? {
            if matches!(
                block["type"].as_str(),
                Some("text" | "input_text" | "output_text")
            ) {
                text.push_str(block["text"].as_str().unwrap_or_default());
            }
        }
    }
    let visible = if user {
        freehand_rs::instructions::user_text(&text)
    } else {
        &text
    };
    if visible.starts_with("[harness]") {
        return None;
    }
    visible.lines().find_map(|line| {
        let line = line.trim();
        let lower = line.to_lowercase();
        let byte = lower.find(query)?;
        let at = lower[..byte].chars().count();
        let mut snippet = if at > 40 { "…" } else { "" }.to_string();
        snippet.extend(
            line.chars()
                .skip(at.saturating_sub(40))
                .take(120.max(40 + query.chars().count())),
        );
        Some(snippet)
    })
}

fn search_projects(web: &Web, query: Search) -> anyhow::Result<Value> {
    let q: String = query.q.trim().to_lowercase().chars().take(200).collect();
    if !query.trash && !query.browse && q.is_empty() {
        return Ok(json!({"hits":[]}));
    }
    let projects: std::collections::HashMap<_, _> = known_projects(web)
        .into_iter()
        .map(|row| (row.path, (row.name.to_lowercase(), row.name)))
        .collect();
    let rows = if query.trash {
        session::trash_list(&web.home)?
    } else {
        session::list(&web.home, None)?
    };
    let mut hits = Vec::new();
    let mut skip = query.offset;
    for row in rows {
        if query.trash && row.cwd != web.cwd {
            continue;
        }
        let Some((lower_name, project)) = projects.get(&row.cwd) else {
            continue;
        };
        let title = row.title.as_deref().unwrap_or_default();
        let mut snippet = None;
        if !q.is_empty()
            && !title.to_lowercase().contains(&q)
            && !row.id.contains(&q)
            && !lower_name.contains(&q)
        {
            if query.trash {
                continue;
            }
            let dir = web.home.join("rust-sessions").join(&row.id);
            let history =
                session::read_items(&dir).and_then(|items| context::history(&dir, &row, items));
            let Ok(history) = history else { continue };
            snippet = history.iter().find_map(|item| excerpt(item, &q));
            if snippet.is_none() {
                continue;
            }
        }
        if skip > 0 {
            skip -= 1;
            continue;
        }
        let path = if row.cwd == web.primary_cwd {
            Path::new("")
        } else {
            &row.cwd
        };
        hits.push(
            json!({"id":row.id,"title":title,"snippet":snippet,"pinned":row.pinned,
            "archived":row.archived,"project":project,"workspace":path}),
        );
        if hits.len() > 40 {
            break;
        }
    }
    let more = hits.len() > 40;
    hits.truncate(40);
    Ok(json!({"hits":hits,"more":more}))
}

pub(super) async fn search(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(query): Query<Search>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result(
        tokio::task::spawn_blocking(move || search_projects(&web, query))
            .await
            .context("search worker failed")
            .and_then(|hits| hits),
    )
}

const READ_SESSIONS: &str = "rust_read_sessions";

fn finished(status: &str) -> bool {
    matches!(status, "done" | "error" | "interrupted" | "context_full")
        || status.starts_with("stopped_")
}

pub(super) fn read_sessions(home: &Path) -> anyhow::Result<Value> {
    Ok(config::document(home)?
        .remove(READ_SESSIONS)
        .unwrap_or_default())
}

pub(super) fn unread(row: &session::Info, seen: &Value) -> bool {
    !row.archived && finished(&row.status) && row.calls > 0 && seen[&row.id] != json!(row.calls)
}

pub(super) async fn activity(State(web): State<Web>, headers: HeaderMap) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        let seen = read_sessions(&web.home)?;
        let projects = known_projects(&web);
        let sessions = session::list(&web.home, None)?;
        let states = web.projects.lock().unwrap();
        let mut unread_count = 0;
        let mut running_count = 0;
        let mut items = Vec::new();
        for row in sessions.into_iter().filter(|row| !row.archived) {
            let Some(project) = projects.iter().find(|project| project.path == row.cwd) else {
                continue;
            };
            let running = states
                .get(&row.cwd)
                .is_some_and(|state| state.job.lock().unwrap().active.contains_key(&row.id));
            running_count += usize::from(running);
            let unseen = !running && unread(&row, &seen);
            unread_count += usize::from(unseen);
            if items.len() < 100 {
                items.push(json!({"id":row.id,"title":row.title,"project":project.name,"workspace":project.path,
                    "updated":row.updated,"status":row.status,"running":running,"unread":unseen,"calls":row.calls,
                    "can_mark":!running && finished(&row.status) && row.calls > 0}));
            }
        }
        Ok(json!({"sessions":items,"unread":unread_count,"running":running_count}))
    })())
}

#[derive(Deserialize)]
pub(super) struct ReadSession {
    session: String,
    #[serde(default)]
    unread: bool,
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
            if input.unread {
                entry.as_object_mut().unwrap().remove(&input.session);
            } else {
                entry[&input.session] = json!(selected.calls);
            }
            Ok(())
        })?;
        Ok(json!({"read":!input.unread}))
    })())
}

// The default workspace outlives trust edits. Use the startup flag only when there is no saved decision.
fn project_commands_allowed(web: &Web) -> bool {
    config::project_trust(&web.home, &web.cwd)
        .map(|decision| decision.unwrap_or(web.cfg.trusted))
        .unwrap_or(false)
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
        freehand_rs::commands::available(&web.home, &web.cwd, project_commands_allowed(&web))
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

// Keep drafts scoped to their workspace and selected session so switching views does not overwrite another draft.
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
    result(store_draft(&web, &draft).map(|()| json!({"ok":true})))
}

fn store_draft(web: &Web, draft: &Draft) -> anyhow::Result<()> {
    anyhow::ensure!(draft.text.len() <= 256 * 1024, "draft exceeds 256 KB");
    decode_pictures(&draft.images)?;
    let path = draft_path(web, draft.session.as_deref())?;
    session::private_dir(path.parent().unwrap_or(Path::new(".")))?;
    session::write_json(&path, &draft)
}

pub(super) async fn return_queue(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(mut draft): Json<Draft>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        let id = draft
            .session
            .clone()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow::anyhow!("choose a session"))?;
        let mut job = web.job.lock().unwrap();
        let Some(waiting) = job.returned.get_mut(&id) else {
            return Ok(json!({"claimed":0}));
        };
        let mut texts = Vec::new();
        let mut images = Vec::new();
        let mut bytes = draft.text.len();
        let mut claimed = 0;
        for item in waiting.iter() {
            if bytes + item.text.len() + 2 > 256 * 1024
                || draft.images.len() + images.len() + item.images.len() > 8
            {
                break;
            }
            bytes += item.text.len() + 2;
            if !item.text.is_empty() {
                texts.push(item.text.as_str());
            }
            images.extend(item.pictures());
            claimed += 1;
        }
        anyhow::ensure!(
            claimed > 0,
            "Make room in the draft to recover the queued messages"
        );
        texts.push(&draft.text);
        draft.text = texts
            .iter()
            .filter(|text| !text.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("\n\n");
        images.append(&mut draft.images);
        draft.images = images;
        store_draft(&web, &draft)?;
        waiting.drain(..claimed);
        if waiting.is_empty() {
            job.returned.remove(&id);
        }
        Ok(json!({"claimed":claimed,"draft":draft}))
    })())
}

#[test]
fn zero_reserve_or_recent_is_valid_but_zero_threshold_is_not() {
    let mut config = context::Compaction::default();
    config.budgets.reserve_tokens = Some(0);
    config.budgets.keep_recent_tokens = Some(0);
    assert!(validate_compaction(&config).is_ok());
    config.budgets.threshold_tokens = Some(0);
    assert!(validate_compaction(&config).is_err());
}

fn validate_compaction(cfg: &context::Compaction) -> anyhow::Result<()> {
    anyhow::ensure!(
        cfg.model_overrides.len() <= 128 && cfg.model_overrides.keys().all(|key| key.len() <= 256),
        "too many or invalid model overrides"
    );
    for budget in std::iter::once(&cfg.budgets).chain(cfg.model_overrides.values()) {
        anyhow::ensure!(
            budget.threshold_tokens != Some(0)
                && [
                    budget.threshold_tokens,
                    budget.reserve_tokens,
                    budget.keep_recent_tokens
                ]
                .into_iter()
                .flatten()
                .all(|tokens| tokens <= 100_000_000),
            "enter a positive token count"
        );
    }
    Ok(())
}

const INTERFACE_SETTINGS: &[&str] = &[
    "show_thinking",
    "web_theme",
    "notify",
    "progress_updates",
    "next_question",
];

const SETTINGS: &[&str] = &[
    "request_user_input",
    "web_language",
    "show_thinking",
    "notify",
    "progress_updates",
    "status_line",
    "auto_resume_usage_limit",
    "snapshots",
    "compaction",
    "web_theme",
    "rust_web_shortcuts",
    "rust_model_preferences",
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
pub(super) struct WorkspaceChange {
    action: String,
    id: String,
    confirm: String,
    destination: Option<PathBuf>,
}

fn owned_workspaces(home: &Path) -> anyhow::Result<Vec<(session::Info, bool)>> {
    Ok(session::list(home, None)?
        .into_iter()
        .map(|row| (row, false))
        .chain(
            session::trash_list(home)?
                .into_iter()
                .map(|row| (row, true)),
        )
        .collect())
}

fn standalone_path(home: &Path, id: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid workspace ID"
    );
    let base = home.join("rust-workspaces").canonicalize()?;
    let path = base.join(id);
    anyhow::ensure!(
        path.symlink_metadata()?.is_dir(),
        "choose a standalone workspace directory"
    );
    Ok(path)
}

fn inventory(path: &Path) -> (u64, usize, bool) {
    let mut pending = vec![path.to_owned()];
    let (mut bytes, mut count, mut visited) = (0u64, 0usize, 0usize);
    while let Some(path) = pending.pop() {
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            visited += 1;
            if visited > 20_000 {
                return (bytes, count, true);
            }
            if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                if meta.is_dir() {
                    pending.push(entry.path());
                } else {
                    bytes = bytes.saturating_add(meta.len());
                    count += 1;
                }
            }
        }
    }
    (bytes, count, false)
}

pub(super) async fn workspaces(State(web): State<Web>, headers: HeaderMap) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        let owners = owned_workspaces(&web.home)?;
        let mut rows = Vec::new();
        for entry in fs::read_dir(web.home.join("rust-workspaces"))
            .into_iter()
            .flatten()
            .flatten()
            .take(200)
        {
            let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Ok(path) = standalone_path(&web.home, &id) else {
                continue;
            };
            let (bytes, files, truncated) = inventory(&path);
            let sessions: Vec<_> = owners
                .iter()
                .filter(|(row, _)| row.cwd == path)
                .map(|(row, trash)| json!({"id":row.id,"title":row.title,"trash":trash}))
                .collect();
            rows.push(json!({"id":id,"path":path,"bytes":bytes,"files":files,"truncated":truncated,"owners":sessions}));
        }
        Ok(json!({"workspaces":rows}))
    })())
}

pub(super) async fn change_workspace(
    State(web): State<Web>,
    headers: HeaderMap,
    Json(input): Json<WorkspaceChange>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        anyhow::ensure!(
            input.confirm == input.id,
            "type the workspace ID to confirm"
        );
        let _gate = web.lifecycle.lock().unwrap();
        let path = standalone_path(&web.home, &input.id)?;
        anyhow::ensure!(
            path != web.primary_cwd,
            "cannot change the service's main workspace"
        );
        let state = web
            .projects
            .lock()
            .unwrap()
            .entry(path.clone())
            .or_default()
            .clone();
        let _workspace = state
            .workspace
            .try_write()
            .map_err(|_| anyhow::anyhow!("workspace is running"))?;
        #[cfg(unix)]
        anyhow::ensure!(
            !state.terminals.running(),
            "close the workspace's terminals first"
        );
        let owners: Vec<_> = owned_workspaces(&web.home)?
            .into_iter()
            .filter(|(row, _)| row.cwd == path)
            .collect();
        match input.action.as_str() {
            "remove" => {
                anyhow::ensure!(
                    owners.is_empty(),
                    "sessions still own this workspace (including Trash)"
                );
                fs::remove_dir_all(&path)?;
                config::edit_document(&web.home, |document| {
                    if let Some(rows) = document
                        .get_mut("rust_web_projects")
                        .and_then(Value::as_array_mut)
                    {
                        rows.retain(|row| row["path"] != json!(path));
                    }
                    Ok(())
                })?;
                Ok(json!({"ok":true}))
            }
            "move" => {
                anyhow::ensure!(
                    owners.len() <= 1 && owners.iter().all(|(_, trash)| !trash),
                    "another session or Trash entry owns this workspace; copy files instead"
                );
                let _owner = owners
                    .into_iter()
                    .next()
                    .map(|(row, _)| Session::open(&web.home, row))
                    .transpose()?;
                anyhow::ensure!(
                    !path.join(".git").is_file(),
                    "move linked worktrees with Git tools instead"
                );
                let raw = input
                    .destination
                    .context("choose a new absolute destination")?;
                anyhow::ensure!(raw.is_absolute(), "choose a new absolute destination");
                let parent = raw
                    .parent()
                    .context("choose a new absolute destination")?
                    .canonicalize()?;
                let dest = parent.join(raw.file_name().context("choose a new folder name")?);
                let home = web.home.canonicalize()?;
                anyhow::ensure!(
                    !dest.starts_with(&path) && !dest.starts_with(&home),
                    "choose a folder outside Freehand data"
                );
                anyhow::ensure!(
                    dest.symlink_metadata()
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
                    "the destination already exists"
                );
                move_workspace(&path, &dest, || {
                    config::edit_document(&web.home, |document| {
                        let rows = document
                            .entry("rust_web_projects")
                            .or_insert_with(|| json!([]));
                        let rows = rows.as_array_mut().context("invalid project list")?;
                        let name = dest.file_name().unwrap_or_default().to_string_lossy();
                        rows.push(json!({"path":dest,"name":name,"standalone":false}));
                        Ok(())
                    })
                })?;
                Ok(json!({"path":dest}))
            }
            _ => anyhow::bail!("unknown workspace action"),
        }
    })())
}

// Copy links as links: a workspace can contain links to data outside it.
fn copy_workspace(source: &Path, dest: &Path) -> anyhow::Result<()> {
    let meta = source.symlink_metadata()?;
    if meta.is_dir() {
        session::private_dir(dest)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_workspace(&entry.path(), &dest.join(entry.file_name()))?;
        }
        fs::set_permissions(dest, meta.permissions())?;
    } else if meta.is_file() {
        fs::copy(source, dest)?;
    } else if meta.file_type().is_symlink() {
        let target = fs::read_link(source)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, dest)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::{FileTypeExt, symlink_dir, symlink_file};
            if meta.file_type().is_symlink_dir() {
                symlink_dir(target, dest)?;
            } else {
                symlink_file(target, dest)?;
            }
        }
    } else {
        anyhow::bail!("cannot move special file {}", source.display());
    }
    Ok(())
}

fn move_workspace(
    source: &Path,
    dest: &Path,
    register: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut backup = None;
    match fs::rename(source, dest) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => {
            let staging =
                tempfile::tempdir_in(dest.parent().context("destination has no parent")?)?;
            let copy = staging.path().join("workspace");
            copy_workspace(source, &copy)?;
            let saved = tempfile::tempdir_in(source.parent().context("workspace has no parent")?)?;
            let original = saved.path().join("workspace");
            fs::rename(source, &original)?;
            if let Err(error) = fs::rename(&copy, dest) {
                if let Err(restore) = fs::rename(&original, source) {
                    return Err(restore).with_context(|| {
                        format!("restore workspace from {}", saved.keep().display())
                    });
                }
                return Err(error).context("install copied workspace");
            }
            backup = Some(saved);
        }
        Err(error) => return Err(error).context("move workspace"),
    }
    if let Err(error) = session::private_dir(source).and_then(|()| register()) {
        let _ = fs::remove_dir(source);
        if let Some(saved) = backup {
            if let Err(restore) = fs::rename(saved.path().join("workspace"), source) {
                return Err(restore)
                    .with_context(|| format!("restore workspace from {}", saved.keep().display()));
            }
            fs::remove_dir_all(dest)
                .context("remove the copied workspace after registration failed")?;
        } else {
            fs::rename(dest, source)
                .with_context(|| format!("restore workspace from {}", dest.display()))?;
        }
        return Err(error);
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
struct ProjectScript {
    name: String,
    command: String,
    #[serde(default)]
    setup: bool,
}

fn project_scripts(web: &Web) -> anyhow::Result<Vec<ProjectScript>> {
    let key = web.cwd.to_str().context("invalid project folder name")?;
    let settings = config::document(&web.home)?;
    if let Some(value) = settings.get("project_scripts").and_then(|v| v.get(key)) {
        Ok(serde_json::from_value(value.clone())?)
    } else {
        Ok(Vec::new())
    }
}

pub(super) async fn scripts(Workspace(web): Workspace, headers: HeaderMap) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result(project_scripts(&web).map(|items| json!({"items":items})))
}

#[derive(Deserialize)]
pub(super) struct ScriptsInput {
    items: Vec<ProjectScript>,
}

pub(super) async fn save_scripts(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Json(input): Json<ScriptsInput>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        let key = web.cwd.to_str().context("invalid project folder name")?;
        anyhow::ensure!(
            !web.cwd.starts_with(web.home.join("rust-workspaces")),
            "scripts belong to a project"
        );
        let items = input.items;
        anyhow::ensure!(
            items.len() <= 30 && items.iter().all(valid_script),
            "save up to 30 scripts with a name and one command line each"
        );
        config::edit_document(&web.home, |document| {
            let scripts = document
                .entry("project_scripts")
                .or_insert_with(|| json!({}));
            scripts[key] = serde_json::to_value(&items)?;
            Ok(())
        })?;
        Ok(json!({"items":items}))
    })())
}

fn valid_script(item: &ProjectScript) -> bool {
    !item.name.trim().is_empty()
        && item.name.chars().count() <= 60
        && !item.name.chars().any(char::is_control)
        && !item.command.trim().is_empty()
        && item.command.len() <= 4000
        && !item.command.chars().any(char::is_control)
}

#[derive(Deserialize)]
pub(super) struct ProjectInput {
    name: Option<String>,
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
        "open" | "hide" | "rename" => {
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
        if input.action == "rename" {
            anyhow::ensure!(
                path == web.primary_cwd
                    || rows.iter().any(|row| row.path == path && !row.standalone),
                "choose an open project"
            );
        }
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
        if input.action == "rename" {
            let name = input.name.as_deref().unwrap_or_default().trim();
            anyhow::ensure!(
                !name.is_empty() && name.chars().count() <= 100 && !name.contains(char::is_control),
                "choose a project name of 1–100 characters"
            );
            let row = rows
                .iter_mut()
                .find(|row| row.path == path)
                .context("unknown project")?;
            row.name = name.to_owned();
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
        if let Ok(active) = freehand_rs::connections::pick(&web.home, id, cfg.trusted) {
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
        cfg.set_model(model.into());
        if cfg.context_window.is_none() {
            cfg.context_window = freehand_rs::models::catalog_window(&web.home, &cfg);
        }
    }
    let options = cfg.model_options.get(&cfg.model);
    if let Some(value) = settings.get("reasoning_effort").and_then(Value::as_str) {
        if options.and_then(|o| o.reasoning_effort.as_ref()).is_none() {
            cfg.reasoning_effort = Some(value.into());
        }
    }
    if let Some(value) = settings.get("service_tier").and_then(Value::as_str) {
        if options.and_then(|o| o.service_tier.as_ref()).is_none() {
            cfg.request.service_tier = Some(value.into());
        }
    }
    if let Some(value) = settings.get("reasoning_summary").and_then(Value::as_str) {
        cfg.request.reasoning_summary = Some(value.into());
    }
    freehand_rs::models::fit_effort(&web.home, &mut cfg);
    cfg
}

#[derive(Deserialize)]
pub(super) struct SettingsQuery {
    session: Option<String>,
}

pub(super) async fn settings(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(query): Query<SettingsQuery>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    result((|| {
        let values = config::document(&web.home)?;
        let mut settings: serde_json::Map<_, _> = SETTINGS
            .iter()
            .filter_map(|key| Some(((*key).into(), values.get(*key)?.clone())))
            .collect();
        settings.insert("values".into(), interface_values(&values));
        let default = selected_config(&web);
        settings.insert("trusted".into(), json!(default.trusted));
        let cfg = if let Some(id) = query.session.filter(|id| !id.is_empty()) {
            session_selection(&web, &id)?
        } else {
            default
        };
        settings.insert("model".into(), json!(cfg.model));
        settings.insert("image_max_bytes".into(), json!(cfg.image_budget()));
        if let Some(name) = freehand_rs::connections::label(&web.home, &cfg) {
            settings.insert("connection_name".into(), json!(name));
            settings.insert("connection_id".into(), json!(cfg.connection_id));
        }
        settings.entry("session_titles").or_insert(json!("auto"));
        settings.insert("reasoning_effort".into(), json!(cfg.reasoning_effort));
        settings.insert(
            "efforts".into(),
            json!(freehand_rs::models::efforts(&web.home, &cfg)),
        );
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

fn valid_shortcuts(value: &Value) -> bool {
    let Some(values) = value.as_object() else {
        return false;
    };
    let mut seen = std::collections::HashSet::new();
    values.iter().all(|(name, chord)| {
        let Some(chord) = chord.as_str() else {
            return false;
        };
        if ![
            "new", "switcher", "settings", "files", "git", "terminal", "tasks", "health",
        ]
        .contains(&name.as_str())
            || !seen.insert(chord)
            || !chord.contains('+')
        {
            return false;
        }
        let mut key = chord;
        for flag in ["Mod+", "Alt+", "Shift+"] {
            if let Some(rest) = key.strip_prefix(flag) {
                key = rest;
            }
        }
        key.len() == 1
            && key
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b",./;`=-".contains(&b))
            && ![
                "Mod+Q",
                "Mod+W",
                "Mod+R",
                "Mod+L",
                "Mod+T",
                "Mod+C",
                "Mod+V",
                "Mod+X",
                "Mod+Z",
                "Mod+A",
                "Mod+F",
                "Mod+G",
                "Mod+Shift+G",
                "Mod+O",
            ]
            .contains(&chord)
    })
}

fn valid_model_preferences(value: &Value) -> bool {
    value.as_object().is_some_and(|states| {
        states.len() <= 128
            && states.iter().all(|(id, state)| {
                id.len() <= 128
                    && state.as_object().is_some_and(|state| state.len() == 2)
                    && [("favorites", 50), ("recent", 20)]
                        .iter()
                        .all(|(key, limit)| {
                            state[*key].as_array().is_some_and(|models| {
                                models.len() <= *limit
                                    && models.iter().all(|model| {
                                        model
                                            .as_str()
                                            .is_some_and(|id| !id.is_empty() && id.len() <= 256)
                                    })
                            })
                        })
            })
    })
}

fn interface_values(values: &serde_json::Map<String, Value>) -> Value {
    Value::Object(
        INTERFACE_SETTINGS
            .iter()
            .map(|&key| {
                (
                    key.to_owned(),
                    values.get(key).cloned().unwrap_or(Value::Null),
                )
            })
            .collect(),
    )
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
            "rust_web_shortcuts" => valid_shortcuts(value),
            "rust_model_preferences" => valid_model_preferences(value),
            "compaction" if !value.is_null() => {
                validate_compaction(&serde_json::from_value::<context::Compaction>(
                    value.clone(),
                )?)?;
                true
            }
            "show_thinking" => matches!(value.as_str(), Some("titles" | "full" | "off")),
            "notify" => matches!(value.as_str(), Some("bell" | "system" | "off")),
            "web_language" => matches!(value.as_str(), Some("auto" | "en" | "ko")),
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
        if let Some(effort) = value.as_str().filter(|_| update.key == "reasoning_effort") {
            freehand_rs::models::check_effort(&web.home, &selected_config(&web), effort)?;
        }
        let mut values = Value::Null;
        config::edit_document(&web.home, |data| {
            if update.value.is_null() {
                data.remove(&update.key);
            } else {
                data.insert(update.key, update.value);
            }
            values = interface_values(data);
            Ok(())
        })?;
        Ok(json!({"ok":true,"values":values}))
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
    // Return local opt-in and redemption state separately so the Codex quota cache cannot hide a setting change.
    let attach = |mut value: Value| {
        value["reset_automation"] = crate::codex_reset::state(&web.home);
        Json(value).into_response()
    };
    let mut cache = PLAN_LIMITS.lock().await;
    if let Some((stamp, value)) = cache.as_ref() {
        if query.fresh != Some(true) && stamp.elapsed() < Duration::from_secs(60) {
            return attach(value.clone());
        }
    }
    let mut value = crate::limits::read().await;
    value["checked"] = json!(session::now());
    *cache = Some((Instant::now(), value.clone()));
    attach(value)
}

#[derive(Deserialize)]
pub(super) struct ResetAutomation {
    enabled: bool,
    confirmed: Option<bool>,
}

pub(super) async fn set_reset_automation(
    State(web): State<Web>,
    headers: HeaderMap,
    Json(input): Json<ResetAutomation>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    if input.enabled && input.confirmed != Some(true) {
        return error(
            StatusCode::BAD_REQUEST,
            "confirm automatic redemption of Codex reset credits",
        );
    }
    result(
        async {
            crate::codex_reset::set_enabled(&web.home, input.enabled).await?;
            Ok(crate::codex_reset::state(&web.home))
        }
        .await,
    )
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
            let cfg = session::read_config(&web.home, &selected)?;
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
    session: Option<String>,
    #[serde(default)]
    live: bool,
}

fn session_selection(web: &Web, id: &str) -> anyhow::Result<config::Config> {
    let info = find(web, id)?;
    let job = web.job.lock().unwrap();
    if let Some(next) = job
        .active
        .get(id)
        .and_then(|running| running.pending.as_ref())
    {
        return Ok(next.config.clone());
    }
    session::read_config(&web.home, &info)
}

pub(super) async fn models(
    Workspace(web): Workspace,
    headers: HeaderMap,
    Query(query): Query<ModelQuery>,
) -> Response {
    if !authorized(&web, &headers) {
        return error(StatusCode::FORBIDDEN, "invalid service token");
    }
    let config = if let Some(id) = query.connection.filter(|id| !id.is_empty()) {
        freehand_rs::connections::pick(&web.home, &id, web.cfg.trusted)
    } else if let Some(id) = query.session.filter(|id| !id.is_empty()) {
        session_selection(&web, &id)
    } else {
        Ok(selected_config(&web))
    };
    let config = match config {
        Ok(config) => config,
        Err(problem) => return result(Err(problem)),
    };
    let response = if query.live {
        freehand_rs::models::discover(&web.home, &web.http, &web.store, &config)
            .await
            .map(|models| (models, false))
    } else {
        freehand_rs::models::offered(&web.home, &web.http, &web.store, &config).await
    };
    match response {
        Ok((models, saved)) => {
            let identity = freehand_rs::connections::identity(&config);
            let scope = format!("{:x}", Sha256::digest(identity.to_string().as_bytes()));
            let efforts = freehand_rs::models::effort_map(&web.home, &config, &models);
            Json(json!({"models":models,"saved":saved,"current":config.model,"models_scope":scope,"efforts":efforts}))
                .into_response()
        }
        Err(problem) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"code":format!("discovery_{}", problem.code),"error":problem.to_string()})),
        )
            .into_response(),
    }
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
                let cfg = freehand_rs::connections::pick(&web.home, &id, web.cfg.trusted)?;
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
        if let Some(server) = input.server {
            let tools = crate::mcp_cli::server_tools(&web.home, web.http.clone(), &server).await?;
            return Ok(json!({"tools":tools}));
        }
        let servers = freehand_rs::mcp::servers(&web.home)?;
        let names: Vec<_> = servers.into_iter().map(|(name, spec)| json!({"name":name,"kind":if spec.url.is_some(){"http"}else{"stdio"}})).collect();
        let trusted = project_commands_allowed(&web);
        let skills: Vec<_> = freehand_rs::commands::skills(&web.home, &web.cwd, trusted).iter()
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
    script: Option<usize>,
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
            let script = input
                .script
                .map(|index| -> anyhow::Result<_> {
                    let script = project_scripts(&web)?
                        .into_iter()
                        .nth(index)
                        .context("no matching script")?;
                    anyhow::ensure!(
                        valid_script(&script) && input.text.as_ref() == Some(&script.command),
                        "the saved script changed; reopen the script list"
                    );
                    Ok(script)
                })
                .transpose()?;
            let id = web.terminals.start(&web.cwd, cols, rows)?;
            if let Some(script) = script {
                web.terminals
                    .tell(&id, Control::Send(format!("{}\r", script.command)))?;
            }
            return Ok(json!({"id":id}));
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn move_keeps_links_and_rolls_back_if_project_registration_fails() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let same_device = temp.path().join("dest");
        let other_device = tempfile::tempdir_in("/dev/shm").ok();
        let across = other_device.as_ref().map(|dir| dir.path().join("dest"));
        for dest in std::iter::once(&same_device).chain(across.iter()) {
            fs::create_dir_all(source.join(".git")).unwrap();
            fs::write(source.join(".git/config"), "git metadata").unwrap();
            std::os::unix::fs::symlink("missing", source.join("link")).unwrap();
            assert!(move_workspace(&source, dest, || anyhow::bail!("cannot register")).is_err());
            assert!(source.join(".git/config").is_file());
            assert!(!dest.exists());
            move_workspace(&source, dest, || Ok(())).unwrap();
            assert_eq!(fs::read_dir(&source).unwrap().count(), 0);
            assert_eq!(
                fs::read_to_string(dest.join(".git/config")).unwrap(),
                "git metadata"
            );
            assert_eq!(
                fs::read_link(dest.join("link")).unwrap(),
                Path::new("missing")
            );
        }
    }
}
