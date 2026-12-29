//! CLI entry point and session selection. Command parsing and output formatting stay here so the same
//! agent runtime can serve terminal, browser, headless, and ACP callers.

mod acp;
#[cfg(unix)]
mod acp_mcp;
mod codex_reset;
mod interactive;
mod limits;
mod maintenance;
mod mcp_cli;
#[cfg(unix)]
mod mcp_persistent;
#[cfg(unix)]
mod pty;
mod terminal;
mod terminal_auth;
mod terminal_rewind;
mod web;
mod web_daemon;
mod workbench;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use freehand_rs::{
    agent::Agent,
    auth::{self, Store},
    commands,
    config::{self, Auth, Config, Provider, Settings},
    services,
    session::{self, Session},
    snapshots,
};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

#[derive(Parser)]
#[command(version, about = "CrabHand's native Rust agent harness")]
struct Args {
    /// Require a full-screen terminal.
    #[arg(long, conflicts_with_all = ["headless", "line"])]
    tui: bool,
    /// Use the line prompt instead of the full-screen terminal.
    #[arg(long, conflicts_with = "headless")]
    line: bool,
    /// Run one task without the interactive prompt; '-' reads stdin.
    #[arg(
        short = 'p',
        long,
        value_name = "TASK",
        allow_hyphen_values = true,
        group = "headless"
    )]
    print: Option<String>,
    /// Emit one JSON event per line on stdout (headless only).
    #[arg(long, requires = "headless")]
    json: bool,
    /// Continue the most recent Rust session in this directory.
    #[arg(short = 'c', long = "continue", conflicts_with = "resume")]
    latest: bool,
    /// Open a session by ID or prefix; without an ID, pick one (or use the latest with -p).
    #[arg(long, value_name = "ID", num_args=0..=1, default_missing_value = "")]
    resume: Option<String>,
    #[arg(long, visible_alias = "fork-session")]
    fork: bool,
    /// Explicitly move a resumed conversation and its history to the supplied connection.
    #[arg(long)]
    switch_connection: bool,
    /// Retry the unfinished turn without appending a new prompt.
    #[arg(long, group = "headless")]
    resume_pending: bool,
    #[arg(long, value_enum)]
    provider: Option<Provider>,
    #[arg(long)]
    api_base: Option<String>,
    #[arg(long)]
    api_key_env: Option<String>,
    #[arg(long, value_enum)]
    auth: Option<Auth>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long, value_parser = ["none", "low", "medium", "high", "xhigh", "max"])]
    effort: Option<String>,
    /// Include this folder's AGENTS.md or CLAUDE.md in model context. Bash is not sandboxed.
    #[arg(long)]
    trust_project: bool,
    /// Record file snapshots around turns (on by default in interactive sessions).
    #[arg(long, conflicts_with = "no_snapshots")]
    snapshots: bool,
    /// Do not record file snapshots for this invocation.
    #[arg(long)]
    no_snapshots: bool,
    #[arg(long)]
    no_auto_resume: bool,
    #[arg(long)]
    no_stream: bool,
    /// Enable WebSocket steering in the terminal or browser for OpenAI Responses.
    #[arg(long)]
    steer: bool,
    /// Attach an image to the first message; can be repeated.
    #[arg(long, value_name = "FILE")]
    image: Vec<PathBuf>,
    #[arg(value_name = "MESSAGE", conflicts_with = "headless")]
    initial: Option<String>,
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Use earned Codex reset credits automatically in the last five minutes before expiry.
    AutoReset {
        #[arg(default_value = "status", value_parser = ["status", "on", "off", "watch-once"])]
        action: String,
    },
    /// Sign in with ChatGPT, save an API key, or configure Google Vertex AI.
    Login {
        #[arg(value_name = "SERVICE", default_value = "chatgpt")]
        service: String,
        #[arg(long)]
        key_env: Option<String>,
        #[arg(long)]
        region: Option<String>,
        #[arg(long)]
        resource: Option<String>,
        #[arg(long)]
        deployment: Option<String>,
        /// Google Cloud project ID for vertex or vertex-claude.
        #[arg(long)]
        project: Option<String>,
        /// Vertex AI location (default: global).
        #[arg(long, requires = "project")]
        location: Option<String>,
        #[arg(long, default_value_t = 1455)]
        port: u16,
        #[arg(long)]
        no_browser: bool,
        #[arg(long)]
        new_account: bool,
        /// Permit the Copilot SDK to save the sign-in in its local credential file.
        #[arg(long)]
        allow_plaintext: bool,
        /// Make this connection the default for new sessions.
        #[arg(long)]
        default: bool,
    },
    /// Remove a saved API key, or revoke and clear the active ChatGPT sign-in.
    Logout {
        #[arg(value_name = "SERVICE", default_value = "chatgpt")]
        service: String,
        #[arg(long)]
        key_env: Option<String>,
    },
    /// Serve an Agent Client Protocol v1 endpoint on stdio.
    Acp,
    /// List installed skills, including project skills when trusted.
    Skills,
    /// Configure or use Model Context Protocol servers.
    Mcp {
        #[command(subcommand)]
        action: Option<mcp_cli::Action>,
    },
    /// Show which credentials are available without printing them.
    Status,
    /// List models from the configured provider.
    Models {
        #[arg(long)]
        api_base: Option<String>,
        #[arg(long)]
        api_key_env: Option<String>,
        #[arg(long, value_enum)]
        provider: Option<Provider>,
        #[arg(long)]
        sync: bool,
        #[arg(long, requires = "sync")]
        catalog_url: Option<String>,
    },
    /// Create or merge a linked Git worktree.
    Worktree {
        #[command(subcommand)]
        action: Worktree,
    },
    /// Check the local Rust environment without making a network request.
    Doctor,
    /// Verify a connection through a small model and Bash round trip.
    Check {
        service: Option<String>,
        #[arg(long, value_enum)]
        provider: Option<Provider>,
        #[arg(long)]
        api_base: Option<String>,
        #[arg(long)]
        api_key_env: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = "low", value_parser = ["low", "medium", "high"])]
        effort: String,
    },
    /// Reclaim space from expired Rust trash, old tool output and orphaned data.
    Gc {
        #[arg(long, default_value_t = 30.0)]
        days: f64,
        #[arg(long)]
        dry_run: bool,
    },
    /// Rebuild and install the Rust CLI from this checkout.
    Update {
        #[arg(long)]
        manifest_path: Option<PathBuf>,
    },
    /// List, export or delete Rust sessions.
    Sessions {
        #[arg(long, global = true)]
        all: bool,
        #[arg(long, global = true, default_value_t = 30)]
        limit: usize,
        #[command(subcommand)]
        action: Option<Sessions>,
    },
    /// Inspect or explicitly trim a session's model context.
    Context {
        #[arg(long)]
        session: Option<String>,
        #[command(subcommand)]
        action: ContextAction,
    },
    /// List, preview, or undo recorded file changes for a Rust session.
    Snapshots {
        #[arg(long)]
        session: Option<String>,
        #[command(subcommand)]
        action: SnapshotAction,
    },
    /// Print the model request/response trace of a Rust session.
    Trace {
        id: Option<String>,
        #[arg(long, conflicts_with = "verify")]
        request: Option<usize>,
        #[arg(long)]
        verify: bool,
        #[arg(short, long, requires = "request")]
        output: Option<PathBuf>,
    },
    /// Serve a local browser interface.
    Web {
        #[arg(long, default_value_t = 0)]
        port: u16,
        #[arg(long, visible_alias = "no-open")]
        no_browser: bool,
        #[arg(long)]
        json: bool,
        /// Start or reuse the local background web service, printing its address as JSON.
        #[arg(long, conflicts_with = "daemon")]
        background: bool,
        #[arg(long, hide = true)]
        daemon: bool,
    },
    /// Sum locally recorded token counts.
    Stats {
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 7.0)]
        days: f64,
        #[arg(long)]
        by_model: bool,
    },
}

#[derive(Subcommand)]
enum ContextAction {
    Info,
    Trim {
        #[arg(long)]
        keep_turns: usize,
    },
    Restore {
        archive: String,
    },
}

#[derive(Subcommand)]
enum SnapshotAction {
    List,
    Diff {
        id: Option<String>,
    },
    Undo {
        /// Restore only this relative path; repeat for additional files.
        #[arg(long)]
        path: Vec<String>,
        /// Replace selected files with their earlier versions and keep a recovery snapshot.
        #[arg(long)]
        force: bool,
    },
    /// Undo file changes from this snapshot through the latest one.
    Rewind {
        id: String,
        #[arg(long)]
        path: Vec<String>,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum Worktree {
    /// Create a linked worktree on a new branch.
    New {
        branch: String,
        #[arg(long)]
        base: Option<String>,
    },
    /// Merge this linked worktree into the branch in its main worktree.
    MergeBack,
    /// Remove a clean linked worktree with no saved sessions.
    Remove {
        path: PathBuf,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum Sessions {
    List,
    /// Export a transcript as Markdown, HTML, or raw JSON.
    Export {
        id: String,
        #[arg(long, conflicts_with = "html")]
        json: bool,
        #[arg(long)]
        html: bool,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Move the session to the Rust trash directory.
    #[command(visible_alias = "rm")]
    Delete {
        id: String,
        #[arg(short, long)]
        yes: bool,
    },
    Rename {
        id: String,
        title: String,
    },
    Fork {
        id: String,
    },
    Trash,
    Restore {
        id: String,
    },
}

fn read_key(name: &str) -> Result<String> {
    let mut key = if io::stdin().is_terminal() {
        rpassword::prompt_password(format!("{name}: "))?
    } else {
        let mut key = String::new();
        io::stdin().read_line(&mut key)?;
        key
    };
    key.truncate(key.trim_end().len());
    anyhow::ensure!(!key.trim().is_empty(), "API key may not be empty");
    Ok(key)
}

fn emit(event: Value, json_mode: bool, interactive: bool) {
    if json_mode {
        println!("{event}");
        let _ = io::stdout().flush();
        return;
    }
    match event["type"].as_str() {
        Some("retry") if event["layer"] == "usage_limit" => {
            let seconds = event["wait_s"].as_f64().unwrap_or_default().ceil();
            eprintln!("ChatGPT usage limit. Retrying in {seconds:.0}s (Ctrl-C cancels).");
        }
        Some("retry") => eprintln!(
            "Retrying in {}s: {}",
            event["wait_s"],
            event["reason"].as_str().unwrap_or_default()
        ),
        Some("snapshot_error") => eprintln!("{}", event["message"].as_str().unwrap_or_default()),
        Some("tool_start") => eprintln!("[tool] {}", event["name"].as_str().unwrap_or_default()),
        Some("text") if interactive => println!("{}", event["text"].as_str().unwrap_or_default()),
        _ => (),
    }
}

fn line(label: &str) -> Result<Option<String>> {
    if io::stdin().is_terminal() {
        print!("{label}");
        io::stdout().flush()?;
    }
    let mut input = String::new();
    if io::stdin().read_line(&mut input)? == 0 {
        return Ok(None);
    }
    Ok(Some(input.trim().into()))
}

#[derive(Debug)]
struct MissingApiCredentials(String);

impl std::fmt::Display for MissingApiCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() {
            return write!(
                f,
                "Name the key variable for this address with --api-key-env."
            );
        }
        write!(f, "Not signed in. Set ${} or run `crabhand login`.", self.0)
    }
}

impl std::error::Error for MissingApiCredentials {}

fn select_session(home: &Path, cwd: &Path, args: &Args) -> Result<Option<session::Info>> {
    if let Some(id) = args.resume.as_deref().filter(|id| !id.is_empty()) {
        return session::find(home, cwd, Some(id)).map(Some);
    }
    if !args.latest && args.resume.is_none() && !args.resume_pending {
        return Ok(None);
    }
    let sessions = session::list(home, Some(cwd))?;
    if args.resume.is_some() && args.print.is_none() && !args.resume_pending {
        for (index, row) in sessions.iter().enumerate() {
            eprintln!(
                "{}  {}  {}",
                index + 1,
                row.id,
                row.title.as_deref().unwrap_or_default()
            );
        }
        let answer = line("Session number or ID: ")?
            .filter(|value| !value.is_empty())
            .context("no session selected")?;
        if let Some(row) = answer
            .parse::<usize>()
            .ok()
            .and_then(|index| index.checked_sub(1))
            .and_then(|index| sessions.get(index))
        {
            return Ok(Some(row.clone()));
        }
        return session::find(home, cwd, Some(&answer)).map(Some);
    }
    let selected = sessions.into_iter().next();
    if selected.is_none() {
        anyhow::ensure!(
            args.print.is_some() && !args.fork,
            "no Rust sessions in this working directory yet"
        );
        eprintln!("No earlier session in this directory; starting a new one.");
    }
    Ok(selected)
}

fn find_config(
    home: &Path,
    cwd: &Path,
    args: &Args,
    overrides: Settings,
    store: &Store,
) -> Result<Session> {
    if let Some(selected) = select_session(home, cwd, args)? {
        let mut s = Session::open(home, selected)?;
        if overrides.snapshots.is_none() {
            s.config.snapshots = config::settings(home)?.snapshots.unwrap_or(true);
        }
        if args.fork {
            s = s.fork_at(s.items.len())?;
        }
        let bound: Vec<_> = [
            (overrides.provider.is_some(), "--provider"),
            (overrides.api_base.is_some(), "--api-base"),
            (overrides.api_key_env.is_some(), "--api-key-env"),
            (overrides.auth.is_some(), "--auth"),
        ]
        .into_iter()
        .filter_map(|(set, flag)| set.then_some(flag))
        .collect();
        if args.switch_connection {
            anyhow::ensure!(
                !bound.is_empty(),
                "--switch-connection needs connection options"
            );
            let mut cfg = s.config.with_overrides(overrides)?;
            freehand_rs::models::fit_effort(home, &mut cfg);
            if cfg.context_window.is_none() {
                cfg.context_window = freehand_rs::models::catalog_window(home, &cfg);
            }
            s.switch_config(cfg)?;
        } else {
            if !bound.is_empty() {
                eprintln!("Ignored for a resumed session: {}.", bound.join(", "));
            }
            // A one-off model must not reroute a gateway or change the stored transcript format.
            if let Some(model) = overrides.model {
                let gateway = s.config.connection_gateway.take();
                s.config = freehand_rs::models::selection(home, s.config, Some(&model), None)?;
                s.config.connection_gateway = gateway;
            }
            if let Some(effort) = overrides.reasoning_effort {
                freehand_rs::models::check_effort(home, &s.config, &effort)?;
                s.config.reasoning_effort = Some(effort);
            }
            if let Some(snapshots) = overrides.snapshots {
                s.config.snapshots = snapshots;
            }
            if let Some(resume) = overrides.auto_resume_usage_limit {
                s.config.auto_resume_usage_limit = resume;
            }
            if let Some(steering) = overrides.mid_turn_steering {
                s.config.mid_turn_steering = steering;
            }
            if let Some(stream) = overrides.stream {
                s.config.stream = stream;
            }
            s.config.validate()?;
        }
        return Ok(s);
    }
    anyhow::ensure!(
        !args.switch_connection,
        "--switch-connection requires an existing session"
    );
    if overrides.provider == Some(Provider::OpenaiChat)
        && (overrides.api_base.is_none() || overrides.model.is_none())
    {
        bail!("--provider openai-chat needs --api-base and --model");
    }
    let decision = config::project_trust(home, cwd)?;
    let project = commands::git_root(cwd).unwrap_or_else(|| cwd.to_owned());
    let has_instructions = cwd.join("AGENTS.md").is_file()
        || cwd.join("CLAUDE.md").is_file()
        || project.join("AGENTS.md").is_file()
        || project.join("CLAUDE.md").is_file()
        || commands::skill_dirs(home, cwd, true)
            .iter()
            .skip(1)
            .any(|dir| dir.is_dir());
    let trusted = if decision.is_none()
        && !args.trust_project
        && args.print.is_none()
        && has_instructions
        && io::stdin().is_terminal()
    {
        let answer = line("Trust this project's instructions and skills? [y/N] ")?;
        let trusted = answer.is_some_and(|answer| answer.eq_ignore_ascii_case("y"));
        config::set_project_trust(home, cwd, trusted)?;
        trusted
    } else {
        args.trust_project || decision == Some(true)
    };
    if !trusted && has_instructions && args.print.is_some() {
        eprintln!(
            "Project instructions and skills are disabled. Use --trust-project to include them."
        );
    }
    let mut cfg =
        Config::new(config::settings(home)?, overrides, trusted)?.interactive(args.print.is_none());
    if let Some(effort) = &args.effort {
        freehand_rs::models::check_effort(home, &cfg, effort)?;
    } else {
        freehand_rs::models::fit_effort(home, &mut cfg);
    }
    if args.print.is_some() && !store.has_api_credentials(&cfg)? {
        return Err(MissingApiCredentials(cfg.api_key_env).into());
    }
    Session::create(home, cwd.into(), cfg)
}

async fn send_turn(
    agent: &mut Agent,
    input: Option<(&str, &[PathBuf])>,
    json_mode: bool,
    interactive: bool,
) -> Result<()> {
    let was_resumed = !agent.session.items.is_empty();
    let path = agent.session.dir.clone();
    let mut streamed = String::new();
    let result = agent
        .run(input, |mut event| {
            if json_mode {
                match event["type"].as_str() {
                    Some("session") => {
                        event["schema"] = json!(1);
                        event["path"] = json!(path);
                        event["version"] = json!(env!("CARGO_PKG_VERSION"));
                        event["resumed"] = json!(was_resumed);
                    }
                    Some("text_delta") => {
                        streamed.push_str(event["text"].as_str().unwrap_or_default());
                        event = json!({"type":"text","delta":event["text"]});
                    }
                    Some("reasoning_delta") => {
                        event = json!({"type":"reasoning","delta":event["text"]})
                    }
                    Some("text") => {
                        let text = event["text"].as_str().unwrap_or_default();
                        let remainder = text.strip_prefix(streamed.as_str()).unwrap_or(text);
                        if remainder.is_empty() {
                            return;
                        }
                        event = json!({"type":"text","delta":remainder});
                    }
                    Some("model_call") => streamed.clear(),
                    Some("tool_end") => {
                        let event = event.as_object_mut().unwrap();
                        event.remove("args");
                        event.remove("output_file");
                    }
                    Some("compaction") => {
                        if let Some(id) = event["archive"].as_str() {
                            event["archive"] =
                                json!(path.join("context-archives").join(format!("{id}.json")));
                        }
                    }
                    Some("tool_output") => return,
                    _ => (),
                }
            }
            emit(event, json_mode, interactive);
        })
        .await;
    let stats = &agent.session.info.usage;
    let usage = json!({"model_calls":agent.session.info.calls,"tool_calls":agent.session.info.tool_calls,
        "input_tokens":stats.input_tokens,"cached_tokens":stats.cached_tokens,
        "cache_write_tokens":stats.cache_write_tokens,
        "output_tokens":stats.output_tokens,"cost_usd":stats.cost_usd});
    let report = |summary: &str| {
        let status = match agent.session.info.status.as_str() {
            "done" if was_resumed && input.is_some() => "replied",
            status => status,
        };
        json!({"type":"result","status":status,"summary":summary,
        "session":path,"model":agent.session.config.model,"usage":usage})
    };
    match result {
        Ok(summary) => {
            if json_mode {
                emit(report(&summary), true, false);
            } else if !interactive {
                println!("{summary}");
            }
            Ok(())
        }
        Err(error) => {
            if json_mode {
                emit(report(&error.to_string()), true, false);
            }
            Err(error)
        }
    }
}

fn markdown(items: &[Value]) -> String {
    use std::fmt::Write as _;
    let mut output = String::new();
    for item in items {
        let role = item["role"]
            .as_str()
            .unwrap_or(match item["type"].as_str() {
                Some("function_call") => "tool call",
                Some("function_call_output") => "tool result",
                _ => "item",
            });
        if item["type"] == "reasoning" || role == "developer" {
            continue;
        }
        let _ = writeln!(output, "## {role}\n");
        if let Some(text) = item["content"].as_str().or_else(|| item["output"].as_str()) {
            let text = if role == "user" {
                freehand_rs::instructions::user_text(text)
            } else {
                text
            };
            let _ = writeln!(output, "{text}\n");
        } else if let Some(content) = item["content"].as_array() {
            for block in content {
                if let Some(text) = block["text"].as_str().or_else(|| block["content"].as_str()) {
                    let text = if role == "user" {
                        freehand_rs::instructions::user_text(text)
                    } else {
                        text
                    };
                    let _ = writeln!(output, "{text}\n");
                }
            }
        } else if item["type"] == "function_call" {
            let _ = writeln!(output, "{} {}\n", item["name"], item["arguments"]);
        }
    }
    output
}

fn html_export(items: &[Value]) -> String {
    let escaped = markdown(items)
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        concat!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>Freehand session</title>",
            "<style>body{{margin:2rem auto;max-width:75ch;padding:0 1rem}}pre{{white-space:pre-wrap}}</style>",
            "</head><body><main><pre>{}</pre></main></body></html>\n"
        ),
        escaped
    )
}

fn emit_output(output: Option<&Path>, text: &str) -> Result<()> {
    if let Some(path) = output {
        return session::write_atomic(path, text.as_bytes());
    }
    io::stdout().lock().write_all(text.as_bytes())?;
    Ok(())
}

fn visit_requests(file: &Path, mut visit: impl FnMut(usize, Value) -> Result<()>) -> Result<()> {
    use std::io::BufRead;
    let lines = io::BufReader::new(fs::File::open(file)?).lines();
    let mut number = 0;
    for line in lines {
        let event: Value = serde_json::from_str(&line?).context("invalid trace record")?;
        if event["type"] == "request" {
            number += 1;
            visit(number, event)?;
        }
    }
    Ok(())
}

fn show_skills(home: &Path, cwd: &Path, trusted: bool) {
    let skills = commands::skills(home, cwd, trusted);
    if skills.is_empty() {
        println!("No skills. Put each skill in its own directory with a SKILL.md file in:");
        for root in commands::skill_dirs(home, cwd, trusted) {
            println!("  {}", root.display());
        }
    }
    for skill in skills {
        let description: String = skill.description.chars().take(100).collect();
        println!(
            "{}  {description}\n    {}",
            skill.name,
            skill.path.display()
        );
    }
    if !trusted {
        println!("Project skills are disabled. Use --trust-project to include them.");
    }
}

fn expand(home: &Path, agent: &Agent, text: &str) -> String {
    commands::expand(
        home,
        &agent.session.info.cwd,
        agent.session.config.trusted,
        text,
    )
    .unwrap_or_else(|| text.to_owned())
}

async fn run(args: Args) -> Result<ExitCode> {
    if args.fork && !args.latest && args.resume.is_none() {
        bail!("--fork requires --resume or --continue");
    }
    let home = config::home()?;
    let cwd = env::current_dir()?.canonicalize()?;
    let mut overrides = Settings {
        provider: args.provider,
        api_base: args.api_base.clone(),
        api_key_env: args.api_key_env.clone(),
        auth: args.auth,
        model: args.model.clone(),
        reasoning_effort: args.effort.clone(),
        stream: args.no_stream.then_some(false),
        snapshots: if args.no_snapshots {
            Some(false)
        } else {
            args.snapshots.then_some(true)
        },
        mid_turn_steering: args.steer.then_some(config::SteeringSetting::Set(true)),
        auto_resume_usage_limit: args.no_auto_resume.then_some(false),
        ..Settings::default()
    };
    if args.print.is_some() || args.resume_pending {
        overrides.snapshots = overrides
            .snapshots
            .or(config::settings(&home)?.snapshots)
            .or(Some(false));
    }
    let http = auth::client()?;
    let store = Store::new(&home, http.clone());
    match args.command {
        Some(Action::AutoReset { action }) if action == "watch-once" => {
            println!("{}", codex_reset::watch_once(&home).await?);
        }
        Some(Action::AutoReset { action }) => {
            println!("{}", codex_reset::command(&home, &action).await?)
        }
        Some(Action::Login {
            service,
            key_env,
            region,
            resource,
            deployment,
            project,
            location,
            port,
            no_browser,
            new_account,
            allow_plaintext,
            default,
        }) => {
            if let Some(name) = key_env {
                services::validate_key_name(&name)?;
                let key = read_key(&name)?;
                store.save_key(&name, Some(key.trim())).await?;
                println!("Saved {name}.");
            } else if service == "chatgpt" {
                if project.is_some()
                    || region.is_some()
                    || resource.is_some()
                    || deployment.is_some()
                {
                    bail!("cloud location options require their corresponding service");
                }
                store.login(port, new_account, no_browser).await?;
                if default {
                    services::configure(
                        &home,
                        &Settings {
                            provider: Some(Provider::OpenaiResponses),
                            ..Settings::default()
                        },
                    )?;
                }
            } else if service == "copilot" {
                freehand_rs::copilot::login(&home, allow_plaintext, no_browser, default).await?;
                println!("Signed in to GitHub Copilot.");
            } else if matches!(service.as_str(), "vertex" | "vertex-claude") {
                let google_project = [
                    "GOOGLE_CLOUD_PROJECT",
                    "CLOUDSDK_CORE_PROJECT",
                    "GCLOUD_PROJECT",
                ]
                .into_iter()
                .find_map(|key| env::var(key).ok().filter(|s| !s.trim().is_empty()));
                freehand_rs::vertex::configure(
                    &home,
                    service == "vertex-claude",
                    &project
                        .or(google_project)
                        .context("use --project with login vertex or login vertex-claude")?,
                    location.as_deref().unwrap_or("global"),
                )?;
                println!(
                    "Configured Vertex AI. Set up credentials with `gcloud auth application-default login`."
                );
            } else {
                if allow_plaintext || project.is_some() || new_account {
                    bail!("the supplied sign-in option does not apply to an API key service");
                }
                let service = services::get(&service)?;
                let preset = service.settings(
                    region.as_deref(),
                    resource.as_deref(),
                    deployment.as_deref(),
                )?;
                let existing = store.status()?;
                let had_credential = existing["chatgpt"] == true
                    || existing["api_keys_saved"]
                        .as_array()
                        .is_some_and(|keys| !keys.is_empty())
                    || services::key_names()
                        .any(|name| env::var_os(name).is_some_and(|value| !value.is_empty()));
                let key = read_key(service.key)?;
                store.save_key(service.key, Some(key.trim())).await?;
                if default || !had_credential {
                    services::configure(&home, &preset)?;
                }
                println!("Saved {}.", service.key);
            }
        }
        Some(Action::Logout { service, key_env }) => {
            if let Some(name) = key_env {
                services::validate_key_name(&name)?;
                store.save_key(&name, None).await?;
            } else if service == "copilot" {
                let result =
                    freehand_rs::copilot::invoke(&home, "logout", json!({}), |_| {}).await?;
                freehand_rs::copilot::remember(&home, &result)?;
            } else if service == "chatgpt" {
                store.logout().await?;
            } else {
                store.save_key(services::get(&service)?.key, None).await?;
            }
        }
        Some(Action::Acp) => acp::serve(home, overrides, args.trust_project, store, http).await?,
        Some(Action::Skills) => show_skills(
            &home,
            &cwd,
            args.trust_project || config::project_trusted(&home, &cwd)?,
        ),
        Some(Action::Mcp { action }) => {
            if !mcp_cli::run(&home, http, action).await? {
                return Ok(ExitCode::FAILURE);
            }
        }
        Some(Action::Status) => {
            if args.provider == Some(Provider::Copilot) {
                let result =
                    freehand_rs::copilot::invoke(&home, "status", json!({}), |_| {}).await?;
                println!("Copilot authenticated: {}", result["authenticated"] == true);
            } else {
                let mut status = store.status()?;
                let names = maintenance::credential_names(&status);
                if !names.is_empty() {
                    status["api_keys_available"] = json!(names);
                }
                println!("{}", serde_json::to_string_pretty(&status)?);
            }
        }
        Some(Action::Models {
            api_base,
            api_key_env,
            provider,
            sync,
            catalog_url,
        }) => {
            if sync {
                let count = freehand_rs::models::sync(&home, &http, catalog_url.as_deref()).await?;
                println!("Synced {count} model entries.");
                return Ok(ExitCode::SUCCESS);
            }
            let mut overrides = overrides;
            overrides.provider = provider.or(overrides.provider);
            overrides.api_base = api_base.or(overrides.api_base);
            overrides.api_key_env = api_key_env.or(overrides.api_key_env);
            let cfg = Config::new(config::settings(&home)?, overrides, false)?;
            let models = match freehand_rs::models::discover(&home, &http, &store, &cfg).await {
                Ok(models) => models,
                Err(problem) => {
                    eprintln!("{problem}");
                    return Ok(ExitCode::FAILURE);
                }
            };
            for model in models {
                let id = model["slug"].as_str().unwrap_or_default();
                let display = if cfg.provider == Provider::Copilot {
                    id
                } else {
                    model["display_name"].as_str().unwrap_or(id)
                };
                if display == id {
                    println!("{id}");
                } else {
                    println!("{id}  ({display})");
                }
            }
        }
        Some(Action::Worktree { action }) => match action {
            Worktree::New { branch, base } => {
                println!(
                    "{}",
                    freehand_rs::worktree::create(&home, &cwd, &branch, base.as_deref())
                        .await?
                        .display()
                );
            }
            Worktree::MergeBack => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&freehand_rs::worktree::merge_back(&cwd).await?)?
                );
            }
            Worktree::Remove { path, yes } => {
                anyhow::ensure!(yes, "confirm removal with --yes");
                freehand_rs::worktree::remove(&home, &cwd, &path).await?;
                println!("Removed {}.", path.display());
            }
        },
        Some(Action::Doctor) => {
            let cfg = Config::new(config::settings(&home)?, overrides, false)?;
            if !maintenance::doctor(&home, &cwd, &cfg, &store.status()?) {
                return Ok(ExitCode::FAILURE);
            }
        }
        Some(Action::Check {
            service,
            provider,
            api_base,
            api_key_env,
            model,
            effort,
        }) => {
            let mut settings = config::settings(&home)?;
            if let Some(name) = service {
                let resource = env::var("AZURE_OPENAI_RESOURCE").ok();
                settings = services::get(&name)?.settings(None, resource.as_deref(), None)?;
            }
            let mut cfg = Config::new(
                settings,
                Settings {
                    provider: provider.or(overrides.provider),
                    api_base: api_base.or(overrides.api_base),
                    api_key_env: api_key_env.or(overrides.api_key_env),
                    model: model.or(overrides.model),
                    reasoning_effort: Some(effort),
                    ..overrides
                },
                false,
            )?;
            cfg.snapshots = false;
            cfg.auto_resume_usage_limit = false;
            cfg.runtime.compaction = None;
            cfg.max_turns = Some(4);
            maintenance::check(&home, cfg, store, http).await?;
        }
        Some(Action::Gc { days, dry_run }) => {
            maintenance::collect_trash(&home, days, dry_run).await?;
        }
        Some(Action::Update { manifest_path }) => {
            let manifest_path = manifest_path
                .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"));
            let source = manifest_path
                .parent()
                .filter(|_| manifest_path.is_file())
                .context(
                    "Rust checkout unavailable; use update --manifest-path PATH/TO/rust/Cargo.toml",
                )?;
            let status = std::process::Command::new("cargo")
                .args(["install", "--locked", "--force", "--path"])
                .arg(source)
                .status()
                .context("start cargo install")?;
            if !status.success() {
                return Ok(ExitCode::FAILURE);
            }
        }
        Some(Action::Sessions {
            action: None | Some(Sessions::List),
            all,
            limit,
        }) => {
            let sessions = session::list(&home, if all { None } else { Some(&cwd) })?;
            if sessions.is_empty() {
                println!(
                    "{}",
                    if all {
                        "No sessions yet."
                    } else {
                        "No sessions here yet."
                    }
                );
            }
            for s in sessions.into_iter().take(limit) {
                println!(
                    "{}\t{}\t{}\t{}",
                    s.id,
                    s.status,
                    s.cwd.display(),
                    s.title.as_deref().unwrap_or("")
                );
            }
        }
        Some(Action::Sessions {
            action: Some(action),
            ..
        }) => match action {
            Sessions::List => unreachable!("list handled with the command default"),
            Sessions::Export {
                id,
                json,
                html,
                output,
            } => {
                let s = Session::open(&home, session::find(&home, &cwd, Some(&id))?)?;
                let data = if json {
                    serde_json::to_string_pretty(&s.items)? + "\n"
                } else if html
                    || output
                        .as_ref()
                        .and_then(|p| p.extension()?.to_str())
                        .is_some_and(|ext| {
                            ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm")
                        })
                {
                    html_export(&s.history_items()?)
                } else {
                    markdown(&s.history_items()?)
                };
                emit_output(output.as_deref(), &data)?;
                if let Some(path) = output {
                    println!("Exported to {}", path.display());
                }
            }
            Sessions::Delete { id, yes } => {
                let s = Session::open(&home, session::find(&home, &cwd, Some(&id))?)?;
                let id = s.info.id.clone();
                if yes
                    || line(&format!("Move {id} to Trash? [y/N] "))?
                        .is_some_and(|answer| answer.eq_ignore_ascii_case("y"))
                {
                    s.trash()?;
                    println!("Moved {id} to Rust session trash.");
                }
            }
            Sessions::Rename { id, title } => {
                let mut s = Session::open(&home, session::find(&home, &cwd, Some(&id))?)?;
                anyhow::ensure!(!title.trim().is_empty(), "session title must not be empty");
                s.rename(&title)?;
            }
            Sessions::Fork { id } => {
                let s = Session::open(&home, session::find(&home, &cwd, Some(&id))?)?;
                println!("{}", s.fork_at(s.items.len())?.info.id);
            }
            Sessions::Trash => {
                for row in session::trash_list(&home)? {
                    println!("{}\t{}", row.id, row.title.as_deref().unwrap_or_default());
                }
            }
            Sessions::Restore { id } => {
                session::restore_trashed(&home, &id)?;
                println!("Restored {id}.");
            }
        },
        Some(Action::Context {
            session: id,
            action,
        }) => {
            use freehand_rs::context;
            let mut target = Session::open(&home, session::find(&home, &cwd, id.as_deref())?)?;
            match action {
                ContextAction::Info => {
                    println!("{}", serde_json::to_string_pretty(&context::info(&target))?)
                }
                ContextAction::Trim { keep_turns } => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&context::trim(&mut target, keep_turns)?)?
                    );
                }
                ContextAction::Restore { archive } => {
                    context::restore(&mut target, &archive)?;
                    println!("Restored context archive {archive}.");
                }
            }
        }
        Some(Action::Snapshots {
            session: id,
            action,
        }) => {
            let target = Session::open(&home, session::find(&home, &cwd, id.as_deref())?)?;
            match action {
                SnapshotAction::List => {
                    for entry in snapshots::list(&target)? {
                        println!("{}\t{}", entry.id, entry.label);
                    }
                }
                SnapshotAction::Diff { id } => {
                    print!("{}", snapshots::diff(&target, id.as_deref()).await?)
                }
                SnapshotAction::Undo { path, force } => println!(
                    "Undid file changes in snapshot {}.",
                    snapshots::restore(&target, None, &path, force).await?
                ),
                SnapshotAction::Rewind { id, path, force } => println!(
                    "Rewound files through snapshot {}.",
                    snapshots::restore(&target, Some(&id), &path, force).await?
                ),
            }
        }
        Some(Action::Trace {
            id,
            request,
            verify,
            output,
        }) => {
            let s = session::find(&home, &cwd, id.as_deref())?;
            let dir = home.join("rust-sessions").join(s.id);
            let file = dir.join("trace.jsonl");
            let restore = |row: &mut Value| {
                if row["image_refs"] == true {
                    freehand_rs::image_blobs::expand_request(&dir, &mut row["body"]);
                }
            };
            if let Some(number) = request {
                let mut selected = None;
                // Still validate the rest of the file before emitting anything.
                visit_requests(&file, |index, row| {
                    if index == number {
                        selected = Some(row);
                    }
                    Ok(())
                })?;
                let mut row = selected.context("no such request")?;
                restore(&mut row);
                emit_output(
                    output.as_deref(),
                    &(serde_json::to_string_pretty(&row["body"])? + "\n"),
                )?;
            } else if verify {
                let mut verified = 0;
                let mut legacy = 0;
                visit_requests(&file, |number, mut row| {
                    restore(&mut row);
                    if let Some(hash) = row["sha256"].as_str() {
                        anyhow::ensure!(
                            session::fingerprint(&row["body"])? == hash,
                            "request {number} differs from its digest"
                        );
                        verified += 1;
                    } else {
                        legacy += 1;
                    }
                    Ok(())
                })?;
                println!("Verified {verified} requests. {legacy} older entries have no digest.");
            } else {
                io::copy(&mut fs::File::open(file)?, &mut io::stdout().lock())?;
            }
        }
        Some(Action::Web {
            port,
            no_browser,
            json,
            background,
            daemon,
        }) => {
            let trusted = args.trust_project || config::project_trusted(&home, &cwd)?;
            let cfg = Config::new(config::settings(&home)?, overrides, trusted)?.interactive(true);
            if background {
                web_daemon::start(&home, &cwd).await?;
            } else {
                web::serve(
                    home,
                    cwd,
                    cfg,
                    store,
                    http,
                    web::Options {
                        port,
                        no_browser,
                        daemon,
                        json,
                    },
                )
                .await?;
            }
        }
        Some(Action::Stats {
            all,
            days,
            by_model,
        }) => println!(
            "{}",
            serde_json::to_string_pretty(&maintenance::stats(&home, &cwd, all, days, by_model)?)?
        ),
        None => {
            let mut stdin_task = String::new();
            let mut task = args.print.as_deref().map(str::trim);
            if task == Some("-") {
                io::stdin().read_to_string(&mut stdin_task)?;
                task = Some(stdin_task.trim());
            }
            if task == Some("") {
                eprintln!(
                    "No task: give it after -p, or use `-p -` and write it to standard input."
                );
                return Ok(ExitCode::from(2));
            }
            let session = match find_config(&home, &cwd, &args, overrides.clone(), &store) {
                Err(error) if error.is::<freehand_rs::models::UnsupportedEffort>() => {
                    eprintln!("{error}");
                    return Ok(ExitCode::from(2));
                }
                Err(error) if args.print.is_some() && error.is::<session::SessionLookupError>() => {
                    eprintln!("{error} (see `crabhand sessions --all`).");
                    return Ok(ExitCode::from(2));
                }
                Err(error) if error.is::<MissingApiCredentials>() => {
                    eprintln!("{error}");
                    if args.json {
                        emit(
                            json!({"type":"result", "status":"error", "summary":error.to_string()}),
                            true,
                            false,
                        );
                    }
                    return Ok(ExitCode::from(2));
                }
                result => result?,
            };
            let mut agent = Agent {
                session,
                store,
                http,
            };
            let _codex_reset =
                (!args.resume_pending && task.is_none() && (args.tui || io::stdin().is_terminal()))
                    .then(|| codex_reset::start(&home));
            if args.resume_pending {
                send_turn(&mut agent, None, args.json, false).await?;
            } else if let Some(task) = task {
                let task = expand(&home, &agent, task);
                send_turn(
                    &mut agent,
                    Some((task.as_str(), &args.image)),
                    args.json,
                    false,
                )
                .await?;
            } else if args.tui
                || (!args.line && io::stdin().is_terminal() && io::stdout().is_terminal())
            {
                terminal::run(home, agent, args.image, args.initial, &overrides).await?;
            } else {
                eprintln!(
                    "CrabHand · {} · {} · /exit to leave",
                    agent.session.info.cwd.display(),
                    agent.session.config.model
                );
                if !args.trust_project
                    && !agent.session.config.trusted
                    && agent.session.info.cwd.join("AGENTS.md").is_file()
                {
                    eprintln!(
                        "Project instructions are disabled. Use --trust-project to include them in a new session."
                    );
                }
                if agent.session.info.unfinished {
                    eprintln!("Unfinished turn: use /retry or enter a new message.");
                }
                let mut images = args.image;
                if let Some(initial) = args.initial {
                    interactive::include_images(&agent.session.info.cwd, &initial, &mut images);
                    let initial = expand(&home, &agent, &initial);
                    send_turn(&mut agent, Some((&initial, &images)), false, true).await?;
                    interactive::show_next(&agent).await;
                    images.clear();
                }
                while let Some(input) = line("› ")? {
                    if input.is_empty() {
                        continue;
                    }
                    match input.as_str() {
                        "/exit" | "/quit" => break,
                        "/skills" => {
                            show_skills(
                                &home,
                                &agent.session.info.cwd,
                                agent.session.config.trusted,
                            );
                            continue;
                        }
                        "/undo" => {
                            match terminal_rewind::undo(&agent.session).await {
                                Ok(message) => println!("{message}"),
                                Err(error) => eprintln!("Error: {error}"),
                            }
                            continue;
                        }
                        "/help" => {
                            for &(_, name, about) in terminal::layout::COMMANDS {
                                if name != "/rewind" {
                                    println!("{name}  {about}");
                                }
                            }
                            println!("/exit  leave");
                            for (name, command) in commands::available(
                                &home,
                                &agent.session.info.cwd,
                                agent.session.config.trusted,
                            ) {
                                println!("/{name}  {}", command.description);
                            }
                            continue;
                        }
                        _ => {}
                    }
                    let previous = agent.session.info.id.clone();
                    match interactive::command(&mut agent, &input, &overrides).await {
                        Ok(Some(response)) => {
                            if previous != agent.session.info.id && !images.is_empty() {
                                images.clear();
                                eprintln!(
                                    "Session changed. Previous images detached; attach them again to send here."
                                );
                            }
                            println!("{response}");
                            continue;
                        }
                        Err(error) => {
                            eprintln!("Error: {error:#}");
                            continue;
                        }
                        Ok(None) => (),
                    }
                    let retry = input == "/retry";
                    if !retry {
                        interactive::include_images(&agent.session.info.cwd, &input, &mut images);
                    }
                    let input = expand(&home, &agent, &input);
                    let message = (!retry).then_some((input.as_str(), images.as_slice()));
                    match send_turn(&mut agent, message, false, true).await {
                        Ok(_) => interactive::show_next(&agent).await,
                        Err(error) => eprintln!("Error: {error:#}"),
                    }
                    images.clear();
                }
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    match run(args).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("Error: {error:#}");
            ExitCode::FAILURE
        }
    }
}
