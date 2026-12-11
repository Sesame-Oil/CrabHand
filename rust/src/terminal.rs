use anyhow::{Context, Result, ensure};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers,
    },
    execute, queue,
    style::{Attribute, Print, SetAttribute},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use freehand_rs::{
    agent::{Agent, Steering},
    commands, snapshots,
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    io::{self, IsTerminal, Write},
    path::PathBuf,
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
}
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(self.0, DisableBracketedPaste, Show, LeaveAlternateScreen);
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
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.chars.len(),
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
    fn view(&self, columns: usize) -> (String, usize) {
        let mut start = self.cursor;
        let mut cursor_column = 0;
        while start > 0 && cursor_column + width(self.chars[start - 1]) < columns {
            start -= 1;
            cursor_column += width(self.chars[start]);
        }
        let shown: String = self.chars[start..].iter().collect();
        (truncate(&shown, columns), cursor_column)
    }
}

struct View {
    title: String,
    lines: VecDeque<String>,
    input: Composer,
    scroll: usize,
    dirty: bool,
    status: String,
    live: String,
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
        };
        view.add("/help for commands · Ctrl+C cancels · Page Up/Down scrolls");
        for item in agent
            .session
            .items
            .iter()
            .rev()
            .take(100)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            let role = match item["role"].as_str() {
                Some(r @ ("user" | "assistant")) => r,
                _ => continue,
            };
            if let Some(text) = item["content"].as_str() {
                view.add(&format!("{role}: {text}"));
            }
            for part in item["content"].as_array().into_iter().flatten() {
                if let Some(text) = part["text"].as_str() {
                    view.add(&format!("{role}: {text}"));
                }
            }
        }
        view
    }
    fn add(&mut self, text: &str) {
        let limited: String = text.chars().take(16_000).collect();
        for line in clean(&limited).split('\n') {
            self.lines.push_back(line.to_owned());
            if self.lines.len() > 500 {
                self.lines.pop_front();
            }
        }
        self.dirty = true;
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
            Some("tool_start") => self.status("Running Bash…"),
            Some("tool_end") => self.add(event["result"].as_str().unwrap_or_default()),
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
        let live = (!self.live.is_empty()).then_some(self.live.as_str());
        for line in live
            .into_iter()
            .chain(self.lines.iter().rev().map(String::as_str))
        {
            for wrapped in wrap(line, w).into_iter().rev() {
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
    let (steer, steering) = Steering::channel(&agent.session.config);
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
        steer,
    }
}

pub async fn run(home: PathBuf, agent: Agent, mut images: Vec<PathBuf>) -> Result<()> {
    let mut screen = Screen::enter()?;
    let mut view = View::new(&agent);
    let mut agent = Some(agent);
    let mut active: Option<Active> = None;
    let (tx, mut rx) = mpsc::channel(128);
    let mut tick = interval(Duration::from_millis(30));
    loop {
        view.draw(&mut screen)?;
        tokio::select! {
            event = rx.recv() => { if let Some(event) = event { view.on_event(event); } }
            result = async {
                match &mut active {
                    Some(job) => (&mut job.handle).await,
                    None => std::future::pending().await,
                }
            } => {
                active = None;
                while let Ok(event) = rx.try_recv() { view.on_event(event); }
                let (completed, result) = result?;
                agent = Some(completed);
                if let Err(error) = result { view.add(&format!("Error: {error:#}")); }
                view.live.clear();
                view.status("Ready");
            }
            _ = tick.tick() => {
                if !event::poll(Duration::ZERO)? { continue; }
                let key = match event::read()? {
                    Event::Resize(..) => { view.dirty = true; continue; }
                    Event::Paste(text) => {
                        view.input.insert(clean(&text).chars().map(|c| if c == '\n' { ' ' } else { c }));
                        view.dirty = true;
                        continue;
                    }
                    Event::Key(key) if key.kind != KeyEventKind::Release => key,
                    _ => continue,
                };
                let KeyEvent { code, modifiers, .. } = key;
                let ctrl = modifiers.contains(KeyModifiers::CONTROL);
                match code {
                    KeyCode::Char('c') if ctrl => {
                        if let Some(cancel) = active.as_mut().and_then(|job| job.cancel.take()) {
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
                    KeyCode::Enter => {
                        if let Some(job) = &active {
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
                        let Some(current) = agent.as_ref() else { continue; };
                        let input = view.input.take();
                        let text = input.trim();
                        view.scroll = 0;
                        view.dirty = true;
                        match text {
                            "" => (),
                            "/quit" | "/exit" => break,
                            "/help" => {
                                view.add("/retry · /diff · /undo · /skills · /quit\nCtrl+C cancels · Ctrl+D exits");
                            }
                            "/skills" => {
                                let cwd = &current.session.info.cwd;
                                let trusted = current.session.config.trusted;
                                for skill in commands::skills(&home, cwd, trusted) {
                                    view.add(&format!("{}  {}", skill.name, skill.description));
                                }
                            }
                            "/diff" => match snapshots::diff(&current.session, None).await {
                                Ok(diff) => view.add(&diff),
                                Err(e) => view.add(&e.to_string()),
                            },
                            "/undo" => match snapshots::undo(&current.session).await {
                                Ok(id) => view.add(&format!("Undid file changes in snapshot {id}.")),
                                Err(e) => view.add(&e.to_string()),
                            },
                            "/retry" => {
                                view.status("Retrying…");
                                active = Some(begin(agent.take().unwrap(), None, Vec::new(), tx.clone()));
                            }
                            _ => {
                                let prompt = commands::expand(&home, &current.session.info.cwd,
                                    current.session.config.trusted, text).unwrap_or_else(|| text.to_owned());
                                view.add(&format!("You: {text}"));
                                view.status("Starting…");
                                let images = std::mem::take(&mut images);
                                active = Some(begin(agent.take().unwrap(), Some(prompt), images, tx.clone()));
                            }
                        }
                    }
                    _ if !ctrl => { view.dirty |= view.input.edit(code); }
                    _ => (),
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
