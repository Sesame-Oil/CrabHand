use anyhow::{Context, Result, ensure};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers,
    },
    execute, queue,
    style::{Attribute, Print, SetAttribute},
    terminal::{
        self, Clear, ClearType, EnableLineWrap, EnterAlternateScreen, LeaveAlternateScreen,
    },
};
use freehand_rs::{
    agent::{Agent, Steering, UserShell},
    commands,
};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::VecDeque,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::interval,
};
use unicode_width::UnicodeWidthChar;

const INPUT_LIMIT: usize = 64_000;

struct Screen(io::Stdout);
impl Screen {
    fn enter() -> Result<Self> {
        ensure!(
            io::stdin().is_terminal() && io::stdout().is_terminal(),
            "--tui requires a terminal"
        );
        terminal::enable_raw_mode()?;
        let mut screen = Self(io::stdout());
        execute!(screen.0, EnterAlternateScreen, EnableBracketedPaste, Show)?;
        Ok(screen)
    }

    fn with_terminal<T>(&mut self, action: impl FnOnce() -> Result<T>) -> Result<T> {
        execute!(self.0, DisableBracketedPaste, Show, LeaveAlternateScreen)?;
        terminal::disable_raw_mode()?;
        let result = action();
        terminal::enable_raw_mode()?;
        execute!(self.0, EnterAlternateScreen, EnableBracketedPaste, Show)?;
        result
    }
}
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(
            self.0,
            DisableBracketedPaste,
            Show,
            LeaveAlternateScreen,
            EnableLineWrap
        );
        let _ = terminal::disable_raw_mode();
    }
}

fn width(c: char) -> usize {
    c.width().unwrap_or(0)
}

fn clean(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            '\t' => Some(' '),
            '\n' => Some('\n'),
            _ if c.is_control() => None,
            _ => Some(c),
        })
        .collect()
}

fn truncate(text: &str, width_limit: usize) -> String {
    let mut size = 0;
    text.chars()
        .take_while(|c| {
            size += width(*c);
            size <= width_limit
        })
        .collect()
}

fn wrap(text: &str, columns: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut size = 0;
    for c in text.chars() {
        let w = width(c);
        if c == '\n' || (size + w > columns && !row.is_empty()) {
            rows.push(std::mem::take(&mut row));
            size = 0;
        }
        if c != '\n' && w <= columns {
            row.push(c);
            size += w;
        }
    }
    rows.push(row);
    rows
}

#[derive(Default)]
struct Composer {
    chars: Vec<char>,
    cursor: usize,
}

impl Composer {
    fn insert(&mut self, text: impl IntoIterator<Item = char>) {
        let chars: Vec<_> = text
            .into_iter()
            .take(INPUT_LIMIT.saturating_sub(self.chars.len()))
            .collect();
        let count = chars.len();
        self.chars.splice(self.cursor..self.cursor, chars);
        self.cursor += count;
    }
    fn edit(&mut self, key: KeyCode) -> bool {
        match key {
            KeyCode::Char(c) if !c.is_control() => self.insert([c]),
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.chars.len()),
            KeyCode::Home => {
                self.cursor = self.chars[..self.cursor]
                    .iter()
                    .rposition(|c| *c == '\n')
                    .map_or(0, |position| position + 1)
            }
            KeyCode::End => {
                self.cursor += self.chars[self.cursor..]
                    .iter()
                    .position(|c| *c == '\n')
                    .unwrap_or(self.chars.len() - self.cursor)
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.chars.remove(self.cursor);
            }
            KeyCode::Delete if self.cursor < self.chars.len() => {
                self.chars.remove(self.cursor);
            }
            _ => return false,
        }
        true
    }
    fn take(&mut self) -> String {
        self.cursor = 0;
        self.chars.drain(..).collect()
    }
    fn set(&mut self, text: &str) {
        self.take();
        self.insert(text.chars());
    }
    fn view(&self, columns: usize) -> (String, usize) {
        let display = |c| if c == '\n' { '↵' } else { c };
        let mut start = self.cursor;
        let mut cursor_column = 0;
        while start > 0 && cursor_column + width(display(self.chars[start - 1])) < columns {
            start -= 1;
            cursor_column += width(display(self.chars[start]));
        }
        let shown: String = self.chars[start..].iter().copied().map(display).collect();
        (truncate(&shown, columns), cursor_column)
    }

    fn next_word(&self) -> usize {
        let mut index = self.cursor;
        while index < self.chars.len() && !self.chars[index].is_whitespace() {
            index += 1;
        }
        while index < self.chars.len() && self.chars[index].is_whitespace() {
            index += 1;
        }
        index
    }

    fn previous_word(&self) -> usize {
        let mut index = self.cursor;
        while index > 0 && self.chars[index - 1].is_whitespace() {
            index -= 1;
        }
        while index > 0 && !self.chars[index - 1].is_whitespace() {
            index -= 1;
        }
        index
    }

    fn remove(&mut self, start: usize, end: usize) {
        self.chars.drain(start..end);
        self.cursor = start;
    }
}

fn edit_draft(draft: &str, cwd: &Path) -> Result<String> {
    let spec = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".into());
    let parts = shlex::split(&spec).context("invalid VISUAL or EDITOR command")?;
    let (editor, args) = parts.split_first().context("configure VISUAL or EDITOR")?;
    let mut file = tempfile::Builder::new().suffix(".txt").tempfile()?;
    file.write_all(draft.as_bytes())?;
    file.flush()?;
    let status = std::process::Command::new(editor)
        .current_dir(cwd)
        .args(args)
        .arg(file.path())
        .status()?;
    ensure!(status.success(), "editor exited with {status}; draft kept");
    let mut text = String::new();
    std::fs::File::open(file.path())?
        .take((4 * INPUT_LIMIT + 1) as u64)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() <= 4 * INPUT_LIMIT,
        "edited draft is too long; draft kept"
    );
    let text = clean(&text.replace("\r\n", "\n"));
    ensure!(
        text.chars().count() <= INPUT_LIMIT,
        "edited draft is too long; draft kept"
    );
    Ok(text)
}

#[derive(Clone, Copy)]
enum PickerKind {
    History,
    Conversation,
    Model,
}

struct Picker {
    kind: PickerKind,
    draft: Composer,
    scroll: usize,
    index: usize,
    choices: Vec<String>,
}

impl Picker {
    fn update(&self, view: &mut View) -> Option<String> {
        let query: String = view.input.chars.iter().collect::<String>().to_lowercase();
        let matches = |text: &str| clean(text).to_lowercase().contains(&query);
        let (label, found) = match self.kind {
            PickerKind::Conversation => {
                let line = if query.is_empty() {
                    None
                } else {
                    view.lines
                        .iter()
                        .rev()
                        .enumerate()
                        .filter(|(_, line)| matches(&line.display(view.output_expanded)))
                        .nth(self.index)
                };
                if let Some((at, _)) = line {
                    let columns = terminal::size()
                        .map_or(80, |(cols, _)| usize::from(cols.saturating_sub(1)).max(5));
                    let live = view.live_text().map_or(0, |text| wrap(text, columns).len());
                    view.scroll = live
                        + view
                            .lines
                            .iter()
                            .rev()
                            .take(at)
                            .map(|line| wrap(&line.display(view.output_expanded), columns).len())
                            .sum::<usize>();
                }
                (
                    "Find conversation",
                    line.map(|(_, line)| line.display(view.output_expanded).into_owned()),
                )
            }
            PickerKind::History => (
                "Search input history",
                self.choices
                    .iter()
                    .rev()
                    .filter(|line| matches(line))
                    .nth(self.index)
                    .cloned(),
            ),
            PickerKind::Model => (
                "Switch model",
                self.choices
                    .iter()
                    .filter(|line| matches(line))
                    .nth(self.index)
                    .cloned(),
            ),
        };
        view.status(&format!(
            "{label} · {} (↑/↓, Enter, Esc)",
            found.as_deref().unwrap_or("No match")
        ));
        found
    }
}

async fn clipboard_image() -> Result<tempfile::NamedTempFile> {
    const LIMIT: usize = 4_000_000;
    let mut file = tempfile::Builder::new().suffix(".png").tempfile()?;
    if cfg!(target_os = "macos") {
        let script = "on run argv\nset f to open for access POSIX file (item 1 of argv) with write permission\n\
            try\nwrite (the clipboard as «class PNGf») to f\nend try\nclose access f\nend run";
        let status = tokio::time::timeout(
            Duration::from_secs(4),
            tokio::process::Command::new("osascript")
                .args(["-e", script, "--"])
                .arg(file.path())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await??;
        ensure!(
            status.success() && file.as_file().metadata()?.len() <= LIMIT as u64,
            "could not read clipboard image"
        );
        let data = std::fs::read(file.path())?;
        ensure!(
            freehand_rs::provider::image_mime(&data).is_some(),
            "no supported image on the clipboard"
        );
        return Ok(file);
    }
    use tokio::io::AsyncReadExt;
    for (program, args) in [
        ("wl-paste", ["--type", "image/png"].as_slice()),
        (
            "xclip",
            ["-selection", "clipboard", "-t", "image/png", "-o"].as_slice(),
        ),
    ] {
        let child = tokio::process::Command::new(program)
            .args(args)
            .kill_on_drop(true)
            .stderr(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn();
        let Ok(mut child) = child else { continue };
        let mut data = Vec::new();
        let mut output = child
            .stdout
            .take()
            .context("clipboard has no output")?
            .take((LIMIT + 1) as u64);
        if !matches!(
            tokio::time::timeout(Duration::from_secs(3), output.read_to_end(&mut data)).await,
            Ok(Ok(_))
        ) {
            continue;
        }
        if data.len() <= LIMIT && freehand_rs::provider::image_mime(&data).is_some() {
            file.write_all(&data)?;
            return Ok(file);
        }
    }
    anyhow::bail!("no supported image on the clipboard (use wl-paste or xclip on Linux)")
}

struct Completion {
    start: usize,
    choices: Vec<String>,
    next: usize,
}

impl Completion {
    fn find(input: &Composer, home: &Path, agent: &Agent) -> Option<Self> {
        let prefix = &input.chars[..input.cursor];
        let start = prefix
            .iter()
            .rposition(|ch| ch.is_whitespace())
            .map_or(0, |index| index + 1);
        let token: String = prefix[start..].iter().collect();
        let cwd = &agent.session.info.cwd;
        let choices: Vec<_> = if let Some(query) = token.strip_prefix('@') {
            crate::workbench::file_matches(cwd, home, query)
                .into_iter()
                .filter_map(|path| Some(format!("@{}", shlex::try_quote(&path).ok()?)))
                .collect()
        } else if let Some(query) = token
            .strip_prefix('/')
            .filter(|_| prefix[..start].iter().all(|c| c.is_whitespace()))
        {
            let mut names = [
                "model",
                "login",
                "logout",
                "connection",
                "effort",
                "context",
                "resume",
                "fork",
                "rename",
                "new",
                "usage",
                "mcp",
                "thinking",
                "theme",
                "copy",
                "export",
                "vim",
                "diff",
                "undo",
                "rewind",
                "skills",
                "retry",
                "help",
                "quit",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
            names.extend(commands::available(home, cwd, agent.session.config.trusted).into_keys());
            names.sort_unstable();
            names.dedup();
            names
                .into_iter()
                .filter(|name| name.starts_with(query))
                .map(|name| format!("/{name}"))
                .collect()
        } else {
            Vec::new()
        };
        (!choices.is_empty()).then_some(Self {
            start,
            choices,
            next: 0,
        })
    }

    fn apply(&mut self, input: &mut Composer) {
        input.remove(self.start, input.cursor);
        input.insert(self.choices[self.next].chars().chain([' ']));
        self.next = (self.next + 1) % self.choices.len();
    }
}

enum Scrollback {
    Text(String),
    Command {
        summary: String,
        output: String,
        full_log: Option<PathBuf>,
    },
}

fn saved_output(path: &Path) -> Option<String> {
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let mut file = std::fs::OpenOptions::new();
    file.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        file.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut buffer = Vec::new();
    file.open(path)
        .ok()?
        .take(8_100_000)
        .read_to_end(&mut buffer)
        .ok()?;
    Some(clean(&String::from_utf8_lossy(&buffer)))
}

impl Scrollback {
    fn display(&self, output_expanded: bool) -> Cow<'_, str> {
        match self {
            Self::Text(text) => Cow::Borrowed(text),
            Self::Command { summary, .. } if !output_expanded => Cow::Borrowed(summary),
            Self::Command {
                output, full_log, ..
            } => {
                if let Some(full) = full_log.as_deref().and_then(saved_output) {
                    let exit = output
                        .lines()
                        .last()
                        .filter(|s| s.starts_with("[exit "))
                        .unwrap_or("");
                    Cow::Owned(format!("{}\n{exit}", full.trim_end_matches('\n')))
                } else {
                    Cow::Borrowed(output)
                }
            }
        }
    }
}

struct View {
    title: String,
    lines: VecDeque<Scrollback>,
    input: Composer,
    scroll: usize,
    dirty: bool,
    status: String,
    live: String,
    tool_live: Option<String>,
    output_expanded: bool,
    thinking: bool,
}

impl View {
    fn new(agent: &Agent) -> Self {
        let title = clean(&format!(
            "Freehand Rust · {} · {}",
            agent.session.config.model,
            agent.session.info.cwd.display()
        ))
        .replace('\n', " ");
        let mut view = Self {
            title,
            lines: VecDeque::new(),
            input: Composer::default(),
            scroll: 0,
            dirty: true,
            status: "Ready".into(),
            live: String::new(),
            tool_live: None,
            output_expanded: false,
            thinking: settings(agent.session.home())["show_thinking"] == "full",
        };
        view.add("/help for commands · Ctrl+C cancels · Page Up/Down scrolls");
        let history = agent
            .session
            .history_items()
            .unwrap_or_else(|_| agent.session.items.clone());
        for item in &history[history.len().saturating_sub(100)..] {
            let role = match item["role"].as_str() {
                Some(r @ ("user" | "assistant")) => r,
                _ => continue,
            };
            if let Some(text) = item["content"].as_str() {
                if let Some(text) = crate::interactive::visible(role, text) {
                    view.add(&text);
                }
            }
            for part in item["content"].as_array().into_iter().flatten() {
                if let Some(text) = part["text"].as_str() {
                    if let Some(text) = crate::interactive::visible(role, text) {
                        view.add(&text);
                    }
                }
            }
        }
        view
    }
    fn push(&mut self, line: Scrollback) {
        self.lines.push_back(line);
        if self.lines.len() > 500 {
            self.lines.pop_front();
        }
        self.dirty = true;
    }
    fn add(&mut self, text: &str) {
        let limited: String = text.chars().take(16_000).collect();
        for line in clean(&limited).split('\n') {
            self.push(Scrollback::Text(line.to_owned()));
        }
    }
    fn command_output(&mut self, output: &str, full_log: Option<PathBuf>) {
        let output = clean(output).trim_matches('\n').to_owned();
        let count = output.lines().count();
        let last = output
            .lines()
            .last()
            .filter(|s| s.starts_with("[exit "))
            .unwrap_or("");
        let summary = format!("Command output · {count} line(s) {last} · Ctrl+O to expand");
        self.push(Scrollback::Command {
            summary,
            output,
            full_log,
        });
    }
    fn live_text(&self) -> Option<&str> {
        if let Some(output) = self.tool_live.as_deref().filter(|s| !s.is_empty()) {
            return Some(if self.output_expanded {
                output
            } else {
                output.trim_end().lines().last().unwrap_or("")
            });
        }
        (!self.live.is_empty()).then_some(self.live.as_str())
    }
    fn toggle_output(&mut self) {
        self.output_expanded = !self.output_expanded;
        self.scroll = 0;
        self.status(if self.output_expanded {
            "Command output expanded"
        } else {
            "Command output folded"
        });
    }
    fn status(&mut self, status: &str) {
        self.status = clean(status).replace('\n', " ");
        self.dirty = true;
    }
    fn on_event(&mut self, event: Value) {
        match event["type"].as_str() {
            Some("text") => {
                self.live.clear();
                self.add(event["text"].as_str().unwrap_or_default());
            }
            Some("text_delta") => {
                let text = event["text"].as_str().unwrap_or_default();
                if self.live.len() < 64_000 {
                    self.live.push_str(&clean(text));
                }
                self.dirty = true;
            }
            Some("model_call") => {
                self.live.clear();
                self.status("Waiting for model…");
            }
            Some("tool_start") => {
                self.live.clear();
                self.tool_live = Some(String::new());
                self.status(
                    event["args"]["description"]
                        .as_str()
                        .unwrap_or("Running Bash…"),
                );
            }
            Some("tool_output") => {
                if let Some(output) = &mut self.tool_live {
                    output.push_str(&clean(event["text"].as_str().unwrap_or_default()));
                    self.dirty = true;
                }
            }
            Some("reasoning_delta") if self.thinking => {
                if self.live.len() < 64_000 {
                    self.live
                        .push_str(&clean(event["text"].as_str().unwrap_or_default()));
                    self.dirty = true;
                }
            }
            Some("tool_end") => {
                self.tool_live = None;
                let result = event["result"].as_str().unwrap_or_default();
                let full = event["output_file"]
                    .as_str()
                    .filter(|_| result.contains("[output shortened; see "));
                self.command_output(result, full.map(PathBuf::from));
            }
            Some("retry") => self.status(&format!("Retrying in {}s…", event["wait_s"])),
            Some("transport_fallback") => self.add(event["reason"].as_str().unwrap_or_default()),
            Some("snapshot_error") => self.add(event["message"].as_str().unwrap_or_default()),
            _ => (),
        }
    }
    fn draw(&mut self, screen: &mut Screen) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        self.dirty = false;
        let (columns, lines) = terminal::size()?;
        let w = usize::from(columns.saturating_sub(1));
        let out = &mut screen.0;
        queue!(out, Hide, MoveTo(0, 0), Clear(ClearType::All))?;
        if lines < 4 || w < 5 {
            queue!(out, Print(truncate("Make the terminal larger", w)), Show)?;
            out.flush()?;
            return Ok(());
        }
        queue!(
            out,
            SetAttribute(Attribute::Bold),
            Print(truncate(&self.title, w)),
            SetAttribute(Attribute::Reset)
        )?;
        let available = usize::from(lines.saturating_sub(3));
        let mut scroll = self.scroll;
        let mut rendered = Vec::new();
        for line in self.live_text().map(Cow::Borrowed).into_iter().chain(
            self.lines
                .iter()
                .rev()
                .map(|line| line.display(self.output_expanded)),
        ) {
            for wrapped in line
                .rsplit('\n')
                .flat_map(|part| wrap(part, w).into_iter().rev())
            {
                if scroll > 0 {
                    scroll -= 1;
                } else {
                    rendered.push(wrapped);
                }
                if rendered.len() >= available {
                    break;
                }
            }
            if rendered.len() >= available {
                break;
            }
        }
        for (row, line) in rendered.iter().rev().enumerate() {
            queue!(out, MoveTo(0, row as u16 + 1), Print(line))?;
        }
        let status = if self.scroll > 0 {
            format!("{} · Scrolled", self.status)
        } else {
            self.status.clone()
        };
        queue!(out, MoveTo(0, lines - 2), Print(truncate(&status, w)))?;
        let (input, caret) = self.input.view(w - 2);
        queue!(
            out,
            MoveTo(0, lines - 1),
            Print("› "),
            Print(input),
            MoveTo((caret + 2) as u16, lines - 1),
            Show
        )?;
        out.flush()?;
        Ok(())
    }
}

struct Active {
    handle: JoinHandle<(Agent, Result<String>)>,
    cancel: Option<oneshot::Sender<()>>,
    steer: Option<mpsc::Sender<String>>,
    shell: UserShell,
}

struct ShellJob {
    handle: JoinHandle<Result<String>>,
    command: String,
    share: bool,
}

impl Drop for ShellJob {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn begin(
    mut agent: Agent,
    prompt: Option<String>,
    images: Vec<PathBuf>,
    output: mpsc::Sender<Value>,
) -> Active {
    let (cancel, stop) = oneshot::channel();
    let (steer, steering) = Steering::interactive(&agent.session.config);
    let shell = UserShell::new(&agent.session);
    let handle = tokio::spawn(async move {
        let result = agent
            .run_steerable(
                prompt.as_deref().map(|p| (p, images.as_slice())),
                |event| {
                    let _ = output.try_send(event);
                },
                async { stop.await.context("terminal disconnected") },
                steering,
            )
            .await;
        (agent, result)
    });
    Active {
        handle,
        cancel: Some(cancel),
        steer: Some(steer),
        shell,
    }
}

fn settings(home: &Path) -> Value {
    freehand_rs::config::document(home)
        .map(Value::Object)
        .unwrap_or_default()
}

fn command_history(home: &Path, cwd: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    home.join("rust-history").join(format!(
        "{:x}.json",
        Sha256::digest(cwd.as_os_str().as_encoded_bytes())
    ))
}

fn history_append(path: &Path, value: &str) -> Result<()> {
    let root = path.parent().context("history directory")?;
    freehand_rs::session::private_dir(root)?;
    let lock = freehand_rs::session::private_file(&path.with_extension("lock"), false)?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let mut history = history_read(path);
    if history.last().is_some_and(|previous| previous == value) {
        return Ok(());
    }
    if history.len() >= 300 {
        history.remove(0);
    }
    history.push(value.into());
    freehand_rs::session::write_json(path, &history)
}

fn history_read(path: &Path) -> Vec<String> {
    std::fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

pub async fn run(
    home: PathBuf,
    agent: Agent,
    mut images: Vec<PathBuf>,
    initial: Option<String>,
) -> Result<()> {
    let mut screen = Screen::enter()?;
    let mut cwd = agent.session.info.cwd.clone();
    let mut view = View::new(&agent);
    let mut agent = Some(agent);
    let mut active: Option<Active> = None;
    let (tx, mut rx) = mpsc::channel(128);
    if let Some(initial) = initial {
        view.add(&format!("› {initial}"));
        if let Some(agent) = agent.take() {
            crate::interactive::include_images(&agent.session.info.cwd, &initial, &mut images);
            let prompt = commands::expand(
                &home,
                &agent.session.info.cwd,
                agent.session.config.trusted,
                &initial,
            )
            .unwrap_or(initial);
            active = Some(begin(
                agent,
                Some(prompt),
                std::mem::take(&mut images),
                tx.clone(),
            ));
        }
    }
    let mut edit_prefix = false;
    let mut escape = None::<std::time::Instant>;
    let mut cleared_draft = None;
    let mut history_at = 0;
    let mut picker: Option<Picker> = None;
    let mut clipboard_files = Vec::new();
    let mut running_clipboard_files = Vec::new();
    let mut history_draft = String::new();
    let mut vim = settings(&home)["editor_mode"] == "vim";
    let mut insert = !vim;
    let mut queued = VecDeque::<String>::new();
    let mut shell: Option<ShellJob> = None;
    let mut shell_note = None;
    let mut completion = None;
    let mut tick = interval(Duration::from_millis(30));
    loop {
        view.draw(&mut screen)?;
        tokio::select! {
            event = rx.recv() => { if let Some(event) = event { view.on_event(event); } }
            result = async {
                match &mut shell {
                    Some(job) => (&mut job.handle).await,
                    None => std::future::pending().await,
                }
            } => {
                let job = shell.take().unwrap();
                match result? {
                    Ok(output) => {
                        view.add(&output);
                        if job.share {
                            let note = Agent::shell_note(&job.command, &output);
                            if let Some(agent) = &mut agent {
                                if let Err(error) = agent.record_shell(&note) { view.add(&error.to_string()); }
                            } else if active.as_ref().and_then(|job| job.steer.as_ref())
                                .is_none_or(|steer| steer.try_send(note.clone()).is_err())
                            {
                                shell_note = Some(note);
                            }
                        }
                    }
                    Err(error) => view.add(&format!("Shell: {error:#}")),
                }
                view.status(if active.is_some() { "Working…" } else { "Ready" });
            }
            result = async {
                match &mut active {
                    Some(job) => (&mut job.handle).await,
                    None => std::future::pending().await,
                }
            } => {
                active = None;
                running_clipboard_files.clear();
                while let Ok(event) = rx.try_recv() { view.on_event(event); }
                let (mut completed, result) = result?;
                if let Some(note) = shell_note.take() {
                    if let Err(error) = completed.record_shell(&note) { view.add(&error.to_string()); }
                }
                agent = Some(completed);
                if let Err(error) = result {
                    view.add(&format!("Error: {error:#}"));
                    if view.input.chars.is_empty() {
                        view.input.set(&std::mem::take(&mut queued).into_iter().collect::<Vec<_>>().join("\n"));
                    }
                } else if let Some(text) = queued.pop_front() {
                    view.add(&format!("› {text}"));
                    let agent = agent.take().unwrap();
                    let mut images = Vec::new();
                    crate::interactive::include_images(&agent.session.info.cwd, &text, &mut images);
                    let prompt = commands::expand(&home, &agent.session.info.cwd, agent.session.config.trusted, &text)
                        .unwrap_or(text);
                    active = Some(begin(agent, Some(prompt), images, tx.clone()));
                }
                view.live.clear();
                if let Some(output) = view.tool_live.take().filter(|s| !s.is_empty()) {
                    view.command_output(&output, None);
                }
                view.status("Ready");
            }
            _ = tick.tick() => {
                if !event::poll(Duration::ZERO)? { continue; }
                let key = match event::read()? {
                    Event::Resize(..) => { view.dirty = true; continue; }
                    Event::Paste(text) => {
                        completion = None;
                        view.input.insert(clean(&text).chars());
                        if let Some(picker) = &mut picker { picker.index = 0; picker.update(&mut view); }
                        view.dirty = true;
                        continue;
                    }
                    Event::Key(key) if key.kind != KeyEventKind::Release => key,
                    _ => continue,
                };
                let KeyEvent { code, modifiers, .. } = key;
                let ctrl = modifiers.contains(KeyModifiers::CONTROL);
                let alt = modifiers.contains(KeyModifiers::ALT);
                if code != KeyCode::Tab { completion = None; }
                if let Some(search) = &mut picker {
                    if matches!(code, KeyCode::Esc | KeyCode::Enter) {
                        let found = if code == KeyCode::Enter { search.update(&mut view) } else { None };
                        let search = picker.take().unwrap();
                        if code == KeyCode::Esc { view.scroll = search.scroll; }
                        let query: String = view.input.chars.iter().collect();
                        view.input = search.draft;
                        view.status("Ready");
                        match search.kind {
                            PickerKind::History => if let Some(found) = found { view.input.set(&found); },
                            PickerKind::Model if code == KeyCode::Enter => if let Some(agent) = agent.as_mut() {
                                let model = found.as_deref().unwrap_or(query.trim());
                                if !model.is_empty() {
                                    match crate::interactive::command(agent, &format!("/model {model}")).await {
                                        Ok(Some(message)) => view.status(&message),
                                        Err(error) => view.status(&error.to_string()),
                                        _ => (),
                                    }
                                }
                            },
                            _ => (),
                        }
                    } else if code == KeyCode::Up || (code == KeyCode::Char('r') && ctrl) {
                        search.index += 1;
                        if search.update(&mut view).is_none() { search.index = 0; search.update(&mut view); }
                    } else if code == KeyCode::Down {
                        search.index = search.index.saturating_sub(1);
                        search.update(&mut view);
                    } else if !ctrl && view.input.edit(code) {
                        search.index = 0;
                        search.update(&mut view);
                    }
                    continue;
                }
                let kind = match code {
                    KeyCode::Char('r') if ctrl => Some(PickerKind::History),
                    KeyCode::Char('f') if ctrl => Some(PickerKind::Conversation),
                    KeyCode::Char('p') if alt && active.is_none() => Some(PickerKind::Model),
                    _ => None,
                };
                if let Some(kind) = kind {
                    let choices = match kind {
                        PickerKind::History => history_read(&command_history(&home, &cwd)),
                        PickerKind::Conversation => Vec::new(),
                        PickerKind::Model => {
                            let current = agent.as_ref().unwrap();
                            freehand_rs::models::choices(&home, &current.session.config)
                        }
                    };
                    let found = Picker { kind, choices, draft: std::mem::take(&mut view.input),
                        scroll: view.scroll, index: 0 };
                    found.update(&mut view);
                    picker = Some(found);
                    continue;
                }
                let second_escape = if code == KeyCode::Esc {
                    let old = escape.replace(std::time::Instant::now());
                    old.is_some_and(|at| at.elapsed() < Duration::from_millis(650))
                } else { escape = None; false };
                if second_escape && active.is_none() && shell.is_none() {
                    escape = None;
                    if view.input.chars.is_empty() {
                        if let Some(agent) = &mut agent {
                            drop(screen);
                            let result = crate::terminal_rewind::rewind(&mut agent.session).await;
                            screen = Screen::enter()?;
                            show_rewind(&mut view, agent, &mut images, &mut clipboard_files, result);
                        }
                    } else {
                        cleared_draft = Some(std::mem::take(&mut view.input));
                        view.status("Draft cleared · Up to put it back");
                    }
                    continue;
                }
                let external_editor = (ctrl && code == KeyCode::Char('g'))
                    || (edit_prefix && ctrl && code == KeyCode::Char('e'));
                edit_prefix = ctrl && code == KeyCode::Char('x');
                if edit_prefix { continue; }
                if external_editor {
                    let text: String = view.input.chars.iter().collect();
                    match screen.with_terminal(|| edit_draft(&text, &cwd)) {
                        Ok(edited) => { view.input.set(&edited); view.status("Draft updated"); }
                        Err(error) => view.status(&error.to_string()),
                    }
                    continue;
                }
                match code {
                    KeyCode::Esc if shell.is_some() => {
                        shell.take();
                        view.status("Shell stopped");
                    }
                    KeyCode::Esc if active.is_some() => {
                        if let Some(cancel) = active.as_mut().and_then(|job| job.cancel.take()) {
                            let _ = cancel.send(());
                            view.status("Cancelling…");
                        }
                    }
                    KeyCode::Esc if vim => { insert = false; view.status("Vim normal"); }
                    KeyCode::Char('i') if vim && !insert && !ctrl => { insert = true; view.status("Vim insert"); }
                    KeyCode::Char('h') if vim && !insert && !ctrl => { view.dirty |= view.input.edit(KeyCode::Left); }
                    KeyCode::Char('l') if vim && !insert && !ctrl => { view.dirty |= view.input.edit(KeyCode::Right); }
                    KeyCode::Char('x') if vim && !insert && !ctrl => { view.dirty |= view.input.edit(KeyCode::Delete); }
                    KeyCode::Char('0') if vim && !insert && !ctrl => { view.dirty |= view.input.edit(KeyCode::Home); }
                    KeyCode::Char('$') if vim && !insert && !ctrl => { view.dirty |= view.input.edit(KeyCode::End); }
                    KeyCode::Char('b') if (vim && !insert && !ctrl) || alt => {
                        view.input.cursor = view.input.previous_word(); view.dirty = true;
                    }
                    KeyCode::Char('w') if vim && !insert && !ctrl => {
                        view.input.cursor = view.input.next_word(); view.dirty = true;
                    }
                    KeyCode::Char('f') if alt => { view.input.cursor = view.input.next_word(); view.dirty = true; }
                    KeyCode::Char('a') if ctrl => { view.dirty |= view.input.edit(KeyCode::Home); }
                    KeyCode::Char('e') if ctrl => { view.dirty |= view.input.edit(KeyCode::End); }
                    KeyCode::Char('v') if ctrl && active.is_none() => {
                        if images.len() >= 8 { view.status("Attach at most eight images"); }
                        else {
                            match clipboard_image().await {
                                Ok(file) => {
                                    images.push(file.path().to_owned());
                                    clipboard_files.push(file);
                                    view.status(&format!("Clipboard image attached · {} image(s)", images.len()));
                                }
                                Err(error) => view.status(&error.to_string()),
                            }
                        }
                    }
                    KeyCode::Char('o') if ctrl => view.toggle_output(),
                    KeyCode::Char('l') if ctrl => view.dirty = true,
                    KeyCode::Char('j') if ctrl => { view.input.insert(['\n']); view.dirty = true; }
                    KeyCode::End if view.scroll > 0 => { view.scroll = 0; view.dirty = true; }
                    KeyCode::Char('w') if ctrl => {
                        view.input.remove(view.input.previous_word(), view.input.cursor); view.dirty = true;
                    }
                    KeyCode::Char('u') if ctrl && active.is_some() => {
                        if let Some(text) = queued.pop_back() {
                            view.input.set(&text);
                            view.status("Queued message withdrawn");
                        }
                    }
                    KeyCode::Char('u') if ctrl => { view.input.remove(0, view.input.cursor); view.dirty = true; }
                    KeyCode::Char('c') if ctrl => {
                        if shell.take().is_some() {
                            view.status("Shell stopped");
                        } else if let Some(cancel) = active.as_mut().and_then(|job| job.cancel.take()) {
                            let _ = cancel.send(());
                            view.status("Cancelling…");
                        } else if active.is_none() { view.input.take(); view.dirty = true; }
                    }
                    KeyCode::Char('d') if ctrl && active.is_none() && view.input.chars.is_empty() => break,
                    KeyCode::PageUp => {
                        view.scroll = (view.scroll + 10).min(view.lines.len().saturating_sub(1));
                        view.dirty = true;
                    }
                    KeyCode::PageDown => { view.scroll = view.scroll.saturating_sub(10); view.dirty = true; }
                    KeyCode::Up if view.input.chars.is_empty() && cleared_draft.is_some() => {
                        view.input = cleared_draft.take().unwrap();
                        view.dirty = true;
                    }
                    KeyCode::Up | KeyCode::Down if active.is_none() => {
                        if let Some(current) = agent.as_ref() {
                            let history = history_read(&command_history(&home, &current.session.info.cwd));
                            if code == KeyCode::Up && !history.is_empty() {
                                if history_at == 0 { history_draft = view.input.chars.iter().collect(); }
                                history_at = (history_at + 1).min(history.len());
                            } else if code == KeyCode::Down && history_at > 0 {
                                history_at -= 1;
                            } else { continue; }
                            let text = history.iter().rev().nth(history_at.saturating_sub(1))
                                .filter(|_| history_at > 0).map(String::as_str).unwrap_or(&history_draft);
                            view.input.set(text);
                            view.dirty = true;
                        }
                    }
                    KeyCode::Tab if insert && !ctrl => {
                        if let Some(current) = agent.as_ref() {
                            if completion.is_none() { completion = Completion::find(&view.input, &home, current); }
                            if let Some(found) = completion.as_mut() { found.apply(&mut view.input); view.dirty = true; }
                        }
                    }
                    KeyCode::Enter => {
                        if alt || modifiers.contains(KeyModifiers::SHIFT) {
                            view.input.insert(['\n']); view.dirty = true; continue;
                        }
                        let line: String = view.input.chars.iter().collect();
                        let line = line.trim();
                        if let Some(command) = line.strip_prefix('!') {
                            if shell.is_some() { view.status("A shell command is running · Esc stops it"); continue; }
                            let (command, share) = command.strip_prefix('!')
                                .map_or((command, true), |cmd| (cmd, false));
                            let command = command.trim();
                            if command.is_empty() { view.status("Enter a shell command after !"); continue; }
                            let Some(runner) = active.as_ref().map(|job| job.shell.clone())
                                .or_else(|| agent.as_ref().map(|agent| UserShell::new(&agent.session)))
                            else { continue; };
                            view.input.take();
                            let _ = history_append(&command_history(&home, &cwd), line);
                            history_at = 0;
                            view.add(&format!("$ {command}"));
                            view.status("Shell running · Esc stops it");
                            let cmd = command.to_owned();
                            let handle = tokio::spawn(async move { runner.run(&cmd, |_| {}).await });
                            shell = Some(ShellJob { handle, command: command.to_owned(), share });
                            continue;
                        }
                        if let Some(job) = &active {
                            if ctrl {
                                let text = view.input.take();
                                if !text.trim().is_empty() {
                                    view.add(&format!("Queued: {}", text.trim()));
                                    queued.push_back(text);
                                }
                                continue;
                            }
                            if let Some(steer) = &job.steer {
                                let text: String = view.input.chars.iter().collect();
                                if !text.trim().is_empty() && steer.try_send(text.trim().to_owned()).is_ok() {
                                    view.input.take();
                                    view.add(&format!("You (steering): {}", text.trim()));
                                    view.scroll = 0;
                                }
                            }
                            continue;
                        }
                        if shell.is_some() { view.status("A shell command is running · Esc stops it"); continue; }
                        let Some(current) = agent.as_mut() else { continue; };
                        let input = view.input.take();
                        let text = input.trim();
                        view.scroll = 0;
                        view.dirty = true;
                        history_at = 0;
                        if !text.is_empty() {
                            let path = command_history(&home, &current.session.info.cwd);
                            if let Err(error) = history_append(&path, text) { view.status(&error.to_string()); }
                        }
                        match text {
                            "" if images.is_empty() => (),
                            "/quit" | "/exit" => break,
                            "/help" => {
                                view.add("/model · /effort · /resume · /rename · /fork · /new · /context · /usage\n\
                                    /mcp · /thinking · /theme · /copy · /export · /vim · /diff · /undo · /skills\n\
                                    /login · /logout · Ctrl+O toggles command output\n\
                                    /rewind or Esc Esc · pick a conversation turn\n\
                                    /retry · /quit · Ctrl+G edits draft · Ctrl+Enter queues · Ctrl+U withdraws · \
                                    Ctrl+C cancels\n\
                                    Ctrl+R input history · Ctrl+F conversation · Alt+P model · Ctrl+V image\n\
                                    ! shell · !! private shell");
                            }
                            "/vim" => {
                                vim = !vim; insert = !vim;
                                freehand_rs::config::edit_document(&home, |data| {
                                    data.insert("editor_mode".into(), serde_json::json!(if vim { "vim" } else { "emacs" }));
                                    Ok(())
                                })?;
                                view.status(if vim { "Vim normal" } else { "Emacs" });
                            }
                            "/skills" => {
                                let cwd = &current.session.info.cwd;
                                let trusted = current.session.config.trusted;
                                for skill in commands::skills(&home, cwd, trusted) {
                                    view.add(&format!("{}  {}", skill.name, skill.description));
                                }
                            }
                            "/undo" | "/rewind" => {
                                drop(screen);
                                if text == "/undo" {
                                    let result = crate::terminal_rewind::undo(&current.session).await;
                                    screen = Screen::enter()?;
                                    view.add(&result.unwrap_or_else(|error| error.to_string()));
                                } else {
                                    let result = crate::terminal_rewind::rewind(&mut current.session).await;
                                    screen = Screen::enter()?;
                                    show_rewind(&mut view, current, &mut images, &mut clipboard_files, result);
                                }
                            }
                            "/retry" => {
                                view.status("Retrying…");
                                active = Some(begin(agent.take().unwrap(), None, Vec::new(), tx.clone()));
                            }
                            _ => {
                                let old = current.session.info.id.clone();
                                let command = text.split_whitespace().next().unwrap_or_default();
                                if matches!(command, "/login" | "/logout" | "/context") {
                                    drop(screen);
                                    let result = crate::interactive::command(current, text).await;
                                    screen = Screen::enter()?;
                                    view.add(&result.unwrap_or_else(|error| Some(error.to_string())).unwrap_or_default());
                                    continue;
                                }
                                match crate::interactive::command(current, text).await {
                                    Ok(Some(response)) => {
                                        if old != current.session.info.id {
                                            cwd.clone_from(&current.session.info.cwd);
                                            view = View::new(current);
                                        }
                                        view.thinking = settings(&home)["show_thinking"] == "full";
                                        view.add(&response);
                                        continue;
                                    }
                                    Err(error) => { view.add(&error.to_string()); continue; }
                                    Ok(None) => ()
                                }
                                let text = if text.is_empty() { "(see the image)" } else { text };
                                let prompt = commands::expand(&home, &current.session.info.cwd,
                                    current.session.config.trusted, text).unwrap_or_else(|| text.to_owned());
                                view.add(&format!("› {text}"));
                                view.status("Starting…");
                                running_clipboard_files = std::mem::take(&mut clipboard_files);
                                let mut images = std::mem::take(&mut images);
                                crate::interactive::include_images(&current.session.info.cwd, text, &mut images);
                                active = Some(begin(agent.take().unwrap(), Some(prompt), images, tx.clone()));
                            }
                        }
                    }
                    _ if !ctrl && insert => { view.dirty |= view.input.edit(code); }
                    _ => (),
                }
            }
        }
    }
    drop(screen);
    if agent
        .as_ref()
        .is_some_and(|agent| agent.session.info.calls > 0)
    {
        let mut out = io::stdout().lock();
        for line in &view.lines {
            writeln!(out, "{}", line.display(false))?;
        }
        if let Some(agent) = agent {
            writeln!(
                out,
                "Session saved. Resume with: freehand-rs --resume {}",
                agent.session.info.id
            )?;
        }
    }
    Ok(())
}

fn show_rewind(
    view: &mut View,
    agent: &Agent,
    images: &mut Vec<PathBuf>,
    clipboard_files: &mut Vec<tempfile::NamedTempFile>,
    result: Result<crate::terminal_rewind::Rewind>,
) {
    match result {
        Ok(rewind) => {
            if let Some((text, files)) = rewind.draft {
                *view = View::new(agent);
                view.input.set(&text);
                *images = files.iter().map(|file| file.path().to_owned()).collect();
                *clipboard_files = files;
            }
            view.add(&rewind.message);
        }
        Err(error) => view.add(&error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_output_can_be_expanded_during_and_after_execution() {
        let temp = tempfile::tempdir().unwrap();
        let cfg = freehand_rs::config::Config::new(Default::default(), Default::default(), false)
            .unwrap();
        let http = freehand_rs::auth::client().unwrap();
        let agent = Agent {
            session: freehand_rs::session::Session::create(
                temp.path(),
                temp.path().to_owned(),
                cfg,
            )
            .unwrap(),
            store: freehand_rs::auth::Store::new(temp.path(), http.clone()),
            http,
        };
        let mut view = View::new(&agent);
        view.on_event(serde_json::json!({"type":"tool_start","args":{}}));
        view.on_event(serde_json::json!({"type":"tool_output","text":"first line\nlatest line\n"}));
        assert_eq!(view.live_text(), Some("latest line"));
        view.toggle_output();
        assert_eq!(view.live_text(), Some("first line\nlatest line\n"));
        view.on_event(
            serde_json::json!({"type":"tool_end","result":"first line\nlatest line\n[exit 0]"}),
        );
        assert_eq!(view.live_text(), None);
        assert!(
            view.lines
                .back()
                .unwrap()
                .display(view.output_expanded)
                .contains("first line")
        );
        view.toggle_output();
        let summary = view.lines.back().unwrap().display(view.output_expanded);
        assert!(!summary.contains("first line"));
        assert!(summary.contains("[exit 0]"));
        let full = temp.path().join("tool-log");
        std::fs::write(&full, "Complete output, not the model preview.").unwrap();
        view.on_event(
            serde_json::json!({"type":"tool_end","result":"[output shortened; see log]\n[exit 0]",
            "output_file":full}),
        );
        let row = view.lines.back().unwrap();
        assert!(!row.display(false).contains("Complete output"));
        assert!(row.display(true).contains("Complete output"));
    }

    #[test]
    fn composer_keeps_a_wide_cursor_in_view_and_removes_control_codes() {
        let mut input = Composer::default();
        input.insert(clean("가界ab\u{1b}").chars());
        assert_eq!(input.view(5), ("界ab".into(), 4));
        input.edit(KeyCode::Left);
        input.edit(KeyCode::Backspace);
        input.edit(KeyCode::Home);
        assert_eq!(input.view(3), ("가".into(), 0));
        assert_eq!(input.take(), "가界b");
        assert_eq!(wrap("가界ab\nshort", 4), ["가界", "ab", "shor", "t"]);
    }
}
