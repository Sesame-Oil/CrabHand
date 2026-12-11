use crate::{
    auth::Store,
    config::{self, Config, Provider},
    session::{self, now},
    usage,
};
use anyhow::{Context, Result, ensure};
use reqwest::{Client, Url};
use serde_json::{Map, Value, json};
use std::{fs, path::Path, sync::LazyLock, time::Duration};

const DEFAULT_CATALOG: &str = "https://models.dev/api.json";
static BUNDLED: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../src/freehand/model-metadata.json"))
        .expect("bundled model data is valid")
});

fn cached(home: &Path) -> Value {
    fs::read(home.join("models.json"))
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

pub fn context_window(home: &Path, model: &str) -> Option<usize> {
    let cache = cached(home);
    let base = usage::base_model(model);
    [
        &cache["models"][model],
        &cache["models"][&base],
        &BUNDLED["models"][model],
        &BUNDLED["models"][&base],
    ]
    .into_iter()
    .find_map(|row| window(&row["context_window"]))
    .or_else(|| (base.starts_with("gpt-6.") || base.starts_with("gpt-5.6")).then_some(1_050_000))
}

pub fn choices(home: &Path, cfg: &Config) -> Vec<String> {
    let host = Url::parse(&cfg.api_base)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned));
    let mut names = std::collections::BTreeSet::new();
    if let Some(host) = host {
        if let Some(models) = BUNDLED["efforts"][host].as_object() {
            names.extend(models.keys().cloned());
        }
    }
    if let Ok(profiles) = crate::connections::list(home) {
        for profile in profiles["connections"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|profile| profile["config"]["api_base"].as_str() == Some(&cfg.api_base))
        {
            names.extend(
                profile["models"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned),
            );
        }
    }
    names.remove(&cfg.model);
    std::iter::once(cfg.model.clone()).chain(names).collect()
}

fn window(value: &Value) -> Option<usize> {
    value
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .filter(|&value| value > 0 && value <= 100_000_000)
}

fn save(home: &Path, updates: &Map<String, Value>, synced: bool) -> Result<()> {
    session::private_dir(home)?;
    let lock = session::private_file(&home.join("config.lock"), false)?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let mut cache = cached(home);
    let known = &mut cache["models"];
    if !known.is_object() {
        *known = json!({});
    }
    for (slug, entry) in updates {
        if !known[slug].is_object() {
            known[slug] = json!({});
        }
        if let (Some(target), Some(entry)) = (known[slug].as_object_mut(), entry.as_object()) {
            target.extend(entry.clone());
        }
    }
    cache["fetched"] = json!(now());
    if synced {
        cache["catalog_synced"] = json!(now());
    }
    session::write_json(&home.join("models.json"), &cache)
}

pub async fn discover(
    home: &Path,
    http: &Client,
    store: &Store,
    cfg: &Config,
) -> Result<Vec<Value>> {
    let credential = store.credential(cfg, false).await?;
    let base = cfg.api_base.trim_end_matches('/');
    let suffix = if cfg.provider == Provider::Anthropic && !base.ends_with("/v1") {
        "/v1/models"
    } else {
        "/models"
    };
    let mut request = http
        .get(format!("{base}{suffix}"))
        .timeout(Duration::from_secs(15));
    if cfg.provider == Provider::Anthropic {
        request = request.header("anthropic-version", "2023-06-01");
        if let Some(key) = credential.token {
            request = request.header("x-api-key", key);
        }
    } else if let Some(key) = credential.token {
        request = request.bearer_auth(key);
    }
    let data: Value = request.send().await?.error_for_status()?.json().await?;
    let mut models = Vec::new();
    let mut updates = Map::new();
    let source = data["models"]
        .as_array()
        .or_else(|| data["data"].as_array())
        .context("provider did not return a model list")?;
    for row in source {
        let Some(slug) = row["slug"]
            .as_str()
            .or_else(|| row["id"].as_str())
            .filter(|slug| !slug.is_empty())
        else {
            continue;
        };
        let mut entry = json!({"display_name":row["display_name"].as_str().or_else(|| row["name"].as_str()).unwrap_or(slug)});
        if let Some(size) = [
            "context_window",
            "context_length",
            "max_model_len",
            "input_token_limit",
            "max_input_tokens",
        ]
        .iter()
        .find_map(|key| window(&row[key]))
        .or_else(|| window(&row["top_provider"]["context_length"]))
        {
            entry["context_window"] = json!(size);
        }
        for key in ["input_modalities", "visibility"] {
            if let Some(value) = row.get(key).filter(|v| !v.is_null()) {
                entry[key] = value.clone();
            }
        }
        updates.insert(slug.into(), entry.clone());
        if row["visibility"]
            .as_str()
            .is_none_or(|visibility| visibility == "list")
        {
            entry["slug"] = json!(slug);
            models.push(entry);
        }
    }
    if !updates.is_empty() {
        save(home, &updates, false)?;
    }
    Ok(models)
}

pub async fn sync(home: &Path, http: &Client, override_url: Option<&str>) -> Result<usize> {
    let settings = config::document(home)?;
    let target = override_url.or_else(|| match settings.get("model_catalog_url") {
        None => Some(DEFAULT_CATALOG),
        Some(value) => value.as_str(),
    });
    let Some(target) = target.filter(|url| !url.trim().is_empty()) else {
        return Ok(0);
    };
    let target = Url::parse(target).context("invalid catalog URL")?;
    ensure!(
        matches!(target.scheme(), "http" | "https")
            && target.username().is_empty()
            && target.password().is_none(),
        "catalog URL must use HTTP(S) and omit credentials"
    );
    let data: Value = http
        .get(target)
        .timeout(Duration::from_secs(15))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let mut updates = Map::new();
    for provider in data.as_object().into_iter().flat_map(|rows| rows.values()) {
        for (slug, row) in provider["models"].as_object().into_iter().flatten() {
            let fields = catalog_entry(row);
            if fields.is_empty() || slug.is_empty() {
                continue;
            }
            merge_catalog(
                updates.entry(slug.clone()).or_insert_with(|| json!({})),
                &fields,
            );
        }
    }
    let mut aliases = Map::new();
    for (slug, entry) in &updates {
        let Some((_, alias)) = slug.rsplit_once('/') else {
            continue;
        };
        if !alias.is_empty() && !updates.contains_key(alias) {
            if let Some(fields) = entry.as_object() {
                merge_catalog(aliases.entry(alias).or_insert_with(|| json!({})), fields);
            }
        }
    }
    updates.extend(aliases);
    if !updates.is_empty() {
        save(home, &updates, true)?;
    }
    Ok(updates.len())
}

fn catalog_entry(row: &Value) -> Map<String, Value> {
    let mut fields = Map::new();
    for (target, source) in [
        ("context_window", "context"),
        ("max_output_tokens", "output"),
    ] {
        if let Some(size) = window(&row["limit"][source]) {
            fields.insert(target.into(), json!(size));
        }
    }
    if let Some(name) = row["name"].as_str().filter(|s| !s.is_empty()) {
        fields.insert("display_name".into(), json!(name));
    }
    if let Some(inputs) = row["modalities"]["input"].as_array() {
        let mut values: Vec<_> = inputs
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
            .collect();
        values.sort_unstable();
        values.dedup();
        if !values.is_empty() {
            fields.insert("input_modalities".into(), json!(values));
        }
    }
    if let Some(reasoning) = row["reasoning"].as_bool() {
        fields.insert("reasoning".into(), json!(reasoning));
    }
    let cost = &row["cost"];
    if let (Some(input), Some(output)) = (cost["input"].as_f64(), cost["output"].as_f64()) {
        fields.insert(
            "pricing".into(),
            json!({
                "input":input/1e6,"output":output/1e6,
                "cached_input":cost["cache_read"].as_f64().unwrap_or_default()/1e6,
                "cache_write":cost["cache_write"].as_f64().unwrap_or(input)/1e6,
            }),
        );
    }
    fields
}

fn merge_catalog(target: &mut Value, entry: &Map<String, Value>) {
    for (key, value) in entry {
        target[key] = match (key.as_str(), target.get(key)) {
            ("context_window" | "max_output_tokens", Some(existing)) => {
                json!(
                    existing
                        .as_u64()
                        .unwrap_or(u64::MAX)
                        .min(value.as_u64().unwrap_or(u64::MAX))
                )
            }
            ("reasoning", Some(existing)) => {
                json!(existing == &Value::Bool(true) && value == &Value::Bool(true))
            }
            ("input_modalities", Some(Value::Array(existing))) => {
                let intersection: Vec<_> = existing
                    .iter()
                    .filter(|v| value.as_array().is_some_and(|row| row.contains(v)))
                    .collect();
                json!(intersection)
            }
            _ => value.clone(),
        };
    }
}
