//! marv-rs only (not in Marv): tool calls an open-weight model writes as text.
//!
//! A server without the model's tool-call parser (vLLM, LM Studio, llama.cpp or SGLang started without the right flag,
//! or a host that sometimes leaks a call) streams the call's markup as ordinary content. It was shown to the person and
//! read as the answer, so the run ended at its first step. [`TextCalls`] turns such a reply back into calls, in both the
//! OpenAI-compatible and the Ollama adapter. They become ordinary [`ToolCall`]s, so every approval applies as usual.
//!
//! Formats: Hermes/Qwen JSON in `<tool_call>`; Qwen-Coder `<function=…><parameter=…>`; GLM `<arg_key>`/`<arg_value>`;
//! DeepSeek's section tokens and its later DSML; Kimi's section tokens; harmony `to=functions.NAME…<|message|>{…}`; and
//! a reply that is nothing but `{"name": …, "arguments": {…}}`.
//!
//! **Text that only shows a call must never run.** So the markup is a call only when all of this holds, and otherwise
//! the reply is passed on unchanged:
//! - tools were offered and may be called, the server sent no call of its own, and the reply ended by itself (one cut
//!   off by the length limit stays a cut-off);
//! - it starts a line (or directly follows a sentence's end, as GLM and DeepSeek write it), outside a fenced block, and
//!   nothing but calls follows it. A quote closed by anything (a fence, a tag, a word) is therefore never one;
//! - every call names an offered tool and is whole, with arguments that parse;
//! - no call is a copy of something the model was given (the person's messages, tool results, the system prompt, a tool's
//!   description) or wrote into a call itself, whatever happened to its line breaks, indentation and escapes. This is
//!   what stops a file, shown without a fence at the end of a reply, from running. It goes for each plain-text argument
//!   too: a file copied into one may be made to close it and open another argument, or a call, of its own;
//! - **the first markup decides.** Once some outside a fence isn't a call, the rest of the reply is text, so a rejected
//!   call can't expose one inside its arguments.
//!
//! While streaming, text that may start a call is held back until it's settled, so neither the screen nor the history
//! shows it. The verdict depends only on the whole reply, never on where the chunks cut it: a rejection is reached early
//! only when no continuation could change it.

use std::ops::Range;
use std::sync::{Arc, LazyLock};

use marv_core::{ChatTurn, ProviderEvent, ToolCall, ToolSpec};
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;

use crate::think::ThinkSplitter;

const TOOL_CALL: &str = "<tool_call>";
const FUNCTION: &str = "<function=";
const DEEPSEEK: &str = "<｜tool▁calls▁begin｜>";
const DSML: [(&str, &str); 2] =
    [("<｜DSML｜function_calls>", "</｜DSML｜function_calls>"), ("<｜DSML｜tool_calls>", "</｜DSML｜tool_calls>")];
const KIMI: &str = "<|tool_calls_section_begin|>";
/// How a harmony message starts; only its header says whether it's a call.
const HARMONY: [&str; 2] = ["<|start|>assistant", "<|channel|>"];
const HARMONY_BODY: &str = "<|message|>";
const HARMONY_TO: &str = "to=functions.";

/// What opens a call.
const OPENERS: [&str; 8] = [TOOL_CALL, FUNCTION, DEEPSEEK, DSML[0].0, DSML[1].0, KIMI, HARMONY[0], HARMONY[1]];
/// Markup inside an XML-style argument: where that argument ends can't be told for sure, so it isn't a call.
const NESTED: [&str; 6] = [TOOL_CALL, FUNCTION, "<parameter=", "<arg_key>", "<arg_value>", "｜DSML｜"];

/// The longest tool name, argument name or harmony header looked for.
const MAX_NAME: usize = 200;
/// The most whitespace between two parts of a call, or after it.
const MAX_BLANK: usize = 1024;
/// Held text is looked at again when it has doubled, from this size on (so a long file costs one pass, not one a chunk).
const FIRST_LOOK: usize = 32;

/// What a request offered the model, and what it had been given to quote from.
#[derive(Debug, Default)]
pub struct Offer {
    tools: Vec<ToolSpec>,
    given: Vec<String>,
}

impl Offer {
    /// For a request with these tools (none when they may not be called), system prompt and history.
    pub fn new(tools: Vec<ToolSpec>, system: Option<&str>, history: &[ChatTurn]) -> Self {
        if tools.is_empty() {
            return Self::default();
        }
        let mut given: Vec<String> = system.map(str::to_string).into_iter().collect();
        given.extend(tools.iter().map(|tool| format!("{}\n{}", tool.description, tool.parameters)));
        for turn in history {
            match turn {
                ChatTurn::User { text, .. } | ChatTurn::Tool { text, .. } => given.push(text.clone()),
                // Not its words: it may make the same call again. But a file it wrote may show one.
                ChatTurn::Assistant { tool_calls, .. } => given.extend(tool_calls.iter().map(|call| call.arguments.clone())),
            }
        }
        Self { tools, given }
    }

    fn tool(&self, name: &str) -> Option<&ToolSpec> {
        self.tools.iter().find(|tool| tool.name == name)
    }

    /// Whether every line of one of `parts` is in one of the texts the model was given, as [`bare_text`]. By line, so a
    /// file shown with line numbers still matches; and without those numbers, so one whose lines were joined does too.
    fn gave<'t>(&self, parts: impl Iterator<Item = &'t str>) -> bool {
        static NUMBER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?m)^[ \t]*\d+[→\t:|]").unwrap());
        // What closes a call isn't looked for: a copied file that opened one leaves that to the reply.
        static END: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"(?:["}\]\s]|</[^<>\s]+>)+$"#).unwrap());
        let parts: Vec<Vec<String>> = parts.map(|part| END.replace(part, "").lines().map(bare_text).collect()).collect();
        let has = |text: &str| {
            let text = bare_text(text);
            parts.iter().any(|lines| lines.iter().all(|line| text.contains(line)))
        };
        self.given.iter().any(|text| has(text) || has(&NUMBER.replace_all(text, "")))
    }
}

/// `text` without what a copy of it may change: whitespace, and the escapes of JSON and HTML. Without emoji either: JSON
/// may escape one as two halves.
fn bare_text(text: &str) -> String {
    static ESCAPE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"\\+(?:u([0-9a-fA-F]{4})|[nrt])|&(?:amp;)*(?:(lt|gt|quot|apos|amp);|#(\d{1,7});|#[xX]([0-9a-fA-F]{1,6});)",
        )
        .unwrap()
    });
    let plain = ESCAPE.replace_all(text, |c: &regex::Captures| {
        let code = |i: usize, radix| c.get(i).and_then(|n| u32::from_str_radix(n.as_str(), radix).ok()).and_then(char::from_u32);
        let named = c.get(2).map(|name| match name.as_str() {
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => '&',
        });
        named.or(code(1, 16)).or(code(3, 10)).or(code(4, 16)).map(String::from).unwrap_or_default()
    });
    // Zero-width and direction marks, soft hyphens, variation selectors: a page can put one in the call it shows, and a
    // model leaves it out of its copy.
    let unseen = |c: char| {
        matches!(c, '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}')
    };
    plain.chars().filter(|&c| !c.is_whitespace() && !unseen(c) && c != '\\' && c <= '\u{ffff}').collect()
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
enum State {
    /// Looking for the first markup.
    #[default]
    Looking,
    /// All of `held` is a call, as far as it goes. `bare`: JSON without markup.
    Call { bare: bool },
    /// The rest of the reply is text.
    Off,
}

/// Takes the calls out of one reply's text. The default takes none.
#[derive(Debug, Default)]
pub struct TextCalls {
    offer: Arc<Offer>,
    state: State,
    /// Text not passed on yet.
    held: String,
    /// Look at a held call again at this size.
    next_look: usize,
    /// The held call named an offered tool: it's being written.
    writing: bool,
    /// Something other than whitespace was passed on.
    began: bool,
    /// The line passed on so far.
    line: String,
    /// The open fence: its character, its length, and whether it's in a block quote.
    fence: Option<(char, usize, bool)>,
}

impl TextCalls {
    /// For one attempt at a reply. `kept`: the text it continues (#64), which may have left a fence open.
    pub fn new(offer: Arc<Offer>, kept: &str) -> Self {
        let mut calls =
            Self { state: if offer.tools.is_empty() { State::Off } else { State::Looking }, offer, ..Self::default() };
        if !kept.is_empty() {
            calls.began = true;
            let mut passed = Vec::new();
            calls.push(kept, &mut passed);
            calls.release(&mut passed);
            calls.writing = false;
        }
        calls
    }

    /// A call is being written (a drop now can't be continued: what came next would be half a call, read as text). From
    /// its first marker on, though the marker isn't whole; a lone `<` is more likely a comparison.
    pub fn writing(&self) -> bool {
        self.writing || matches!(self.state, State::Call { .. }) || (self.state == State::Looking && self.held.len() > 1)
    }

    /// Adds a piece of the reply's text; what isn't a call goes to `out`.
    pub fn push(&mut self, text: &str, out: &mut Vec<ProviderEvent>) {
        self.held.push_str(text);
        self.settle(false, out);
    }

    /// The reply is over. The calls it ended with, if `ended` (by itself, with no call of the server's own); anything
    /// else held back goes to `out` as the text it is.
    pub fn finish(&mut self, ended: bool, out: &mut Vec<ProviderEvent>) -> Vec<ToolCall> {
        let calls = if ended { self.settle(true, out) } else { Vec::new() };
        self.release(out);
        calls
    }

    /// Decides as much as `held` allows (all of it, once the reply `ended`).
    fn settle(&mut self, ended: bool, out: &mut Vec<ProviderEvent>) -> Vec<ToolCall> {
        let mut passed = String::new();
        let mut calls = Vec::new();
        loop {
            if self.state == State::Looking {
                self.look(&mut passed);
            }
            let State::Call { bare } = self.state else { break };
            if !ended && self.held.len() < self.next_look {
                break;
            }
            self.next_look = (2 * self.held.len()).max(FIRST_LOOK);
            let mut parser = Parser::new(&self.held, &self.offer, ended);
            match parser.reply(bare) {
                Ok(()) if !self.offer.gave(parser.parts.iter().map(|at| &self.held[at.clone()])) => {
                    calls = parser.calls;
                    self.held.clear();
                    break;
                }
                Err(Stop::Partial) if !ended => {
                    if let Some(name) = parser.name.filter(|_| !self.writing) {
                        // For the screen, and so the loop knows the reply is acting: a file can take minutes to write.
                        self.writing = true;
                        say(out, std::mem::take(&mut passed));
                        out.push(ProviderEvent::ToolCallDelta { index: 0, name, text: String::new() });
                    }
                    break;
                }
                // A JSON answer isn't markup: a call may still follow it.
                _ if bare => (self.state, self.began, self.writing, self.next_look) = (State::Looking, true, false, 0),
                _ => (self.state, self.writing) = (State::Off, false),
            }
        }
        if self.state == State::Off {
            passed.push_str(&std::mem::take(&mut self.held));
        }
        say(out, passed);
        calls
    }

    /// The stream broke off or failed: what was held back goes to `out`, so it isn't lost.
    pub fn release(&mut self, out: &mut Vec<ProviderEvent>) {
        self.writing = self.writing();
        let mut passed = String::new();
        self.pass(self.held.len(), &mut passed);
        if self.state != State::Looking {
            self.state = State::Off;
        }
        say(out, passed);
    }

    /// Passes on the first `n` bytes held, keeping track of the line and the fence they leave open.
    fn pass(&mut self, n: usize, passed: &mut String) {
        let text: String = self.held.drain(..n).collect();
        for piece in text.split_inclusive('\n') {
            self.began |= !piece.trim().is_empty();
            self.line.push_str(piece);
            if piece.ends_with('\n') {
                self.fence = after_line(self.fence, &self.line);
                self.line.clear();
            }
        }
        passed.push_str(&text);
    }

    /// Passes on text up to the first markup, and decides what that is as soon as it's whole.
    fn look(&mut self, passed: &mut String) {
        if !self.began {
            let blank = self.held.len() - self.held.trim_start().len();
            self.pass(blank, passed);
            if self.held.starts_with('{') && self.may_call_here() {
                self.state = State::Call { bare: true };
                return;
            }
        }
        while let Some(at) = self.held.find('<') {
            self.pass(at, passed);
            // In a fence, or `quoted` as code: a mention, wherever it leads.
            if self.fence.is_some() || self.line.ends_with('`') {
                self.pass(1, passed);
                continue;
            }
            let Some(opener) = OPENERS.iter().find(|opener| self.held.starts_with(**opener)) else {
                if OPENERS.iter().any(|opener| opener.starts_with(&self.held)) {
                    return;
                }
                self.pass(1, passed);
                continue;
            };
            if HARMONY.contains(opener) {
                match self.held.find(HARMONY_BODY).filter(|&body| body <= MAX_NAME) {
                    None if self.held.len() <= MAX_NAME + HARMONY_BODY.len() => return,
                    None => {
                        self.pass(1, passed);
                        continue;
                    }
                    // A message that isn't a call (its reasoning, or a word to the person): only its header is markup.
                    Some(body) if !self.held[..body].contains(HARMONY_TO) => {
                        self.pass(body + HARMONY_BODY.len(), passed);
                        continue;
                    }
                    Some(_) => {}
                }
            }
            self.state = if self.may_call_here() { State::Call { bare: false } } else { State::Off };
            return;
        }
        self.pass(self.held.len(), passed);
    }

    /// Whether a call may start after what's on the line: nothing (an indented line is code), or a sentence's end.
    fn may_call_here(&self) -> bool {
        let indent = self.line.len() - self.line.trim_start().len();
        if indent > 3 || self.line.starts_with('\t') {
            return false;
        }
        let line = &self.line[indent..];
        let ended = line.ends_with(['.', '!', '?', ':', '。', '！', '？', '：']) || line.ends_with("<|end|>");
        line.is_empty() || (ended && !line.starts_with(['>', '|']) && line.matches('`').count().is_multiple_of(2))
    }
}

fn say(out: &mut Vec<ProviderEvent>, text: String) {
    if !text.is_empty() {
        out.push(ProviderEvent::TextDelta(text));
    }
}

/// The fence open after `line`, given the one open before it. One in a list item or a block quote counts too.
fn after_line(fence: Option<(char, usize, bool)>, line: &str) -> Option<(char, usize, bool)> {
    let run = |text: &str, c: char| text.chars().take_while(|&x| x == c).count();
    let mut text = line.trim();
    if let Some((c, length, quoted)) = fence {
        while let Some(rest) = text.strip_prefix('>').filter(|_| quoted) {
            text = rest.trim_start();
        }
        let closes = run(text, c) >= length && text.chars().all(|x| x == c);
        return fence.filter(|_| !closes);
    }
    let quoted = text.starts_with('>');
    while let Some(rest) = after_list_marker(text) {
        text = rest.trim_start();
    }
    let c = text.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let length = run(text, c);
    // "```x``` is inline" is code in a line, not a fence.
    (length >= 3 && !(c == '`' && text[length..].contains('`'))).then_some((c, length, quoted))
}

/// `text` without the `>`, `-`, `*`, `+` or `1.` it starts with.
fn after_list_marker(text: &str) -> Option<&str> {
    if let Some(rest) = text.strip_prefix('>') {
        return Some(rest);
    }
    let number = text.trim_start_matches(|c: char| c.is_ascii_digit());
    let rest = match number.len() < text.len() {
        true => number.strip_prefix(['.', ')']),
        false => text.strip_prefix(['-', '*', '+']),
    }?;
    rest.starts_with([' ', '\t']).then_some(rest)
}

/// Why the text isn't calls.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Stop {
    /// It is so far, and it isn't whole.
    Partial,
    /// It isn't, whatever comes after it.
    No,
}

type Parsed<T> = Result<T, Stop>;

/// `{"name": …, "arguments": {…}}`; any other field is ignored.
#[derive(Deserialize)]
struct JsonCall<'a> {
    name: String,
    #[serde(borrow)]
    arguments: &'a RawValue,
}

/// The same, and nothing else.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BareCall<'a> {
    name: String,
    #[serde(borrow)]
    arguments: &'a RawValue,
}

/// Reads calls from the start of `text`.
struct Parser<'a> {
    text: &'a str,
    at: usize,
    /// `text` is all there will be.
    ended: bool,
    offer: &'a Offer,
    calls: Vec<ToolCall>,
    /// Where each call is, and each argument written as plain text, for [`Offer::gave`].
    parts: Vec<Range<usize>>,
    /// The first tool named, as soon as it is.
    name: Option<String>,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str, offer: &'a Offer, ended: bool) -> Self {
        Self { text, at: 0, ended, offer, calls: Vec::new(), parts: Vec::new(), name: None }
    }

    /// The whole text as calls, one after another.
    fn reply(&mut self, bare: bool) -> Parsed<()> {
        if bare {
            self.bare()?;
        }
        loop {
            self.blank()?;
            if self.rest().is_empty() && (!self.calls.is_empty()) {
                return if self.ended { Ok(()) } else { Err(Stop::Partial) };
            }
            if bare {
                return Err(Stop::No);
            }
            self.block()?;
        }
    }

    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    /// Skips whitespace. A flood of it is no call: it goes on as text, where the degenerate guard sees it.
    fn blank(&mut self) -> Parsed<()> {
        let start = self.at;
        self.at = self.text.len() - self.rest().trim_start().len();
        if self.at - start > MAX_BLANK { Err(Stop::No) } else { Ok(()) }
    }

    /// Skips whitespace, then `token` if it's next.
    fn maybe(&mut self, token: &str) -> Parsed<bool> {
        self.blank()?;
        if self.rest().starts_with(token) {
            self.at += token.len();
            return Ok(true);
        }
        if !self.ended && token.starts_with(self.rest()) {
            return Err(Stop::Partial);
        }
        Ok(false)
    }

    fn token(&mut self, token: &str) -> Parsed<()> {
        if self.maybe(token)? { Ok(()) } else { Err(Stop::No) }
    }

    /// A short piece of text up to `token`, which is skipped.
    fn until(&mut self, token: &str) -> Parsed<&'a str> {
        let rest = self.rest();
        match rest.find(token) {
            Some(n) if n <= MAX_NAME => {
                self.at += n + token.len();
                Ok(&rest[..n])
            }
            None if rest.len() <= MAX_NAME + token.len() => Err(Stop::Partial),
            _ => Err(Stop::No),
        }
    }

    /// A tool's name: one that was offered.
    fn named(&mut self, name: &str) -> Parsed<&'a ToolSpec> {
        let tool = self.offer.tool(name.trim()).ok_or(Stop::No)?;
        self.name.get_or_insert_with(|| tool.name.clone());
        Ok(tool)
    }

    /// One JSON value.
    fn json<T: Deserialize<'a>>(&mut self) -> Parsed<T> {
        let mut values = serde_json::Deserializer::from_str(self.rest()).into_iter::<T>();
        match values.next() {
            Some(Ok(value)) => {
                self.at += values.byte_offset();
                Ok(value)
            }
            Some(Err(error)) if !error.is_eof() => Err(Stop::No),
            _ => Err(Stop::Partial),
        }
    }

    /// The arguments, a JSON object kept as the model wrote it.
    fn arguments(&mut self) -> Parsed<String> {
        self.blank()?;
        object(self.json()?)
    }

    /// `{"name": …, "arguments": {…}}`, saying the name as soon as it's there.
    fn json_call<T: Deserialize<'a>>(&mut self, parts: fn(T) -> (String, &'a RawValue)) -> Parsed<(String, String)> {
        static NAME: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"^\{\s*"name"\s*:\s*"([^"\\]*)""#).unwrap());
        if let Some(name) = NAME.captures(self.rest()) {
            self.named(&name[1])?;
        }
        let (name, arguments) = parts(self.json()?);
        Ok((self.named(&name)?.name.clone(), object(arguments)?))
    }

    fn call(&mut self, start: usize, name: &str, arguments: String) {
        let id = format!("call_{}", self.calls.len());
        self.calls.push(ToolCall { id, name: name.to_string(), arguments });
        self.parts.push(start..self.at);
    }

    fn bare(&mut self) -> Parsed<()> {
        // Most JSON answers are told apart by their first field.
        static OTHER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"^\{\s*(?:[^\s"]|"([^"]*)")"#).unwrap());
        let first = OTHER.captures(self.text).map(|c| c.get(1).map_or("", |key| key.as_str()));
        if first.is_some_and(|key| key != "name" && key != "arguments") {
            return Err(Stop::No);
        }
        let (name, arguments) = self.json_call(|c: BareCall<'a>| (c.name, c.arguments))?;
        self.call(0, &name, arguments);
        Ok(())
    }

    /// The next call, or section of calls.
    fn block(&mut self) -> Parsed<()> {
        let start = self.at;
        if self.maybe(TOOL_CALL)? {
            self.blank()?;
            return match self.rest().chars().next() {
                None => Err(Stop::Partial),
                Some('{') => {
                    let (name, arguments) = self.json_call(|c: JsonCall<'a>| (c.name, c.arguments))?;
                    // The JSON is whole, so a closing tag the server took for a stop sequence isn't missed.
                    if !self.maybe("</tool_call>")? && !self.rest().is_empty() {
                        return Err(Stop::No);
                    }
                    self.call(start, &name, arguments);
                    Ok(())
                }
                Some('<') => {
                    self.token(FUNCTION)?;
                    self.function(start)
                }
                Some(_) => self.glm(start),
            };
        }
        if self.maybe(FUNCTION)? {
            return self.function(start);
        }
        if self.maybe(DEEPSEEK)? {
            return self.deepseek(start);
        }
        for (open, close) in DSML {
            if self.maybe(open)? {
                return self.dsml(start, close);
            }
        }
        if self.maybe(KIMI)? {
            return self.kimi(start);
        }
        for opener in HARMONY {
            if self.maybe(opener)? {
                return self.harmony(start);
            }
        }
        Err(Stop::No)
    }

    /// An argument written as plain text, up to `close` with one of `next` after it: a file may hold `close` itself.
    fn value(&mut self, close: &str, next: &[&str]) -> Parsed<&'a str> {
        let rest = self.rest();
        let mut from = 0;
        while let Some(n) = rest[from..].find(close) {
            let (value, after) = (&rest[..from + n], rest[from + n + close.len()..].trim_start());
            if next.iter().any(|token| after.starts_with(token)) {
                if NESTED.iter().any(|markup| value.contains(markup)) {
                    return Err(Stop::No);
                }
                self.at += from + n + close.len();
                return Ok(value);
            }
            if !self.ended && next.iter().any(|token| token.starts_with(after)) {
                return Err(Stop::Partial);
            }
            from += n + close.len();
        }
        Err(Stop::Partial)
    }

    /// `NAME>`, `<parameter=KEY>` blocks, `</function>`, and a `</tool_call>` even when its opening tag was left out.
    fn function(&mut self, start: usize) -> Parsed<()> {
        let name = self.until(">")?;
        let tool = self.named(name)?;
        let mut fields = Fields::new(tool);
        while !self.maybe("</function>")? {
            let from = self.at;
            self.token("<parameter=")?;
            let key = self.until(">")?;
            let value = self.value("</parameter>", &["<parameter=", "</function>"])?;
            self.parts.push(from..self.at);
            // The template puts the value on lines of its own.
            let value = value.strip_prefix("\r\n").or(value.strip_prefix('\n')).unwrap_or(value);
            let value = value.strip_suffix("\r\n").or(value.strip_suffix('\n')).unwrap_or(value);
            fields.add(key, value, None)?;
        }
        self.maybe("</tool_call>")?;
        self.call(start, &tool.name, fields.object());
        Ok(())
    }

    /// `NAME`, then `<arg_key>KEY</arg_key><arg_value>VALUE</arg_value>` pairs, then `</tool_call>`.
    fn glm(&mut self, start: usize) -> Parsed<()> {
        let rest = self.rest();
        let end = match rest.find(|c: char| c.is_whitespace() || c == '<') {
            Some(end) => end,
            None if rest.len() > MAX_NAME => return Err(Stop::No),
            None => return Err(Stop::Partial),
        };
        self.at += end;
        let tool = self.named(&rest[..end])?;
        let mut fields = Fields::new(tool);
        while !self.maybe("</tool_call>")? {
            let from = self.at;
            self.token("<arg_key>")?;
            let key = self.until("</arg_key>")?;
            self.token("<arg_value>")?;
            let value = self.value("</arg_value>", &["<arg_key>", "</tool_call>"])?;
            self.parts.push(from..self.at);
            fields.add(key, value, None)?;
        }
        self.call(start, &tool.name, fields.object());
        Ok(())
    }

    /// `<｜tool▁call▁begin｜>NAME<｜tool▁sep｜>{…}<｜tool▁call▁end｜>`, or (the first V3) `function<｜tool▁sep｜>NAME` and
    /// the arguments in a json fence.
    fn deepseek(&mut self, mut start: usize) -> Parsed<()> {
        let mut any = false;
        while self.maybe("<｜tool▁call▁begin｜>")? {
            let first = self.until("<｜tool▁sep｜>")?;
            let fenced = first.trim() == "function";
            let name = if fenced { self.until("\n")? } else { first };
            let tool = self.named(name)?;
            if fenced {
                self.token("```json")?;
            }
            let arguments = self.arguments()?;
            if fenced {
                self.token("```")?;
            }
            self.maybe("<｜tool▁call▁end｜>")?;
            self.call(start, &tool.name, arguments);
            (start, any) = (self.at, true);
        }
        self.section_end(any, "<｜tool▁calls▁end｜>")
    }

    /// `<|tool_call_begin|>functions.NAME:0<|tool_call_argument_begin|>{…}<|tool_call_end|>`.
    fn kimi(&mut self, mut start: usize) -> Parsed<()> {
        let mut any = false;
        while self.maybe("<|tool_call_begin|>")? {
            let id = self.until("<|tool_call_argument_begin|>")?.trim();
            let name = id.strip_prefix("functions.").unwrap_or(id);
            let tool = self.named(name.rsplit_once(':').map_or(name, |(name, _)| name))?;
            let arguments = self.arguments()?;
            self.maybe("<|tool_call_end|>")?;
            self.call(start, &tool.name, arguments);
            (start, any) = (self.at, true);
        }
        self.section_end(any, "<|tool_calls_section_end|>")
    }

    /// A section's closing token, which the server may have taken for a stop sequence.
    fn section_end(&mut self, any: bool, close: &str) -> Parsed<()> {
        self.maybe(close)?;
        any.then_some(()).ok_or(if self.rest().is_empty() { Stop::Partial } else { Stop::No })
    }

    /// `<｜DSML｜invoke name="NAME">` with `<｜DSML｜parameter name="KEY" string="true|false">` blocks.
    fn dsml(&mut self, mut start: usize, close: &str) -> Parsed<()> {
        let mut any = false;
        while !self.maybe(close)? {
            self.token("<｜DSML｜invoke name=\"")?;
            let name = self.until("\">")?;
            let tool = self.named(name)?;
            let mut fields = Fields::new(tool);
            while !self.maybe("</｜DSML｜invoke>")? {
                let from = self.at;
                self.token("<｜DSML｜parameter name=\"")?;
                let key = self.until("\" string=\"")?;
                let string = self.until("\">")?;
                let value = self.value("</｜DSML｜parameter>", &["<｜DSML｜parameter", "</｜DSML｜invoke>"])?;
                self.parts.push(from..self.at);
                fields.add(key, value, Some(string == "true"))?;
            }
            self.call(start, &tool.name, fields.object());
            (start, any) = (self.at, true);
        }
        any.then_some(()).ok_or(Stop::No)
    }

    /// A message header with `to=functions.NAME`, then `<|message|>{…}` and `<|call|>` (usually taken as the stop).
    fn harmony(&mut self, start: usize) -> Parsed<()> {
        let header = self.until(HARMONY_BODY)?;
        let (_, to) = header.split_once(HARMONY_TO).ok_or(Stop::No)?;
        let name = to.split(|c: char| c.is_whitespace() || c == '<').next().unwrap_or_default();
        let tool = self.named(name)?;
        let arguments = self.arguments()?;
        self.maybe("<|call|>")?;
        self.call(start, &tool.name, arguments);
        Ok(())
    }
}

/// `arguments`' own text, if it's an object.
fn object(arguments: &RawValue) -> Parsed<String> {
    let text = arguments.get();
    if text.starts_with('{') { Ok(text.to_string()) } else { Err(Stop::No) }
}

/// The JSON object built from arguments that were written as plain text.
struct Fields<'a> {
    tool: &'a ToolSpec,
    fields: Vec<(&'a str, String)>,
}

impl<'a> Fields<'a> {
    fn new(tool: &'a ToolSpec) -> Self {
        Self { tool, fields: Vec::new() }
    }

    /// `string`: whether the markup said the value is one; else the tool's schema does. A value that isn't the JSON its
    /// type calls for stays a string, for the tool's own check to answer.
    fn add(&mut self, key: &'a str, value: &str, string: Option<bool>) -> Parsed<()> {
        let key = key.trim();
        if key.is_empty() || self.fields.iter().any(|(k, _)| *k == key) {
            return Err(Stop::No);
        }
        let string = string.unwrap_or_else(|| takes_string(&self.tool.parameters["properties"][key]));
        let json = match value.trim() {
            _ if string => None,
            "True" => Some("true"),
            "False" => Some("false"),
            text => serde_json::from_str::<&RawValue>(text).ok().map(RawValue::get),
        };
        let json = json.map_or_else(|| Value::from(value).to_string(), str::to_string);
        self.fields.push((key, json));
        Ok(())
    }

    fn object(self) -> String {
        let fields: Vec<String> = self.fields.into_iter().map(|(k, v)| format!("{}:{v}", Value::from(k))).collect();
        format!("{{{}}}", fields.join(","))
    }
}

/// Whether a property's schema takes a string, or doesn't say.
fn takes_string(schema: &Value) -> bool {
    match (&schema["type"], schema["anyOf"].as_array().or(schema["oneOf"].as_array())) {
        (Value::String(kind), _) => kind == "string",
        (Value::Array(kinds), _) => kinds.iter().any(|kind| kind == "string"),
        (_, Some(any)) => any.iter().any(takes_string),
        _ => true,
    }
}

/// Everything done to a reply's text on its way out: a `<think>` block becomes reasoning, then calls written as text
/// become calls. One per attempt.
#[derive(Debug, Default)]
pub struct ReplyText {
    think: ThinkSplitter,
    calls: TextCalls,
}

impl ReplyText {
    pub fn new(offer: Arc<Offer>, kept: &str) -> Self {
        Self { think: ThinkSplitter::default(), calls: TextCalls::new(offer, kept) }
    }

    /// The server sent reasoning in a field of its own ([`ThinkSplitter::off`]).
    pub fn reasoned(&mut self) {
        self.think.off();
    }

    /// A call is being written in the text.
    pub fn writing_call(&self) -> bool {
        self.calls.writing()
    }

    pub fn push(&mut self, text: &str, out: &mut Vec<ProviderEvent>) {
        let mut split = Vec::new();
        self.think.push(text, &mut split);
        self.sort(split, out);
    }

    /// The reply is over, for this reason; `native`: the server sent calls of its own. The calls found in the text.
    pub fn finish(&mut self, reason: Option<&str>, native: bool, out: &mut Vec<ProviderEvent>) -> Vec<ToolCall> {
        let mut split = Vec::new();
        self.think.finish(&mut split);
        self.sort(split, out);
        let by_itself = matches!(reason, None | Some("stop" | "tool_calls" | "function_call"));
        self.calls.finish(by_itself && !native, out)
    }

    /// The stream broke off or failed: text held back is passed on, so it isn't lost.
    pub fn release(&mut self, out: &mut Vec<ProviderEvent>) {
        let mut split = Vec::new();
        self.think.finish(&mut split);
        self.sort(split, out);
        self.calls.release(out);
    }

    fn sort(&mut self, split: Vec<ProviderEvent>, out: &mut Vec<ProviderEvent>) {
        for event in split {
            match event {
                ProviderEvent::TextDelta(text) => self.calls.push(&text, out),
                other => out.push(other),
            }
        }
    }
}

#[cfg(test)]
#[path = "text_calls_tests.rs"]
mod tests;
