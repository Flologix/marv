//! `/rewind` and Esc Esc (#308): pick one of your earlier messages, then what to put back. Shaped like the session
//! picker (a round accent box over the prompt): first a [`Select`] of at most [`MAX_SHOWN`] messages, newest first,
//! each its first line hinted with how long ago; then, for the one picked, "Restore the conversation and files",
//! "Restore the conversation only", "Restore the files only" and "Cancel". When a checkpoint the files need is missing,
//! the box says why and offers the conversation only. Esc goes back a step, then closes. Message text is the person's
//! own but passes `printable()` anyway (saved files can be edited).

use crossterm::event::{KeyCode, KeyEvent};
use marv_core::printable;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, BorderType, Padding, Paragraph, Widget};

use super::select::{Select, SelectItem, truncate_end};
use super::session_picker::time_ago;
use super::theme;
use crate::view::{RewindFiles, RewindKind, RewindPoint};

pub const MAX_SHOWN: usize = 15;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RewindOutcome {
    Pick(u32, RewindKind),
    Cancel,
}

pub struct RewindPicker {
    points: Vec<RewindPoint>,
    list: Select<u32>,
    /// The message picked, and what to put back (`None`: Cancel).
    options: Option<(RewindPoint, Select<Option<RewindKind>>)>,
}

/// A message's first line, for a one-line row.
fn first_line(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if text.trim().lines().count() > 1 { format!("{line} …") } else { line.to_string() }
}

fn options_for(files: &RewindFiles) -> Vec<SelectItem<Option<RewindKind>>> {
    let mut items = match files {
        RewindFiles::Restore(_) => vec![
            SelectItem::new(Some(RewindKind::Both), "Restore the conversation and files"),
            SelectItem::new(Some(RewindKind::Conversation), "Restore the conversation only"),
            SelectItem::new(Some(RewindKind::Files), "Restore the files only"),
        ],
        RewindFiles::Unchanged => vec![SelectItem::new(Some(RewindKind::Conversation), "Restore the conversation")],
        RewindFiles::Missing(_) => vec![SelectItem::new(Some(RewindKind::Conversation), "Restore the conversation only")],
    };
    items.push(SelectItem::new(None, "Cancel"));
    items
}

impl RewindPicker {
    pub fn new(points: Vec<RewindPoint>, now_ms: u64) -> Self {
        let items = points
            .iter()
            .take(MAX_SHOWN)
            .map(|p| SelectItem::new(p.turn, first_line(&p.text)).hint(time_ago(p.at_ms, now_ms)))
            .collect();
        Self { points, list: Select::new(items, None), options: None }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Option<RewindOutcome> {
        if let Some((point, options)) = &mut self.options {
            if key.code == KeyCode::Esc {
                self.options = None;
                return None;
            }
            return match options.on_key(key)? {
                Some(kind) => Some(RewindOutcome::Pick(point.turn, kind)),
                None => Some(RewindOutcome::Cancel),
            };
        }
        if key.code == KeyCode::Esc {
            return Some(RewindOutcome::Cancel);
        }
        let turn = self.list.on_key(key)?;
        let point = self.points.iter().find(|p| p.turn == turn)?.clone();
        let options = Select::new(options_for(&point.files), None);
        self.options = Some((point, options));
        None
    }

    fn lines(&self) -> Vec<Line<'static>> {
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let dim = Style::new().fg(theme::DIM);
        let mut lines = Vec::new();
        match &self.options {
            None => {
                lines.push(Line::styled("Go back to an earlier message", bold));
                lines.push(Line::default());
                lines.extend(self.list.render());
                lines.push(Line::default());
                let more =
                    if self.points.len() > MAX_SHOWN { format!(" · {MAX_SHOWN} most recent shown") } else { String::new() };
                lines.push(Line::styled(format!("↑/↓ to move · Enter to choose · Esc to cancel{more}"), dim));
            }
            Some((point, options)) => {
                lines.push(Line::styled(format!("Go back to: {}", printable(&first_line(&point.text))), bold));
                let files = match &point.files {
                    RewindFiles::Restore(1) => "Files: 1 later turn changed them; restoring puts them back as they were.".into(),
                    RewindFiles::Restore(n) => {
                        format!("Files: {n} later turns changed them; restoring puts them back as they were.")
                    }
                    RewindFiles::Unchanged => "Files: nothing changed since this message.".into(),
                    RewindFiles::Missing(why) => format!("Files can't be restored: {}.", printable(why)),
                };
                lines.push(Line::styled(files, dim));
                lines.push(Line::styled(
                    "The conversation from here on is kept as a session of its own (/resume); the message comes back to edit.",
                    dim,
                ));
                lines.push(Line::default());
                lines.extend(options.render());
                lines.push(Line::default());
                lines.push(Line::styled("↑/↓ to move · Enter to choose · Esc to go back", dim));
            }
        }
        lines
    }

    /// Rows it needs: one per line plus the border.
    pub fn height(&self) -> u16 {
        self.lines().len() as u16 + 2
    }

    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        let inner_width = area.width.saturating_sub(4);
        let lines: Vec<Line> = self.lines().into_iter().map(|l| truncate_end(l, inner_width)).collect();
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(theme::ACCENT))
            .padding(Padding::horizontal(1));
        Paragraph::new(lines).block(block).render(area, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn point(turn: u32, text: &str, files: RewindFiles) -> RewindPoint {
        RewindPoint { turn, at_ms: 0, text: text.into(), files }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn screen(picker: &RewindPicker) -> String {
        let area = Rect::new(0, 0, 120, picker.height());
        let mut buf = Buffer::empty(area);
        picker.render(area, &mut buf);
        (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn lists_messages_newest_first_then_offers_what_to_put_back() {
        let mut picker = RewindPicker::new(
            vec![
                point(3, "add tests\nand docs", RewindFiles::Restore(2)),
                point(1, "fix\x1b[2J the bug", RewindFiles::Unchanged),
            ],
            5 * 60_000,
        );
        let frame = screen(&picker);
        assert!(frame.contains("Go back to an earlier message"), "{frame}");
        assert!(frame.contains("❯ add tests … · 5 minutes ago"), "{frame}");
        assert!(!frame.contains('\x1b'));
        assert_eq!(picker.on_key(key(KeyCode::Enter)), None);
        let frame = screen(&picker);
        assert!(frame.contains("Files: 2 later turns changed them"), "{frame}");
        assert!(frame.contains("❯ Restore the conversation and files"), "{frame}");
        assert!(frame.contains("Restore the files only") && frame.contains("Cancel"));
        picker.on_key(key(KeyCode::Down));
        picker.on_key(key(KeyCode::Down));
        assert_eq!(picker.on_key(key(KeyCode::Enter)), Some(RewindOutcome::Pick(3, RewindKind::Files)));
        // Esc goes back a step, then closes.
        assert_eq!(picker.on_key(key(KeyCode::Esc)), None);
        assert!(screen(&picker).contains("Go back to an earlier message"));
        assert_eq!(picker.on_key(key(KeyCode::Esc)), Some(RewindOutcome::Cancel));
    }

    #[test]
    fn a_missing_checkpoint_offers_the_conversation_only_and_cancel_cancels() {
        let mut picker = RewindPicker::new(vec![point(2, "go", RewindFiles::Missing("turn 2's checkpoint failed".into()))], 0);
        picker.on_key(key(KeyCode::Enter));
        let frame = screen(&picker);
        assert!(frame.contains("Files can't be restored: turn 2's checkpoint failed."), "{frame}");
        assert!(!frame.contains("files only") && !frame.contains("conversation and files"), "{frame}");
        picker.on_key(key(KeyCode::Down));
        assert_eq!(picker.on_key(key(KeyCode::Enter)), Some(RewindOutcome::Cancel));
        let mut picker = RewindPicker::new(vec![point(2, "go", RewindFiles::Missing("x".into()))], 0);
        picker.on_key(key(KeyCode::Enter));
        assert_eq!(picker.on_key(key(KeyCode::Enter)), Some(RewindOutcome::Pick(2, RewindKind::Conversation)));
    }
}
