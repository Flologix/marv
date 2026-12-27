//! Repetition detection: catch a model stuck in a loop repeating text or tool calls. Ports
//! `src/repetition.ts` (Marv #42).
//!
//! - **Text:** the same sentence (trimmed, lowercased) [`TEXT_REPEATS`] (8)+ times in a row,
//!   across the last ~4 KB of the reply ([`TEXT_WINDOW`]), so a burst near the end is caught early
//!   and earlier text doesn't keep a busy reply from ever triggering. Sentences split on `. ! ?`
//!   followed by whitespace or the end, and on newlines. Only "sentence-like" units count (≥ 20
//!   characters, ≥ 2 words), so code fragments and list markers ("- milk") never trigger.
//! - **Repeated blocks, and reasoning** (marv-rs): the check above needs one sentence many times in a row, so `A B C
//!   A B C …` got through, and it never saw reasoning. The provider's guard (`marv_provider::degenerate`) does, but only
//!   for a piece of at most 64 bytes, so a model going over the same paragraph ran to the output limit (minutes, up to
//!   64k tokens). [`detect_block_repetition`] finds a cycle of 1 to [`MAX_BLOCK_UNITS`] sentences repeated back to back
//!   [`TEXT_REPEATS`]+ times at the end, word for word, covering at least [`TEXT_BLOCK_BYTES`] of a reply or
//!   [`REASONING_BLOCK_BYTES`] of reasoning: stricter there, because reasoning does repeat itself. A list of cases that
//!   share a prefix, or rows of a grid, never count.
//! - **Tool calls:** a period-1 (A,A,A) or period-2 (A,B,A,B,A) cycle across steps, from a short
//!   history ([`TOOL_HISTORY`] = 8 steps). A step with a write-like tool (`edit_file`,
//!   `write_file`, `bash`) resets it: a re-read after a change is legitimate. Only steps with the
//!   same number of calls compare. The agent loop folds each call's *last result* into its key,
//!   so the same call returning something new each time (the next item of a queue) is new work.
//! - Arguments are normalized with keys sorted **at every depth**: Marv once filtered nested
//!   objects with a key list, so `{"filter":{"id":1}}` and `{"filter":{"id":2}}` compared equal.
//! - **Failing commands** (marv-rs, #81): bash resets the tool-call history above, and a model retrying a command
//!   that can't succeed varies its tail (`&& du -sh`, `|| true`, `| tail -2`), so neither guard saw a `git clone`
//!   re-sent 11 times. [`FailureLoopState`] remembers each bash command by [`marv_core::command::command_key`] (plus
//!   its `network`/`sandbox: false` flags) with its failure's signature ([`failure_signature`]: its first error-like
//!   line). Once a command failed the same way [`FAILURE_REPEATS`] (2) times in a row with no call since that may
//!   have changed things (any tool but bash and the [`READ_ONLY_TOOLS`]), another try is a loop. Low on false positives: a different error, a success, or a file
//!   edit resets it (a model re-running tests after an edit is never caught), and other commands in between (probes
//!   like `echo test`) neither count nor reset.
//!
//! - **Escalation** (marv-rs, Terminal-Bench 0.15.0; Marv warns once, then ends the run): a detected loop goes
//!   [`LoopVerdict::Warn`], then [`LoopVerdict::FinalChance`] (one more turn to save the work), then
//!   [`LoopVerdict::Stop`] ([`ToolLoopState::escalate`]). Marv's `warned` was never reset, so one early warning made
//!   any later, unrelated loop end the run without a word; here [`TOOL_LOOP_PROGRESS`] distinct calls that ran and
//!   succeeded since the warning reset it ([`ToolLoopState::progressed`]). The hard stop stays: at most
//!   [`MAX_TOOL_LOOP_RESCUES`] final turns a run, and a loop right after one ends the run.
//! - **Read-only loops don't end a run early** (marv-rs, Terminal-Bench 2026-11-06 `schemelike-metacircular-eval`:
//!   a `read_file` re-sent without `offset` went warn, final turn, stop in three steps, 22 s into a 40-minute budget,
//!   nothing written). Repeating a call that only reads ([`READ_ONLY_TOOLS`]) costs a step and harms nothing, so such a
//!   loop is warned about up to [`MAX_READ_ONLY_LOOP_WARNINGS`] times in a row ([`ToolLoopState::escalate_read_only`])
//!   before the escalation above applies; a loop with any other call (side effects) escalates as before.
//! - **A truncated read repeated reads on** (marv-rs, same runs): [`ReadPages`] remembers, for each `read_file` call
//!   (by its normalized arguments) whose last result was a page with more after it, the offset that page names
//!   ([`next_page_offset`]: Marv's `Use offset=N to read more.`). The same call again, with nothing run in between
//!   that may have changed the file, is run with that offset ([`with_offset`], for the runner only: the call in the
//!   history stays as the model sent it) and its result says so ([`read_on_note`]). A call that may change things
//!   (any tool not in [`READ_ONLY_TOOLS`], bash unless its command only reads) and a compaction forget the pages.
//! - **The same results again, in any shape** (marv-rs): the cycle check above sees periods 1 and 2 with the same number
//!   of calls a step, so `a, b, c, a, b, c, …` and `[a, b], [c], [a, b], [c], …` ran on for good (there's no step limit
//!   since 0.20.0). [`RepeatState`] counts, for each call that only reads, how often it returned the *same result* since
//!   the last call that may have changed things. From the [`RESULT_REPEATS`]th (4th) time its result ends with
//!   [`same_result_note`]; a step whose calls are all repeats goes through [`ToolLoopState::escalate_read_only`]. It
//!   judges results, so the call is always run: one that returns something new is never held up. Only the last
//!   [`REPEAT_WINDOW`] calls count, so a file read again now and then over a long exploration isn't a loop. After the
//!   first such step, a step of repeats counts only if nothing new was returned since the last one
//!   ([`RepeatState::take_news`]): `git status` before each new file, or a `sleep 60` before each look at a log that
//!   grows, got five warnings and ended a run that was working.
//! - **Failing edits and repeated read-only commands** (marv-rs): the tools in [`WRITE_TOOLS`] reset the cycle check
//!   because a re-read after a change is legitimate, but the reset never asked whether anything changed. The same
//!   `edit_file` whose `old_string` isn't there, or the same `cat`, could be sent for good, and a failing edit between
//!   two failing test runs also reset #81's count. Now an edit that failed and changed nothing resets neither
//!   [`FailureLoopState`] nor [`RepeatState`], and [`RepeatState`] counts it: the same call failing the same way
//!   [`EDIT_FAILURE_REPEATS`] (3) times gets [`same_failure_note`]. It still runs (an edit refused as "not read yet"
//!   works after a read). A read-only command counts like a read, unless it waits ([`waits`]). The other way round, a
//!   command that failed after editing a file (`sed -i … && cargo clippy`) forgets the other commands' failures: a test
//!   that still failed after two fixes made that way was refused, "with nothing changed in between".
//! - **Waiting isn't looping** (marv-rs): a `wait` that times out, or `process` logs of a quiet build, returns the same
//!   text again because nothing happened yet, and the cycle check refused the 4th and ended the run on the 6th: a
//!   25-minute build awaited with the default 300 s waits. A step with a call that waits or looks at something that
//!   changes by itself ([`waits`]) is left out of the cycle check, always runs, and is judged by its result: from the
//!   [`POLL_HINT_AT`]th identical look the model is pointed to the wait tool, and only [`WAIT_REPEATS`] (20) identical
//!   results in a row are escalated, like a loop of reads. A command that fails until something is done (`gh pr checks`
//!   exits 8 while they're pending), tried again after a `sleep`, was refused on its 3rd try: with a wait between the
//!   tries [`FailureLoopState`] allows [`WAIT_REPEATS`] too.
//! - **Counts in the notes are real** (marv-rs): [`ToolLoopState::times`] counts one call's own repeats; the length of
//!   the history (which the note used) also counted the other steps in it.
//!
//! Port note: Marv measures lengths in UTF-16 units; here the text thresholds count `char`s.

use serde_json::Value;

/// Consecutive identical sentences that make a text loop.
pub const TEXT_REPEATS: usize = 8;
/// How much of the reply's end is checked, in characters.
pub const TEXT_WINDOW: usize = 4096;
/// A unit shorter than this is never "sentence-like".
pub const MIN_SENTENCE_CHARS: usize = 20;
/// The longest cycle [`detect_block_repetition`] looks for, in sentences.
pub const MAX_BLOCK_UNITS: usize = 6;
/// How much of a reply's text a repeated block must cover to be a loop, in bytes.
pub const TEXT_BLOCK_BYTES: usize = 1024;
/// The same for reasoning.
pub const REASONING_BLOCK_BYTES: usize = 4096;
/// How much of the latest reasoning is looked at, in bytes: eight times a 2 KB paragraph.
pub const REASONING_WINDOW: usize = 16 * 1024;
/// Steps of tool calls remembered.
pub const TOOL_HISTORY: usize = 8;
/// Tools whose use resets the tool-loop history.
pub const WRITE_TOOLS: [&str; 5] = ["edit_file", "write_file", "apply_patch", "notebook_edit", "bash"];

/// Splits text into sentence-like units: on `. ! ?` followed by whitespace or the end, and on newlines.
pub fn split_sentences(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        let next = chars.peek().map(|&(_, c)| c);
        let ends = ch == '\n' || (matches!(ch, '.' | '!' | '?') && next.is_none_or(char::is_whitespace));
        if ends {
            let end = i + ch.len_utf8();
            let unit = text[start..end].trim();
            if !unit.is_empty() {
                parts.push(unit.to_string());
            }
            start = end;
        }
    }
    let rest = text[start..].trim();
    if !rest.is_empty() {
        parts.push(rest.to_string());
    }
    if parts.is_empty() {
        // Marv's fallback (only reachable for whitespace-only text, which yields nothing either).
        return text.split('\n').filter(|s| !s.is_empty()).map(str::to_string).collect();
    }
    parts
}

/// Whether the reply text so far shows degenerate repetition (see the module notes).
pub fn detect_text_repetition(text: &str) -> bool {
    let len = text.chars().count();
    if len < MIN_SENTENCE_CHARS {
        return false;
    }
    let tail = if len > TEXT_WINDOW {
        let (at, _) = text.char_indices().nth(len - TEXT_WINDOW).expect("in range");
        &text[at..]
    } else {
        text
    };
    if detect_block_repetition(tail, TEXT_BLOCK_BYTES) {
        return true;
    }
    let units: Vec<String> = split_sentences(tail).into_iter().map(|u| u.trim().to_lowercase()).collect();
    if units.len() < TEXT_REPEATS {
        return false;
    }
    let mut consecutive = 1;
    for i in (0..units.len() - 1).rev() {
        if units[i] == units[i + 1] && is_sentence_like(&units[i]) {
            consecutive += 1;
            if consecutive >= TEXT_REPEATS {
                return true;
            }
        } else {
            consecutive = 1;
        }
    }
    false
}

/// Whether `tail` ends in the same block of 1 to [`MAX_BLOCK_UNITS`] sentences, [`TEXT_REPEATS`]+ times back to back
/// over at least `min_bytes` (see the module notes). Its last sentence may still be streaming, so it's left out.
pub fn detect_block_repetition(tail: &str, min_bytes: usize) -> bool {
    if tail.len() < min_bytes {
        return false;
    }
    let mut units: Vec<String> = split_sentences(tail).into_iter().map(|u| u.to_lowercase()).collect();
    units.pop();
    let n = units.len();
    (1..=MAX_BLOCK_UNITS.min(n / TEXT_REPEATS)).any(|period| {
        let same = (period..n).rev().take_while(|&i| units[i] == units[i - period]).count();
        let cycle = &units[n - period - same..];
        cycle.len() / period >= TEXT_REPEATS
            && cycle.iter().map(String::len).sum::<usize>() >= min_bytes
            && cycle[..period].iter().any(|unit| is_wordy(unit))
    })
}

/// A sentence rather than a row of a grid or a table: at least 20 characters and 3 different words with a letter.
fn is_wordy(unit: &str) -> bool {
    let words: std::collections::HashSet<&str> = unit.split_whitespace().filter(|w| w.chars().any(char::is_alphabetic)).collect();
    unit.chars().count() >= MIN_SENTENCE_CHARS && words.len() >= 3
}

/// At least 20 characters and at least 2 whitespace-separated words.
fn is_sentence_like(unit: &str) -> bool {
    unit.chars().count() >= MIN_SENTENCE_CHARS && unit.split_whitespace().count() >= 2
}

/// A normalized key for a tool call, compared across steps.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolCallKey {
    pub name: String,
    /// Arguments, parsed and re-printed with keys sorted at every depth; the raw text when not JSON.
    pub args: String,
}

/// Distinct calls that ran and succeeded since a loop warning that count as progress: the warning (and a final
/// turn) are forgotten, so a later, unrelated loop is warned about again rather than ending the run.
pub const TOOL_LOOP_PROGRESS: usize = 5;
/// Final turns a run may get after looping past a warning; past them the next loop past a warning ends the run.
pub const MAX_TOOL_LOOP_RESCUES: u32 = 2;

/// Warnings in a row a loop of read-only calls ([`READ_ONLY_TOOLS`]) gets before the final turn and the stop: such a
/// loop costs a step each time and changes nothing, so it only ends a run that is truly stuck.
pub const MAX_READ_ONLY_LOOP_WARNINGS: u32 = 5;

/// What to do about a detected loop ([`ToolLoopState::escalate`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopVerdict {
    /// The first time: the calls aren't run, the model is told what it keeps sending.
    Warn,
    /// Again after the warning: not run, and the model gets one final turn to save its work and answer.
    FinalChance,
    /// Again after the final turn (or past [`MAX_TOOL_LOOP_RESCUES`]): the run ends.
    Stop,
}

/// State kept across steps for tool-call loop detection.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolLoopState {
    /// Recent steps' calls (at most [`TOOL_HISTORY`]).
    pub history: Vec<Vec<ToolCallKey>>,
    /// Whether the model was already warned about a loop (since its last progress). Not set by the warnings about reads
    /// until they're used up: a failing command refused after one got "you were warned, this is your final turn".
    pub warned: bool,
    /// Whether the model was given its final turn after looping past the warning.
    pub final_chance: bool,
    /// Final turns given this run (never reset: the hard stop).
    pub rescues: u32,
    /// Distinct calls that ran and succeeded since the warning.
    pub progress: std::collections::HashSet<ToolCallKey>,
    /// Warnings given in a row to loops of read-only calls (since the last progress).
    pub read_only_warnings: u32,
    /// How often each call (its last result in the key) was sent since the history was last reset by a change.
    sent: std::collections::HashMap<ToolCallKey, u32>,
}

impl ToolLoopState {
    /// A loop was detected (by [`tool_loop_detected`] or the failing-command guard): what to do about it.
    pub fn escalate(&mut self) -> LoopVerdict {
        self.progress.clear();
        if !self.warned {
            self.warned = true;
            return LoopVerdict::Warn;
        }
        if !self.final_chance && self.rescues < MAX_TOOL_LOOP_RESCUES {
            self.final_chance = true;
            self.rescues += 1;
            return LoopVerdict::FinalChance;
        }
        LoopVerdict::Stop
    }

    /// A loop of read-only calls was detected: a warning, up to [`MAX_READ_ONLY_LOOP_WARNINGS`] times in a row, then
    /// [`Self::escalate`] (the final turn, then the stop).
    pub fn escalate_read_only(&mut self) -> LoopVerdict {
        if self.read_only_warnings < MAX_READ_ONLY_LOOP_WARNINGS && !self.final_chance {
            self.progress.clear();
            self.read_only_warnings += 1;
            return LoopVerdict::Warn;
        }
        self.warned = true;
        self.escalate()
    }

    /// How many times a call that is part of a loop was made: the times it was sent knowing its result, and the one
    /// that got that result first.
    pub fn times(&self, key: &ToolCallKey) -> usize {
        self.sent.get(key).map_or(1, |&n| n as usize + 1)
    }

    /// A call ran and succeeded. After a warning, [`TOOL_LOOP_PROGRESS`] distinct ones forget it (and the final turn).
    pub fn progressed(&mut self, key: ToolCallKey) {
        if !self.warned && self.read_only_warnings == 0 {
            return;
        }
        self.progress.insert(key);
        if self.progress.len() >= TOOL_LOOP_PROGRESS {
            self.warned = false;
            self.final_chance = false;
            self.read_only_warnings = 0;
            self.progress.clear();
        }
    }
}

/// Prints `value` as compact JSON with every object's keys sorted, at every depth (nothing dropped).
/// Done by hand so it doesn't depend on whether serde_json's `preserve_order` feature is on.
fn canonical(value: &Value, out: &mut String) {
    match value {
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                canonical(&map[key], out);
            }
            out.push('}');
        }
        leaf => out.push_str(&leaf.to_string()),
    }
}

pub fn make_tool_key(name: &str, arguments: &str) -> ToolCallKey {
    let args = match serde_json::from_str::<Value>(arguments) {
        Ok(value) => {
            let mut out = String::new();
            canonical(&value, &mut out);
            out
        }
        Err(_) => arguments.to_string(),
    };
    ToolCallKey { name: name.to_string(), args }
}

/// A period-1 or period-2 cycle at the end of `history`. The most recent steps decide: what came
/// before a loop started (its first call, which had no earlier result to repeat) doesn't hide it.
fn cycle_detected(history: &[Vec<ToolCallKey>]) -> bool {
    let n = history.len();
    // Period 1: the last 3 steps are the same.
    if n >= 3 && history[n - 1] == history[n - 2] && history[n - 2] == history[n - 3] {
        return true;
    }
    // Period 2: the last 5 steps go A,B,A,B,A (with A ≠ B).
    if n >= 5 && history[n - 1] != history[n - 2] {
        return (n - 5..n - 2).all(|i| history[i] == history[i + 2]);
    }
    false
}

impl ToolLoopState {
    /// The person said something: whatever was warned about before, they may have asked for it. The final turns given
    /// ([`Self::rescues`]) stay, so the hard stop holds.
    pub fn forgive(&mut self) {
        self.warned = false;
        self.final_chance = false;
        self.read_only_warnings = 0;
        self.progress.clear();
    }

    /// Forgets the steps so far: something changed, or time passed.
    pub fn forget_steps(&mut self) {
        self.history.clear();
        self.sent.clear();
    }
}

/// Adds a step's calls to the state. Returns true when a loop is detected.
pub fn tool_loop_detected(state: &mut ToolLoopState, calls: Vec<ToolCallKey>) -> bool {
    // A write tool resets the entire history: re-reading a file after editing it is legitimate.
    if calls.iter().any(|c| WRITE_TOOLS.contains(&c.name.as_str())) {
        state.sent.clear();
        state.history = vec![calls];
        return false;
    }
    for call in &calls {
        *state.sent.entry(call.clone()).or_default() += 1;
    }
    // Only steps with the same number of calls are comparable.
    if state.history.last().is_some_and(|prev| prev.len() != calls.len()) {
        state.history = vec![calls];
        return false;
    }
    state.history.push(calls);
    // Enough to spot periods 1 and 2, cheap.
    if state.history.len() > TOOL_HISTORY {
        state.history.remove(0);
    }
    cycle_detected(&state.history)
}

/// Failures of the same command, with the same signature, that make another try a loop.
pub const FAILURE_REPEATS: usize = 2;
/// Tools that only read: a call to one keeps the failures. Any other tool besides bash (`edit_file`, `write_file`, a
/// subagent that edits, `process` starting the server a test needed, an MCP tool) may have changed what the command
/// fails on, so a call to it forgets every failure (the next try may fare differently).
pub const READ_ONLY_TOOLS: [&str; 7] = ["read_file", "glob", "grep", "web_fetch", "web_search", "plan", "skill"];
/// A signature is cut to this many characters.
const SIGNATURE_CHARS: usize = 160;

/// How bash's network note (`marv_sandbox::notes::NETWORK_NOTE`, #23) starts; marv-agent doesn't depend on
/// marv-sandbox, so marv-session's tests hold the two together.
pub const NETWORK_NOTE_START: &str = "Marv: this command ran in the sandbox without network";

/// A line that says something failed, whatever the exit code (`git clone … || true` still printed it).
fn strong_error(lower: &str) -> bool {
    const STARTS: [&str; 5] = ["fatal:", "error:", "error[", "npm err!", "err!"];
    const CONTAINS: [&str; 13] = [
        "could not resolve",
        "temporary failure in name resolution",
        "name or service not known",
        "network is unreachable",
        "connection refused",
        "connection timed out",
        "failed to connect",
        "unable to access",
        "no route to host",
        "permission denied",
        "no such file or directory",
        "command not found",
        "no one to ask",
    ];
    STARTS.iter().any(|s| lower.starts_with(s)) || CONTAINS.iter().any(|c| lower.contains(c))
}

/// A line that may say what failed, counted only when the command did fail ("0 failed" in a passing run isn't one).
fn weak_error(lower: &str) -> bool {
    const WORDS: [&str; 8] = ["error", "failed", "failure", "cannot", "can't", "unable", "not found", "denied"];
    WORDS.iter().any(|w| lower.contains(w))
}

/// Lowercased, digits as `#`, whitespace collapsed: a line number or a duration doesn't make a new error.
fn normalize_line(line: &str) -> String {
    let mapped: String = line.chars().map(|c| if c.is_ascii_digit() { '#' } else { c.to_ascii_lowercase() }).collect();
    mapped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What a bash result's failure looks like, or `None` when it didn't fail. Marv's own `Marv:` lines are skipped. Its
/// first line that says something failed whatever the exit code (`fatal:`, `could not resolve host`, …); for a failed
/// one (an exit code other than 0, a timeout, or no ending at all: refused, declined), else its first line with an
/// error word, else its ending and last line. Each as `(normalized, shown)`.
pub fn failure_signature(result: &str) -> Option<(String, String)> {
    let lines: Vec<&str> = result.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("Marv:")).collect();
    let ending = lines.iter().rev().find(|l| l.starts_with("[exit code ") || l.starts_with("[timed out")).copied();
    // A command that exited 0 worked (`grep -i error app.log` prints errors and succeeds), unless bash's network note
    // says `|| true` hid a failure like the missing network's.
    if ending == Some("[exit code 0]") && !result.contains(NETWORK_NOTE_START) {
        return None;
    }
    let pick = |line: &str| {
        let shown: String = line.chars().take(SIGNATURE_CHARS).collect();
        Some((normalize_line(&shown), shown))
    };
    if let Some(line) = lines.iter().find(|l| strong_error(&l.to_lowercase())) {
        return pick(line);
    }
    if ending == Some("[exit code 0]") {
        return None;
    }
    if let Some(line) = lines.iter().find(|l| weak_error(&l.to_lowercase())) {
        return pick(line);
    }
    let last = lines.iter().rev().find(|l| Some(**l) != ending).copied().unwrap_or("");
    pick(&format!("{} {last}", ending.unwrap_or("")))
}

/// How a command that failed ended ("exit code 101", "timed out after 120s"), read from the end of a bash result or the
/// `test` tool's first line. `None`: it worked, or the result doesn't say.
pub fn failed_ending(name: &str, result: &str) -> Option<String> {
    let line = |l: &str| l.trim().strip_prefix('[')?.strip_suffix(']').map(str::to_string);
    let is_ending = |l: &String| l.starts_with("exit code ") || l.starts_with("timed out");
    let first = || result.lines().next()?.rsplit_once(" · ").map(|(_, ending)| ending.to_string());
    let ending = match name {
        "bash" | "test" => result.lines().rev().filter_map(line).find(is_ending),
        _ => None,
    };
    let ending = ending.or_else(|| if name == "test" { first().filter(is_ending) } else { None });
    ending.filter(|e| e != "exit code 0")
}

/// Whether a bash call's command only reads.
pub fn command_only_reads(arguments: &str) -> bool {
    command_of(arguments).is_some_and(|c| marv_core::command::is_read_only_command(&c))
}

/// Whether a command has a part that edits files in place, however it ended (`sed -i … && cargo clippy`, a patch, a
/// here-document's script). A guess from its words: a miss only means that its failure counts as no change.
fn edits_files(command: &str) -> bool {
    let words: Vec<&str> = command.split(|c: char| c.is_whitespace() || ";&|()".contains(c)).filter(|w| !w.is_empty()).collect();
    command.contains("<<")
        || words.contains(&"patch")
        || words.windows(2).any(|w| w[0] == "git" && matches!(w[1], "apply" | "checkout" | "restore" | "stash" | "revert"))
        || (words.iter().any(|w| matches!(*w, "sed" | "perl"))
            && words.iter().any(|w| w.starts_with("-i") || w.starts_with("-pi") || w.starts_with("--in-place")))
}

/// A bash call's command.
fn command_of(arguments: &str) -> Option<String> {
    serde_json::from_str::<Value>(arguments).ok()?.get("command")?.as_str().map(str::to_string)
}

/// The failing-command key of a call: bash only, by its command's key and the flags that change where it runs.
pub fn command_call_key(name: &str, arguments: &str) -> Option<String> {
    if name != "bash" {
        return None;
    }
    let args = serde_json::from_str::<Value>(arguments).ok()?;
    let command = args.get("command")?.as_str()?;
    let net = if args.get("network").and_then(Value::as_bool) == Some(true) { "net:" } else { "" };
    let host = if args.get("sandbox").and_then(Value::as_bool) == Some(false) { "host:" } else { "" };
    Some(format!("{net}{host}{}", marv_core::command::command_key(command)))
}

/// One command's failures in a row: (normalized signature, the line shown, how many times).
#[derive(Debug, Clone, PartialEq)]
struct Failures {
    signature: String,
    shown: String,
    count: usize,
    /// Those since something last waited.
    quick: usize,
}

/// Failing bash commands since the last call that may have changed things (see the module notes).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FailureLoopState {
    failures: std::collections::HashMap<String, Failures>,
}

impl FailureLoopState {
    /// Notes a call's result: a call that may change things (an edit, a subagent, `process`) forgets everything; a bash command's failure counts (the same signature as
    /// last time: one more; another: the first), its success forgets it.
    /// `unchanged`: the call failed before it changed anything ([`failed_unchanged`]).
    pub fn record(&mut self, name: &str, arguments: &str, result: &str, unchanged: bool) {
        if name != "bash" {
            if !READ_ONLY_TOOLS.contains(&name) && !unchanged {
                self.failures.clear();
            }
            return;
        }
        let Some(key) = command_call_key(name, arguments) else { return };
        // Only Marv's own words (the note of a call this guard didn't run): nothing ran, nothing to learn.
        if result.lines().map(str::trim).all(|l| l.is_empty() || l.starts_with("Marv:")) {
            return;
        }
        // Time passed: what failed may be ready now (`gh pr checks` until they're done, `curl` of a server that starts).
        if waits(name, arguments) {
            self.failures.values_mut().for_each(|f| f.quick = 0);
        }
        match failure_signature(result) {
            // A success that may have changed things (`npm install`) gives every command a fresh start; a probe
            // that only reads (`echo test`, `whoami`) changes nothing.
            None if !command_only_reads(arguments) => {
                self.failures.clear();
            }
            None => {
                self.failures.remove(&key);
            }
            Some((signature, shown)) => {
                let before = self.failures.get(&key).filter(|f| f.signature == signature);
                let (count, quick) = before.map_or((1, 1), |f| (f.count + 1, f.quick + 1));
                // It failed, but after editing a file: the others may fare differently now. Its own count stays.
                if command_of(arguments).is_some_and(|c| edits_files(&c)) {
                    self.failures.retain(|other, _| *other == key);
                }
                self.failures.insert(key, Failures { signature, shown, count, quick });
            }
        }
    }

    /// For a call that would be another try of a command that already failed the same way [`FAILURE_REPEATS`]
    /// times: how many times, and the line its failure showed. With a wait before each try it's a poll: a loop only
    /// after [`WAIT_REPEATS`].
    pub fn repeated(&self, name: &str, arguments: &str) -> Option<(usize, String)> {
        let key = command_call_key(name, arguments)?;
        self.failures
            .get(&key)
            .filter(|f| f.quick >= FAILURE_REPEATS || f.count >= WAIT_REPEATS)
            .map(|f| (f.count, f.shown.clone()))
    }
}

/// Whether every call of a step only reads ([`READ_ONLY_TOOLS`]): a loop of them is escalated more gently.
pub fn only_reads(names: &[&str]) -> bool {
    !names.is_empty() && names.iter().all(|name| READ_ONLY_TOOLS.contains(name))
}

/// A call that returned the same result this many times, with nothing changed in between, is repeating itself.
pub const RESULT_REPEATS: usize = 4;
/// Only repeats within this many calls count, so a cycle of up to 21 calls is seen and a file read again now and then
/// over a long exploration isn't one.
pub const REPEAT_WINDOW: u32 = 64;

/// What the result of a repeating call ends with.
pub fn same_result_note(times: usize) -> String {
    format!(
        "Marv: this is the {times}th time this exact call returned this same result, with nothing changed in between. Sending it again won't show anything new: use what it returned, or do something else."
    )
}

/// An edit that failed the same way this many times, with nothing changed in between, is repeating itself.
pub const EDIT_FAILURE_REPEATS: usize = 3;

/// What the result of an edit that keeps failing the same way ends with.
pub fn same_failure_note(times: usize) -> String {
    format!(
        "Marv: this exact call has now failed {times} times the same way, with nothing changed in between, so sending it again will fail too. Read the lines you mean to change again and correct the call, or change the file another way."
    )
}

/// Whether a call that failed changed nothing for certain: it was refused before it ran (`invalid`), or an edit failed
/// and names no file it changed (a patch can stop part-way). Of any other tool's failure that can't be told.
pub fn failed_unchanged(name: &str, invalid: bool, is_error: bool, changed: &[String]) -> bool {
    invalid || (is_error && changed.is_empty() && name != "bash" && WRITE_TOOLS.contains(&name))
}

/// The same result from this many waits, or looks at a process, in a row (with nothing changed in between) is a loop:
/// 100 minutes of `wait` at its default timeout, of something that never happens.
pub const WAIT_REPEATS: usize = 20;
/// From this many identical looks at a process, its result says to use the wait tool.
pub const POLL_HINT_AT: usize = 4;

/// What an unchanged look at a background process ends with.
pub fn poll_note(times: usize) -> String {
    format!(
        "Marv: nothing new in {times} looks. Don't poll: if you have the wait tool, call it with a process_output condition (the process's name and a pattern), and it returns as soon as that is printed."
    )
}

/// What the result of a wait that keeps ending the same way ends with.
pub fn wait_note(times: usize) -> String {
    format!(
        "Marv: {times} times in a row this returned the same thing. Check that what you're waiting for is still running and can still happen. If not, stop waiting and do something else, or tell the user what's in the way."
    )
}

/// Whether a call waits, or looks at something that changes by itself: what it returns may change with time alone.
/// The wait tool, herdr's `wait`, a background process's logs and list, a command that sleeps or waits.
pub fn waits(name: &str, arguments: &str) -> bool {
    let action = || Some(serde_json::from_str::<Value>(arguments).ok()?.get("action")?.as_str()?.to_string());
    match name {
        "wait" => true,
        "process" => matches!(action().as_deref(), Some("logs" | "list")),
        "herdr" => action().as_deref() == Some("wait"),
        "bash" => command_of(arguments).is_some_and(|c| {
            c.split(|ch: char| ch.is_whitespace() || ";&|()".contains(ch)).any(|word| word == "sleep" || word == "wait")
        }),
        _ => false,
    }
}

/// A call that returned what it had returned before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repeat {
    /// What its result ends with.
    pub note: String,
    /// It counts as a loop's call; otherwise the note is only a hint.
    pub looping: bool,
}

impl Repeat {
    fn at(times: usize, limit: usize, note: fn(usize) -> String) -> Option<Self> {
        (times >= limit).then(|| Self { note: note(times), looping: true })
    }
}

/// One call's results: what it returned last, and when (in calls) it returned that.
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    result: u64,
    at: Vec<u32>,
}

/// How often each call returned the same result since the last call that may have changed things (see the module notes).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RepeatState {
    calls: u32,
    /// A call returned something new since the last step that only repeated ([`Self::take_news`]).
    news: bool,
    /// There was such a step.
    repeated: bool,
    seen: std::collections::HashMap<ToolCallKey, Seen>,
}

impl RepeatState {
    /// Notes a call that ran and its result (the tool's own text). What to tell the model when it's repeating itself.
    /// `unchanged`: it failed before it changed anything ([`failed_unchanged`]).
    pub fn record(&mut self, name: &str, arguments: &str, output: &str, is_error: bool, unchanged: bool) -> Option<Repeat> {
        self.calls += 1;
        let reads = reads(name, arguments);
        // A command that waits and then does something (`sleep 5; npm test`) is that something.
        if waits(name, arguments) && (reads || name != "bash") {
            // However far apart: a wait is a step of its own. One that fails ("no process named x") isn't waiting.
            let times = self.count(name, arguments, output, u32::MAX);
            // Time passed for everything else: a log file read again after each wait isn't a loop of reads.
            if !is_error {
                for (key, seen) in &mut self.seen {
                    if !waits(&key.name, &key.args) {
                        seen.at.clear();
                    }
                }
            }
            return match name {
                _ if is_error => Repeat::at(times, RESULT_REPEATS, same_result_note),
                _ if times >= WAIT_REPEATS => Repeat::at(times, WAIT_REPEATS, wait_note),
                "process" if times >= POLL_HINT_AT => Some(Repeat { note: poll_note(times), looping: false }),
                _ => None,
            };
        }
        if unchanged {
            // Other tools' refusals are left to the cycle check, which these reset.
            if !WRITE_TOOLS.contains(&name) {
                return None;
            }
            let times = self.count(name, arguments, output, REPEAT_WINDOW);
            return Repeat::at(times, EDIT_FAILURE_REPEATS, if name == "bash" { same_result_note } else { same_failure_note });
        }
        if !reads {
            if may_have_changed(name, output) {
                self.seen.clear();
            }
            return None;
        }
        let times = self.count(name, arguments, output, REPEAT_WINDOW);
        Repeat::at(times, RESULT_REPEATS, same_result_note)
    }

    /// How many of the last `window` calls were this one and returned this.
    fn count(&mut self, name: &str, arguments: &str, output: &str, window: u32) -> usize {
        let result = crate::agent::result_hash(output);
        let now = self.calls;
        let key = make_tool_key(name, arguments);
        // The first look at something, or a result it didn't have before. Not of a wait, nor a list of processes: those
        // name the time they took.
        if self.seen.get(&key).is_none_or(|seen| seen.result != result) {
            self.news |= matches!(name, "read_file" | "glob" | "grep" | "web_fetch" | "web_search" | "bash")
                || (name == "process" && waits(name, arguments) && !arguments.contains("\"list\""));
            self.seen.insert(key.clone(), Seen { result, at: Vec::new() });
        }
        let seen = self.seen.get_mut(&key).expect("just inserted");
        seen.at.retain(|at| now - at < window);
        seen.at.push(now);
        seen.at.len()
    }

    /// For a step of repeats: whether a call returned something new since the last such step (the first one can't
    /// tell: false). A step of repeats with new results before it
    /// is a look between other work (`git status` before each file read, `sleep 60` before each look at a log that
    /// grows), not a loop.
    pub fn take_news(&mut self) -> bool {
        let news = std::mem::take(&mut self.news);
        std::mem::replace(&mut self.repeated, true) && news
    }

    /// The history no longer holds the results (a compaction), or something outside the calls changed.
    pub fn clear(&mut self) {
        self.seen.clear();
    }
}

/// Whether a call only reads: one of [`READ_ONLY_TOOLS`], or a command that does.
fn reads(name: &str, arguments: &str) -> bool {
    READ_ONLY_TOOLS.contains(&name) || (name == "bash" && command_only_reads(arguments))
}

/// Whether a call that ran and doesn't only read may have changed what a read returns. Not a command that failed, nor the `test` tool: calling those a change would hide a loop with one of them in it, and if
/// one did change something, the next read's result differs and its count starts over anyway.
fn may_have_changed(name: &str, output: &str) -> bool {
    match name {
        "bash" => failure_signature(output).is_none(),
        "test" => false,
        _ => true,
    }
}

/// How `read_file`'s page ends when the file goes on (Marv's `read-file.ts`, byte for byte: `(Showing lines 1-400 of
/// 586. Use offset=401 to read more.)`). marv-tools isn't a dependency, so marv-session's tests hold the two together.
pub const READ_MORE_START: &str = " Use offset=";
pub const READ_MORE_END: &str = " to read more.)";

/// The offset a `read_file` result says to pass to read on, when the page it showed isn't the end of the file. Only
/// when that's how the result ends, so a file whose own text says it is never mistaken for one.
pub fn next_page_offset(output: &str) -> Option<usize> {
    let rest = output.trim_end().strip_suffix(READ_MORE_END)?;
    let at = rest.rfind(READ_MORE_START)?;
    rest[at + READ_MORE_START.len()..].parse().ok().filter(|&n| n > 1)
}

/// `arguments` with `offset` set, for the runner only: the call in the history keeps the model's own bytes (prompt
/// cache). `None` when they aren't a JSON object.
pub fn with_offset(arguments: &str, offset: usize) -> Option<String> {
    let mut value = serde_json::from_str::<Value>(arguments).ok()?;
    value.as_object_mut()?.insert("offset".into(), Value::from(offset));
    Some(value.to_string())
}

/// What a repeated truncated read's result starts with: it got the next page instead of the same one again.
pub fn read_on_note(offset: usize) -> String {
    format!(
        "Marv: this exact call already returned the page before this one, so Marv read on from line {offset} (as if you had sent \"offset\": {offset}). To choose the lines yourself, pass offset.\n\n"
    )
}

/// The next page for each `read_file` call whose last result had more after it (see the module notes).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReadPages {
    next: std::collections::HashMap<ToolCallKey, usize>,
}

impl ReadPages {
    /// Notes a call that ran and its result (the tool's own text).
    pub fn record(&mut self, name: &str, arguments: &str, output: &str) {
        if name == "read_file" {
            let key = make_tool_key(name, arguments);
            match next_page_offset(output) {
                Some(offset) => {
                    self.next.insert(key, offset);
                }
                None => {
                    self.next.remove(&key);
                }
            }
            return;
        }
        if !reads(name, arguments) {
            self.next.clear();
        }
    }

    /// The offset to run this call with instead, when it repeats a read whose page had more after it.
    pub fn next(&self, name: &str, arguments: &str) -> Option<usize> {
        if name != "read_file" {
            return None;
        }
        self.next.get(&make_tool_key(name, arguments)).copied()
    }

    /// The history no longer holds the pages (a compaction): a repeated read is a real one again.
    pub fn clear(&mut self) {
        self.next.clear();
    }
}

/// The result of a call that wasn't run because its command keeps failing the same way.
pub fn failing_command_note(count: usize, shown: &str) -> String {
    format!(
        "Marv: not run. This command already failed {count} times in a row the same way (\"{shown}\"), with nothing changed in between, so another try would fail too (a different tail on the command doesn't change that). Use what it said: change the approach, do without it, or tell the user what's in the way."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ported from tests/repetition.test.ts.

    #[test]
    fn splits_on_period_followed_by_space() {
        assert_eq!(split_sentences("Hello world. How are you? I'm fine."), ["Hello world.", "How are you?", "I'm fine."]);
    }

    #[test]
    fn splits_on_newlines_too() {
        assert_eq!(split_sentences("Line one.\nLine two.\nLine three."), ["Line one.", "Line two.", "Line three."]);
    }

    #[test]
    fn a_run_on_without_punctuation_is_one_unit() {
        assert_eq!(
            split_sentences("Fix the test scripts now Fix the test scripts now"),
            ["Fix the test scripts now Fix the test scripts now"]
        );
    }

    #[test]
    fn empty_input_returns_empty() {
        assert!(split_sentences("").is_empty());
    }

    #[test]
    fn a_sentence_repeated_50_times_without_newlines_is_caught() {
        assert!(detect_text_repetition(&"Fix the test scripts now. ".repeat(50)));
    }

    #[test]
    fn a_block_of_sentences_repeated_is_caught_and_near_repeats_are_not() {
        let block = "Let me check the parser again. The trailing comma is handled in one place.\nSo the test must be wrong. ";
        assert!(detect_text_repetition(&block.repeat(12)));
        assert!(detect_text_repetition(&format!("{}Let me check the par", block.repeat(12))), "mid-sentence");
        assert!(!detect_text_repetition(&block.repeat(6)));
        // The same shape with something new each time is an enumeration.
        let cases: String =
            (0..60).map(|i| format!("Case {i}: the parser should handle it. The result is the same.\n")).collect();
        assert!(!detect_block_repetition(&cases, TEXT_BLOCK_BYTES));
        // A grid, a table's rules, blank rows.
        for row in [". . . . . # # . . . . . . . . .\n", "0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n", "| x | x | x | x | x | x |\n"]
        {
            assert!(!detect_block_repetition(&row.repeat(300), TEXT_BLOCK_BYTES), "{row}");
        }
        // A loop the reply got out of isn't one.
        let over = format!("{}Now the fix is clear. I will change the lexer. Then the tests.", block.repeat(12));
        assert!(!detect_block_repetition(&over, TEXT_BLOCK_BYTES));
    }

    #[test]
    fn a_normal_paragraph_with_two_repeated_sentences_is_not_caught() {
        let text = "I looked at the file and it needs work. Fix the test scripts now. Fix the test scripts now. The rest of the function looks okay.";
        assert!(!detect_text_repetition(text));
    }

    #[test]
    fn a_sentence_repeated_7_times_is_not_caught() {
        assert!(!detect_text_repetition(&["Fix the test scripts now."; 7].join(". ")));
    }

    #[test]
    fn different_sentences_are_not_caught() {
        let text = "First step: install dependencies. Second step: configure the module. Third step: run the tests. Fourth step: verify the output.";
        assert!(!detect_text_repetition(text));
    }

    #[test]
    fn short_units_are_ignored() {
        assert!(!detect_text_repetition(&["- milk"; 10].join("\n")));
    }

    #[test]
    fn blank_lines_do_not_trigger() {
        let text = format!("Some text{}", "\n".repeat(10));
        assert!(!detect_text_repetition(&text));
    }

    #[test]
    fn code_with_different_lines_is_not_caught() {
        let text = (1..=9).map(|i| format!("const v{i} = {i};")).collect::<Vec<_>>().join("\n");
        assert!(!detect_text_repetition(&text));
    }

    #[test]
    fn fewer_than_8_units_does_not_trigger() {
        assert!(!detect_text_repetition("One line."));
        assert!(!detect_text_repetition(""));
    }

    #[test]
    fn a_sentence_repeated_8_times_with_newlines_is_caught() {
        assert!(detect_text_repetition(&["Fix the test scripts now."; 8].join("\n")));
    }

    #[test]
    fn a_burst_at_the_end_of_a_long_reply_is_caught() {
        let text = format!(
            "{}{}",
            "Varied words go here and there. ".chars().cycle().take(10_000).collect::<String>().replace('.', ","),
            "Fix the test scripts now. ".repeat(10)
        );
        assert!(detect_text_repetition(&text));
    }

    #[test]
    fn a_loop_escalates_warn_final_chance_stop() {
        let mut state = ToolLoopState::default();
        assert_eq!(state.escalate(), LoopVerdict::Warn);
        assert_eq!(state.escalate(), LoopVerdict::FinalChance);
        assert_eq!(state.escalate(), LoopVerdict::Stop);
    }

    #[test]
    fn progress_forgets_the_warning_but_final_turns_are_capped() {
        let mut state = ToolLoopState::default();
        let progress = |state: &mut ToolLoopState, n: usize| {
            for i in 0..n {
                state.progressed(make_tool_key("read_file", &format!(r#"{{"path":"f{i}"}}"#)));
            }
        };
        assert_eq!(state.escalate(), LoopVerdict::Warn);
        // The same call over and over is not progress.
        for _ in 0..10 {
            state.progressed(make_tool_key("read_file", r#"{"path":"a"}"#));
        }
        assert!(state.warned);
        // It counts once: with TOOL_LOOP_PROGRESS - 2 other calls, still short.
        progress(&mut state, TOOL_LOOP_PROGRESS - 2);
        assert!(state.warned);
        progress(&mut state, TOOL_LOOP_PROGRESS);
        assert!(!state.warned);
        assert_eq!(state.escalate(), LoopVerdict::Warn);
        assert_eq!(state.escalate(), LoopVerdict::FinalChance);
        progress(&mut state, TOOL_LOOP_PROGRESS);
        assert_eq!(state.escalate(), LoopVerdict::Warn);
        assert_eq!(state.escalate(), LoopVerdict::FinalChance);
        progress(&mut state, TOOL_LOOP_PROGRESS);
        // Past MAX_TOOL_LOOP_RESCUES final turns, a loop past the warning ends the run.
        assert_eq!(state.escalate(), LoopVerdict::Warn);
        assert_eq!(state.escalate(), LoopVerdict::Stop);
        assert_eq!(state.rescues, MAX_TOOL_LOOP_RESCUES);
    }

    #[test]
    fn parsed_json_arguments_are_normalized() {
        assert_eq!(
            make_tool_key("read_file", r#"{"path": "a.ts"}"#),
            ToolCallKey { name: "read_file".into(), args: r#"{"path":"a.ts"}"#.into() }
        );
    }

    #[test]
    fn unparseable_json_is_kept_as_is() {
        assert_eq!(make_tool_key("bash", "not json").args, "not json");
    }

    #[test]
    fn differently_ordered_keys_are_normalized() {
        assert_eq!(
            make_tool_key("read_file", r#"{"path": "a.ts", "offset": 1}"#),
            make_tool_key("read_file", r#"{"offset": 1, "path": "a.ts"}"#)
        );
    }

    #[test]
    fn nested_fields_count_and_key_order_at_any_depth_does_not() {
        let key = |args: &str| make_tool_key("q", args).args;
        assert_ne!(key(r#"{"filter":{"id":1}}"#), key(r#"{"filter":{"id":2}}"#));
        assert_eq!(
            key(r#"{"a":1,"filter":{"x":1,"y":[{"b":2,"a":1}]}}"#),
            key(r#"{"filter":{"y":[{"a":1,"b":2}],"x":1},"a":1}"#)
        );
    }

    fn read(args: &str) -> ToolCallKey {
        ToolCallKey { name: "read_file".into(), args: args.into() }
    }

    #[test]
    fn a_single_step_is_nothing() {
        let mut state = ToolLoopState::default();
        assert!(!tool_loop_detected(&mut state, vec![read("a")]));
        assert_eq!(state.history, vec![vec![read("a")]]);
    }

    #[test]
    fn period_1_is_detected() {
        let mut state = ToolLoopState::default();
        tool_loop_detected(&mut state, vec![read("a")]);
        tool_loop_detected(&mut state, vec![read("a")]);
        assert!(tool_loop_detected(&mut state, vec![read("a")]));
    }

    #[test]
    fn period_2_is_detected() {
        let mut state = ToolLoopState::default();
        for args in ["95", "98", "95", "98"] {
            assert!(!tool_loop_detected(&mut state, vec![read(args)]));
        }
        assert!(tool_loop_detected(&mut state, vec![read("95")]));
    }

    #[test]
    fn period_3_does_not_trigger() {
        let mut state = ToolLoopState::default();
        for i in 0..6 {
            tool_loop_detected(&mut state, vec![read(["a", "b", "c"][i % 3])]);
        }
        assert!(state.history.len() <= TOOL_HISTORY);
        assert!(!tool_loop_detected(&mut state, vec![read("a")]));
    }

    #[test]
    fn a_write_tool_resets_the_history() {
        let mut state = ToolLoopState::default();
        tool_loop_detected(&mut state, vec![read("a")]);
        tool_loop_detected(&mut state, vec![read("a")]);
        tool_loop_detected(&mut state, vec![ToolCallKey { name: "write_file".into(), args: "{}".into() }]);
        assert_eq!(state.history.len(), 1);
        tool_loop_detected(&mut state, vec![read("a")]);
        assert_eq!(state.history.len(), 2);
        assert_eq!(state.history[0][0].name, "write_file");
    }

    #[test]
    fn a_step_with_a_different_number_of_calls_resets() {
        let mut state = ToolLoopState::default();
        tool_loop_detected(&mut state, vec![read("a")]);
        tool_loop_detected(&mut state, vec![read("a")]);
        tool_loop_detected(&mut state, vec![read("a"), read("b")]);
        assert_eq!(state.history.len(), 1);
    }

    // Issue #81: failing commands whose tail differs.

    fn bash(command: &str) -> String {
        serde_json::json!({ "command": command }).to_string()
    }
    const OFFLINE: &str = "Cloning into 'marv'...\nfatal: unable to access 'https://github.com/Flologix/marv/': Could not resolve host: github.com\n\n[exit code 128]";

    #[test]
    fn the_signature_is_the_first_line_that_says_what_failed() {
        let (normalized, shown) = failure_signature(OFFLINE).unwrap();
        assert!(shown.starts_with("fatal: unable to access"));
        assert_eq!(normalized, shown.to_lowercase());
        // Exit 0 isn't a failure, unless bash's network note says `|| true` hid one.
        let hidden = OFFLINE.replace("[exit code 128]", "[exit code 0]");
        assert!(failure_signature(&hidden).is_none());
        let noted = OFFLINE.replace("[exit code 128]", &format!("{NETWORK_NOTE_START}.\n\n[exit code 0]"));
        assert_eq!(failure_signature(&noted).unwrap().1, shown);
        // Line numbers and durations don't make it new.
        assert_eq!(
            failure_signature("error: x.rs:12 broke\n\n[exit code 1]").unwrap().0,
            failure_signature("error: x.rs:13 broke\n\n[exit code 1]").unwrap().0
        );
        // Marv's notes aren't the command's output.
        assert!(failure_signature("ok\n\n[exit code 0]\n\nMarv: this command failed before").is_none());
    }

    #[test]
    fn a_passing_run_has_no_signature_even_with_error_words_in_it() {
        assert!(failure_signature("test result: ok. 12 passed; 0 failed\n\n[exit code 0]").is_none());
        assert!(failure_signature("(no output)\n\n[exit code 0]").is_none());
        // A failed one without error words is its ending and last line; one without an ending (refused) its line.
        assert_eq!(failure_signature("(no output)\n\n[exit code 1]").unwrap().1, "[exit code 1] (no output)");
        assert!(failure_signature("bash needs the user's approval, and there's no one to ask.").is_some());
    }

    #[test]
    fn the_same_failure_twice_makes_the_next_try_a_loop_whatever_its_tail() {
        let mut state = FailureLoopState::default();
        state.record("bash", &bash("git clone https://github.com/Flologix/marv 2>&1 | tail -2"), OFFLINE, false);
        assert!(state.repeated("bash", &bash("git clone https://github.com/Flologix/marv")).is_none());
        // A probe in between neither counts nor resets.
        state.record("bash", &bash("echo test"), "test\n\n[exit code 0]", false);
        state.record("bash", &bash("git clone https://github.com/Flologix/marv && du -sh marv"), OFFLINE, false);
        let (count, shown) = state.repeated("bash", &bash("git clone https://github.com/Flologix/marv || true")).unwrap();
        assert_eq!(count, 2);
        assert!(shown.contains("Could not resolve host"));
        assert!(failing_command_note(count, &shown).starts_with("Marv: not run. This command already failed 2 times"));
        // With network it's another command; so is another clone.
        assert!(
            state.repeated("bash", r#"{"command": "git clone https://github.com/Flologix/marv", "network": true}"#).is_none()
        );
        assert!(state.repeated("bash", &bash("git clone https://github.com/Flologix/other")).is_none());
        assert!(state.repeated("read_file", r#"{"path": "a"}"#).is_none());
    }

    #[test]
    fn an_edit_a_success_or_another_error_resets_it() {
        let test = bash("cargo test");
        let failing = "error[E0308]: mismatched types\n\n[exit code 101]";
        let twice = || {
            let mut state = FailureLoopState::default();
            state.record("bash", &test, failing, false);
            state.record("bash", &test, failing, false);
            assert!(state.repeated("bash", &test).is_some());
            state
        };
        // Re-running the tests after an edit is never a loop.
        let mut edited = twice();
        edited.record("edit_file", r#"{"path": "src/a.rs"}"#, "Edited src/a.rs", false);
        assert!(edited.repeated("bash", &test).is_none());
        let mut passed = twice();
        passed.record("bash", &test, "test result: ok\n\n[exit code 0]", false);
        assert!(passed.repeated("bash", &test).is_none());
        let mut other = twice();
        other.record("bash", &test, "error[E0425]: cannot find value\n\n[exit code 101]", false);
        assert!(other.repeated("bash", &test).is_none());
        other.record("bash", &test, "error[E0425]: cannot find value\n\n[exit code 101]", false);
        assert!(other.repeated("bash", &test).is_some());
    }

    // Greptile on #111: the guard must never block useful work.

    #[test]
    fn a_successful_read_of_error_text_never_counts() {
        let mut state = FailureLoopState::default();
        let grep = bash("grep -i error app.log");
        for _ in 0..4 {
            state.record("bash", &grep, "error: disk full at 10:42\nerror: retrying\n\n[exit code 0]", false);
        }
        assert!(state.repeated("bash", &grep).is_none());
        assert!(failure_signature("fatal: something\n\n[exit code 0]").is_none());
    }

    #[test]
    fn a_clone_hidden_by_or_true_still_counts_when_it_carries_the_network_note() {
        let hidden = format!(
            "fatal: unable to access 'https://github.com/x/y/': Could not resolve host: github.com\n\n{NETWORK_NOTE_START}, and its failure looks like it may come from that.\n\n[exit code 0]"
        );
        let mut state = FailureLoopState::default();
        let clone = bash("git clone https://github.com/x/y || true");
        state.record("bash", &clone, &hidden, false);
        state.record("bash", &clone, &hidden, false);
        assert!(state.repeated("bash", &bash("git clone https://github.com/x/y")).is_some());
    }

    #[test]
    fn a_successful_command_that_may_change_things_resets_every_count_a_probe_doesnt() {
        let test = bash("npm test");
        let failing = "error: 3 tests failed\n\n[exit code 1]";
        let twice = || {
            let mut state = FailureLoopState::default();
            state.record("bash", &test, failing, false);
            state.record("bash", &test, failing, false);
            state
        };
        let mut probed = twice();
        probed.record("bash", &bash("echo test"), "test\n\n[exit code 0]", false);
        probed.record("bash", &bash("whoami"), "me\n\n[exit code 0]", false);
        assert!(probed.repeated("bash", &test).is_some());
        let mut installed = twice();
        installed.record("bash", &bash("npm install"), "added 3 packages\n\n[exit code 0]", false);
        assert!(installed.repeated("bash", &test).is_none());
        // So does any tool that may change things, like a subagent that fixed the code or a server started for the
        // tests; a read doesn't.
        for tool in ["agent", "process", "mcp_call"] {
            let mut other = twice();
            other.record(tool, r#"{"prompt": "fix the tests"}"#, "Done: fixed src/a.rs", false);
            assert!(other.repeated("bash", &test).is_none(), "{tool}");
        }
        let mut read = twice();
        read.record("read_file", r#"{"path": "src/a.rs"}"#, "fn a() {}", false);
        read.record("grep", r#"{"pattern": "a"}"#, "src/a.rs:1: fn a() {}", false);
        assert!(read.repeated("bash", &test).is_some());
        // A failed install changed nothing that counts.
        let mut failed = twice();
        failed.record("bash", &bash("npm install"), "npm ERR! network\n\n[exit code 1]", false);
        assert!(failed.repeated("bash", &test).is_some());
    }

    fn looping(note: String) -> Option<Repeat> {
        Some(Repeat { note, looping: true })
    }

    #[test]
    fn the_same_result_a_fourth_time_is_a_repeat_whatever_ran_between_unless_something_changed() {
        let mut state = RepeatState::default();
        let (a, b) = (r#"{"path": "a"}"#, r#"{"path": "b"}"#);
        for _ in 0..3 {
            assert_eq!(state.record("read_file", a, "A", false, false), None);
            assert_eq!(state.record("read_file", b, "B", false, false), None);
            // Neither a command that only reads nor one that failed hides it.
            assert_eq!(state.record("bash", &bash("ls"), "a b\n\n[exit code 0]", false, false), None);
            assert_eq!(state.record("bash", &bash("make"), "error: x\n\n[exit code 2]", false, false), None);
        }
        assert_eq!(state.record("read_file", a, "A", false, false), looping(same_result_note(4)));
        // Another result starts over; so does a change.
        assert_eq!(state.record("read_file", a, "A2", false, false), None);
        assert_eq!(state.record("edit_file", a, "Edited a", false, false), None);
        assert_eq!(state.record("read_file", b, "B", false, false), None);
    }

    #[test]
    fn an_edit_failing_the_same_way_a_third_time_is_a_repeat_and_resets_nothing() {
        let mut state = RepeatState::default();
        let edit = r#"{"path": "a", "old_string": "x", "new_string": "y"}"#;
        assert_eq!(state.record("edit_file", edit, "old_string was not found", true, true), None);
        assert_eq!(state.record("edit_file", edit, "old_string was not found", true, true), None);
        assert_eq!(state.record("edit_file", edit, "old_string was not found", true, true), looping(same_failure_note(3)));
        // Another error is news, and a change (here a patch that stopped part-way) starts over.
        assert_eq!(state.record("edit_file", edit, "a wasn't read yet", true, true), None);
        assert_eq!(state.record("edit_file", edit, "a wasn't read yet", true, true), None);
        assert!(!failed_unchanged("apply_patch", false, true, &["b".into()]));
        assert_eq!(state.record("apply_patch", "{}", "The patch stopped part-way.", false, false), None);
        assert_eq!(state.record("edit_file", edit, "a wasn't read yet", true, true), None);
        // A failed subagent may have changed something; a refused call never ran.
        assert!(!failed_unchanged("agent", false, true, &[]) && !failed_unchanged("bash", false, true, &[]));
        assert!(failed_unchanged("agent", true, true, &[]) && failed_unchanged("write_file", false, true, &[]));
    }

    #[test]
    fn a_failing_edit_between_failing_test_runs_doesnt_reset_their_count() {
        let mut state = FailureLoopState::default();
        let failing = "error[E0308]: mismatched types\n\n[exit code 101]";
        for _ in 0..2 {
            state.record("bash", &bash("cargo test"), failing, false);
            state.record("edit_file", r#"{"path": "a"}"#, "old_string was not found", true);
        }
        assert!(state.repeated("bash", &bash("cargo test")).is_some());
    }

    #[test]
    fn a_read_only_command_repeats_like_a_read_unless_it_waits() {
        let mut state = RepeatState::default();
        let mut times = |command: &str| {
            state.clear();
            (0..4).filter_map(|_| state.record("bash", &bash(command), "same\n\n[exit code 0]", false, false)).count()
        };
        assert_eq!(times("cat src/a.rs"), 1);
        assert_eq!(times("sed -n '1,80p' src/a.rs"), 1);
        assert_eq!(times("sleep 30; tail -3 build.log"), 0);
        assert_eq!(times("cargo test"), 0);
    }

    #[test]
    fn a_file_read_again_now_and_then_over_a_long_exploration_is_not_a_repeat() {
        let mut state = RepeatState::default();
        for i in 0..200 {
            assert_eq!(state.record("read_file", &format!(r#"{{"path": "f{i}"}}"#), "text", false, false), None);
            if i % 25 == 0 {
                assert_eq!(state.record("read_file", r#"{"path": "README.md"}"#, "readme", false, false), None);
            }
        }
    }

    #[test]
    fn a_wait_or_a_look_at_a_process_is_no_loop_until_twenty_in_a_row() {
        let mut state = RepeatState::default();
        let (wait, logs) = (r#"{"conditions": [{"type": "port", "port": 80}]}"#, r#"{"action": "logs", "name": "web"}"#);
        for n in 1..=WAIT_REPEATS {
            let waited = state.record("wait", wait, "Timed out after 300 s", false, false);
            let looked = state.record("process", logs, "Logs of web (running)", false, false);
            if n < WAIT_REPEATS {
                assert_eq!(waited, None);
                assert_eq!(looked, (n >= POLL_HINT_AT).then(|| Repeat { note: poll_note(n), looping: false }));
            } else {
                assert_eq!((waited, looked), (looping(wait_note(n)), looping(wait_note(n))));
            }
        }
        // A new line in the log starts over; a call that fails isn't waiting for anything.
        assert_eq!(state.record("process", logs, "Logs of web (running)\nready", false, false), None);
        for _ in 0..3 {
            assert_eq!(state.record("process", logs, "No process named web", true, false), None);
        }
        assert!(state.record("process", logs, "No process named web", true, false).is_some_and(|r| r.looping));
    }

    #[test]
    fn what_waits() {
        for (name, args) in [
            ("wait", "{}".to_string()),
            ("process", r#"{"action": "logs", "name": "x"}"#.into()),
            ("herdr", r#"{"action": "wait", "pane": "w1:p5"}"#.into()),
            ("bash", bash("sleep 30 && tail build.log")),
        ] {
            assert!(waits(name, &args), "{name} {args}");
        }
        for (name, args) in [
            ("process", r#"{"action": "start", "command": "npm run dev"}"#.to_string()),
            ("herdr", r#"{"action": "list"}"#.into()),
            ("bash", bash("cat sleeper.rs")),
            ("read_file", r#"{"path": "wait"}"#.into()),
        ] {
            assert!(!waits(name, &args), "{name} {args}");
        }
    }

    // marv-rs: read-only loops and repeated truncated reads (TB 2026-11-06 schemelike-metacircular-eval).

    #[test]
    fn a_read_only_loop_is_warned_about_five_times_before_the_final_turn_and_the_stop() {
        let mut state = ToolLoopState::default();
        for _ in 0..MAX_READ_ONLY_LOOP_WARNINGS {
            assert_eq!(state.escalate_read_only(), LoopVerdict::Warn);
        }
        assert_eq!(state.escalate_read_only(), LoopVerdict::FinalChance);
        assert_eq!(state.escalate_read_only(), LoopVerdict::Stop);
        // A loop with side effects escalates as before.
        let mut state = ToolLoopState::default();
        assert_eq!(state.escalate(), LoopVerdict::Warn);
        assert_eq!(state.escalate(), LoopVerdict::FinalChance);
        assert_eq!(state.escalate(), LoopVerdict::Stop);
    }

    #[test]
    fn a_persons_word_takes_the_warnings_back_but_not_the_final_turns() {
        let mut state = ToolLoopState::default();
        for _ in 0..MAX_TOOL_LOOP_RESCUES {
            assert_eq!([state.escalate(), state.escalate()], [LoopVerdict::Warn, LoopVerdict::FinalChance]);
            state.forgive();
        }
        assert_eq!([state.escalate(), state.escalate()], [LoopVerdict::Warn, LoopVerdict::Stop]);
    }

    #[test]
    fn progress_forgets_the_read_only_warnings() {
        let mut state = ToolLoopState::default();
        for _ in 0..MAX_READ_ONLY_LOOP_WARNINGS {
            state.escalate_read_only();
        }
        for i in 0..TOOL_LOOP_PROGRESS {
            state.progressed(make_tool_key("read_file", &format!(r#"{{"path":"f{i}"}}"#)));
        }
        assert_eq!(state.read_only_warnings, 0);
        assert_eq!(state.escalate_read_only(), LoopVerdict::Warn);
    }

    #[test]
    fn only_reads_is_every_call_read_only() {
        assert!(only_reads(&["read_file", "grep", "glob"]));
        assert!(!only_reads(&["read_file", "bash"]));
        assert!(!only_reads(&["process"]));
        assert!(!only_reads(&[]));
    }

    const PAGE_1: &str = "    1→#!/usr/bin/env python3\n  400→x\n\n(Showing lines 1-400 of 586. Use offset=401 to read more.)";
    const PAGE_2: &str = "  401→y\n  586→z\n\n(Showing lines 401-586 of 586.)";

    #[test]
    fn the_next_page_offset_is_read_from_the_end_of_a_result_only() {
        assert_eq!(next_page_offset(PAGE_1), Some(401));
        assert_eq!(next_page_offset(&format!("{PAGE_1}\n")), Some(401));
        assert_eq!(next_page_offset(PAGE_2), None);
        // A file whose text says it, not at the end of the result.
        assert_eq!(next_page_offset(&format!("    1→Use offset=9 to read more.)\n{PAGE_2}")), None);
        assert_eq!(next_page_offset("(Showing lines 1-1 of 9. Use offset=x to read more.)"), None);
    }

    #[test]
    fn with_offset_sets_the_field_and_keeps_the_rest() {
        let args = with_offset(r#"{"path": "interp.py", "limit": 50}"#, 401).unwrap();
        let value: Value = serde_json::from_str(&args).unwrap();
        assert_eq!(value, serde_json::json!({"path": "interp.py", "limit": 50, "offset": 401}));
        assert_eq!(with_offset("not json", 3), None);
        assert!(read_on_note(401).contains(r#""offset": 401"#));
    }

    #[test]
    fn a_repeated_truncated_read_reads_on_until_the_file_may_have_changed() {
        let mut pages = ReadPages::default();
        let call = r#"{"path": "interp.py"}"#;
        assert_eq!(pages.next("read_file", call), None);
        pages.record("read_file", call, PAGE_1);
        // The same call, its keys in another order or spaced differently, is the same read.
        assert_eq!(pages.next("read_file", r#"{"path":"interp.py"}"#), Some(401));
        assert_eq!(pages.next("read_file", r#"{"path": "other.py"}"#), None);
        // Reads and read-only commands keep it; the last page forgets it.
        pages.record("grep", r#"{"pattern": "x"}"#, "1 match");
        pages.record("bash", r#"{"command": "ls -la"}"#, "[exit code 0]");
        assert_eq!(pages.next("read_file", call), Some(401));
        pages.record("read_file", call, &format!("{}{PAGE_2}", read_on_note(401)));
        assert_eq!(pages.next("read_file", call), None);
        // A command that may change the file forgets every page.
        pages.record("read_file", call, PAGE_1);
        pages.record("bash", r#"{"command": "sed -i s/a/b/ interp.py"}"#, "[exit code 0]");
        assert_eq!(pages.next("read_file", call), None);
        pages.record("read_file", call, PAGE_1);
        pages.record("edit_file", r#"{"path": "interp.py"}"#, "ok");
        assert_eq!(pages.next("read_file", call), None);
        pages.record("read_file", call, PAGE_1);
        pages.clear();
        assert_eq!(pages.next("read_file", call), None);
    }
}
