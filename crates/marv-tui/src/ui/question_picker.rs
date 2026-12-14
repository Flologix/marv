//! The picker for the model's questions (#305, `ask_user`; #303, `exit_plan`'s choice). New in marv-rs.
//!
//! Shown in the approval panel's place (the approval queue holds it: [`super::approval::ApprovalView`] delegates here
//! when the request has `questions`), one question at a time:
//! - ↑/↓ move (wrapping), 1–4 jump to an option; Enter picks it (a multi-select: confirms what's ticked, or the row
//!   under the cursor when nothing is);
//! - space ticks an option in a multi-select (in a single one it picks, like Enter);
//! - the last row, "Other", takes a typed answer: Enter on it, or simply start typing; Enter sends it, Backspace on an
//!   empty input goes back to the options;
//! - ← goes back to the previous question;
//! - Esc stops (handled by the approval: everything waiting is declined and the run stops), unless typing, where it
//!   only leaves the input.
//!
//! An answer is the labels picked, plus the typed text; [`PickerOutcome::Answered`] holds one per question. The plan
//! (`exit_plan`) is drawn above the question as Markdown, at most half the window, the whole of it being in the
//! transcript already. Every string is the model's: drawn through `printable()` (the Markdown renderer does it too).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use marv_core::printable;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::select::wrap_all;
use super::theme;
use crate::view::QuestionSet;

/// The picker's own last row, for a typed answer.
pub const OTHER: &str = "Other";
/// A typed answer's length, in characters (the engine reads it as the person's words; a paragraph at most).
pub const MAX_TYPED: usize = 500;

/// What a key did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerOutcome {
    /// Every question answered: one list per question.
    Answered(Vec<Vec<String>>),
}

#[derive(Debug, Clone)]
pub struct QuestionPicker {
    pub set: QuestionSet,
    /// The question shown.
    pub current: usize,
    /// The row under the cursor: an option, or `options.len()` for "Other".
    pub cursor: usize,
    /// Ticked options, per question (multi-select).
    ticked: Vec<Vec<bool>>,
    /// The typed answer, per question.
    typed: Vec<String>,
    /// The "Other" input has the keys.
    pub typing: bool,
    answers: Vec<Vec<String>>,
}

impl QuestionPicker {
    pub fn new(set: QuestionSet) -> Self {
        let ticked = set.questions.iter().map(|q| vec![false; q.options.len()]).collect();
        let typed = vec![String::new(); set.questions.len()];
        let mut picker = Self { set, current: 0, cursor: 0, ticked, typed, typing: false, answers: Vec::new() };
        picker.cursor = picker.start_row();
        picker
    }

    /// Where the cursor starts on the current question: the recommended option, so Enter takes it, else the first.
    fn start_row(&self) -> usize {
        self.set.questions.get(self.current).and_then(|q| q.options.iter().position(|o| o.recommended)).unwrap_or(0)
    }

    fn rows(&self) -> usize {
        self.set.questions.get(self.current).map_or(0, |q| q.options.len()) + 1
    }

    fn multi(&self) -> bool {
        self.set.questions.get(self.current).is_some_and(|q| q.multi_select)
    }

    /// The answer to the current question from what's ticked and typed, plus `extra` (the row Enter was pressed on).
    fn finish(&mut self, extra: Option<usize>) -> Option<PickerOutcome> {
        let q = &self.set.questions[self.current];
        let mut answer: Vec<String> = q
            .options
            .iter()
            .zip(&self.ticked[self.current])
            .enumerate()
            .filter(|(i, (_, ticked))| **ticked || Some(*i) == extra)
            .map(|(_, (o, _))| o.label.clone())
            .collect();
        let typed = self.typed[self.current].trim();
        if !typed.is_empty() {
            answer.push(typed.to_string());
        }
        if answer.is_empty() {
            return None;
        }
        self.answers.push(answer);
        self.current += 1;
        self.cursor = self.start_row();
        self.typing = false;
        (self.current == self.set.questions.len()).then(|| PickerOutcome::Answered(std::mem::take(&mut self.answers)))
    }

    /// Text typed (or pasted) into "Other": one line, control characters dropped, at most [`MAX_TYPED`].
    fn push_typed(&mut self, text: &str) {
        let typed = &mut self.typed[self.current];
        let room = MAX_TYPED.saturating_sub(typed.chars().count());
        typed.extend(marv_core::reason_chars(text).take(room));
    }

    /// Pasted text goes into "Other" (opening it). Always taken: a picker never lets a paste reach the prompt.
    pub fn paste(&mut self, text: &str) -> bool {
        self.cursor = self.rows() - 1;
        self.typing = true;
        self.push_typed(text);
        true
    }

    /// A key; Esc is the approval's (it stops everything) except while typing, where it only leaves the input.
    pub fn on_key(&mut self, key: KeyEvent) -> Option<PickerOutcome> {
        let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if self.current >= self.set.questions.len() {
            return None;
        }
        let rows = self.rows();
        let other = rows - 1;
        if self.typing {
            match key.code {
                KeyCode::Enter => return self.finish(None),
                KeyCode::Esc => self.typing = false,
                KeyCode::Backspace => {
                    if self.typed[self.current].pop().is_none() {
                        self.typing = false;
                    }
                }
                KeyCode::Up | KeyCode::Down => {
                    self.typing = false;
                    return self.on_key(key);
                }
                KeyCode::Char(c) if plain => self.push_typed(&c.to_string()),
                _ => {}
            }
            return None;
        }
        match key.code {
            KeyCode::Up => self.cursor = (self.cursor + rows - 1) % rows,
            KeyCode::Down => self.cursor = (self.cursor + 1) % rows,
            KeyCode::Left if self.current > 0 => {
                self.current -= 1;
                self.answers.pop();
                self.cursor = self.start_row();
            }
            KeyCode::Enter if self.cursor == other => self.typing = true,
            KeyCode::Enter => return self.finish(Some(self.cursor)),
            KeyCode::Char(' ') if self.cursor == other => self.typing = true,
            KeyCode::Char(' ') if self.multi() => {
                let ticked = &mut self.ticked[self.current][self.cursor];
                *ticked = !*ticked;
            }
            KeyCode::Char(' ') => return self.finish(Some(self.cursor)),
            KeyCode::Char(c @ '1'..='9') if plain && (c as usize - '1' as usize) < other => {
                self.cursor = c as usize - '1' as usize;
                if !self.multi() {
                    return self.finish(Some(self.cursor));
                }
            }
            // Anything else typed is the start of an answer of one's own.
            KeyCode::Char(c) if plain => {
                self.cursor = other;
                self.typing = true;
                self.push_typed(&c.to_string());
            }
            _ => {}
        }
        None
    }

    /// The plan's lines (`exit_plan`), at most `max` rows, then a line saying how much was left out.
    fn plan_lines(&self, width: u16, max: usize) -> Vec<Line<'static>> {
        let Some(plan) = &self.set.plan else { return Vec::new() };
        let mut lines = vec![Line::styled("The plan", Style::new().add_modifier(Modifier::BOLD))];
        let body = super::markdown::render(plan, width, None);
        let shown = max.saturating_sub(2).max(1);
        let more = body.len().saturating_sub(shown);
        lines.extend(body.into_iter().take(shown));
        if more > 0 {
            lines.push(Line::styled(
                format!("… {more} more lines (the whole plan is in the conversation above)"),
                Style::new().fg(theme::DIM),
            ));
        }
        lines.push(Line::default());
        lines
    }

    /// The question block: its header and counter, the question, the options, "Other", the hint. Always shown whole
    /// (the approval pins it to the panel's bottom).
    pub fn question_lines(&self, width: u16) -> Vec<Line<'static>> {
        let dim = Style::new().fg(theme::DIM);
        let accent = Style::new().fg(theme::ACCENT);
        let Some(q) = self.set.questions.get(self.current) else { return Vec::new() };
        let n = self.set.questions.len();
        let mut lines = Vec::new();
        let counter = if n > 1 { format!(" · {} of {n}", self.current + 1) } else { String::new() };
        lines.push(Line::styled(format!("{}{counter}", printable(&q.header)), accent));
        lines.push(Line::styled(printable(&q.question), Style::new().add_modifier(Modifier::BOLD)));
        if q.multi_select {
            lines.push(Line::styled("Pick any that apply.", dim));
        }
        for (i, option) in q.options.iter().enumerate() {
            let active = i == self.cursor && !self.typing;
            let style = if active { accent } else { Style::new() };
            let tick = if !q.multi_select {
                String::new()
            } else if self.ticked[self.current][i] {
                "[x] ".into()
            } else {
                "[ ] ".into()
            };
            let mut spans = vec![
                Span::styled(if active { "❯ " } else { "  " }, style),
                Span::styled(format!("{}. {tick}{}", i + 1, printable(&option.label)), style),
            ];
            if option.recommended {
                spans.push(Span::styled(" (recommended)", accent));
            }
            if !option.description.trim().is_empty() {
                spans.push(Span::styled(format!(" · {}", printable(&option.description)), dim));
            }
            lines.push(Line::from(spans));
        }
        let on_other = self.cursor == q.options.len();
        let style = if on_other { accent } else { Style::new() };
        let typed = &self.typed[self.current];
        let mut other = vec![
            Span::styled(if on_other { "❯ " } else { "  " }, style),
            Span::styled(format!("{}. {OTHER}", q.options.len() + 1), style),
        ];
        if self.typing || !typed.is_empty() {
            other.push(Span::raw(format!(": {}", printable(typed))));
            if self.typing {
                other.push(Span::styled("▏", accent));
            }
        } else {
            other.push(Span::styled(" · type your own answer", dim));
        }
        lines.push(Line::from(other));
        let hint = if self.typing {
            "enter sends · backspace on empty goes back · esc leaves the input"
        } else if q.multi_select {
            "↑↓ move · space ticks · enter confirms · type for Other · esc stops"
        } else {
            "↑↓ move · enter picks · type for Other · esc stops"
        };
        let back = if self.current > 0 && !self.typing { " · ← back" } else { "" };
        lines.push(Line::styled(format!("{hint}{back}"), dim));
        wrap_all(&lines, width)
    }

    /// Everything, at `width`: the plan (at most `plan_rows`), `waiting` (other asks queued behind), the question.
    pub fn lines(&self, width: u16, plan_rows: usize, waiting: usize) -> Vec<Line<'static>> {
        let mut lines = self.plan_lines(width, plan_rows);
        if waiting > 0 {
            lines.push(Line::styled(format!("{waiting} more waiting"), Style::new().fg(theme::DIM)));
        }
        lines.extend(self.question_lines(width));
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::{Question, QuestionOption};

    fn q(text: &str, labels: &[&str], multi: bool) -> Question {
        Question {
            question: text.into(),
            header: "Pick".into(),
            options: labels
                .iter()
                .map(|l| QuestionOption { label: l.to_string(), description: format!("{l} it"), recommended: false })
                .collect(),
            multi_select: multi,
        }
    }

    fn picker(questions: Vec<Question>) -> QuestionPicker {
        QuestionPicker::new(QuestionSet { questions, plan: None })
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn typed(p: &mut QuestionPicker, text: &str) -> Option<PickerOutcome> {
        let mut out = None;
        for c in text.chars() {
            out = p.on_key(key(KeyCode::Char(c)));
        }
        out
    }

    fn text(lines: &[Line<'_>]) -> String {
        lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn arrows_and_enter_answer_each_question_in_turn() {
        let mut p = picker(vec![q("Which database?", &["Postgres", "SQLite"], false), q("Tests?", &["Yes", "No"], false)]);
        assert_eq!(p.on_key(key(KeyCode::Down)), None);
        assert_eq!(p.on_key(key(KeyCode::Enter)), None, "the first answer moves on to the second question");
        assert_eq!((p.current, p.cursor), (1, 0));
        // ↑ wraps to "Other", ↑ again to the last option.
        p.on_key(key(KeyCode::Up));
        assert_eq!(p.cursor, 2);
        p.on_key(key(KeyCode::Up));
        assert_eq!(p.on_key(key(KeyCode::Enter)), Some(PickerOutcome::Answered(vec![vec!["SQLite".into()], vec!["No".into()]])));
    }

    #[test]
    fn a_digit_picks_and_left_goes_back() {
        let mut p = picker(vec![q("A?", &["a1", "a2"], false), q("B?", &["b1", "b2"], false)]);
        assert_eq!(p.on_key(key(KeyCode::Char('2'))), None);
        assert_eq!(p.current, 1);
        p.on_key(key(KeyCode::Left));
        assert_eq!(p.current, 0, "← takes the first answer back");
        p.on_key(key(KeyCode::Char('1')));
        assert_eq!(p.on_key(key(KeyCode::Char('1'))), Some(PickerOutcome::Answered(vec![vec!["a1".into()], vec!["b1".into()]])));
    }

    #[test]
    fn space_ticks_a_multi_select_and_enter_confirms() {
        let mut p = picker(vec![q("Which?", &["a", "b", "c"], true)]);
        p.on_key(key(KeyCode::Char(' ')));
        p.on_key(key(KeyCode::Down));
        p.on_key(key(KeyCode::Down));
        p.on_key(key(KeyCode::Char(' ')));
        assert!(text(&p.question_lines(80)).contains("[x] a"));
        assert!(text(&p.question_lines(80)).contains("[ ] b"));
        assert_eq!(p.on_key(key(KeyCode::Enter)), Some(PickerOutcome::Answered(vec![vec!["a".into(), "c".into()]])));
        // Nothing ticked: Enter takes the row under the cursor.
        let mut p = picker(vec![q("Which?", &["a", "b"], true)]);
        p.on_key(key(KeyCode::Down));
        assert_eq!(p.on_key(key(KeyCode::Enter)), Some(PickerOutcome::Answered(vec![vec!["b".into()]])));
    }

    #[test]
    fn other_takes_a_typed_answer() {
        // Typing anywhere starts it.
        let mut p = picker(vec![q("Which?", &["a", "b"], false)]);
        assert_eq!(typed(&mut p, "neither, use redis"), None);
        assert!(p.typing);
        assert!(text(&p.question_lines(80)).contains("3. Other: neither, use redis▏"));
        assert_eq!(p.on_key(key(KeyCode::Enter)), Some(PickerOutcome::Answered(vec![vec!["neither, use redis".into()]])));
        // Enter on the row opens it; an empty input sends nothing, Backspace on it goes back to the options.
        let mut p = picker(vec![q("Which?", &["a", "b"], false)]);
        p.on_key(key(KeyCode::Up));
        p.on_key(key(KeyCode::Enter));
        assert!(p.typing);
        assert_eq!(p.on_key(key(KeyCode::Enter)), None);
        p.on_key(key(KeyCode::Backspace));
        assert!(!p.typing);
        // Esc only leaves the input; the text stays.
        typed(&mut p, "x");
        p.on_key(key(KeyCode::Esc));
        assert!(!p.typing);
        assert!(text(&p.question_lines(80)).contains("Other: x"));
        // A multi-select's answer is the ticked labels and the typed text.
        let mut p = picker(vec![q("Which?", &["a", "b"], true)]);
        p.on_key(key(KeyCode::Char(' ')));
        typed(&mut p, "z");
        assert_eq!(p.on_key(key(KeyCode::Enter)), Some(PickerOutcome::Answered(vec![vec!["a".into(), "z".into()]])));
    }

    #[test]
    fn a_paste_goes_into_other_on_one_line() {
        let mut p = picker(vec![q("Which?", &["a", "b"], false)]);
        assert!(p.paste("two\nlines\u{1b}[2J"));
        assert!(p.typing);
        assert_eq!(p.on_key(key(KeyCode::Enter)), Some(PickerOutcome::Answered(vec![vec!["two lines[2J".into()]])));
    }

    #[test]
    fn the_recommended_option_is_marked_and_enter_takes_it() {
        let mut first = q("Which database?", &["SQLite", "Postgres"], false);
        first.options[1].recommended = true;
        let second = q("How big?", &["Small", "Big"], false);
        let mut p = picker(vec![first, second]);
        assert_eq!(p.cursor, 1, "the cursor starts on the recommendation");
        let shown = text(&p.question_lines(80));
        assert!(shown.contains("2. Postgres (recommended)"), "{shown}");
        assert!(!shown.contains("SQLite (recommended)"), "{shown}");
        assert_eq!(p.on_key(key(KeyCode::Enter)), None);
        // A question with no recommendation starts on its first option.
        assert_eq!(p.cursor, 0);
        assert!(!text(&p.question_lines(80)).contains("(recommended)"));
        assert_eq!(
            p.on_key(key(KeyCode::Enter)),
            Some(PickerOutcome::Answered(vec![vec!["Postgres".into()], vec!["Small".into()]]))
        );
    }

    #[test]
    fn the_models_text_is_drawn_printable_and_the_plan_is_cut_to_fit() {
        let mut question = q("Which\u{1b}]52;c;x\u{7}?", &["a\u{202e}b", "c"], false);
        question.header = "H\u{1b}[2J".into();
        let plan = (1..=30).map(|i| format!("- step {i}")).collect::<Vec<_>>().join("\n");
        let p = QuestionPicker::new(QuestionSet { questions: vec![question], plan: Some(plan) });
        let all = text(&p.lines(60, 10, 1));
        assert!(!all.contains('\u{1b}') && !all.contains('\u{202e}'), "{all}");
        assert!(all.starts_with("The plan"), "{all}");
        assert!(all.contains("more lines (the whole plan is in the conversation above)"), "{all}");
        assert!(!all.contains("step 30"), "{all}");
        assert!(all.contains("1 more waiting"), "{all}");
        assert!(all.contains("esc stops"), "{all}");
    }
}
