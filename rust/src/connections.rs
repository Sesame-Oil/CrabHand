use crate::config::{self, Config, Settings};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{collections::BTreeSet, path::Path};

const KEYS: &[&str] = &[
    "provider",
    "gateway",
    "reasoning_effort",
    "model",
    "api_base",
    "auth",
    "api_key_env",
    "request_extra",
    "context_window",
    "max_output_tokens",
    "accounts",
    "service_tier",
    "request_max_retries",
    "stream_max_retries",
    "unbounded_connection_retries",
    "stream_idle_timeout_ms",
    "retry_budget_s",
    "shell_environment_policy",
];

#[derive(Deserialize)]
pub struct Change {
    pub operation: String,
    pub id: Option<String>,
    pub name: Option<String>,
    pub config: Option<Map<String, Value>>,
    pub models: Option<Vec<String>>,
    #[serde(default)]
    pub default: bool,
}

fn flat(settings: &Map<String, Value>) -> Map<String, Value> {
    KEYS.iter()
        .filter_map(|key| Some(((*key).to_owned(), settings.get(*key)?.clone())))
        .collect()
}

fn profiles(document: &Map<String, Value>) -> (String, Map<String, Value>) {
    let mut profiles = document
        .get("connections")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let id = document
        .get("active_connection")
        .and_then(Value::as_str)
        .filter(|id| profiles.get(*id).is_some_and(Value::is_object))
        .unwrap_or("current");
    let profile = profiles
        .entry(id)
        .or_insert_with(|| json!({"name":"Current connection"}));
    if !profile.is_object() {
        *profile = json!({"name":"Current connection"});
    }
    profile["config"] = json!(flat(document));
    (id.to_owned(), profiles)
}

pub fn list(home: &Path) -> Result<Value> {
    let (active, profiles) = profiles(&config::document(home)?);
    let entries: Vec<_> = profiles
        .into_iter()
        .map(|(id, value)| {
            json!({
                "id":id,"name":value["name"],"config":value["config"],"models":value["models"]
            })
        })
        .collect();
    Ok(json!({"active":active,"connections":entries}))
}

pub fn pick(home: &Path, id: &str, trusted: bool) -> Result<(Config, Option<Vec<String>>)> {
    let (_, profiles) = profiles(&config::document(home)?);
    let profile = profiles.get(id).context("unknown connection profile")?;
    let settings: Settings = serde_json::from_value(profile["config"].clone())?;
    let cfg = Config::new(settings, Settings::default(), trusted)?;
    let saved = profile["models"].as_array().map(|models| {
        models
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    });
    Ok((cfg, saved))
}

pub fn change(home: &Path, input: Change) -> Result<String> {
    if let Some(id) = &input.id {
        ensure!(
            !id.is_empty()
                && id.len() <= 80
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
            "invalid connection ID"
        );
    }
    let mut result = String::new();
    config::edit_document(home, |document| {
        let (mut active, mut entries) = profiles(document);
        let id = input
            .id
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        match input.operation.as_str() {
            "save" => {
                ensure!(
                    entries.len() < 100 || entries.contains_key(&id),
                    "at most 100 connections are supported"
                );
                let name = input
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty() && name.chars().count() <= 80)
                    .context("enter a connection name")?;
                let mut cfg = input.config.context("enter connection settings")?;
                ensure!(
                    cfg.keys().all(|key| KEYS.contains(&key.as_str())),
                    "unknown connection setting"
                );
                cfg.retain(|_, value| !value.is_null());
                if !cfg.contains_key("api_key_env")
                    && !cfg.contains_key("gateway")
                    && !matches!(
                        cfg.get("auth").and_then(Value::as_str),
                        Some("google" | "chatgpt" | "none")
                    )
                    && cfg.get("provider").and_then(Value::as_str) != Some("copilot")
                    && id != "current"
                {
                    cfg.insert(
                        "api_key_env".into(),
                        json!(format!(
                            "FREEHAND_CONNECTION_{}_API_KEY",
                            id.replace('-', "_").to_uppercase()
                        )),
                    );
                }
                let settings: Settings = serde_json::from_value(json!(cfg))?;
                Config::new(settings, Settings::default(), false)?;
                let previous = entries.get(&id).and_then(|row| row.get("models").cloned());
                entries.insert(
                    id.clone(),
                    json!({"name":name,"config":cfg,"models":previous}),
                );
                if input.default {
                    active.clone_from(&id);
                }
            }
            "activate" => {
                ensure!(entries.contains_key(&id), "unknown connection profile");
                active.clone_from(&id);
            }
            "delete" => {
                ensure!(
                    active != id,
                    "choose another default connection before deleting this one"
                );
                ensure!(entries.remove(&id).is_some(), "unknown connection profile");
            }
            "models" => {
                let profile = entries.get_mut(&id).context("unknown connection profile")?;
                let entries = input.models.unwrap_or_default();
                ensure!(
                    entries.len() <= 1_000,
                    "at most 1000 model IDs are supported"
                );
                let mut seen = BTreeSet::new();
                let entries: Vec<_> = entries
                    .iter()
                    .map(|name| name.trim())
                    .filter(|name| !name.is_empty())
                    .filter(|name| seen.insert(*name))
                    .collect();
                ensure!(
                    entries
                        .iter()
                        .all(|name| name.len() <= 256 && !name.chars().any(char::is_control)),
                    "invalid model ID"
                );
                profile["models"] = if entries.is_empty() {
                    Value::Null
                } else {
                    json!(entries)
                };
            }
            _ => anyhow::bail!("unknown connection operation"),
        }
        if let Some(active_settings) = entries
            .get(&active)
            .and_then(|row| row["config"].as_object())
        {
            for key in KEYS {
                document.remove(*key);
            }
            document.extend(active_settings.clone());
        }
        document.insert("connections".into(), Value::Object(entries));
        document.insert("active_connection".into(), json!(active));
        result = id;
        Ok(())
    })?;
    Ok(result)
}
