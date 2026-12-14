//! Slash commands shared by line-based and full-screen interfaces. Session edits and exports
//! live here so different input widgets do not acquire different command semantics.

use anyhow::{Context, Result, ensure};
use freehand_rs::{
    agent::Agent,
    config, context, mcp, models,
    session::{self, Session},
    snapshots,
};
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{io::AsyncWriteExt, process::Command};

pub fn text(item: &Value) -> String {
    let content = &item["content"];
    content.as_str().map(str::to_owned).unwrap_or_else(|| {
        content
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| block["text"].as_str())
            .collect::<String>()
    })
}

pub fn include_images(cwd: &Path, text: &str, images: &mut Vec<PathBuf>) {
    for token in shlex::Shlex::new(text) {
        let path = token
            .trim_start_matches(['@', '('])
            .trim_end_matches([',', '.', ')', ':', ';', '!', '?']);
        if !Path::new(path)
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "png" | "jpeg" | "jpg" | "gif" | "webp"
                )
            })
        {
            continue;
        }
        let path = if let Some(relative) = path.strip_prefix("~/") {
            env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(relative))
                .unwrap_or_else(|| cwd.join(path))
        } else {
            cwd.join(path)
        };
        if path.is_file() && !images.contains(&path) {
            images.push(path);
        }
    }
}

fn edit_settings(home: &Path, key: &str, value: Value) -> Result<()> {
    config::edit_document(home, |data| {
        data.insert(key.into(), value);
        Ok(())
    })
}

pub(crate) fn preference(home: &Path, cmd: &str, arg: &str) -> Result<String> {
    let (key, values, fallback): (_, &[&str], _) = match cmd {
        "/theme" => ("theme", &["auto", "light", "dark"], "auto"),
        "/thinking" => ("show_thinking", &["titles", "full", "off"], "titles"),
        "/mouse" | "/vim" => {
            let mut on = false;
            config::edit_document(home, |prefs| {
                let current = if cmd == "/mouse" {
                    prefs.get("mouse").and_then(Value::as_bool).unwrap_or(true)
                } else {
                    prefs.get("editor_mode").and_then(Value::as_str) == Some("vim")
                };
                on = match arg {
                    "on" => true,
                    "off" => false,
                    _ => !current,
                };
                if cmd == "/mouse" {
                    prefs.insert("mouse".into(), json!(on));
                } else {
                    prefs.insert(
                        "editor_mode".into(),
                        json!(if on { "vim" } else { "emacs" }),
                    );
                }
                Ok(())
            })?;
            return Ok(match (cmd, on) {
                ("/mouse", true) => "Mouse on: wheel scrolls, drag copies",
                ("/mouse", false) => "Mouse off: terminal selection, PgUp/PgDn scroll",
                (_, true) => "Vim keys on: Esc for normal mode, i to type",
                (_, false) => "Vim keys off",
            }
            .into());
        }
        _ => anyhow::bail!("unknown preference"),
    };
    let value = if arg.is_empty() { fallback } else { arg };
    ensure!(values.contains(&value), "use {cmd} {}", values.join("|"));
    edit_settings(home, key, json!(value))?;
    let label = if cmd == "/theme" { "Theme" } else { "Thinking" };
    Ok(format!("{label}: {value}"))
}

pub(crate) fn copy_choices(items: &[Value], arg: &str) -> Result<Vec<String>> {
    let (code, number) = match arg.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => (false, "1"),
        ["code"] => (true, "1"),
        [number] => (false, *number),
        ["code", number] => (true, *number),
        _ => anyhow::bail!("use /copy [code] [N]"),
    };
    let index = number
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .context("use /copy [code] [N], counting from 1")?;
    let answer = items
        .iter()
        .rev()
        .filter(|item| item["role"] == "assistant")
        .map(text)
        .filter(|s| !s.is_empty())
        .nth(index)
        .context("no matching reply")?;
    if !code {
        return Ok(vec![answer]);
    }
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    let mut blocks = Vec::new();
    let mut block = None;
    for event in Parser::new(&answer) {
        match event {
            Event::Start(Tag::CodeBlock(pulldown_cmark::CodeBlockKind::Fenced(_))) => {
                block = Some(String::new())
            }
            Event::Text(s) => {
                if let Some(block) = &mut block {
                    block.push_str(&s);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some(code) = block.take() {
                    blocks.push(code.trim_end_matches('\n').to_owned());
                }
            }
            _ => (),
        }
    }
    ensure!(!blocks.is_empty(), "no code block in that reply");
    Ok(blocks)
}

/// Take only visible text; an auxiliary request must not replay tools, hidden instructions or images.
pub fn follow_up(agent: &Agent) -> impl std::future::Future<Output = Result<String>> + 'static {
    let session = &agent.session;
    let home = session.home().to_owned();
    let cfg = session.config.clone();
    let http = agent.http.clone();
    let store = agent.store.clone();
    let id = session.info.id.clone();
    let done = session.info.status == "done";
    let mut recent: Vec<_> = session
        .items
        .iter()
        .rev()
        .filter_map(|item| {
            let role = item["role"].as_str()?;
            if !matches!(role, "user" | "assistant") {
                return None;
            }
            let content = text(item);
            let body = if role == "user" {
                freehand_rs::instructions::user_text(&content)
            } else {
                &content
            };
            let body = body.trim();
            if body.is_empty() || body.starts_with("[harness]") {
                return None;
            }
            Some(json!({"role":role,"text":body.chars().take(2000).collect::<String>()}))
        })
        .take(6)
        .collect();
    recent.reverse();
    async move {
        ensure!(
            done && !recent.is_empty(),
            "Finish a turn before requesting the next prompt."
        );
        let history = freehand_rs::suggestion::prompt(&recent, "suggestion");
        let suggestion = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            freehand_rs::suggestion::complete(
                &home,
                cfg,
                &store,
                &http,
                "suggestion",
                &history,
                &id,
            ),
        )
        .await??;
        let suggestion: String = suggestion.chars().filter(|c| !c.is_control()).collect();
        let suggestion = suggestion.trim();
        ensure!(
            !suggestion.is_empty() && !suggestion.starts_with(['!', '/']),
            "No next prompt available."
        );
        Ok(suggestion.to_owned())
    }
}

pub async fn show_next(agent: &Agent) {
    let enabled = config::document(agent.session.home())
        .is_ok_and(|cfg| cfg.get("next_question") == Some(&json!(true)));
    if !enabled {
        return;
    }
    if let Ok(suggestion) = follow_up(agent).await {
        println!("Next: {suggestion}");
    }
}

pub async fn command(
    agent: &mut Agent,
    input: &str,
    overrides: &freehand_rs::config::Settings,
) -> Result<Option<String>> {
    let (command, arg) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
    let arg = arg.trim();
    let cwd = agent.session.info.cwd.clone();
    let home = agent.session.home().to_owned();
    let message = match command {
        "/next" => match arg {
            "" => format!("Next: {}", follow_up(agent).await?),
            "on" | "off" => {
                config::edit_document(&home, |settings| {
                    settings.insert("next_question".into(), json!(arg == "on"));
                    Ok(())
                })?;
                format!("Next prompt: {arg}")
            }
            "status" => {
                if config::document(&home)?.get("next_question") == Some(&json!(true)) {
                    "Next prompt: on".into()
                } else {
                    "Next prompt: off".into()
                }
            }
            _ => anyhow::bail!("Use /next [on|off|status]"),
        },
        "/auto-reset" => crate::codex_reset::command(&home, arg).await?,
        "/login" | "/logout" => crate::terminal_auth::command(agent, command, arg).await?,
        "/diff" => {
            let (all, path) = if arg == "all" {
                (true, "")
            } else if let Some(path) = arg.strip_prefix("all ") {
                (true, path.trim())
            } else {
                (false, arg)
            };
            snapshots::working_diff(&agent.session, all, Path::new(path)).await?
        }
        "/model" => {
            if arg.is_empty() {
                let (found, saved) =
                    models::offered(&home, &agent.http, &agent.store, &agent.session.config)
                        .await?;
                let list = found
                    .iter()
                    .take(if saved { found.len() } else { 40 })
                    .filter_map(|row| row["slug"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                format!(
                    "{}\n\nUse /model NAME to change models.\n{list}",
                    agent.session.config.model
                )
            } else {
                let cfg = models::selection(&home, agent.session.config.clone(), Some(arg), None)?;
                let previous = agent.session.config.reasoning_effort.clone();
                agent.session.switch_model(cfg)?;
                let mut notice = format!("Model: {arg}");
                if previous != agent.session.config.reasoning_effort {
                    notice.push_str(&format!(
                        " · effort {} → {}",
                        previous.as_deref().unwrap_or("default"),
                        agent
                            .session
                            .config
                            .reasoning_effort
                            .as_deref()
                            .unwrap_or("default")
                    ));
                }
                notice
            }
        }
        "/connection" => {
            if arg.is_empty() {
                let connections = freehand_rs::connections::list(&home)?;
                let rows = connections["connections"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|row| {
                        Some(format!(
                            "{}\t{}",
                            row["id"].as_str()?,
                            row["name"].as_str()?
                        ))
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                format!("Use /connection ID to change the connection.\n{rows}")
            } else {
                let mut cfg =
                    freehand_rs::connections::pick(&home, arg, agent.session.config.trusted)?;
                models::fit_effort(&home, &mut cfg);
                if cfg.context_window.is_none() {
                    cfg.context_window = models::context_window(&home, &cfg.model);
                }
                let model = cfg.model.clone();
                agent.session.switch_config(cfg)?;
                format!("Connection: {arg} · {model}")
            }
        }
        "/effort" => {
            if arg.is_empty() {
                format!(
                    "Effort: {} · Available: {}",
                    agent
                        .session
                        .config
                        .reasoning_effort
                        .as_deref()
                        .unwrap_or_default(),
                    models::efforts(&home, &agent.session.config).join(", ")
                )
            } else {
                let arg = match arg {
                    "off" => "none",
                    "on" if models::efforts(&home, &agent.session.config) == ["none", "high"] => {
                        "high"
                    }
                    _ => arg,
                };
                models::check_effort(&home, &agent.session.config, arg)?;
                let mut cfg = agent.session.config.clone();
                cfg.reasoning_effort = Some(arg.into());
                agent.session.switch_choice(cfg, false, true)?;
                format!("Effort: {arg}")
            }
        }
        "/status" | "/usage" => serde_json::to_string_pretty(&json!({
            "model":agent.session.config.model,"provider":agent.session.config.provider,
            "reasoning_effort":agent.session.config.reasoning_effort,
            "context":context::info(&agent.session),"usage":agent.session.info.usage,
        }))?,
        "/rename" => {
            ensure!(!arg.is_empty(), "use /rename TITLE");
            agent.session.rename(arg)?;
            format!("Renamed to {arg}")
        }
        "/new" | "/clear" => {
            let cfg = freehand_rs::config::Config::new(
                freehand_rs::config::settings(&home)?,
                overrides.clone(),
                agent.session.config.trusted,
            )?
            .interactive(true);
            let cfg = models::selection(&home, cfg, None, overrides.reasoning_effort.as_deref())?;
            agent.session = Session::create(&home, cwd, cfg)?;
            format!("New session {}", agent.session.info.id)
        }
        "/fork" | "/branch" => {
            agent.session = agent.session.fork_at(agent.session.items.len())?;
            format!("Forked as {}", agent.session.info.id)
        }
        "/resume" => {
            if arg.is_empty() {
                session::list(&home, Some(&cwd))?
                    .iter()
                    .take(40)
                    .map(|row| format!("{}\t{}", row.id, row.title.as_deref().unwrap_or_default()))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                let row = session::find(&home, &cwd, Some(arg))?;
                if row.id != agent.session.info.id {
                    agent.session = Session::open(&home, row)?;
                }
                format!("Opened {}", agent.session.info.id)
            }
        }
        "/context" => {
            let spec = env::var("VISUAL")
                .or_else(|_| env::var("EDITOR"))
                .unwrap_or_else(|_| "vi".into());
            let mut parts = spec.split_whitespace();
            let editor = parts.next().context("configure VISUAL or EDITOR")?;
            let status = Command::new(editor)
                .args(parts)
                .arg(agent.session.dir.join("transcript.json"))
                .status()
                .await?;
            ensure!(status.success(), "editor exited with {status}");
            agent.session.reload_items()?;
            "Reloaded transcript".into()
        }
        "/mcp" => {
            let servers = mcp::servers(&home)?;
            if arg.is_empty() {
                servers.keys().cloned().collect::<Vec<_>>().join("\n")
            } else {
                crate::mcp_cli::server_tools(&home, agent.http.clone(), arg)
                    .await?
                    .iter()
                    .filter_map(|tool| tool["name"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        "/thinking" | "/theme" | "/mouse" | "/vim" => preference(&home, command, arg)?,
        "/copy" => {
            clipboard(&copy_choices(&agent.session.items, arg)?[0]).await?;
            "Copied to the clipboard.".into()
        }
        "/export" => {
            let path = if arg.is_empty() {
                cwd.join(format!("freehand-{}.html", agent.session.info.id))
            } else if let Some(relative) = arg.strip_prefix("~/") {
                match env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
                    Some(home) => PathBuf::from(home).join(relative),
                    None => cwd.join(arg),
                }
            } else {
                cwd.join(arg)
            };
            let items = agent.session.history_items()?;
            let markdown = path.extension().and_then(OsStr::to_str).is_some_and(|ext| {
                ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
            });
            let export = if markdown {
                crate::markdown(&items)
            } else {
                crate::html_export(&items)
            };
            session::write_atomic(&path, export.as_bytes())?;
            format!("Exported {}", path.display())
        }
        _ if input.starts_with('!') => {
            let (shell, share) = input
                .strip_prefix("!!")
                .map_or((&input[1..], true), |shell| (shell, false));
            ensure!(!shell.trim().is_empty(), "enter a shell command after !");
            return agent.shell(shell.trim(), share).await.map(Some);
        }
        _ => return Ok(None),
    };
    Ok(Some(message))
}

pub(crate) async fn clipboard(text: &str) -> Result<()> {
    let choices: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(windows) {
        &[(
            "powershell.exe",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::InputEncoding=[Text.Encoding]::UTF8; Set-Clipboard -Value ([Console]::In.ReadToEnd())",
            ],
        )]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("clip.exe", &[]),
        ]
    };
    for (command, args) in choices {
        let Ok(mut child) = Command::new(OsStr::new(command))
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        else {
            continue;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes()).await;
        }
        if child.wait().await.is_ok_and(|status| status.success()) {
            return Ok(());
        }
    }
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::io::{IsTerminal, Write};
    let mut out = std::io::stdout().lock();
    ensure!(out.is_terminal(), "clipboard command is unavailable");
    write!(out, "\x1b]52;c;{}\x07", STANDARD.encode(text))?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_preferences_toggle_or_set_explicitly_without_losing_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        preference(home, "/mouse", "").unwrap();
        assert_eq!(config::document(home).unwrap()["mouse"], false);
        for _ in 0..2 {
            preference(home, "/mouse", "on").unwrap();
            preference(home, "/vim", "on").unwrap();
        }
        preference(home, "/theme", "light").unwrap();
        preference(home, "/thinking", "full").unwrap();
        assert!(preference(home, "/thinking", "invalid").is_err());
        let prefs = config::document(home).unwrap();
        assert_eq!(prefs["mouse"], true);
        assert_eq!(prefs["editor_mode"], "vim");
        assert_eq!(prefs["theme"], "light");
        assert_eq!(prefs["show_thinking"], "full");
        preference(home, "/vim", "off").unwrap();
        assert_eq!(config::document(home).unwrap()["editor_mode"], "emacs");
    }

    #[test]
    fn copy_code_accepts_a_reply_number_and_rejects_missing_blocks() {
        let items = [
            json!({"role":"assistant","content":"~~~rs\ncode\n~~~"}),
            json!({"role":"user","content":"ignore"}),
            json!({"role":"assistant","content":"last"}),
        ];
        assert_eq!(copy_choices(&items, "code 2").unwrap()[0].trim(), "code");
        assert!(copy_choices(&items, "code").is_err());
        assert!(copy_choices(&items, "0").is_err());
        assert_eq!(copy_choices(&items, "").unwrap()[0], "last");
    }
}
