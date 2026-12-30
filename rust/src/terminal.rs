//! Interactive terminal state and input routing. Render a local view of agent events while
//! keeping draft editing and terminal lifetimes independent of persisted conversation content.

mod card;
pub(crate) mod layout;
mod model_cache;
mod scroll;

use anyhow::{Context, Result, ensure};
use crossterm::{
    SynchronizedUpdate,
    cursor::{Hide, MoveTo, Show},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    },
    execute, queue,
    style::{
        Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
    },
    terminal::{
        self, Clear, ClearType, EnableLineWrap, EnterAlternateScreen, LeaveAlternateScreen,
    },
};
use freehand_rs::{
    agent::{Agent, Steering, UserShell},
    commands,
    config::Config,
    models,
};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::VecDeque,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::interval,
};
use unicode_width::UnicodeWidthChar;

use layout::{Footer, Palette, fit};
use model_cache::ModelCache;

const SCROLLBACK_ROWS: usize = 5000;
const MESSAGE_CHARS: usize = 16_000;
const EDITOR_BYTES: usize = 16 * 1024 * 1024;

struct Screen(io::Stdout, bool);
impl Screen {
    fn enter() -> Result<Self> {
        ensure!(
            io::stdin().is_terminal() && io::stdout().is_terminal(),
            "--tui requires a terminal"
        );
        terminal::enable_raw_mode()?;
        let mut screen = Self(io::stdout(), false);
        execute!(screen.0, EnterAlternateScreen, EnableBracketedPaste, Show)?;
        Ok(screen)
    }

    fn mouse(&mut self, enabled: bool) -> Result<()> {
        if enabled && !self.1 {
            execute!(self.0, EnableMouseCapture)?;
        } else if !enabled && self.1 {
            execute!(self.0, DisableMouseCapture)?;
        }
        self.1 = enabled;
        Ok(())
    }

    // Temporarily release terminal modes so external editors and prompts can use the normal screen.
    fn with_terminal<T>(&mut self, action: impl FnOnce() -> Result<T>) -> Result<T> {
        let mouse = self.1;
        self.mouse(false)?;
        execute!(self.0, DisableBracketedPaste, Show, LeaveAlternateScreen)?;
        terminal::disable_raw_mode()?;
        let result = action();
        terminal::enable_raw_mode()?;
        execute!(self.0, EnterAlternateScreen, EnableBracketedPaste, Show)?;
        self.mouse(mouse)?;
        result
    }
}
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.mouse(false);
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
        let chars: Vec<_> = text.into_iter().collect();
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
    fn text(&self) -> String {
        self.chars.iter().collect()
    }

    // Use terminal cell widths for layout; byte or character counts can put the cursor inside a wide glyph.
    fn display(&self, columns: usize, height: usize) -> (Vec<String>, usize, usize) {
        let columns = columns.max(1);
        let height = height.max(1);
        if self.chars.len() < columns
            && self.chars.iter().all(|c| c.is_ascii_graphic() || *c == ' ')
        {
            return (vec![self.text()], 0, self.cursor);
        }
        // Lines ending before this point cannot be visible, even if every line fits without wrapping.
        let first = self.chars[..self.cursor]
            .iter()
            .rev()
            .enumerate()
            .filter(|(_, c)| **c == '\n')
            .nth(height - 1)
            .map_or(0, |(distance, _)| self.cursor - distance);
        let mut rows = VecDeque::from([String::new()]);
        let mut col = 0;
        let mut caret = None;
        for at in first..=self.chars.len() {
            let c = self.chars.get(at).copied().unwrap_or('\0');
            let w = width(c);
            let wrap = (col + w > columns || (at == self.cursor && col == columns)) && c != '\n';
            if at == self.cursor && !wrap {
                caret = Some((rows.len() - 1, col.min(columns - 1)));
            }
            if wrap || c == '\n' {
                if rows.len() == height {
                    if caret.is_some() {
                        break;
                    }
                    let mut row = rows.pop_front().unwrap();
                    row.clear();
                    rows.push_back(row);
                } else {
                    rows.push_back(String::new());
                }
                col = 0;
                if at == self.cursor && wrap {
                    caret = Some((rows.len() - 1, 0));
                }
            }
            if c != '\n' && at < self.chars.len() && w <= columns {
                rows.back_mut().unwrap().push(c);
                col += w;
            }
        }
        let (row, column) = caret.expect("cursor is inside the draft");
        (rows.into(), row, column)
    }

    fn vertical(&mut self, up: bool) -> bool {
        let start = self.chars[..self.cursor]
            .iter()
            .rposition(|&c| c == '\n')
            .map_or(0, |i| i + 1);
        let col = self.cursor - start;
        if up {
            let Some(end) = start.checked_sub(1) else {
                return false;
            };
            let from = self.chars[..end]
                .iter()
                .rposition(|&c| c == '\n')
                .map_or(0, |i| i + 1);
            self.cursor = (from + col).min(end);
        } else {
            let Some(from) = self.chars[self.cursor..].iter().position(|&c| c == '\n') else {
                return false;
            };
            let from = self.cursor + from + 1;
            let end = self.chars[from..]
                .iter()
                .position(|&c| c == '\n')
                .map_or(self.chars.len(), |i| from + i);
            self.cursor = (from + col).min(end);
        }
        true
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
        .take((EDITOR_BYTES + 1) as u64)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() <= EDITOR_BYTES,
        "edited draft is too long; draft kept"
    );
    let text = clean(&text.replace("\r\n", "\n"));
    Ok(text)
}

#[derive(Clone, Copy)]
enum PickerKind {
    History,
    Conversation,
    Model,
    Select(&'static str, &'static str),
}

enum ResumeEdit {
    Rename(String),
    Trash(String),
}

struct Picker {
    everywhere: bool,
    choose_model_after: bool,
    edit_session: Option<ResumeEdit>,
    loading: Option<Value>,
    model_source: Option<String>,
    prices: Option<freehand_rs::usage::ReportPrices>,
    kind: PickerKind,
    draft: Composer,
    scroll: usize,
    index: usize,
    choices: Vec<String>,
    moving: bool,
}

impl Picker {
    fn open(kind: PickerKind, choices: Vec<String>, view: &mut View) -> Self {
        let picker = Self {
            everywhere: false,
            choose_model_after: false,
            edit_session: None,
            loading: None,
            model_source: None,
            prices: None,
            kind,
            choices,
            draft: std::mem::take(&mut view.input),
            scroll: view.scroll,
            index: 0,
            moving: false,
        };
        picker.update(view);
        picker
    }

    fn label(&self) -> &'static str {
        match &self.edit_session {
            Some(ResumeEdit::Rename(_)) => return "Rename session · Enter saves · Esc cancels",
            Some(ResumeEdit::Trash(_)) => {
                return "Move to Trash? Type yes and press Enter · Esc cancels";
            }
            None => (),
        }
        match self.kind {
            PickerKind::Model if self.loading.is_some() => "Loading models…",
            PickerKind::Model => "Switch model · Ctrl+R refresh · Ctrl+B connections",
            PickerKind::History => "Search input history",
            PickerKind::Conversation => "Find conversation",
            PickerKind::Select("/resume", _) if self.everywhere => {
                "All folders · Ctrl+A here · Ctrl+R rename · Ctrl+D delete"
            }
            PickerKind::Select(_, _) if self.choose_model_after => {
                "Switch connection, then choose model"
            }
            PickerKind::Select(_, title) => title,
        }
    }

    fn resume_key(
        &mut self,
        view: &mut View,
        agent: &Agent,
        code: KeyCode,
        ctrl: bool,
    ) -> Result<bool> {
        let home = agent.session.home();
        if self.edit_session.is_some() {
            if code == KeyCode::Enter {
                let input = view.input.text();
                let input = input.trim();
                let edit = self.edit_session.as_ref().unwrap();
                let id = match edit {
                    ResumeEdit::Rename(id) | ResumeEdit::Trash(id) => id,
                };
                if !input.is_empty() && (matches!(edit, ResumeEdit::Rename(_)) || input == "yes") {
                    let info = freehand_rs::session::find(home, &agent.session.info.cwd, Some(id))?;
                    ensure!(
                        info.id == *id && info.id != agent.session.info.id,
                        "Choose another session"
                    );
                    let mut target = freehand_rs::session::Session::open(home, info)?;
                    match edit {
                        ResumeEdit::Rename(_) => target.rename(input)?,
                        ResumeEdit::Trash(_) => target.trash()?,
                    }
                }
            } else if code != KeyCode::Esc && !(ctrl && code == KeyCode::Char('c')) {
                if !ctrl {
                    view.input.edit(code);
                    self.update(view);
                }
                return Ok(true);
            }
            self.edit_session = None;
            view.input.take();
        } else if ctrl && code == KeyCode::Char('a') {
            self.everywhere = !self.everywhere;
        } else if ctrl && matches!(code, KeyCode::Char('r' | 'd')) {
            let Some(row) = self.update(view) else {
                return Ok(true);
            };
            let Some((id, title)) = row.split_once("  ") else {
                return Ok(true);
            };
            view.input.take();
            self.edit_session = Some(if code == KeyCode::Char('r') {
                view.input.set(title);
                ResumeEdit::Rename(id.into())
            } else {
                ResumeEdit::Trash(id.into())
            });
            self.choices = vec![row];
            self.update(view);
            return Ok(true);
        } else {
            return Ok(false);
        }
        self.index = 0;
        self.choices = session_choices(agent, self.everywhere)?;
        self.update(view);
        Ok(true)
    }

    fn offered(&self, query: &str) -> Vec<&str> {
        let source = self
            .model_source
            .as_deref()
            .unwrap_or_default()
            .to_lowercase();
        let mut choices: Vec<_> = self
            .choices
            .iter()
            .map(String::as_str)
            .filter(|line| {
                if self.edit_session.is_some() || query.is_empty() {
                    return true;
                }
                let text = clean(line).to_lowercase();
                if matches!(self.kind, PickerKind::Model) {
                    query
                        .split_whitespace()
                        .all(|word| text.contains(word) || source.contains(word))
                } else {
                    text.contains(query)
                }
            })
            .collect();
        if matches!(self.kind, PickerKind::History) {
            choices.reverse();
        }
        choices
    }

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
                    view.scroll = view
                        .entries(columns)
                        .take(
                            at + usize::from(at >= view.after_live() && view.live_text().is_some()),
                        )
                        .map(|(text, tone)| gutter(&text, tone, columns, usize::MAX).len())
                        .sum();
                }
                (
                    "Find conversation",
                    line.map(|(_, line)| line.display(view.output_expanded).into_owned()),
                )
            }
            _ => {
                let choices = self.offered(&query);
                let found = choices.get(self.index).map(|&s| s.to_owned());
                let options = choices
                    .iter()
                    .map(|&s| {
                        let id = clean(s).replace(char::is_control, " ");
                        let label = match &self.model_source {
                            Some(source) => format!("{id} · {source}"),
                            None => id,
                        };
                        match self.prices.as_ref().and_then(|prices| prices.label(s)) {
                            Some(price) => format!("{label} · {price}"),
                            None => label,
                        }
                    })
                    .collect();
                view.modal = Some((self.label().into(), options));
                view.menu_index = self.index;
                view.dirty = true;
                (self.label(), found)
            }
        };
        if matches!(self.kind, PickerKind::Conversation) {
            view.modal = Some((
                label.into(),
                vec![found.clone().unwrap_or_else(|| "Type to search".into())],
            ));
            view.menu_index = 0;
            view.dirty = true;
        }
        found
    }
}

async fn clipboard_image() -> Result<tempfile::NamedTempFile> {
    const LIMIT: usize = freehand_rs::attachments::INPUT_MAX;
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
    let mut failure = "install wl-clipboard or xclip to paste images".to_owned();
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
        match tokio::time::timeout(Duration::from_secs(3), output.read_to_end(&mut data)).await {
            Ok(Ok(_)) => failure = "no supported image on the clipboard".into(),
            Ok(Err(e)) => {
                failure = format!("{program}: {e}");
                continue;
            }
            Err(_) => {
                failure = format!("{program} did not answer");
                continue;
            }
        }
        ensure!(
            data.len() <= LIMIT,
            "clipboard image exceeds the attachment limit"
        );
        if freehand_rs::provider::image_mime(&data).is_some() {
            file.write_all(&data)?;
            return Ok(file);
        }
    }
    anyhow::bail!(failure)
}

struct FileMenu {
    token: String,
    choices: Vec<(String, String)>,
}

#[derive(Clone, Copy)]
enum Tone {
    Banner { row: u8, label: u8 },
    Plain,
    User,
    Reply,
    Receipt,
    Info,
}

enum Scrollback {
    Text(String, Tone),
    Reply(layout::Markdown),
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
            Self::Text(text, _) => Cow::Borrowed(text),
            Self::Reply(reply) => Cow::Borrowed(reply.plain()),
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
    card: Option<card::Card>,
    banner: Footer,
    footer: Footer,
    palette: Palette,
    commands: Vec<(String, String)>,
    skill_names: Vec<String>,
    lines: VecDeque<Scrollback>,
    pane: scroll::Pane,
    input: Composer,
    cleared_draft: Option<Composer>,
    history_draft: String,
    history_at: usize,
    images: Vec<PathBuf>,
    clipboard_files: Vec<tempfile::NamedTempFile>,
    next_prompt: Option<String>,
    scroll: usize,
    dirty: bool,
    status: String,
    flash: Option<Instant>,
    turn: Option<Instant>,
    shown_second: u64,
    live_at: Option<usize>,
    live: String,
    tool_live: Option<String>,
    output_expanded: bool,
    thinking: bool,
    summary: String,
    shortcuts: Option<usize>,
    shortcut_pages: usize,
    menu_index: usize,
    menu_closed: bool,
    files: Option<FileMenu>,
    modal: Option<(String, Vec<String>)>,
    vim_normal: bool,
}

impl View {
    fn new(agent: &Agent) -> Self {
        let prefs = settings(agent.session.home());
        let mut view = Self {
            banner: Footer::new(agent),
            footer: Footer::new(agent),
            palette: Palette::new(
                prefs["theme"].as_str(),
                std::env::var("COLORFGBG").ok().as_deref(),
            ),
            skill_names: Vec::new(),
            commands: layout::COMMANDS
                .iter()
                .map(|&(_, c, d)| (c.into(), d.into()))
                .collect(),
            lines: VecDeque::new(),
            pane: scroll::Pane::default(),
            input: Composer::default(),
            cleared_draft: None,
            history_draft: String::new(),
            history_at: 0,
            images: Vec::new(),
            clipboard_files: Vec::new(),
            next_prompt: None,
            scroll: 0,
            dirty: true,
            status: String::new(),
            flash: None,
            turn: None,
            shown_second: 0,
            live_at: None,
            live: String::new(),
            tool_live: None,
            output_expanded: false,
            thinking: prefs["show_thinking"] == "full",
            summary: String::new(),
            shortcuts: None,
            shortcut_pages: 1,
            menu_index: 0,
            menu_closed: false,
            files: None,
            modal: None,
            card: None,
            vim_normal: false,
        };
        for (name, command) in commands::available(
            agent.session.home(),
            &agent.session.info.cwd,
            agent.session.config.trusted,
        ) {
            let name = format!("/{name}");
            if !view.commands.iter().any(|(known, _)| *known == name) {
                if command.is_skill() {
                    view.skill_names.push(name.clone());
                }
                view.commands.push((name, command.description));
            }
        }
        let history = agent
            .session
            .history_items()
            .unwrap_or_else(|_| agent.session.items.clone());
        for item in &history {
            let content = crate::interactive::text(item);
            match item["role"].as_str() {
                Some("user") => {
                    let message = freehand_rs::instructions::user_text(&content);
                    if !message.starts_with("[harness]") {
                        view.user(message);
                    }
                }
                Some("assistant") => view.reply(&content),
                _ => (),
            }
        }
        view
    }
    fn switch_session(&mut self, agent: &Agent) {
        let attached = !self.images.is_empty();
        *self = Self::new(agent);
        if attached {
            self.add("Session changed. Previous images detached; attach them again to send here.");
        }
    }
    fn push(&mut self, line: Scrollback) {
        self.lines.push_back(line);
        self.dirty = true;
    }
    fn styled(&mut self, text: &str, tone: Tone) {
        let limited: String = text.chars().take(MESSAGE_CHARS).collect();
        self.push(Scrollback::Text(clean(&limited), tone));
    }
    fn add(&mut self, text: &str) {
        self.styled(text, Tone::Plain);
    }
    fn user(&mut self, text: &str) {
        // A steering message must not move the output already on screen below it.
        if self.live_text().is_some() {
            self.live_at.get_or_insert(self.lines.len());
        }
        let lines: Vec<_> = text.lines().collect();
        if lines.len() > 12 {
            self.styled(
                &format!(
                    "{}
… {} more lines
{}",
                    lines[..6].join(
                        "
"
                    ),
                    lines.len() - 9,
                    lines[lines.len() - 3..].join(
                        "
"
                    )
                ),
                Tone::User,
            );
        } else {
            self.styled(text, Tone::User);
        }
    }
    fn complete_output(&mut self, line: Scrollback) {
        let at = self.live_at.take().unwrap_or(self.lines.len());
        self.lines.insert(at, line);
        self.dirty = true;
    }
    fn reply(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.complete_output(Scrollback::Reply(layout::markdown(text)));
        } else {
            self.live_at = None;
        }
    }
    fn start_turn(&mut self) {
        self.turn = Some(Instant::now());
        self.shown_second = 0;
        self.status("Starting…");
    }
    fn finish_turn(&mut self, result: &Result<String>) {
        self.card = None;
        self.flush_summary();
        self.live.clear();
        if let Some(output) = self.tool_live.take().filter(|s| !s.is_empty()) {
            self.command_output(&output, None);
        }
        self.live_at = None;
        if let Some(started) = self.turn.take() {
            if result.is_ok() {
                self.styled(
                    &format!(
                        "Worked for {}",
                        layout::duration(started.elapsed().as_secs())
                    ),
                    Tone::Receipt,
                );
            }
        }
        self.status("");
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
        self.complete_output(Scrollback::Command {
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
        if !self.summary.is_empty() {
            return Some(&self.summary);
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
        self.flash = (!status.is_empty()).then(|| Instant::now() + Duration::from_secs(4));
        self.status = clean(status).replace('\n', " ");
        self.dirty = true;
    }
    async fn paste_image(&mut self) {
        if self.images.len() >= 8 {
            self.status("Attach at most eight images");
            return;
        }
        match clipboard_image().await {
            Ok(file) => {
                self.images.push(file.path().to_owned());
                self.clipboard_files.push(file);
                self.status(&format!(
                    "Clipboard image attached · {} image(s)",
                    self.images.len()
                ));
            }
            Err(error) => self.status(&error.to_string()),
        }
    }
    async fn copy(&mut self, text: &str) {
        match crate::interactive::clipboard(text).await {
            Ok(()) => self.status("Copied to the clipboard"),
            Err(error) => self.add(&error.to_string()),
        }
    }
    fn appearance(&mut self, prefs: &Value) {
        self.thinking = prefs["show_thinking"] == "full";
        if !self.thinking && !self.summary.is_empty() {
            self.live_at = None;
            self.summary.clear();
        }
        self.palette = Palette::new(
            prefs["theme"].as_str(),
            std::env::var("COLORFGBG").ok().as_deref(),
        );
        self.dirty = true;
    }
    fn flush_summary(&mut self) {
        if !self.summary.is_empty() {
            let summary = std::mem::take(&mut self.summary);
            let limited = summary.chars().take(MESSAGE_CHARS).collect();
            self.complete_output(Scrollback::Text(limited, Tone::Info));
        }
    }
    fn on_event(&mut self, event: Value) {
        if event["type"] != "reasoning_delta" {
            self.flush_summary();
        }
        match event["type"].as_str() {
            Some("text") => {
                self.live.clear();
                self.reply(event["text"].as_str().unwrap_or_default());
            }
            Some("text_delta") => {
                if self.status != "Writing…" {
                    self.status("Writing…");
                }
                let text = event["text"].as_str().unwrap_or_default();
                if self.live.len() < 64_000 {
                    self.live.push_str(&clean(text));
                }
                self.dirty = true;
            }
            Some("question") => {
                if event["group"]["wait"] == true {
                    self.card = Some(card::Card::new(event["group"].clone()));
                    self.status("Waiting for your answer · F2");
                } else {
                    self.add("Question pending · F2 to answer or skip");
                }
            }
            Some("model_call") => {
                self.live_at = None;
                self.live.clear();
                self.status("Waiting for model…");
            }
            Some("tool_start") => {
                self.live_at = None;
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
            Some("reasoning_delta") => {
                if self.status != "Thinking…" {
                    self.status("Thinking…");
                }
                if self.thinking && self.summary.len() < 64_000 {
                    self.summary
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
            Some("retry") => {
                self.live.clear();
                self.status(&format!("Retrying in {}s…", event["wait_s"]));
            }
            Some("transport_fallback") => self.add(event["reason"].as_str().unwrap_or_default()),
            Some("snapshot_error") => self.add(event["message"].as_str().unwrap_or_default()),
            _ => (),
        }
    }
    fn file_token(&self) -> Option<(usize, String)> {
        if self.input.cursor != self.input.chars.len() || self.modal.is_some() {
            return None;
        }
        let start = self
            .input
            .chars
            .iter()
            .rposition(|ch| ch.is_whitespace())
            .map_or(0, |n| n + 1);
        let token: String = self.input.chars[start..].iter().collect();
        token.starts_with('@').then_some((start, token))
    }

    fn refresh_files(&mut self, cwd: &Path, home: &Path) {
        let Some((_, token)) = self.file_token() else {
            self.files = None;
            return;
        };
        if self
            .files
            .as_ref()
            .is_some_and(|files| files.token == token)
        {
            return;
        }
        let choices = crate::workbench::file_matches(cwd, home, &token[1..])
            .into_iter()
            .filter_map(|path| Some((format!("@{}", shlex::try_quote(&path).ok()?), clean(&path))))
            .collect();
        self.files = Some(FileMenu { token, choices });
    }

    fn skill_token(&self) -> Option<usize> {
        let chars = &self.input.chars;
        let cursor = self.input.cursor;
        let start = chars[..cursor].iter().rposition(|ch| ch.is_whitespace())? + 1;
        (chars.get(start) == Some(&'/')
            && cursor > start
            && !self.skill_names.is_empty()
            && chars.get(cursor).is_none_or(|ch| ch.is_whitespace()))
        .then_some(start)
    }

    fn menu(&self) -> Vec<(&str, &str)> {
        if self.menu_closed || self.modal.is_some() {
            return Vec::new();
        }
        if let Some(start) = self.skill_token() {
            let prefix: String = self.input.chars[..start].iter().collect();
            let (used, prose) = commands::inline_skills(&prefix);
            if !prose {
                return Vec::new();
            }
            let word: String = self.input.chars[start..self.input.cursor].iter().collect();
            let query = word.to_ascii_lowercase();
            return self
                .commands
                .iter()
                .filter(|(name, _)| {
                    self.skill_names.contains(name)
                        && name.starts_with(&query)
                        && !used.iter().any(|used| used == &name[1..])
                })
                .map(|(name, description)| (name.as_str(), description.as_str()))
                .collect();
        }
        if self.input.cursor != self.input.chars.len() {
            return Vec::new();
        }
        if let Some(files) = &self.files {
            return files
                .choices
                .iter()
                .map(|(choice, label)| (choice.as_str(), label.as_str()))
                .collect();
        }
        if self.input.chars.first() != Some(&'/')
            || self.input.chars.iter().any(|c| c.is_whitespace())
        {
            return Vec::new();
        }
        let text = self.input.text();
        let exact = |(name, _): &&(String, String)| name.starts_with(&text);
        self.commands
            .iter()
            .filter(exact)
            .chain(
                self.commands
                    .iter()
                    .filter(|(name, _)| !name.starts_with(&text) && name[1..].contains(&text[1..])),
            )
            .map(|(name, description)| (name.as_str(), description.as_str()))
            .collect()
    }

    fn after_live(&self) -> usize {
        self.live_at.map_or(0, |at| self.lines.len() - at)
    }

    fn entries(&self, width: usize) -> impl Iterator<Item = (Cow<'_, str>, Tone)> {
        let room = width.saturating_sub(layout::cells(prefixes(Tone::Reply).0));
        let live = self.live_text().map(|text| {
            if self.tool_live.is_some() {
                (Cow::Borrowed(text), Tone::Info)
            } else if !self.summary.is_empty() {
                (Cow::Borrowed(text), Tone::Reply)
            } else {
                (layout::streaming(text, room), Tone::Reply)
            }
        });
        let lines = self.lines.iter().rev().map(move |line| match line {
            Scrollback::Reply(reply) => (reply.render(room), Tone::Reply),
            Scrollback::Text(text, tone) => (Cow::Borrowed(text.as_str()), *tone),
            Scrollback::Command { .. } => (line.display(self.output_expanded), Tone::Info),
        });
        let newer = self.after_live();
        lines
            .clone()
            .take(newer)
            .chain(live)
            .chain(lines.skip(newer))
    }

    fn scroll_rows(&self, width: usize, limit: usize) -> Vec<(String, Tone)> {
        let mut rows = Vec::new();
        for (text, tone) in self.entries(width) {
            let remaining = limit.saturating_sub(rows.len());
            rows.extend(
                gutter(&text, tone, width, remaining)
                    .into_iter()
                    .rev()
                    .map(|s| (s, tone)),
            );
            if rows.len() == limit {
                break;
            }
        }
        let remaining = limit.saturating_sub(rows.len());
        if remaining == 0 {
            rows.reverse();
            return rows;
        }
        rows.extend(self.banner.banner(width).into_iter().rev().take(remaining));
        rows.reverse();
        rows
    }

    fn draw(&mut self, screen: &mut Screen, queued: &VecDeque<String>) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        self.dirty = false;
        let (cols, rows) = terminal::size()?;
        let cols = usize::from(cols.saturating_sub(1));
        let rows = usize::from(rows);
        screen
            .0
            .sync_update(|out| self.draw_frame(out, queued, cols, rows))?
    }

    fn draw_frame(
        &mut self,
        out: &mut impl Write,
        queued: &VecDeque<String>,
        cols: usize,
        rows: usize,
    ) -> Result<()> {
        queue!(out, ResetColor, Hide, MoveTo(0, 0), Clear(ClearType::All))?;
        if rows < 6 || cols < 8 {
            queue!(out, Print(fit("Make the terminal larger", cols)), Show)?;
            return Ok(());
        }
        if let Some(card) = &mut self.card {
            return card.draw(out, self.palette, cols, rows);
        }
        let shell = self.input.chars.first() == Some(&'!') && self.modal.is_none();
        let rule = if shell {
            self.palette.shell
        } else {
            self.palette.rule
        };
        let (mut input, caret_row, caret_col) =
            self.input.display(cols - 2, (rows / 3).clamp(1, 12));
        let placeholder = self.input.chars.is_empty() && self.modal.is_none();
        if placeholder {
            input[0] = fit(
                if self.turn.is_some() {
                    "Write to the model; it reads this before its next step"
                } else if let Some(prompt) = &self.next_prompt {
                    prompt
                } else {
                    "Ask anything · / commands · @ files"
                },
                cols - 2,
            );
        }
        let mut panel = Vec::new();
        let menu = self.menu();
        let panel_height = (rows - input.len() - 4).max(2);
        let modal = self.modal.is_some();
        if let Some((title, options)) = &self.modal {
            panel.push(format!("  {title}"));
            let capacity = panel_height.saturating_sub(2).max(1);
            let start = self
                .menu_index
                .saturating_sub(capacity / 2)
                .min(options.len().saturating_sub(capacity));
            for (i, option) in options.iter().enumerate().skip(start).take(capacity) {
                panel.push(format!(
                    "{}{}",
                    if i == self.menu_index { " ❯ " } else { "   " },
                    option
                ));
            }
            panel.push("   ↑↓ move · enter select · esc cancel".into());
        } else if let Some(page) = self.shortcuts {
            let (options, pages) = layout::shortcut_page(cols, panel_height, page);
            self.shortcut_pages = pages;
            self.shortcuts = Some(page.min(pages - 1));
            panel = options;
        } else if !menu.is_empty() {
            let n = panel_height.min(8);
            let selected = self.menu_index.min(menu.len() - 1);
            let start = selected
                .saturating_sub(n / 2)
                .min(menu.len().saturating_sub(n));
            let label = menu
                .iter()
                .map(|(name, _)| layout::cells(name))
                .max()
                .unwrap_or_default()
                + 3;
            for (i, (name, about)) in menu.iter().enumerate().skip(start).take(n) {
                let mark = if i == selected { " ❯ " } else { "   " };
                let about = if cols >= label + 16 { about } else { "" };
                panel.push(format!("{mark}{name:<label$}{about}"));
            }
        } else {
            let flash = self.flash.is_some() && self.turn.is_none();
            let hint = if flash {
                self.status.as_str()
            } else if self.vim_normal {
                "-- NORMAL -- · i or a to type"
            } else if shell {
                "! shell · the model sees the output · !! keeps it private"
            } else if self.turn.is_some() {
                "enter queues a message"
            } else {
                "? for shortcuts"
            };
            panel.push(self.footer.line(cols, hint, flash));
        }
        panel.truncate(rows - input.len() - 2);
        let top = rows - input.len() - panel.len() - 2;
        let activity = self.turn.map(|start| {
            let doing = if self.status.is_empty() {
                "Thinking…"
            } else {
                &self.status
            };
            let clock = layout::duration(start.elapsed().as_secs());
            format!(
                " ● {}  {clock} · esc to interrupt",
                fit(doing, cols.saturating_sub(layout::cells(&clock) + 26))
            )
        });
        let queued_count = if activity.is_some() {
            queued.len().min(top.saturating_sub(2)).min(3)
        } else {
            0
        };
        let visible = top.saturating_sub(activity.is_some() as usize + queued_count + 1);
        let limit = if self.scroll > 0 || self.pane.tracking() {
            usize::MAX
        } else {
            visible.max(1)
        };
        let log = self.scroll_rows(cols, limit);
        let page = self
            .pane
            .viewport(log.len(), &mut self.scroll, visible, cols);
        for (y, row) in page.enumerate() {
            let (text, tone) = &log[row];
            queue!(out, MoveTo(0, y as u16))?;
            if self.scroll > 0 && y + 1 == visible && visible > 1 && !self.pane.tracking() {
                let hint = format!("  ↓ {} newer lines · scroll down, PgDn or End", self.scroll);
                paint(out, y, self.palette.dim, &hint, cols)?;
                continue;
            }
            if let Some(range) = self.pane.highlight(row, text) {
                queue!(
                    out,
                    Print(&text[..range.start]),
                    SetAttribute(Attribute::Reverse),
                    Print(&text[range.clone()]),
                    SetAttribute(Attribute::Reset),
                    Print(&text[range.end..])
                )?;
                continue;
            }
            match tone {
                Tone::Banner { row, label } => {
                    let (mark, line) = text.split_at(usize::from(*label));
                    let color = self.palette.claw[usize::from(*row)];
                    queue!(out, SetForegroundColor(color), Print(mark))?;
                    let detail = match (*row, line.strip_prefix(layout::BRAND)) {
                        (1, Some(version)) => {
                            queue!(
                                out,
                                ResetColor,
                                SetAttribute(Attribute::Bold),
                                Print(layout::BRAND),
                                SetAttribute(Attribute::Reset)
                            )?;
                            version
                        }
                        (2, _) => {
                            queue!(out, SetAttribute(Attribute::Italic))?;
                            line
                        }
                        _ => line,
                    };
                    queue!(out, SetForegroundColor(self.palette.dim), Print(detail))?;
                }
                Tone::User => queue!(
                    out,
                    SetBackgroundColor(self.palette.band),
                    SetAttribute(Attribute::Bold),
                    Print(format!(
                        "{text}{}",
                        " ".repeat(cols.saturating_sub(layout::cells(text)))
                    ))
                )?,
                Tone::Info | Tone::Receipt => {
                    queue!(out, SetForegroundColor(self.palette.dim), Print(text))?
                }
                _ => queue!(out, Print(text))?,
            }
            queue!(out, SetAttribute(Attribute::Reset), ResetColor)?;
        }
        if let Some(activity) = activity.filter(|_| top > 0) {
            let at = top - queued_count - 1;
            paint(out, at, self.palette.accent, &activity, cols)?;
            for (i, text) in queued.iter().rev().take(queued_count).rev().enumerate() {
                paint(
                    out,
                    at + i + 1,
                    self.palette.dim,
                    &format!(
                        " │  ↳ {} · at the next step",
                        text.lines().next().unwrap_or("")
                    ),
                    cols,
                )?;
            }
        }
        let divider = "─".repeat(cols);
        paint(out, top, rule, &divider, cols)?;
        for (i, line) in input.iter().enumerate() {
            let mark = if i != 0 {
                "  "
            } else if modal {
                "⌕ "
            } else if shell {
                ""
            } else {
                "› "
            };
            queue!(
                out,
                MoveTo(0, (top + i + 1) as u16),
                SetForegroundColor(self.palette.accent),
                Print(mark),
                ResetColor
            )?;
            if placeholder {
                queue!(out, SetForegroundColor(self.palette.dim))?;
            }
            if shell {
                queue!(out, SetForegroundColor(self.palette.shell))?;
            }
            queue!(out, Print(line), ResetColor)?;
        }
        paint(out, top + input.len() + 1, rule, &divider, cols)?;
        for (i, text) in panel.iter().enumerate() {
            let color = if text.starts_with(" ❯ ") {
                self.palette.accent
            } else {
                self.palette.dim
            };
            paint(out, top + input.len() + 2 + i, color, text, cols)?;
        }
        let prefix = if shell && caret_row == 0 { 0 } else { 2 };
        queue!(
            out,
            MoveTo((caret_col + prefix) as u16, (top + caret_row + 1) as u16),
            Show
        )?;
        Ok(())
    }
}

fn paint(out: &mut impl Write, row: usize, color: Color, text: &str, cols: usize) -> Result<()> {
    queue!(
        out,
        MoveTo(0, row as u16),
        SetForegroundColor(color),
        Print(fit(text, cols)),
        ResetColor
    )?;
    Ok(())
}

fn prefixes(tone: Tone) -> (&'static str, &'static str) {
    match tone {
        Tone::User => (" › ", "   "),
        Tone::Reply => (" ├─ ", " │  "),
        Tone::Receipt => (" ╰─ ", "    "),
        Tone::Info => ("   ", "   "),
        Tone::Plain | Tone::Banner { .. } => ("", ""),
    }
}

fn gutter(text: &str, tone: Tone, width: usize, limit: usize) -> Vec<String> {
    let (first, rest) = prefixes(tone);
    let room = width.saturating_sub(layout::cells(first)).max(1);
    let mut lines = Vec::new();
    let mut parts = text.rsplit('\n');
    for part in parts.by_ref() {
        lines.extend(wrap(part, room).into_iter().rev());
        if lines.len() >= limit {
            break;
        }
    }
    let has_start = lines.len() <= limit && parts.next().is_none();
    lines.truncate(limit);
    lines.reverse();
    lines
        .into_iter()
        .enumerate()
        .map(|(i, text)| format!("{}{text}", if i == 0 && has_start { first } else { rest }))
        .collect()
}

struct Active {
    questions: Option<freehand_rs::questions::Questions>,
    dir: PathBuf,
    config: Config,
    pending: Option<Config>,
    chose_model: bool,
    chose_effort: bool,
    handle: JoinHandle<(Agent, Result<String>)>,
    cancel: Option<oneshot::Sender<()>>,
    steer: mpsc::Sender<String>,
    live_steering: bool,
    shell: UserShell,
}

impl Active {
    fn choose_model(&mut self, home: &Path, model: &str, view: &mut View) {
        self.choose(home, Some(model), None, view);
    }

    fn choose(&mut self, home: &Path, model: Option<&str>, effort: Option<&str>, view: &mut View) {
        let base = self.pending.as_ref().unwrap_or(&self.config);
        match models::selection(home, base.clone(), model, effort) {
            Ok(cfg) => {
                let before = base.reasoning_effort.as_deref().unwrap_or("default");
                let after = cfg.reasoning_effort.as_deref().unwrap_or("default");
                let level = if before == after {
                    after.to_owned()
                } else {
                    format!("{before} → {after}")
                };
                self.chose_model |= model.is_some();
                self.chose_effort |= effort.is_some();
                view.styled(&format!("Next turn: {} · {level}", cfg.model), Tone::Info);
                self.pending = Some(cfg);
            }
            Err(error) => view.add(&error.to_string()),
        }
    }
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
    let dir = agent.session.dir.clone();
    let config = agent.session.config.clone();
    let live_steering = config.can_steer();
    let (steer, mut steering) = Steering::interactive(&agent.session.config);
    let questions = (settings(agent.session.home())["request_user_input"] != false)
        .then(freehand_rs::questions::Questions::default);
    steering.questions = questions.clone();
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
        questions,
        dir,
        config,
        pending: None,
        chose_model: false,
        chose_effort: false,
        handle,
        cancel: Some(cancel),
        steer,
        live_steering,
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

fn login_choices() -> Vec<String> {
    [
        "Continue with ChatGPT",
        "Paste an OpenAI API key",
        "Paste an Anthropic API key",
        "Another service or gateway",
        "Continue with GitHub Copilot",
    ]
    .map(str::to_owned)
    .into()
}

fn other_services() -> Vec<String> {
    freehand_rs::services::names()
        .filter(|s| !matches!(*s, "openai" | "anthropic"))
        .chain(["vertex", "vertex-claude", "A gateway or a local server"])
        .map(str::to_owned)
        .collect()
}

fn preference_picker(name: &str) -> Option<(PickerKind, Vec<String>)> {
    Some(match name {
        "/theme" => (
            PickerKind::Select("/theme", "Terminal theme"),
            ["auto", "dark", "light"].map(str::to_owned).into(),
        ),
        "/thinking" => (
            PickerKind::Select("/thinking", "Reasoning summaries"),
            ["titles", "full", "off"].map(str::to_owned).into(),
        ),
        _ => return None,
    })
}

fn command_picker(
    name: &str,
    agent: &Agent,
    cache: &mut ModelCache,
    view: &mut View,
) -> Result<Option<Picker>> {
    let (kind, choices) = match name {
        "/model" => return Ok(Some(cache.picker(&agent.session.config, view))),
        "/connection" => (
            PickerKind::Select("/connection", "Switch connection"),
            freehand_rs::connections::list(agent.session.home())?["connections"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|row| {
                    Some(format!(
                        "{}  {}",
                        row["id"].as_str()?,
                        row["name"].as_str()?
                    ))
                })
                .collect(),
        ),
        "/effort" => (
            PickerKind::Select("/effort", "Reasoning effort"),
            models::efforts(agent.session.home(), &agent.session.config)
                .into_iter()
                .map(str::to_owned)
                .collect(),
        ),
        "/resume" => (
            PickerKind::Select(
                "/resume",
                "Resume · Ctrl+A all folders · Ctrl+R rename · Ctrl+D delete",
            ),
            session_choices(agent, false)?,
        ),
        "/login" => {
            let title = if agent.store.has_api_credentials(&agent.session.config)? {
                "Sign in"
            } else {
                "Set up CrabHand"
            };
            (PickerKind::Select("/login", title), login_choices())
        }
        _ => return Ok(None),
    };
    Ok(Some(Picker::open(kind, choices, view)))
}

fn session_choices(agent: &Agent, all: bool) -> Result<Vec<String>> {
    Ok(freehand_rs::session::list(
        agent.session.home(),
        (!all).then_some(&agent.session.info.cwd),
    )?
    .into_iter()
    .filter(|info| info.id != agent.session.info.id)
    .map(|info| {
        format!(
            "{}  {}",
            info.id,
            info.title.as_deref().unwrap_or("(untitled)")
        )
    })
    .collect())
}

fn selection_command(name: &str, selected: &str) -> String {
    let arg = match (name, selected) {
        ("/login", "Continue with ChatGPT") => "chatgpt",
        ("/login", "Paste an OpenAI API key") => "openai",
        ("/login", "Paste an Anthropic API key") => "anthropic",
        ("/login", "Continue with GitHub Copilot") => "copilot",
        ("/resume" | "/connection", selected) => {
            selected.split_whitespace().next().unwrap_or_default()
        }
        _ => selected,
    };
    format!("{name} {arg}")
}

fn refresh_view(view: &mut View, agent: &Agent) {
    let prefs = settings(agent.session.home());
    view.footer = Footer::new(agent);
    view.appearance(&prefs);
}

fn jump_message(view: &mut View, older: bool) {
    let (cols, _) = terminal::size().unwrap_or((80, 24));
    let rows = view.scroll_rows(usize::from(cols.saturating_sub(1)).max(1), usize::MAX);
    let marks = rows.iter().rev().enumerate().filter_map(|(i, (s, tone))| {
        (matches!(tone, Tone::User) && s.starts_with(" › ")).then_some(i)
    });
    view.scroll = if older {
        marks
            .filter(|i| *i > view.scroll)
            .min()
            .unwrap_or(view.scroll)
    } else {
        marks.filter(|i| *i < view.scroll).max().unwrap_or(0)
    };
    view.dirty = true;
}

fn slash_name(text: &str) -> Option<&str> {
    let name = text.split_whitespace().next()?.strip_prefix('/')?;
    (!name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b)))
    .then_some(name)
}

fn help(view: &mut View) {
    for &(group, name, about) in layout::COMMANDS {
        if !group.is_empty() {
            view.styled(group, Tone::Info);
        }
        view.styled(&format!("  {name:<13} {about}"), Tone::Info);
    }
    view.styled(
        "Keys · ? for shortcuts · Ctrl+G edits draft · Esc stops the model",
        Tone::Info,
    );
}

pub async fn run(
    home: PathBuf,
    agent: Agent,
    mut images: Vec<PathBuf>,
    initial: Option<String>,
    overrides: &freehand_rs::config::Settings,
) -> Result<()> {
    let mut screen = Screen::enter()?;
    let mut mouse = settings(&home)["mouse"].as_bool().unwrap_or(true);
    screen.mouse(mouse)?;
    let mut cwd = agent.session.info.cwd.clone();
    let mut view = View::new(&agent);
    let mut cache = ModelCache::new(&agent);
    let setup = initial.is_none()
        && !agent
            .store
            .has_api_credentials(&agent.session.config)
            .unwrap_or(true);
    if !setup {
        cache.warm(&agent.session.config);
    }
    let mut agent = Some(agent);
    let mut active: Option<Active> = None;
    const EVENT_BATCH: usize = 128;
    let (tx, mut rx) = mpsc::channel(EVENT_BATCH);
    let mut events = Vec::with_capacity(EVENT_BATCH);
    if let Some(initial) = initial {
        view.user(&initial);
        view.start_turn();
        if let Some(agent) = agent.take() {
            crate::interactive::include_images(&agent.session.info.cwd, &initial, &mut images);
            let prompt = commands::expand_prompt(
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
    view.images = images;
    let mut quitting = false;
    let mut last_eof = None::<Instant>;
    let mut edit_prefix = false;
    let mut escape = None::<std::time::Instant>;
    let mut picker = if setup {
        Some(Picker::open(
            PickerKind::Select("/login", "Set up CrabHand"),
            login_choices(),
            &mut view,
        ))
    } else {
        None
    };
    let mut running_clipboard_files = Vec::new();
    let mut vim = settings(&home)["editor_mode"] == "vim";
    let mut insert = true;
    let mut queued = VecDeque::<String>::new();
    let mut shell: Option<ShellJob> = None;
    let mut shell_note = None;
    let mut next: Option<tokio::task::JoinHandle<Result<String>>> = None;
    let mut requested = false;
    let mut tick = interval(Duration::from_millis(30));
    loop {
        if view.dirty {
            view.refresh_files(&cwd, &home);
        }
        view.draw(&mut screen, &queued)?;
        tokio::select! {
            // Render just once per burst, without waiting for a full batch or starving input.
            _ = rx.recv_many(&mut events, EVENT_BATCH) => {
                for event in events.drain(..) {
                    view.on_event(event);
                }
            }
            suggestion = async {
                match next.as_mut() {
                    Some(task) => task.await,
                    None => std::future::pending().await,
                }
            } => {
                next = None;
                if active.is_none() && view.input.chars.is_empty() && picker.is_none() && view.images.is_empty() {
                    match suggestion {
                        Ok(Ok(text)) => {
                            view.next_prompt = Some(text);
                            view.status("Next prompt · Tab or → to edit · Esc to dismiss");
                        }
                        Ok(Err(error)) if requested => view.add(&format!("Next: {error}")),
                        _ => (),
                    }
                }
            }
            loaded = cache.next() => {
                if let Some(search) = &mut picker {
                    let cfg = active.as_ref().map(|job| &job.config)
                        .unwrap_or_else(|| &agent.as_ref().unwrap().session.config);
                    cache.finish(search, loaded, cfg, &mut view);
                }
            }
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
                            } else if active.as_ref().is_none_or(|job| job.steer.try_send(note.clone()).is_err())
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
                let pending = active.take().and_then(|mut job| {
                    job.pending.take().map(|cfg| (cfg, job.chose_model, job.chose_effort))
                });
                running_clipboard_files.clear();
                while let Ok(event) = rx.try_recv() { view.on_event(event); }
                let (mut completed, result) = result?;
                if let Some(note) = shell_note.take() {
                    if let Err(error) = completed.record_shell(&note) { view.add(&error.to_string()); }
                }
                if view.turn.is_some_and(|start| start.elapsed() >= Duration::from_secs(30)) && !quitting {
                    let prefs = settings(&home);
                    match prefs["notify"].as_str() {
                        Some("off") => (),
                        #[cfg(target_os = "macos")]
                        Some("system") => {
                            tokio::spawn(async {
                                let _ = tokio::process::Command::new("osascript")
                                    .args(["-e", r#"display notification "Turn finished" with title "CrabHand""#])
                                    .status().await;
                            });
                        }
                        _ => execute!(screen.0, Print(char::from(7)))?,
                    }
                }
                view.finish_turn(&result);
                let switched = pending.map(|(cfg, model, effort)| {
                    completed.session.switch_choice(cfg, model, effort)?;
                    if model { cache.remember(&completed.session.config); }
                    Ok::<(), anyhow::Error>(())
                }).transpose();
                if let Err(error) = &switched {
                    view.add(&format!("Could not change model: {error:#}"));
                }
                view.footer = Footer::new(&completed);
                agent = Some(completed);
                if quitting { break; }
                if let Err(error) = &result {
                    view.add(&format!("Error: {error:#}"));
                }
                if result.is_err() || switched.is_err() {
                    if !queued.is_empty() {
                        let input = picker.as_mut().map_or(&mut view.input, |p| &mut p.draft);
                        let draft = input.take();
                        let mut returned: Vec<_> = queued.drain(..).collect();
                        if !draft.is_empty() { returned.push(draft); }
                        input.set(&returned.join("\n"));
                    }
                } else if let Some(text) = queued.pop_front() {
                    view.user(&text);
                    view.start_turn();
                    let agent = agent.take().unwrap();
                    let mut images = Vec::new();
                    crate::interactive::include_images(&agent.session.info.cwd, &text, &mut images);
                    let prompt = if text.starts_with(char::is_whitespace) { text } else {
                        commands::expand_prompt(&home, &agent.session.info.cwd,
                            agent.session.config.trusted, text.trim())
                            .unwrap_or_else(|| text.trim().into())
                    };
                    active = Some(begin(agent, Some(prompt), images, tx.clone()));
                } else if view.input.chars.is_empty() && view.images.is_empty() && picker.is_none()
                    && shell.is_none() && settings(&home)["next_question"] == true
                {
                    requested = false;
                    next = Some(tokio::spawn(crate::interactive::follow_up(agent.as_ref().unwrap())));
                }
            }
            _ = tick.tick() => {
                if let Some(turn) = view.turn {
                    let second = turn.elapsed().as_secs();
                    view.dirty |= second != view.shown_second;
                    view.shown_second = second;
                } else if view.flash.is_some_and(|until| Instant::now() >= until) {
                    view.flash = None;
                    view.dirty = true;
                }
                if quitting || !event::poll(Duration::ZERO)? { continue; }
                let input = event::read()?;
                if let Some(card) = &mut view.card {
                    view.dirty = true;
                    match card.event(input) {
                        card::Action::Stay => (),
                        card::Action::Close => view.card = None,
                        card::Action::Submit(answers) => {
                            let id = card.group["request_id"].as_str().unwrap();
                            if let Some(job) = &active && let Some(questions) = &job.questions {
                                match questions.answer(id,answers,&job.steer) {
                                    Ok(_) => view.status("Answer sent"),
                                    Err(error) => view.add(&error.to_string()),
                                }
                            }
                            view.card = None;
                        }
                    }
                    continue;
                }
                let key = match input {
                    Event::Resize(..) => { view.dirty = true; continue; }
                    Event::Mouse(event) if mouse => {
                        if let Some(text) = view.mouse_event(event) {
                            view.copy(&text).await;
                        }
                        continue;
                    }
                    Event::Paste(text) if text.is_empty() && active.is_none() && picker.is_none() => {
                        view.paste_image().await;
                        continue;
                    }
                    Event::Paste(text) => {
                        if let Some(pending) = next.take() { pending.abort(); }
                        view.next_prompt = None;
                        view.menu_closed = false;
                        view.menu_index = 0;
                        view.input.insert(clean(&text).chars());
                        if let Some(picker) = &mut picker { picker.index = 0; picker.update(&mut view); }
                        view.dirty = true;
                        continue;
                    }
                    Event::Key(key) if key.kind != KeyEventKind::Release => key,
                    _ => continue,
                };
                let KeyEvent { code, modifiers, .. } = key;
                if code == KeyCode::F(2) {
                    if let Some(job) = &active && let Some(questions) = &job.questions
                        && let Some(group) = questions.pending() {
                        view.card = Some(card::Card::new(group));
                        view.dirty = true;
                    } else { view.status("No pending questions"); }
                    continue;
                }
                // Any edit, turn or session switch invalidates an in-flight suggestion.
                if let Some(pending) = next.take() { pending.abort(); }
                if let Some(prompt) = view.next_prompt.take() {
                    view.dirty = true;
                    if modifiers.is_empty() && matches!(code, KeyCode::Tab | KeyCode::Right)
                        && view.input.chars.is_empty() && picker.is_none() && view.images.is_empty() {
                        view.input.set(&prompt);
                        view.status("Edit the draft or press Enter to send");
                        continue;
                    }
                    if code == KeyCode::Esc { continue; }
                }
                let ctrl = modifiers.contains(KeyModifiers::CONTROL);
                let alt = modifiers.contains(KeyModifiers::ALT);
                if let Some(search) = &mut picker {
                    if matches!(search.kind, PickerKind::Model) && ctrl && code == KeyCode::Char('b') {
                        let Some(current) = agent.as_ref() else {
                            view.styled("Switch connections after the turn finishes.", Tone::Info);
                            continue;
                        };
                        match command_picker("/connection", current, &mut cache, &mut view) {
                            Ok(Some(mut next)) => {
                                next.draft = std::mem::take(&mut search.draft);
                                next.choose_model_after = true;
                                next.update(&mut view);
                                picker = Some(next);
                            }
                            Ok(None) => (),
                            Err(error) => view.add(&error.to_string()),
                        }
                        continue;
                    }
                    if matches!(search.kind, PickerKind::Model) && ctrl && code == KeyCode::Char('r') {
                        let cfg = active.as_ref().map(|job| &job.config)
                            .unwrap_or_else(|| &agent.as_ref().unwrap().session.config);
                        cache.refresh(search, cfg, &mut view);
                        continue;
                    }
                    if matches!(search.kind, PickerKind::Select("/resume", _)) {
                        if let Some(current) = &agent {
                            match search.resume_key(&mut view, current, code, ctrl) {
                                Ok(true) => continue,
                                Err(error) => { view.add(&error.to_string()); continue; }
                                Ok(false) => (),
                            }
                        }
                    }
                    if code == KeyCode::Esc || (ctrl && code == KeyCode::Char('c')) {
                        let search = picker.take().unwrap();
                        view.scroll = search.scroll;
                        view.input = search.draft;
                        view.modal = None;
                        view.status("");
                    } else if code == KeyCode::Enter && !matches!(search.kind, PickerKind::Conversation) {
                        let selected = search.update(&mut view);
                        let query = view.input.text();
                        let search = picker.take().unwrap();
                        view.input = search.draft;
                        view.modal = None;
                        view.status("");
                        if matches!(search.kind, PickerKind::History) {
                            if let Some(selected) = selected { view.input.set(&selected); }
                        } else if matches!(search.kind, PickerKind::Select("/copy", _)) {
                            if let Some(text) = selected { view.copy(&text).await; }
                        } else if let PickerKind::Select(cmd @ ("/thinking" | "/theme"), _) = search.kind {
                            if let Some(value) = selected {
                                match crate::interactive::preference(&home, cmd, &value) {
                                    Ok(message) => {
                                        view.appearance(&settings(&home));
                                        view.styled(&message, Tone::Info);
                                    }
                                    Err(error) => view.add(&error.to_string()),
                                }
                            }
                        } else if let Some(job) = active.as_mut() {
                            if matches!(search.kind, PickerKind::Model) {
                                let model = selected.as_deref().unwrap_or(query.trim());
                                if !model.is_empty() { job.choose_model(&home, model, &mut view); }
                            }
                        } else if let Some(current) = agent.as_mut() {
                            if let Some("Another service or gateway") = selected.as_deref() {
                                if matches!(search.kind, PickerKind::Select("/login", _)) {
                                    picker = Some(Picker::open(PickerKind::Select("/login", "Which service?"),
                                        other_services(), &mut view));
                                    continue;
                                }
                            }
                            let command = match search.kind {
                                PickerKind::Model => {
                                    let model = selected.as_deref().unwrap_or(query.trim());
                                    (!model.is_empty()).then(|| format!("/model {model}"))
                                }
                                PickerKind::Select(name, _) => selected.as_deref().map(|s| selection_command(name, s)),
                                _ => None,
                            };
                            if let Some(command) = command {
                                let login = command.starts_with("/login ");
                                let old = current.session.info.id.clone();
                                let response = if login {
                                    drop(screen);
                                    cache.clear();
                                    let response = crate::interactive::command(current, &command, overrides).await;
                                    screen = Screen::enter()?;
                                    screen.mouse(mouse)?;
                                    response
                                } else { crate::interactive::command(current, &command, overrides).await };
                                if response.is_ok() && command.starts_with("/model ") {
                                    cache.remember(&current.session.config);
                                }
                                if response.is_ok() && (login || command.starts_with("/connection ")
                                    || old != current.session.info.id) {
                                    cache.warm(&current.session.config);
                                }
                                if old != current.session.info.id {
                                    cwd.clone_from(&current.session.info.cwd);
                                    view.switch_session(current);
                                }
                                refresh_view(&mut view, current);
                                if response.is_ok() && search.choose_model_after {
                                    picker = Some(cache.picker(&current.session.config, &mut view));
                                }
                                let message = response.unwrap_or_else(|error| Some(error.to_string()));
                                if let Some(message) = message { view.styled(&message, Tone::Info); }
                            }
                        }
                    } else if matches!(search.kind, PickerKind::Conversation) &&
                        (code == KeyCode::Enter || search.moving && matches!(code, KeyCode::Char('n' | 'N'))) {
                        if search.moving && code == KeyCode::Char('N') { search.index = search.index.saturating_sub(1); }
                        else if search.moving && !view.input.chars.is_empty() { search.index += 1; }
                        search.moving = true;
                        if search.update(&mut view).is_none() { search.index = 0; search.update(&mut view); }
                    } else if code == KeyCode::Down || (code == KeyCode::Char('r') && ctrl) {
                        search.index += 1;
                        if search.update(&mut view).is_none() { search.index = 0; search.update(&mut view); }
                    } else if code == KeyCode::Up {
                        search.index = search.index.saturating_sub(1);
                        search.update(&mut view);
                    } else if !ctrl && view.input.edit(code) {
                        search.moving = false;
                        search.index = 0;
                        search.update(&mut view);
                    }
                    continue;
                }
                if let Some(page) = view.shortcuts {
                    match code {
                        KeyCode::Esc | KeyCode::Char('?') => view.shortcuts = None,
                        KeyCode::Down | KeyCode::PageDown => view.shortcuts = Some((page + 1).min(view.shortcut_pages - 1)),
                        KeyCode::Up | KeyCode::PageUp => view.shortcuts = Some(page.saturating_sub(1)),
                        KeyCode::Char('l') if ctrl => (),
                        _ => { view.shortcuts = None; view.dirty = true; }
                    }
                    if view.shortcuts.is_some() || matches!(code, KeyCode::Esc | KeyCode::Char('?')) {
                        view.dirty = true;
                        continue;
                    }
                }
                if code == KeyCode::Char('?') && !ctrl && !alt && view.input.chars.is_empty() {
                    view.shortcuts = Some(0);
                    view.dirty = true;
                    continue;
                }
                if matches!(code, KeyCode::Up | KeyCode::Down) && (alt || ctrl) {
                    jump_message(&mut view, code == KeyCode::Up);
                    continue;
                }
                let menu_count = view.menu().len();
                if menu_count > 0 {
                    match code {
                        KeyCode::Esc => { view.menu_closed = true; view.dirty = true; continue; }
                        KeyCode::Up => { view.menu_index = (view.menu_index + menu_count - 1) % menu_count; view.dirty = true; continue; }
                        KeyCode::Down => { view.menu_index = (view.menu_index + 1) % menu_count; view.dirty = true; continue; }
                        KeyCode::Tab | KeyCode::Enter if !ctrl && !alt && !modifiers.contains(KeyModifiers::SHIFT) => {
                            let menu = view.menu();
                            let chosen = menu[view.menu_index.min(menu.len() - 1)].0.to_owned();
                            if let Some(start) = view.skill_token()
                                .or_else(|| view.file_token().map(|(start, _)| start)) {
                                view.input.remove(start, view.input.cursor);
                                view.input.insert(chosen.chars().chain([' ']));
                                view.menu_closed = true;
                                view.dirty = true;
                                continue;
                            }
                            view.input.set(&chosen);
                            view.menu_closed = true;
                            view.dirty = true;
                            if code == KeyCode::Tab || chosen == "/rename" { view.input.insert([' ']); continue; }
                        }
                        _ => (),
                    }
                }
                if matches!(code, KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete) && !ctrl && !alt {
                    view.menu_closed = false;
                    view.menu_index = 0;
                }
                let kind = match code {
                    KeyCode::Char('r') if ctrl => Some(PickerKind::History),
                    KeyCode::Char('f') if ctrl => Some(PickerKind::Conversation),
                    KeyCode::Char('p') if alt => Some(PickerKind::Model),
                    _ => None,
                };
                if let Some(kind) = kind {
                    let choices = match kind {
                        PickerKind::History => history_read(&command_history(&home, &cwd)),
                        PickerKind::Conversation | PickerKind::Select(..) => Vec::new(),
                        PickerKind::Model => {
                            let cfg = active.as_ref().map(|job| &job.config)
                                .unwrap_or_else(|| &agent.as_ref().unwrap().session.config);
                            picker = Some(cache.picker(cfg, &mut view));
                            view.status("");
                            continue;
                        }
                    };
                    picker = Some(Picker::open(kind, choices, &mut view));
                    view.status("");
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
                                    screen.mouse(mouse)?;
                            show_rewind(&mut view, agent, result);
                        }
                    } else {
                        view.cleared_draft = Some(std::mem::take(&mut view.input));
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
                    KeyCode::Esc if vim && insert => { insert = false; view.vim_normal = true; view.status(""); }
                    KeyCode::Esc if active.is_some() => {
                        if let Some(cancel) = active.as_mut().and_then(|job| job.cancel.take()) {
                            let _ = cancel.send(());
                            view.status("Cancelling…");
                        }
                    }
                    KeyCode::Char('i') if vim && !insert && !ctrl => { insert = true; view.vim_normal = false; view.status(""); }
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
                        view.paste_image().await;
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
                    KeyCode::Char('d') if ctrl => {
                        if !view.input.chars.is_empty() {
                            view.dirty |= view.input.edit(KeyCode::Delete);
                        } else if let Some(job) = &mut active {
                            let previous = last_eof.replace(Instant::now());
                            if previous.is_some_and(|at| at.elapsed() < Duration::from_secs(3)) {
                                quitting = true;
                                if let Some(cancel) = job.cancel.take() { let _ = cancel.send(()); }
                            } else {
                                view.status("Esc stops the turn; Ctrl+D again stops it and quits");
                            }
                        } else { break; }
                    }
                    KeyCode::PageUp => {
                        view.scroll = view.scroll.saturating_add(view.pane.page());
                        view.dirty = true;
                    }
                    KeyCode::PageDown => {
                        view.scroll = view.scroll.saturating_sub(view.pane.page());
                        view.dirty = true;
                    }
                    KeyCode::Up if view.input.chars.is_empty() && view.cleared_draft.is_some() => {
                        view.input = view.cleared_draft.take().unwrap();
                        view.dirty = true;
                    }
                    KeyCode::Up if active.is_some() && view.input.chars.is_empty() && !queued.is_empty() => {
                        view.input.set(&queued.pop_back().unwrap());
                        view.dirty = true;
                    }
                    KeyCode::Up | KeyCode::Down if view.input.vertical(code == KeyCode::Up) => { view.dirty = true; }
                    KeyCode::Up | KeyCode::Down => {
                        {
                            let history = history_read(&command_history(&home, &cwd));
                            if code == KeyCode::Up && !history.is_empty() {
                                if view.history_at == 0 { view.history_draft = view.input.chars.iter().collect(); }
                                view.history_at = (view.history_at + 1).min(history.len());
                            } else if code == KeyCode::Down && view.history_at > 0 {
                                view.history_at -= 1;
                            } else { continue; }
                            let text = view.history_at.checked_sub(1)
                                .and_then(|at| history.iter().rev().nth(at)).unwrap_or(&view.history_draft);
                            view.input.set(text);
                            view.dirty = true;
                        }
                    }
                    KeyCode::Enter => {
                        if alt || ctrl || modifiers.contains(KeyModifiers::SHIFT) {
                            view.input.insert(['\n']); view.dirty = true; continue;
                        }
                        if view.input.cursor > 0 && view.input.chars[view.input.cursor - 1] == '\\' {
                            let at = view.input.cursor;
                            view.input.remove(at - 1, at);
                            view.input.insert(['\n']);
                            view.dirty = true;
                            continue;
                        }
                        let original = view.input.text();
                        let literal = original.starts_with(char::is_whitespace);
                        let line = original.trim();
                        if let Some(command) = line.strip_prefix('!').filter(|_| !literal) {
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
                            view.history_at = 0;
                            view.styled(&format!(" ! {command}"), Tone::Info);
                            view.status("Shell running · Esc stops it");
                            let cmd = command.to_owned();
                            let handle = tokio::spawn(async move { runner.run(&cmd, |_| {}).await });
                            shell = Some(ShellJob { handle, command: command.to_owned(), share });
                            continue;
                        }
                        let (name, arg) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
                        let arg = arg.trim();
                        if !literal && name == "/copy" {
                            let _ = history_append(&command_history(&home, &cwd), line);
                            view.history_at = 0;
                            view.input.take();
                            let choices = if let Some(job) = &active {
                                freehand_rs::session::read_items(&job.dir)
                                    .and_then(|items| crate::interactive::copy_choices(&items, arg))
                            } else {
                                crate::interactive::copy_choices(&agent.as_ref().unwrap().session.items, arg)
                            };
                            match choices {
                                Ok(options) if options.len() > 1 => {
                                    let kind = PickerKind::Select("/copy", "Copy which code block?");
                                    picker = Some(Picker::open(kind, options, &mut view));
                                }
                                Ok(options) => view.copy(&options[0]).await,
                                Err(error) => view.add(&error.to_string()),
                            }
                            continue;
                        }
                        if !literal && name == "/next" && arg.is_empty() && active.is_none() {
                            view.input.take();
                            view.history_at = 0;
                            if view.images.is_empty() {
                                requested = true;
                                view.status("Suggesting next prompt…");
                                next = Some(tokio::spawn(crate::interactive::follow_up(agent.as_ref().unwrap())));
                            } else {
                                view.add("Remove attachments before requesting a suggestion.");
                            }
                            continue;
                        }
                        if !literal && name == "/auto-reset" {
                            view.input.take();
                            view.history_at = 0;
                            match crate::codex_reset::command(&home, arg).await {
                                Ok(message) => view.styled(&message, Tone::Info),
                                Err(error) => view.add(&format!("Error: {error:#}")),
                            }
                            continue;
                        }
                        if !literal && matches!(name, "/mouse" | "/vim" | "/theme" | "/thinking") {
                            let _ = history_append(&command_history(&home, &cwd), line);
                            view.history_at = 0;
                            view.input.take();
                            if arg.is_empty() {
                                if let Some((kind, choices)) = preference_picker(name) {
                                    picker = Some(Picker::open(kind, choices, &mut view));
                                    continue;
                                }
                            }
                            match crate::interactive::preference(&home, name, arg) {
                                Ok(message) => {
                                    let prefs = settings(&home);
                                    if name == "/mouse" {
                                        mouse = prefs["mouse"].as_bool().unwrap_or(true);
                                        screen.mouse(mouse)?;
                                    } else if name == "/vim" {
                                        vim = prefs["editor_mode"] == "vim";
                                        insert = true;
                                        view.vim_normal = false;
                                    } else { view.appearance(&prefs); }
                                    view.styled(&message, Tone::Info);
                                }
                                Err(error) => view.add(&error.to_string()),
                            }
                            continue;
                        }
                        if let Some(job) = &mut active {
                            if line.is_empty() { continue; }
                            if !literal && matches!(name, "/quit" | "/exit") {
                                quitting = true;
                                if let Some(cancel) = job.cancel.take() { let _ = cancel.send(()); }
                                continue;
                            }
                            if !literal && matches!(name, "/help" | "/skills" | "/usage" | "/status") {
                                let _ = history_append(&command_history(&home, &cwd), line);
                                view.history_at = 0;
                                view.input.take();
                                match name {
                                    "/help" => help(&mut view),
                                    "/skills" => for skill in commands::skills(&home, &cwd, job.config.trusted) {
                                        view.add(&format!("{}  {}", skill.name, skill.description));
                                    },
                                    _ => match std::fs::read(job.dir.join("session.json"))
                                        .map_err(anyhow::Error::from)
                                        .and_then(|data| {
                                            Ok(serde_json::from_slice::<freehand_rs::session::Info>(&data)?)
                                        })
                                    {
                                        Ok(info) => view.add(&format!("{} · {} calls · {}",
                                            job.config.model, info.calls, serde_json::json!(info.usage))),
                                        Err(error) => view.add(&error.to_string()),
                                    }
                                }
                                continue;
                            }
                            if !literal && name == "/effort" {
                                view.input.take();
                                view.history_at = 0;
                                if arg.is_empty() {
                                    let cfg = job.pending.as_ref().unwrap_or(&job.config);
                                    let levels = models::efforts(&home, cfg).join(" · ");
                                    view.styled(&format!("Effort: {} · {levels}",
                                        cfg.reasoning_effort.as_deref().unwrap_or("default")), Tone::Info);
                                } else {
                                    job.choose(&home, None, Some(arg), &mut view);
                                }
                                continue;
                            }
                            if !literal && slash_name(line) == Some("model") {
                                let model = line["/model".len()..].trim();
                                let _ = history_append(&command_history(&home, &cwd), line);
                                view.history_at = 0;
                                view.input.take();
                                if model.is_empty() {
                                    picker = Some(cache.picker(&job.config, &mut view));
                                } else {
                                    job.choose_model(&home, model, &mut view);
                                }
                                continue;
                            }
                            if !literal && slash_name(line).is_some() {
                                view.styled("This command runs once the model is done; it is back in the input.", Tone::Info);
                                continue;
                            }
                            if job.pending.is_none() && job.live_steering
                                && job.steer.try_send(original.clone()).is_ok()
                            {
                                view.user(line);
                            } else {
                                queued.push_back(original.clone());
                            }
                            let _ = history_append(&command_history(&home, &cwd), line);
                            view.history_at = 0;
                            view.input.take();
                            view.scroll = 0;
                            view.dirty = true;
                            continue;
                        }
                        if shell.is_some() { view.status("A shell command is running · Esc stops it"); continue; }
                        let Some(current) = agent.as_mut() else { continue; };
                        let input = view.input.take();
                        let text = input.trim();
                        view.scroll = 0;
                        view.dirty = true;
                        view.history_at = 0;
                        if !text.is_empty() {
                            let path = command_history(&home, &current.session.info.cwd);
                            if let Err(error) = history_append(&path, text) { view.status(&error.to_string()); }
                        }
                        let builtin = if literal { "" } else { text };
                        match builtin {
                            "" if text.is_empty() && view.images.is_empty() => (),
                            "/quit" | "/exit" => break,
                            "/help" => { view.styled(" › /help", Tone::Plain); help(&mut view); }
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
                                    screen.mouse(mouse)?;
                                    view.add(&result.unwrap_or_else(|error| error.to_string()));
                                } else {
                                    let result = crate::terminal_rewind::rewind(&mut current.session).await;
                                    screen = Screen::enter()?;
                                    screen.mouse(mouse)?;
                                    show_rewind(&mut view, current, result);
                                }
                            }
                            "/retry" => {
                                view.start_turn();
                                view.status("Retrying…");
                                active = Some(begin(agent.take().unwrap(), None, Vec::new(), tx.clone()));
                            }
                            _ => {
                                let old = current.session.info.id.clone();
                                let command = builtin.split_whitespace().next().unwrap_or_default();
                                if command == text {
                                    match command_picker(command, current, &mut cache, &mut view) {
                                        Ok(Some(search)) => {
                                            picker = Some(search);
                                            view.status("");
                                            continue;
                                        }
                                        Err(error) => { view.styled(&error.to_string(), Tone::Info); continue; }
                                        _ => (),
                                    }
                                }
                                if !literal && matches!(command, "/login" | "/logout" | "/context") {
                                    drop(screen);
                                    if matches!(command, "/login" | "/logout") { cache.clear(); }
                                    let result = crate::interactive::command(current, text, overrides).await;
                                    if command == "/login" && result.is_ok() { cache.warm(&current.session.config); }
                                    screen = Screen::enter()?;
                                    screen.mouse(mouse)?;
                                    refresh_view(&mut view, current);
                                    view.styled(&result.unwrap_or_else(|error| Some(error.to_string())).unwrap_or_default(), Tone::Info);
                                    continue;
                                }
                                let response = if literal { Ok(None) }
                                    else { crate::interactive::command(current, text, overrides).await };
                                match response {
                                    Ok(Some(response)) => {
                                        if command == "/model" && text.split_whitespace().nth(1).is_some() {
                                            cache.remember(&current.session.config);
                                        }
                                        if old != current.session.info.id || command == "/connection" {
                                            cache.warm(&current.session.config);
                                        }
                                        if old != current.session.info.id {
                                            cwd.clone_from(&current.session.info.cwd);
                                            view.switch_session(current);
                                        }
                                        refresh_view(&mut view, current);
                                        view.styled(&format!(" › {text}"), Tone::Plain);
                                        view.styled(&response, Tone::Info);
                                        continue;
                                    }
                                    Err(error) => { view.add(&error.to_string()); continue; }
                                    Ok(None) => ()
                                }
                                let typed = if text.is_empty() { "(see the image)" } else { text };
                                let expanded = if literal { None } else {
                                    commands::expand_prompt(&home, &current.session.info.cwd,
                                        current.session.config.trusted, typed)
                                };
                                if !literal && expanded.is_none() && slash_name(typed).is_some() {
                                    view.styled(&format!("No command {command}. /help lists them; a space first sends it to the model."), Tone::Info);
                                    view.input.set(&input);
                                    view.menu_closed = true;
                                    continue;
                                }
                                if !current.store.has_api_credentials(&current.session.config).unwrap_or(true) {
                                    view.input.set(&input);
                                    picker = Some(Picker::open(PickerKind::Select("/login", "Set up CrabHand"),
                                        login_choices(), &mut view));
                                    continue;
                                }
                                let prompt = expanded.unwrap_or_else(|| if literal { input.to_owned() } else { typed.to_owned() });
                                view.user(typed);
                                view.start_turn();
                                running_clipboard_files = std::mem::take(&mut view.clipboard_files);
                                let mut images = std::mem::take(&mut view.images);
                                crate::interactive::include_images(&current.session.info.cwd, typed, &mut images);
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
    if let Some(agent) = agent {
        let mut out = io::stdout().lock();
        let width = terminal::size().map_or(80, |(w, _)| usize::from(w.saturating_sub(1)).max(8));
        for (line, _) in view.scroll_rows(width, SCROLLBACK_ROWS) {
            writeln!(out, "{line}")?;
        }
        let usage = &agent.session.info.usage;
        let tokens = if usage.input_tokens > 0 {
            format!(
                "{} in · {} out · ",
                layout::token_count(usage.input_tokens),
                layout::token_count(usage.output_tokens)
            )
        } else {
            String::new()
        };
        let cost = if usage.cost_usd > 0.0 {
            format!("${:.2} · ", usage.cost_usd)
        } else {
            String::new()
        };
        writeln!(
            out,
            "Session saved · {tokens}{cost}crabhand -c resumes it here (or --resume {})",
            agent.session.info.id
        )?;
    }
    Ok(())
}

fn show_rewind(view: &mut View, agent: &Agent, result: Result<crate::terminal_rewind::Rewind>) {
    match result {
        Ok(rewind) => {
            if let Some((text, files)) = rewind.draft {
                *view = View::new(agent);
                view.input.set(&text);
                view.images = files.iter().map(|file| file.path().to_owned()).collect();
                view.clipboard_files = files;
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
    fn long_pastes_and_draft_restores_round_trip_without_silent_truncation() {
        let mut input = Composer::default();
        let text = format!("{} 끝", "a가\n".repeat(25000));
        input.set(&text);
        input.insert(['!']);
        assert_eq!(input.take(), format!("{text}!"));
        input.set(&text);
        assert_eq!(input.text(), text);
    }

    fn model_agent(home: &Path, base: &str) -> Agent {
        let cfg = freehand_rs::config::Config::new(
            Default::default(),
            freehand_rs::config::Settings {
                api_base: Some(base.into()),
                auth: Some(freehand_rs::config::Auth::None),
                model: Some("current-model".into()),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        Agent {
            session: freehand_rs::session::Session::create(home, home.to_owned(), cfg).unwrap(),
            store: freehand_rs::auth::Store::new(home, http.clone()),
            http,
        }
    }

    #[test]
    fn session_switch_drops_private_clipboard_files_and_old_draft_history() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let other = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        let file = tempfile::NamedTempFile::new_in(temp.path()).unwrap();
        let path = file.path().to_path_buf();
        view.images.push(path.clone());
        view.clipboard_files.push(file);
        view.history_draft = "old input".into();
        view.history_at = 3;
        view.cleared_draft = Some(Composer::default());
        view.switch_session(&other);
        assert!(!path.exists());
        assert!(view.images.is_empty() && view.cleared_draft.is_none());
        assert!(view.history_draft.is_empty());
        assert_eq!(view.history_at, 0);
    }

    #[test]
    fn activity_recovers_after_retry_and_questions_leave_drafts_intact() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.input.set("작성 중");
        view.on_event(serde_json::json!({"type":"retry","wait_s":2}));
        view.on_event(serde_json::json!({"type":"reasoning_delta","text":"think"}));
        assert_eq!(view.status, "Thinking…");
        view.on_event(serde_json::json!({"type":"text_delta","text":"hello"}));
        assert_eq!(view.status, "Writing…");
        view.on_event(serde_json::json!({"type":"question","group":{"wait":true}}));
        assert!(view.card.is_some());
        view.finish_turn(&Ok(String::new()));
        assert!(view.card.is_none());
        assert_eq!(view.input.text(), "작성 중");
    }

    #[test]
    fn busy_frame_separates_tool_output_queue_and_draft() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.start_turn();
        view.on_event(serde_json::json!({"type":"tool_start"}));
        view.on_event(serde_json::json!({"type":"tool_output", "text":"실행 중"}));
        view.input.set("작성 중");
        let queued = VecDeque::from(["대기 중".to_owned()]);
        let mut frame = Vec::new();
        view.draw_frame(&mut frame, &queued, 48, 8).unwrap();
        let frame = String::from_utf8(frame).unwrap();
        for (row, text) in [
            (0, "실행 중"),
            (2, "Running Bash"),
            (3, "대기 중"),
            (5, "작성 중"),
        ] {
            let (before, _) = frame.split_once(text).unwrap();
            assert_eq!(frame.matches(text).count(), 1);
            assert!(
                before
                    .rsplit_once('H')
                    .unwrap()
                    .0
                    .ends_with(&format!("[{};1", row + 1))
            );
        }
    }

    #[test]
    fn messages_sent_during_streaming_stay_below_the_current_output() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.start_turn();
        view.on_event(serde_json::json!({"type":"text_delta", "text":"답변"}));
        view.user("추가 요청");
        view.on_event(serde_json::json!({"type":"text_delta", "text":" 계속"}));
        view.user("하나 더");
        let check = |view: &View| {
            let rows: Vec<_> = view.scroll_rows(40, 3).into_iter().map(|r| r.0).collect();
            assert_eq!(rows, [" ├─ 답변 계속", " › 추가 요청", " › 하나 더"]);
        };
        check(&view);
        view.on_event(serde_json::json!({"type":"text", "text":"답변 계속"}));
        check(&view);
    }

    #[test]
    fn reply_tables_align_by_terminal_cells_and_reflow_on_resize() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        let table = "| 항목 | 수 |\n| --- | ---: |\n| **테스트** | `12` |\n| A | 3 |";
        let replies = |view: &View, width| {
            view.scroll_rows(width, 100)
                .into_iter()
                .filter_map(|(line, tone)| matches!(tone, Tone::Reply).then_some(line))
                .collect::<Vec<_>>()
        };
        view.on_event(serde_json::json!({"type":"text_delta", "text":table}));
        let streaming = replies(&view, 80);
        view.on_event(serde_json::json!({"type":"text", "text":table}));
        assert_eq!(streaming, replies(&view, 80));
        assert_eq!(
            replies(&view, 80),
            [
                " ├─ 항목   │ 수",
                " │  ───────┼───",
                " │  테스트 │ 12",
                " │  A      │  3"
            ]
        );
        assert_eq!(
            replies(&view, 13),
            [
                " ├─ 항목 │ 수",
                " │  ─────┼───",
                " │  테스 │ 12",
                " │  트   │",
                " │  A    │  3"
            ]
        );
    }

    #[test]
    fn earlier_output_is_retained_beyond_five_hundred_entries() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.add("first line");
        for _ in 0..600 {
            view.add("additional line");
        }
        assert!(
            view.scroll_rows(80, 1000)
                .iter()
                .any(|(text, _)| text == "first line")
        );
    }

    #[tokio::test]
    async fn resume_picker_excludes_active_session_and_confirms_trash() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let agent = model_agent(home, "http://127.0.0.1:1/v1");
        let other = model_agent(home, "http://127.0.0.1:1/v1");
        let id = other.session.info.id.clone();
        drop(other);
        let mut view = View::new(&agent);
        let choices = session_choices(&agent, false).unwrap();
        assert_eq!(choices.len(), 1);
        assert!(choices[0].starts_with(&id));
        let mut picker = Picker::open(PickerKind::Select("/resume", "Resume"), choices, &mut view);
        picker
            .resume_key(&mut view, &agent, KeyCode::Char('r'), true)
            .unwrap();
        view.input.set("renamed");
        picker
            .resume_key(&mut view, &agent, KeyCode::Enter, false)
            .unwrap();
        assert!(picker.choices[0].ends_with("renamed"));
        for answer in ["", "yes"] {
            picker
                .resume_key(&mut view, &agent, KeyCode::Char('d'), true)
                .unwrap();
            view.input.set(answer);
            picker
                .resume_key(&mut view, &agent, KeyCode::Enter, false)
                .unwrap();
            assert_eq!(picker.choices.is_empty(), answer == "yes");
        }
        freehand_rs::session::restore_trashed(home, &id).unwrap();
        assert_eq!(session_choices(&agent, false).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn busy_model_picker_keeps_the_draft_and_stages_only_the_last_valid_choice() {
        use axum::{Json, Router, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/v1/models",
            get(|| async { Json(serde_json::json!({"data":[{"id":"next-model"}]})) }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), &base);
        let mut view = View::new(&agent);
        view.input.set("draft");
        let mut cache = ModelCache::new(&agent);
        let (tx, _rx) = mpsc::channel(8);
        let mut job = begin(agent, None, vec![], tx);
        cache.warm(&job.config);
        let mut picker = cache.picker(&job.config, &mut view);
        let loaded = cache.next().await;
        cache.finish(&mut picker, loaded, &job.config, &mut view);
        let selected = picker.update(&mut view).unwrap();
        assert_eq!(selected, "next-model");
        assert_eq!(picker.draft.text(), "draft");
        job.choose_model(temp.path(), "intermediate", &mut view);
        job.choose_model(temp.path(), &selected, &mut view);
        job.choose_model(temp.path(), " ", &mut view);
        assert_eq!(job.config.model, "current-model");
        job.choose(temp.path(), None, Some("low"), &mut view);
        job.choose(temp.path(), None, Some("invalid"), &mut view);
        assert!(job.chose_effort && job.chose_model);
        assert_eq!(job.pending.as_ref().unwrap().model, "next-model");
        assert_eq!(
            job.pending.as_ref().unwrap().reasoning_effort.as_deref(),
            Some("low")
        );
        server.abort();
    }

    #[tokio::test]
    async fn model_picker_loads_all_provider_models_and_filters_them() {
        use axum::{Json, Router, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/v1/models",
            get(|| async {
                Json(serde_json::json!({"data":(0..60)
                    .map(|i| serde_json::json!({"id":format!("remote-{i:02}")}))
                    .collect::<Vec<_>>()}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), &base);
        let mut view = View::new(&agent);
        let mut cache = ModelCache::new(&agent);
        cache.warm(&agent.session.config);
        cache.next().await.1.unwrap();
        let picker = command_picker("/model", &agent, &mut cache, &mut view)
            .unwrap()
            .unwrap();
        assert!(matches!(picker.kind, PickerKind::Model));
        assert!(picker.loading.is_none());
        assert_eq!(picker.choices.len(), 60);
        assert_eq!(picker.choices[0], "remote-00");
        assert_eq!(picker.choices[59], "remote-59");
        // Alt+P uses the same loader as /model.
        view.input.set("unsent draft");
        let shortcut = cache.picker(&agent.session.config, &mut view);
        assert_eq!(shortcut.choices, picker.choices);
        view.input.set("REMOTE-59");
        assert_eq!(shortcut.update(&mut view).as_deref(), Some("remote-59"));
        assert_eq!(shortcut.draft.text(), "unsent draft");
        server.abort();
    }

    #[tokio::test]
    async fn model_cache_shares_warmup_and_refreshes_expired_lists_in_place() {
        use axum::{Json, Router, http::StatusCode, routing::get};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let app = Router::new().route(
            "/v1/models",
            get(move || {
                let number = counter.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    if number == 2 {
                        return Err(StatusCode::SERVICE_UNAVAILABLE);
                    }
                    Ok(Json(
                        serde_json::json!({"data":[{"id":format!("model-{number}")}]}),
                    ))
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), &base);
        let mut view = View::new(&agent);
        let mut cache = ModelCache::new(&agent);
        let cfg = &agent.session.config;
        cache.warm(cfg);
        let mut picker = cache.picker(cfg, &mut view);
        assert!(picker.loading.is_some());
        let loaded = cache.next().await;
        cache.finish(&mut picker, loaded, cfg, &mut view);
        assert_eq!(picker.choices, ["model-1"]);
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(599)).await;
        assert_eq!(cache.picker(cfg, &mut view).choices, ["model-1"]);
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::time::resume();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let mut stale = cache.picker(cfg, &mut view);
        assert!(stale.loading.is_none());
        assert_eq!(stale.choices, ["model-1"]);
        assert!(cache.next().await.1.is_err());
        assert_eq!(cache.picker(cfg, &mut view).choices, ["model-1"]);
        let loaded = cache.next().await;
        cache.finish(&mut stale, loaded, cfg, &mut view);
        assert_eq!(stale.choices, ["model-1"]);
        assert_eq!(cache.picker(cfg, &mut view).choices, ["model-3"]);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        cache.refresh(&mut picker, cfg, &mut view);
        cache.refresh(&mut picker, cfg, &mut view);
        let refreshed = cache.next().await;
        cache.finish(&mut picker, refreshed, cfg, &mut view);
        assert_eq!(picker.choices, ["model-4"]);
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        server.abort();
    }

    #[tokio::test]
    async fn model_cache_isolates_connections_and_discards_prior_login_requests() {
        use axum::{Json, Router, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/v1/models",
            get(|| async { Json(serde_json::json!({"data":[{"id":"remote"}]})) }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), &base);
        let mut view = View::new(&agent);
        let mut cache = ModelCache::new(&agent);
        let cfg = &agent.session.config;
        cache.warm(cfg);
        let first = cache.next().await;
        let mut other = cfg.clone();
        other.connection_id = Some("another".into());
        let mut picker = cache.picker(&other, &mut view);
        cache.finish(&mut picker, first, &other, &mut view);
        assert!(picker.loading.is_some());
        assert!(picker.choices.is_empty());
        assert_eq!(cache.picker(cfg, &mut view).choices, ["remote"]);
        cache.clear();
        assert!(cache.picker(cfg, &mut view).loading.is_some());
        let (key, choices) = cache.next().await;
        assert_eq!(key, freehand_rs::connections::identity(cfg));
        assert_eq!(choices.unwrap(), ["remote"]);
        server.abort();
    }

    #[tokio::test]
    async fn inline_completion_only_offers_unused_skills_in_prose() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let skill = temp.path().join("skills/recheck");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "Review changes").unwrap();
        let mut view = View::new(&agent);
        view.input.set("check /re");
        assert_eq!(
            view.menu().iter().map(|row| row.0).collect::<Vec<_>>(),
            ["/recheck"]
        );
        view.input.set("/recheck and /re");
        assert!(view.menu().is_empty());
        view.input.set("example `code /re");
        assert!(view.menu().is_empty());
    }

    #[tokio::test]
    async fn model_picker_prefers_saved_connection_models() {
        let temp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let cfg = serde_json::json!({
            "auth":"none", "api_base":agent.session.config.api_base, "model":"current-model"
        });
        freehand_rs::session::write_json(&temp.path().join("config.json"), &serde_json::json!({
            "active_connection":"local",
            "connections":{"local":{"name":"Local", "config":cfg, "models":["saved-b", "saved-a"]}}
        })).unwrap();
        agent.session.config = freehand_rs::config::Config::new(
            freehand_rs::config::settings(temp.path()).unwrap(),
            Default::default(),
            false,
        )
        .unwrap();
        let mut view = View::new(&agent);
        let mut cache = ModelCache::new(&agent);
        cache.warm(&agent.session.config);
        let picker = command_picker("/model", &agent, &mut cache, &mut view)
            .unwrap()
            .unwrap();
        assert_eq!(picker.choices, ["saved-b", "saved-a"]);
        assert_eq!(picker.offered("-a sav"), ["saved-a"]);
        assert_eq!(view.modal.as_ref().unwrap().1[0], "saved-b · Local");
        view.input.set("LOCAL -a");
        assert_eq!(picker.update(&mut view).as_deref(), Some("saved-a"));
        view.input.take();
        let mut moved = agent.session.config.clone();
        moved.api_base = "http://localhost:12345".into();
        assert!(freehand_rs::connections::label(temp.path(), &moved).is_none());
        let connections = command_picker("/connection", &agent, &mut cache, &mut view)
            .unwrap()
            .unwrap();
        assert_eq!(
            selection_command("/connection", connections.offered("local")[0]),
            "/connection local"
        );
        let mut typed = agent.session.config.clone();
        typed.model = "private-local".into();
        cache.remember(&typed);
        cache.remember(&typed);
        assert_eq!(
            cache.picker(&typed, &mut view).choices,
            ["saved-b", "saved-a", "private-local"]
        );
        assert_eq!(
            freehand_rs::connections::saved_models(temp.path(), &typed).unwrap(),
            ["saved-b", "saved-a"]
        );
        cache.clear();
        assert_eq!(
            cache.picker(&typed, &mut view).choices,
            ["saved-b", "saved-a"]
        );
        assert!(picker.loading.is_none());
    }

    #[tokio::test]
    async fn model_picker_keeps_manual_entry_when_discovery_is_unsupported() {
        use axum::{Router, http::StatusCode, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new().route("/v1/models", get(|| async { StatusCode::NOT_FOUND }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), &base);
        let mut view = View::new(&agent);
        let mut cache = ModelCache::new(&agent);
        let mut picker = command_picker("/model", &agent, &mut cache, &mut view)
            .unwrap()
            .unwrap();
        assert!(picker.loading.is_some());
        let loaded = cache.next().await;
        cache.finish(&mut picker, loaded, &agent.session.config, &mut view);
        assert_eq!(
            picker.choices,
            models::choices(temp.path(), &agent.session.config)
        );
        assert!(
            view.lines
                .iter()
                .any(|line| line.display(false).contains("HTTP 404"))
        );
        view.input.set("custom-model");
        assert_eq!(picker.update(&mut view), None);
        assert_eq!(view.input.text(), "custom-model");
        server.abort();
    }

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
    #[ignore = "local timing only: run in release mode without other tests"]
    fn measure_composer_viewport() {
        use std::hint::black_box;
        for (name, text, iterations) in [
            ("multi", "가a\n".repeat(25_000), 50),
            ("single", "가a ".repeat(25_000), 50),
            ("short", "hello world".into(), 50_000),
        ] {
            let mut input = Composer::default();
            input.set(&text);
            let mut samples = [0; 9];
            for ns in &mut samples {
                let start = std::time::Instant::now();
                for _ in 0..iterations {
                    black_box(black_box(&input).display(90, 8));
                }
                *ns = start.elapsed().as_nanos() / iterations;
            }
            samples.sort_unstable();
            println!("{name}: {} ns", samples[4]);
        }
    }

    #[test]
    fn viewport_retains_wrapped_rows_before_the_cursor_and_stops_after_visible_lines() {
        let mut input = Composer::default();
        input.set(&format!(
            "{}가나다라\nabc\n{}",
            "old\n".repeat(25000),
            "next\n".repeat(25000)
        ));
        input.cursor = 100006;
        assert_eq!(
            input.display(4, 2),
            (vec!["다라".into(), "abc".into()], 1, 1)
        );
        input.cursor = 100004;
        assert_eq!(
            input.display(4, 2),
            (vec!["가나".into(), "다라".into()], 1, 3)
        );
        input.cursor = 0;
        assert_eq!(input.display(4, 1), (vec!["old".into()], 0, 0));
    }

    #[test]
    fn composer_keeps_explicit_lines_and_moves_between_them() {
        let mut input = Composer::default();
        input.set(
            "first
second",
        );
        assert_eq!(
            input.display(20, 12),
            (vec!["first".into(), "second".into()], 1, 6)
        );
        assert!(input.vertical(true));
        assert_eq!(input.cursor, 5);
        assert!(!input.vertical(true));
        assert!(input.vertical(false));
        assert_eq!(input.cursor, 11);
    }

    #[test]
    fn composer_keeps_a_wide_cursor_in_view_and_removes_control_codes() {
        let mut input = Composer::default();
        input.insert(clean("가界ab\u{1b}").chars());
        assert_eq!(
            input.display(5, 4),
            (vec!["가界a".into(), "b".into()], 1, 1)
        );
        input.edit(KeyCode::Left);
        input.edit(KeyCode::Backspace);
        input.edit(KeyCode::Home);
        assert_eq!(input.display(3, 4), (vec!["가".into(), "界b".into()], 0, 0));
        assert_eq!(input.take(), "가界b");
        assert_eq!(wrap("가界ab\nshort", 4), ["가界", "ab", "shor", "t"]);
    }
}
