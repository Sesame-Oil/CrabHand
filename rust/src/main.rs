mod acp;
#[cfg(unix)]
mod acp_mcp;
mod mcp_cli;
#[cfg(unix)]
mod mcp_persistent;
mod terminal;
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
#[command(version, about = "Freehand's native Rust agent harness")]
struct Args {
    /// Use the full-screen terminal instead of the line prompt.
    #[arg(long, conflicts_with = "headless")]
    tui: bool,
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
    /// Open a Rust session by its ID or unique prefix.
    #[arg(long, value_name = "ID")]
    resume: Option<String>,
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
    /// Record file snapshots before and after turns that use Bash.
    #[arg(long)]
    snapshots: bool,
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
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Sign in with ChatGPT, save an API key, or configure Google Vertex AI.
    Login {
        #[arg(value_parser = ["openai", "anthropic", "vertex", "vertex-claude", "copilot"])]
        api_key: Option<String>,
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
        /// Make the Copilot connection the default for new sessions.
        #[arg(long)]
        default: bool,
    },
    /// Remove a saved API key, or revoke and clear the active ChatGPT sign-in.
    Logout {
        #[arg(value_parser = ["openai", "anthropic", "copilot"])]
        api_key: Option<String>,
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
    Models,
    /// Create or merge a linked Git worktree.
    Worktree {
        #[command(subcommand)]
        action: Worktree,
    },
    /// Check the local Rust environment without making a network request.
    Doctor,
    /// List, export or delete Rust sessions.
    Sessions {
        #[arg(long)]
        all: bool,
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
    Trace { id: Option<String> },
    /// Serve a local browser interface.
    Web {
        #[arg(long, default_value_t = 0)]
        port: u16,
        #[arg(long)]
        no_browser: bool,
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
}

#[derive(Subcommand)]
enum Sessions {
    /// Produce a Markdown transcript or the raw JSON transcript.
    Export {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Move the session to the Rust trash directory.
    Delete { id: String },
}

fn key_name(provider: &str) -> &str {
    if provider == "anthropic" {
        "ANTHROPIC_API_KEY"
    } else {
        "OPENAI_API_KEY"
    }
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

fn find_config(home: &Path, cwd: &Path, args: &Args, mut overrides: Settings) -> Result<Session> {
    if args.latest || args.resume.is_some() || args.resume_pending {
        let selected = session::find(home, cwd, args.resume.as_deref())?;
        let mut s = Session::open(home, selected)?;
        if overrides.provider.is_some()
            || overrides.api_base.is_some()
            || overrides.api_key_env.is_some()
            || overrides.auth.is_some()
        {
            bail!("a resumed session keeps its original provider and credential settings");
        }
        if let Some(model) = overrides.model.take() {
            s.config.model = model;
        }
        if let Some(effort) = overrides.reasoning_effort.take() {
            s.config.reasoning_effort = Some(effort);
        }
        if args.snapshots {
            s.config.snapshots = true;
        }
        if args.no_auto_resume {
            s.config.auto_resume_usage_limit = false;
        }
        if args.steer {
            s.config.mid_turn_steering = config::SteeringSetting::Set(true);
        }
        if args.no_stream {
            s.config.stream = false;
        }
        s.config.validate()?;
        return Ok(s);
    }
    let cfg = Config::new(config::settings(home)?, overrides, args.trust_project)?;
    Session::create(home, cwd.into(), cfg)
}

async fn send_turn(
    agent: &mut Agent,
    input: Option<(&str, &[PathBuf])>,
    json_mode: bool,
    interactive: bool,
) -> Result<()> {
    match agent.run(input, |e| emit(e, json_mode, interactive)).await {
        Ok(summary) => {
            if json_mode {
                emit(
                    json!({"type":"result","status":"done","summary":summary}),
                    true,
                    false,
                );
            } else if !interactive {
                println!("{summary}");
            }
            Ok(())
        }
        Err(error) => {
            if json_mode {
                emit(
                    json!({"type":"result","status":agent.session.info.status,"summary":error.to_string()}),
                    true,
                    false,
                );
            }
            Err(error)
        }
    }
}

fn export(items: &[Value]) {
    for item in items {
        let role = item["role"]
            .as_str()
            .unwrap_or(match item["type"].as_str() {
                Some("function_call") => "tool call",
                Some("function_call_output") => "tool result",
                _ => "item",
            });
        if item["type"] == "reasoning" {
            continue;
        }
        println!("## {role}\n");
        if let Some(text) = item["content"].as_str().or_else(|| item["output"].as_str()) {
            println!("{text}\n");
        } else if let Some(content) = item["content"].as_array() {
            for block in content {
                if let Some(text) = block["text"].as_str().or_else(|| block["content"].as_str()) {
                    println!("{text}\n");
                }
            }
        } else if item["type"] == "function_call" {
            println!("{} {}\n", item["name"], item["arguments"]);
        }
    }
}

fn stats(home: &Path, cwd: &Path, all: bool) -> Result<Value> {
    let sessions = session::list(home, if all { None } else { Some(cwd) })?;
    let mut input = 0_u64;
    let mut output = 0_u64;
    for selected in &sessions {
        let path = home
            .join("rust-sessions")
            .join(&selected.id)
            .join("trace.jsonl");
        if !path.is_file() {
            continue;
        }
        let file = fs::File::open(path)?;
        use std::io::BufRead;
        for line in io::BufReader::new(file).lines() {
            let line = line?;
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let usage = &event["usage"];
            input += usage["input_tokens"]
                .as_u64()
                .or_else(|| usage["prompt_tokens"].as_u64())
                .unwrap_or(0);
            output += usage["output_tokens"]
                .as_u64()
                .or_else(|| usage["completion_tokens"].as_u64())
                .unwrap_or(0);
        }
    }
    Ok(json!({"sessions":sessions.len(),"input_tokens":input,"output_tokens":output}))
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
    let home = config::home()?;
    let cwd = env::current_dir()?.canonicalize()?;
    let overrides = Settings {
        provider: args.provider,
        api_base: args.api_base.clone(),
        api_key_env: args.api_key_env.clone(),
        auth: args.auth,
        model: args.model.clone(),
        reasoning_effort: args.effort.clone(),
        stream: args.no_stream.then_some(false),
        snapshots: args.snapshots.then_some(true),
        mid_turn_steering: args.steer.then_some(config::SteeringSetting::Set(true)),
        auto_resume_usage_limit: args.no_auto_resume.then_some(false),
        ..Settings::default()
    };
    let http = auth::client()?;
    let store = Store::new(&home, http.clone());
    match args.command {
        Some(Action::Login {
            api_key: Some(provider),
            project,
            location,
            allow_plaintext,
            default,
            no_browser,
            ..
        }) => {
            if provider == "copilot" {
                freehand_rs::copilot::login(&home, allow_plaintext, no_browser, default).await?;
                println!("Signed in to GitHub Copilot.");
                return Ok(ExitCode::SUCCESS);
            }
            if allow_plaintext || default {
                bail!("--allow-plaintext and --default are only for Copilot");
            }
            if matches!(provider.as_str(), "vertex" | "vertex-claude") {
                freehand_rs::vertex::configure(
                    &home,
                    provider == "vertex-claude",
                    &project.context("use --project with login vertex or login vertex-claude")?,
                    location.as_deref().unwrap_or("global"),
                )?;
                println!(
                    "Configured Vertex AI. Set up credentials with `gcloud auth application-default login`."
                );
                return Ok(ExitCode::SUCCESS);
            }
            if project.is_some() {
                bail!("--project is only for Vertex AI");
            }
            let key = rpassword::prompt_password(format!("{}: ", key_name(&provider)))?;
            if key.trim().is_empty() {
                bail!("API key may not be empty");
            }
            store
                .save_key(key_name(&provider), Some(key.trim()))
                .await?;
            println!("Saved {}.", key_name(&provider));
        }
        Some(Action::Login {
            api_key: None,
            port,
            no_browser,
            new_account,
            project,
            ..
        }) => {
            if project.is_some() {
                bail!("--project is only for Vertex AI");
            }
            store.login(port, new_account, no_browser).await?;
        }
        Some(Action::Logout { api_key }) => {
            if api_key.as_deref() == Some("copilot") {
                let result =
                    freehand_rs::copilot::invoke(&home, "logout", json!({}), |_| {}).await?;
                freehand_rs::copilot::remember(&home, &result)?;
            } else if let Some(provider) = api_key {
                store.save_key(key_name(&provider), None).await?;
            } else {
                store.logout().await?;
            }
        }
        Some(Action::Acp) => acp::serve(home, overrides, args.trust_project, store, http).await?,
        Some(Action::Skills) => show_skills(&home, &cwd, args.trust_project),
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
                println!("{}", serde_json::to_string_pretty(&store.status()?)?);
            }
        }
        Some(Action::Models) => {
            let cfg = Config::new(config::settings(&home)?, overrides, false)?;
            if cfg.provider == Provider::Copilot {
                let result =
                    freehand_rs::copilot::invoke(&home, "models", json!({}), |_| {}).await?;
                for model in result["models"].as_array().into_iter().flatten() {
                    if let Some(slug) = model["slug"].as_str() {
                        println!("{slug}");
                    }
                }
                return Ok(ExitCode::SUCCESS);
            }
            if cfg.auth == Auth::Google {
                bail!(
                    "Vertex AI does not list models from this endpoint; set --model to the model ID"
                );
            }
            let credential = store.credential(&cfg, false).await?;
            let base = cfg.api_base.trim_end_matches('/');
            let base = if cfg.provider == Provider::Anthropic && !base.ends_with("/v1") {
                format!("{base}/v1")
            } else {
                base.into()
            };
            let mut req = http.get(format!("{base}/models"));
            if cfg.provider == Provider::Anthropic {
                req = req.header("anthropic-version", "2023-06-01");
                if let Some(key) = credential.token {
                    req = req.header("x-api-key", key);
                }
            } else if let Some(key) = credential.token {
                req = req.bearer_auth(key);
            }
            let result: Value = req.send().await?.error_for_status()?.json().await?;
            for row in result["data"]
                .as_array()
                .context("provider did not return a model list")?
            {
                if let Some(id) = row["id"].as_str() {
                    println!("{id}");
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
        },
        Some(Action::Doctor) => {
            let cfg = Config::new(config::settings(&home)?, overrides, false)?;
            let bash = env::var_os("PATH")
                .is_some_and(|v| env::split_paths(&v).any(|dir| dir.join("bash").is_file()));
            println!(
                "Native Rust Freehand {}\nWorking directory: {}\nHome: {}\nProvider: {:?}\nBash on PATH: {bash}",
                env!("CARGO_PKG_VERSION"),
                cwd.display(),
                home.display(),
                cfg.provider
            );
        }
        Some(Action::Sessions { action: None, all }) => {
            for s in session::list(&home, if all { None } else { Some(&cwd) })? {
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
            Sessions::Export { id, json } => {
                let s = Session::open(&home, session::find(&home, &cwd, Some(&id))?)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&s.items)?);
                } else {
                    export(&s.items);
                }
            }
            Sessions::Delete { id } => {
                let s = Session::open(&home, session::find(&home, &cwd, Some(&id))?)?;
                let trash = home.join("rust-trash");
                session::private_dir(&trash)?;
                fs::rename(&s.dir, trash.join(&s.info.id))?;
                println!("Moved {} to Rust session trash.", s.info.id);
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
        Some(Action::Trace { id }) => {
            let s = session::find(&home, &cwd, id.as_deref())?;
            let file = home.join("rust-sessions").join(s.id).join("trace.jsonl");
            io::copy(&mut fs::File::open(file)?, &mut io::stdout().lock())?;
        }
        Some(Action::Web {
            port,
            no_browser,
            background,
            daemon,
        }) => {
            let cfg = Config::new(config::settings(&home)?, overrides, args.trust_project)?;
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
                    },
                )
                .await?;
            }
        }
        Some(Action::Stats { all }) => println!(
            "{}",
            serde_json::to_string_pretty(&stats(&home, &cwd, all)?)?
        ),
        None => {
            let mut agent = Agent {
                session: find_config(&home, &cwd, &args, overrides)?,
                store,
                http,
            };
            if args.resume_pending {
                send_turn(&mut agent, None, args.json, false).await?;
            } else if let Some(mut task) = args.print {
                if task == "-" {
                    task.clear();
                    io::stdin().read_to_string(&mut task)?;
                }
                if task.trim().is_empty() {
                    bail!("task must not be empty");
                }
                let task = expand(&home, &agent, task.trim());
                send_turn(
                    &mut agent,
                    Some((task.as_str(), &args.image)),
                    args.json,
                    false,
                )
                .await?;
            } else if args.tui {
                terminal::run(home, agent, args.image).await?;
            } else {
                eprintln!(
                    "Freehand Rust · {} · {} · /exit to leave",
                    agent.session.info.cwd.display(),
                    agent.session.config.model
                );
                if !args.trust_project
                    && !agent.session.config.trusted
                    && cwd.join("AGENTS.md").is_file()
                {
                    eprintln!(
                        "Project instructions are disabled. Use --trust-project to include them in a new session."
                    );
                }
                if agent.session.info.unfinished {
                    eprintln!("Unfinished turn: use /retry or enter a new message.");
                }
                let mut images = args.image;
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
                        "/diff" => {
                            match snapshots::diff(&agent.session, None).await {
                                Ok(diff) => print!("{diff}"),
                                Err(error) => eprintln!("Error: {error}"),
                            }
                            continue;
                        }
                        "/undo" => {
                            match snapshots::undo(&agent.session).await {
                                Ok(id) => println!("Undid file changes in snapshot {id}."),
                                Err(error) => eprintln!("Error: {error}"),
                            }
                            continue;
                        }
                        "/help" => {
                            println!(
                                "/help  show commands\n/skills  list skills\n/retry  retry an unfinished turn\n\
                                 /diff  preview last snapshot\n/undo  undo file changes\n/exit  leave"
                            );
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
                    let retry = input == "/retry";
                    let input = expand(&home, &agent, &input);
                    let message = (!retry).then_some((input.as_str(), images.as_slice()));
                    if let Err(error) = send_turn(&mut agent, message, false, true).await {
                        eprintln!("Error: {error:#}");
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
