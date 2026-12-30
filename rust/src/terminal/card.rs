//! A question temporarily owns input, without moving the composer or blocking the event loop.
use super::{Composer, clean, layout::Palette, paint, wrap};
use anyhow::Result;
use crossterm::{
    cursor::{MoveTo, Show},
    event::{Event, KeyCode, KeyEventKind, MouseButton, MouseEventKind},
    queue,
};
use serde_json::Value;
use std::io::Write;

pub(super) enum Action {
    Stay,
    Close,
    Submit(Option<Vec<String>>),
}

pub(super) struct Card {
    pub group: Value,
    answers: Vec<String>,
    choice: Option<usize>,
    custom: Option<Composer>,
    hits: Vec<(usize, usize)>,
}

impl Card {
    pub fn new(group: Value) -> Self {
        Self {
            group,
            answers: vec![],
            choice: None,
            custom: None,
            hits: vec![],
        }
    }
    fn question(&self) -> &Value {
        &self.group["questions"][self.answers.len()]
    }
    fn options(&self) -> &[Value] {
        self.question()["options"].as_array().unwrap()
    }
    pub fn draw(
        &mut self,
        out: &mut impl Write,
        palette: Palette,
        cols: usize,
        rows: usize,
    ) -> Result<()> {
        self.hits.clear();
        let title = format!(
            "Question {}/{} · {}",
            self.answers.len() + 1,
            self.group["questions"].as_array().unwrap().len(),
            clean(self.question()["question"].as_str().unwrap())
        );
        let lines = wrap(&title, cols - 2);
        let mut row = 0;
        for line in lines.iter().take(rows.saturating_sub(4)) {
            paint(out, row, palette.accent, &format!("  {line}"), cols)?;
            row += 1;
        }
        if let Some(input) = &self.custom {
            let (lines, y, x) = input.display(cols - 3, rows - row - 2);
            for (i, line) in lines.iter().enumerate() {
                paint(
                    out,
                    row + i + 1,
                    palette.accent,
                    &format!(" › {line}"),
                    cols,
                )?;
            }
            paint(out, rows - 1, palette.dim, " Enter submit · Esc back", cols)?;
            queue!(out, MoveTo((x + 3) as u16, (row + y + 1) as u16), Show)?;
        } else {
            let mut options: Vec<_> = self
                .options()
                .iter()
                .map(|v| clean(v.as_str().unwrap()))
                .collect();
            options.extend(["Type another answer".into(), "Skip group".into()]);
            let capacity = rows - row - 2;
            let start = self
                .choice
                .unwrap_or(0)
                .saturating_sub(capacity / 2)
                .min(options.len().saturating_sub(capacity));
            for (i, option) in options.iter().enumerate().skip(start).take(capacity) {
                row += 1;
                let (mark, color) = if Some(i) == self.choice {
                    (" ❯ ", palette.accent)
                } else {
                    ("   ", palette.dim)
                };
                paint(
                    out,
                    row,
                    color,
                    &format!("{mark}{}", option.replace('\n', " ")),
                    cols,
                )?;
                self.hits.push((row, i));
            }
            paint(
                out,
                rows - 1,
                palette.dim,
                " ↑↓ move · Enter or click to select · Esc hide · F2 reopen",
                cols,
            )?;
        }
        Ok(())
    }
    pub fn event(&mut self, event: Event) -> Action {
        let count = self.options().len();
        let code = match event {
            Event::Key(k) if k.kind != KeyEventKind::Release => k.code,
            Event::Mouse(m)
                if m.kind == MouseEventKind::Down(MouseButton::Left) && self.custom.is_none() =>
            {
                let Some(&(_, i)) = self
                    .hits
                    .iter()
                    .find(|&&(row, _)| row == usize::from(m.row))
                else {
                    return Action::Stay;
                };
                self.choice = Some(i);
                KeyCode::Enter
            }
            Event::Paste(text) => {
                if let Some(input) = &mut self.custom {
                    input.insert(clean(&text).chars());
                }
                return Action::Stay;
            }
            _ => return Action::Stay,
        };
        let answer = if let Some(input) = &mut self.custom {
            match code {
                KeyCode::Esc => {
                    self.custom = None;
                    return Action::Stay;
                }
                KeyCode::Enter if !input.text().trim().is_empty() && input.text().len() <= 4096 => {
                    input.text()
                }
                _ => {
                    input.edit(code);
                    return Action::Stay;
                }
            }
        } else {
            match code {
                KeyCode::Esc | KeyCode::F(2) => return Action::Close,
                KeyCode::Up => {
                    self.choice = Some((self.choice.unwrap_or(0) + count + 1) % (count + 2));
                    return Action::Stay;
                }
                KeyCode::Down => {
                    self.choice = Some(self.choice.map_or(0, |i| (i + 1) % (count + 2)));
                    return Action::Stay;
                }
                KeyCode::Enter if self.choice.is_none() => return Action::Stay,
                KeyCode::Enter if self.choice == Some(count + 1) => return Action::Submit(None),
                KeyCode::Enter if self.choice == Some(count) => {
                    self.custom = Some(Composer::default());
                    return Action::Stay;
                }
                KeyCode::Enter => self.options()[self.choice.unwrap()]
                    .as_str()
                    .unwrap()
                    .to_owned(),
                _ => return Action::Stay,
            }
        };
        self.answers.push(answer);
        if self.answers.len() == self.group["questions"].as_array().unwrap().len() {
            return Action::Submit(Some(std::mem::take(&mut self.answers)));
        }
        self.choice = None;
        self.custom = None;
        self.hits.clear();
        Action::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyModifiers, MouseEvent};
    #[test]
    fn click_and_custom_answer_complete_a_group() {
        let mut card = Card::new(
            serde_json::json!({"questions":[{"question":"첫 질문","options":["가","나"]},
            {"question":"다음","options":[]}]}),
        );
        card.draw(&mut Vec::new(), Palette::new(None, None), 60, 16)
            .unwrap();
        card.event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row: 3,
            column: 4,
            modifiers: KeyModifiers::NONE,
        }));
        let enter = Event::Key(KeyCode::Enter.into());
        assert!(matches!(card.event(enter.clone()), Action::Stay));
        assert!(card.custom.is_none());
        card.event(Event::Key(KeyCode::Down.into()));
        card.event(enter.clone());
        card.event(Event::Paste("직접 입력".into()));
        assert!(matches!(card.event(enter),Action::Submit(Some(v)) if v==["나","직접 입력"]));
    }
}
