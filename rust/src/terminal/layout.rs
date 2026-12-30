//! Terminal presentation helpers. Keep cell measurement and layout out of input handling so
//! clipping, responsive footers, and Markdown rows can be tested without opening a terminal.

use super::{Tone, clean, truncate, width, wrap};
use crossterm::style::Color;
use freehand_rs::{agent::Agent, config::Provider};
use pulldown_cmark::{Alignment, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::{borrow::Cow, env, ops::Range, path::PathBuf};

pub const COMMANDS: &[(&str, &str, &str)] = &[
    (
        "Conversation",
        "/diff",
        "file changes since your last message",
    ),
    ("", "/undo", "put back files from before your last message"),
    ("", "/copy", "copy a reply or a code block"),
    ("", "/fork", "go on in a copy of this conversation"),
    ("", "/context", "open the model's transcript in your editor"),
    (
        "",
        "/thinking",
        "show or hide the model's reasoning summaries",
    ),
    ("", "/export", "save this session as HTML or Markdown"),
    ("", "/rewind", "rewind to before one of your messages"),
    ("", "/retry", "retry the unfinished turn"),
    ("Session", "/new", "start a new session in this directory"),
    ("", "/resume", "switch to an earlier session"),
    ("", "/rename", "give this session a title"),
    ("", "/status", "model, context and cost of this session"),
    ("", "/quit", "leave (Ctrl+D also works)"),
    ("Model", "/model", "switch the model"),
    ("", "/effort", "change the model's reasoning effort"),
    ("", "/usage", "this session's tokens and cost"),
    ("", "/next", "[on|off|status] next prompt · Tab accepts"),
    (
        "",
        "/auto-reset",
        "[on|off] use Codex reset credits 5 min before expiry",
    ),
    ("", "/connection", "switch the saved connection"),
    ("Setup", "/login", "sign in with ChatGPT or save an API key"),
    ("", "/logout", "remove a sign-in or saved API key"),
    ("", "/mcp", "your MCP servers and their tools"),
    ("", "/skills", "the skills this session is told about"),
    ("", "/theme", "dark or light colours, or auto"),
    ("", "/vim", "[on|off] vim keys in the input"),
    ("", "/mouse", "[on|off] wheel scrolls, drag copies"),
    ("", "/help", "commands and keys"),
];

pub const SHORTCUTS: &[(&str, &str)] = &[
    ("/", "commands"),
    ("@", "mention a file"),
    ("!", "shell command"),
    ("enter", "send"),
    ("alt+enter", "new line"),
    ("↑ ↓", "history"),
    ("ctrl+r", "search history"),
    ("ctrl+g", "edit in $EDITOR"),
    ("alt+p", "switch model"),
    ("esc", "stop the model"),
    ("esc esc", "rewind, or clear"),
    ("ctrl+o", "command output"),
    ("ctrl+v", "paste an image"),
    ("pgup pgdn", "scroll"),
    ("ctrl+f", "search"),
    ("alt+↑ ↓", "your messages"),
    ("ctrl+l", "redraw"),
    ("ctrl+d", "quit"),
];

pub fn cells(text: &str) -> usize {
    text.chars().map(width).sum()
}

pub fn fit(text: &str, columns: usize) -> String {
    if cells(text) <= columns {
        text.into()
    } else if columns == 0 {
        String::new()
    } else {
        format!("{}…", truncate(text, columns - 1))
    }
}

fn tail(text: &str, columns: usize) -> String {
    if columns == 0 {
        return String::new();
    }
    if cells(text) <= columns {
        return text.into();
    }
    let mut left = columns.saturating_sub(1);
    let suffix: Vec<_> = text
        .chars()
        .rev()
        .take_while(|c| {
            let w = width(*c);
            if w > left {
                return false;
            }
            left -= w;
            true
        })
        .collect();
    format!("…{}", suffix.into_iter().rev().collect::<String>())
}

pub fn shortcut_page(columns: usize, height: usize, page: usize) -> (Vec<String>, usize) {
    let key = SHORTCUTS.iter().map(|(s, _)| cells(s)).max().unwrap_or(0) + 1;
    let what = SHORTCUTS.iter().map(|(_, s)| cells(s)).max().unwrap_or(0) + 1;
    let cols = (columns / (2 + key + what)).clamp(1, 3);
    let rows = SHORTCUTS.len().div_ceil(cols);
    let height = height.max(2);
    let count = if rows > height { height - 1 } else { height };
    let pages = rows.div_ceil(count);
    let page = page.min(pages - 1);
    let mut lines = Vec::new();
    for row in page * count..(page * count + count).min(rows) {
        let mut line = String::new();
        for col in 0..cols {
            if let Some((label, summary)) = SHORTCUTS.get(col * rows + row) {
                line.push_str(&format!(
                    "  {label:<key$}{summary:<what$}",
                    key = key + label.chars().count() - cells(label)
                ));
            }
        }
        lines.push(fit(line.trim_end(), columns));
    }
    if pages > 1 {
        lines.push(fit(
            &format!(" {}/{} · ↑↓ more · esc close", page + 1, pages),
            columns,
        ));
    }
    (lines, pages)
}

// Two dots across and four down per cell keep the claw and its looping wrist light at terminal sizes.
const CLAW: [&str; 6] = [
    " ⢀⡴⢖⡾⠋ ⣀",
    "⣰⠋ ⠻⣄  ⣹⢦",
    "⢿   ⠘⠶⠚⠁⡼",
    "⠈⠳⣄⡀⢀⣀⡤⠞⠁",
    "⢀⡤⠖⠋⠙⡆",
    "⢯⣀⣀⡤⠞⠁",
];
pub const BRAND: &str = "CrabHand";

#[derive(Clone, Copy)]
pub struct Palette {
    pub claw: [Color; CLAW.len()],
    pub accent: Color,
    pub dim: Color,
    pub rule: Color,
    pub shell: Color,
    pub band: Color,
}

impl Palette {
    pub fn new(theme: Option<&str>, colorfgbg: Option<&str>) -> Self {
        let light = match theme {
            Some("light") => true,
            Some("dark") => false,
            _ => colorfgbg
                .and_then(|s| s.rsplit(';').next()?.parse::<u8>().ok())
                .is_some_and(|s| matches!(s, 7 | 9..=15)),
        };
        let rgb = |(r, g, b)| Color::Rgb { r, g, b };
        let (accent, dim, rule, shell, band) = if light {
            (
                (107, 63, 242),
                (102, 102, 107),
                (180, 180, 174),
                (217, 42, 94),
                (233, 233, 228),
            )
        } else {
            (
                (164, 139, 255),
                (156, 156, 161),
                (85, 85, 92),
                (255, 77, 141),
                (38, 38, 43),
            )
        };
        let claw = if light {
            [
                (192, 84, 22),
                (209, 64, 52),
                (206, 44, 93),
                (177, 51, 147),
                (140, 57, 201),
                accent,
            ]
        } else {
            [
                (255, 187, 107),
                (255, 143, 107),
                (255, 110, 138),
                (237, 114, 188),
                (200, 124, 233),
                accent,
            ]
        };
        Self {
            claw: claw.map(rgb),
            accent: rgb(accent),
            dim: rgb(dim),
            rule: rgb(rule),
            shell: rgb(shell),
            band: rgb(band),
        }
    }
}

#[derive(Clone, Copy, Default)]
enum Bar {
    Line,
    #[default]
    Wide,
    Block,
}

impl Bar {
    fn width(self, columns: usize) -> usize {
        let (standard, wide) = match columns {
            ..72 => (0, 0),
            72..90 => (12, 16),
            90..100 => (16, 24),
            100..140 => (24, 40),
            _ => (32, 48),
        };
        if matches!(self, Self::Wide) {
            wide
        } else {
            standard
        }
    }

    fn display(self, columns: usize, percent: usize) -> String {
        if matches!(self, Self::Block) {
            let eighths = (percent * columns * 8 + 50) / 100;
            let blocks = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];
            (0..columns)
                .map(|i| blocks[eighths.saturating_sub(i * 8).min(8)])
                .collect()
        } else {
            let used = ((percent * columns + 50) / 100)
                .max(usize::from(percent > 0))
                .min(columns);
            format!("{}{}", "━".repeat(used), "─".repeat(columns - used))
        }
    }
}

pub struct Footer {
    bar: Bar,
    model: String,
    provider: String,
    folder: String,
    context: Option<usize>,
    cost: Option<String>,
}

impl Footer {
    pub fn new(agent: &Agent) -> Self {
        let cfg = &agent.session.config;
        let source = freehand_rs::connections::label(agent.session.home(), cfg)
            .filter(|name| name != "Current connection")
            .map(|name| format!(" · {name}"))
            .unwrap_or_default();
        let cwd = &agent.session.info.cwd;
        let home = env::var_os("HOME")
            .or_else(|| env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        let folder = home
            .and_then(|home| cwd.strip_prefix(home).ok())
            .map(|p| {
                if p.as_os_str().is_empty() {
                    "~".into()
                } else {
                    format!("~/{}", p.display())
                }
            })
            .unwrap_or_else(|| cwd.display().to_string());
        #[cfg(windows)]
        let folder = folder.strip_prefix(r"\\?\").map_or_else(
            || folder.clone(),
            |path| {
                path.strip_prefix(r"UNC\")
                    .map_or_else(|| path.to_owned(), |unc| format!(r"\\{unc}"))
            },
        );
        let context = agent
            .session
            .context_window()
            .filter(|&n| n != 0 && agent.session.info.calls != 0)
            .map(|n| {
                let used = freehand_rs::context::info(&agent.session)["estimated_input_tokens"]
                    .as_u64()
                    .unwrap_or(0);
                ((used as f64 / n as f64) * 100.0).round().min(100.0) as usize
            });
        let usd = agent.session.info.usage.cost_usd;
        Self {
            bar: match super::settings(agent.session.home())["context_bar"].as_str() {
                Some("line") => Bar::Line,
                Some("block") => Bar::Block,
                _ => Bar::Wide,
            },
            model: clean(&format!(
                "{} · {}{source}",
                cfg.model,
                cfg.reasoning_effort.as_deref().unwrap_or("none")
            ))
            .replace('\n', " "),
            provider: if cfg.provider == Provider::OpenaiResponses {
                String::new()
            } else {
                serde_json::to_value(cfg.provider)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default()
            },
            folder: clean(&folder).replace('\n', " "),
            context,
            cost: (usd >= 0.01).then(|| format!("${usd:.2}")),
        }
    }

    pub(super) fn banner(&self, columns: usize) -> Vec<(String, Tone)> {
        let draw = columns >= 33;
        let room = columns.saturating_sub(if draw { 14 } else { 2 });
        let mut model = self.model.clone();
        if !self.provider.is_empty() && cells(&model) + 3 + cells(&self.provider) <= room {
            model.push_str(" · ");
            model.push_str(&self.provider);
        }
        let lines = [
            String::new(),
            fit(&format!("{BRAND}  v{}", env!("CARGO_PKG_VERSION")), room),
            fit("Terminal coding agent", room),
            String::new(),
            fit(&model, room),
            tail(&self.folder, room),
        ];
        lines
            .into_iter()
            .zip(CLAW)
            .zip(0u8..)
            .skip(usize::from(!draw))
            .map(|((line, mark), row)| {
                let mut text = if draw {
                    format!("  {mark:9}   ")
                } else {
                    " ".repeat(columns.min(2))
                };
                // Keep the byte boundary with the row: selection and scrolling need unstyled text.
                let label = text.len() as u8; // At most nine braille characters and five spaces.
                text.push_str(&line);
                (text, Tone::Banner { row, label })
            })
            .collect()
    }

    pub fn line(&self, columns: usize, hint: &str, flash: bool) -> String {
        let model = format!("  {}", self.model);
        let model_hint = if hint.is_empty() {
            model.clone()
        } else {
            format!("{model}   {hint}")
        };
        let percent = self
            .context
            .map(|n| format!("{n}% context"))
            .unwrap_or_default();
        let right = |context: &str, cost: Option<&str>| match (context.is_empty(), cost) {
            (false, Some(cost)) => format!("{context}   {cost}  "),
            (false, None) => format!("{context}  "),
            (true, Some(cost)) => format!("{cost}  "),
            _ => String::new(),
        };
        if let Some(level) = self.context {
            for n in (8..=self.bar.width(columns)).rev() {
                let bar = format!("context {}", self.bar.display(n, level));
                if let Some(line) = align(&model_hint, &right(&bar, self.cost.as_deref()), columns)
                {
                    return line;
                }
            }
        }
        for (left, cost) in [
            (&model_hint, self.cost.as_deref()),
            (&model_hint, None),
            (if flash { &model_hint } else { &model }, None),
        ] {
            if let Some(line) = align(left, &right(&percent, cost), columns) {
                return line;
            }
        }
        fit(if flash { hint } else { &model }, columns)
    }
}

fn align(left: &str, right: &str, columns: usize) -> Option<String> {
    let used = cells(left) + cells(right);
    (used + if right.is_empty() { 0 } else { 2 } <= columns)
        .then(|| format!("{left}{}{right}", " ".repeat(columns - used)))
}

pub fn token_count(n: u64) -> String {
    match n {
        1_000_000.. => format!("{:.1}M", n as f64 / 1e6),
        1_000.. => format!("{:.1}K", n as f64 / 1e3),
        _ => n.to_string(),
    }
}

pub fn duration(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {}s", seconds / 60, seconds % 60)
    }
}

// Keep cell offsets in the searchable, unpadded reply so resizing needs no Markdown reparse.
struct Table {
    range: Range<usize>,
    align: Vec<Alignment>,
    cells: Vec<Range<usize>>,
    prefix: String,
}

impl Table {
    fn column_widths(&self, text: &str, columns: usize) -> Option<(Vec<usize>, bool)> {
        let count = self.align.len();
        let room = columns.saturating_sub(cells(&self.prefix));
        let mut widths = vec![1; count];
        for (i, range) in self.cells.iter().enumerate() {
            widths[i % count] = widths[i % count].max(cells(&text[range.clone()]));
        }
        // Reserve two cells for wide characters. Drop the padding before giving up the grid.
        let minimum: usize = widths.iter().map(|w| (*w).min(2)).sum();
        let padded = room >= minimum + 3 * (count - 1);
        let gap = if padded { 3 } else { 1 };
        let mut space = room.saturating_sub(gap * (count - 1));
        if space < minimum {
            return None;
        }
        // Short columns keep their natural width; long columns share the remaining space.
        let mut order: Vec<_> = (0..count).collect();
        order.sort_unstable_by_key(|&i| widths[i]);
        for (n, i) in order.into_iter().enumerate() {
            widths[i] = widths[i].min(space / (count - n));
            space -= widths[i];
        }
        Some((widths, padded))
    }

    fn render(&self, text: &str, columns: usize, out: &mut String) {
        let Some((widths, padded)) = self.column_widths(text, columns) else {
            // Even a compact grid would lose wide characters. Let the transcript wrap the text.
            out.push_str(&text[self.range.clone()]);
            return;
        };
        let gap = if padded { " │ " } else { "│" };
        for (r, row) in self.cells.chunks(widths.len()).enumerate() {
            let lines: Vec<_> = row
                .iter()
                .zip(&widths)
                .map(|(range, &w)| wrap(&text[range.clone()], w))
                .collect();
            let height = lines.iter().map(Vec::len).max().unwrap_or(1);
            for y in 0..height {
                let mut line = self.prefix.clone();
                for (i, parts) in lines.iter().enumerate() {
                    if i > 0 {
                        line.push_str(gap);
                    }
                    let part = parts.get(y).map_or("", String::as_str);
                    let pad = widths[i] - cells(part);
                    let left = match self.align[i] {
                        Alignment::Right => pad,
                        Alignment::Center => pad / 2,
                        _ => 0,
                    };
                    line.extend(std::iter::repeat_n(' ', left));
                    line.push_str(part);
                    line.extend(std::iter::repeat_n(' ', pad - left));
                }
                out.push_str(line.trim_end());
                out.push('\n');
            }
            if r == 0 {
                out.push_str(&self.prefix);
                let rule: Vec<_> = widths.iter().map(|&w| "─".repeat(w)).collect();
                out.push_str(&rule.join(if padded { "─┼─" } else { "┼" }));
                out.push('\n');
            }
        }
    }
}

pub struct Markdown {
    text: String,
    tables: Vec<Table>,
}

impl Markdown {
    pub fn plain(&self) -> &str {
        self.text.trim_matches('\n')
    }

    pub fn render(&self, columns: usize) -> Cow<'_, str> {
        if self.tables.is_empty() {
            return Cow::Borrowed(self.plain());
        }
        let mut out = String::new();
        let mut pos = 0;
        for table in &self.tables {
            out.push_str(&self.text[pos..table.range.start]);
            table.render(&self.text, columns, &mut out);
            pos = table.range.end;
        }
        out.push_str(&self.text[pos..]);
        Cow::Owned(out.trim_matches('\n').to_owned())
    }
}

pub fn streaming(text: &str, columns: usize) -> Cow<'_, str> {
    // Leave unfinished Markdown alone until the parser recognizes a table delimiter row.
    if text.contains('|') && text.contains('-') {
        let reply = markdown(text);
        if !reply.tables.is_empty() {
            return Cow::Owned(reply.render(columns).into_owned());
        }
    }
    Cow::Borrowed(text)
}

pub fn markdown(source: &str) -> Markdown {
    let source = clean(source);
    let mut out = String::new();
    let mut lists: Vec<Option<u64>> = Vec::new();
    let mut link = None;
    let mut code = false;
    let mut quote = 0usize;
    let mut tables = Vec::new();
    let mut table = None;
    let mut cell_start = 0;
    let newline = |s: &mut String| {
        if !s.ends_with('\n') && !s.is_empty() {
            s.push('\n');
        }
    };
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS | Options::ENABLE_STRIKETHROUGH;
    for ev in Parser::new_ext(&source, options) {
        match ev {
            Event::Start(Tag::Link { dest_url, .. }) => {
                link = Some((out.len(), clean(&dest_url)));
            }
            Event::End(TagEnd::Link) => {
                if let Some((start, url)) = link.take()
                    && (url.starts_with("https://") || url.starts_with("http://"))
                    && out[start..] != url
                {
                    out.push_str(&format!(" <{url}>"));
                }
            }
            Event::Start(Tag::Heading { .. }) => newline(&mut out),
            Event::End(TagEnd::Heading(level)) => {
                newline(&mut out);
                if level <= HeadingLevel::H2 {
                    out.push('\n');
                }
            }
            Event::Start(Tag::List(n)) => {
                newline(&mut out);
                lists.push(n);
            }
            Event::End(TagEnd::List(_)) => {
                lists.pop();
                newline(&mut out);
            }
            Event::Start(Tag::Item) => {
                newline(&mut out);
                out.push_str(&"  ".repeat(lists.len().saturating_sub(1)));
                if let Some(Some(n)) = lists.last_mut() {
                    out.push_str(&format!("{n}. "));
                    *n += 1;
                } else {
                    out.push_str("• ");
                }
            }
            Event::End(TagEnd::Item) => newline(&mut out),
            Event::Start(Tag::CodeBlock(_)) => {
                newline(&mut out);
                code = true;
            }
            Event::End(TagEnd::CodeBlock) => {
                newline(&mut out);
                code = false;
            }
            Event::Start(Tag::BlockQuote(_)) => {
                newline(&mut out);
                quote += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                newline(&mut out);
                quote = quote.saturating_sub(1);
            }
            Event::Start(Tag::Table(align)) => {
                newline(&mut out);
                table = Some(Table {
                    range: out.len()..out.len(),
                    align,
                    cells: Vec::new(),
                    prefix: "│ ".repeat(quote),
                });
            }
            Event::Start(Tag::TableRow | Tag::TableHead) => out.push_str(&"│ ".repeat(quote)),
            Event::Start(Tag::TableCell) => {
                if let Some(t) = &table {
                    if t.cells.len() % t.align.len() != 0 {
                        out.push_str(" │ ");
                    }
                }
                cell_start = out.len();
            }
            Event::End(TagEnd::TableCell) => {
                if let Some(t) = &mut table {
                    t.cells.push(cell_start..out.len());
                }
            }
            Event::End(TagEnd::TableRow | TagEnd::TableHead) => out.push('\n'),
            Event::End(TagEnd::Table) => {
                if let Some(mut t) = table.take() {
                    t.range.end = out.len();
                    tables.push(t);
                }
            }
            Event::End(TagEnd::Paragraph) => {
                newline(&mut out);
                if lists.is_empty() {
                    out.push('\n');
                }
            }
            Event::InlineHtml(s)
                if table.is_some()
                    && ["<br>", "<br/>", "<br />"]
                        .iter()
                        .any(|tag| s.eq_ignore_ascii_case(tag)) =>
            {
                out.push('\n')
            }
            Event::Text(s) | Event::Code(s) | Event::Html(s) | Event::InlineHtml(s) => {
                // Character references can decode to controls after cleaning the source.
                let s = clean(&s);
                if code {
                    for line in s.lines() {
                        out.push_str("  ");
                        out.push_str(line);
                        out.push('\n');
                    }
                } else {
                    if quote > 0 && table.is_none() && (out.is_empty() || out.ends_with('\n')) {
                        out.push_str(&"│ ".repeat(quote));
                    }
                    out.push_str(&s);
                }
            }
            Event::SoftBreak => out.push(' '),
            Event::HardBreak => newline(&mut out),
            Event::Rule => {
                newline(&mut out);
                out.push_str("────────\n");
            }
            Event::TaskListMarker(checked) => out.push_str(if checked { "☑ " } else { "☐ " }),
            _ => (),
        }
    }
    if let Some((end, _)) = out.char_indices().nth(super::MESSAGE_CHARS) {
        out.truncate(end);
        out.shrink_to_fit();
        tables.retain(|t| t.range.end <= end);
    }
    Markdown { text: out, tables }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_page_on_small_terminals_and_keep_the_exit_visible() {
        let (first, pages) = shortcut_page(39, 7, 0);
        assert_eq!(pages, 3);
        assert!(first.last().unwrap().contains("1/3 · ↑↓ more · esc close"));
        assert!(
            shortcut_page(39, 7, 2)
                .0
                .iter()
                .any(|line| line.contains("ctrl+d"))
        );
    }

    #[test]
    fn bar_width_and_partial_blocks_match_terminal_settings() {
        assert_eq!(Bar::Wide.width(71), 0);
        assert_eq!(Bar::Wide.width(100), 40);
        assert_eq!(Bar::Line.width(100), 24);
        assert_eq!(Bar::Block.display(3, 50), "█▌ ");
    }

    #[test]
    fn crab_claw_aligns_with_brand_and_folds_on_narrow_screens() {
        let footer = Footer {
            bar: Bar::Wide,
            model: "local · high".into(),
            provider: "test".into(),
            folder: "프로젝트/작업".into(),
            context: None,
            cost: None,
        };
        for cols in 0..=100 {
            let lines = footer.banner(cols);
            assert!(
                lines.iter().all(|(line, _)| cells(line) <= cols),
                "columns: {cols}"
            );
            assert_eq!(
                lines.iter().any(|(line, _)| line.contains(CLAW[3])),
                cols >= 33
            );
            let wide = cols >= 33;
            assert_eq!(lines.len(), if wide { 6 } else { 5 });
            for (line, tone) in lines {
                let Tone::Banner { row, label } = tone else {
                    panic!("banner lost its styling");
                };
                let (mark, text) = line.split_at(usize::from(label));
                assert_eq!(cells(mark), if wide { 14 } else { cols.min(2) });
                if wide {
                    assert_eq!(mark.trim(), CLAW[usize::from(row)].trim());
                }
                if row == 1 && cols >= 11 {
                    assert!(text.starts_with(BRAND));
                }
            }
        }
    }

    #[test]
    fn footer_drops_the_bar_before_the_hint_and_cost() {
        let footer = Footer {
            bar: Bar::Wide,
            model: "abcdefghijklmnop · low".into(),
            provider: String::new(),
            folder: String::new(),
            context: Some(42),
            cost: Some("$1.23".into()),
        };
        let narrow = footer.line(67, "? for shortcuts", false);
        assert!(narrow.contains("42% context"));
        assert!(narrow.contains("$1.23"));
        assert!(narrow.contains("? for shortcuts"));
        assert!(!narrow.contains('━'));
        let wide = footer.line(120, "? for shortcuts", false);
        assert!(wide.ends_with(&format!("context {}   $1.23  ", Bar::Wide.display(40, 42))));
    }

    #[test]
    fn table_cells_keep_empty_values_escaped_pipes_and_explicit_breaks() {
        let reply = markdown("A | 한글 | C\n---|:---:|---\n| | x | a\\|b\n1 | 가<br>나 | 3");
        assert_eq!(
            reply.render(80),
            concat!(
                "A │ 한글 │ C\n",
                "──┼──────┼────\n",
                "  │  x   │ a|b\n",
                "1 │  가  │ 3\n",
                "  │  나  │"
            )
        );
        for width in 7..=40 {
            let display = reply.render(width);
            assert!(
                display.lines().all(|line| cells(line) <= width),
                "{width}: {display}"
            );
            assert!(display.contains('한') && display.contains('가') && display.contains('나'));
        }
    }

    #[test]
    fn table_layout_is_local_to_each_table_and_skips_fenced_code() {
        let code = "```\nA|B\n---|---\n1|2\n```";
        assert_eq!(streaming(code, 80), code);
        let source = format!("{code}\n\nA|B\n---|---\nlong|2\n\n> C|D\n> ---|---\n> 3|4");
        let reply = markdown(&source);
        assert_eq!(
            reply.render(80),
            concat!(
                "  A|B\n  ---|---\n  1|2\n",
                "A    │ B\n─────┼──\nlong │ 2\n",
                "│ C │ D\n│ ──┼──\n│ 3 │ 4"
            )
        );
    }

    #[test]
    fn markdown_keeps_text_and_formats_blocks_without_raw_markers() {
        let draft =
            "## 결과\n\n**한글** and `inline`\n\n- first\n- second\n\n```rs\nlet x = 1;\n```";
        let reply = markdown(draft);
        let display = reply.render(80);
        assert!(display.contains("결과\n\n한글 and inline"));
        assert!(display.contains("• first\n• second"));
        assert!(display.contains("  let x = 1;"));
        assert!(!display.contains("```"));
    }
}
