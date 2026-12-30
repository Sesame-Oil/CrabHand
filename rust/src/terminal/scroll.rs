//! Mouse coordinates are terminal cells, not UTF-8 bytes. Keep the selected rows anchored
//! to the transcript even as more text arrives below them.
use super::{Tone, View, width};
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use std::{
    ops::Range,
    time::{Duration, Instant},
};

type Point = (usize, usize);

#[derive(Default)]
pub(super) struct Pane {
    pub height: usize,
    pub columns: usize,
    previous: Option<usize>,
    press: Option<(Instant, Point)>,
    selection: Option<(Point, Point)>,
    word: bool,
    link: Option<(Point, String)>,
}

impl Pane {
    pub fn page(&self) -> usize {
        self.height.saturating_sub(2).max(1)
    }

    pub fn tracking(&self) -> bool {
        self.selection.is_some()
    }

    pub fn viewport(
        &mut self,
        total: usize,
        offset: &mut usize,
        height: usize,
        columns: usize,
    ) -> Range<usize> {
        if self.columns != columns {
            self.previous = None;
            self.selection = None;
        }
        self.columns = columns;
        self.height = height;
        if *offset > 0 {
            if let Some(before) = self.previous {
                *offset = offset.saturating_add(total).saturating_sub(before);
            }
            *offset = (*offset).min(total.saturating_sub(height));
        }
        self.previous = (*offset > 0).then_some(total);
        let end = total.saturating_sub(*offset);
        end.saturating_sub(height)..end
    }

    pub fn highlight(&self, row: usize, text: &str) -> Option<Range<usize>> {
        let (a, b) = self.selection?;
        if a == b && !self.word {
            return None;
        }
        let (start, end) = (a.min(b), a.max(b));
        if !(start.0..=end.0).contains(&row) {
            return None;
        }
        let lo = if row == start.0 { start.1 } else { 0 };
        let hi = if row == end.0 { end.1 + 1 } else { usize::MAX };
        let mut col = 0;
        let mut left = None;
        for (byte, ch) in text.char_indices() {
            let w = width(ch);
            if w != 0 && col >= hi {
                return left.map(|i| i..byte);
            }
            if w != 0 && col + w > lo {
                left.get_or_insert(byte);
            }
            col += w;
        }
        left.map(|i| i..text.len())
    }

    fn start(&mut self, at: Point, text: &str) {
        self.selection = Some((at, at));
        self.word = false;
        let last = self.press.replace((Instant::now(), at));
        if last.is_some_and(|(time, p)| p == at && time.elapsed() < Duration::from_millis(400)) {
            let (mut col, mut left) = (0, 0);
            for ch in text.chars().chain([' ']) {
                if !ch.is_alphanumeric() && !"_./~:@%+=-".contains(ch) {
                    if left <= at.1 && at.1 < col {
                        self.selection = Some(((at.0, left), (at.0, col - 1)));
                        self.word = true;
                        break;
                    }
                    left = col + width(ch);
                }
                col += width(ch);
            }
        }
    }

    fn take(&mut self, log: &[(String, Tone)]) -> Option<String> {
        let (a, b) = self.selection?;
        let mut lines = Vec::new();
        for (row, (text, tone)) in log
            .iter()
            .enumerate()
            .take(a.0.max(b.0) + 1)
            .skip(a.0.min(b.0))
        {
            let gutter = match tone {
                Tone::User | Tone::Info => 3,
                Tone::Reply | Tone::Receipt => 4,
                Tone::Plain | Tone::Banner { .. } => 0,
            };
            let part = self.highlight(row, text).and_then(|range| {
                let prefix = text
                    .char_indices()
                    .nth(gutter)
                    .map_or(text.len(), |(i, _)| i);
                text.get(range.start.max(prefix)..range.end)
            });
            lines.push(part.unwrap_or_default().trim_end());
        }
        self.selection = None;
        let text = lines.join("\n");
        (!text.trim().is_empty()).then_some(text)
    }
}

// Find the target in the original line, not a truncated fragment of a wrapped URL.
fn link_at(text: &str, columns: usize, from_bottom: usize, x: usize) -> Option<String> {
    let mut remaining = from_bottom;
    for line in text.rsplit('\n') {
        let wrapped = super::wrap(line, columns);
        if remaining >= wrapped.len() {
            remaining -= wrapped.len();
            continue;
        }
        let row = wrapped.len() - remaining - 1;
        let mut byte = wrapped[..row].iter().map(String::len).sum::<usize>();
        let mut col = 0;
        for c in wrapped[row].chars() {
            col += width(c);
            if col > x {
                break;
            }
            byte += c.len_utf8();
        }
        if col <= x {
            return None;
        }
        let boundary = |c: char| c.is_whitespace() || "<>\"`".contains(c);
        let token = line[..byte].rsplit(boundary).next()?;
        let start = byte - token.len();
        let token = line[start..].split(boundary).next()?;
        let raw = token.trim_start_matches(['(', '[']);
        let start = start + token.len() - raw.len();
        let mut raw = raw.trim_end_matches(['.', ',', ';', ':', '!', ']']);
        if raw.ends_with(')') && raw.matches(')').count() > raw.matches('(').count() {
            raw = &raw[..raw.len() - 1];
        }
        if byte < start || byte >= start + raw.len() {
            return None;
        }
        if !(raw.starts_with("https://") || raw.starts_with("http://")) {
            return None;
        }
        let url = reqwest::Url::parse(raw).ok()?;
        return (url.has_host() && url.username().is_empty() && url.password().is_none())
            .then(|| raw.to_owned());
    }
    None
}

impl View {
    fn reply_link(&self, y: usize, x: usize) -> Option<String> {
        let columns = self.pane.columns;
        let room = columns.checked_sub(4)?;
        let mut below = self.scroll + self.pane.height.checked_sub(y + 1)?;
        if self.scroll == 0 {
            let total = self.scroll_rows(columns, self.pane.height).len();
            below = total.checked_sub(y + 1)?;
        }
        for (text, tone) in self.entries(columns) {
            let count = super::gutter(&text, tone, columns, below + 1).len();
            if count > below {
                if !matches!(tone, Tone::Reply) {
                    return None;
                }
                return link_at(&text, room, below, x.checked_sub(4)?);
            }
            below -= count;
        }
        None
    }
    pub(super) fn mouse_event(&mut self, event: MouseEvent) -> Option<String> {
        use MouseEventKind::*;
        self.dirty = true;
        let y = usize::from(event.row);
        let x = usize::from(event.column);
        match event.kind {
            ScrollUp => self.scroll = self.scroll.saturating_add(3),
            ScrollDown => self.scroll = self.scroll.saturating_sub(3),
            Down(MouseButton::Left) if y < self.pane.height => {
                self.pane.link = self.reply_link(y, x).map(|url| ((y, x), url));
                let log = self.scroll_rows(self.pane.columns, usize::MAX);
                let row = log.len().saturating_sub(self.scroll + self.pane.height) + y;
                if let Some((text, _)) = log.get(row) {
                    self.pane.start((row, x), text);
                }
            }
            Drag(MouseButton::Left) if self.pane.tracking() => {
                self.pane.link = None;
                let total = self.scroll_rows(self.pane.columns, usize::MAX).len();
                if y == 0 {
                    self.scroll = (self.scroll + 1).min(total.saturating_sub(self.pane.height));
                } else if y + 1 >= self.pane.height {
                    self.scroll = self.scroll.saturating_sub(1);
                }
                let top = total.saturating_sub(self.scroll + self.pane.height);
                let row = top + y.min(self.pane.height.saturating_sub(1));
                if let Some((_, end)) = &mut self.pane.selection {
                    *end = (row, x);
                }
            }
            Down(MouseButton::Right) => return self.reply_link(y, x),
            Up(MouseButton::Left) if self.pane.tracking() => {
                if let Some((point, url)) = self.pane.link.take()
                    && point == (y, x)
                    && self.reply_link(y, x).as_ref() == Some(&url)
                {
                    self.pane.selection = None;
                    freehand_rs::auth::open_browser(&url);
                    return None;
                }
                let log = self.scroll_rows(self.pane.columns, usize::MAX);
                return self.pane.take(&log);
            }
            _ => self.dirty = false,
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wrapped_web_links_keep_the_full_destination_and_ignore_other_schemes() {
        let md = super::super::layout::markdown("[문서](https://example.org/path)");
        assert_eq!(
            link_at(md.plain(), 10, 1, 1).as_deref(),
            Some("https://example.org/path")
        );
        assert_eq!(
            link_at("한글 https://example.org/", 40, 0, 6).as_deref(),
            Some("https://example.org/")
        );
        assert!(link_at(md.plain(), 10, 0, 0).is_none());
        for url in [
            "file:///tmp/test",
            "javascript:alert(1)",
            "https://user@example.org/",
        ] {
            assert!(link_at(url, 40, 0, 1).is_none());
        }
    }
    #[test]
    fn viewport_tracks_new_output_only_at_the_bottom() {
        let mut pane = Pane::default();
        let mut offset = 3;
        assert_eq!(pane.viewport(40, &mut offset, 12, 80), 25..37);
        assert_eq!(pane.viewport(45, &mut offset, 12, 80), 25..37);
        assert_eq!(pane.page(), 10);
        offset = 999;
        assert_eq!(pane.viewport(45, &mut offset, 12, 80), 0..12);
        offset = 0;
        assert_eq!(pane.viewport(48, &mut offset, 12, 80), 36..48);
    }
    #[test]
    fn markdown_table_drag_selects_the_pointed_row_by_cells() {
        let reply = crate::terminal::layout::markdown("A | B\n---|---\n가 | 나다\n라 | 마바");
        let log: Vec<_> = reply
            .render(40)
            .lines()
            .map(|line| (line.to_owned(), Tone::Plain))
            .collect();
        let mut pane = Pane::default();
        pane.start((3, 6), &log[3].0);
        pane.selection.as_mut().unwrap().1 = (3, 8);
        assert_eq!(pane.take(&log).as_deref(), Some("마바"));
    }

    #[test]
    fn select_wide_cells_in_reverse_and_double_click_paths() {
        let mut pane = Pane::default();
        let log: Vec<(String, Tone)> = vec![
            (" › 한글 a".into(), Tone::User),
            (" ├─ src/lib.rs".into(), Tone::Reply),
        ];
        pane.start((1, 6), &log[1].0);
        pane.selection.as_mut().unwrap().1 = (0, 4);
        assert_eq!(pane.take(&log).as_deref(), Some("한글 a\nsrc"));
        pane.start((1, 7), &log[1].0);
        assert_eq!(pane.take(&log), None);
        pane.start((1, 7), &log[1].0);
        assert_eq!(pane.take(&log).as_deref(), Some("src/lib.rs"));
    }
}
