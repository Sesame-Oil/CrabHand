//! Turn orchestration shared by all front ends. Persistence, provider retries, and tool execution
//! are separate checkpoints to keep a retry from replaying effects that have already happened.

mod keepalive;
pub use crate::tool::UserShell;
use crate::{
    auth::{Kind, Store},
    context, hooks, instructions, progress,
    provider::{self, ApiError, Delta, Refusal, Reply, StreamInterrupted},
    session::{Session, now, private_dir},
    snapshots::{self, Pending},
    tool, usage,
};
use anyhow::{Context, Result, bail};
use keepalive::Keepalive;
use reqwest::Client;
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};

pub struct Agent {
    pub session: Session,
    pub store: Store,
    pub http: Client,
}

fn first_title(text: &str) -> String {
    let line = text.trim().lines().next().unwrap_or_default();
    if line.chars().nth(80).is_none() {
        return line.to_owned();
    }
    let mut short: String = line.chars().take(79).collect();
    if let Some(index) = short
        .rfind(' ')
        .filter(|i| short[..*i].chars().count() > 40)
    {
        short.truncate(index);
    }
    format!("{}…", short.trim_end_matches([' ', ',', ';', ':', '-']))
}

#[test]
fn fallback_title_is_a_single_line_with_a_word_or_unicode_boundary() {
    assert_eq!(first_title(" 안녕\nworld"), "안녕");
    assert_eq!(
        first_title(&"가".repeat(81)),
        format!("{}…", "가".repeat(79))
    );
    assert_eq!(
        first_title(&format!("{}: {}", "a".repeat(55), "b".repeat(60))),
        format!("{}…", "a".repeat(55))
    );
}

fn delta_event(delta: Delta<'_>) -> Value {
    match delta {
        Delta::Text(text) => json!({"type":"text_delta","text":text}),
        Delta::Reasoning(text) => json!({"type":"reasoning_delta","text":text}),
    }
}

#[derive(Default)]
pub struct Steering {
    rx: Option<tokio::sync::mpsc::Receiver<String>>,
    pub(crate) queued: Vec<String>,
    http_only: bool,
    pub questions: Option<crate::questions::Questions>,
}

impl Steering {
    pub fn channel(
        config: &crate::config::Config,
    ) -> (Option<tokio::sync::mpsc::Sender<String>>, Self) {
        if config.can_steer() {
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            (
                Some(tx),
                Self {
                    rx: Some(rx),
                    ..Self::default()
                },
            )
        } else {
            (None, Self::default())
        }
    }

    pub fn interactive(
        config: &crate::config::Config,
    ) -> (tokio::sync::mpsc::Sender<String>, Self) {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        (
            tx,
            Self {
                rx: Some(rx),
                http_only: !config.can_steer(),
                ..Self::default()
            },
        )
    }

    pub(crate) async fn receive(&mut self) {
        let Some(rx) = &mut self.rx else {
            std::future::pending().await
        };
        if let Some(text) = rx.recv().await {
            self.queued.push(text);
        } else {
            self.rx = None;
        }
    }

    fn drain(&mut self) {
        if let Some(rx) = &mut self.rx {
            while let Ok(text) = rx.try_recv() {
                self.queued.push(text);
            }
        }
    }

    fn close(&mut self) {
        if let Some(rx) = &mut self.rx {
            rx.close();
        }
        self.drain();
    }

    pub(crate) fn consumed(&mut self, used: &[usize]) {
        self.queued = std::mem::take(&mut self.queued)
            .into_iter()
            .enumerate()
            .filter_map(|(index, text)| (!used.contains(&index)).then_some(text))
            .collect();
    }

    fn save(&mut self, session: &mut Session) -> Result<()> {
        self.drain();
        if !self.queued.is_empty() {
            session.items.extend(
                self.queued
                    .drain(..)
                    .map(|text| provider::user_body(session.config.provider, &text, &[])),
            );
            session.save()?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct TurnSnapshot {
    ready: Option<tokio::task::JoinHandle<Result<Pending>>>,
    pending: Option<Pending>,
}

impl TurnSnapshot {
    async fn end_turn(&mut self) {
        // Bash already awaited its baseline before writing. With no Bash there is no
        // file delta to journal. Join cancellation before releasing the turn lease.
        if let Some(task) = self.ready.take() {
            task.abort();
            let _ = task.await;
        }
    }

    async fn wait(&mut self, event: &mut impl FnMut(Value)) {
        if let Some(ready) = &mut self.ready {
            match ready.await {
                Ok(Ok(pending)) => self.pending = Some(pending),
                Ok(Err(error)) => {
                    event(json!({"type":"snapshot_error","message":error.to_string()}))
                }
                Err(error) => event(json!({"type":"snapshot_error","message":error.to_string()})),
            }
            self.ready = None;
        }
    }
}

impl Drop for TurnSnapshot {
    fn drop(&mut self) {
        if let Some(task) = &self.ready {
            task.abort();
        }
    }
}

fn content_schema_error(message: &str) -> bool {
    if ![
        "missing field",
        "invalid type",
        "unknown variant",
        "unknown field",
    ]
    .iter()
    .any(|diagnostic| message.contains(diagnostic))
    {
        return false;
    }
    message
        .split(|c: char| !c.is_ascii_alphanumeric() && !"._[]".contains(c))
        .any(|field| {
            let Some(path) = field
                .strip_prefix("messages")
                .or_else(|| field.strip_prefix("input"))
            else {
                return false;
            };
            let path = path.strip_suffix(".content").unwrap_or(path);
            path.strip_prefix('.')
                .or_else(|| path.strip_prefix('[')?.strip_suffix(']'))
                .is_some_and(|index| !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
        })
}

#[test]
fn schema_rejection_is_specific_to_message_content() {
    assert!(content_schema_error(
        "messages[4]: unknown variant `unsupported_attachment`"
    ));
    assert!(content_schema_error("input.0.content: missing field `url`"));
    assert!(!content_schema_error(
        "messages[0].tools: unknown field `name`"
    ));
    assert!(!content_schema_error("input[0]: too long"));
}

impl Agent {
    pub fn shell_note(command: &str, result: &str) -> String {
        format!("[harness] The user ran this shell command:\n{command}\n\n{result}")
    }

    pub fn record_shell(&mut self, note: &str) -> Result<()> {
        self.session.reload_items()?;
        self.session
            .items
            .push(provider::note(self.session.config.provider, note));
        self.session.save()
    }

    pub async fn shell(&mut self, command: &str, share: bool) -> Result<String> {
        let result = UserShell::new(&self.session).run(command, |_| {}).await?;
        if share {
            self.record_shell(&Self::shell_note(command, &result))?;
        }
        Ok(result)
    }

    pub async fn run(
        &mut self,
        input: Option<(&str, &[PathBuf])>,
        event: impl FnMut(Value),
    ) -> Result<String> {
        self.run_with_cancel(input, event, async {
            tokio::signal::ctrl_c().await.context("listen for Ctrl-C")
        })
        .await
    }

    pub async fn run_with_cancel(
        &mut self,
        input: Option<(&str, &[PathBuf])>,
        event: impl FnMut(Value),
        cancelled: impl std::future::Future<Output = Result<()>>,
    ) -> Result<String> {
        self.run_steerable(input, event, cancelled, Steering::default())
            .await
    }

    pub async fn run_steerable(
        &mut self,
        input: Option<(&str, &[PathBuf])>,
        event: impl FnMut(Value),
        cancelled: impl std::future::Future<Output = Result<()>>,
        steering: Steering,
    ) -> Result<String> {
        let input = if let Some((text, images)) = input {
            let cfg = &self.session.config;
            let item = if images.is_empty() {
                provider::user_body(cfg.provider, text, &[])
            } else {
                let (provider, limit) = (cfg.provider, cfg.image_budget());
                let paths = images.to_vec();
                let message = text.to_owned();
                tokio::task::spawn_blocking(move || {
                    provider::user(provider, &message, &paths, Some(limit))
                })
                .await??
            };
            Some((text, item))
        } else {
            None
        };
        self.run_item_with_steering(input, event, cancelled, steering)
            .await
    }

    pub async fn run_item(
        &mut self,
        input: Option<(&str, Value)>,
        event: impl FnMut(Value),
        cancelled: impl std::future::Future<Output = Result<()>>,
    ) -> Result<String> {
        self.run_item_with_steering(input, event, cancelled, Steering::default())
            .await
    }

    pub async fn run_item_with_steering(
        &mut self,
        input: Option<(&str, Value)>,
        mut event: impl FnMut(Value),
        cancelled: impl std::future::Future<Output = Result<()>>,
        mut steering: Steering,
    ) -> Result<String> {
        let cfg = self.session.config.clone();
        let changed = self.session.reload_with_counts()?.or_else(|| {
            self.session
                .transcript_backup
                .as_ref()
                .map(|old| (old.len(), self.session.items.len()))
        });
        provider::repair(cfg.provider, &mut self.session.items);
        let first = self.session.items.is_empty() && self.session.info.calls == 0;
        let label = input
            .as_ref()
            .map(|(text, _)| text.lines().next().unwrap_or(text))
            .unwrap_or("retry")
            .chars()
            .take(100)
            .collect::<String>();
        if let Some((text, mut user)) = input {
            if first {
                let context = instructions::context_block(
                    self.session.home(),
                    &self.session.info.cwd,
                    cfg.trusted,
                    cfg.runtime.instruction_fallbacks.as_deref(),
                    &self.session.acp_mcp_names,
                )?;
                instructions::prepend(&mut user, &context);
            }
            if let Some(backup) = &mut self.session.transcript_backup {
                backup.push(user.clone());
            }
            self.session.items.push(user);
            if self.session.info.title.is_none() {
                self.session.info.title = Some(first_title(text));
            }
        } else if !self.session.info.unfinished {
            bail!("this session has no unfinished turn");
        }
        // Save the pending turn before any provider call so an interruption leaves something to resume.
        self.session.info.unfinished = true;
        self.session.info.status = "running".into();
        self.session.save()?;
        event(json!({"type":"session", "id":self.session.info.id}));
        if let Some((before, after)) = changed {
            event(
                json!({"type":"context_edit","before":before,"after":after,"when":"between turns"}),
            );
        }
        let lease = match snapshots::TurnLease::start(&self.session) {
            Ok(lease) => Some(lease),
            Err(error) => {
                if cfg.snapshots {
                    event(json!({"type":"snapshot_error",
                            "message":format!("Could not prepare file checkpoint: {error}")}));
                }
                None
            }
        };
        if first {
            hooks::run(&self.session, "on_session_start", Value::Null).await;
        }
        let mut snapshot = TurnSnapshot::default();
        if cfg.snapshots
            && let Some(lease) = &lease
        {
            let checkpoint = lease
                .reliable()
                .and_then(|()| Pending::prepare(&self.session, &label));
            match checkpoint {
                Ok(prepare) => {
                    snapshot.ready = Some(tokio::spawn(async move {
                        tokio::time::timeout(Duration::from_secs(40), prepare)
                            .await
                            .context("file checkpoint timed out")?
                    }))
                }
                Err(error) => event(json!({"type":"snapshot_error","message":error.to_string()})),
            }
        }
        let mut partial = String::new();
        let mut stopped = false;
        let mut relay = |item: Value| {
            match item["type"].as_str() {
                Some("text_delta") => partial.push_str(item["text"].as_str().unwrap_or_default()),
                Some("model_call" | "retry" | "text" | "tool_start") => partial.clear(),
                _ => (),
            }
            event(item);
        };
        let mut charges = Vec::new();
        let result = tokio::select! {
            result = self.turn(&mut relay, &mut snapshot, &mut steering, &mut charges) => result,
            interrupted = cancelled => match interrupted {
                Ok(()) => {
                    stopped = true;
                    Err(anyhow::anyhow!("interrupted by user"))
                }
                Err(error) => Err(error),
            },
        };
        self.record_refreshes(&mut charges)?;
        if stopped && !partial.trim().is_empty() {
            let text = partial.trim();
            let reply = match cfg.provider {
                crate::config::Provider::OpenaiResponses => {
                    json!({"type":"message", "role":"assistant",
                    "content":[{"type":"output_text","text":text}]})
                }
                crate::config::Provider::Anthropic => json!({"role":"assistant",
                    "content":[{"type":"text","text":text}]}),
                _ => json!({"role":"assistant", "content":text}),
            };
            if let Some(previous) = &mut self.session.transcript_backup {
                previous.push(reply.clone());
            }
            self.session.items.push(reply);
        }
        steering.close();
        snapshot.end_turn().await;
        if let Some(snapshot) = snapshot.pending.take() {
            match tokio::time::timeout(
                Duration::from_secs(40),
                snapshot.finish_turn(&self.session, lease.as_ref()),
            )
            .await
            {
                Ok(Ok(Some(id))) => event(json!({"type":"snapshot", "id":id})),
                Ok(Ok(None)) => (),
                Ok(Err(error)) => {
                    event(json!({"type":"snapshot_error", "message":error.to_string()}))
                }
                Err(_) => {
                    event(json!({"type":"snapshot_error", "message":"File checkpoint timed out"}))
                }
            }
        }
        let api_error = result
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<ApiError>());
        let usage_limit = api_error.is_some_and(ApiError::plan_limit);
        let context_full = api_error.is_some_and(ApiError::context_full);
        let refused = result.as_ref().is_err_and(|e| e.is::<Refusal>());
        let cost_limit = result.as_ref().is_err_and(|e| e.is::<CostLimit>());
        self.session.info.status = if result.is_ok() {
            "done"
        } else if stopped {
            "interrupted"
        } else if usage_limit {
            "stopped_usage_limit"
        } else if context_full {
            "context_full"
        } else if refused {
            "stopped_refusal"
        } else if cost_limit {
            "stopped_max_cost"
        } else {
            "error"
        }
        .into();
        provider::repair(cfg.provider, &mut self.session.items);
        let waiting_message = !steering.queued.is_empty();
        steering.save(&mut self.session)?;
        self.session.info.unfinished =
            (result.is_err() && !refused && !cost_limit) || waiting_message;
        self.session.save()?;
        hooks::run(
            &self.session,
            "post_turn",
            json!({
                "status": self.session.info.status, "summary":result.as_ref().ok(),
            }),
        )
        .await;
        if context_full {
            return result.context(
                "context window is full; inspect or trim the session with `crabhand context`",
            );
        }
        result
    }

    fn record_refreshes(&mut self, charges: &mut Vec<Value>) -> Result<()> {
        for raw in charges.drain(..) {
            let used = usage::record(&mut self.session, &raw);
            self.session
                .trace(&json!({"type":"cache_keepalive", "accounting":used,"time":now()}))?;
        }
        Ok(())
    }

    async fn turn(
        &mut self,
        event: &mut impl FnMut(Value),
        snapshot: &mut TurnSnapshot,
        steering: &mut Steering,
        charges: &mut Vec<Value>,
    ) -> Result<String> {
        let cfg = self.session.config.clone();
        let logs = self.session.dir.join("outputs");
        let mut text = String::new();
        let mut empty_replies = 0;
        let mut compacted_for_overflow = false;
        let mut progress = cfg
            .runtime
            .progress_updates
            .unwrap_or(false)
            .then(progress::Reminder::new);
        let max_turns = cfg.max_turns.unwrap_or(usize::MAX);
        for _ in 0..max_turns {
            self.observe_edit("before the call", event)?;
            self.check_cost()?;
            if !compacted_for_overflow {
                self.compact(false, event).await?;
            }
            self.check_cost()?;
            if let Some(note) = progress.as_mut().and_then(progress::Reminder::note) {
                self.session.items.push(provider::note(cfg.provider, note));
                self.session.save()?;
            }
            self.session.info.calls += 1;
            let turn = self.session.info.calls;
            let (mut reply, mut keepalive) =
                match self.model_call(turn, event, steering, None).await {
                    Ok(reply) => reply,
                    Err(error)
                        if !compacted_for_overflow
                            && error
                                .downcast_ref::<ApiError>()
                                .is_some_and(ApiError::context_full) =>
                    {
                        if self.compact(true, event).await? {
                            compacted_for_overflow = true;
                            continue;
                        }
                        return Err(error);
                    }
                    Err(error) => {
                        if let Some(api) = error.downcast_ref::<ApiError>() {
                            if self.recover(api, event)? {
                                continue;
                            }
                        }
                        return Err(error);
                    }
                };
            compacted_for_overflow = false;
            reply.prune_history(&mut self.session.items);
            self.session.transcript_backup = None;
            let used = usage::record(&mut self.session, &reply.usage);
            self.session
                .trace(&json!({"type":"response","call":turn,"model":cfg.model,
                "output":reply.items,"usage":reply.usage,"accounting":used,"time":now()}))?;
            if reply.calls.is_empty() && reply.text.trim().is_empty() && !reply.incomplete {
                empty_replies += 1;
                self.session.items.extend(
                    reply
                        .items
                        .into_iter()
                        .filter(|item| item["role"] == "user"),
                );
                self.session.save()?;
                if empty_replies >= 3 {
                    bail!(
                        "the model returned no assistant text or tool calls in 3 consecutive responses"
                    );
                }
                event(
                    json!({"type":"retry","layer":"empty","reason":"the model sent an empty reply",
                    "wait_s":0.2,"retry_at":now()+0.2,"attempt":empty_replies,"max_retries":2,"status":null}),
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            empty_replies = 0;
            if let Some(progress) = progress.as_mut() {
                progress.observe(&reply.text);
            }
            if cfg.request.keep_reasoning_items == Some(false) {
                provider::strip_reasoning(cfg.provider, &mut reply.items);
            }
            if !reply.text.is_empty() {
                event(json!({"type":"text", "text":reply.text}));
                text = reply.text;
            }
            let response_start = self.session.items.len();
            self.session.items.extend(reply.items);
            self.session.save()?;
            // Checkpoint preparation may overlap the model call, but Bash must not write before the baseline is
            // captured.
            for (index, call) in reply.calls.iter().enumerate() {
                if call.name == crate::questions::NAME
                    && let Some(questions) = &steering.questions
                {
                    let answer = questions.ask(&call.args, event).await;
                    let output = provider::tool_result(cfg.provider, &call.id, &answer);
                    self.session.items.push(output);
                    self.session.save()?;
                    continue;
                }
                if call.name == "bash" {
                    snapshot.wait(event).await;
                }
                private_dir(&logs)?;
                let path = logs.join(format!("{turn}-{}.txt", index + 1));
                self.session.info.tool_calls += 1;
                event(json!({"type":"tool_start", "name":call.name, "args":call.args}));
                let result = {
                    let command = tool::run(call, &self.session, &path, |text| {
                        event(json!({"type":"tool_output","text":text}))
                    });
                    if let Some(plan) = keepalive.as_mut() {
                        tokio::pin!(command);
                        tokio::select! {
                            biased;
                            result = &mut command => result,
                            _ = plan.refresh(&self.session, &self.http, charges) => command.await,
                        }
                    } else {
                        command.await
                    }
                };
                self.record_refreshes(charges)?;
                self.observe_edit("mid-turn", event)?;
                let output = provider::tool_result(cfg.provider, &call.id, &result);
                if let Some(previous) = &mut self.session.transcript_backup {
                    previous.push(output.clone());
                }
                self.session.items.push(output);
                self.session.save()?;
                event(
                    json!({"type":"tool_end", "name":call.name, "args":call.args, "result":result,
                    "output_file":path}),
                );
            }
            if cfg.runtime.status_line.unwrap_or(true) {
                let totals = &self.session.info.usage;
                let elapsed = (now() - self.session.info.created).max(0.0) / 60.0;
                let context = self
                    .session
                    .context_window()
                    .map(|window| format!(" / {}", grouped(window as u64)))
                    .unwrap_or_default();
                let cost = if totals.unpriced_calls == 0 {
                    format!(" | ${:.2}", totals.cost_usd)
                } else {
                    String::new()
                };
                let mut occupied = reply.imported_tokens.unwrap_or(used.input_tokens);
                if cfg.provider == crate::config::Provider::Copilot && !reply.calls.is_empty() {
                    // Newly produced tool results enter the next disposable SDK session, not this bill.
                    if let Some(new) = self.session.items.get(response_start..) {
                        occupied = occupied.saturating_add(context::estimate(new) as u64);
                    }
                }
                let note = format!(
                    "[harness] turn {turn} | context {}{context} tokens | total in {} (cached {}) \
                    out {}{cost} | {elapsed:.1} min elapsed",
                    grouped(occupied),
                    grouped(totals.input_tokens),
                    grouped(totals.cached_tokens),
                    grouped(totals.output_tokens)
                );
                self.session.items.push(provider::note(cfg.provider, &note));
                self.session.save()?;
            }
            if reply.calls.is_empty() && !reply.incomplete {
                steering.drain();
                if steering.queued.is_empty() {
                    self.session.accept_items()?;
                    return Ok(text);
                }
            }
        }
        bail!("max_turns={max_turns} reached")
    }

    fn check_cost(&self) -> Result<()> {
        if let Some(cap) = self
            .session
            .config
            .runtime
            .max_cost_usd
            .filter(|cap| *cap > 0.0)
        {
            let used = &self.session.info.usage;
            if used.unpriced_calls > 0 {
                return Err(CostLimit::Unknown.into());
            }
            if used.cost_usd >= cap {
                return Err(CostLimit::Reached(cap).into());
            }
        }
        Ok(())
    }

    fn observe_edit(&mut self, when: &str, event: &mut impl FnMut(Value)) -> Result<()> {
        if let Some((before, after)) = self.session.reload_with_counts()? {
            if crate::image_blobs::capture(&mut self.session)? {
                self.session.save()?;
            }
            event(json!({"type":"context_edit","before":before,"after":after,"when":when}));
        }
        Ok(())
    }

    fn recover(&mut self, error: &ApiError, event: &mut impl FnMut(Value)) -> Result<bool> {
        if !matches!(error.status, 200 | 400 | 422) {
            return Ok(false);
        }
        let message = error.body.to_string().to_ascii_lowercase();
        let before = self.session.items.len();
        let content_error = error.status == 422 && content_schema_error(&message);
        let image_rejected = message.contains("invalid_image")
            || message.contains("invalid image")
            || message.contains("input_image image_url normalization error")
            || (message.contains("image data")
                && (message.contains("decode") || message.contains("invalid")))
            || (error.status != 200
                && message
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|word| matches!(word, "image" | "vision" | "multimodal")));
        let (kind, reason) = if (content_error
            || [
                "transcript",
                "tool_call",
                "tool use",
                "tool_result",
                "invalid message",
            ]
            .iter()
            .any(|key| message.contains(key)))
            && self.session.transcript_backup.is_some()
        {
            self.session.items = self
                .session
                .transcript_backup
                .take()
                .expect("transcript backup exists");
            provider::repair(self.session.config.provider, &mut self.session.items);
            (
                "transcript_revert",
                "the provider rejected an edited transcript; restored the last accepted history",
            )
        } else if image_rejected && provider::strip_images(&mut self.session.items) {
            (
                "image_strip",
                "the provider rejected an attachment; removed image parts",
            )
        } else if error.status == 400
            && !message.contains("effort")
            && ["reasoning", "encrypted", "thinking", "signature", "thought"]
                .iter()
                .any(|key| message.contains(key))
            && provider::strip_reasoning(self.session.config.provider, &mut self.session.items)
        {
            (
                "reasoning_strip",
                "the provider rejected earlier reasoning; removed reasoning parts",
            )
        } else {
            return Ok(false);
        };
        self.session.items.push(provider::note(
            self.session.config.provider,
            &format!("[harness] {reason}."),
        ));
        self.session.save()?;
        self.session.trace(&json!({"type":kind,"message":reason}))?;
        event(json!({"type":"context_edit","reason":kind,"before":before,
            "after":self.session.items.len(),"when":"provider recovery"}));
        Ok(true)
    }

    async fn compact(&mut self, overflow: bool, event: &mut impl FnMut(Value)) -> Result<bool> {
        let cfg = &self.session.config;
        let options = cfg.runtime.compaction.clone().unwrap_or_default();
        let (limit, keep) = options.limits(&self.session);
        let before = context::estimate(&self.session.items)
            + self.session.prompt.chars().count().div_ceil(4);
        if !overflow && limit.is_none_or(|limit| before <= limit) {
            return Ok(false);
        }
        let Some(cut) = context::prepare(&self.session, keep) else {
            return Ok(false);
        };
        let original = self.session.items.clone();
        let input = context::summary_input(&original[..cut]);
        let items = [provider::user_body(cfg.provider, &input, &[])];
        let cap =
            cfg.max_output_tokens
                .unwrap_or(16_384)
                .min(self.session.context_window().map_or(u64::MAX, |window| {
                    window.saturating_sub(
                        context::estimate(&items)
                            + context::SUMMARY_SYSTEM.len().div_ceil(4)
                            + 1_024,
                    ) as u64
                }));
        if cap < 256 {
            event(
                json!({"type":"compaction_failed","error":"not enough context space to generate a summary"}),
            );
            return Ok(false);
        }
        let reason = if overflow {
            "overflow"
        } else if options.enabled {
            "threshold"
        } else {
            "fallback"
        };
        event(json!({"type":"compaction_start","tokens_before":before,"reason":reason}));
        self.session.info.calls += 1;
        let turn = self.session.info.calls;
        let mut steering = Steering::default();
        let result = self
            .model_call(turn, event, &mut steering, Some((&items, cap)))
            .await;
        let reply = match result {
            Ok((reply, _))
                if reply.calls.is_empty() && !reply.incomplete && !reply.text.trim().is_empty() =>
            {
                reply
            }
            _ => {
                event(
                    json!({"type":"compaction_failed","error":"could not obtain a complete summary"}),
                );
                return Ok(false);
            }
        };
        match context::compact(&mut self.session, cut, &reply.text, &original) {
            Ok(mut result) => {
                result["type"] = json!("compaction");
                result["reason"] = json!(reason);
                result["tokens_before"] = json!(before);
                result["estimated_tokens_after"] = result["estimated_input_tokens"].clone();
                result["old_items"] = json!(original.len());
                result["new_items"] = json!(self.session.items.len());
                result["fallback"] = json!(!options.enabled);
                event(result);
                Ok(true)
            }
            Err(error) => {
                event(json!({"type":"compaction_failed","error":error.to_string()}));
                Ok(false)
            }
        }
    }

    async fn model_call(
        &mut self,
        turn: usize,
        event: &mut impl FnMut(Value),
        steering: &mut Steering,
        summary: Option<(&[Value], u64)>,
    ) -> Result<(Reply, Option<Keepalive>)> {
        let mut cfg = self.session.config.clone();
        if let Some((_, cap)) = summary {
            cfg.max_output_tokens = Some(cap);
            for key in [
                "tools",
                "tool_choice",
                "parallel_tool_calls",
                "messages",
                "input",
                "system",
                "instructions",
                "max_tokens",
                "max_completion_tokens",
                "max_output_tokens",
                "response_format",
                "text",
            ] {
                cfg.request.request_extra.remove(key);
            }
        }
        let mut refreshed = false;
        let mut force_refresh = false;
        let mut regular = 0_u32;
        let mut streams = 0_u32;
        let mut lost_connections = 0_u32;
        let mut without_stream_options = false;
        let mut usage_waited = 0.0;
        let mut total_waited = 0.0;
        let mut usage_retries = 0;
        let mut initial_auth = None;
        loop {
            self.check_cost()?;
            steering.save(&mut self.session)?;
            let credential = self.store.credential(&cfg, force_refresh).await?;
            force_refresh = false;
            let identity = (credential.kind, credential.subject.as_deref());
            let first =
                initial_auth.get_or_insert_with(|| (identity.0, identity.1.map(str::to_owned)));
            if (first.0, first.1.as_deref()) != identity {
                bail!(
                    "authentication method or account changed during retry; resume the session manually"
                );
            }
            let (items, prompt) = summary.map_or(
                (self.session.items.as_slice(), self.session.prompt.as_str()),
                |(items, _)| (items, context::SUMMARY_SYSTEM),
            );
            let interactive_prompt = (summary.is_none()
                && cfg.runtime.progress_updates == Some(true))
            .then(|| format!("{prompt}{}", progress::PROMPT));
            let prompt = interactive_prompt.as_deref().unwrap_or(prompt);
            let mut body = provider::request(
                &cfg,
                items,
                prompt,
                &self.session.info.id,
                credential.kind == Kind::Chatgpt,
            );
            if summary.is_none() && steering.questions.is_some() {
                crate::questions::advertise(cfg.provider, &mut body);
            }
            if summary.is_some() {
                if let Some(fields) = body.as_object_mut() {
                    fields.remove("tool_choice");
                    fields.insert("tools".into(), json!([]));
                }
            }
            if without_stream_options {
                if let Some(fields) = body.as_object_mut() {
                    fields.remove("stream_options");
                }
            }
            let compact = crate::image_blobs::prepare_request(&self.session.dir, &mut body);
            self.session.trace_body(
                turn,
                &body,
                if summary.is_some() {
                    "compaction"
                } else {
                    "turn"
                },
                compact.as_ref(),
            )?;
            if summary.is_none() {
                event(json!({"type":"model_call", "turn":turn}));
            }
            let mut relay = |delta: Delta<'_>| {
                if summary.is_none() {
                    event(delta_event(delta));
                }
            };
            let started = tokio::time::Instant::now();
            let transport = if !steering.http_only && steering.rx.is_some() {
                match provider::ws::send(&cfg, &credential, &body, steering, &mut relay).await {
                    Err(error)
                        if !error.is::<ApiError>()
                            && !error.is::<Refusal>()
                            && !error.is::<StreamInterrupted>() =>
                    {
                        steering.http_only = true;
                        event(
                            json!({"type":"transport_fallback","reason":"WebSocket unavailable; continuing over HTTP"}),
                        );
                        continue;
                    }
                    result => result,
                }
            } else if cfg.provider == crate::config::Provider::Copilot {
                let home = self
                    .session
                    .dir
                    .parent()
                    .and_then(std::path::Path::parent)
                    .context("missing Freehand home")?;
                provider::send_copilot(home, body.clone(), &mut relay).await
            } else {
                provider::send(
                    &self.http,
                    &cfg,
                    &credential,
                    &body,
                    &self.session.info.id,
                    &mut relay,
                )
                .await
            };
            let error = match transport {
                Ok(reply) => {
                    if let Some(limit) = reply.prompt_limit {
                        self.session.record_copilot_window(limit);
                    }
                    if reply.exhausted {
                        reply.prune_history(&mut self.session.items);
                        let used = usage::record(&mut self.session, &reply.usage);
                        self.session.trace(&json!({"type":"response","call":turn,"model":cfg.model,
                            "output":[],"usage":reply.usage,"accounting":used,"time":now(),"context_full":true}))?;
                        self.session.save()?;
                        return Err(ApiError {
                            status: 200,
                            body: json!({"code":"context_window_exceeded"}),
                            retry_after: None,
                        }
                        .into());
                    }
                    if summary.is_some() {
                        let used = usage::record(&mut self.session, &reply.usage);
                        self.session.trace(
                            &json!({"type":"response","call":turn,"purpose":"compaction",
                            "output":reply.items,"usage":reply.usage,"model":cfg.model,"accounting":used,"time":now()}),
                        )?;
                        self.session.save()?;
                    }
                    let keepalive = if summary.is_none() && !reply.calls.is_empty() {
                        Keepalive::new(&self.session, body, credential, started, &reply.usage)
                    } else {
                        None
                    };
                    return Ok((reply, keepalive));
                }
                Err(error) => error,
            };
            self.session
                .trace(&json!({"type":"error", "call":turn, "message":error.to_string()}))?;
            let api = error.downcast_ref::<ApiError>();
            if api.is_some_and(|e| {
                e.context_full()
                    || e.status == 402
                    || matches!(
                        e.code(),
                        Some(
                            "invalid_prompt"
                                | "credit_balance_exhausted"
                                | "insufficient_quota"
                                | "quota_exceeded"
                                | "billing_hard_limit_reached"
                        )
                    )
            }) {
                return Err(error);
            }
            if !without_stream_options
                && body.get("stream_options").is_some()
                && api.is_some_and(|api| {
                    api.status == 400 && api.body.to_string().contains("stream_options")
                })
            {
                without_stream_options = true;
                continue;
            }
            if api.is_some_and(|e| e.status == 401)
                && credential.kind == Kind::None
                && cfg.api_key_env.is_empty()
            {
                bail!(
                    "HTTP 401: the server asked for an API key and none was sent. Name one with --api-key-env."
                );
            }
            if api.is_some_and(|e| e.status == 401)
                && matches!(credential.kind, Kind::Chatgpt | Kind::Google)
                && !refreshed
            {
                force_refresh = true;
                refreshed = true;
                continue;
            }
            // Wait for subscription limits separately from ordinary retryable HTTP errors or API-key quota failures.
            if let Some(limit) = api.filter(|e| e.plan_limit()) {
                if limit.status == 429
                    && credential.kind == Kind::Chatgpt
                    && cfg.auto_resume_usage_limit
                {
                    if let Some(wait) =
                        usage::plan(limit, now(), usage_waited, total_waited, cfg.retry_budget_s)
                    {
                        usage_retries += 1;
                        self.session.info.status = "waiting_usage_limit".into();
                        self.session.save()?;
                        event(
                            json!({"type":"retry", "layer":"usage_limit", "reason":"ChatGPT plan usage limit reached",
                            "wait_s":wait.seconds, "retry_at":now()+wait.seconds, "scheduled":wait.scheduled,
                            "attempt":usage_retries,"status":429}),
                        );
                        tokio::time::sleep(Duration::from_secs_f64(wait.seconds)).await;
                        usage_waited += wait.seconds;
                        total_waited += wait.seconds;
                        self.session.info.status = "running".into();
                        continue;
                    }
                }
                return Err(error);
            }
            let req_error = error.downcast_ref::<reqwest::Error>();
            let stream_failure = error.is::<StreamInterrupted>()
                || api.is_some_and(|e| {
                    e.status == 200
                        && !matches!(
                            e.code(),
                            Some("server_overloaded" | "policy_capacity_unavailable")
                        )
                });
            let request_failure = api.is_some_and(|e| {
                matches!(e.status, 408 | 409 | 500..=599)
                    || e.status == 429
                        && (e.retry_after.is_some()
                            || matches!(e.code(), Some("rate_limit_exceeded" | "rate_limit_error")))
            }) || req_error
                .is_some_and(|e| e.is_timeout() || e.is_connect() || e.is_body());
            let is_remote = reqwest::Url::parse(&cfg.api_base).ok().is_some_and(|url| {
                url.host_str().is_some_and(|host| {
                    !host.eq_ignore_ascii_case("localhost")
                        && !host
                            .trim_matches(['[', ']'])
                            .parse::<std::net::IpAddr>()
                            .is_ok_and(|address| address.is_loopback())
                })
            });
            let has_lost_connection = is_remote
                && cfg.retry.unbounded_connection_retries.unwrap_or(true)
                && req_error.is_some_and(|e| e.is_connect() && !e.is_timeout());
            let (layer, used, limit) = if stream_failure {
                (
                    "stream",
                    &mut streams,
                    Some(cfg.retry.stream_max_retries.unwrap_or(5).min(100)),
                )
            } else if request_failure
                && regular < cfg.retry.request_max_retries.unwrap_or(4).min(100)
            {
                (
                    "request",
                    &mut regular,
                    Some(cfg.retry.request_max_retries.unwrap_or(4).min(100)),
                )
            } else if has_lost_connection {
                ("connection", &mut lost_connections, None)
            } else {
                return Err(error);
            };
            if limit.is_some_and(|limit| *used >= limit) {
                return Err(error);
            }
            let wait = api.and_then(|error| error.retry_after).unwrap_or_else(|| {
                if layer == "connection" {
                    (5.0 * 2_f64.powi((*used).min(4) as i32)).min(60.0)
                } else {
                    (0.2 * 2_f64.powi((*used).min(10) as i32)).min(60.0)
                }
            });
            if wait > 24.0 * 3600.0
                || cfg
                    .retry_budget_s
                    .is_some_and(|budget| wait + total_waited > budget)
            {
                return Err(error);
            }
            *used = used.saturating_add(1);
            event(
                json!({"type":"retry", "layer":layer, "reason":error.to_string(), "wait_s":wait,
                "retry_at":now()+wait,"attempt":*used,"max_retries":limit,
                "status":error.downcast_ref::<ApiError>().map(|api| api.status),
                "waiting_for_network":layer=="connection"}),
            );
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
            total_waited += wait;
        }
    }
}

#[derive(Debug)]
enum CostLimit {
    Reached(f64),
    Unknown,
}
impl std::fmt::Display for CostLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reached(cap) => write!(f, "max_cost_usd={cap} reached"),
            Self::Unknown => f.write_str("cannot enforce max_cost_usd: past spending is unknown"),
        }
    }
}
impl std::error::Error for CostLimit {}

fn grouped(value: u64) -> String {
    let value = value.to_string();
    let mut out = String::new();
    for (index, digit) in value.chars().enumerate() {
        if index > 0 && (value.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Settings};
    use axum::{
        Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::post,
    };
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn text_only_turn_cancels_unneeded_baseline() {
        let mut snapshot = TurnSnapshot {
            ready: Some(tokio::spawn(std::future::pending())),
            pending: None,
        };
        tokio::time::timeout(Duration::from_secs(1), snapshot.end_turn())
            .await
            .unwrap();
        assert!(snapshot.ready.is_none());
    }

    #[tokio::test]
    async fn unknown_cost_and_invalid_prompt_do_not_retry() {
        let home = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(0));
        let router = Router::new().route("/v1/responses", post(|State(count): State<Arc<Mutex<i32>>>| async move {
            *count.lock().unwrap() += 1;
            let failure = json!({"type":"response.failed","response":{"error":{"code":"invalid_prompt"}}});
            ([("content-type", "text/event-stream")], format!("data: {failure}\n\n"))
        })).with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let config = Config::new(
            Settings {
                api_base: Some(base),
                snapshots: Some(false),
                stream: Some(true),
                ..Default::default()
            },
            Settings::default(),
            false,
        )
        .unwrap();
        let http = Client::builder().no_proxy().build().unwrap();
        let session = Session::create(home.path(), home.path().into(), config).unwrap();
        let mut agent = Agent {
            session,
            store: Store::new(home.path(), http.clone()),
            http,
        };
        agent.session.info.usage.unpriced_calls = 1;
        agent.session.config.runtime.max_cost_usd = Some(1.0);
        assert!(agent.check_cost().unwrap_err().is::<CostLimit>());
        agent.session.config.runtime.max_cost_usd = None;
        let err = agent
            .model_call(1, &mut |_| {}, &mut Steering::default(), None)
            .await
            .err()
            .unwrap();
        assert_eq!(
            err.downcast_ref::<ApiError>().unwrap().code(),
            Some("invalid_prompt")
        );
        assert_eq!(*requests.lock().unwrap(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn plan_limit_polls_then_waits_for_a_reported_reset_without_rerunning_bash() {
        type Requests = Arc<Mutex<Vec<Value>>>;
        async fn fake(
            State(requests): State<Requests>,
            Json(req): Json<Value>,
        ) -> impl IntoResponse {
            let mut requests = requests.lock().unwrap();
            requests.push(req);
            match requests.len() {
                1 => (
                    StatusCode::OK,
                    Json(
                        json!({"status":"completed","output":[{"type":"function_call","call_id":"first","name":"bash",
                    "arguments":"{\"command\":\"echo once >> count.txt\"}"}]}),
                    ),
                ),
                2 => (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"type":"usage_limit_reached"}})),
                ),
                3 => (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"type":"usage_limit_reached","resets_in_seconds":125}})),
                ),
                _ => (
                    StatusCode::OK,
                    Json(
                        json!({"status":"completed","output":[{"type":"message","role":"assistant",
                            "content":[{"text":"done"}]}]}),
                    ),
                ),
            }
        }
        let requests = Requests::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}/v1", listener.local_addr().unwrap());
        let router = Router::new()
            .route("/v1/responses", post(fake))
            .with_state(requests.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let folder = tempfile::tempdir().unwrap();
        let cfg = Config::new(
            Settings::default(),
            Settings {
                api_base: Some(api_base),
                ..Settings::default()
            },
            false,
        )
        .unwrap();
        let http = Client::builder().no_proxy().build().unwrap();
        let mut store = Store::new(folder.path(), http.clone());
        store.fake_chatgpt = true;
        let session = Session::create(folder.path(), folder.path().into(), cfg).unwrap();
        let mut agent = Agent {
            session,
            store,
            http,
        };
        let mut waits = Vec::new();
        let mut paused_at = None;
        let result = agent
            .run_with_cancel(
                Some(("count", &[])),
                |event| {
                    if event["layer"] == "usage_limit" {
                        let seconds = event["wait_s"].as_f64().unwrap();
                        waits.push((seconds, event["scheduled"].as_bool().unwrap()));
                        tokio::time::pause();
                        paused_at = Some((tokio::time::Instant::now(), seconds));
                    } else if event["type"] == "model_call" {
                        if let Some((start, seconds)) = paused_at.take() {
                            assert!(start.elapsed() >= Duration::from_secs_f64(seconds));
                            tokio::time::resume();
                        }
                    }
                },
                std::future::pending(),
            )
            .await
            .unwrap();
        assert_eq!(result, "done");
        assert_eq!(waits, vec![(60.0, false), (125.0, true)]);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[1], requests[2]);
        assert_eq!(requests[2], requests[3]);
        assert_eq!(
            std::fs::read_to_string(folder.path().join("count.txt")).unwrap(),
            "once\n"
        );
        server.abort();
    }

    #[tokio::test]
    async fn cancellation_keeps_only_visible_reply_text_and_holds_the_lock_until_saved() {
        let home = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let router = Router::new().route("/v1/responses", post(|| async {
            use futures_util::{StreamExt, stream};
            let data = concat!(
                "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"summary\"}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"visible\"}\n\n"
            );
            let stream = stream::iter([Ok::<_, std::io::Error>(data)]).chain(stream::pending());
            ([("content-type", "text/event-stream")], axum::body::Body::from_stream(stream))
        }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let config = Config::new(
            Settings {
                api_base: Some(base),
                snapshots: Some(false),
                ..Settings::default()
            },
            Settings::default(),
            false,
        )
        .unwrap();
        let http = Client::builder().no_proxy().build().unwrap();
        let session = Session::create(home.path(), home.path().into(), config).unwrap();
        let id = session.info.id.clone();
        let dir = session.dir.clone();
        let mut agent = Agent {
            session,
            store: Store::new(home.path(), http.clone()),
            http,
        };
        let stop = tokio::sync::Notify::new();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            agent.run_with_cancel(
                Some(("test", &[])),
                |event| {
                    if event["type"] == "text_delta" {
                        assert!(crate::session::lock(&dir).is_err());
                        stop.notify_one();
                    }
                },
                async {
                    stop.notified().await;
                    Ok(())
                },
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(error.to_string(), "interrupted by user");
        assert!(crate::session::lock(&dir).is_err());
        drop(agent);
        let stored = crate::session::find(home.path(), home.path(), Some(&id)).unwrap();
        let reopened = Session::open(home.path(), stored).unwrap();
        assert_eq!(reopened.items.len(), 2);
        assert_eq!(reopened.items[1]["content"][0]["text"], "visible");
        server.abort();
    }

    #[tokio::test]
    async fn plan_limit_can_be_cancelled_and_does_not_wait_if_disabled_or_over_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        let requests = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/v1/responses",
                post(|State(requests): State<Arc<AtomicUsize>>| async move {
                    requests.fetch_add(1, Ordering::Relaxed);
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({"error":{"type":"usage_limit_reached"}})),
                    )
                }),
            )
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for (auto_resume, budget, expected_status) in [
            (true, None, "interrupted"),
            (false, None, "stopped_usage_limit"),
            (true, Some(59.0), "stopped_usage_limit"),
        ] {
            requests.store(0, Ordering::Relaxed);
            let home = tempfile::tempdir().unwrap();
            let cfg = Config::new(
                Settings {
                    api_base: Some(api_base.clone()),
                    auto_resume_usage_limit: Some(auto_resume),
                    retry_budget_s: budget,
                    ..Settings::default()
                },
                Settings::default(),
                false,
            )
            .unwrap();
            let http = Client::builder().no_proxy().build().unwrap();
            let mut store = Store::new(home.path(), http.clone());
            store.fake_chatgpt = true;
            let session = Session::create(home.path(), home.path().into(), cfg).unwrap();
            let mut agent = Agent {
                session,
                store,
                http,
            };
            let notify = Notify::new();
            let mut waits = 0;
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                agent.run_with_cancel(
                    Some(("test", &[])),
                    |event| {
                        if event["layer"] == "usage_limit" {
                            waits += 1;
                            notify.notify_one();
                        }
                    },
                    async {
                        notify.notified().await;
                        Ok(())
                    },
                ),
            )
            .await
            .expect("usage limit test timed out")
            .unwrap_err();
            assert_eq!(requests.load(Ordering::Relaxed), 1);
            assert_eq!(waits, usize::from(expected_status == "interrupted"));
            if expected_status == "interrupted" {
                assert_eq!(result.to_string(), "interrupted by user");
            } else {
                assert!(
                    result
                        .downcast_ref::<ApiError>()
                        .is_some_and(ApiError::plan_limit)
                );
            }
            let id = agent.session.info.id.clone();
            drop(agent);
            let persisted = crate::session::find(home.path(), home.path(), Some(&id)).unwrap();
            assert_eq!(persisted.status, expected_status);
            assert!(persisted.unfinished);
        }
        server.abort();
    }
}
