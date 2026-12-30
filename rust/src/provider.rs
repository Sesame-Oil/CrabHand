//! Provider request construction and reply normalization. Transport details and model-specific
//! wire formats should not leak into the tool loop or front-end event handlers.

mod chat;
mod transcript;
pub(crate) mod ws;

pub use transcript::convert;

use crate::{
    auth::Credential,
    config::{Auth, Config, Provider},
    session::now,
};
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::StreamExt;
use reqwest::{Client, header::HeaderMap};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fmt, fs, path::PathBuf, time::UNIX_EPOCH};
use tokio::time::{Instant, timeout_at};

const MAX_RESPONSE: usize = 32 * 1024 * 1024;
pub const PLAN_ERROR: &str = "subscription_sharing_usage_limit_exceeded";

#[derive(Debug)]
pub(crate) struct StreamInterrupted;

impl fmt::Display for StreamInterrupted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("model stream ended before completion")
    }
}
impl std::error::Error for StreamInterrupted {}

#[derive(Debug)]
pub(crate) struct Refusal;

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The model declined this request.")
    }
}
impl std::error::Error for Refusal {}

#[derive(Clone, Copy)]
pub(crate) enum Delta<'a> {
    Text(&'a str),
    Reasoning(&'a str),
}

pub(crate) fn responses_delta(value: &Value) -> Option<Delta<'_>> {
    let delta = value["delta"].as_str().filter(|text| !text.is_empty())?;
    match value["type"].as_str()? {
        "response.output_text.delta" => Some(Delta::Text(delta)),
        "response.reasoning_summary_text.delta" => Some(Delta::Reasoning(delta)),
        _ => None,
    }
}

#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub body: Value,
    pub retry_after: Option<f64>,
}

fn context_code(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "context_length_exceeded" | "context_window_exceeded" | "model_context_window_exceeded"
        )
    )
}

impl ApiError {
    pub fn code(&self) -> Option<&str> {
        let error = self.body.get("error").unwrap_or(&self.body);
        error
            .get("code")
            .or_else(|| error.get("type"))
            .and_then(Value::as_str)
            .or_else(|| error.as_str())
    }
    pub fn context_full(&self) -> bool {
        if self.status == 429 || self.plan_limit() {
            return false;
        }
        if context_code(self.code()) {
            return true;
        }
        let error = self.body.get("error").unwrap_or(&self.body);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| error.as_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        (400..500).contains(&self.status)
            && [
                "maximum context length",
                "maximum context window",
                "prompt is too long",
                "prompt too long",
                "prompt token limit exceeded",
                "maximum prompt length",
                "exceeded model token limit",
                "context window exceeded",
                "context length exceeded",
                "exceeded the model's context size",
            ]
            .iter()
            .any(|s| message.contains(s))
    }
    pub fn plan_limit(&self) -> bool {
        matches!(self.code(), Some(PLAN_ERROR | "usage_limit_reached"))
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "provider error (HTTP {}", self.status)?;
        if let Some(code) = self.code() {
            write!(f, ", {}", code.chars().take(100).collect::<String>())?;
        }
        write!(f, ")")
    }
}
impl std::error::Error for ApiError {}

#[derive(Debug)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: Value,
}

pub struct Reply {
    pub items: Vec<Value>,
    pub calls: Vec<ToolCall>,
    pub text: String,
    pub usage: Value,
    pub(crate) prompt_limit: Option<usize>,
    pub(crate) imported_tokens: Option<u64>,
    pub incomplete: bool,
    pub(crate) exhausted: bool,
    removed_reasoning: std::collections::HashSet<String>,
}

impl Reply {
    pub(crate) fn prune_history(&self, history: &mut Vec<Value>) {
        if !self.removed_reasoning.is_empty() {
            // Transformations describe the request, never items in the new output.
            history.retain(|item| {
                item["type"] != "reasoning"
                    || !item["id"]
                        .as_str()
                        .is_some_and(|id| self.removed_reasoning.contains(id))
            });
        }
    }
}

pub fn user(
    provider: Provider,
    text: &str,
    paths: &[PathBuf],
    limit: Option<usize>,
) -> Result<Value> {
    use crate::attachments::{COUNT_MAX, INPUT_MAX, OUTPUT_MAX, prepare};
    use std::io::Read;
    anyhow::ensure!(paths.len() <= COUNT_MAX, "attach at most eight images");
    let limit = limit.filter(|n| *n > 0).unwrap_or(OUTPUT_MAX);
    let mut images = Vec::new();
    for path in paths {
        let metadata = fs::metadata(path)?;
        if !metadata.is_file() {
            bail!("image is not a regular file: {}", path.display());
        }
        if metadata.len() > INPUT_MAX as u64 {
            bail!("image exceeds 20 MB: {}", path.display());
        }
        let mut data = Vec::new();
        fs::File::open(path)?
            .take((INPUT_MAX + 1) as u64)
            .read_to_end(&mut data)?;
        images.push(
            prepare(data, limit).map_err(|error| anyhow::anyhow!("{error}: {}", path.display()))?,
        );
    }
    Ok(user_body(provider, text, &images))
}

pub fn image_mime(data: &[u8]) -> Option<&'static str> {
    match data {
        [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        _ => None,
    }
}

pub fn user_body(provider: Provider, text: &str, images: &[(&str, Vec<u8>)]) -> Value {
    if provider.transcript() == Provider::OpenaiChat && images.is_empty() {
        return json!({"role":"user", "content":text});
    }
    let text_type = if provider == Provider::OpenaiResponses {
        "input_text"
    } else {
        "text"
    };
    let mut content = vec![json!({"type":text_type, "text":text})];
    for (kind, data) in images {
        let encoded = STANDARD.encode(data);
        content.push(match provider {
            Provider::OpenaiResponses => json!({"type":"input_image", "image_url":format!("data:{kind};base64,{encoded}")}),
            Provider::OpenaiChat | Provider::Copilot => json!({"type":"image_url", "image_url":{"url":format!("data:{kind};base64,{encoded}")}}),
            Provider::Anthropic => json!({"type":"image", "source":{"type":"base64","media_type":kind,"data":encoded}}),
        });
    }
    if provider == Provider::OpenaiResponses {
        json!({"type":"message","role":"user","content":content})
    } else {
        json!({"role":"user","content":content})
    }
}

pub fn tool_result(provider: Provider, id: &str, output: &str) -> Value {
    match provider {
        Provider::OpenaiResponses => {
            json!({"type":"function_call_output","call_id":id,"output":output})
        }
        Provider::OpenaiChat | Provider::Copilot => {
            json!({"role":"tool","tool_call_id":id,"content":output})
        }
        Provider::Anthropic => {
            json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":output}]})
        }
    }
}

pub(crate) fn strip_reasoning(provider: Provider, items: &mut Vec<Value>) -> bool {
    let mut changed = false;
    match provider.transcript() {
        Provider::OpenaiResponses => {
            let before = items.len();
            items.retain(|item| item["type"] != "reasoning");
            changed = before != items.len();
        }
        Provider::Anthropic => {
            for item in items {
                if let Some(blocks) = item["content"].as_array_mut() {
                    let before = blocks.len();
                    blocks.retain(|block| {
                        !matches!(
                            block["type"].as_str(),
                            Some("thinking" | "redacted_thinking")
                        )
                    });
                    changed |= before != blocks.len();
                }
            }
        }
        _ => {
            for item in items {
                if let Some(fields) = item.as_object_mut() {
                    for name in ["reasoning", "reasoning_content", "reasoning_details"] {
                        changed |= fields.remove(name).is_some();
                    }
                }
            }
        }
    }
    changed
}

pub(crate) fn strip_images(items: &mut [Value]) -> bool {
    fn visit(value: &mut Value) -> bool {
        if matches!(
            value["type"].as_str(),
            Some("image" | "input_image" | "image_url")
        ) {
            let kind = if value["type"] == "input_image" {
                "input_text"
            } else {
                "text"
            };
            *value = json!({"type":kind,"text":"[harness] An image was removed after the provider rejected it."});
            return true;
        }
        let mut changed = false;
        match value {
            Value::Array(values) => {
                for value in values {
                    changed |= visit(value);
                }
            }
            Value::Object(fields) => {
                for value in fields.values_mut() {
                    changed |= visit(value);
                }
            }
            _ => (),
        }
        changed
    }
    let mut changed = false;
    for item in items {
        changed |= visit(item);
    }
    changed
}

// Edited or truncated history can leave orphaned tool messages that providers reject before they start a turn.
pub fn repair(provider: Provider, items: &mut Vec<Value>) {
    let saved = std::mem::take(items);
    let mut pending: Vec<String> = Vec::new();
    let note = "[The previous run was interrupted before this tool result was recorded. Check the working tree before retrying.]";
    for item in saved {
        match provider {
            Provider::OpenaiResponses if item["type"] == "function_call" => {
                if let Some(id) = item["call_id"].as_str() {
                    pending.push(id.into());
                }
            }
            Provider::OpenaiResponses if item["type"] == "function_call_output" => {
                pending.retain(|id| item["call_id"] != id.as_str());
            }
            Provider::OpenaiChat | Provider::Copilot if item["role"] == "tool" => {
                pending.retain(|id| item["tool_call_id"] != id.as_str())
            }
            Provider::Anthropic
                if item["role"] == "user"
                    && item["content"]
                        .as_array()
                        .is_some_and(|a| a.iter().all(|v| v["type"] == "tool_result")) =>
            {
                for block in array(&item["content"]) {
                    pending.retain(|id| block["tool_use_id"] != id.as_str());
                }
            }
            _ => {
                for id in pending.drain(..) {
                    items.push(tool_result(provider, &id, note));
                }
                if provider.transcript() == Provider::OpenaiChat {
                    pending.extend(
                        array(&item["tool_calls"])
                            .iter()
                            .filter_map(|c| c["id"].as_str())
                            .map(str::to_owned),
                    );
                } else if provider == Provider::Anthropic {
                    pending.extend(
                        array(&item["content"])
                            .iter()
                            .filter(|c| c["type"] == "tool_use")
                            .filter_map(|c| c["id"].as_str())
                            .map(str::to_owned),
                    );
                }
            }
        }
        items.push(item);
    }
    for id in pending {
        items.push(tool_result(provider, &id, note));
    }
}

fn tool_parameters() -> Value {
    json!({"type":"object", "properties":{
        "command":{"type":"string"},
        "timeout_s":{"type":"integer","description":"seconds before the command is killed"},
        "description":{"type":"string","description":concat!(
            "Required: a clear, concise description of what this command does, in active voice and in the ",
            "person's language. Use plain words, not internal reasoning. Do not echo the command's text, flags or ",
            "file paths. For simple commands, keep it brief: git status → 'Show working tree status'. ",
            "For a command harder to parse at a glance, add enough context to clarify what it does."
        )}
    }, "required":["command","description"], "additionalProperties":false})
}

fn tool_description() -> String {
    let user = ["LOGNAME", "USER", "LNAME", "USERNAME"]
        .into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "the current user".into());
    format!(
        "Run a bash command (bash -lc) as {user} in the workdir from config.json. Returns combined stdout+stderr \
        and the exit code; the process group is killed after timeout_s seconds (default from config.json). For a job \
        that should keep running, start it detached and log to a file: nohup CMD > LOG 2>&1 &  then read LOG later."
    )
}

pub(crate) fn note(provider: Provider, text: &str) -> Value {
    if provider == Provider::OpenaiResponses {
        json!({"type":"message","role":"developer","content":[{"type":"input_text","text":text}]})
    } else {
        user_body(provider, text, &[])
    }
}

fn deployment(cfg: &Config) -> String {
    cfg.request
        .accounts
        .iter()
        .find_map(|(prefix, account)| {
            let model = cfg.model.strip_prefix(prefix)?;
            (!prefix.is_empty() && !account.is_empty() && !model.is_empty())
                .then(|| format!("{}/{model}@{account}", prefix.trim_end_matches('-')))
        })
        .unwrap_or_else(|| cfg.model.clone())
}

pub fn request(cfg: &Config, items: &[Value], prompt: &str, session: &str, plan: bool) -> Value {
    let parameters = tool_parameters();
    if cfg.provider == Provider::Copilot {
        return json!({"model":cfg.model,"prompt":prompt,"items":items,"effort":cfg.reasoning_effort,
            "tools":[{"name":"bash","description":tool_description(),"parameters":parameters}]});
    }
    let mut body = match cfg.provider {
        Provider::OpenaiResponses => {
            let items: Vec<_> = items
                .iter()
                .filter(|v| v["type"] != "reasoning" || v["encrypted_content"].is_string())
                .cloned()
                .map(|mut item| {
                    if matches!(
                        item["type"].as_str(),
                        Some("message" | "reasoning" | "function_call")
                    ) {
                        if let Some(map) = item.as_object_mut() {
                            map.remove("id");
                        }
                    }
                    item
                })
                .collect();
            let mut body = json!({"model":deployment(cfg),"instructions":prompt,"input":items,"stream":cfg.stream || plan,
                "store":false,"include":["reasoning.encrypted_content"],
                "parallel_tool_calls":cfg.request.parallel_tool_calls.unwrap_or(true),
                "tools":[{"type":"function","name":"bash","description":tool_description(),"parameters":parameters}]});
            if cfg.request.prompt_cache_key.unwrap_or(true) {
                body["prompt_cache_key"] = json!(session);
            }
            if let Some(tier) = &cfg.request.service_tier {
                body["service_tier"] = json!(tier);
            }
            let effort = cfg.reasoning_effort.as_deref().unwrap_or("medium");
            body["reasoning"] = json!({"effort":effort});
            if let Some(summary) = &cfg.request.reasoning_summary {
                body["reasoning"]["summary"] = json!(summary);
            }
            body
        }
        Provider::OpenaiChat | Provider::Copilot => {
            return chat::request(cfg, items, prompt, parameters);
        }
        Provider::Anthropic => {
            let mut messages: Vec<Value> = Vec::new();
            for item in items {
                let blocks: Vec<_> = array(&item["content"])
                    .iter()
                    .filter(|block| match block["type"].as_str() {
                        Some("thinking") => {
                            block["signature"].as_str().is_some_and(|s| !s.is_empty())
                        }
                        Some("redacted_thinking") => {
                            block["data"].as_str().is_some_and(|s| !s.is_empty())
                        }
                        Some("text") => block["text"].as_str().is_some_and(|s| !s.is_empty()),
                        _ => true,
                    })
                    .cloned()
                    .collect();
                if blocks.is_empty() {
                    continue;
                }
                if let Some(last) = messages
                    .last_mut()
                    .filter(|last| last["role"] == item["role"])
                    .and_then(|last| last["content"].as_array_mut())
                {
                    last.extend(blocks);
                } else {
                    messages.push(json!({"role":item["role"],"content":blocks}));
                }
            }
            let model = cfg
                .model
                .find("claude-")
                .map_or(cfg.model.as_str(), |at| &cfg.model[at..]);
            let old_model = chat::starts(
                model,
                &[
                    "claude-haiku-4-5",
                    "claude-sonnet-4-5",
                    "claude-opus-4-5",
                    "claude-opus-4-1",
                    "claude-opus-4-0",
                    "claude-sonnet-4-0",
                    "claude-3",
                ],
            );
            let mut body = json!({"model":deployment(cfg),"system":prompt,"messages":messages,"stream":cfg.stream,
                "max_tokens":cfg.max_output_tokens.unwrap_or(if old_model {64_000} else {128_000}),
                "cache_control":{"type":"ephemeral"},
                "tools":[{"name":"bash","description":tool_description(),"input_schema":parameters,
                    "eager_input_streaming":true}]});
            if !old_model {
                let effort = cfg.reasoning_effort.as_deref().unwrap_or("medium");
                if matches!(effort, "none" | "off") {
                    body["thinking"] = json!({"type":"disabled"});
                } else {
                    body["thinking"] = json!({"type":"adaptive"});
                    if cfg.request.reasoning_summary.is_some() {
                        body["thinking"]["display"] = json!("summarized");
                    }
                    body["output_config"] = json!({"effort":effort});
                }
            }
            if cfg.request.parallel_tool_calls == Some(false) {
                body["tool_choice"] = json!({"type":"auto","disable_parallel_tool_use":true});
            }
            body
        }
    };
    if let Some(tokens) = cfg
        .max_output_tokens
        .filter(|_| !plan && cfg.provider == Provider::OpenaiResponses)
    {
        body["max_output_tokens"] = json!(tokens);
    }
    if cfg.auth == Auth::Google && cfg.provider == Provider::Anthropic {
        crate::vertex::wire_body(body)
    } else {
        body
    }
}

pub(crate) async fn send_copilot(
    home: &std::path::Path,
    body: Value,
    mut on_delta: impl FnMut(Delta<'_>),
) -> Result<Reply> {
    let reply = crate::copilot::invoke(home, "call", body, |event| {
        let mut data = event["data"].clone();
        if let Some(fields) = data.as_object_mut() {
            fields.insert("type".into(), event["event"].clone());
            if let Some(delta) = responses_delta(&data) {
                on_delta(delta);
            }
        }
    })
    .await?;
    if reply["refusal"].is_object() {
        return Err(Refusal.into());
    }
    if !reply["output"].is_object() {
        bail!("Copilot returned no assistant message");
    }
    let mut decoded = decode(
        Provider::OpenaiChat,
        json!({"status":reply["status"],"incomplete_details":reply["incomplete_details"],
        "choices":[{"message":reply["output"],
        "finish_reason":if reply["status"] == "incomplete" { "length" } else { "stop" }}],"usage":reply["usage"]}),
    )?;
    decoded.prompt_limit = reply["_provider_context_window"]
        .as_u64()
        .filter(|n| *n > 0)
        .and_then(|n| usize::try_from(n).ok());
    decoded.imported_tokens = reply["_provider_context_tokens"]
        .as_u64()
        .filter(|n| *n > 0);
    Ok(decoded)
}

pub(crate) async fn send(
    http: &Client,
    cfg: &Config,
    credential: &Credential,
    body: &Value,
    session: &str,
    on_delta: impl FnMut(Delta<'_>),
) -> Result<Reply> {
    if cfg.provider == Provider::Copilot {
        bail!("Copilot must be reached through the SDK adapter");
    }
    let google = cfg.auth == Auth::Google;
    let vertex_claude = google && cfg.provider == Provider::Anthropic;
    let suffix = match cfg.provider {
        Provider::OpenaiResponses => "/responses".into(),
        Provider::OpenaiChat | Provider::Copilot => "/chat/completions".into(),
        Provider::Anthropic if vertex_claude => {
            let action = if body["stream"] == true {
                "streamRawPredict"
            } else {
                "rawPredict"
            };
            format!("/publishers/anthropic/models/{}:{action}", cfg.model)
        }
        Provider::Anthropic => "/messages".into(),
    };
    let base = cfg.api_base.trim_end_matches('/');
    let base = if cfg.provider == Provider::Anthropic && !vertex_claude && !base.ends_with("/v1") {
        format!("{base}/v1")
    } else {
        base.into()
    };
    let mut req = http.post(format!("{base}{suffix}")).json(body);
    if cfg.provider == Provider::Anthropic && !google {
        req = req.header("anthropic-version", "2023-06-01");
        if let Some(token) = &credential.token {
            req = req.header("x-api-key", token);
        }
    } else if let Some(token) = &credential.token {
        req = req.bearer_auth(token);
    }
    if cfg.provider == Provider::OpenaiResponses {
        if let Some(id) = body["prompt_cache_key"]
            .as_str()
            .and_then(|id| id.rsplit('-').next())
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
        {
            req = req.header("session_id", id.to_string());
        }
    }
    if cfg.provider == Provider::OpenaiChat
        && reqwest::Url::parse(&base)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .is_some_and(|host| chat::on_host(&host, "openrouter.ai"))
    {
        if let Some(id) = session
            .rsplit('-')
            .next()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
        {
            req = req.header("x-session-id", id.to_string());
        }
    }
    let resp = req.send().await.context("send model request")?;
    let status = resp.status();
    let retry_after = retry_header(resp.headers());
    let sse = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));
    if !status.is_success() {
        let bytes = bounded_body(resp).await?;
        let body = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            json!({"message":String::from_utf8_lossy(&bytes).chars().take(2_000).collect::<String>()})
        });
        return Err(ApiError {
            status: status.as_u16(),
            body,
            retry_after,
        }
        .into());
    }
    if sse || (resp.headers().get("content-type").is_none() && body["stream"] == true) {
        let data = stream(resp, cfg, retry_after, on_delta).await?;
        decode(cfg.provider, data)
    } else {
        let data: Value =
            serde_json::from_slice(&bounded_body(resp).await?).map_err(|_| StreamInterrupted)?;
        if data.get("error").is_none_or(Value::is_null) {
            // A successful HTTP status does not mean that the upstream finished the answer.
            let complete = match cfg.provider {
                Provider::OpenaiResponses => {
                    matches!(data["status"].as_str(), Some("completed" | "incomplete"))
                        && data.get("output").is_none_or(Value::is_array)
                }
                Provider::OpenaiChat | Provider::Copilot => {
                    let choice = &data["choices"][0];
                    choice["message"].is_object() && !choice["finish_reason"].is_null()
                }
                Provider::Anthropic => data["content"].is_array(),
            };
            if !complete {
                return Err(StreamInterrupted.into());
            }
        }
        decode(cfg.provider, data)
    }
}

async fn bounded_body(response: reqwest::Response) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(bytes) = stream.next().await {
        let bytes = bytes?;
        if body.len() + bytes.len() > MAX_RESPONSE {
            bail!("provider response exceeded 32 MB");
        }
        body.extend_from_slice(&bytes);
    }
    Ok(body)
}

fn retry_header(headers: &HeaderMap) -> Option<f64> {
    let raw = headers.get("retry-after")?.to_str().ok()?;
    let value = raw.parse::<f64>().ok().or_else(|| {
        Some(
            httpdate::parse_http_date(raw)
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_secs_f64()
                - now(),
        )
    })?;
    value.is_finite().then(|| value.max(0.0))
}

#[derive(Default)]
struct Sse {
    pending: Vec<u8>,
    data: Vec<u8>,
}

impl Sse {
    // Network reads are not SSE event boundaries, so incomplete frames must carry over to the next read.
    fn push(&mut self, bytes: &[u8], mut event: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        // The retained prefix was already scanned and contains no newline.
        let offset = self.pending.len();
        self.pending.extend_from_slice(bytes);
        let mut start = 0;
        for (i, &byte) in bytes.iter().enumerate() {
            if byte != b'\n' {
                continue;
            }
            let end = offset + i;
            let line = &self.pending[start..end];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() && !self.data.is_empty() {
                event(&self.data)?;
                self.data.clear();
            } else if let Some(data) = line.strip_prefix(b"data:") {
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.data
                    .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
            }
            start = end + 1;
        }
        self.pending.drain(..start);
        Ok(())
    }
}

#[derive(Default)]
struct ChatSlots {
    calls: Vec<(u64, Value)>,
    ids: BTreeMap<String, usize>,
    indices: BTreeMap<u64, Vec<usize>>,
    next: u64,
}

impl ChatSlots {
    fn slot(&mut self, tool: &Value) -> Result<&mut Value> {
        let idx = tool["index"]
            .as_u64()
            .or_else(|| tool["index"].as_str()?.parse().ok());
        let id = tool["id"].as_str().filter(|s| !s.is_empty());
        let named = tool["function"]["name"]
            .as_str()
            .is_some_and(|s| !s.is_empty());
        let mut slot = id.and_then(|v| self.ids.get(v).copied());
        if slot.is_none() {
            let candidates = idx.and_then(|i| self.indices.get(&i));
            let last = match idx {
                Some(_) => candidates.and_then(|v| v.last().copied()),
                None => self.calls.len().checked_sub(1),
            };
            if id.is_some() {
                slot =
                    last.filter(|&i| self.calls[i].1["id"].is_null() && (idx.is_some() || !named));
            } else if (idx.is_some() && candidates.is_none_or(|v| v.len() == 1))
                || (idx.is_none() && self.calls.len() == 1 && !named)
            {
                slot = last;
            } else {
                // Never guess which parallel command an anonymous fragment belongs to.
                let mut pending = self.calls.iter().enumerate().filter(|(i, (_, call))| {
                    candidates.is_none_or(|v| v.contains(i))
                        && call["function"]["arguments"]
                            .as_str()
                            .is_none_or(|s| serde_json::from_str::<Value>(s).is_err())
                });
                slot = pending.next().map(|(i, _)| i);
                if pending.next().is_some() {
                    return Err(StreamInterrupted.into());
                }
                if slot.is_none() && !named {
                    slot = last;
                }
            }
        }
        let slot = slot.unwrap_or_else(|| {
            let order = idx.unwrap_or(self.next);
            self.next = self.next.max(order.saturating_add(1));
            self.calls
                .push((order, json!({"type":"function","function":{}})));
            self.calls.len() - 1
        });
        if let Some(idx) = idx {
            let slots = self.indices.entry(idx).or_default();
            if !slots.contains(&slot) {
                slots.push(slot);
            }
        }
        if let Some(id) = id {
            self.ids.insert(id.to_owned(), slot);
        }
        Ok(&mut self.calls[slot].1)
    }
}

#[derive(Default)]
struct Assembly {
    output: BTreeMap<u64, Value>,
    unindexed: Vec<(u64, Value)>,
    chat: ChatSlots,
    tool_json: BTreeMap<u64, String>,
    message: Value,
    usage: Value,
    response: Option<Value>,
    complete: bool,
}

fn append(target: &mut Value, delta: &Value) {
    if let Some(delta) = delta.as_str() {
        match target {
            Value::String(value) => value.push_str(delta),
            _ => *target = Value::String(delta.to_owned()),
        }
    }
}

fn merge_reasoning_details(target: &mut Value, incoming: &[Value]) {
    if !target.is_array() {
        *target = json!([]);
    }
    let details = target.as_array_mut().unwrap();
    for detail in incoming.iter().filter_map(Value::as_object) {
        let entry = detail
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
            .and_then(|index| details.get_mut(index))
            .filter(|entry| entry.get("type") == detail.get("type"));
        if let Some(entry) = entry {
            for (key, value) in detail.iter().filter(|(_, value)| !value.is_null()) {
                if matches!(key.as_str(), "text" | "summary" | "data" | "signature")
                    && value.is_string()
                {
                    append(&mut entry[key], value);
                } else {
                    entry[key] = value.clone();
                }
            }
        } else {
            details.push(Value::Object(detail.clone()));
        }
    }
}

fn stream_delta(provider: Provider, event: &Value) -> impl Iterator<Item = Delta<'_>> {
    let (text, reasoning) = match provider {
        Provider::OpenaiResponses => match responses_delta(event) {
            Some(Delta::Text(text)) => (Some(text), None),
            Some(Delta::Reasoning(text)) => (None, Some(text)),
            None => (None, None),
        },
        Provider::OpenaiChat | Provider::Copilot => {
            let delta = &event["choices"][0]["delta"];
            (
                delta["content"].as_str(),
                delta["reasoning_content"]
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .or_else(|| delta["reasoning"].as_str()),
            )
        }
        Provider::Anthropic if event["type"] == "content_block_delta" => (
            event["delta"]["text"].as_str(),
            event["delta"]["thinking"].as_str(),
        ),
        Provider::Anthropic => (None, None),
    };
    text.filter(|s| !s.is_empty())
        .map(Delta::Text)
        .into_iter()
        .chain(reasoning.filter(|s| !s.is_empty()).map(Delta::Reasoning))
}

impl Assembly {
    fn event(
        &mut self,
        provider: Provider,
        data: &[u8],
        retry_after: Option<f64>,
        on_delta: &mut impl FnMut(Delta<'_>),
    ) -> Result<bool> {
        if data == b"[DONE]" {
            if provider.transcript() == Provider::OpenaiChat {
                self.complete = true;
            }
            return Ok(true);
        }
        let event: Value = serde_json::from_slice(data).map_err(|_| StreamInterrupted)?;
        let kind = event["type"].as_str().unwrap_or_default();
        if matches!(kind, "ping" | "keepalive" | "heartbeat") {
            return Ok(false);
        }
        if matches!(kind, "error" | "response.failed")
            || (event.get("error").is_some() && kind.is_empty())
        {
            let body = if kind == "response.failed" {
                event["response"].clone()
            } else {
                event
            };
            let mut error = ApiError {
                status: 200,
                body,
                retry_after,
            };
            if error.plan_limit() {
                error.status = 429;
            }
            return Err(error.into());
        }
        let idx = event["index"]
            .as_u64()
            .or_else(|| event["output_index"].as_u64())
            .unwrap_or(0);
        stream_delta(provider, &event).for_each(on_delta);
        match provider {
            Provider::OpenaiResponses => match kind {
                "response.output_item.done" => {
                    let item = event["item"].clone();
                    if let Some(index) = event["output_index"].as_u64() {
                        self.output.insert(index, item);
                    } else {
                        // An arrival position is not an identity a replay can overwrite.
                        let position = (self.output.len() + self.unindexed.len()) as u64;
                        self.unindexed.push((position, item));
                    }
                }
                "response.completed" | "response.incomplete" => {
                    self.response = Some(event["response"].clone());
                    self.complete = true;
                }
                _ => (),
            },
            Provider::OpenaiChat | Provider::Copilot => {
                if !event["usage"].is_null() {
                    self.usage = event["usage"].clone();
                }
                if let Some(choice) = array(&event["choices"]).first() {
                    let delta = &choice["delta"];
                    if self.message.is_null() {
                        self.message = json!({"role":"assistant","content":""});
                    }
                    append(&mut self.message["content"], &delta["content"]);
                    if delta["refusal"]
                        .as_str()
                        .is_some_and(|text| !text.is_empty())
                    {
                        append(&mut self.message["refusal"], &delta["refusal"]);
                    }
                    let reasoning = delta
                        .get("reasoning_content")
                        .filter(|value| value.as_str().is_some_and(|text| !text.is_empty()))
                        .unwrap_or(&delta["reasoning"]);
                    if reasoning.is_string() {
                        append(&mut self.message["reasoning_content"], reasoning);
                    }
                    if let Some(details) = delta["reasoning_details"]
                        .as_array()
                        .filter(|rows| rows.iter().any(Value::is_object))
                    {
                        merge_reasoning_details(&mut self.message["reasoning_details"], details);
                    }
                    for tool in array(&delta["tool_calls"]) {
                        let result = self.chat.slot(tool)?;
                        if tool["id"].as_str().is_some_and(|id| !id.is_empty()) {
                            result["id"] = tool["id"].clone();
                        }
                        append(&mut result["function"]["name"], &tool["function"]["name"]);
                        append(
                            &mut result["function"]["arguments"],
                            &tool["function"]["arguments"],
                        );
                        for (key, value) in
                            tool.as_object()
                                .into_iter()
                                .flatten()
                                .filter(|(key, value)| {
                                    !matches!(key.as_str(), "index" | "id" | "type" | "function")
                                        && !value.is_null()
                                })
                        {
                            match (
                                result.get_mut(key).and_then(Value::as_object_mut),
                                value.as_object(),
                            ) {
                                (Some(previous), Some(fields)) => previous.extend(fields.clone()),
                                _ => result[key] = value.clone(),
                            }
                        }
                    }
                    if !choice["finish_reason"].is_null() {
                        self.response = Some(choice["finish_reason"].clone());
                        self.complete = true;
                    }
                }
            }
            Provider::Anthropic => match kind {
                "message_start" => {
                    self.usage = event["message"]["usage"].clone();
                }
                "content_block_start" => {
                    self.output.insert(idx, event["content_block"].clone());
                }
                "content_block_delta" => {
                    if let Some(block) = self.output.get_mut(&idx) {
                        for key in ["text", "thinking", "signature"] {
                            if event["delta"][key].is_string() {
                                append(&mut block[key], &event["delta"][key]);
                            }
                        }
                        if let Some(part) = event["delta"]["partial_json"].as_str() {
                            self.tool_json.entry(idx).or_default().push_str(part);
                        }
                    }
                }
                "content_block_stop" => {
                    if let Some(input) = self.tool_json.remove(&idx) {
                        self.output.get_mut(&idx).context("missing content block")?["input"] =
                            serde_json::from_str(&input)?;
                    }
                }
                "message_delta" => {
                    self.response = Some(event["delta"]["stop_reason"].clone());
                    if let Some(usage) = event["usage"].as_object() {
                        if !self.usage.is_object() {
                            self.usage = json!({});
                        }
                        self.usage.as_object_mut().unwrap().extend(usage.clone());
                    }
                }
                "message_stop" => self.complete = true,
                _ => (),
            },
        }
        Ok(true)
    }

    fn finish(self, provider: Provider) -> Result<Value> {
        if !self.complete {
            return Err(StreamInterrupted.into());
        }
        let output: Vec<_> = if self.unindexed.is_empty() {
            self.output.into_values().collect()
        } else {
            let mut items: Vec<_> = self.output.into_iter().chain(self.unindexed).collect();
            items.sort_by_key(|(index, _)| *index);
            items.into_iter().map(|(_, item)| item).collect()
        };
        Ok(match provider {
            Provider::OpenaiResponses => {
                let mut response = self
                    .response
                    .filter(Value::is_object)
                    .context("missing completed response")?;
                if !output.is_empty() && array(&response["output"]).is_empty() {
                    response["output"] = Value::Array(output);
                }
                response
            }
            Provider::OpenaiChat | Provider::Copilot => {
                let mut message = self.message;
                let mut calls = self.chat.calls;
                if !calls.is_empty() {
                    calls.sort_by_key(|(index, _)| *index);
                    message["tool_calls"] =
                        Value::Array(calls.into_iter().map(|(_, call)| call).collect());
                }
                json!({"choices":[{"message":message,"finish_reason":self.response}],"usage":self.usage})
            }
            Provider::Anthropic => {
                json!({"content":output,"usage":self.usage,"stop_reason":self.response})
            }
        })
    }
}

// Pings can accompany genuine long thinking, but they must not keep a stalled reply alive forever.
struct StreamClock {
    idle: std::time::Duration,
    traffic: Instant,
    progress: Instant,
}

impl StreamClock {
    fn new(idle: std::time::Duration) -> Self {
        let now = Instant::now();
        Self {
            idle,
            traffic: now,
            progress: now,
        }
    }

    fn deadline(&self) -> Instant {
        (self.traffic + self.idle).min(self.progress + self.idle.saturating_mul(4))
    }

    fn received(&mut self, progress: bool) {
        self.traffic = Instant::now();
        if progress {
            self.progress = self.traffic;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn pings_extend_silence_but_only_reply_data_refreshes_the_stall_budget() {
    let second = std::time::Duration::from_secs(1);
    let mut clock = StreamClock::new(2 * second);
    assert_eq!(clock.deadline(), Instant::now() + 2 * second);
    for _ in 0..4 {
        tokio::time::advance(second).await;
        clock.received(false);
    }
    clock.received(true);
    for _ in 0..8 {
        assert!(clock.deadline() > Instant::now());
        tokio::time::advance(second).await;
        clock.received(false);
    }
    assert_eq!(clock.deadline(), Instant::now());
}

async fn stream(
    response: reqwest::Response,
    cfg: &Config,
    retry_after: Option<f64>,
    mut on_delta: impl FnMut(Delta<'_>),
) -> Result<Value> {
    let provider = cfg.provider;
    let mut sse = Sse::default();
    let mut assembly = Assembly::default();
    let mut stream = response.bytes_stream();
    let mut size = 0;
    let mut clock = StreamClock::new(cfg.stream_idle_timeout());
    while let Some(chunk) = timeout_at(clock.deadline(), stream.next())
        .await
        .map_err(|_| StreamInterrupted)?
    {
        let chunk = chunk.map_err(|_| StreamInterrupted)?;
        if Instant::now() >= clock.deadline() {
            return Err(
                anyhow::Error::new(StreamInterrupted).context("stream stalled without reply data")
            );
        }
        clock.received(false);
        size += chunk.len();
        if size > MAX_RESPONSE {
            bail!("model stream exceeded 32 MB");
        }
        sse.push(&chunk, |event| {
            if assembly.event(provider, event, retry_after, &mut on_delta)? {
                clock.received(true);
            }
            Ok(())
        })?;
        if assembly.complete && provider != Provider::OpenaiChat {
            break;
        }
    }
    sse.push(b"\n\n", |event| {
        assembly
            .event(provider, event, retry_after, &mut on_delta)
            .map(|_| ())
    })?;
    assembly.finish(provider)
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn read_call(item: &Value, id_key: &str, function: &Value, argument_key: &str) -> Result<ToolCall> {
    let id = item[id_key]
        .as_str()
        .filter(|id| !id.is_empty())
        .context("invalid tool call ID")?
        .into();
    let name = function["name"]
        .as_str()
        .context("missing tool name")?
        .into();
    let input = &function[argument_key];
    let args = if let Some(raw) = input.as_str() {
        serde_json::from_str(raw).unwrap_or(Value::Null)
    } else {
        input.clone()
    };
    Ok(ToolCall { id, name, args })
}

fn decode(provider: Provider, data: Value) -> Result<Reply> {
    if data.get("error").is_some_and(|err| !err.is_null()) {
        let mut err = ApiError {
            status: 200,
            body: data,
            retry_after: None,
        };
        if err.plan_limit() {
            err.status = 429;
        }
        return Err(err.into());
    }
    let mut reply = Reply {
        items: vec![],
        calls: vec![],
        text: String::new(),
        usage: data["usage"].clone(),
        prompt_limit: None,
        imported_tokens: None,
        incomplete: false,
        exhausted: false,
        removed_reasoning: array(&data["input_transformations"])
            .iter()
            .filter(|item| {
                provider == Provider::OpenaiResponses
                    && item["type"] == "reasoning"
                    && item["action"] == "removed"
            })
            .filter_map(|item| {
                item["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
            })
            .collect(),
    };
    // A paid input may end with a syntactically valid but unfinished tool call.
    if (data["status"] == "incomplete"
        && context_code(data["incomplete_details"]["reason"].as_str()))
        || data["stop_reason"] == "model_context_window_exceeded"
    {
        reply.exhausted = true;
        reply.incomplete = true;
        return Ok(reply);
    }
    if data["refusal"].is_object()
        || data["stop_reason"] == "refusal"
        || array(&data["output"]).iter().any(|item| {
            array(&item["content"])
                .iter()
                .any(|block| block["type"] == "refusal")
        })
        || array(&data["choices"]).iter().any(|choice| {
            choice["finish_reason"] == "content_filter"
                || choice["message"]["refusal"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
        })
    {
        return Err(Refusal.into());
    }
    match provider {
        Provider::OpenaiResponses => {
            if data["status"] == "failed" {
                bail!("model reported a failed response");
            }
            reply.incomplete = data["status"] == "incomplete";
            for item in array(&data["output"]) {
                match item["type"].as_str() {
                    Some("function_call") => {
                        reply
                            .calls
                            .push(read_call(item, "call_id", item, "arguments")?);
                        reply.items.push(item.clone());
                    }
                    Some("message") => {
                        for block in array(&item["content"]) {
                            if let Some(text) =
                                block["text"].as_str().or_else(|| block["refusal"].as_str())
                            {
                                reply.text.push_str(text);
                            }
                        }
                        let mut item = item.clone();
                        if let Some(m) = item.as_object_mut() {
                            m.remove("status");
                        }
                        reply.items.push(item);
                    }
                    Some("reasoning") if item["encrypted_content"].is_string() => {
                        reply.items.push(item.clone())
                    }
                    _ => (),
                }
            }
        }
        Provider::OpenaiChat | Provider::Copilot => {
            let choice = array(&data["choices"])
                .first()
                .context("missing Chat Completions choice")?;
            let mut message = choice["message"].clone();
            if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
                for call in calls.iter_mut().filter(|c| c.is_object()) {
                    if call["id"].as_str().is_none_or(str::is_empty) {
                        call["id"] = json!(format!("call_{}", uuid::Uuid::new_v4().simple()));
                    }
                }
            }
            if !message.is_object() {
                bail!("missing assistant message");
            }
            reply.text = message["content"].as_str().unwrap_or_default().into();
            reply.incomplete = choice["finish_reason"] == "length";
            for call in array(&message["tool_calls"]) {
                reply
                    .calls
                    .push(read_call(call, "id", &call["function"], "arguments")?);
            }
            reply.items.push(message);
        }
        Provider::Anthropic => {
            let content = data["content"]
                .as_array()
                .context("missing Anthropic content")?;
            reply.incomplete = data["stop_reason"] == "max_tokens";
            for block in content {
                match block["type"].as_str() {
                    Some("tool_use") => reply.calls.push(read_call(block, "id", block, "input")?),
                    Some("text") => reply
                        .text
                        .push_str(block["text"].as_str().unwrap_or_default()),
                    _ => (),
                }
            }
            reply
                .items
                .push(json!({"role":"assistant","content":content}));
        }
    }
    let mut ids = std::collections::HashSet::new();
    if reply.calls.iter().any(|call| !ids.insert(&call.id)) {
        bail!("provider emitted duplicate tool call IDs");
    }
    Ok(reply)
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    #[test]
    fn responses_replaces_only_explicit_indices() {
        let mut stream = Assembly::default();
        let provider = Provider::OpenaiResponses;
        for (index, text) in [
            (Some(1), "old"),
            (None, "second"),
            (Some(0), "first"),
            (Some(1), "updated"),
            (None, "last"),
        ] {
            let data = json!({"type":"response.output_item.done", "output_index":index, "item":{"text":text}});
            stream
                .event(provider, data.to_string().as_bytes(), None, &mut |_| {})
                .unwrap();
        }
        stream
            .event(
                provider,
                br#"{"type":"response.completed","response":{}}"#,
                None,
                &mut |_| {},
            )
            .unwrap();
        let reply = stream.finish(provider).unwrap();
        let texts: Vec<_> = array(&reply["output"])
            .iter()
            .map(|i| i["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts, ["first", "updated", "second", "last"]);
    }

    fn assemble_chat(input: &[u8], chunk_size: usize) -> Value {
        let mut sse = Sse::default();
        let mut assembly = Assembly::default();
        for chunk in input.chunks(chunk_size) {
            sse.push(chunk, |data| {
                assembly.event(Provider::OpenaiChat, data, None, &mut |_| {})?;
                Ok(())
            })
            .unwrap();
        }
        assembly.finish(Provider::OpenaiChat).unwrap()
    }

    #[test]
    fn chat_fragments_follow_ids_when_indices_are_missing_or_reused() {
        let mut slots = ChatSlots::default();
        for id in ["a", "b"] {
            let call = slots.slot(&json!({"id":id,"index":0})).unwrap();
            call["id"] = json!(id);
            call["function"]["arguments"] = json!("{");
        }
        assert!(slots.slot(&json!({"index":0})).is_err());
        assert!(slots.slot(&json!({})).is_err());
        slots.slot(&json!({"id":"a"})).unwrap()["function"]["arguments"] = json!("{}");
        assert_eq!(slots.slot(&json!({"index":null})).unwrap()["id"], "b");
        let mut reply = json!({"choices":[{"message":{"tool_calls":[
            {"function":{"name":"bash","arguments":"{}"}}]}}]});
        let a = decode(Provider::OpenaiChat, reply.clone()).unwrap();
        let b = decode(Provider::OpenaiChat, reply.take()).unwrap();
        assert_ne!(a.calls[0].id, b.calls[0].id);
        assert_eq!(a.items[0]["tool_calls"][0]["id"], a.calls[0].id);
    }

    #[test]
    fn anthropic_context_stop_is_not_an_output_token_limit() {
        let reply = decode(
            Provider::Anthropic,
            json!({"stop_reason":"model_context_window_exceeded",
            "content":[{"type":"tool_use","id":"partial","name":"bash","input":{}}]}),
        )
        .unwrap();
        assert!(reply.exhausted && reply.calls.is_empty() && reply.items.is_empty());
        let reply = decode(
            Provider::Anthropic,
            json!({"stop_reason":"max_tokens","content":[]}),
        )
        .unwrap();
        assert!(reply.incomplete && !reply.exhausted);
    }

    #[test]
    fn chat_stream_handles_fragmented_lines_and_utf8() {
        let stream = concat!(
            ": heartbeat\r\n\r\n",
            "data: {\"choices\":[\r\ndata: {\"delta\":{\"content\":\"안녕\"}}]}\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"!\"}}]}\n\n",
            "data: [DONE]\n\n",
        );
        for size in 1..=stream.len() {
            let reply = assemble_chat(stream.as_bytes(), size);
            assert_eq!(reply["choices"][0]["message"]["content"], "안녕!");
        }
    }

    #[test]
    #[ignore = "local timing only: run in release mode without other tests"]
    fn measure_stream_assembly() {
        for (count, bytes) in [(4_096, 8), (65_536, 16), (1, 1_048_576)] {
            let delta = "x".repeat(bytes);
            let event = json!({"choices":[{"delta":{"content":delta}}]});
            let input = format!("data: {event}\n\n").repeat(count) + "data: [DONE]\n\n";
            let mut samples = [0; 5];
            for us in &mut samples {
                let start = std::time::Instant::now();
                let reply = assemble_chat(input.as_bytes(), 1024);
                *us = start.elapsed().as_micros();
                assert_eq!(
                    reply["choices"][0]["message"]["content"],
                    delta.repeat(count)
                );
            }
            samples.sort_unstable();
            println!("{count} events x {bytes} bytes: {} us", samples[2]);
        }
    }
}

#[test]
fn transformations_prune_only_old_reasoning_even_before_empty_retries() {
    let mut history = vec![
        json!({"type":"reasoning","id":"a"}),
        json!({"type":"message","id":"a"}),
        json!({"type":"reasoning","id":"b"}),
    ];
    let reply = decode(
        Provider::OpenaiResponses,
        json!({"output":[],"input_transformations":[
        {"type":"reasoning","action":"removed","id":"a"},
        {"type":"message","action":"removed","id":"b"},
        {"type":"reasoning","action":"kept","id":"b"}]}),
    )
    .unwrap();
    reply.prune_history(&mut history);
    assert_eq!(
        history,
        vec![
            json!({"type":"message","id":"a"}),
            json!({"type":"reasoning","id":"b"})
        ]
    );
}
