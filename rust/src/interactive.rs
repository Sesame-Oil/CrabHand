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

pub async fn command(agent: &mut Agent, input: &str) -> Result<Option<String>> {
    let (command, arg) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
    let arg = arg.trim();
    let cwd = agent.session.info.cwd.clone();
    let home = agent.session.home().to_owned();
    let message = match command {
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
                let mut cfg = agent.session.config.clone();
                cfg.set_model(arg.into());
                cfg.context_window = models::context_window(&home, arg);
                models::fit_effort(&home, &mut cfg);
                agent.session.switch_config(cfg)?;
                format!("Model: {arg}")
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
                models::check_effort(&home, &agent.session.config, arg)?;
                agent.session.config.reasoning_effort = Some(arg.into());
                agent.session.save_config()?;
                format!("Effort: {arg}")
            }
        }
        "/status" | "/usage" => serde_json::to_string_pretty(&json!({
            "model":agent.session.config.model,"provider":agent.session.config.provider,
            "context":context::info(&agent.session),"usage":agent.session.info.usage,
        }))?,
        "/rename" => {
            ensure!(!arg.is_empty(), "use /rename TITLE");
            agent.session.rename(arg)?;
            format!("Renamed to {arg}")
        }
        "/new" | "/clear" => {
            agent.session = Session::create(&home, cwd, agent.session.config.clone())?;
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
                let spec = servers.get(arg).context("unknown MCP server")?;
                let mut connection = mcp::Connection::open(
                    agent.http.clone(),
                    spec.clone(),
                    std::time::Duration::from_secs(30),
                )
                .await?;
                connection
                    .tools()
                    .await?
                    .iter()
                    .filter_map(|tool| tool["name"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        "/thinking" => {
            let value = if arg.is_empty() { "titles" } else { arg };
            ensure!(
                ["titles", "full", "off"].contains(&value),
                "use /thinking titles|full|off"
            );
            edit_settings(&home, "show_thinking", json!(value))?;
            format!("Thinking: {value}")
        }
        "/theme" => {
            let value = if arg.is_empty() { "auto" } else { arg };
            ensure!(
                ["auto", "light", "dark"].contains(&value),
                "use /theme auto|light|dark"
            );
            edit_settings(&home, "theme", json!(value))?;
            format!("Theme: {value}")
        }
        "/copy" => {
            let index = arg
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .unwrap_or_default();
            let item = agent
                .session
                .items
                .iter()
                .rev()
                .filter(|item| item["role"] == "assistant" && !text(item).is_empty())
                .nth(index)
                .context("no matching reply")?;
            let answer = text(item);
            let copy = if arg == "code" {
                answer
                    .split("```")
                    .nth(1)
                    .and_then(|code| code.split_once('\n'))
                    .map_or(answer.as_str(), |(_, code)| code)
            } else {
                &answer
            };
            clipboard(copy).await?;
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

async fn clipboard(text: &str) -> Result<()> {
    let choices: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(windows) {
        &[("clip.exe", &[])]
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
    anyhow::bail!("clipboard command is unavailable")
}
