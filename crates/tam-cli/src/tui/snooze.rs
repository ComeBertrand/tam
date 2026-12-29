//! Snoozes in the dashboard (#114): the dialog `z` opens, which asks until
//! when, and what the pane shows on the "snoozed" row. What a time means is
//! `when.rs`'s, what ends a snooze the daemon's.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap};
use ratatui::Frame;
use tam_proto::Snooze;

use crate::when::{self, Clock};

use super::fuzzy::fuzzy;
use super::input::TextInput;
use super::table::ellipsize;
use super::theme;

/// What the dialog offers before anything is typed, as `when::parse` takes
/// it; then [`NO_END`].
const OFFERED: [&str; 3] = ["3 hours", "tomorrow", "Monday"];
const NO_END: &str = "no end";

/// Asks until when a task or chat is snoozed: one of a few choices, or a
/// time typed.
pub struct SnoozeDialog {
    /// What the request names: the task, by name, or the chat, by id.
    pub target: String,
    /// How to name it to the user.
    pub label: String,
    pub when: TextInput,
    /// Index in [`SnoozeDialog::choices`].
    pub selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub name: String,
    /// `None`: no end.
    pub until: Option<u64>,
}

/// What a key did.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Stay,
    Cancel,
    /// Snooze it until then (`None`: no end).
    Until(Option<u64>),
}

impl SnoozeDialog {
    pub fn new(target: String, label: String) -> Self {
        Self {
            target,
            label,
            when: TextInput::default(),
            selected: 0,
        }
    }

    /// The choices that match what is typed, the best match first; before
    /// them the time typed, unless one of them is the same.
    pub fn choices(&self, clock: Clock) -> Vec<Choice> {
        let mut choices: Vec<Choice> = Vec::new();
        for name in OFFERED {
            let until = when::parse(name, clock).ok().flatten();
            // On a Sunday, tomorrow is Monday.
            if until.is_some() && choices.iter().all(|c| c.until != until) {
                let name = name.into();
                choices.push(Choice { name, until });
            }
        }
        choices.push(Choice {
            name: NO_END.into(),
            until: None,
        });
        let typed = self.when.value().trim();
        if typed.is_empty() {
            return choices;
        }
        let score = |c: &Choice| fuzzy(&typed.to_lowercase(), &c.name).map(|m| m.score);
        choices.retain(|c| score(c).is_some());
        choices.sort_by_key(|c| std::cmp::Reverse(score(c)));
        if let Ok(until @ Some(_)) = when::parse(typed, clock) {
            if choices.iter().all(|c| c.until != until) {
                let name = typed.into();
                choices.insert(0, Choice { name, until });
            }
        }
        choices
    }

    pub fn handle(&mut self, key: KeyEvent, clock: Clock) -> Outcome {
        let ctrl = key.modifiers == KeyModifiers::CONTROL;
        match key.code {
            KeyCode::Esc => return Outcome::Cancel,
            KeyCode::Enter => {
                let choice = self.choices(clock).into_iter().nth(self.selected);
                return choice.map_or(Outcome::Stay, |c| Outcome::Until(c.until));
            }
            KeyCode::Down => self.move_by(1, clock),
            KeyCode::Up => self.move_by(-1, clock),
            KeyCode::Char('n') if ctrl => self.move_by(1, clock),
            KeyCode::Char('p') if ctrl => self.move_by(-1, clock),
            _ => {
                let before = self.when.value().to_string();
                if self.when.handle(key) && self.when.value() != before {
                    self.selected = 0;
                }
            }
        }
        Outcome::Stay
    }

    pub fn move_by(&mut self, step: isize, clock: Clock) {
        let last = self.choices(clock).len().saturating_sub(1);
        self.selected = self.selected.saturating_add_signed(step).min(last);
    }
}

/// Draw the dialog; returns where its choices are (for the mouse).
pub fn render(frame: &mut Frame, dialog: &SnoozeDialog, clock: Clock) -> Rect {
    let t = theme::get();
    let dim = Style::new().fg(t.muted);
    // As many rows as it ever has choices, so that it stays as it is while
    // one types.
    let rows = OFFERED.len() as u16 + 2;
    let area = frame
        .area()
        .centered(Constraint::Length(58), Constraint::Length(rows + 9));
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(t.popup())
        .border_style(Style::new().fg(t.accent))
        .title(format!(" Snooze {} until ", dialog.label))
        .title_style(Style::new().bold().fg(t.accent))
        .padding(Padding::new(2, 2, 1, 1));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let [typed, _, list, _, hint] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(rows),
        Constraint::Length(1),
        Constraint::Length(2),
    ])
    .areas(inner);

    let [prompt, text] =
        Layout::horizontal([Constraint::Length(2), Constraint::Fill(1)]).areas(typed);
    frame.render_widget(Span::styled("> ", Style::new().fg(t.accent)), prompt);
    dialog.when.render(frame, text, Style::new(), true);

    let choices = dialog.choices(clock);
    if choices.is_empty() {
        let why = when::parse(dialog.when.value(), clock).err();
        let why = Paragraph::new(why.unwrap_or_default()).style(dim);
        frame.render_widget(why.wrap(Wrap { trim: true }), list);
    }
    let names = choices.iter().map(|c| Span::raw(&c.name).width()).max();
    let names = names.unwrap_or(0).max(10);
    for (i, (choice, y)) in choices.iter().zip(list.y..list.bottom()).enumerate() {
        let when = match choice.until {
            None => "until something new happens".to_string(),
            // "tomorrow" is said already.
            Some(at) => when::show(at, clock)
                .trim_start_matches(&choice.name.to_lowercase())
                .trim_start()
                .to_string(),
        };
        let pad = names.saturating_sub(Span::raw(&choice.name).width()) + 2;
        let line = Line::from(vec![
            Span::raw(format!("{}{}", choice.name, " ".repeat(pad))),
            Span::styled(when, dim),
        ]);
        let style = match i == dialog.selected {
            true => t.selection,
            false => Style::new(),
        };
        let row = Rect::new(list.x, y, list.width, 1);
        frame.render_widget(ellipsize(line, list.width).style(style), row);
    }
    let hint_lines = vec![
        Line::raw("Or type a time: 2d, friday, 14:00, 2027-01-04."),
        Line::raw("It is back earlier if its agent needs you."),
    ];
    frame.render_widget(Paragraph::new(hint_lines).style(dim), hint);
    Rect {
        height: list.height.min(choices.len() as u16),
        ..list
    }
}

/// What the pane shows on the "snoozed" row, in `rows` rows: each entry
/// with when it wakes, in the list's order; `open`: the list shows them.
pub fn pane(
    entries: &[(String, Snooze)],
    open: bool,
    width: u16,
    rows: u16,
    clock: Clock,
) -> Vec<Line<'static>> {
    let t = theme::get();
    let dim = Style::new().fg(t.muted);
    let enter = match open {
        true => "enter folds them away",
        false => "enter shows them in the list",
    };
    let mut lines = vec![
        Line::styled(
            "Out of the list until their time, or until something new happens.",
            dim,
        ),
        Line::styled(format!("{enter}, z wakes one."), dim),
        Line::raw(""),
    ];
    let names = entries.iter().map(|(name, _)| Span::raw(name).width());
    let names = names.max().unwrap_or(0).min(usize::from(width) / 2);
    let room = usize::from(rows).saturating_sub(lines.len());
    // The last row says how many it leaves out.
    let shown = match entries.len() <= room {
        true => entries.len(),
        false => room.saturating_sub(1),
    };
    for (name, snooze) in &entries[..shown] {
        let name = ellipsize(Line::raw(name.clone()), names as u16);
        let pad = names.saturating_sub(name.width()) + 2;
        let mut spans = name.spans;
        spans.push(Span::raw(" ".repeat(pad)));
        spans.push(Span::styled(when::wakes(snooze, clock), dim));
        lines.push(Line::from(spans));
    }
    if shown < entries.len() {
        let more = format!("and {} more", entries.len() - shown);
        lines.push(Line::styled(more, dim));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-28, a Monday, 15:30 UTC.
    const MONDAY: Clock = Clock {
        now: 1_798_471_800,
        offset: |_| 0,
    };
    const HOUR: u64 = 3600;
    const DAY: u64 = 24 * HOUR;
    /// The next day at 9:00.
    const TOMORROW: u64 = MONDAY.now + 17 * HOUR + HOUR / 2;

    fn typed(text: &str) -> SnoozeDialog {
        let mut dialog = SnoozeDialog::new("fix".into(), "fix".into());
        dialog.when = TextInput::from(text);
        dialog
    }

    fn names(text: &str, clock: Clock) -> Vec<String> {
        let choices = typed(text).choices(clock);
        choices.into_iter().map(|c| c.name).collect()
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn the_choices_follow_what_is_typed() {
        let choices = typed("").choices(MONDAY);
        let untils: Vec<_> = choices.iter().map(|c| c.until).collect();
        assert_eq!(
            names("", MONDAY),
            ["3 hours", "tomorrow", "Monday", "no end"]
        );
        assert_eq!(
            untils,
            [
                Some(MONDAY.now + 3 * HOUR),
                Some(TOMORROW),
                // Not today: the next one.
                Some(TOMORROW + 6 * DAY),
                None
            ]
        );
        // On a Sunday, Monday is tomorrow: said once.
        let sunday = Clock {
            now: MONDAY.now - DAY,
            ..MONDAY
        };
        assert_eq!(names("", sunday), ["3 hours", "tomorrow", "no end"]);

        // The best match first: `m` starts Monday, and is in tomorrow.
        assert_eq!(names("m", MONDAY), ["Monday", "tomorrow"]);
        assert_eq!(names("no", MONDAY), ["no end"]);
        // A time typed is offered too, unless a choice says the same.
        assert_eq!(names("friday 14:00", MONDAY), ["friday 14:00"]);
        assert_eq!(names("3h", MONDAY), ["3 hours"]);
        assert_eq!(names("mon", MONDAY), ["Monday"]);
        assert_eq!(names("Mon", MONDAY), ["Monday"]);
        assert_eq!(names("2h", MONDAY), ["2h"]);
        assert!(names("soon", MONDAY).is_empty());
        assert!(names("2026-01-01", MONDAY).is_empty(), "in the past");
    }

    #[test]
    fn a_choice_is_taken_with_enter() {
        let mut dialog = typed("");
        assert_eq!(
            dialog.handle(press(KeyCode::Enter), MONDAY),
            Outcome::Until(Some(MONDAY.now + 3 * HOUR))
        );
        // Down to the last, and no further.
        for _ in 0..9 {
            assert_eq!(dialog.handle(press(KeyCode::Down), MONDAY), Outcome::Stay);
        }
        assert_eq!(dialog.selected, 3);
        assert_eq!(
            dialog.handle(press(KeyCode::Enter), MONDAY),
            Outcome::Until(None)
        );
        dialog.handle(press(KeyCode::Up), MONDAY);
        assert_eq!(dialog.selected, 2);
        // Typing starts at the best match again.
        for c in "tom".chars() {
            dialog.handle(press(KeyCode::Char(c)), MONDAY);
        }
        assert_eq!((dialog.when.value(), dialog.selected), ("tom", 0));
        assert_eq!(
            dialog.handle(press(KeyCode::Enter), MONDAY),
            Outcome::Until(Some(TOMORROW))
        );
        // No time: enter does nothing.
        assert_eq!(
            typed("soon").handle(press(KeyCode::Enter), MONDAY),
            Outcome::Stay
        );
        assert_eq!(
            typed("soon").handle(press(KeyCode::Esc), MONDAY),
            Outcome::Cancel
        );
    }

    #[test]
    fn the_pane_says_when_each_wakes() {
        let entry = |name: &str, until| (name.to_string(), Snooze { at: 0, until });
        let entries: Vec<_> = (0..5)
            .map(|i| entry(&format!("task-{i}"), Some(TOMORROW)))
            .chain([entry("someday", None)])
            .collect();
        let text = |rows| -> Vec<String> {
            let lines = pane(&entries, false, 60, rows, MONDAY);
            lines.iter().map(Line::to_string).collect()
        };
        let all = text(20);
        assert_eq!(all[3], "task-0   tomorrow 09:00");
        assert_eq!(all[8], "someday  no end");
        assert_eq!(all.len(), 9);
        let cut = text(6);
        assert_eq!(
            cut[3..],
            [
                "task-0   tomorrow 09:00",
                "task-1   tomorrow 09:00",
                "and 4 more"
            ]
        );
        // With no room for any: the first lines and the count, no panic.
        assert!(text(0).len() <= 4);
        assert!(!pane(&entries, true, 1, 1, MONDAY).is_empty());
    }
}
