//! Named provider profiles and saved model lists. Retain compatibility with flat settings
//! while keeping model choices tied to the connection that actually supplied them.

use crate::config::{self, Auth, Config, Settings};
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
    "image_max_bytes",
    "model_options",
    "accounts",
    "service_tier",
    "request_max_retries",
    "stream_max_retries",
    "unbounded_connection_retries",
    "stream_idle_timeout_ms",
    "retry_budget_s",
    "bash_timeout_s",
    "compaction",
    "shell_environment_policy",
];

#[derive(Deserialize)]
pub struct Change {
    pub operation: String,
    pub id: Option<String>,
    pub name: Option<String>,
    pub config: Option<Map<String, Value>>,
    pub models: Option<Value>,
    #[serde(default)]
    pub default: bool,
}

fn flat(settings: &Map<String, Value>) -> Map<String, Value> {
    KEYS.iter()
        .filter_map(|key| Some(((*key).to_owned(), settings.get(*key)?.clone())))
        .collect()
}

pub(crate) fn active_id(document: &Map<String, Value>) -> &str {
    document
        .get("active_connection")
        .and_then(Value::as_str)
        .filter(|id| {
            document
                .get("connections")
                .and_then(|profiles| profiles.get(*id))
                .is_some_and(Value::is_object)
        })
        .unwrap_or("current")
}

fn profiles(document: &Map<String, Value>) -> (String, Map<String, Value>) {
    let mut profiles = document
        .get("connections")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let id = active_id(document);
    let profile = profiles
        .entry(id)
        .or_insert_with(|| json!({"name":"Current connection"}));
    if !profile.is_object() {
        *profile = json!({"name":"Current connection"});
    }
    profile["config"] = json!(flat(document));
    (id.to_owned(), profiles)
}

fn stored_models(profile: &Value) -> Option<Vec<&str>> {
    let models = profile["models"]
        .as_array()
        .filter(|rows| !rows.is_empty())?;
    models
        .iter()
        .map(|name| name.as_str().filter(|name| !name.trim().is_empty()))
        .collect()
}

fn clean_models(value: Option<Value>) -> Result<Vec<String>> {
    let Some(Value::Array(rows)) = value else {
        anyhow::bail!("models is a list of model IDs.");
    };
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for row in &rows {
        let name = row
            .as_str()
            .context("models is a list of model IDs.")?
            .trim();
        if name.is_empty() || !seen.insert(name) {
            continue;
        }
        let count = name.chars().count();
        ensure!(
            count <= 1000,
            "Each model ID is 1-1000 characters (got {count})."
        );
        ensure!(
            !name.bytes().any(|byte| byte < 32 || byte == 127),
            "Each model ID must be a single line without control characters."
        );
        models.push(name.to_owned());
    }
    let count = models.len();
    ensure!(
        count <= 1000,
        "models is a list of up to 1000 model IDs (got {count})."
    );
    // Python's settings serializer escapes non-ASCII characters and separates list entries with a space.
    let size = 2
        + 2 * count.saturating_sub(1)
        + models
            .iter()
            .map(|name| {
                2 + name
                    .chars()
                    .map(|ch| match ch {
                        '"' | '\\' => 2,
                        ch if ch.is_ascii() => 1,
                        ch if ch.len_utf16() == 1 => 6,
                        _ => 12,
                    })
                    .sum::<usize>()
            })
            .sum::<usize>();
    ensure!(
        size <= 100_000,
        "models is a list whose JSON is up to 100000 characters (got {size})."
    );
    Ok(models)
}

pub fn list(home: &Path) -> Result<Value> {
    let (active, profiles) = profiles(&config::document(home)?);
    let entries: Vec<_> = profiles
        .into_iter()
        .map(|(id, value)| {
            json!({
                "id":id,"name":value["name"],"config":value["config"],"models":stored_models(&value)
            })
        })
        .collect();
    Ok(json!({"active":active,"connections":entries}))
}

#[derive(Debug)]
pub struct UnknownConnection;

impl std::fmt::Display for UnknownConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unknown connection profile")
    }
}

impl std::error::Error for UnknownConnection {}

fn profile_config(profile: &Value, id: &str, trusted: bool) -> Result<Config> {
    let mut settings: Settings = serde_json::from_value(profile["config"].clone())?;
    settings.connection_id = Some(id.to_owned());
    Config::new(settings, Settings::default(), trusted)
}

pub fn pick(home: &Path, id: &str, trusted: bool) -> Result<Config> {
    let (_, profiles) = profiles(&config::document(home)?);
    profile_config(profiles.get(id).ok_or(UnknownConnection)?, id, trusted)
}

pub fn identity(config: &Config) -> Value {
    if let Some(gateway) = &config.connection_gateway {
        return json!([config.connection_id, gateway]);
    }
    let auth = if config.auth == Auth::Auto && !config.allows_plan_auth() {
        Auth::ApiKey
    } else {
        config.auth
    };
    json!([
        config.connection_id,
        config.provider,
        config.api_base.trim_end_matches('/'),
        config.api_key_env,
        auth
    ])
}

// A connection's saved choices must not be reused when the session is routed to a different account or endpoint.
fn matching_profile(home: &Path, cfg: &Config) -> Option<Value> {
    let id = cfg.connection_id.as_deref()?;
    let (_, mut profiles) = profiles(&config::document(home).ok()?);
    let profile = profiles.remove(id)?;
    let current = profile_config(&profile, id, cfg.trusted).ok()?;
    (identity(cfg) == identity(&current)).then_some(profile)
}

pub fn label(home: &Path, cfg: &Config) -> Option<String> {
    let profile = matching_profile(home, cfg)?;
    Some(
        profile["name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(cfg.connection_id.as_deref()?)
            .to_owned(),
    )
}

pub fn saved_models(home: &Path, cfg: &Config) -> Option<Vec<String>> {
    Some(
        stored_models(&matching_profile(home, cfg)?)?
            .into_iter()
            .map(str::to_owned)
            .collect(),
    )
}

// Check under the settings lock: a resumed session may predate a profile or endpoint change.
pub(crate) fn remember_choice(home: &Path, cfg: &Config, model: bool, effort: bool) -> Result<()> {
    config::edit_document_if(home, |document| {
        let (active, profiles) = profiles(document);
        let current = profile_config(&profiles[&active], &active, cfg.trusted)?;
        if identity(cfg) != identity(&current) {
            return Ok(false);
        }
        if model {
            document.insert("model".into(), json!(cfg.model));
        }
        if effort {
            document.insert("reasoning_effort".into(), json!(cfg.reasoning_effort));
        }
        Ok(true)
    })
}

pub(crate) fn sync_active(data: &mut Map<String, Value>) {
    let id = active_id(data).to_owned();
    let config = flat(data);
    if let Some(profile) = data
        .get_mut("connections")
        .and_then(|rows| rows.get_mut(&id))
        .and_then(Value::as_object_mut)
    {
        profile.insert("config".into(), Value::Object(config));
    }
}

pub fn change(home: &Path, input: Change) -> Result<String> {
    if input.operation == "models" {
        ensure!(input.id.is_some(), "Choose a connection.");
    }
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
                    serde_json::to_vec(&cfg)?.len() <= 100_000,
                    "connection settings are too large"
                );
                ensure!(
                    cfg.get("provider").and_then(Value::as_str) != Some("anthropic")
                        || cfg.get("auth").and_then(Value::as_str) != Some("none"),
                    "Anthropic Messages requires an API key"
                );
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
                    && (id != "current" || cfg.contains_key("api_base"))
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
                let mut profile = json!({"name":name,"config":cfg});
                if let Some(previous) = entries.get(&id).and_then(stored_models) {
                    profile["models"] = json!(previous);
                }
                entries.insert(id.clone(), profile);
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
                let profile = entries.get_mut(&id).ok_or(UnknownConnection)?;
                let models = clean_models(input.models)?;
                if models.is_empty() {
                    profile
                        .as_object_mut()
                        .context("invalid connection profile")?
                        .remove("models");
                } else {
                    profile["models"] = json!(models);
                }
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
