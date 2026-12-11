use super::{ApiError, MAX_RESPONSE, Reply, decode, retry_header};
use crate::{
    agent::Steering,
    auth::Credential,
    config::{Config, Provider},
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    time::Duration,
};
use tokio::time::{Instant, timeout_at};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        Error as WsError, Message, client::IntoClientRequest, protocol::WebSocketConfig,
    },
};

#[derive(Default)]
struct Chain {
    id: Option<String>,
    pending: VecDeque<usize>,
    accepted: Vec<usize>,
    consumed: Vec<usize>,
    sent: usize,
    items: BTreeMap<u64, Value>,
    output: Vec<Value>,
    last: Option<Value>,
    usage: Value,
    active: bool,
}

impl Chain {
    fn event(&mut self, event: Value, inbox: &Steering) -> Result<bool> {
        let kind = event["type"].as_str().unwrap_or_default();
        match kind {
            "response.steer.accepted" => {
                if let Some(index) = self.pending.pop_front() {
                    self.accepted.push(index);
                }
            }
            "response.steer.failed" => {
                self.pending.pop_front();
            }
            "response.created" => {
                ensure!(
                    !self.active || self.id.is_none(),
                    "unexpected concurrent WebSocket response"
                );
                if self.id.is_some() {
                    for index in self.accepted.drain(..) {
                        self.output.push(super::user_body(
                            Provider::OpenaiResponses,
                            &inbox.queued[index],
                            &[],
                        ));
                        self.consumed.push(index);
                    }
                }
                self.id = Some(
                    event["response"]["id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .context("WebSocket response has no ID")?
                        .into(),
                );
                self.items.clear();
                self.active = true;
            }
            "response.output_item.done" => {
                let index = event["output_index"]
                    .as_u64()
                    .unwrap_or(self.items.len() as u64);
                self.items.insert(index, event["item"].clone());
            }
            "response.completed" | "response.incomplete" => {
                let mut response = event["response"].clone();
                ensure!(response.is_object(), "invalid WebSocket response");
                if !self.items.is_empty() {
                    response["output"] = json!(
                        std::mem::take(&mut self.items)
                            .into_values()
                            .collect::<Vec<_>>()
                    );
                }
                let items = super::array(&response["output"]);
                self.output.extend_from_slice(items);
                let tool_calls = items.iter().any(|item| item["type"] == "function_call");
                add_usage(&mut self.usage, &response["usage"]);
                self.last = Some(response);
                self.active = false;
                if tool_calls {
                    return Ok(true);
                }
            }
            "error" | "response.failed" => {
                let status = event["status"]
                    .as_u64()
                    .and_then(|code| u16::try_from(code).ok());
                let body = if kind == "response.failed" {
                    event["response"].clone()
                } else {
                    event
                };
                let mut error = ApiError {
                    status: status.unwrap_or(200),
                    body,
                    retry_after: None,
                };
                if error.plan_limit() {
                    error.status = 429;
                }
                return Err(error.into());
            }
            _ => (),
        }
        Ok(!self.active
            && self.last.is_some()
            && self.pending.is_empty()
            && self.accepted.is_empty())
    }
}

fn add_usage(total: &mut Value, usage: &Value) {
    if let Some(n) = usage.as_u64() {
        *total = json!(total.as_u64().unwrap_or(0).saturating_add(n));
    } else if let Some(data) = usage.as_object() {
        for (key, value) in data {
            if value.is_number() || value.is_object() {
                add_usage(&mut total[key], value);
            }
        }
    }
}

pub async fn send(
    cfg: &Config,
    credential: &Credential,
    body: &Value,
    inbox: &mut Steering,
    mut on_delta: impl FnMut(&str),
) -> Result<Reply> {
    let endpoint = format!("{}/responses", cfg.api_base.trim_end_matches('/'));
    let mut url = reqwest::Url::parse(&endpoint)?;
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    url.set_scheme(scheme)
        .map_err(|_| anyhow::anyhow!("invalid WebSocket URL"))?;
    let mut request = url
        .as_str()
        .into_client_request()
        .context("build WebSocket request")?;
    if let Some(token) = &credential.token {
        let mut value = format!("Bearer {token}").parse::<reqwest::header::HeaderValue>()?;
        value.set_sensitive(true);
        request.headers_mut().insert("authorization", value);
    }
    if let Some(id) = body["prompt_cache_key"]
        .as_str()
        .and_then(|id| id.rsplit('-').next())
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
    {
        request
            .headers_mut()
            .insert("session_id", id.to_string().parse()?);
    }
    let start = Instant::now();
    let socket_config = WebSocketConfig::default()
        .max_message_size(Some(MAX_RESPONSE))
        .max_frame_size(Some(MAX_RESPONSE));
    let connected = timeout_at(
        start + Duration::from_secs(15),
        connect_async_with_config(request, Some(socket_config), false),
    )
    .await
    .context("WebSocket handshake timed out")?;
    let (mut ws, _) = connected.map_err(|error| match error {
        WsError::Http(response)
            if matches!(response.status().as_u16(), 401 | 408 | 429 | 500..=599) =>
        {
            let body = response
                .body()
                .as_ref()
                .and_then(|b| serde_json::from_slice(b).ok())
                .unwrap_or_default();
            ApiError {
                status: response.status().as_u16(),
                body,
                retry_after: retry_header(response.headers()),
            }
            .into()
        }
        _ => anyhow::anyhow!("WebSocket upgrade was not available"),
    })?;
    let mut body = body
        .as_object()
        .cloned()
        .context("invalid Responses request")?;
    body.remove("stream");
    body.insert("type".into(), json!("response.create"));
    ws.send(Message::Text(Value::Object(body).to_string().into()))
        .await
        .context("send WebSocket request")?;
    let mut chain = Chain::default();
    let mut size = 0_usize;
    let mut deadline = Instant::now() + Duration::from_secs(300);
    while Instant::now() < deadline {
        if chain.active {
            if let Some(id) = &chain.id {
                while chain.sent < inbox.queued.len() {
                    let index = chain.sent;
                    let command = json!({"type":"response.steer","previous_response_id":id,"input":inbox.queued[index]});
                    timeout_at(deadline, ws.send(Message::Text(command.to_string().into())))
                        .await??;
                    chain.pending.push_back(index);
                    chain.sent += 1;
                }
            }
        }
        let frame = tokio::select! {
            frame = ws.next() => frame,
            _ = inbox.receive(), if inbox.queued.len() < 32 => continue,
            _ = tokio::time::sleep_until(deadline) => break,
        };
        let Some(frame) = frame else {
            break;
        };
        let frame = frame.context("WebSocket model connection was interrupted")?;
        match frame {
            Message::Text(data) => {
                size += data.len();
                ensure!(
                    size <= MAX_RESPONSE,
                    "WebSocket model response exceeded 32 MB"
                );
                let data: Value =
                    serde_json::from_str(&data).context("invalid WebSocket model event")?;
                if data["type"] == "response.output_text.delta" {
                    if let Some(delta) = data["delta"].as_str() {
                        on_delta(delta);
                    }
                }
                if chain.event(data, inbox)? {
                    break;
                }
                deadline = Instant::now()
                    + if chain.last.is_some() && !chain.active {
                        Duration::from_secs(3)
                    } else {
                        Duration::from_secs(300)
                    };
            }
            Message::Ping(_) => ws.flush().await?,
            Message::Close(_) => break,
            _ => (),
        }
    }
    if chain.active {
        bail!("the WebSocket closed before the model finished");
    }
    let mut response = chain
        .last
        .context("the WebSocket did not return a model response")?;
    response["output"] = json!(chain.output);
    response["usage"] = chain.usage;
    let reply = decode(Provider::OpenaiResponses, response)?;
    inbox.consumed(&chain.consumed);
    Ok(reply)
}
