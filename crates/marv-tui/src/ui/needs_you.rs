//! The "needs you" row (new in marv-rs): when the turn is over and the last reply ends by asking the person
//! something, that question is repeated in one accent row above the prompt.
//!
//! People skim a reply: the question that holds up the work is often the last line of a long one, scrolled past or
//! never reached. The main prompt's `# Replies` puts what needs the person last, on its own line; this row puts that
//! line where their eyes already are, next to where they'll answer.
//!
//! - **When.** Idle, the prompt showing, the main transcript (not a subagent's view), and the last entry that isn't
//!   a notice is an assistant reply (a reply followed by tool calls was mid-turn, not asking). It goes once the next
//!   message is sent.
//! - **What counts as asking.** The reply's last line of prose, outside code blocks, ends in `?` (Markdown emphasis,
//!   quotes and list markers around it aside). The row shows its last sentence. Deliberately narrow: a miss only means
//!   no row; a false row would teach people to ignore it.
//! - The question is the model's text: it reaches the terminal through `printable()`, cut to the width.

use marv_core::printable;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::select::truncate_end;
use super::theme;
use crate::view::{Message, Role};

/// The row's lead-in, before the question.
pub const LEAD: &str = "  ◆ needs you › ";

/// The question a reply ends with, as the row shows it, or None when it doesn't end by asking.
pub fn question(reply: &str) -> Option<String> {
    // Outside fenced code blocks: a `?` in code isn't a question to the person.
    let prose: Vec<&str> = reply.split("```").step_by(2).collect();
    let last = prose.join("\n").lines().rev().map(str::trim).find(|l| !l.is_empty())?.to_string();
    let line = last.trim_start_matches(['#', '>', '*', '_', '-', '+', ' ', '\t']);
    let line = strip_number(line).trim_end_matches(['*', '_', '`', '"', '\'', ')', ' ', '\t']);
    if !line.ends_with('?') {
        return None;
    }
    let sentence = last_sentence(line).replace("**", "").replace('`', "");
    Some(sentence.trim().to_string()).filter(|s| s.len() > 1)
}

/// The question the transcript's last reply asks, when it's the newest entry that isn't a notice.
pub fn pending<'a>(messages: impl Iterator<Item = &'a Message>) -> Option<String> {
    let last = messages.filter(|m| m.role != Role::System).last()?;
    (last.role == Role::Assistant).then(|| question(&last.text)).flatten()
}

/// The row: the lead-in in the accent, then the question, cut to `width`.
pub fn row(question: &str, width: u16) -> Line<'static> {
    let accent = Style::new().fg(theme::ACCENT).add_modifier(Modifier::BOLD);
    truncate_end(Line::from(vec![Span::styled(LEAD, accent), Span::raw(printable(question))]), width)
}

/// "1. " or "12) " at the start of a numbered item.
fn strip_number(line: &str) -> &str {
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    match line[digits..].strip_prefix(['.', ')']) {
        Some(rest) if digits > 0 => rest.trim_start(),
        _ => line,
    }
}

/// From the last sentence end (`. `, `! `, `? ` or `: `) before the closing `?`, so "Both work. Which do you want?"
/// shows only the question.
fn last_sentence(line: &str) -> &str {
    let body = &line[..line.len() - 1];
    let start = [". ", "! ", "? ", ": "].iter().filter_map(|p| body.rfind(p).map(|i| i + p.len())).max().unwrap_or(0);
    &line[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(role: Role, text: &str) -> Message {
        Message { id: 0, role, text: text.into(), is_error: false, markdown: false, notice: None, tool: None }
    }

    #[test]
    fn a_reply_ending_in_a_question_gives_its_last_sentence() {
        assert_eq!(
            question("Done, both paths work. Should I also update the docs?").as_deref(),
            Some("Should I also update the docs?")
        );
        assert_eq!(
            question("Changed `a.rs`.\n\n**Keep the old flag or drop it?**").as_deref(),
            Some("Keep the old flag or drop it?")
        );
        assert_eq!(question("Two options:\n\n1. A\n2. B\n\nWhich one: A or B?").as_deref(), Some("A or B?"));
        assert_eq!(question("> Merge now, or wait for CI?").as_deref(), Some("Merge now, or wait for CI?"));
        assert_eq!(question("- Use `serde_json` here?").as_deref(), Some("Use serde_json here?"));
    }

    #[test]
    fn a_reply_that_doesnt_end_by_asking_gives_none() {
        assert_eq!(question("Done. Is it fast? Yes: 3 ms."), None);
        assert_eq!(question("Fixed the parser."), None);
        assert_eq!(question(""), None);
        assert_eq!(question("Here it is:\n\n```rust\nlet x = y?;\n```"), None);
        assert_eq!(question("?"), None);
    }

    #[test]
    fn only_the_newest_reply_counts_and_notices_dont_hide_it() {
        let asked = message(Role::Assistant, "Ship it?");
        let notice = message(Role::System, "Context 40% full");
        let tool = message(Role::Tool, "bash");
        let user = message(Role::User, "yes");
        assert_eq!(pending([&asked, &notice].into_iter()).as_deref(), Some("Ship it?"));
        assert_eq!(pending([&asked, &tool].into_iter()), None, "a reply followed by a call was mid-turn");
        assert_eq!(pending([&asked, &user].into_iter()), None, "answered");
        assert_eq!(pending(std::iter::empty()), None);
    }

    #[test]
    fn the_row_is_printable_and_fits() {
        let line = row("Wipe\u{1b}[2J the cache?", 24);
        let text = line.to_string();
        assert!(!text.contains('\u{1b}'), "{text}");
        assert!(text.starts_with(LEAD), "{text}");
        assert!(line.width() <= 24, "{text}");
    }
}
