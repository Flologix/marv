//! marv-rs only (not in Marv): reasoning a server leaves in the reply's text as `<think>…</think>`.
//!
//! vLLM, LM Studio or a proxy started without a reasoning parser streams a Qwen, DeepSeek or GLM model's reasoning as
//! ordinary content. The person then read it as the answer, every later request sent it again, and a reply that was
//! only reasoning counted as an answer and ended the run. [`ThinkSplitter`] turns it into `ThinkingDelta`s, in both the
//! OpenAI-compatible and the Ollama adapter.
//!
//! - Only a tag that opens the reply counts (after whitespace): code or prose that mentions `<think>` later is text.
//! - A tag cut in two by a chunk is held back until it's whole. A reply that ends inside the block was all reasoning.
//! - The blank lines between the block and the answer go with it, so an answer doesn't start with them.
//! - The reasoning isn't sent back to the model: these models' own chat templates drop it from earlier turns.
//! - Some templates put `<think>` in the prompt, so only `</think>` arrives. By then the reasoning has been streamed as
//!   text, and nothing before it said so: left as it is.

use marv_core::ProviderEvent;

const TAGS: [(&str, &str); 2] = [("<think>", "</think>"), ("<thinking>", "</thinking>")];

/// The most whitespace held back at the reply's start or after the block. More is passed on as text, so a reply that is
/// nothing but newlines still reaches the degenerate guard.
const MAX_BLANK: usize = 64;

#[derive(Debug, Default, Clone, Copy, PartialEq)]
enum State {
    /// Nothing but whitespace, or the start of a tag, so far.
    #[default]
    Start,
    /// In the block, until this closing tag.
    Inside(&'static str),
    /// Right after the block.
    Closed,
    Text,
}

/// Splits one reply's text into reasoning and answer.
#[derive(Debug, Default)]
pub struct ThinkSplitter {
    state: State,
    held: String,
}

impl ThinkSplitter {
    /// The server sends reasoning in a field of its own: a `<think>` that opens the answer is the answer's.
    pub fn off(&mut self) {
        if self.state == State::Start && self.held.is_empty() {
            self.state = State::Text;
        }
    }

    /// Adds a piece of the reply's text; what it settles goes to `out`.
    pub fn push(&mut self, text: &str, out: &mut Vec<ProviderEvent>) {
        self.held.push_str(text);
        loop {
            match self.state {
                State::Start => {
                    let rest = self.held.trim_start();
                    if let Some((open, close)) = TAGS.iter().find(|(open, _)| rest.starts_with(open)) {
                        self.held = rest[open.len()..].to_string();
                        self.state = State::Inside(close);
                        continue;
                    }
                    let blank = self.held.len() - rest.len();
                    if blank <= MAX_BLANK && TAGS.iter().any(|(open, _)| open.starts_with(rest)) {
                        return;
                    }
                    self.state = State::Text;
                }
                State::Inside(close) => {
                    let Some(at) = self.held.find(close) else {
                        let keep = held_back(&self.held, close);
                        let settled = self.held.len() - keep;
                        push(out, ProviderEvent::ThinkingDelta, self.held.drain(..settled).collect());
                        return;
                    };
                    push(out, ProviderEvent::ThinkingDelta, self.held[..at].to_string());
                    self.held.drain(..at + close.len());
                    self.state = State::Closed;
                }
                State::Closed => {
                    let blank = self.held.len() - self.held.trim_start().len();
                    if blank == self.held.len() && blank <= MAX_BLANK {
                        return;
                    }
                    if blank < self.held.len() {
                        self.held.drain(..blank);
                    }
                    self.state = State::Text;
                }
                State::Text => return push(out, ProviderEvent::TextDelta, std::mem::take(&mut self.held)),
            }
        }
    }

    /// The reply is over (or broke off): what was held back is what it looked like so far.
    pub fn finish(&mut self, out: &mut Vec<ProviderEvent>) {
        let held = std::mem::take(&mut self.held);
        match self.state {
            State::Start | State::Text => push(out, ProviderEvent::TextDelta, held),
            State::Inside(_) => push(out, ProviderEvent::ThinkingDelta, held),
            State::Closed => {}
        }
    }
}

fn push(out: &mut Vec<ProviderEvent>, event: fn(String) -> ProviderEvent, text: String) {
    if !text.is_empty() {
        out.push(event(text));
    }
}

/// How many bytes at the end of `text` may be the start of `tag`.
fn held_back(text: &str, tag: &str) -> usize {
    (1..tag.len()).rev().find(|&n| text.ends_with(&tag[..n])).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (reasoning, text) of a reply streamed in these pieces.
    fn split(pieces: &[&str]) -> (String, String) {
        let (mut splitter, mut out) = (ThinkSplitter::default(), Vec::new());
        for piece in pieces {
            splitter.push(piece, &mut out);
        }
        splitter.finish(&mut out);
        let mut said = (String::new(), String::new());
        for event in out {
            match event {
                ProviderEvent::ThinkingDelta(t) => said.0.push_str(&t),
                ProviderEvent::TextDelta(t) => said.1.push_str(&t),
                other => panic!("{other:?}"),
            }
        }
        said
    }

    /// Whole, cut in two at every place, and one character at a time.
    fn every_way(reply: &str) -> (String, String) {
        let whole = split(&[reply]);
        for (at, _) in reply.char_indices() {
            assert_eq!(split(&[&reply[..at], &reply[at..]]), whole, "cut at {at}: {reply:?}");
        }
        let chars: Vec<String> = reply.chars().map(String::from).collect();
        assert_eq!(split(&chars.iter().map(String::as_str).collect::<Vec<_>>()), whole, "{reply:?}");
        whole
    }

    #[test]
    fn a_block_that_opens_the_reply_is_reasoning_wherever_the_chunks_fall() {
        for (reply, thought, text) in [
            ("<think>Let me check é</think>Done.", "Let me check é", "Done."),
            ("\n<think>\na < b</thin\n</think>\n\nDone.\n", "\na < b</thin\n", "Done.\n"),
            ("<thinking>a</think>b</thinking>c", "a</think>b", "c"),
            // Only reasoning: no text at all, so the loop sees an empty reply and asks again.
            ("<think>hm</think>\n\n", "hm", ""),
            // Cut off by the length limit inside the block.
            ("<think>hm, and then </thi", "hm, and then </thi", ""),
            ("<think></think>\n\nHi", "", "Hi"),
        ] {
            assert_eq!(every_way(reply), (thought.to_string(), text.to_string()), "{reply:?}");
        }
    }

    #[test]
    fn a_tag_anywhere_else_is_text() {
        for reply in [
            "The tag is <think>x</think>.",
            "`<think>` opens it",
            "<thin",
            "<thinker>x</thinker>",
            "  \n",
            "",
            "no tag</think>answer",
            "Hi <think>",
        ] {
            assert_eq!(every_way(reply), (String::new(), reply.to_string()));
        }
    }

    /// A second block, after the first one's answer began, is text like any other mention.
    #[test]
    fn only_the_first_block_counts() {
        assert_eq!(every_way("<think>a</think>b<think>c</think>"), ("a".into(), "b<think>c</think>".into()));
    }

    #[test]
    fn a_flood_of_newlines_is_not_held_back() {
        for start in ["", "<think>x</think>"] {
            let (mut splitter, mut out) = (ThinkSplitter::default(), Vec::new());
            splitter.push(start, &mut out);
            for _ in 0..=MAX_BLANK {
                splitter.push("\n", &mut out);
            }
            assert!(matches!(out.last(), Some(ProviderEvent::TextDelta(t)) if t.len() == MAX_BLANK + 1), "{out:?}");
        }
    }

    #[test]
    fn a_server_with_a_reasoning_field_of_its_own_turns_it_off() {
        let (mut splitter, mut out) = (ThinkSplitter::default(), Vec::new());
        splitter.off();
        splitter.push("<think>x</think>", &mut out);
        assert_eq!(out, [ProviderEvent::TextDelta("<think>x</think>".into())]);
    }
}
