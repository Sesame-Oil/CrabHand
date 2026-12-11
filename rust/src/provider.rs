pub(crate) mod ws;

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

const MAX_RESPONSE: usize = 32 * 1024 * 1024;
pub const PLAN_ERROR: &str = "subscription_sharing_usage_limit_exceeded";

#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub body: Value,
    pub retry_after: Option<f64>,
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
        if self.status == 413
            || matches!(
                self.code(),
                Some("context_length_exceeded" | "model_context_window_exceeded")
            )
        {
            return true;
        }
        let error = self.body.get("error").unwrap_or(&self.body);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        (400..500).contains(&self.status)
            && [
                "maximum context length",
                "maximum context window",
                "prompt is too long",
                "prompt too long",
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
    pub incomplete: bool,
}

pub fn user(provider: Provider, text: &str, paths: &[PathBuf]) -> Result<Value> {
    let mut images = Vec::new();
    for path in paths {
        if fs::metadata(path)?.len() > 4_000_000 {
            bail!("image is larger than 4 MB: {}", path.display());
        }
        let data = fs::read(path)?;
        let kind =
            image_mime(&data).with_context(|| format!("unsupported image: {}", path.display()))?;
        images.push((kind, data));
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
    json!({"type":"object", "properties":{"command":{"type":"string"},"timeout_s":{"type":"integer"}},
        "required":["command"], "additionalProperties":false})
}

const DESCRIPTION: &str = "Run a bash command (bash -lc) in the working directory. Returns stdout, stderr and the exit code; the process group is killed after timeout_s seconds.";

pub fn request(cfg: &Config, items: &[Value], prompt: &str, session: &str, plan: bool) -> Value {
    let parameters = tool_parameters();
    if cfg.provider == Provider::Copilot {
        return json!({"model":cfg.model,"prompt":prompt,"items":items,"effort":cfg.reasoning_effort,
            "tools":[{"name":"bash","description":DESCRIPTION,"parameters":parameters}]});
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
            json!({"model":cfg.model,"instructions":prompt,"input":items,"stream":cfg.stream || plan,
                "store":false,"include":["reasoning.encrypted_content"],"prompt_cache_key":session,
                "tools":[{"type":"function","name":"bash","description":DESCRIPTION,"parameters":parameters}]})
        }
        Provider::OpenaiChat | Provider::Copilot => {
            let mut messages = vec![json!({"role":"system","content":prompt})];
            messages.extend_from_slice(items);
            json!({"model":cfg.model,"messages":messages,"stream":cfg.stream,
                "tools":[{"type":"function","function":{"name":"bash","description":DESCRIPTION,"parameters":parameters}}]})
        }
        Provider::Anthropic => {
            let mut messages: Vec<Value> = Vec::new();
            for item in items {
                if let Some(last) = messages
                    .last_mut()
                    .filter(|last| last["role"] == item["role"])
                    .and_then(|last| last["content"].as_array_mut())
                {
                    last.extend_from_slice(array(&item["content"]));
                } else {
                    messages.push(item.clone());
                }
            }
            json!({"model":cfg.model,"system":prompt,"messages":messages,"stream":cfg.stream,
                "max_tokens":cfg.max_output_tokens.unwrap_or(8192),
                "tools":[{"name":"bash","description":DESCRIPTION,"input_schema":parameters}]})
        }
    };
    if let Some(effort) = cfg.reasoning_effort.as_deref().filter(|e| *e != "none") {
        match cfg.provider {
            Provider::OpenaiResponses => body["reasoning"] = json!({"effort":effort}),
            Provider::OpenaiChat | Provider::Copilot => body["reasoning_effort"] = json!(effort),
            Provider::Anthropic => (),
        }
    }
    if let Some(tokens) = cfg.max_output_tokens.filter(|_| !plan) {
        match cfg.provider {
            Provider::OpenaiResponses => body["max_output_tokens"] = json!(tokens),
            Provider::OpenaiChat | Provider::Copilot => {
                body["max_completion_tokens"] = json!(tokens)
            }
            Provider::Anthropic => (),
        }
    }
    if cfg.auth == Auth::Google && cfg.provider == Provider::Anthropic {
        crate::vertex::wire_body(body)
    } else {
        body
    }
}

pub(crate) async fn send_copilot(home: &std::path::Path, body: Value) -> Result<Reply> {
    let reply = crate::copilot::invoke(home, "call", body, |_| {}).await?;
    if reply["refusal"].is_object() {
        bail!("Copilot declined the request");
    }
    if !reply["output"].is_object() {
        bail!("Copilot returned no assistant message");
    }
    decode(
        Provider::OpenaiChat,
        json!({"choices":[{"message":reply["output"],
        "finish_reason":if reply["status"] == "incomplete" { "length" } else { "stop" }}],"usage":reply["usage"]}),
    )
}

pub async fn send(
    http: &Client,
    cfg: &Config,
    credential: &Credential,
    body: &Value,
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
    let resp = req.send().await.context("send model request")?;
    let status = resp.status();
    let retry_after = retry_header(resp.headers());
    let sse = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));
    if !status.is_success() {
        let body = serde_json::from_slice(&bounded_body(resp).await?).unwrap_or(Value::Null);
        return Err(ApiError {
            status: status.as_u16(),
            body,
            retry_after,
        }
        .into());
    }
    if sse || (resp.headers().get("content-type").is_none() && body["stream"] == true) {
        let data = stream(resp, cfg.provider, retry_after).await?;
        decode(cfg.provider, data)
    } else {
        let data =
            serde_json::from_slice(&bounded_body(resp).await?).context("decode model response")?;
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
    fn push(&mut self, bytes: &[u8], mut event: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        self.pending.extend_from_slice(bytes);
        let mut start = 0;
        while let Some(end) = self.pending[start..]
            .iter()
            .position(|b| *b == b'\n')
            .map(|at| at + start)
        {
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
struct Assembly {
    output: BTreeMap<u64, Value>,
    tool_json: BTreeMap<u64, String>,
    message: Value,
    usage: Value,
    response: Option<Value>,
    complete: bool,
}

fn append(target: &mut Value, delta: &Value) {
    if let Some(delta) = delta.as_str() {
        let mut value = target.as_str().unwrap_or_default().to_owned();
        value.push_str(delta);
        *target = json!(value);
    }
}

impl Assembly {
    fn event(&mut self, provider: Provider, data: &[u8], retry_after: Option<f64>) -> Result<()> {
        if data == b"[DONE]" {
            if provider.transcript() == Provider::OpenaiChat {
                self.complete = true;
            }
            return Ok(());
        }
        let event: Value = serde_json::from_slice(data).context("invalid model stream event")?;
        let kind = event["type"].as_str().unwrap_or_default();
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
        match provider {
            Provider::OpenaiResponses => match kind {
                "response.output_item.done" => {
                    self.output.insert(idx, event["item"].clone());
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
                    if delta["reasoning_content"].is_string() {
                        append(
                            &mut self.message["reasoning_content"],
                            &delta["reasoning_content"],
                        );
                    }
                    for tool in array(&delta["tool_calls"]) {
                        let index = tool["index"].as_u64().unwrap_or(0);
                        let result = self
                            .output
                            .entry(index)
                            .or_insert_with(|| json!({"type":"function","function":{}}));
                        if tool["id"].is_string() {
                            result["id"] = tool["id"].clone();
                        }
                        append(&mut result["function"]["name"], &tool["function"]["name"]);
                        append(
                            &mut result["function"]["arguments"],
                            &tool["function"]["arguments"],
                        );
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
        Ok(())
    }

    fn finish(self, provider: Provider) -> Result<Value> {
        if !self.complete {
            bail!("model stream ended before completion");
        }
        let output: Vec<_> = self.output.into_values().collect();
        Ok(match provider {
            Provider::OpenaiResponses => {
                let mut response = self
                    .response
                    .filter(Value::is_object)
                    .context("missing completed response")?;
                if !output.is_empty() && array(&response["output"]).is_empty() {
                    response["output"] = json!(output);
                }
                response
            }
            Provider::OpenaiChat | Provider::Copilot => {
                let mut message = self.message;
                if !output.is_empty() {
                    message["tool_calls"] = json!(output);
                }
                json!({"choices":[{"message":message,"finish_reason":self.response}],"usage":self.usage})
            }
            Provider::Anthropic => {
                json!({"content":output,"usage":self.usage,"stop_reason":self.response})
            }
        })
    }
}

async fn stream(
    response: reqwest::Response,
    provider: Provider,
    retry_after: Option<f64>,
) -> Result<Value> {
    let mut sse = Sse::default();
    let mut assembly = Assembly::default();
    let mut stream = response.bytes_stream();
    let mut size = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        size += chunk.len();
        if size > MAX_RESPONSE {
            bail!("model stream exceeded 32 MB");
        }
        sse.push(&chunk, |event| assembly.event(provider, event, retry_after))?;
        if assembly.complete && provider != Provider::OpenaiChat {
            break;
        }
    }
    sse.push(b"\n\n", |event| {
        assembly.event(provider, event, retry_after)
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
        incomplete: false,
    };
    match provider {
        Provider::OpenaiResponses => {
            if data["status"] == "failed" {
                bail!("model reported a failed response");
            }
            reply.incomplete = data["status"] == "incomplete";
            for item in data["output"]
                .as_array()
                .context("missing Responses output")?
            {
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
            let message = &choice["message"];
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
            reply.items.push(message.clone());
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
