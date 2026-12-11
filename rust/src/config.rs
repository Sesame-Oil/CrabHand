//! Settings and their resolution into a session configuration. Resolve overrides and trust at
//! the boundary so a running turn can use one configuration consistently.

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::{env, fs, path::PathBuf};

pub const OPENAI_BASE: &str = "https://api.openai.com/v1";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Provider {
    #[default]
    OpenaiResponses,
    OpenaiChat,
    Anthropic,
    Copilot,
}

impl Provider {
    pub fn transcript(self) -> Self {
        if self == Self::Copilot {
            Self::OpenaiChat
        } else {
            self
        }
    }

    pub fn defaults(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::OpenaiResponses => (OPENAI_BASE, "gpt-6.1-sol", "OPENAI_API_KEY"),
            Self::OpenaiChat => (OPENAI_BASE, "gpt-6.2-sol", "OPENAI_API_KEY"),
            Self::Copilot => (crate::copilot::BASE, "auto", "COPILOT_GITHUB_TOKEN"),
            Self::Anthropic => (
                "https://api.anthropic.com/v1",
                "claude-opus-5-5",
                "ANTHROPIC_API_KEY",
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    #[default]
    Auto,
    Chatgpt,
    ApiKey,
    Google,
    None,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(untagged)]
pub enum SteeringSetting {
    Set(bool),
    Mode(SteeringMode),
    #[default]
    Unset,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SteeringMode {
    Auto,
    On,
    Off,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub provider: Option<Provider>,
    pub model: Option<String>,
    pub api_base: Option<String>,
    pub api_key_env: Option<String>,
    pub auth: Option<Auth>,
    pub reasoning_effort: Option<String>,
    pub auto_resume_usage_limit: Option<bool>,
    pub stream: Option<bool>,
    pub snapshots: Option<bool>,
    pub mid_turn_steering: Option<SteeringSetting>,
    pub retry_budget_s: Option<f64>,
    pub bash_timeout_s: Option<u64>,
    pub max_turns: Option<usize>,
    pub max_output_tokens: Option<u64>,
    pub context_window: Option<usize>,
    #[serde(flatten)]
    pub request: RequestSettings,
    #[serde(flatten)]
    pub retry: RetrySettings,
    #[serde(flatten)]
    pub runtime: RuntimeSettings,
    pub gateway: Option<Gateway>,
    #[serde(skip)]
    pub connection_id: Option<String>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Gateway {
    pub api_base: String,
    pub anthropic_api_base: Option<String>,
    pub api_key_env: Option<String>,
    pub accounts: std::collections::BTreeMap<String, String>,
}

impl Gateway {
    fn route(&self, model: &str) -> (Provider, &str) {
        let base = self.api_base.trim_end_matches('/');
        if model.contains("claude-") {
            (
                Provider::Anthropic,
                self.anthropic_api_base
                    .as_deref()
                    .unwrap_or_else(|| base.strip_suffix("/v1").unwrap_or(base)),
            )
        } else if model.contains("gemini-") {
            (Provider::OpenaiChat, base)
        } else {
            (Provider::OpenaiResponses, base)
        }
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct RequestSettings {
    pub service_tier: Option<String>,
    pub reasoning_summary: Option<String>,
    pub parallel_tool_calls: Option<bool>,
    pub prompt_cache_key: Option<bool>,
    pub keep_reasoning_items: Option<bool>,
    pub send_reasoning: Option<serde_json::Value>,
    #[serde(deserialize_with = "null_default")]
    pub request_extra: serde_json::Map<String, serde_json::Value>,
    #[serde(deserialize_with = "null_default")]
    pub accounts: std::collections::BTreeMap<String, String>,
}

fn null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct RetrySettings {
    pub request_max_retries: Option<u32>,
    pub stream_max_retries: Option<u32>,
    pub stream_idle_timeout_ms: Option<u64>,
    pub unbounded_connection_retries: Option<bool>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct RuntimeSettings {
    pub progress_updates: Option<bool>,
    pub status_line: Option<bool>,
    pub max_cost_usd: Option<f64>,
    pub pricing_per_token: Option<serde_json::Value>,
    pub compaction: Option<crate::context::Compaction>,
    pub shell_environment_policy: Option<crate::tool::Environment>,
    pub tool_output_max_chars: Option<usize>,
    pub image_max_bytes: Option<usize>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    pub provider: Provider,
    pub model: String,
    pub api_base: String,
    pub api_key_env: String,
    pub auth: Auth,
    pub reasoning_effort: Option<String>,
    pub auto_resume_usage_limit: bool,
    pub stream: bool,
    #[serde(default)]
    pub snapshots: bool,
    #[serde(default)]
    pub mid_turn_steering: SteeringSetting,
    pub retry_budget_s: Option<f64>,
    pub bash_timeout_s: u64,
    pub max_turns: usize,
    pub max_output_tokens: Option<u64>,
    #[serde(default)]
    pub context_window: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_gateway: Option<Gateway>,
    pub trusted: bool,
    #[serde(flatten)]
    pub request: RequestSettings,
    #[serde(flatten)]
    pub retry: RetrySettings,
    #[serde(flatten)]
    pub runtime: RuntimeSettings,
}

impl Config {
    pub fn interactive(mut self, defaults: bool) -> Self {
        if defaults {
            self.runtime.progress_updates.get_or_insert(true);
            self.request
                .reasoning_summary
                .get_or_insert_with(|| "auto".into());
        }
        self
    }

    pub fn new(mut settings: Settings, overrides: Settings, trusted: bool) -> Result<Self> {
        if overrides.provider.is_some() && overrides.provider != settings.provider {
            settings.api_base = None;
            settings.api_key_env = None;
            settings.model = None;
            settings.auth = None;
            settings.request = RequestSettings::default();
            settings.context_window = None;
        }
        let gateway = settings
            .gateway
            .as_ref()
            .filter(|gateway| overrides.provider.is_none() && !gateway.api_base.is_empty());
        let connection_gateway = gateway
            .filter(|_| {
                overrides.api_base.is_none()
                    && overrides.api_key_env.is_none()
                    && overrides.auth.is_none()
            })
            .cloned();
        if let Some(gateway) = gateway {
            let model = overrides
                .model
                .as_ref()
                .or(settings.model.as_ref())
                .map(String::as_str)
                .unwrap_or("gpt-6.1-sol");
            let (provider, base) = gateway.route(model);
            settings.provider = Some(provider);
            settings.api_base = Some(base.into());
            settings.api_key_env = gateway.api_key_env.clone().filter(|name| !name.is_empty());
            settings.auth = Some(Auth::ApiKey);
            settings.request.accounts.clone_from(&gateway.accounts);
        }
        let provider = overrides.provider.or(settings.provider).unwrap_or_default();
        let (base, model, key) = provider.defaults();
        let config = Self {
            provider,
            model: overrides
                .model
                .or(settings.model)
                .unwrap_or_else(|| model.into()),
            api_base: overrides
                .api_base
                .or(settings.api_base)
                .unwrap_or_else(|| base.into()),
            api_key_env: overrides
                .api_key_env
                .or(settings.api_key_env)
                .unwrap_or_else(|| key.into()),
            auth: overrides.auth.or(settings.auth).unwrap_or_default(),
            reasoning_effort: overrides
                .reasoning_effort
                .or(settings.reasoning_effort)
                .or_else(|| Some("high".into())),
            auto_resume_usage_limit: overrides
                .auto_resume_usage_limit
                .or(settings.auto_resume_usage_limit)
                .unwrap_or(true),
            stream: overrides.stream.or(settings.stream).unwrap_or(true),
            snapshots: overrides.snapshots.or(settings.snapshots).unwrap_or(true),
            mid_turn_steering: overrides
                .mid_turn_steering
                .or(settings.mid_turn_steering)
                .unwrap_or_default(),
            retry_budget_s: settings.retry_budget_s,
            bash_timeout_s: settings.bash_timeout_s.unwrap_or(120).max(1),
            max_turns: settings.max_turns.unwrap_or(1000).max(1),
            max_output_tokens: settings.max_output_tokens,
            context_window: settings.context_window,
            connection_id: settings.connection_id,
            connection_gateway,
            trusted,
            request: settings.request,
            retry: settings.retry,
            runtime: settings.runtime,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        let url = reqwest::Url::parse(&self.api_base).context("invalid API base URL")?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.host().is_none()
        {
            bail!("API base must be an HTTP(S) URL without credentials, query, or fragment");
        }
        if self.provider == Provider::Copilot
            && (self.auth != Auth::Auto
                || self.api_base.trim_end_matches('/') != crate::copilot::BASE
                || self.api_key_env != "COPILOT_GITHUB_TOKEN"
                || self.max_output_tokens.is_some())
        {
            bail!(
                "Copilot requires the official SDK without custom endpoints, authentication or output limits"
            );
        }
        if self.auth == Auth::Google {
            crate::vertex::validate(&url, self.provider, &self.model)?;
        }
        if self.auth == Auth::Chatgpt && !self.allows_plan_auth() {
            bail!("ChatGPT sign-in may only be used with the official OpenAI Responses API");
        }
        if self
            .retry_budget_s
            .is_some_and(|x| !x.is_finite() || x < 0.0)
        {
            bail!("retry_budget_s must be non-negative and finite");
        }
        if self
            .runtime
            .max_cost_usd
            .is_some_and(|x| !x.is_finite() || x < 0.0)
        {
            bail!("max_cost_usd must be non-negative and finite");
        }
        Ok(())
    }

    pub fn with_overrides(&self, overrides: Settings) -> Result<Self> {
        let model_changed = overrides
            .model
            .as_ref()
            .is_some_and(|model| model != &self.model);
        let mut settings: Settings = serde_json::from_value(serde_json::to_value(self)?)?;
        settings.connection_id.clone_from(&self.connection_id);
        if model_changed {
            settings.context_window = None;
        }
        Self::new(settings, overrides, self.trusted)
    }

    pub fn set_model(&mut self, model: String) {
        if let Some(gateway) = &self.connection_gateway {
            let (provider, base) = gateway.route(&model);
            self.provider = provider;
            self.api_base = base.to_owned();
            self.api_key_env = gateway
                .api_key_env
                .as_deref()
                .filter(|key| !key.is_empty())
                .unwrap_or_else(|| provider.defaults().2)
                .to_owned();
        }
        self.model = model;
    }

    pub fn can_steer(&self) -> bool {
        if self.provider != Provider::OpenaiResponses || !self.stream {
            return false;
        }
        match self.mid_turn_steering {
            SteeringSetting::Set(v) => v,
            SteeringSetting::Mode(SteeringMode::On) => true,
            SteeringSetting::Mode(SteeringMode::Off) => false,
            SteeringSetting::Mode(SteeringMode::Auto) | SteeringSetting::Unset => {
                let model = self
                    .model
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let major = model
                    .strip_prefix("gpt-")
                    .and_then(|s| s.split(['-', '.']).next());
                self.allows_plan_auth()
                    && major
                        .and_then(|s| s.parse::<u32>().ok())
                        .is_some_and(|n| n >= 6)
            }
        }
    }

    pub fn allows_plan_auth(&self) -> bool {
        self.provider == Provider::OpenaiResponses
            && self.api_base.trim_end_matches('/') == OPENAI_BASE
    }

    pub fn stream_idle_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(
            self.retry.stream_idle_timeout_ms.unwrap_or(300_000).max(1),
        )
    }
}

pub fn home() -> Result<PathBuf> {
    if let Some(path) = env::var_os("FREEHAND_HOME").filter(|x| !x.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(|home| PathBuf::from(home).join(".freehand"))
        .context("set FREEHAND_HOME or HOME first")
}

pub fn settings(home: &std::path::Path) -> Result<Settings> {
    let document = document(home)?;
    let connection_id = crate::connections::active_id(&document).to_owned();
    let mut settings: Settings = serde_json::from_value(serde_json::Value::Object(document))
        .with_context(|| format!("read {}", home.join("config.json").display()))?;
    settings.connection_id = Some(connection_id);
    Ok(settings)
}

pub fn project_trusted(home: &std::path::Path, cwd: &std::path::Path) -> Result<bool> {
    Ok(project_trust(home, cwd)? == Some(true))
}

pub fn project_trust(home: &std::path::Path, cwd: &std::path::Path) -> Result<Option<bool>> {
    let project = crate::commands::git_root(cwd).unwrap_or_else(|| cwd.to_owned());
    Ok(document(home)?
        .get("projects")
        .and_then(|projects| projects.get(project.to_string_lossy().as_ref()))
        .and_then(|value| match value.as_str() {
            Some("trusted") => Some(true),
            Some("untrusted") => Some(false),
            _ => None,
        }))
}

pub fn set_project_trust(
    home: &std::path::Path,
    cwd: &std::path::Path,
    decision: bool,
) -> Result<()> {
    let project = crate::commands::git_root(cwd).unwrap_or_else(|| cwd.to_owned());
    edit_document(home, |data| {
        let projects = data
            .entry("projects")
            .or_insert_with(|| serde_json::json!({}));
        let projects = projects
            .as_object_mut()
            .context("projects setting must be an object")?;
        projects.insert(
            project.to_string_lossy().into_owned(),
            serde_json::json!(if decision { "trusted" } else { "untrusted" }),
        );
        Ok(())
    })
}

pub fn document(home: &std::path::Path) -> Result<serde_json::Map<String, serde_json::Value>> {
    let path = home.join("config.json");
    match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("read {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

// Lock the full read-modify-write so a concurrent command does not silently drop unrelated settings.
pub fn edit_document(
    home: &std::path::Path,
    edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<()>,
) -> Result<()> {
    use crate::session::{private_dir, private_file, write_json};
    private_dir(home)?;
    let lock = private_file(&home.join("config.lock"), false)?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let mut data = document(home)?;
    edit(&mut data)?;
    write_json(&home.join("config.json"), &data)
}
