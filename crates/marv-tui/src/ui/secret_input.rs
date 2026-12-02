//! The masked input for a secret the model asked for (#328, `secret_request`). New in marv-rs.
//!
//! Shown in the approval panel's place (the approval queue holds it: [`super::approval::ApprovalView`] delegates here
//! when the request has `secret`), with two rows:
//! - "Paste or type it": what's typed or pasted is drawn as dots, never as text;
//! - "Read it from a command": a command the person types (`pass show fly/token`, `op read …`), shown as typed, that
//!   Marv runs once on their machine, keeping its first line. Only the person's own command runs: the model can't
//!   put one here.
//!
//! ↑/↓ or Tab switch rows, Enter gives what the row holds (never when empty), Backspace deletes, ctrl+u clears, Esc
//! stops (the approval's: everything waiting is declined and the run stops). The purpose is the model's words: drawn
//! through `printable()` and labelled as the model's.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use marv_core::printable;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::select::wrap_all;
use super::theme;
use crate::view::{HiddenText, SecretGiven, SecretPrompt};

/// The most characters taken (the engine keeps at most 16k too).
pub const MAX_SECRET: usize = 16 * 1024;
/// The most dots drawn for a value: its length past that isn't shown.
const MAX_DOTS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretRow {
    Value,
    Command,
}

/// `Debug` never shows the typed value.
pub struct SecretInput {
    pub prompt: SecretPrompt,
    pub row: SecretRow,
    value: String,
    command: String,
}

impl std::fmt::Debug for SecretInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretInput").field("prompt", &self.prompt).field("row", &self.row).finish_non_exhaustive()
    }
}

impl SecretInput {
    pub fn new(prompt: SecretPrompt) -> Self {
        Self { prompt, row: SecretRow::Value, value: String::new(), command: String::new() }
    }

    fn text(&mut self) -> &mut String {
        match self.row {
            SecretRow::Value => &mut self.value,
            SecretRow::Command => &mut self.command,
        }
    }

    /// Typed or pasted text, on one line: control characters dropped (a pasted key's trailing newline too).
    fn push(&mut self, text: &str) {
        let field = self.text();
        let room = MAX_SECRET.saturating_sub(field.chars().count());
        field.extend(text.chars().filter(|c| !c.is_control()).take(room));
    }

    /// Pasted text goes into the row shown. Always taken: a paste here never reaches the prompt.
    pub fn paste(&mut self, text: &str) -> bool {
        self.push(text);
        true
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Option<SecretGiven> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down => {
                self.row = if self.row == SecretRow::Value { SecretRow::Command } else { SecretRow::Value };
            }
            KeyCode::Enter => {
                let text = self.text().trim().to_string();
                if text.is_empty() {
                    return None;
                }
                return Some(match self.row {
                    SecretRow::Value => SecretGiven::Value(HiddenText(text)),
                    SecretRow::Command => SecretGiven::Command(text),
                });
            }
            KeyCode::Backspace => {
                self.text().pop();
            }
            KeyCode::Char('u') if ctrl => self.text().clear(),
            KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                self.push(&c.to_string());
            }
            _ => {}
        }
        None
    }

    /// The whole block at `width`: who asks and why, the two rows, the hint.
    pub fn lines(&self, width: u16, waiting: usize) -> Vec<Line<'static>> {
        let dim = Style::new().fg(theme::DIM);
        let accent = Style::new().fg(theme::ACCENT);
        let name = printable(&self.prompt.name);
        let mut lines = Vec::new();
        if waiting > 0 {
            lines.push(Line::styled(format!("{waiting} more waiting"), dim));
        }
        lines.push(Line::styled(format!("Marv asks for a secret: {name}"), Style::new().add_modifier(Modifier::BOLD)));
        lines.push(Line::from(vec![Span::styled("The model says it's for: ", dim), Span::raw(printable(&self.prompt.purpose))]));
        lines.push(Line::styled(
            format!(
                "The model never sees it. Only commands you approve get it, as $MARV_SECRET_{name}; it's kept until Marv exits."
            ),
            dim,
        ));
        lines.push(Line::default());
        let row = |active: bool, label: &str, shown: String, empty_hint: &str| {
            let style = if active { accent } else { Style::new() };
            let mut spans = vec![Span::styled(if active { "❯ " } else { "  " }, style), Span::styled(label.to_string(), style)];
            if shown.is_empty() && !active {
                spans.push(Span::styled(format!(" · {empty_hint}"), dim));
            } else {
                spans.push(Span::raw(format!(": {shown}")));
                if active {
                    spans.push(Span::styled("▏", accent));
                }
            }
            Line::from(spans)
        };
        let dots = "•".repeat(self.value.chars().count().min(MAX_DOTS));
        lines.push(row(self.row == SecretRow::Value, "Paste or type it", dots, "hidden as you type"));
        lines.push(row(
            self.row == SecretRow::Command,
            "Read it from a command",
            printable(&self.command),
            "e.g. pass show fly/token, run once on your machine",
        ));
        if self.row == SecretRow::Command {
            lines.push(Line::styled("Runs on your machine, outside the sandbox; Marv keeps its first line of output.", dim));
        }
        lines.push(Line::styled("tab switches · enter gives it · esc stops", dim));
        wrap_all(&lines, width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn shown(input: &SecretInput) -> String {
        input
            .lines(80, 0)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn input() -> SecretInput {
        SecretInput::new(SecretPrompt { name: "FLY_TOKEN".into(), purpose: "Deploy\u{1b}[31m to Fly".into() })
    }

    #[test]
    fn a_typed_value_is_drawn_as_dots_and_given_whole() {
        let mut input = input();
        for c in "fly-guard-0123".chars() {
            input.on_key(key(KeyCode::Char(c)));
        }
        input.paste("4567\n");
        let text = shown(&input);
        assert!(!text.contains("fly-guard") && !text.contains("4567"), "{text}");
        assert!(text.contains("••••••••••••••••••"), "{text}");
        // The model's purpose, labelled as its words, without its escape sequence.
        assert!(text.contains("The model says it's for: Deploy to Fly") && !text.contains('\u{1b}'), "{text}");
        assert!(!format!("{input:?}").contains("fly-guard"));
        assert_eq!(input.on_key(key(KeyCode::Enter)), Some(SecretGiven::Value(HiddenText("fly-guard-01234567".into()))));
    }

    #[test]
    fn a_command_is_shown_as_typed_and_nothing_empty_is_given() {
        let mut input = input();
        input.on_key(key(KeyCode::Tab));
        assert_eq!(input.on_key(key(KeyCode::Enter)), None);
        input.paste("pass show fly/token");
        assert!(shown(&input).contains("Read it from a command: pass show fly/token"));
        assert!(shown(&input).contains("outside the sandbox"));
        assert_eq!(input.on_key(key(KeyCode::Enter)), Some(SecretGiven::Command("pass show fly/token".into())));
    }
}
