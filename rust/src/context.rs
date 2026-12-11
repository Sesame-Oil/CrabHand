use crate::{
    config::Provider,
    session::{self, Session},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, fs};
use uuid::Uuid;

fn estimate(value: &[Value]) -> usize {
    serde_json::to_vec(value)
        .unwrap_or_default()
        .len()
        .div_ceil(4)
}

pub fn info(session: &Session) -> Value {
    let items = estimate(&session.items);
    let prompt = session.prompt.len().div_ceil(4);
    json!({"transcript_items":session.items.len(),"estimated_input_tokens":items + prompt,
        "context_window":session.config.context_window,
        "status":session.info.status,"unfinished":session.info.unfinished})
}

fn update<'a>(provider: Provider, item: &'a Value, pending: &mut HashSet<&'a str>) {
    let mut apply = |call: bool, field: &'a Value| {
        if let Some(id) = field.as_str() {
            if call {
                pending.insert(id);
            } else {
                pending.remove(id);
            }
        }
    };
    match provider.transcript() {
        Provider::OpenaiResponses => match item["type"].as_str() {
            Some("function_call") => apply(true, &item["call_id"]),
            Some("function_call_output") => apply(false, &item["call_id"]),
            _ => (),
        },
        Provider::Anthropic => {
            for block in item["content"].as_array().into_iter().flatten() {
                match block["type"].as_str() {
                    Some("tool_use") => apply(true, &block["id"]),
                    Some("tool_result") => apply(false, &block["tool_use_id"]),
                    _ => (),
                }
            }
        }
        _ => {
            for call in item["tool_calls"].as_array().into_iter().flatten() {
                apply(true, &call["id"]);
            }
            if item["role"] == "tool" {
                apply(false, &item["tool_call_id"]);
            }
        }
    }
}

fn start(item: &Value) -> bool {
    item["role"] == "user"
        && !item["content"]
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_result"))
}

#[derive(Serialize, Deserialize)]
struct Archive {
    items: Vec<Value>,
    retained: String,
    status: String,
    unfinished: bool,
}

fn fingerprint(items: &[Value]) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(items)?)))
}

pub fn trim(session: &mut Session, keep: usize) -> Result<Value> {
    ensure!(keep > 0, "keep at least one recent user turn");
    session.reload_items()?;
    let mut boundaries = Vec::new();
    let mut pending = HashSet::new();
    for (index, item) in session.items.iter().enumerate() {
        if pending.is_empty() && start(item) {
            boundaries.push(index);
        }
        update(session.config.provider, item, &mut pending);
    }
    let cut = boundaries
        .len()
        .checked_sub(keep)
        .and_then(|at| boundaries.get(at))
        .copied()
        .unwrap_or(0);
    ensure!(
        cut > 0,
        "there are not enough complete turn boundaries to trim"
    );
    let after = session.items[cut..].to_vec();
    let id = Uuid::new_v4().simple().to_string();
    let folder = session.dir.join("context-archives");
    session::private_dir(&folder)?;
    let archive = Archive {
        items: session.items.clone(),
        retained: fingerprint(&after)?,
        status: session.info.status.clone(),
        unfinished: session.info.unfinished,
    };
    session::write_json(&folder.join(format!("{id}.json")), &archive)?;
    session.items = after;
    session.save()?;
    session.trace(&json!({"type":"context_trim","archive":id,"removed":cut}))?;
    Ok(
        json!({"archive":id,"removed":cut,"estimated_input_tokens":info(session)["estimated_input_tokens"]}),
    )
}

pub fn restore(session: &mut Session, id: &str) -> Result<()> {
    ensure!(
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid context archive ID"
    );
    session.reload_items()?;
    let archive: Archive = serde_json::from_slice(&fs::read(
        session
            .dir
            .join("context-archives")
            .join(format!("{id}.json")),
    )?)
    .context("invalid context archive")?;
    ensure!(
        archive.retained == fingerprint(&session.items)?,
        "session has changed since the trim; restore would delete later messages"
    );
    session.items = archive.items;
    session.info.status = archive.status;
    session.info.unfinished = archive.unfinished;
    session.save()?;
    session.trace(&json!({"type":"context_restore","archive":id}))?;
    Ok(())
}
