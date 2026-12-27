//! The agent loop: the heart of a coding agent. Ports `src/agent.ts`.
//!
//! ```text
//! send the conversation (+ tool definitions) → the model replies
//!   ├─ it asked for tools?  run them, append the results, go again
//!   └─ plain answer?        done
//! ```
//!
//! The model decides which tools to use; the loop only runs what it asks for and reports back. It
//! knows nothing about the UI or the vendor: [`run_agent`] yields [`LoopEvent`]s, and the history
//! (the conversation the model sees) is **appended to in place, never rewritten**, so every
//! request starts with the previous one and the provider's prompt cache keeps hitting.
//!
//! Behaviour (Marv `CLAUDE.md`, "Agent loop", and `tests/agent.test.ts`):
//! - **Every tool call gets a result**, even after ctrl+c, a "no", or a consumer that stops
//!   mid-tools (Marv: a `finally`; here: [`LoopState`]'s `Drop` answers the calls left without a
//!   result with [`not_run::ABORTED`], in order). Otherwise the API rejects every later request.
//! - **Tool-call ids are unique across the conversation** ([`make_ids_unique`]): an empty id or one
//!   already used (a duplicate in the reply, Ollama's `call_0` every step, a resumed session's)
//!   gets a `_<n>` suffix, before the history (or anyone else) sees the call. Then `rewrite_call`
//!   (the session turns a direct call to a deferred MCP tool into `mcp_call`, #14).
//! - **Step limit**: every `max_steps` steps (default [`DEFAULT_MAX_STEPS`]; 0 = never), after that
//!   step's tool results are in, `on_limit` is asked: Continue goes on for another `max_steps`;
//!   Stop ends with "as you asked"; Unavailable (no one to answer, `marv -p --approve`) and no
//!   `on_limit` at all (subagents at their own 50) are a hard stop: `Error` + `Done(MaxSteps)`.
//!   With `on_limit`, a `StepLimit` event says what happened. Cancel while asking → `Aborted`.
//! - **Text loops** ([`crate::repetition`]): checked every [`TEXT_CHECK_EVERY`] characters while
//!   streaming and once at the end. The reply is dropped entirely (none of it, nor its calls,
//!   enters the history) and the model is told ([`TEXT_LOOP_NOTE`]); a second in a row ends the
//!   run `Loop`. A step that answered resets the count. marv-rs: reasoning that goes round in circles is stopped the
//!   same way ([`REASONING_LOOP_NOTE`]) and asked again with less effort, up to [`MAX_REASONING_LOOPS`] times in a row.
//! - **Tool loops**: a period-1/2 cycle of identical calls *with identical results*: the first
//!   time every call is answered with [`tool_loop_note`] instead of running; the second time the
//!   calls are answered and the run ends `Loop`. marv-rs (#81): a bash command that already failed the same way
//!   twice since the last change, whatever its tail, isn't run again ([`crate::repetition::FailureLoopState`]),
//!   checked as each call is about to run, so an edit earlier in the same reply counts: the note the first time,
//!   the run ends `Loop` (the step's remaining calls not run) the next. **marv-rs changes this** (below).
//!   marv-rs: what that cycle check can't see (longer or uneven loops, the same failing edit, the same `cat`) is judged
//!   by the calls' results ([`crate::repetition::RepeatState`]), and calls that wait are never in it
//!   ([`crate::repetition::waits`]). The person's words, a background report and a compaction give every guard a fresh
//!   start (`LoopState::fresh_start`).
//! - **Repeated invalid calls** (marv-rs, #267): a call that failed validation (`ToolRun::invalid`: its arguments
//!   aren't JSON or the tool's parse refused them, so it never ran) is remembered by tool and normalized arguments.
//!   An identical call refused for the same reason is answered with [`refused_call_note`] from its 2nd try, not the
//!   tool-loop guard's 4th: a validation error is deterministic. Nothing is skipped or stopped; the #37 guard still
//!   backs it, and calls that ran are left to it.
//! - **Empty replies** (no text, whitespace doesn't count, no calls; not failed, cut off or
//!   cancelled): the first is asked for again unchanged (nothing enters the history, so the cache
//!   holds; OpenRouter's upstream hosts sometimes bill for a reply and send nothing, a third of
//!   the failed eval runs), the second gets [`EMPTY_REPLY_NOTE`], the third ends the run `End`.
//! - **Cut-offs** (`done` reason `length`): nothing runs (a `write_file` whose content stops
//!   mid-line would break the file); each call gets [`not_run::CUT_OFF`]; with no calls the model
//!   is told ([`CUT_OFF_NOTE`], or [`CUT_OFF_REASONING_NOTE`] when the reply only reasoned). The
//!   results go into the history **before** the `CutOff` event, so a consumer that stops there
//!   leaves it valid. Two in a row end the run `Length`; after a step that finished, one is
//!   forgiven again (writing several big files in parts).
//! - **Running calls**: one at a time, except a run of consecutive concurrent calls ([`call_groups`]),
//!   at most `max_parallel` ([`MAX_PARALLEL`]) at once; their `ToolStart`/`ToolEnd` events arrive
//!   as they happen, but **results are appended in call order** (prompt cache, determinism).
//!   **A call starts only after its `ToolStart` was delivered** (a consumer that stopped never has
//!   a tool running it can't show or stop): that's why the loop is pull-based. After a cancel or a
//!   "no", nothing new starts: queued calls get "not run" (cancel wins: "Interrupted", not "declined").
//! - After a step's calls are all answered: `on_full` (mid-turn compaction: the history was swapped
//!   for the summary + `MID_TURN_NOTE`; yields `Compacted`), then `after_step` (its note, if any,
//!   goes in as a user message from Marv; skipped after a cut-off, empty reply, decline, cancel or
//!   final answer; a cancel during it ends `Aborted` and drops the note), then the next step.
//! - A `Retry` from the provider means it starts over: this step's text, calls and reasoning are
//!   discarded so the retry doesn't duplicate them.
//! - **"Send now"** (`send_now`, [`crate::send_now`]; new in marv-rs): the person's messages sent while the run
//!   goes go in as one user message (joined by blank lines) at the next step boundary: at the top of a step that
//!   goes on to an ordinary request (after `after_step`'s note, so the person has the last word; at the step limit
//!   only after a "continue"), or in place of ending the run on a plain answer (one more step reads them, unless
//!   that step would be at the limit). Only where every call has its result ([`crate::send_now::at_step_boundary`]).
//!   Never two user turns in a row: a user turn no request has carried yet (`sent_len`) takes them after a blank
//!   line; one a request already carried (an empty reply's retry resends it) is never rewritten, so they wait. Each
//!   yields a `SentNow` once it's in the history. Nothing is stopped for one. Not during a cancel, and not after the
//!   run ended: the session hands those back.
//! - **Background subagents' reports** (`background`, [`crate::background`]; marv-rs #319): delivered with the
//!   "send now" messages, at the same boundaries and by the same rules, as Marv's note after the person's words (a
//!   `Note` of kind `BackgroundAgent` each). With `wait_for_background` (`marv -p`), a plain answer while some still
//!   run doesn't end the run: it waits for the next report (or a stop, or the deadline) and reads it in one more step.
//! - Marv #63 **overflow recovery**: a reply that failed because the request was longer than the window
//!   (`marv_provider::errors::is_context_overflow`) goes to `on_overflow` when it's set: nothing of the failed reply
//!   enters the history, an [`LoopEvent::Overflow`] replaces the `Error`, and `Recovered` sends the same step again
//!   (the session made the history fit). At most [`MAX_OVERFLOW_RECOVERIES`] a step, so at most 5 requests; the count
//!   resets after a step that got a reply. `Failed(text)` ends `Error` with the hook's text, `Stopped` (or a cancel
//!   during the hook) ends `Aborted`. Unset, an overflow ends the run like any provider error.
//!
//! marv-rs changes and planned work:
//! - **Tool loops get a final turn** (marv-rs; Terminal-Bench 0.15.0: two runs that had the fix, or a working
//!   pipeline and 92 minutes left, were ended for re-sending `read_file {"path": …}` without the `offset` their own
//!   reasoning named). The note now echoes the exact call (tool and arguments, cut at [`LOOP_ARGS_SHOWN`] chars) and
//!   what's missing when that can be told ([`tool_loop_note`]: `read_file` without `offset`). A loop after the
//!   warning isn't the end any more: its calls get [`tool_loop_final_note`] (not run; one final turn to save the
//!   deliverable and answer, tools still allowed), and only a loop after that ends the run `Loop`. The failing-command
//!   guard escalates the same way. Calls not run when the run ends get [`not_run::TOOL_LOOP`], not the false
//!   [`not_run::CUT_OFF`] Marv uses. The warning is forgotten after progress
//!   ([`crate::repetition::TOOL_LOOP_PROGRESS`] distinct calls that ran and succeeded), so an early warning no longer
//!   makes a later, unrelated loop end the run unwarned; at most [`crate::repetition::MAX_TOOL_LOOP_RESCUES`] final
//!   turns a run keep the hard stop ([`crate::repetition::ToolLoopState::escalate`]).
//! - **A reply that degenerates twice** (marv-rs, #96 follow-up; Terminal-Bench 0.15.0 `gcode-to-text`: rendered
//!   `#` art copied into the reasoning ended the run with 8 minutes left and nothing written). The provider asks once
//!   more itself, then gives up with a `Discard` (cause `Degenerate`) and an `Error`. The loop treats that pair as
//!   [`StepOutcome::Degenerate`]: nothing of the reply enters the history, a `Retry` event (cause `Degenerate`) says
//!   so, and the conversation goes on with [`DEGENERATE_NOTE`], up to [`MAX_DEGENERATE_RECOVERIES`] times in a row (as
//!   with reasoning-only cut-offs); past that the error ends the run as before.
//! - **#90 announced next step, no tool call**: a plain answer that ends by announcing what it
//!   will do next ("Now checking issue #7 before commenting:") is how a turn dies halfway (2 of
//!   6 GLM runs of `mcp-comment`; opencode: 0 of 6). When such an answer is about to end the
//!   run, the loop says "continue" (an [`LoopEvent::AnnouncedStep`], a note, one more step) — what a
//!   user would do. A second announcement ends the run as before, still logged, unless
//!   [`TOOL_LOOP_PROGRESS`] distinct calls ran and succeeded since the last (then it's another slip in
//!   a long run, not a model that only announces), at most [`MAX_ANNOUNCED_CONTINUES`] times a turn. It
//!   was once per turn, chosen when a turn stopped at 25 steps.
//!   The detector is [`crate::announce::announces_next_step`]; the tests pin the
//!   conservative side (questions, summaries and code blocks never fire).
//!   The continue is an ordinary step: it counts toward `max_steps`, so at the limit the #59
//!   wrap-up (or `on_limit`) comes next, and the wrap-up reply is never continued. The #81
//!   failure-loop guard only sees tool calls, so the two never feed each other.
//! - **Replies cut off while only reasoning** (marv-rs): at effort max a reply can spend its whole output budget
//!   reasoning and do nothing; that's continued up to [`MAX_REASONING_CUT_OFFS`] times in a row (with
//!   [`CUT_OFF_REASONING_NOTE`]), any other cut-off once, as before. With the provider's bigger cap at effort
//!   `xhigh`/`max` (`openai_compat::max_tokens_for_reasoning`), this took 4 of 21 failed Terminal-Bench 2.1 runs.
//! - **Unasked self-summary, no tool call** (marv-rs): a reply in a compaction summary's shape ("<analysis>\nLet me
//!   work through the conversation chronologically…") when nothing was compacted ends the run halfway: DeepSeek V4.1
//!   Flash did it in 9 of 46 failed Terminal-Bench runs and none of 36 passes. The loop tells the model so
//!   ([`crate::announce::SELF_SUMMARY_NOTE`]) and goes on, up to three times a turn, logged as an `AnnouncedStep`.
//!   Past that the run ends (never also continued as an announced step).
//! - **"Tests pass" with nothing run** (marv-rs): a plain answer that says the tests or the build pass
//!   ([`crate::claims::claims_a_passing_check`]) when a call in this turn changed a file and no command
//!   (`ToolKind::Execute`) ran after it gets [`crate::claims::UNCHECKED_CLAIM_NOTE`], or [`failed_claim_note`] when the
//!   last one failed ([`Check`]; `git diff` or a look at a process checks nothing), and one more step, once per turn
//!   (a `Note` of kind `UncheckedClaim`, no event of its own). An answer that announces
//!   its next step is continued as #90 first. Like #90's continue, it's an ordinary step toward `max_steps`.
//! - **#58 parallel read-only tools**: Marv runs only consecutive `agent` calls together
//!   (`isParallel`). Here [`ToolRunner::concurrent`] decides, defaulting to `ToolKind::Read`; the
//!   session also returns true for `agent`. Anything else is a barrier.
//! - **#57 reasoning round-trip**: a `Reasoning` event is kept on the assistant turn.
//! - **#59 wrap-up at the step limit**: with `wrap_up_at_limit`, a hard stop first runs one more
//!   request with [`STEP_LIMIT_NOTE`] and `ToolChoice::None` (tools still sent: the cache holds);
//!   any call it makes anyway is answered [`not_run::STEP_LIMIT`]. The stop reason stays `MaxSteps`
//!   (`Aborted` if cancelled during it). Not after an `on_limit` "no": the user chose to stop.
//! - **#64 continue after a dropped stream**: a `Retry` with `continued: true` keeps the partial
//!   text as the assistant turn and sends [`DROPPED_STREAM_NOTE`] instead of starting over (needs a
//!   `continued` flag on `marv_core::ProviderEvent::Retry`, see `docs/subsystems/agent.md`).
//! - **Run deadline** (marv-rs, Terminal-Bench 0.15.0): `deadline` (`marv -p --time-limit`) used to reach only the
//!   tools (bash trims each command to it), so five benchmark runs kept reasoning or calling tools past "time left: 0m
//!   00s" and were killed from outside before they saved their work or `marv -p` printed its result. Now the loop
//!   owns it: (1) every result of a call that ran ends with [`time_left_note`] (it was bash's alone); (2) at the top of
//!   the first step within [`deadline_margin`] of the deadline, [`deadline_note`] goes into the history once (a user
//!   message from Marv, like the step limit's note; tools stay on, because saving the deliverable takes a tool call);
//!   (3) at the deadline the run's own stop (a child of `cancel`) fires: a reply still streaming is dropped (its text so
//!   far is kept, its calls answered [`not_run::TIME_LIMIT`]), running tools see a stop as for ctrl+c, and the run
//!   ends with an `Error` ([`TIME_LIMIT_MESSAGE`]) and `Done(TimeLimit)`, so the session and `marv -p` finish cleanly.
//!   A person's own stop still ends `Aborted`. The note is appended, never edited in; the system prompt is untouched.
//!   **The note reaches a reply still reasoning** (marv-rs, Terminal-Bench 2026-11-06 `dna-insert`: a request started
//!   317 s before the deadline reasoned until it, so the note, checked only at the top of a step, never went in). While
//!   a reply streams, the start of the margin is watched too ([`LoopState::wrap_up_at`]): if by then the reply has
//!   only reasoned (no text, no tool call started: [`StepReply::only_reasoning_so_far`]), that request alone is
//!   stopped (each request has its own child of the run's stop), the note goes in, and the step is asked again.
//!   Chosen over capping the request (`max_tokens` from the time left) because tokens don't map to seconds (provider
//!   speed varies several-fold), and because this is sound: nothing of a reply enters the history before it ends, so
//!   the dropped one leaves no trace, and the next request is the last one plus the note (the system prompt and tools
//!   unchanged). The note joins a trailing user turn as every note does (never two user turns in a row), so the only
//!   bytes that change are that last turn's, which the dropped request carried but never got a reply to; the cached
//!   prefix before it holds. A reply already writing text or a call is left to finish (dropping it would lose the
//!   deliverable it may be saving); the deadline itself still stops it. Not for the step limit's tools-off wrap-up.
//! - **Retry after a reasoning-only cut-off reasons less** (marv-rs, same run: three replies in a row spent the whole
//!   64k-token budget reasoning, about 400 s each, and each retry re-derived the same reasoning, which is discarded).
//!   The requests after one go with `StreamOptions::effort_cap` = [`CUT_OFF_RETRY_EFFORT`] (`high`), and after a
//!   second in a row [`CUT_OFF_LAST_RETRY_EFFORT`] (`low`), until a step finishes: the provider lowers an effort it
//!   sends above that (OpenRouter's `reasoning.effort`, the Responses API's); it never adds one. The output cap stays:
//!   a first version also dropped the 64k deep-reasoning cap to 32k, and `regex-chess` (5/5 before) then reasoned past
//!   32k at `high` three times in a row and the run ended at step 5 with 53 minutes left (TB 2026-11-06, the second
//!   k=1 run). Effort isn't part of the prompt, so the cached
//!   prefix holds. [`CUT_OFF_REASONING_NOTE`] still says to reason briefly. Carrying the discarded reasoning as a note
//!   was not chosen: it would put up to 64k tokens of unvetted text into the history for good.
//! - **Notes are logged** (marv-rs; audits of the same run had to infer them): every note Marv gives the model is also
//!   a [`LoopEvent::Note`] with its [`NoteKind`] and exact text: the deadline note and each tool result's time-left
//!   footer, the tool-loop and failing-command guards' notes, a read given the next page, and the cut-off, empty-reply,
//!   text-loop, degenerate, step-limit, announced-step, self-summary and `after_step` notes. Only an event (stream-json
//!   `note`, the trajectory's `note` record): what the model sees is unchanged.
//! - **Read-only loops and repeated truncated reads** (marv-rs, same run, `schemelike-metacircular-eval` ended 22 s
//!   into 40 minutes with nothing written; `sam-cell-seg` the same way): a loop whose calls all only read is warned
//!   about up to [`crate::repetition::MAX_READ_ONLY_LOOP_WARNINGS`] times before the final turn and the stop; the same
//!   `read_file` again after a truncated page is run with the next page's offset (for the runner only: the history keeps
//!   the call's own bytes) and its result starts with [`read_on_note`] ([`crate::repetition::ReadPages`]). read_file's
//!   own text stays Marv's (`Use offset=N to read more.` ends every truncated page already).
//! - **Answer checkpoint** (marv-rs, #289): asked to "check my config", a model ran 32 commands over three minutes and
//!   never replied, each step adding evidence that didn't change the answer. With `answer_checkpoint` N (the session's
//!   main agent in the TUI: [`DEFAULT_ANSWER_CHECKPOINT`]; `marv -p` and the SDK: off unless `answerCheckpoint` or
//!   `--answer-checkpoint` sets it, since unattended runs are often all bash; 0 off), once N calls have run since the
//!   model last wrote text to the user, in a turn that changed no files, [`answer_checkpoint_note`] goes into the
//!   history once a turn, after the step's `after_step` note. It's appended like every note (the system prompt is
//!   untouched), so the cache holds. A turn whose calls changed a file (`ToolRun::changed`) is doing a task, not
//!   answering a question: it never gets the note.
//! - A tool's first poll happens right after launch (Marv: `runTool` is called synchronously), so
//!   what it does first (an approval, a cancel) is seen before the next call of the group is shown.
//! - The text-loop check position is reset on `Retry` too (Marv forgot it, so after a retry the
//!   check could lag by up to the discarded length).

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, Stream, StreamExt};
use marv_core::{
    ChatTurn, MarvError, Provenance, ProviderEvent, Reasoning, StopReason, ToolCall, ToolChoice, ToolKind, ToolResult, ToolSpec,
    Usage,
};
use marv_provider::{EventStream, Provider, StreamOptions};
use tokio_util::sync::CancellationToken;

pub use crate::announce::{
    ANNOUNCED_STEP_NOTE, MAX_ANNOUNCED_CONTINUES, MAX_SELF_SUMMARY_CONTINUES, SELF_SUMMARY_NOTE, announces_next_step,
    summarizes_itself,
};
pub use crate::claims::{Check, UNCHECKED_CLAIM_NOTE, claims_a_passing_check, failed_claim_note};
use crate::repetition::{
    FailureLoopState, LoopVerdict, REASONING_BLOCK_BYTES, REASONING_WINDOW, ReadPages, RepeatState, TOOL_LOOP_PROGRESS,
    ToolCallKey, ToolLoopState, detect_block_repetition, detect_text_repetition, failed_unchanged, failing_command_note,
    make_tool_key, only_reads, read_on_note, tool_loop_detected, waits, with_offset,
};
pub use crate::send_now::{SendNow, at_step_boundary};

/// 0 (never ask) since 0.20.0: a run keeps going until the model is done, Esc, or a loop guard stops it. At 25 the
/// question interrupted real work (a live run had answered fully, then was reported "stopped after 25 steps") and
/// ended `marv -p` runs, where no one could answer it, with exit 2. `maxSteps` in the config still turns it on.
pub const DEFAULT_MAX_STEPS: u32 = 0;
/// Subagents' own hard limit (Marv `SUBAGENT_MAX_STEPS`, in `src/subagent.ts`).
pub const SUBAGENT_MAX_STEPS: u32 = 50;
pub const MAX_PARALLEL: usize = 4;
/// How often (in characters of reply text) a streaming reply is checked for a text loop.
pub const TEXT_CHECK_EVERY: usize = 400;
/// The same for its reasoning, in bytes.
pub const REASONING_CHECK_EVERY: usize = 2048;

/// What the model is told about a call that never ran (Marv `NOT_RUN`).
pub mod not_run {
    pub const ABORTED: &str = "Interrupted by the user before this tool ran.";
    pub const DECLINED: &str = "Not run: the user declined an earlier action.";
    pub const CUT_OFF: &str = "Not run: your reply hit the output limit before it finished, so this call may be incomplete. Redo it in smaller steps (for a big file: write_file the first part, then add the rest with append: true).";
    pub const TEXT_LOOP: &str = "Not run: your reply was stuck repeating the same text, so it was dropped.";
    /// marv-rs: a call not run because the tool-loop guard ended the run (Marv answers it with [`CUT_OFF`], which
    /// isn't what happened).
    pub const TOOL_LOOP: &str = "Not run: Marv ended the run because the same calls kept repeating without progress.";
    /// #59: a call the wrap-up reply made anyway (it was asked not to).
    pub const STEP_LIMIT: &str = "Not run: the step limit was reached.";
    /// marv-rs: a call left when the run's time limit (`AgentOptions::deadline`) ended it.
    pub const TIME_LIMIT: &str = "Not run: the run's time limit was reached.";
    /// #202: a call that waited for approval when Marv quit (a crash, a force-quit): the saved session answers it so.
    pub const QUIT_APPROVAL: &str = "Not run: Marv quit while this call waited for approval.";
    /// #202: a call with no result when Marv quit: it may not have started, or stopped part-way.
    pub const QUIT: &str = "No result: Marv quit before this call finished, so it may not have run, or only in part.";
}

/// Told to the model (a user message from Marv) when a reply with nothing to run was cut off at
/// the output limit: without it, the model would see only its own unfinished reply, or nothing
/// (Ollama drops a tool call it was still writing), and would likely try the same thing again.
pub const CUT_OFF_NOTE: &str = "(Automatic note from Marv, the program running you) Your last reply hit the output limit and was cut off before it finished; nothing in it was run. Continue in smaller steps (for a big file: write_file the first part, then add the rest with append: true).";

/// The same for a reply that reasoned and left nothing: it reasoned until the limit or started a
/// tool call that was cut off and dropped; Marv can't tell which.
/// How many replies in a row may be cut off while still only reasoning (no text, no call) before the run ends: deep
/// reasoning (effort max) can fill a reply's whole budget and do nothing, and a second try usually acts. Any other
/// cut-off is continued once, as before.
pub const MAX_REASONING_CUT_OFFS: u32 = 3;

pub const CUT_OFF_REASONING_NOTE: &str = "(Automatic note from Marv, the program running you) Your last reply used up the output limit, while reasoning or while writing a tool call (an unfinished call is dropped), so it did nothing. Reason briefly, and write a big file in parts (write_file the first part, then add the rest with append: true).";

/// marv-rs: the most reasoning effort the request after a reply cut off while only reasoning may use
/// (`StreamOptions::effort_cap`), until a step finishes. `high`: nearly every reasoning model takes it (DeepSeek V4.1
/// Flash takes max, high and low), and below `xhigh` the provider's output cap drops back from 64k to 32k tokens.
pub const CUT_OFF_RETRY_EFFORT: marv_provider::ReasoningEffort = marv_provider::ReasoningEffort::High;

/// marv-rs: the effort cap after a second reasoning-only cut-off in a row: `high` can still reason past the whole
/// budget (`regex-chess`, TB 2026-11-06), and the next one would end the run.
pub const CUT_OFF_LAST_RETRY_EFFORT: marv_provider::ReasoningEffort = marv_provider::ReasoningEffort::Low;

/// Told to the model after a second empty reply in a row. The first is asked for again unchanged:
/// upstream hosts sometimes bill for a reply and send nothing, and a resample usually comes back
/// whole. A second suggests the model itself stopped.
pub const EMPTY_REPLY_NOTE: &str = "(Automatic note from Marv, the program running you) Your last reply was empty: no text and no tool calls. If the task isn't finished, continue it with your tools; if it is, say what you did.";

/// Told to the model when its reply got stuck repeating one sentence. The reply is dropped entirely.
pub const TEXT_LOOP_NOTE: &str = "(Automatic note from Marv, the program running you) Your last reply got stuck repeating one sentence and was stopped; nothing in it was used. Take the next concrete step.";

/// Told to the model when its reasoning went round in circles (marv-rs). The reply is dropped entirely.
pub const REASONING_LOOP_NOTE: &str = "(Automatic note from Marv, the program running you) Your reasoning repeated the same passage over and over and was stopped; nothing of that reply was used. Settle it with what you know now, and take the next concrete step.";

/// How many replies in a row whose reasoning loops are asked for again, each with less effort, before the run ends.
pub const MAX_REASONING_LOOPS: u32 = 2;

/// How many characters of a repeated call's arguments its loop note shows.
pub const LOOP_ARGS_SHOWN: usize = 300;

/// The call as the model sent it, its arguments cut at [`LOOP_ARGS_SHOWN`] chars (never re-serialized).
fn shown_call(name: &str, arguments: &str) -> String {
    let arguments = arguments.trim();
    match arguments.char_indices().nth(LOOP_ARGS_SHOWN) {
        Some((cut, _)) => format!("{name} {}…", &arguments[..cut]),
        None => format!("{name} {arguments}"),
    }
}

/// What the repeated call lacks to get something new, when that can be told from it.
fn loop_hint(name: &str, arguments: &str) -> &'static str {
    let args = serde_json::from_str::<serde_json::Value>(arguments).ok();
    let has = |field: &str| args.as_ref().and_then(|a| a.get(field)).is_some_and(|v| !v.is_null());
    if name == "read_file" && !has("offset") {
        return " You sent no offset, so it returns the same first lines every time: to read further, pass offset (the result says which line comes next).";
    }
    ""
}

/// The result of each repeated call when tool calls repeat without progress. marv-rs: shows the exact call, and what
/// it lacks when that can be told (TB 0.15.0: `read_file` resent without the `offset` the model meant to pass).
pub fn tool_loop_note(repeat_count: usize, name: &str, arguments: &str) -> String {
    format!(
        "Marv: you have made this exact call {repeat_count} times since anything changed and it returned the same result: `{}`. Not run again.{} Use what it returned, or change the call.",
        shown_call(name, arguments),
        loop_hint(name, arguments),
    )
}

/// The final-turn note appended to a looping call's result after the warning (marv-rs).
pub const FINAL_TURN_NOTE: &str = "You were warned and sent it again, so this is your final turn: save your work now (write the files or the report the task asks for) and give your final answer. Tools still work, but repeating this call again ends the run.";

/// marv-rs: told to the model after a step that only repeated earlier results, once the warnings are used up. Its calls
/// ran, so it's a note of its own rather than their result.
pub const REPEATS_FINAL_NOTE: &str = "(Automatic note from Marv, the program running you) Your calls keep returning what they already returned. You were told and sent them again, so this is your final turn: save your work now (write the files or the report the task asks for) and give your final answer. Tools still work, but repeating the same calls again ends the run.";

/// marv-rs: the result of each call of a loop after the warning: not run, and one final turn.
pub fn tool_loop_final_note(repeat_count: usize, name: &str, arguments: &str) -> String {
    format!(
        "Marv: not run. You have made this exact call {repeat_count} times since anything changed and it returned the same result: `{}`.{} {FINAL_TURN_NOTE}",
        shown_call(name, arguments),
        loop_hint(name, arguments),
    )
}

/// marv-rs: how many times in a row the loop goes on after the provider gave up on a degenerate reply (#96).
pub const MAX_DEGENERATE_RECOVERIES: u32 = 2;

/// marv-rs: told to the model when the provider gave up on its reply for degenerating twice (#96).
pub const DEGENERATE_NOTE: &str = "(Automatic note from Marv, the program running you) Your last reply degenerated into repeated text (whitespace, or the same short piece over and over) and was cut; nothing in it was used. Don't reproduce rendered or bulk output (ASCII art, grids, long data) in your reply or your reasoning: analyse it with code and print short summaries. Keep going with the task.";

/// marv-rs #267: the result of a call identical to one that failed validation the same way earlier in the run. A
/// validation error is deterministic, so the #37 guard's four tries were three too many (the ChatGPT provider resent
/// one `herdr` `list` call refused for `branch, base and task: only for action spawn` until that guard stopped it).
pub fn refused_call_note(reason: &str) -> String {
    let reason = reason.trim().trim_end_matches('.');
    format!(
        "Marv: not run. This exact call was refused for: {reason}. Change the arguments (only send the fields this action uses), or tell the user it can't be done."
    )
}

/// #289: tool calls since the model last wrote to the user, in a turn that changed no files, before
/// [`answer_checkpoint_note`] goes in. The session's main agent only (`AgentOptions::answer_checkpoint`).
pub const DEFAULT_ANSWER_CHECKPOINT: u32 = 12;

/// #289: the once-a-turn note after `calls` tool calls with no text to the user and no file changed.
pub fn answer_checkpoint_note(calls: u32) -> String {
    format!(
        "(Automatic note from Marv, the program running you) You've run {calls} tool calls without answering. If you can already answer the user, answer now and offer to go deeper; otherwise say in one line what's still missing."
    )
}

/// Marv #59: the wrap-up request's note at a hard step limit.
pub const STEP_LIMIT_NOTE: &str = "(Automatic note from Marv, the program running you) You've reached the step limit. Don't call tools. Reply with what you finished, what's left, and the next step.";

/// The most time before the run's deadline at which the model is told to finish ([`deadline_margin`]).
pub const DEADLINE_WRAP_UP_MAX: std::time::Duration = std::time::Duration::from_secs(90);

/// How long before the deadline [`deadline_note`] goes in, for a run that had `budget` when it started: a quarter of
/// it, at most [`DEADLINE_WRAP_UP_MAX`]. 90 s is about two steps of a slow reasoning model (one reply that saves the
/// deliverable, one final reply), and bash already ends each command 30 s before the deadline
/// (`marv_tools::bash::DEADLINE_MARGIN_S`), so a command started just before the note still leaves time to read its
/// output. A quarter keeps a short limit (2 minutes: 30 s) mostly for the work itself.
pub fn deadline_margin(budget: std::time::Duration) -> std::time::Duration {
    (budget / 4).min(DEADLINE_WRAP_UP_MAX)
}

/// marv-rs: the note at [`deadline_margin`] before the deadline, once a run. Tools stay offered: writing the
/// deliverable is a tool call, and a reply that can't make one can't save anything.
pub fn deadline_note(left: std::time::Duration) -> String {
    format!(
        "(Automatic note from Marv, the program running you) About {} s are left before the time limit stops this run. Finish now: if your result isn't saved yet, make the one or two tool calls that save it, then give your final reply. Don't start anything new.",
        left.as_secs()
    )
}

/// marv-rs: the `Error` the run ends with at its deadline (`Done(TimeLimit)` follows).
pub const TIME_LIMIT_MESSAGE: &str = "Stopped at the time limit: the run's time ran out before it finished.";

/// What each result of a call that ran ends with while the run has a deadline: the time left, so the model can plan
/// the rest (it was bash's alone; now every tool's). Empty without a deadline.
pub fn time_left_note(deadline: Option<std::time::Instant>) -> String {
    match deadline {
        Some(at) => {
            let left = at.saturating_duration_since(std::time::Instant::now()).as_secs();
            format!("\n[time left in this run: {}m {:02}s]", left / 60, left % 60)
        }
        None => String::new(),
    }
}

/// Marv #64: sent after a partial reply kept from a dropped stream. The provider owns the continue
/// request (it owns retries), so the text lives there; re-exported for the loop's tests and docs.
pub use marv_provider::openai_compat::DROPPED_STREAM_NOTE;

/// A copy of the history in which every tool call has a result: calls still waiting at the end
/// (a run cut short, e.g. by quitting while it wound down) get "not run". Without one the API
/// rejects every request made from this history, so a session saved this way couldn't continue.
pub fn answer_all_calls(history: &[ChatTurn]) -> Vec<ChatTurn> {
    answer_all_calls_with(history, |_| not_run::ABORTED.into())
}

/// [`answer_all_calls`] with each waiting call's own result: a session saved mid-turn (#202) gives a call that has
/// finished its output (a parallel group's results go into the history only once all of them are done), and one that
/// hasn't a "Marv quit" text.
pub fn answer_all_calls_with(history: &[ChatTurn], result: impl Fn(&ToolCall) -> String) -> Vec<ChatTurn> {
    let answered: HashSet<&str> = history
        .iter()
        .filter_map(|t| match t {
            ChatTurn::Tool { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    let waiting: Vec<ChatTurn> = history
        .iter()
        .rev()
        .find_map(|t| match t {
            ChatTurn::Assistant { tool_calls, .. } if !tool_calls.is_empty() => Some(tool_calls),
            _ => None,
        })
        .into_iter()
        .flatten()
        .filter(|c| !answered.contains(c.id.as_str()))
        .map(|c| ChatTurn::Tool { call_id: c.id.clone(), name: c.name.clone(), text: result(c) })
        .collect();
    let mut out = history.to_vec();
    out.extend(waiting);
    out
}

/// A subagent's label ("explore · Find the config"): used before the call runs and by the agent
/// tool's own label after, so the transcript entry doesn't change when the call starts.
pub fn agent_label(kind: Option<&str>, description: &str) -> String {
    format!("{} · {description}", kind.unwrap_or("general-purpose"))
}

/// What an agent call asked for: its task and the rest, for its trajectory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentArgs {
    pub prompt: String,
    pub kind: String,
    pub description: String,
    pub isolation: Option<String>,
}

/// Reads an `agent` call's arguments. The model can send any JSON ("null", "[]", "3"): only an
/// object has fields; the tool itself reports the bad input.
pub fn agent_args(args: &str) -> AgentArgs {
    let parsed = serde_json::from_str::<serde_json::Value>(args).ok().filter(|v| v.is_object());
    let text = |key: &str| parsed.as_ref().and_then(|v| v.get(key)).and_then(|v| v.as_str()).map(str::to_string);
    AgentArgs {
        prompt: text("prompt").unwrap_or_default(),
        kind: text("type").unwrap_or_else(|| "general-purpose".into()),
        description: text("description").unwrap_or_default(),
        isolation: text("isolation"),
    }
}

/// The transcript label for a call before it runs ("src/app.ts"): `path`, `pattern`, `command`,
/// an agent label, or the raw arguments.
pub fn label_of(call: &ToolCall) -> String {
    let Ok(serde_json::Value::Object(args)) = serde_json::from_str::<serde_json::Value>(&call.arguments) else {
        return call.arguments.clone();
    };
    let shown = |v: &serde_json::Value| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
    for key in ["path", "pattern", "command"] {
        if let Some(v) = args.get(key).filter(|v| !v.is_null()) {
            return shown(v);
        }
    }
    if let Some(description) = args.get("description").and_then(|d| d.as_str()) {
        return agent_label(args.get("type").and_then(|t| t.as_str()), description);
    }
    call.arguments.clone()
}

/// Ids already in the conversation (a resumed session's too): a new call may not reuse one.
pub fn used_ids(history: &[ChatTurn]) -> HashSet<String> {
    history
        .iter()
        .flat_map(|t| match t {
            ChatTurn::Assistant { tool_calls, .. } => tool_calls.iter().map(|c| c.id.clone()).collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// Gives every call an id of its own: results are matched to calls by id, by the API and by the
/// UI. An empty id or one already used gets `<id or "call">_<n>`, the smallest free n.
pub fn make_ids_unique(calls: &mut [ToolCall], used: &mut HashSet<String>) {
    for call in calls {
        if !call.id.is_empty() && !used.contains(&call.id) {
            used.insert(call.id.clone());
            continue;
        }
        let base = if call.id.is_empty() { "call".to_string() } else { call.id.clone() };
        let mut n = 1;
        while used.contains(&format!("{base}_{n}")) {
            n += 1;
        }
        call.id = format!("{base}_{n}");
        used.insert(call.id.clone());
    }
}

/// Splits a reply's calls into groups that run together: a run of consecutive concurrent calls
/// is one group; anything else is a group of its own (a barrier: calls before it finish first,
/// calls after it wait). Marv #58.
pub fn call_groups(calls: &[ToolCall], concurrent: impl Fn(&ToolCall) -> bool) -> Vec<Range<usize>> {
    let mut groups = Vec::new();
    let mut i = 0;
    while i < calls.len() {
        let mut end = i + 1;
        if concurrent(&calls[i]) {
            while end < calls.len() && concurrent(&calls[end]) {
                end += 1;
            }
        }
        groups.push(i..end);
        i = end;
    }
    groups
}

/// How a call that needed approval got it, as trajectories and `marv -p` record it. The loop never reads it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalRecord {
    /// It needed none.
    #[default]
    None,
    /// Yolo ran it.
    Auto,
    Interrupted,
    Yes,
    Always,
    No,
    /// Declined with a reason (#185): not run, and the turn went on. The reason is in the result, never here.
    Declined,
    Unavailable,
}

/// A finished tool call, as the loop needs it.
#[derive(Debug, Clone)]
pub struct ToolRun {
    /// `result.output` is what the model reads; `summary`/`is_error` are for the transcript.
    pub result: ToolResult,
    /// The transcript label ("src/app.ts").
    pub label: String,
    /// The user said no: the run stops after this step so they can say what to do instead.
    pub declined: bool,
    /// Where `output` came from: anything but `User`/`Marv` is fenced as data, and a tainting
    /// source taints the session (`docs/SECURITY.md`).
    pub provenance: Provenance,
    /// The files a change wrote (project-relative; empty: none): which project checks/diagnostics `after_step` runs.
    pub changed: Vec<String>,
    /// How it was approved (trajectories, `marv -p`'s `tool_end` and refusals). Never sent to the model.
    pub approval: ApprovalRecord,
    /// The door out of the sandbox the call went through (Marv #47, #51, #52), for trajectories; None for an
    /// ordinary call.
    pub door: Option<marv_core::Door>,
    /// The call failed validation and the tool never ran (#267: marv-tools' `ToolOutput::invalid`): the reason. The
    /// same call will fail the same way, so the loop refuses an identical repeat with [`refused_call_note`].
    pub invalid: Option<String>,
    /// The turn ends after this step (#327: marv-tools' `ToolOutput::ends_turn`, `wake_me`): no further request.
    pub ends_turn: bool,
    /// Display-only payload the loop never reads (marv-tools' `DiffShown`); the UI downcasts it.
    /// Never sent to the model.
    pub display: Option<Arc<dyn std::any::Any + Send + Sync>>,
    /// #321: the python tool's figures (a browser screenshot, an image file read_file read), as images for a model that reads them (the session decides, and checks and
    /// re-encodes them). The loop sends them after the step's results, in a user turn of Marv's ([`figures_note`]):
    /// a tool result carries text only on every wire.
    pub images: Vec<marv_core::ImagePart>,
}

impl ToolRun {
    /// A plain result with no extras.
    pub fn new(result: ToolResult, label: impl Into<String>) -> Self {
        Self {
            result,
            label: label.into(),
            declined: false,
            provenance: Provenance::Project,
            changed: Vec::new(),
            approval: ApprovalRecord::None,
            door: None,
            invalid: None,
            ends_turn: false,
            display: None,
            images: Vec::new(),
        }
    }
}

/// #321: what goes with the figures a step's python calls drew, #320's browser screenshots and the image files
/// read_file read (the images follow it in the same user turn).
pub fn figures_note(images: &[marv_core::ImagePart]) -> String {
    let names: Vec<&str> = images.iter().map(|i| i.name.as_str()).collect();
    format!(
        "Marv: the images from your tool calls (python figures, browser screenshots, image files you read), attached: {}.",
        names.join(", ")
    )
}

/// How the loop runs tools. Implemented by `marv-session` (wrapping marv-tools' `run_tool` with
/// approvals, yolo, taint and repair); tests use fakes.
#[async_trait]
pub trait ToolRunner: Send + Sync {
    /// How much the call can do (decided before it runs, from its name and arguments).
    fn kind(&self, call: &ToolCall) -> ToolKind;

    /// Whether the call may run at the same time as its concurrent neighbours (Marv #58).
    /// Default: reads only. The session also says yes for `agent` (subagents), as Marv did.
    fn concurrent(&self, call: &ToolCall) -> bool {
        self.kind(call) == ToolKind::Read
    }

    /// Runs one call. Approval happens inside (so a call's approval is asked before the next call
    /// of a sequential group is considered). `Err` becomes an error result
    /// `"<name> failed: <message>"` and the run goes on (Marv: a tool that throws or rejects).
    async fn run(&self, call: ToolCall, cancel: CancellationToken) -> Result<ToolRun, MarvError>;
}

/// What happens after an empty reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyNext {
    /// Asked for again unchanged (the first time).
    Retry,
    /// Asked again with [`EMPTY_REPLY_NOTE`] (the second).
    Nudge,
    /// The run ends as if it had answered (the third).
    Stop,
}

impl EmptyNext {
    /// For the `n`th empty reply in a row (0-based).
    pub fn for_count(n: u32) -> Self {
        match n {
            0 => Self::Retry,
            1 => Self::Nudge,
            _ => Self::Stop,
        }
    }
}

/// marv-rs: which of Marv's own notes to the model a [`LoopEvent::Note`] logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteKind {
    /// [`deadline_note`]: the run's time is nearly up.
    Deadline,
    /// [`time_left_note`]: the footer after a tool's result.
    TimeLeft,
    /// The tool-loop or failing-command guard's note, the result of the calls it didn't run.
    ToolLoop,
    /// [`read_on_note`]: a repeated truncated read was given the next page.
    ReadOn,
    CutOff,
    EmptyReply,
    TextLoop,
    Degenerate,
    StepLimit,
    AnnouncedStep,
    SelfSummary,
    /// [`UNCHECKED_CLAIM_NOTE`] or [`failed_claim_note`]: the reply said the tests pass with nothing run since the turn's
    /// last change, or after a run that failed.
    UncheckedClaim,
    /// `after_step`'s note (the typecheck, the project's checks).
    AfterStep,
    /// [`answer_checkpoint_note`] (#289).
    AnswerCheckpoint,
    /// A background subagent's report (#319, [`crate::background`]).
    BackgroundAgent,
    /// [`figures_note`] (#321): the python tool's figures went to the model as images.
    Figures,
}

impl NoteKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deadline => "deadline",
            Self::TimeLeft => "time_left",
            Self::ToolLoop => "tool_loop",
            Self::ReadOn => "read_on",
            Self::CutOff => "cut_off",
            Self::EmptyReply => "empty_reply",
            Self::TextLoop => "text_loop",
            Self::Degenerate => "degenerate",
            Self::StepLimit => "step_limit",
            Self::AnnouncedStep => "announced_step",
            Self::SelfSummary => "self_summary",
            Self::UncheckedClaim => "unchecked_claim",
            Self::AfterStep => "after_step",
            Self::AnswerCheckpoint => "answer_checkpoint",
            Self::BackgroundAgent => "background_agent",
            Self::Figures => "figures",
        }
    }
}

#[derive(Debug, Clone)]
pub enum LoopEvent {
    TextDelta(String),
    ThinkingDelta(String),
    /// One request's usage, with how it ended (#90): the vendor's finish reason always, the
    /// raw response when debug recording was on (`StreamOptions::debug_raw`).
    Usage(Usage, marv_core::ReplyEnd),
    /// One step's reply text is complete.
    Assistant {
        text: String,
    },
    /// A piece of a tool call still streaming, for display only: nothing runs yet.
    ToolCallDelta {
        index: usize,
        name: String,
        text: String,
    },
    ToolStart {
        call: ToolCall,
        label: String,
    },
    ToolEnd {
        call: ToolCall,
        run: ToolRun,
    },
    /// A call answered without running (after a no, an interrupt, a cut-off or a loop): no ToolStart came first.
    ToolSkipped {
        call: ToolCall,
        output: String,
    },
    Error(String),
    /// It reached a multiple of `max_steps` and asked `on_limit` whether to keep going.
    StepLimit {
        steps: u32,
        continued: bool,
    },
    EmptyReply {
        next: EmptyNext,
    },
    /// A reply hit the output limit: nothing in it ran. `continued`: the model was told and goes on.
    CutOff {
        continued: bool,
    },
    /// The reply was stuck repeating one sentence and was dropped. `continued`: the model was told.
    TextLoop {
        continued: bool,
    },
    /// #90 (marv-rs): the reply announced its next step but made no tool call, so the run had
    /// stopped halfway. `continued`: Marv said "continue"; a second one with little work since ends
    /// the run as before, still logged so the bench can count the turns that announced.
    AnnouncedStep {
        continued: bool,
    },
    /// The same tool calls repeated without progress: the model was told (once), or the run stopped.
    ToolLoop {
        continued: bool,
    },
    /// A mid-run compaction swapped the history for the summary (`on_full`).
    Compacted,
    /// "Send now": the person's message went into the history as a user message, at a step boundary.
    SentNow {
        text: String,
    },
    /// Marv #63: the request didn't fit the context window, and `on_overflow` is making it fit. `attempt` counts from 0
    /// within the step.
    Overflow {
        attempt: u32,
    },
    Done(StopReason),
    /// marv-rs: a note Marv gave the model, exactly as the model got it (a user message from Marv, a tool result's
    /// footer, or a guard's result), so logs show it without inferring it. Only a record: nothing is added for it.
    Note {
        kind: NoteKind,
        text: String,
    },
    /// The provider threw the reply away without retrying (#96: it degenerated again); an `Error` follows from the
    /// provider. marv-rs: the loop may then go on instead (a `Retry` with cause `Degenerate`, no `Error` event).
    Discarded {
        cause: marv_core::RetryCause,
    },
    /// The connection was lost and the provider is retrying. `continued` (#64): the partial reply
    /// was kept and the model asked to continue, instead of starting over. `cause`: why (#88, #96).
    Retry {
        attempt: u32,
        max: u32,
        message: String,
        continued: bool,
        cause: marv_core::RetryCause,
    },
}

/// `on_limit`'s answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitAnswer {
    /// Yes / always: another `max_steps`.
    Continue,
    /// No: stops "as you asked", with a hint to say "continue".
    Stop,
    /// No one could answer (`marv -p --approve`'s approver): stops like a hard limit.
    Unavailable,
}

/// The message when the run stops at the step limit. `asked`: `on_limit` was there and answered no.
pub fn step_limit_message(steps: u32, asked: bool) -> String {
    if asked {
        format!("Stopped at {steps} steps, as you asked. Say \"continue\" to pick up where it left off.")
    } else {
        format!("Stopped after {steps} steps without a final answer. Say \"continue\" to pick up where it left off.")
    }
}

/// Whether step `step` (0-based, before its request) is at the limit. `max_steps` 0 never is.
pub fn at_step_limit(step: u32, max_steps: u32) -> bool {
    max_steps > 0 && step > 0 && step.is_multiple_of(max_steps)
}

/// The conversation, shared between the loop and the session: the loop appends; the session's
/// `on_full` swaps it for the compacted history in place. The lock is never held across an await.
pub type History = Arc<Mutex<Vec<ChatTurn>>>;
pub type OnLimit = Arc<dyn Fn(u32) -> BoxFuture<'static, LimitAnswer> + Send + Sync>;
/// True when the context was nearly full and the history was just compacted. Never fails.
pub type OnFull = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;
/// Marv #63: what `on_overflow` did about a request that didn't fit the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverflowOutcome {
    /// The history was made to fit: retry the step.
    Recovered,
    /// Recovery gave up. The message is what the user should read: the session's own explanation, or the provider
    /// error that stopped it.
    Failed(String),
    /// Esc during recovery.
    Stopped,
}
/// Marv #63: called with the provider's error and the attempt (from 0, per step) when a request overflowed the window.
pub type OnOverflow = Arc<dyn Fn(String, u32) -> BoxFuture<'static, OverflowOutcome> + Send + Sync>;
/// Marv #63: recoveries a step may have (overflow levels 0–3), so at most 5 requests a step.
pub const MAX_OVERFLOW_RECOVERIES: u32 = 4;
/// A note for the model after a step (the typecheck), or `None`. Never fails.
pub type AfterStep = Arc<dyn Fn(Vec<ToolRun>) -> BoxFuture<'static, Option<String>> + Send + Sync>;
/// marv-rs #303: asked before each request; `Some(tools)` replaces the tool list from that request on (plan mode was
/// approved mid-turn, and every tool is back). One cache miss, once: the list then stays.
pub type Retool = Arc<dyn Fn() -> Option<Vec<ToolSpec>> + Send + Sync>;
/// A call to record and run instead, or `None` to keep it.
pub type RewriteCall = Arc<dyn Fn(&ToolCall) -> Option<ToolCall> + Send + Sync>;

/// Marv's `AgentOptions`.
#[derive(Clone)]
pub struct AgentOptions {
    pub provider: Arc<dyn Provider>,
    /// Appended to as the run goes.
    pub history: History,
    pub system: String,
    pub tools: Vec<ToolSpec>,
    pub runner: Arc<dyn ToolRunner>,
    /// ctrl+c / Esc.
    pub cancel: CancellationToken,
    /// Steps before the limit is checked; 0 turns the limit off (no asking, no hard stop).
    pub max_steps: u32,
    /// At most this many concurrent calls at once.
    pub max_parallel: usize,
    /// Asked at each multiple of `max_steps`, after that step's results are in. `None`: a hard stop.
    pub on_limit: Option<OnLimit>,
    pub rewrite_call: Option<RewriteCall>,
    /// Checked after a step's calls are all answered, before `after_step`.
    pub on_full: Option<OnFull>,
    /// Marv #63: a request that overflowed the window; `None` ends the run with the provider's error, as before.
    pub on_overflow: Option<OnOverflow>,
    pub after_step: Option<AfterStep>,
    /// #59: one tools-off wrap-up reply before a hard stop at the step limit (no `on_limit`, or it answered
    /// `Unavailable`). The session sets it for the main agent and subagents.
    pub wrap_up_at_limit: bool,
    /// #90: providers collect the raw response payloads (the trajectory's `request` record
    /// carries them). The session sets this from `MARV_DEBUG_RAW`.
    pub debug_raw: bool,
    /// The person's "send now" messages, appended at the next step boundary ([`crate::send_now`]). The session sets
    /// it for the main agent only.
    pub send_now: Option<SendNow>,
    /// #319: the session's background subagents' reports, appended at the next step boundary like `send_now`. The
    /// session sets it for the main agent only.
    pub background: Option<crate::background::BackgroundReports>,
    /// #319: a plain answer while background subagents still run waits for them instead of ending the run
    /// (`marv -p`: nobody would read their reports otherwise).
    pub wait_for_background: bool,
    /// marv-rs: when the run must be done (`marv -p --time-limit`): the time-left footer, the wrap-up note, and the
    /// stop at the deadline (the module doc's "Run deadline"). None: no limit.
    pub deadline: Option<std::time::Instant>,
    /// #289: after this many tool calls with no text to the user, in a turn that changed no files,
    /// [`answer_checkpoint_note`] goes in once. 0 (the default here; the session sets its main agent's): never.
    pub answer_checkpoint: u32,
    /// marv-rs #303: a new tool list mid-run ([`Retool`]). None: the list is fixed for the run.
    pub retool: Option<Retool>,
    /// Where each request asks for its permit (`marv_core::permits`, Flologix/marv-os#6), held while the reply
    /// streams. Default: no host policy, every request goes at once.
    pub permits: marv_core::permits::Gate,
}

impl AgentOptions {
    /// Options with Marv's defaults: 25 steps, 4 in parallel, no hooks.
    pub fn new(
        provider: Arc<dyn Provider>,
        history: History,
        system: String,
        tools: Vec<ToolSpec>,
        runner: Arc<dyn ToolRunner>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            provider,
            history,
            system,
            tools,
            runner,
            cancel,
            max_steps: DEFAULT_MAX_STEPS,
            max_parallel: MAX_PARALLEL,
            on_limit: None,
            rewrite_call: None,
            on_full: None,
            on_overflow: None,
            after_step: None,
            wrap_up_at_limit: false,
            debug_raw: false,
            send_now: None,
            background: None,
            wait_for_background: false,
            deadline: None,
            answer_checkpoint: 0,
            retool: None,
            permits: Default::default(),
        }
    }
}

/// One step's reply, folded from the provider's events.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StepReply {
    pub text: String,
    /// The reply reasoned (thinking models). Only to pick the cut-off note.
    pub reasoned: bool,
    pub calls: Vec<ToolCall>,
    pub error: Option<String>,
    pub stop_reason: Option<String>,
    /// #57: kept on the assistant turn.
    pub reasoning: Option<Reasoning>,
    /// Stopped while streaming: stuck repeating itself (the rest isn't read).
    pub looped: bool,
    /// It was the reasoning that did.
    pub looped_in_reasoning: bool,
    /// The provider gave up on the reply for degenerating (#96): a `Discard` with cause `Degenerate`.
    pub degenerated: bool,
    checked_at: usize,
    /// The latest reasoning, for the loop check only: about [`REASONING_WINDOW`].
    reasoning_tail: String,
    /// Reasoning streamed since the last check.
    reasoning_unchecked: usize,
    /// marv-rs: text or a tool call has started streaming (the reply is acting, not only reasoning).
    wrote: bool,
}

impl StepReply {
    /// Folds one provider event in; returns what to pass on to the consumer, if anything. After
    /// it sets [`StepReply::looped`] the caller stops reading the stream (the delta that tripped
    /// it isn't passed on).
    pub fn apply(&mut self, event: ProviderEvent) -> Option<LoopEvent> {
        match event {
            ProviderEvent::TextDelta(text) => {
                self.wrote = true;
                self.text.push_str(&text);
                if self.text.len() - self.checked_at >= TEXT_CHECK_EVERY {
                    self.checked_at = self.text.len();
                    if detect_text_repetition(&self.text) {
                        self.looped = true;
                        return None;
                    }
                }
                Some(LoopEvent::TextDelta(text))
            }
            ProviderEvent::ThinkingDelta(text) => {
                self.reasoned = true;
                if self.reasoning_loops(&text) {
                    self.looped = true;
                    self.looped_in_reasoning = true;
                    return None;
                }
                Some(LoopEvent::ThinkingDelta(text))
            }
            ProviderEvent::Usage(usage, end) => Some(LoopEvent::Usage(usage, end)),
            ProviderEvent::ToolCallDelta { index, name, text } => {
                self.wrote = true;
                Some(LoopEvent::ToolCallDelta { index, name, text })
            }
            ProviderEvent::ToolCall(call) => {
                self.wrote = true;
                self.calls.push(call);
                None
            }
            ProviderEvent::Reasoning(reasoning) => {
                self.reasoning = Some(reasoning);
                None
            }
            ProviderEvent::Done { reason } => {
                self.stop_reason = reason;
                None
            }
            ProviderEvent::Error(message) => {
                self.error = Some(message);
                None
            }
            ProviderEvent::Retry { attempt, max, message, continued, cause } => {
                // Retrying from scratch: discard this attempt's partial text, calls and reasoning so
                // the retry doesn't duplicate them. A continued retry (#64) keeps the partial text:
                // the next attempt appends to it.
                if !continued {
                    self.discard();
                }
                Some(LoopEvent::Retry { attempt, max, message, continued, cause })
            }
            // #96: the same, with no attempt after it (an error follows): nothing of it reaches the history.
            ProviderEvent::Discard { cause } => {
                self.discard();
                self.degenerated |= matches!(cause, marv_core::RetryCause::Degenerate { .. });
                Some(LoopEvent::Discarded { cause })
            }
        }
    }

    /// Adds reasoning to the tail; whether it now goes round in circles.
    fn reasoning_loops(&mut self, text: &str) -> bool {
        self.reasoning_tail.push_str(text);
        self.reasoning_unchecked += text.len();
        if self.reasoning_unchecked < REASONING_CHECK_EVERY {
            return false;
        }
        self.reasoning_unchecked = 0;
        let mut from = self.reasoning_tail.len().saturating_sub(REASONING_WINDOW);
        while !self.reasoning_tail.is_char_boundary(from) {
            from += 1;
        }
        self.reasoning_tail.drain(..from);
        detect_block_repetition(&self.reasoning_tail, REASONING_BLOCK_BYTES)
    }

    /// Forgets this attempt's text, calls and reasoning.
    fn discard(&mut self) {
        self.reasoning_tail.clear();
        self.reasoning_unchecked = 0;
        self.text.clear();
        self.checked_at = 0;
        self.reasoned = false;
        self.reasoning = None;
        self.calls.clear();
        self.wrote = false;
    }

    /// Nothing but reasoning has streamed so far (or nothing at all): dropping it loses no text and no call.
    pub fn only_reasoning_so_far(&self) -> bool {
        !self.wrote
    }

    pub fn cut_off(&self) -> bool {
        self.stop_reason.as_deref() == Some("length")
    }

    /// What kind of step this was, in the order the loop checks (the tool-loop check, which needs
    /// state, comes between `CutOff` and `Tools`/`Answer`).
    pub fn outcome(&self, aborted: bool) -> StepOutcome {
        if !aborted && (self.looped || (!self.text.is_empty() && detect_text_repetition(&self.text))) {
            return StepOutcome::TextLoop;
        }
        if self.text.trim().is_empty() && self.calls.is_empty() && self.error.is_none() && !self.cut_off() && !aborted {
            return StepOutcome::Empty;
        }
        if let Some(error) = &self.error {
            if self.degenerated && !aborted {
                return StepOutcome::Degenerate(error.clone());
            }
            return StepOutcome::Error(error.clone());
        }
        if self.cut_off() && !aborted {
            return StepOutcome::CutOff;
        }
        if self.calls.is_empty() { StepOutcome::Answer } else { StepOutcome::Tools }
    }

    /// The note for a cut-off reply with nothing to run: its reasoning isn't in the history, so a
    /// reply that was all reasoning is told that, not to split a file it never started.
    pub fn cut_off_note(&self) -> &'static str {
        if self.reasoned && self.text.is_empty() { CUT_OFF_REASONING_NOTE } else { CUT_OFF_NOTE }
    }

    /// The assistant turn for the history, when there is anything to record.
    pub fn assistant_turn(&self) -> Option<ChatTurn> {
        (!self.text.is_empty() || !self.calls.is_empty()).then(|| ChatTurn::Assistant {
            text: self.text.clone(),
            tool_calls: self.calls.clone(),
            reasoning: self.reasoning.clone(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    TextLoop,
    Empty,
    /// The assistant turn (if any) goes in first, then `Error` and `Done(Error)`.
    Error(String),
    /// marv-rs: the provider gave up on the reply for degenerating (a `Discard`, then this error): nothing of it
    /// enters the history, and the loop goes on with [`DEGENERATE_NOTE`] (up to [`MAX_DEGENERATE_RECOVERIES`]).
    Degenerate(String),
    CutOff,
    Tools,
    Answer,
}

/// A hash of a call's result, so a repeated call with the same result is a loop and one whose
/// result changes (the next item from a queue) is new work. Marv: `Bun.hash`.
pub fn result_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// The calls of the current step and how many have their result in the history (results go in
/// call order, so the rest are a suffix).
#[derive(Debug, Default)]
struct InFlight {
    calls: Vec<ToolCall>,
    answered: usize,
}

/// What a running group has ready for the consumer (Marv's `GroupEvent`), by index in the group.
#[derive(Debug, Clone, Copy)]
enum GroupEvent {
    /// A reserved slot: its `ToolStart` is due (or, after a cancel or a "no", its "not run").
    Start(usize),
    End(usize),
    Skip(usize),
}

type Running = FuturesUnordered<BoxFuture<'static, (usize, Result<ToolRun, MarvError>)>>;

/// One group from [`call_groups`] while it runs (Marv's `runGroup`). Calls finish whenever they
/// like; their events wait in `ready` until the consumer gets to them.
struct Group {
    range: Range<usize>,
    results: Vec<Option<ToolRun>>,
    /// The next call to reserve a slot for.
    next: usize,
    active: usize,
    settled: usize,
    ready: VecDeque<GroupEvent>,
    /// Its `ToolStart` was queued: it launches on the next pull, once the consumer has taken it.
    announced: Option<usize>,
    /// The arguments of the calls that ran with the next page's offset instead of the model's own.
    read_on: HashMap<usize, String>,
    running: Running,
}

impl Group {
    fn new(range: Range<usize>) -> Self {
        Self {
            results: vec![None; range.len()],
            range,
            next: 0,
            active: 0,
            settled: 0,
            ready: VecDeque::new(),
            announced: None,
            read_on: HashMap::new(),
            running: FuturesUnordered::new(),
        }
    }

    /// Reserves free slots for queued calls (or answers them, after a cancel or a "no"). Runs nothing.
    fn start_more(&mut self, limit: usize, calls: &[ToolCall], stopped: Option<&'static str>) {
        while self.active < limit && self.next < self.range.len() {
            let k = self.next;
            self.next += 1;
            if let Some(output) = stopped {
                self.settled += 1;
                self.results[k] = Some(not_run_record(&calls[self.range.start + k], output));
                self.ready.push_back(GroupEvent::Skip(k));
                continue;
            }
            self.active += 1;
            self.ready.push_back(GroupEvent::Start(k));
        }
    }

    fn done(&self) -> bool {
        self.settled == self.range.len() && self.ready.is_empty() && self.announced.is_none()
    }
}

/// A step's calls while they run, group by group.
struct Tools {
    groups: Vec<Range<usize>>,
    next_group: usize,
    group: Option<Group>,
    /// A call was declined: nothing new starts, and the run stops after this step.
    declined: bool,
    /// Every result of this step, in call order, for `after_step`.
    runs: Vec<ToolRun>,
    /// How many of them only repeated an earlier result ([`RepeatState`]): all of them, and the step is a loop's.
    repeated: usize,
}

/// The record of a call answered without running, for `after_step` and the events.
fn not_run_record(call: &ToolCall, output: &str) -> ToolRun {
    ToolRun::new(ToolResult { output: output.to_string(), summary: Some("not run".into()), is_error: false }, call.name.clone())
}

/// Where the loop is between pulls.
enum Phase {
    /// The top of a step: the step limit, if this step is at one.
    Top,
    /// Send the request. `wrap_up` (#59): the message to stop with after this tools-off reply.
    Request {
        tool_choice: ToolChoice,
        wrap_up: Option<String>,
    },
    Streaming {
        stream: EventStream,
        reply: StepReply,
        wrap_up: Option<String>,
        /// This request's own stop (a child of the run's), so the deadline's wrap-up can drop just it.
        request: CancellationToken,
        /// The host's permit for this request, given back when the reply is done (the phase moves on).
        permit: marv_core::permits::Permit,
    },
    Tools(Tools),
    /// The step's calls are all answered: `on_full`.
    Full(Vec<ToolRun>),
    /// Marv #63: the request overflowed the window: `on_overflow`, with the provider's error (and the #59 wrap-up's
    /// message when it was the wrap-up request).
    Overflow(String, Option<String>),
    AfterStep(Vec<ToolRun>),
    /// #319: a plain answer came while background subagents run (`wait_for_background`): wait for their next report.
    WaitBackground,
}

/// The loop's state between pulls. A resumable state machine instead of Marv's generator:
/// - `Top`/`Request`/`Streaming`: the step limit, then stream one reply into a [`StepReply`]
///   (forwarding events through `queue`), then decide its [`StepOutcome`];
/// - `Tools`: for each group from [`call_groups`], reserve up to `max_parallel` calls, push their
///   `ToolStart`s, and only launch a call once its `ToolStart` was pulled; collect `ToolEnd`s as
///   they finish (a `FuturesUnordered`), append results in call order when the group is done;
/// - `Full`/`AfterStep`: `on_full`, then `after_step`, then `Top` again.
///
/// Each `advance` does one transition; [`LoopState::next_event`] calls it until an
/// event is queued, so nothing after an event happens before the consumer asks for the next one.
pub struct LoopState {
    options: AgentOptions,
    queue: VecDeque<LoopEvent>,
    finished: bool,
    phase: Phase,
    step: u32,
    used_ids: HashSet<String>,
    /// Replies cut off at the output limit in a row.
    cut_offs: u32,
    /// Empty replies in a row.
    empties: u32,
    /// Text loops in a row.
    text_loops: u32,
    /// Degenerate replies the provider gave up on (#96), since the last step that finished.
    degenerates: u32,
    /// #90: how many announced next steps this turn continued past. Another is continued only after real work since
    /// the last one, up to [`MAX_ANNOUNCED_CONTINUES`]; else it ends the run, still logged as an event.
    announced: u32,
    /// Distinct calls that ran and succeeded since the last announced step was continued.
    since_announced: HashSet<ToolCallKey>,
    /// How many unasked self-summaries this turn continued past ([`summarizes_itself`]).
    summarized: u32,
    /// Whether this turn's last change was checked by a command since ([`crate::claims`]).
    check: Check,
    /// This turn already got [`UNCHECKED_CLAIM_NOTE`] or [`failed_claim_note`] (once per turn).
    claim_noted: bool,
    tool_loop: ToolLoopState,
    /// (tool, normalized args) → hash of what it returned last time. A call repeated with the same
    /// result is a loop; one whose result changes each time (the next item from a queue) is new work.
    last_result: std::collections::HashMap<(String, String), u64>,
    /// Bash commands failing the same way since the last edit (#81): another try is a loop, whatever its tail.
    /// Checked as each call is about to run, after the calls before it in the reply were recorded.
    failures: FailureLoopState,
    /// A failing command was tried again after the warning: the step's remaining calls don't run, the run ends `Loop`.
    failure_stop: bool,
    /// #267: (tool, normalized args) → why that call failed validation (the tool never ran). An identical call that
    /// fails for the same reason is answered with [`refused_call_note`]: the #37 guard waits for four identical
    /// results, but a validation error repeats for certain. Calls that ran stay with the #37 guard alone.
    invalid: std::collections::HashMap<(String, String), String>,
    in_flight: InFlight,
    /// The history's length when the last request was sent: a turn below it was carried by a request and is never
    /// rewritten (a "send now" message joins only a user turn above it).
    sent_len: usize,
    /// Marv #63: overflow recoveries in this step (`on_overflow`'s `attempt`); reset by a step that got a reply.
    overflows: u32,
    /// The caller's `cancel`. With a deadline, `options.cancel` is a child of it that the deadline fires too: a stop
    /// from here is a person's (`Aborted`), one only there is the time limit (`TimeLimit`).
    user_cancel: CancellationToken,
    /// How long before the deadline the wrap-up note goes in ([`deadline_margin`]).
    margin: std::time::Duration,
    /// The wrap-up note went in (once a run).
    deadline_warned: bool,
    /// Replies in a row that were lost to their reasoning (cut off while only reasoning, or going round in circles): the
    /// next requests use at most [`CUT_OFF_RETRY_EFFORT`], then [`CUT_OFF_LAST_RETRY_EFFORT`], until a step finishes.
    effort_drops: u32,
    /// A repeated truncated `read_file` reads on ([`crate::repetition::ReadPages`]).
    read_pages: ReadPages,
    /// Calls that keep returning the same result, whatever the loop's shape ([`crate::repetition::RepeatState`]).
    repeats: RepeatState,
    /// A step of repeats used up its warnings: the final-turn note goes in after its results.
    final_turn: bool,
    /// #289: calls that ran since the model last wrote text to the user.
    quiet_calls: u32,
    /// #289: a call in this turn changed a file, or the answer checkpoint's note went in: no (more) note this turn.
    checkpoint_done: bool,
}

impl LoopState {
    pub fn new(mut options: AgentOptions) -> Self {
        let used_ids = used_ids(&options.history.lock().unwrap_or_else(|e| e.into_inner()));
        let user_cancel = options.cancel.clone();
        let mut margin = std::time::Duration::ZERO;
        if let Some(deadline) = options.deadline {
            // The run's own stop: the provider and the tools get it, so the deadline stops them as ctrl+c would.
            options.cancel = user_cancel.child_token();
            margin = deadline_margin(deadline.saturating_duration_since(std::time::Instant::now()));
        }
        Self {
            user_cancel,
            margin,
            deadline_warned: false,
            effort_drops: 0,
            read_pages: ReadPages::default(),
            repeats: RepeatState::default(),
            final_turn: false,
            quiet_calls: 0,
            checkpoint_done: false,
            options,
            queue: VecDeque::new(),
            finished: false,
            phase: Phase::Top,
            step: 0,
            used_ids,
            cut_offs: 0,
            empties: 0,
            text_loops: 0,
            degenerates: 0,
            announced: 0,
            since_announced: HashSet::new(),
            summarized: 0,
            check: Check::default(),
            claim_noted: false,
            tool_loop: ToolLoopState::default(),
            last_result: Default::default(),
            failures: FailureLoopState::default(),
            failure_stop: false,
            invalid: Default::default(),
            in_flight: InFlight::default(),
            sent_len: 0,
            overflows: 0,
        }
    }

    fn push_turn(&self, turn: ChatTurn) {
        self.options.history.lock().unwrap_or_else(|e| e.into_inner()).push(turn);
    }

    /// Marv's notes go in as user turns, merged into a trailing one (a mid-turn compaction's note, the turn's own
    /// message): never two user turns in a row (#63 review).
    /// marv-rs: each is logged as a [`LoopEvent::Note`] too.
    fn push_note(&mut self, kind: NoteKind, text: &str) {
        crate::compact::push_user(&mut self.options.history.lock().unwrap_or_else(|e| e.into_inner()), text);
        self.emit(LoopEvent::Note { kind, text: text.to_string() });
    }

    fn push_result(&self, call: &ToolCall, text: &str) {
        self.push_turn(ChatTurn::Tool { call_id: call.id.clone(), name: call.name.clone(), text: text.to_string() });
    }

    fn aborted(&self) -> bool {
        self.options.cancel.is_cancelled()
    }

    /// The deadline passed and the person didn't stop the run themselves.
    fn timed_out(&self) -> bool {
        self.options.deadline.is_some_and(|at| std::time::Instant::now() >= at) && !self.user_cancel.is_cancelled()
    }

    /// What a call that won't run after a stop is answered: the time limit's text when that was the stop.
    fn stop_text(&self) -> &'static str {
        if self.timed_out() { not_run::TIME_LIMIT } else { not_run::ABORTED }
    }

    /// The wrap-up note, once, at the top of the first step within the margin of the deadline.
    fn warn_deadline(&mut self) {
        let Some(at) = self.options.deadline else { return };
        let left = at.saturating_duration_since(std::time::Instant::now());
        if !self.deadline_warned && left <= self.margin {
            self.deadline_warned = true;
            self.push_note(NoteKind::Deadline, &deadline_note(left));
        }
    }

    /// When a reply still streaming should be dropped for the wrap-up note: the start of the margin, while the note
    /// hasn't gone in, the reply has only reasoned so far, and it isn't the step limit's wrap-up (tools off already).
    fn wrap_up_at(&self, reply: &StepReply, wrap_up: bool) -> Option<std::time::Instant> {
        // No margin (a run with no time to speak of): the deadline itself is all there is.
        if wrap_up || self.deadline_warned || self.margin.is_zero() || !reply.only_reasoning_so_far() {
            return None;
        }
        self.options.deadline.and_then(|at| at.checked_sub(self.margin))
    }

    /// The margin began while the reply only reasoned: drop this request (and only it), put the wrap-up note in, and
    /// ask again. Nothing of the dropped reply reached the history, so the next request starts with the one before
    /// (plus the note).
    fn interrupt_for_deadline(&mut self, stream: EventStream, request: CancellationToken) {
        request.cancel();
        drop(stream);
        self.warn_deadline();
        self.phase = Phase::Request { tool_choice: ToolChoice::Auto, wrap_up: None };
    }

    fn emit(&mut self, event: LoopEvent) {
        self.queue.push_back(event);
    }

    fn finish(&mut self, reason: StopReason) {
        // A stop that only the deadline fired is the time limit, not the person.
        let reason = if reason == StopReason::Aborted && self.timed_out() {
            self.emit(LoopEvent::Error(TIME_LIMIT_MESSAGE.into()));
            StopReason::TimeLimit
        } else {
            reason
        };
        self.emit(LoopEvent::Done(reason));
        self.finished = true;
    }

    /// On to the next step (every `continue` of Marv's `for (step…)`).
    fn next_step(&mut self) {
        self.step += 1;
        self.phase = Phase::Top;
    }

    /// What the loop guards remember no longer holds: the person said something, a background subagent finished (it may
    /// have changed files), or the history was rewritten and the earlier results are gone from it. The same call is
    /// a new one then. A warning already given stands unless the person spoke ([`ToolLoopState::forgive`]).
    fn fresh_start(&mut self) {
        self.failures = FailureLoopState::default();
        self.last_result.clear();
        self.repeats.clear();
        self.read_pages.clear();
        self.tool_loop.forget_steps();
    }

    fn call_key(call: &ToolCall) -> (String, String) {
        let key = make_tool_key(&call.name, &call.arguments);
        (key.name, key.args)
    }

    /// Appends a call's result (in call order) and remembers it for tool-loop detection.
    fn answer(&mut self, call: &ToolCall, text: &str) {
        self.answer_with(call, text, "", true);
    }

    /// [`Self::answer`], with `footer` (the time left) after the text in the history only: the loop guards compare
    /// the tool's own text, which a ticking clock would make look new every time.
    /// `unchanged`: the call changed nothing for certain ([`failed_unchanged`]).
    fn answer_with(&mut self, call: &ToolCall, text: &str, footer: &str, unchanged: bool) {
        self.push_result(call, &format!("{text}{footer}"));
        self.last_result.insert(Self::call_key(call), result_hash(text));
        self.failures.record(&call.name, &call.arguments, text, unchanged);
        self.in_flight.answered += 1;
    }

    /// The next event, or `None` when the run is over.
    pub async fn next_event(&mut self) -> Option<LoopEvent> {
        loop {
            if let Some(event) = self.queue.pop_front() {
                return Some(event);
            }
            if self.finished {
                return None;
            }
            // With a deadline, the run's stop fires at it, whatever this transition is waiting for (a reply, a tool,
            // a hook): it then winds down as after ctrl+c, and `finish` names the time limit.
            match self.options.deadline {
                Some(at) if !self.options.cancel.is_cancelled() => {
                    let stop = self.options.cancel.clone();
                    let advance = self.advance();
                    tokio::pin!(advance);
                    tokio::select! {
                        biased;
                        () = &mut advance => {}
                        () = tokio::time::sleep_until(at.into()) => {
                            stop.cancel();
                            advance.await;
                        }
                    }
                }
                _ => self.advance().await,
            }
        }
    }

    /// One transition of the state machine.
    async fn advance(&mut self) {
        match std::mem::replace(&mut self.phase, Phase::Top) {
            Phase::Top => self.top().await,
            Phase::Request { tool_choice, wrap_up } => {
                // The lock is never held across an await: the adapter serializes the snapshot at once.
                if let Some(tools) = self.options.retool.as_ref().and_then(|retool| retool()) {
                    self.options.tools = tools;
                }
                let snapshot = self.options.history.lock().unwrap_or_else(|e| e.into_inner()).clone();
                self.sent_len = snapshot.len();
                let request = self.options.cancel.child_token();
                let options = StreamOptions {
                    system: Some(self.options.system.clone()),
                    tools: self.options.tools.clone(),
                    tool_choice,
                    cancel: request.clone(),
                    debug_raw: self.options.debug_raw,
                    // After a reply that reasoned until the output limit, the retry reasons less (the module doc).
                    effort_cap: match self.effort_drops {
                        0 => None,
                        1 => Some(CUT_OFF_RETRY_EFFORT),
                        _ => Some(CUT_OFF_LAST_RETRY_EFFORT),
                    },
                };
                // The host's permit first (a busy provider or machine makes the step wait here). A stop while it waits
                // goes on to the provider, which sends nothing for a stopped request and ends the stream.
                let permit = tokio::select! {
                    biased;
                    () = request.cancelled() => marv_core::permits::Permit::free(),
                    permit = self.options.permits.acquire(marv_core::permits::Need::ModelRequest {
                        provider: self.options.provider.name().to_string(),
                    }) => permit,
                };
                let stream = self.options.provider.stream(&snapshot, options);
                self.phase = Phase::Streaming { stream, reply: StepReply::default(), wrap_up, request, permit };
            }
            Phase::Streaming { mut stream, mut reply, wrap_up, request, permit } => {
                // The wrap-up time came while the reply has only reasoned: drop it and ask again with the note.
                let warn_at = self.wrap_up_at(&reply, wrap_up.is_some());
                if warn_at.is_some_and(|at| std::time::Instant::now() >= at) {
                    return self.interrupt_for_deadline(stream, request);
                }
                match next_provider_event(&mut stream, self.options.deadline, warn_at).await {
                    // The deadline came mid-reply: drop the request (a provider that doesn't watch the stop would
                    // otherwise keep the run going) and end with what streamed so far.
                    Next::Deadline => {
                        self.options.cancel.cancel();
                        drop(stream);
                        self.decide(reply, wrap_up);
                    }
                    Next::WrapUp => self.interrupt_for_deadline(stream, request),
                    Next::Event(Some(event)) => {
                        if let Some(out) = reply.apply(event) {
                            self.emit(out);
                        }
                        // A reply stuck repeating itself is stopped while it streams, not after it ran its course.
                        if reply.looped {
                            request.cancel();
                            self.decide(reply, wrap_up);
                        } else {
                            self.phase = Phase::Streaming { stream, reply, wrap_up, request, permit };
                        }
                    }
                    Next::Event(None) => self.decide(reply, wrap_up),
                }
            }
            Phase::Tools(mut tools) => {
                if !self.tools(&mut tools).await {
                    self.phase = Phase::Tools(tools);
                }
            }
            Phase::Full(runs) => {
                // A long turn can fill the context by itself: compaction can't wait for the next user
                // message. If it compacted, the history was swapped under this loop for the summary plus
                // a "continue" note (a fresh, valid history), and the next request simply starts from it.
                if let Some(on_full) = self.options.on_full.clone()
                    && on_full().await
                {
                    // A fresh history (the summary and a note): none of it was sent yet, and the pages read are gone.
                    self.sent_len = 0;
                    self.fresh_start();
                    self.emit(LoopEvent::Compacted);
                    if self.aborted() {
                        return self.finish(StopReason::Aborted);
                    }
                }
                self.phase = Phase::AfterStep(runs);
            }
            Phase::Overflow(message, wrap_up) => self.overflow(message, wrap_up).await,
            Phase::AfterStep(mut runs) => {
                // #327: a call that ends the turn (wake_me) stops it after this step, its checks done, with no further
                // request: there's nothing to do until the wake-up.
                let ends_turn = runs.iter().any(|r| r.ends_turn);
                // #321: the step's figures, after every result and before the checks' note (which merges into it).
                let images: Vec<marv_core::ImagePart> = runs.iter_mut().flat_map(|r| std::mem::take(&mut r.images)).collect();
                if !images.is_empty() {
                    let note = figures_note(&images);
                    crate::compact::push_user_with(
                        &mut self.options.history.lock().unwrap_or_else(|e| e.into_inner()),
                        &note,
                        images,
                    );
                    self.emit(LoopEvent::Note { kind: NoteKind::Figures, text: note });
                }
                if std::mem::take(&mut self.final_turn) {
                    self.push_note(NoteKind::ToolLoop, REPEATS_FINAL_NOTE);
                }
                self.quiet_calls += runs.len() as u32;
                self.checkpoint_done |= runs.iter().any(|r| !r.changed.is_empty());
                if let Some(after_step) = self.options.after_step.clone() {
                    let note = after_step(runs).await;
                    if self.aborted() {
                        return self.finish(StopReason::Aborted);
                    }
                    if let Some(note) = note {
                        self.push_note(NoteKind::AfterStep, &note);
                    }
                }
                if ends_turn {
                    return self.finish(StopReason::End);
                }
                self.answer_checkpoint();
                self.next_step();
            }
            Phase::WaitBackground => {
                if let Some(background) = self.options.background.clone() {
                    let cancel = self.options.cancel.clone();
                    tokio::select! {
                        () = background.wait() => {}
                        () = cancel.cancelled() => {}
                    }
                }
                if self.aborted() {
                    return self.finish(StopReason::Aborted);
                }
                if self.can_deliver() {
                    return self.next_step();
                }
                if self.waits_for_background() {
                    self.phase = Phase::WaitBackground;
                } else {
                    self.finish(StopReason::End);
                }
            }
        }
    }

    /// #319: whether a run about to end on a plain answer waits for background subagents instead: some still run,
    /// the run must wait for them (`wait_for_background`), and the step that reads their reports isn't at the limit.
    fn waits_for_background(&self) -> bool {
        self.options.wait_for_background
            && self.options.background.as_ref().is_some_and(|b| b.running() > 0)
            && !at_step_limit(self.step + 1, self.options.max_steps)
    }

    /// Whether a background subagent is at work: it may change files between two calls.
    fn others_work(&self) -> bool {
        self.options.background.as_ref().is_some_and(|b| b.running() > 0)
    }

    /// #289: the once-a-turn nudge to answer, after `answer_checkpoint` calls with no text to the user and no file
    /// changed.
    fn answer_checkpoint(&mut self) {
        let every = self.options.answer_checkpoint;
        if every > 0 && !self.checkpoint_done && self.quiet_calls >= every {
            self.checkpoint_done = true;
            self.push_note(NoteKind::AnswerCheckpoint, &answer_checkpoint_note(self.quiet_calls));
        }
    }

    /// The step limit guards against a model that never finishes. With `on_limit`, the user decides
    /// at each multiple whether it goes on. `max_steps` 0 (the guard off) never matches.
    async fn top(&mut self) {
        if self.timed_out() {
            return self.finish(StopReason::Aborted);
        }
        self.warn_deadline();
        if !at_step_limit(self.step, self.options.max_steps) {
            // The step boundary: the person's "send now" messages go in before this step's request. Only before an
            // ordinary request: at the limit they wait for a "continue", or go back to the person with the turn.
            self.deliver_sent_now();
            self.phase = Phase::Request { tool_choice: ToolChoice::Auto, wrap_up: None };
            return;
        }
        let answer = match self.options.on_limit.clone() {
            Some(on_limit) => Some(on_limit(self.step).await),
            None => None,
        };
        let continued = answer == Some(LimitAnswer::Continue);
        if answer.is_some() {
            self.emit(LoopEvent::StepLimit { steps: self.step, continued });
        }
        if self.aborted() {
            return self.finish(StopReason::Aborted);
        }
        if continued {
            // Including what was typed while the limit was asked.
            self.deliver_sent_now();
            self.phase = Phase::Request { tool_choice: ToolChoice::Auto, wrap_up: None };
            return;
        }
        let asked = answer == Some(LimitAnswer::Stop);
        let message = step_limit_message(self.step, asked);
        // #59: a hard stop first asks for a wrap-up, tools off (but still sent: the cache holds).
        if self.options.wrap_up_at_limit && !asked {
            self.push_note(NoteKind::StepLimit, STEP_LIMIT_NOTE);
            self.phase = Phase::Request { tool_choice: ToolChoice::None, wrap_up: Some(message) };
            return;
        }
        self.emit(LoopEvent::Error(message));
        self.finish(StopReason::MaxSteps);
    }

    /// The reply is in: what kind of step was it.
    fn decide(&mut self, mut reply: StepReply, wrap_up: Option<String>) {
        let aborted = self.aborted();
        // Every call needs an id of its own: results are matched to calls by id, by the API and by
        // the UI. Providers can repeat them (Ollama numbers each step's calls from call_0) or leave
        // them out, so fix them here, before the history (and anyone else) sees them.
        make_ids_unique(&mut reply.calls, &mut self.used_ids);
        if let Some(rewrite) = &self.options.rewrite_call {
            for call in &mut reply.calls {
                if let Some(rewritten) = rewrite(call) {
                    *call = rewritten;
                }
            }
        }
        let outcome = reply.outcome(aborted);
        // Marv #63: a request too long for the window. Checked before anything of the reply enters the history: it has
        // no text or calls, and any partial text is dropped as for a retry. The #59 wrap-up request too: it's sent
        // again, still the wrap-up, once the history fits.
        if let StepOutcome::Error(message) = &outcome
            && self.options.on_overflow.is_some()
            && marv_provider::errors::is_context_overflow(message)
        {
            self.phase = Phase::Overflow(message.clone(), wrap_up);
            return;
        }
        if let Some(message) = wrap_up {
            return self.wrap_up(reply, aborted, message);
        }
        self.overflows = 0;
        match outcome {
            // A reply stuck repeating itself (caught while it streamed, or at its end): it's dropped, so
            // none of it reaches the history (its tool calls never ran and aren't in it either), and the
            // model is told. Twice in a row ends the run.
            StepOutcome::TextLoop => {
                self.text_loops += 1;
                // Reasoning that went round in circles gets a second try, each with less effort, like one that ran
                // into the output limit.
                let reasoning = reply.looped_in_reasoning;
                let continued = self.text_loops == 1 || (reasoning && self.text_loops <= MAX_REASONING_LOOPS);
                self.emit(LoopEvent::TextLoop { continued });
                if !continued {
                    return self.finish(StopReason::Loop);
                }
                if reasoning {
                    self.effort_drops += 1;
                }
                self.push_note(NoteKind::TextLoop, if reasoning { REASONING_LOOP_NOTE } else { TEXT_LOOP_NOTE });
                self.next_step();
            }
            // The provider gave up on a reply that degenerated twice (#96): it was discarded, so nothing of it reaches
            // the history. Like a reasoning-only cut-off, the turn goes on with a note, a bounded number of times in a row.
            StepOutcome::Degenerate(message) => {
                self.degenerates += 1;
                if self.degenerates > MAX_DEGENERATE_RECOVERIES {
                    self.emit(LoopEvent::Error(message));
                    return self.finish(StopReason::Error);
                }
                self.emit(LoopEvent::Retry {
                    attempt: self.degenerates,
                    max: MAX_DEGENERATE_RECOVERIES,
                    message: "the reply degenerated again and was thrown away; Marv told the model and goes on".into(),
                    continued: false,
                    cause: marv_core::RetryCause::Degenerate { discarded: 0 },
                });
                self.push_note(NoteKind::Degenerate, DEGENERATE_NOTE);
                self.next_step();
            }
            // Nothing came back: no text (whitespace doesn't count) and nothing to run. Not after an
            // error, a cut-off or an interrupt. Nothing goes into the history for it, so a retry is the
            // same request (cached).
            StepOutcome::Empty => {
                let next = EmptyNext::for_count(self.empties);
                self.empties += 1;
                self.emit(LoopEvent::EmptyReply { next });
                match next {
                    EmptyNext::Retry => self.next_step(),
                    EmptyNext::Nudge => {
                        self.push_note(NoteKind::EmptyReply, EMPTY_REPLY_NOTE);
                        self.next_step();
                    }
                    EmptyNext::Stop => self.finish(StopReason::End),
                }
            }
            outcome => {
                self.empties = 0;
                if let Some(turn) = reply.assistant_turn() {
                    self.push_turn(turn);
                }
                if !reply.text.is_empty() {
                    self.emit(LoopEvent::Assistant { text: reply.text.clone() });
                }
                // #289: the user heard from the model: the answer checkpoint counts again from here.
                if !reply.text.trim().is_empty() {
                    self.quiet_calls = 0;
                }
                self.text_loops = 0;
                match outcome {
                    StepOutcome::Error(message) => {
                        self.emit(LoopEvent::Error(message));
                        self.finish(StopReason::Error);
                    }
                    StepOutcome::CutOff => self.cut_off(reply),
                    _ => {
                        self.cut_offs = 0;
                        self.effort_drops = 0;
                        self.degenerates = 0;
                        self.run_calls(reply, aborted);
                    }
                }
            }
        }
    }

    /// Marv #63: the request overflowed the window. The hook makes the history fit (or gives up); the same step is sent
    /// again, at most [`MAX_OVERFLOW_RECOVERIES`] times.
    async fn overflow(&mut self, message: String, wrap_up: Option<String>) {
        let attempt = self.overflows;
        self.emit(LoopEvent::Overflow { attempt });
        let Some(on_overflow) = self.options.on_overflow.clone() else {
            self.emit(LoopEvent::Error(message));
            return self.finish(StopReason::Error);
        };
        let outcome = on_overflow(message.clone(), attempt).await;
        if self.aborted() {
            return self.finish(StopReason::Aborted);
        }
        match outcome {
            OverflowOutcome::Recovered if attempt < MAX_OVERFLOW_RECOVERIES => {
                // The hook rewrote the history (as a mid-turn compaction does): none of it was carried by a request
                // that got through, so "send now" may join its last user turn until the resend below carries it.
                self.sent_len = 0;
                self.fresh_start();
                self.overflows += 1;
                let tool_choice = if wrap_up.is_some() { ToolChoice::None } else { ToolChoice::Auto };
                // The rewritten history may have lost the step limit's note: the wrap-up asks for it again.
                if wrap_up.is_some() {
                    let last = self.options.history.lock().unwrap_or_else(|e| e.into_inner()).last().cloned();
                    if !matches!(last, Some(ChatTurn::User { text, .. }) if text.ends_with(STEP_LIMIT_NOTE)) {
                        self.push_note(NoteKind::StepLimit, STEP_LIMIT_NOTE);
                    }
                }
                self.phase = Phase::Request { tool_choice, wrap_up };
            }
            // A hook that would go on past the cap: the provider's error stands.
            OverflowOutcome::Recovered => {
                self.emit(LoopEvent::Error(message));
                self.finish(StopReason::Error);
            }
            OverflowOutcome::Failed(text) => {
                self.emit(LoopEvent::Error(text));
                self.finish(StopReason::Error);
            }
            OverflowOutcome::Stopped => self.finish(StopReason::Aborted),
        }
    }

    /// Cut off at the output limit: whatever the reply was doing is unfinished, so its calls aren't
    /// run (a write_file whose content stops mid-line would break the file), and the model is told,
    /// so it can redo the work in smaller pieces. Two in a row end the run (a model stuck on a reply
    /// too big for the limit); after a step that finished, it may happen again (writing several big
    /// files in parts).
    fn cut_off(&mut self, reply: StepReply) {
        self.cut_offs += 1;
        // A reply that was all reasoning did nothing: up to MAX_REASONING_CUT_OFFS in a row get another try.
        let only_reasoning = reply.reasoned && reply.text.is_empty() && reply.calls.is_empty();
        let continued = self.cut_offs == 1 || (only_reasoning && self.cut_offs <= MAX_REASONING_CUT_OFFS);
        self.effort_drops = if only_reasoning && continued { (self.effort_drops + 1).max(self.cut_offs) } else { 0 };
        // The history first, so it's valid even if the consumer stops at one of the events below.
        for call in &reply.calls {
            self.push_result(call, not_run::CUT_OFF);
        }
        // With calls, their results say it; with none, the model is told directly.
        if continued && reply.calls.is_empty() {
            self.push_note(NoteKind::CutOff, reply.cut_off_note());
        }
        self.emit(LoopEvent::CutOff { continued });
        for call in reply.calls {
            self.emit(LoopEvent::ToolSkipped { call, output: not_run::CUT_OFF.into() });
        }
        if continued { self.next_step() } else { self.finish(StopReason::Length) }
    }

    /// Tool-loop detection, then the calls (or the end of the run, for a plain answer).
    fn run_calls(&mut self, reply: StepReply, aborted: bool) {
        let calls = reply.calls;
        let keys: Vec<ToolCallKey> = calls
            .iter()
            .map(|call| {
                let key = make_tool_key(&call.name, &call.arguments);
                let last = self.last_result.get(&Self::call_key(call)).map(|h| format!("{h:x}")).unwrap_or_default();
                ToolCallKey { args: format!("{}\u{0}{last}", key.args), name: key.name }
            })
            .collect();
        // Waiting isn't looping: what such a call returns changes with time, and so may what the others read.
        let waiting = calls.iter().any(|call| waits(&call.name, &call.arguments));
        if waiting {
            self.tool_loop.forget_steps();
        }
        // Nor is reading a file a background subagent may be changing: it runs, and its result is judged.
        let watching = self.others_work() && calls.iter().all(|call| only_reads(&[&call.name]));
        let hit = !aborted && !calls.is_empty() && !waiting && !watching && tool_loop_detected(&mut self.tool_loop, keys.clone());
        // The first time every call is answered with the note (showing the call) instead of running; after the
        // warning, with the final-turn note; after that the turn stops, every call answered (the history must be
        // valid) with what happened (Marv: the cut-off text, which misled the model).
        if hit {
            // A loop that only reads costs a step and changes nothing: warned about longer before it can end the run.
            let names: Vec<&str> = calls.iter().map(|c| c.name.as_str()).collect();
            let verdict = if only_reads(&names) { self.tool_loop.escalate_read_only() } else { self.tool_loop.escalate() };
            let outputs: Vec<String> = calls
                .iter()
                .zip(&keys)
                .map(|(call, key)| match verdict {
                    LoopVerdict::Warn => tool_loop_note(self.tool_loop.times(key), &call.name, &call.arguments),
                    LoopVerdict::FinalChance => tool_loop_final_note(self.tool_loop.times(key), &call.name, &call.arguments),
                    LoopVerdict::Stop => not_run::TOOL_LOOP.to_string(),
                })
                .collect();
            for (call, output) in calls.iter().zip(&outputs) {
                self.push_result(call, output);
            }
            let continued = verdict != LoopVerdict::Stop;
            self.emit(LoopEvent::ToolLoop { continued });
            if let Some(first) = outputs.first() {
                self.emit(LoopEvent::Note { kind: NoteKind::ToolLoop, text: first.clone() });
            }
            for (call, output) in calls.into_iter().zip(outputs) {
                self.emit(LoopEvent::ToolSkipped { call, output });
            }
            return if continued { self.next_step() } else { self.finish(StopReason::Loop) };
        }
        if calls.is_empty() {
            // "Send now": a message that came while this reply streamed is read by one more step, rather than left
            // for after the turn. It's what the person said last, so it goes ahead of #90's "continue".
            // Not when the next step is at the step limit: then the turn ends and they go back to the person.
            if !aborted && self.can_deliver() && !at_step_limit(self.step + 1, self.options.max_steps) {
                return self.next_step();
            }
            // A reply that summarizes the conversation unasked (a compaction summary's shape, nothing compacted)
            // ends the run halfway too: up to MAX_SELF_SUMMARY_CONTINUES times a turn, say so and go on. Logged as an
            // announced step (the same kind of rescue; no new event for the clients to learn).
            if !aborted && summarizes_itself(&reply.text) {
                let continued = self.summarized < MAX_SELF_SUMMARY_CONTINUES;
                self.summarized += 1;
                self.emit(LoopEvent::AnnouncedStep { continued });
                if continued {
                    self.push_note(NoteKind::SelfSummary, SELF_SUMMARY_NOTE);
                    return self.next_step();
                }
                // Past the limit it ends the run: not also an announced step ("Let me work through…" reads as one).
                return self.finish(StopReason::End);
            }
            // #90: a plain answer that announces its next step ("Now checking issue #7 before
            // commenting:") is how a turn dies halfway. Say "continue" like a user would; a second announcement
            // with no real work since just ends the run, still logged.
            if !aborted && announces_next_step(&reply.text) {
                let continued = self.announced == 0
                    || (self.announced < MAX_ANNOUNCED_CONTINUES && self.since_announced.len() >= TOOL_LOOP_PROGRESS);
                self.emit(LoopEvent::AnnouncedStep { continued });
                if continued {
                    self.announced += 1;
                    self.since_announced.clear();
                    self.push_note(NoteKind::AnnouncedStep, ANNOUNCED_STEP_NOTE);
                    return self.next_step();
                }
            }
            // "All tests pass" with nothing run since this turn's last change, or after a run that failed: once per
            // turn, ask for the run or a plain "not run" (`crate::claims`).
            if !aborted
                && !self.claim_noted
                && let Some(note) = self.check.note()
                && claims_a_passing_check(&reply.text)
            {
                self.claim_noted = true;
                self.push_note(NoteKind::UncheckedClaim, &note);
                return self.next_step();
            }
            // #319: `marv -p` doesn't end while its background subagents run: their reports are read first.
            if !aborted && self.waits_for_background() {
                self.phase = Phase::WaitBackground;
                return;
            }
            return self.finish(if aborted { StopReason::Aborted } else { StopReason::End });
        }
        let runner = &self.options.runner;
        let groups = call_groups(&calls, |call| runner.concurrent(call));
        // Every call must get a result, even after an interrupt or a "no": a request with an
        // unanswered tool call is rejected by the API. `Drop` covers a consumer that stops.
        self.in_flight = InFlight { calls, answered: 0 };
        self.phase = Phase::Tools(Tools { groups, next_group: 0, group: None, declined: false, runs: Vec::new(), repeated: 0 });
    }

    /// #59: the wrap-up reply at a hard step limit. Whatever it says goes in; any call it makes
    /// anyway is answered without running. The run still ends `MaxSteps`.
    fn wrap_up(&mut self, reply: StepReply, aborted: bool, message: String) {
        if reply.outcome(aborted) != StepOutcome::TextLoop {
            if let Some(turn) = reply.assistant_turn() {
                self.push_turn(turn);
            }
            for call in &reply.calls {
                self.push_result(call, not_run::STEP_LIMIT);
            }
            if !reply.text.is_empty() {
                self.emit(LoopEvent::Assistant { text: reply.text.clone() });
            }
            for call in reply.calls {
                self.emit(LoopEvent::ToolSkipped { call, output: not_run::STEP_LIMIT.into() });
            }
        }
        if aborted {
            return self.finish(StopReason::Aborted);
        }
        if let Some(error) = reply.error {
            self.emit(LoopEvent::Error(error));
        }
        self.emit(LoopEvent::Error(message));
        self.finish(StopReason::MaxSteps);
    }

    /// "Send now": appends the person's waiting messages as user messages, if the history is at a step boundary
    /// (every call answered: never between a call and its result), and says so. True when any went in. Not while
    /// the run is being stopped: they stay waiting, and the session hands them back.
    /// #319: background subagents' reports go in the same way, after the person's words (theirs come first: what the
    /// person said is what the model should weigh first), each logged as a `BackgroundAgent` note.
    fn deliver_sent_now(&mut self) -> bool {
        if !self.can_deliver() {
            return false;
        }
        let (texts, reports) = {
            let mut history = self.options.history.lock().unwrap_or_else(|e| e.into_inner());
            let texts = self.options.send_now.as_ref().map(SendNow::take).unwrap_or_default();
            let reports = self.options.background.as_ref().map(|b| b.take()).unwrap_or_default();
            let joined = texts.iter().chain(&reports).cloned().collect::<Vec<_>>().join("\n\n");
            // Never two user turns in a row: a user turn that no request has carried yet (the turn's own message, a
            // check's note, a nudge) takes the person's words after a blank line. One already sent is never rewritten.
            match history.last_mut() {
                Some(ChatTurn::User { text, .. }) => {
                    text.push_str("\n\n");
                    text.push_str(&joined);
                }
                _ => history.push(ChatTurn::user(joined)),
            }
            (texts, reports)
        };
        self.fresh_start();
        if !texts.is_empty() {
            self.tool_loop.forgive();
        }
        for text in texts {
            self.emit(LoopEvent::SentNow { text });
        }
        for text in reports {
            self.emit(LoopEvent::Note { kind: NoteKind::BackgroundAgent, text });
        }
        true
    }

    /// Whether waiting "send now" messages can go in now: some wait, the run isn't being stopped, every call has its
    /// result ([`at_step_boundary`]), and the history doesn't end with a user turn a request already carried (the
    /// same request again after an empty reply: appending would make two user turns in a row, rewriting it would
    /// break the cache). Then they wait for the next boundary.
    fn can_deliver(&self) -> bool {
        let person = self.options.send_now.as_ref().is_some_and(|q| !q.is_empty());
        let reports = self.options.background.as_ref().is_some_and(|b| !b.is_empty());
        if !(person || reports) || self.aborted() {
            return false;
        }
        let history = self.options.history.lock().unwrap_or_else(|e| e.into_inner());
        let sent_user = matches!(history.last(), Some(ChatTurn::User { .. })) && history.len() <= self.sent_len;
        at_step_boundary(&history) && !sent_user
    }

    /// One transition of running the step's calls. True when they're all answered and the phase moved on.
    async fn tools(&mut self, tools: &mut Tools) -> bool {
        // The abort first: Esc declines what's waiting *and* aborts, and that's an interrupt, not a "no".
        let stopped = if self.aborted() {
            Some(self.stop_text())
        } else if tools.declined {
            Some(not_run::DECLINED)
        } else if self.failure_stop {
            Some(not_run::TOOL_LOOP)
        } else {
            None
        };
        let limit = self.options.max_parallel.max(1);
        let Some(group) = tools.group.as_mut() else {
            let Some(range) = tools.groups.get(tools.next_group).cloned() else {
                return self.tools_done(tools);
            };
            tools.next_group += 1;
            if let Some(output) = stopped {
                let calls = self.in_flight.calls[range].to_vec();
                for call in &calls {
                    self.answer(call, output);
                }
                for call in calls {
                    self.emit(LoopEvent::ToolSkipped { call, output: output.into() });
                }
                return false;
            }
            let mut group = Group::new(range);
            group.start_more(limit, &self.in_flight.calls, None);
            tools.group = Some(group);
            return false;
        };
        // Its ToolStart was delivered: now it runs. A consumer that stopped at it (it failed, or the
        // user quit) never sees a tool run that it can't show or stop.
        if let Some(k) = group.announced.take() {
            let call = self.in_flight.calls[group.range.start + k].clone();
            // #81: a command that keeps failing the same way isn't run again: the note the first time, the final
            // turn the next, then the end of the run (the tool-loop guard's escalation, shared).
            if let Some((count, shown)) = self.failures.repeated(&call.name, &call.arguments) {
                let verdict = self.tool_loop.escalate();
                let continued = verdict != LoopVerdict::Stop;
                self.failure_stop |= !continued;
                self.emit(LoopEvent::ToolLoop { continued });
                let mut note = failing_command_note(count, &shown);
                if verdict == LoopVerdict::FinalChance {
                    note = format!("{note} {FINAL_TURN_NOTE}");
                }
                self.emit(LoopEvent::Note { kind: NoteKind::ToolLoop, text: note.clone() });
                let run = not_run_record(&call, &note);
                group.running.push(Box::pin(async move { (k, Ok(run)) }));
            } else {
                let runner = self.options.runner.clone();
                let cancel = self.options.cancel.clone();
                // #267: an identical call that failed validation before still goes to the runner (validating is all
                // it does, and if the call passes now it should run), but the same refusal again is answered with
                // the direct note: the arguments are what's wrong, and another identical try won't change that.
                let refused_before = self.invalid.get(&Self::call_key(&call)).cloned();
                // marv-rs: the same truncated read again reads on: the runner gets the call with the next page's
                // offset (the history keeps the model's own bytes), and the result says so.
                let mut call = call;
                let read_on = self.read_pages.next(&call.name, &call.arguments).and_then(|offset| {
                    let arguments = with_offset(&call.arguments, offset)?;
                    call.arguments.clone_from(&arguments);
                    group.read_on.insert(k, arguments);
                    Some(read_on_note(offset))
                });
                if let Some(note) = &read_on {
                    self.emit(LoopEvent::Note { kind: NoteKind::ReadOn, text: note.trim_end().to_string() });
                }
                group.running.push(Box::pin(async move {
                    let mut result = runner.run(call, cancel).await;
                    if let Ok(run) = &mut result {
                        if run.invalid.is_some() && run.invalid == refused_before {
                            run.result.output = refused_call_note(run.invalid.as_deref().unwrap_or_default());
                        } else if let Some(note) = read_on
                            && run.invalid.is_none()
                            && !run.result.is_error
                        {
                            run.result.output = format!("{note}{}", run.result.output);
                        }
                    }
                    (k, result)
                }));
            }
            // Polled once right away, so whatever the tool does first (asking for approval, say)
            // happens before the next call is considered.
            if let Some(Some((k, result))) = group.running.next().now_or_never() {
                Self::settle(group, k, result, &self.in_flight.calls, &mut tools.declined, limit, stopped);
            }
            return false;
        }
        if group.done() {
            let group = tools.group.take().expect("a group is running");
            // In call order, whatever order they finished in (prompt cache).
            for (k, run) in group.results.into_iter().enumerate() {
                let run = run.expect("every call of a finished group is settled");
                let call = self.in_flight.calls[group.range.start + k].clone();
                if let Some(reason) = &run.invalid {
                    self.invalid.insert(Self::call_key(&call), reason.clone());
                }
                let ran = run.result.summary.as_deref() != Some("not run") && !run.declined;
                let unchanged = failed_unchanged(&call.name, run.invalid.is_some(), run.result.is_error, &run.changed);
                let repeat = if ran {
                    // A read that went on to another page is that page's: a loop over a file's pages returned something
                    // else than last time at every step, and nothing noticed it.
                    let arguments = group.read_on.get(&k).unwrap_or(&call.arguments);
                    self.repeats.record(&call.name, arguments, &run.result.output, run.result.is_error, unchanged)
                } else {
                    None
                };
                // Progress for the tool-loop guard: a call that ran and succeeded (not a guard's "not run" note), and
                // that didn't only return what it had returned before.
                if run.invalid.is_none()
                    && repeat.is_none()
                    && !run.result.is_error
                    && !run.declined
                    && run.result.summary.as_deref() != Some("not run")
                {
                    let key = make_tool_key(&call.name, &call.arguments);
                    if self.announced > 0 && self.since_announced.len() < TOOL_LOOP_PROGRESS {
                        self.since_announced.insert(key.clone());
                    }
                    self.tool_loop.progressed(key);
                }
                if ran {
                    self.read_pages.record(&call.name, &call.arguments, &run.result.output);
                    // A command that ran checks whatever it checked; a change after it is unchecked again.
                    if run.invalid.is_none() {
                        if self.options.runner.kind(&call) == ToolKind::Execute {
                            self.check.after_command(&call.name, &call.arguments, &run.result.output, run.result.is_error);
                        } else if !run.changed.is_empty() {
                            self.check = Check::Unchecked;
                        }
                    }
                }
                let footer = time_left_note(self.options.deadline);
                // After the tool's own text, in the history only (like the footer): the guards compare that text.
                let note = repeat.as_ref().map(|r| format!("\n\n{}", r.note)).unwrap_or_default();
                self.answer_with(&call, &run.result.output, &format!("{note}{footer}"), unchanged);
                if let Some(repeat) = repeat {
                    tools.repeated += usize::from(repeat.looping);
                    self.emit(LoopEvent::Note { kind: NoteKind::ToolLoop, text: repeat.note });
                }
                if !footer.is_empty() {
                    self.emit(LoopEvent::Note { kind: NoteKind::TimeLeft, text: footer.trim().to_string() });
                }
                tools.runs.push(run);
            }
            return false;
        }
        if let Some(event) = group.ready.pop_front() {
            let calls = &self.in_flight.calls;
            let event = match event {
                GroupEvent::Start(k) => match stopped {
                    // Reserved before the interrupt or the "no", but not shown yet: answer it instead
                    // (no ToolStart after either), and let the rest follow.
                    Some(output) => {
                        group.active -= 1;
                        group.settled += 1;
                        let call = calls[group.range.start + k].clone();
                        group.results[k] = Some(not_run_record(&call, output));
                        group.start_more(limit, calls, stopped);
                        LoopEvent::ToolSkipped { call, output: output.into() }
                    }
                    None => {
                        group.announced = Some(k);
                        let call = calls[group.range.start + k].clone();
                        LoopEvent::ToolStart { label: label_of(&call), call }
                    }
                },
                GroupEvent::End(k) => LoopEvent::ToolEnd {
                    call: calls[group.range.start + k].clone(),
                    run: group.results[k].clone().expect("an ended call has its result"),
                },
                GroupEvent::Skip(k) => LoopEvent::ToolSkipped {
                    call: calls[group.range.start + k].clone(),
                    output: group.results[k].as_ref().map(|r| r.result.output.clone()).unwrap_or_default(),
                },
            };
            self.emit(event);
            return false;
        }
        // Nothing to report yet: wait for a running call.
        if let Some((k, result)) = group.running.next().await {
            Self::settle(group, k, result, &self.in_flight.calls, &mut tools.declined, limit, stopped);
        }
        false
    }

    /// A call finished: record it, report it, and give its slot to the next one.
    fn settle(
        group: &mut Group,
        k: usize,
        result: Result<ToolRun, MarvError>,
        calls: &[ToolCall],
        declined: &mut bool,
        limit: usize,
        stopped: Option<&'static str>,
    ) {
        let call = &calls[group.range.start + k];
        // A tool that fails becomes an error result, and the run goes on.
        let run = result.unwrap_or_else(|err| {
            ToolRun::new(
                ToolResult { output: format!("{} failed: {err}", call.name), summary: Some("error".into()), is_error: true },
                call.name.clone(),
            )
        });
        group.active -= 1;
        group.settled += 1;
        *declined |= run.declined;
        group.results[k] = Some(run);
        group.ready.push_back(GroupEvent::End(k));
        // A "no" from this call stops what's queued behind it.
        let stopped = stopped.or_else(|| declined.then_some(not_run::DECLINED));
        group.start_more(limit, calls, stopped);
    }

    /// Every call of the step is answered.
    fn tools_done(&mut self, tools: &mut Tools) -> bool {
        self.in_flight = InFlight::default();
        if self.aborted() {
            self.finish(StopReason::Aborted);
        } else if tools.declined {
            // The user said no: stop here and let them say what to do instead.
            self.finish(StopReason::Declined);
        } else if self.failure_stop {
            self.finish(StopReason::Loop);
        } else {
            // A step that only repeated earlier results. The calls ran (each result says it's the same again), and
            // changed nothing, so it's escalated like a loop of reads.
            // Only when nothing new came back since the last such step: else it's a look between other
            // work, and its result said so already.
            if tools.repeated > 0 && tools.repeated == tools.runs.len() && !self.repeats.take_news() {
                let verdict = self.tool_loop.escalate_read_only();
                self.emit(LoopEvent::ToolLoop { continued: verdict != LoopVerdict::Stop });
                match verdict {
                    LoopVerdict::Warn => {}
                    LoopVerdict::FinalChance => self.final_turn = true,
                    LoopVerdict::Stop => {
                        self.finish(StopReason::Loop);
                        return true;
                    }
                }
            }
            self.phase = Phase::Full(std::mem::take(&mut tools.runs));
        }
        true
    }
}

/// What came first while a reply streams.
enum Next {
    Event(Option<ProviderEvent>),
    /// The run's deadline.
    Deadline,
    /// The start of the wrap-up margin, for a reply that has only reasoned ([`LoopState::wrap_up_at`]).
    WrapUp,
}

/// The provider's next event, or the deadline or the wrap-up time, whichever comes first.
async fn next_provider_event(
    stream: &mut EventStream,
    deadline: Option<std::time::Instant>,
    wrap_up: Option<std::time::Instant>,
) -> Next {
    let until = |at: Option<std::time::Instant>| async move {
        match at {
            Some(at) => tokio::time::sleep_until(at.into()).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        event = stream.next() => Next::Event(event),
        () = until(deadline) => Next::Deadline,
        () = until(wrap_up) => Next::WrapUp,
    }
}

impl Drop for LoopState {
    /// The consumer stopped mid-tools (it dropped the stream): the calls without a result would
    /// leave the history invalid and the API would reject every request from now on. A call of the running group that
    /// had finished keeps its output (a subagent's report, a command that did run).
    fn drop(&mut self) {
        let InFlight { calls, answered } = std::mem::take(&mut self.in_flight);
        let text = self.stop_text();
        let mut finished: HashMap<usize, String> = HashMap::new();
        if let Phase::Tools(Tools { group: Some(group), .. }) = &mut self.phase {
            for (k, run) in group.results.iter_mut().enumerate() {
                if let Some(run) = run.take() {
                    finished.insert(group.range.start + k, run.result.output);
                }
            }
        }
        for (i, call) in calls.into_iter().enumerate().skip(answered) {
            let text = finished.remove(&i).unwrap_or_else(|| text.into());
            self.push_turn(ChatTurn::Tool { call_id: call.id, name: call.name, text });
        }
    }
}

/// Runs the agent loop: one stream of [`LoopEvent`]s per turn, ending after a `Done`. Pull-based:
/// nothing happens (no request, no tool) until the consumer asks for the next event, and dropping
/// the stream answers every call still without a result.
pub fn run_agent(options: AgentOptions) -> impl Stream<Item = LoopEvent> + Send {
    futures::stream::unfold(LoopState::new(options), |mut state| async move {
        let event = state.next_event().await?;
        Some((event, state))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, path: &str) -> ToolCall {
        ToolCall { id: id.into(), name: "read_file".into(), arguments: format!(r#"{{"path":"{path}"}}"#) }
    }

    // Ported from tests/agent.test.ts.

    #[test]
    fn answer_all_calls_gives_waiting_calls_a_not_run_result() {
        let history = vec![
            ChatTurn::user("go"),
            ChatTurn::Assistant { text: "".into(), tool_calls: vec![call("c1", "a.ts"), call("c2", "b.ts")], reasoning: None },
            ChatTurn::Tool { call_id: "c1".into(), name: "read_file".into(), text: "a".into() },
        ];
        let answered = answer_all_calls(&history);
        assert_eq!(answered[..3], history[..]);
        assert!(matches!(&answered[3], ChatTurn::Tool { call_id, text, .. } if call_id == "c2" && text.contains("Interrupted")));
        assert_eq!(answered.len(), 4);
        let done = vec![ChatTurn::user("hi"), ChatTurn::Assistant { text: "hello".into(), tool_calls: vec![], reasoning: None }];
        assert_eq!(answer_all_calls(&done), done);
    }

    // #202: a mid-turn save gives each waiting call its own text, in call order.
    #[test]
    fn answer_all_calls_with_gives_each_waiting_call_its_own_result() {
        let history = vec![
            ChatTurn::user("go"),
            ChatTurn::Assistant { text: "".into(), tool_calls: vec![call("c1", "a.ts"), call("c2", "b.ts")], reasoning: None },
        ];
        let answered = answer_all_calls_with(&history, |c| if c.id == "c1" { "contents".into() } else { not_run::QUIT.into() });
        let texts: Vec<&str> = answered[2..]
            .iter()
            .map(|t| match t {
                ChatTurn::Tool { text, .. } => text.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(texts, ["contents", not_run::QUIT]);
    }

    #[test]
    fn tool_call_ids_are_made_unique_across_the_conversation() {
        // A resumed session already used call_0_1; Ollama numbers each step's calls from call_0.
        let history = vec![ChatTurn::Assistant { text: "".into(), tool_calls: vec![call("call_0_1", "x")], reasoning: None }];
        let mut used = used_ids(&history);
        let mut step1 = vec![call("call_0", "a.ts"), call("call_0", "b.ts"), call("", "c.ts")];
        make_ids_unique(&mut step1, &mut used);
        let mut step2 = vec![call("call_0", "d.ts")];
        make_ids_unique(&mut step2, &mut used);
        let ids: Vec<_> = step1.iter().chain(&step2).map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["call_0", "call_0_2", "call_1", "call_0_3"]);
    }

    #[test]
    fn labels_before_a_call_runs() {
        assert_eq!(label_of(&call("c", "src/app.ts")), "src/app.ts");
        let agent = ToolCall {
            id: "c".into(),
            name: "agent".into(),
            arguments: r#"{"type":"explore","description":"Find the config"}"#.into(),
        };
        assert_eq!(label_of(&agent), "explore · Find the config");
        let untyped = ToolCall { arguments: r#"{"description":"x"}"#.into(), ..agent.clone() };
        assert_eq!(label_of(&untyped), "general-purpose · x");
        let bad = ToolCall { arguments: "not json".into(), ..agent };
        assert_eq!(label_of(&bad), "not json");
    }

    #[test]
    fn agent_args_reads_only_objects() {
        assert_eq!(
            agent_args(r#"{"prompt":"p","type":"explore","description":"d","isolation":"worktree"}"#),
            AgentArgs { prompt: "p".into(), kind: "explore".into(), description: "d".into(), isolation: Some("worktree".into()) }
        );
        for junk in ["null", "[]", "3", "nope"] {
            assert_eq!(
                agent_args(junk),
                AgentArgs { prompt: "".into(), kind: "general-purpose".into(), description: "".into(), isolation: None }
            );
        }
    }

    #[test]
    fn concurrent_calls_group_and_anything_else_is_a_barrier() {
        let calls: Vec<ToolCall> = ["read_file", "grep", "write_file", "glob", "read_file", "bash"]
            .iter()
            .map(|n| ToolCall { id: "".into(), name: (*n).into(), arguments: "{}".into() })
            .collect();
        let reads = |c: &ToolCall| matches!(c.name.as_str(), "read_file" | "grep" | "glob");
        assert_eq!(call_groups(&calls, reads), vec![0..2, 2..3, 3..5, 5..6]);
    }

    #[test]
    fn step_limit_arithmetic_and_messages() {
        assert!(!at_step_limit(0, 25));
        assert!(at_step_limit(25, 25) && at_step_limit(50, 25));
        assert!(!at_step_limit(25, 0), "0 turns the limit off");
        assert!(step_limit_message(25, true).contains("as you asked"));
        assert!(step_limit_message(25, false).starts_with("Stopped after 25 steps without a final answer."));
    }

    #[test]
    fn empty_replies_retry_then_nudge_then_stop() {
        assert_eq!(
            [0, 1, 2, 3].map(EmptyNext::for_count),
            [EmptyNext::Retry, EmptyNext::Nudge, EmptyNext::Stop, EmptyNext::Stop]
        );
    }

    fn fold(events: Vec<ProviderEvent>) -> (StepReply, Vec<LoopEvent>) {
        let mut reply = StepReply::default();
        let mut out = Vec::new();
        for event in events {
            out.extend(reply.apply(event));
            if reply.looped {
                break;
            }
        }
        (reply, out)
    }

    #[test]
    fn a_discard_resets_the_steps_text_and_calls_before_the_error() {
        // #96: the second degenerate reply.
        let (reply, events) = fold(vec![
            ProviderEvent::ThinkingDelta("\n\n".into()),
            ProviderEvent::TextDelta("Half".into()),
            ProviderEvent::ToolCall(call("c1", "a")),
            ProviderEvent::Discard { cause: marv_core::RetryCause::Degenerate { discarded: 6 } },
            ProviderEvent::Error("degenerated again".into()),
        ]);
        assert_eq!(reply.text, "");
        assert!(reply.calls.is_empty());
        assert!(events.iter().any(|e| matches!(e, LoopEvent::Discarded { .. })));
        // marv-rs: the loop goes on past it (a bounded number of times); an interrupt is still an error.
        assert_eq!(reply.outcome(false), StepOutcome::Degenerate("degenerated again".into()));
        assert_eq!(reply.outcome(true), StepOutcome::Error("degenerated again".into()));
    }

    #[test]
    fn a_retry_resets_the_steps_text_and_calls() {
        let (reply, events) = fold(vec![
            ProviderEvent::TextDelta("Half".into()),
            ProviderEvent::ToolCall(call("c1", "a")),
            ProviderEvent::Retry { attempt: 1, max: 2, message: "retrying".into(), continued: false, cause: Default::default() },
            ProviderEvent::TextDelta("Whole".into()),
            ProviderEvent::Done { reason: Some("stop".into()) },
        ]);
        assert_eq!(reply.text, "Whole");
        assert!(reply.calls.is_empty());
        assert!(matches!(events[1], LoopEvent::Retry { attempt: 1, continued: false, .. }));
        assert_eq!(reply.outcome(false), StepOutcome::Answer);
    }

    #[test]
    fn a_text_loop_is_stopped_while_streaming() {
        let deltas = (0..100).map(|_| ProviderEvent::TextDelta("Fix the test scripts now. ".into()));
        let (reply, events) = fold(deltas.chain([ProviderEvent::ToolCall(call("c", "a"))]).collect());
        assert!(reply.looped);
        assert!(reply.calls.is_empty(), "the rest of the stream isn't read");
        assert!(events.len() < 100);
        assert_eq!(reply.outcome(false), StepOutcome::TextLoop);
    }

    #[test]
    fn outcomes_empty_error_cut_off_tools() {
        let empty = fold(vec![
            ProviderEvent::ThinkingDelta("hm".into()),
            ProviderEvent::TextDelta("  ".into()),
            ProviderEvent::Done { reason: None },
        ])
        .0;
        assert_eq!(empty.outcome(false), StepOutcome::Empty);
        assert_ne!(empty.outcome(true), StepOutcome::Empty, "not after an interrupt");
        assert_eq!(empty.assistant_turn(), Some(ChatTurn::Assistant { text: "  ".into(), tool_calls: vec![], reasoning: None }));
        let failed = fold(vec![ProviderEvent::Error("boom".into())]).0;
        assert_eq!(failed.outcome(false), StepOutcome::Error("boom".into()));
        let cut = fold(vec![ProviderEvent::ThinkingDelta("hm".into()), ProviderEvent::Done { reason: Some("length".into()) }]).0;
        assert_eq!(cut.outcome(false), StepOutcome::CutOff);
        assert_eq!(cut.cut_off_note(), CUT_OFF_REASONING_NOTE);
        let tools =
            fold(vec![ProviderEvent::ToolCall(call("c", "a")), ProviderEvent::Done { reason: Some("tool_calls".into()) }]).0;
        assert_eq!(tools.outcome(false), StepOutcome::Tools);
    }

    #[test]
    fn reasoning_is_kept_on_the_assistant_turn() {
        let reasoning = Reasoning(serde_json::json!([{"type": "reasoning.text"}]));
        let (reply, _) = fold(vec![ProviderEvent::TextDelta("ok".into()), ProviderEvent::Reasoning(reasoning.clone())]);
        assert_eq!(
            reply.assistant_turn(),
            Some(ChatTurn::Assistant { text: "ok".into(), tool_calls: vec![], reasoning: Some(reasoning) })
        );
    }

    #[test]
    fn dropping_the_loop_mid_tools_answers_the_rest() {
        struct NoTools;
        #[async_trait]
        impl ToolRunner for NoTools {
            fn kind(&self, _call: &ToolCall) -> ToolKind {
                ToolKind::Read
            }
            async fn run(&self, _call: ToolCall, _cancel: CancellationToken) -> Result<ToolRun, MarvError> {
                unreachable!()
            }
        }
        let history: History = Arc::new(Mutex::new(vec![]));
        let provider = Arc::new(crate::testing::ScriptedProvider::new(vec![]));
        let mut state = LoopState::new(AgentOptions::new(
            provider,
            history.clone(),
            "S".into(),
            vec![],
            Arc::new(NoTools),
            CancellationToken::new(),
        ));
        state.in_flight = InFlight { calls: vec![call("c1", "a"), call("c2", "b")], answered: 1 };
        drop(state);
        let history = history.lock().unwrap();
        assert!(matches!(&history[..], [ChatTurn::Tool { call_id, text, .. }] if call_id == "c2" && text == not_run::ABORTED));
    }

    #[test]
    fn tool_loop_note_counts_the_repeats() {
        assert!(
            tool_loop_note(4, "read_file", "{}")
                .starts_with("Marv: you have made this exact call 4 times since anything changed")
        );
    }

    #[test]
    fn tool_loop_note_shows_the_exact_call_and_what_it_lacks() {
        // TB 0.15.0: the model meant to pass offset=401 and kept sending only the path.
        let note = tool_loop_note(3, "read_file", r#"{"path": "src/app.py"}"#);
        assert!(note.contains(r#"`read_file {"path": "src/app.py"}`"#), "{note}");
        assert!(note.contains("You sent no offset") && note.contains("pass offset"), "{note}");
        // With an offset there's nothing to point out.
        let paged = tool_loop_note(3, "read_file", r#"{"path": "a", "offset": 401}"#);
        assert!(!paged.contains("no offset"), "{paged}");
        assert!(!tool_loop_note(3, "grep", r#"{"pattern": "x"}"#).contains("offset"));
        // Long arguments are cut, on a char boundary.
        let long = format!(r#"{{"command": "{}"}}"#, "é".repeat(1000));
        let note = tool_loop_note(3, "bash", &long);
        assert!(note.contains("…`") && note.len() < 1000, "{}", note.len());
        let last = tool_loop_final_note(5, "read_file", r#"{"path": "a"}"#);
        assert!(last.starts_with("Marv: not run.") && last.contains("final turn") && last.contains("no offset"), "{last}");
    }

    // The loop itself, against the scripted provider and a fake runner (tests/agent.test.ts).

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use crate::testing::ScriptedProvider;
    use futures::StreamExt;

    type RunFn = Arc<dyn Fn(ToolCall, CancellationToken) -> BoxFuture<'static, Result<ToolRun, MarvError>> + Send + Sync>;

    /// A runner that runs `run`; `parallel` says which calls go together (Marv's `isParallel`, default none).
    struct FakeRunner {
        run: RunFn,
        parallel: fn(&ToolCall) -> bool,
    }

    #[async_trait]
    impl ToolRunner for FakeRunner {
        fn kind(&self, call: &ToolCall) -> ToolKind {
            if call.name == "write_file" { ToolKind::Write } else { ToolKind::Read }
        }
        fn concurrent(&self, call: &ToolCall) -> bool {
            (self.parallel)(call)
        }
        async fn run(&self, call: ToolCall, cancel: CancellationToken) -> Result<ToolRun, MarvError> {
            (self.run)(call, cancel).await
        }
    }

    fn specs() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({"type": "object"}),
        }]
    }
    fn say(text: &str) -> Vec<ProviderEvent> {
        vec![ProviderEvent::TextDelta(text.into()), ProviderEvent::Done { reason: Some("stop".into()) }]
    }
    fn use_tools(calls: &[ToolCall]) -> Vec<ProviderEvent> {
        let mut events: Vec<_> = calls.iter().cloned().map(ProviderEvent::ToolCall).collect();
        events.push(ProviderEvent::Done { reason: Some("tool_calls".into()) });
        events
    }
    fn cut_off(mut events: Vec<ProviderEvent>) -> Vec<ProviderEvent> {
        events.push(ProviderEvent::Done { reason: Some("length".into()) });
        events
    }
    fn arg(call: &ToolCall, key: &str) -> serde_json::Value {
        serde_json::from_str::<serde_json::Value>(&call.arguments).unwrap()[key].clone()
    }
    fn ok(output: impl Into<String>, label: impl Into<String>) -> ToolRun {
        ToolRun::new(ToolResult { output: output.into(), summary: Some("ok".into()), is_error: false }, label)
    }
    fn fake_tool() -> RunFn {
        Arc::new(|c, _| {
            let path = arg(&c, "path").as_str().unwrap_or_default().to_string();
            Box::pin(async move { Ok(ok(format!("contents of {path}"), path)) })
        })
    }
    fn user(text: &str) -> ChatTurn {
        ChatTurn::user(text)
    }
    fn tool(id: &str, text: &str) -> ChatTurn {
        ChatTurn::Tool { call_id: id.into(), name: "read_file".into(), text: text.into() }
    }
    fn said(text: &str) -> ChatTurn {
        ChatTurn::Assistant { text: text.into(), tool_calls: vec![], reasoning: None }
    }
    fn history(turns: Vec<ChatTurn>) -> History {
        Arc::new(Mutex::new(turns))
    }
    fn snapshot(history: &History) -> Vec<ChatTurn> {
        history.lock().unwrap().clone()
    }
    fn tool_texts(history: &History) -> Vec<String> {
        snapshot(history)
            .into_iter()
            .filter_map(|t| match t {
                ChatTurn::Tool { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }
    fn options(provider: Arc<ScriptedProvider>, history: &History, runner: FakeRunner) -> AgentOptions {
        AgentOptions::new(provider, history.clone(), "SYSTEM".into(), specs(), Arc::new(runner), CancellationToken::new())
    }
    fn plain() -> FakeRunner {
        FakeRunner { run: fake_tool(), parallel: |_| false }
    }
    async fn collect(options: AgentOptions) -> Vec<LoopEvent> {
        run_agent(options).collect().await
    }
    fn end(events: &[LoopEvent]) -> Option<StopReason> {
        match events.last() {
            Some(LoopEvent::Done(reason)) => Some(*reason),
            _ => None,
        }
    }
    fn starts(events: &[LoopEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                LoopEvent::ToolStart { call, .. } => Some(call.id.clone()),
                _ => None,
            })
            .collect()
    }
    fn count(events: &[LoopEvent], pred: impl Fn(&LoopEvent) -> bool) -> usize {
        events.iter().filter(|e| pred(e)).count()
    }

    /// What's wrong with a history's tool results (tests/answered.ts): every assistant tool call must
    /// be followed by exactly one result each, right after it and in call order, and no result may
    /// answer a call that isn't there. Empty: all good.
    fn answer_problems(history: &[ChatTurn]) -> Vec<String> {
        let mut problems = Vec::new();
        let mut i = 0;
        while i < history.len() {
            match &history[i] {
                ChatTurn::Tool { call_id, .. } => {
                    problems.push(format!("result {call_id} at {i} answers no call just before it"))
                }
                ChatTurn::Assistant { tool_calls, .. } if !tool_calls.is_empty() => {
                    let ids: Vec<&str> = tool_calls.iter().map(|c| c.id.as_str()).collect();
                    let mut results = Vec::new();
                    while let Some(ChatTurn::Tool { call_id, .. }) = history.get(i + 1) {
                        results.push(call_id.as_str());
                        i += 1;
                    }
                    if results != ids {
                        problems.push(format!("calls {ids:?} got results {results:?}"));
                    }
                }
                _ => {}
            }
            i += 1;
        }
        problems
    }

    /// A provider that cancels the run as its reply starts, then sends `events`.
    struct CancelsWhileStreaming {
        cancel: CancellationToken,
        events: Vec<ProviderEvent>,
    }

    impl Provider for CancelsWhileStreaming {
        fn name(&self) -> &str {
            "p"
        }
        fn context_length(&self) -> Option<u64> {
            None
        }
        fn stream(&self, _history: &[ChatTurn], _options: StreamOptions) -> marv_provider::EventStream {
            self.cancel.cancel();
            Box::pin(futures::stream::iter(self.events.clone()))
        }
    }

    /// #289: `steps` single-call steps (reads of `f0`, `f1`, …; `write_file` where `writes` says), then an answer.
    fn quiet_run(steps: usize, writes: impl Fn(usize) -> bool) -> Arc<ScriptedProvider> {
        let mut replies: Vec<Vec<ProviderEvent>> = (0..steps)
            .map(|i| {
                let name = if writes(i) { "write_file" } else { "read_file" };
                use_tools(&[ToolCall { id: format!("c{i}"), name: name.into(), arguments: format!(r#"{{"path": "f{i}"}}"#) }])
            })
            .collect();
        replies.push(say("Here's what I found."));
        Arc::new(ScriptedProvider::new(replies))
    }
    /// A runner whose `write_file` changes its file, as the real one says (`ToolRun::changed`).
    fn writing() -> FakeRunner {
        FakeRunner {
            run: Arc::new(|c, _| {
                let path = arg(&c, "path").as_str().unwrap_or_default().to_string();
                Box::pin(async move {
                    let mut run = ok(format!("did {path}"), path.clone());
                    if c.name == "write_file" {
                        run.changed = vec![path];
                    }
                    Ok(run)
                })
            }),
            parallel: |_| false,
        }
    }
    fn checkpoint_notes(history: &History, events: &[LoopEvent]) -> (usize, usize) {
        let in_history = snapshot(history)
            .iter()
            .filter(|t| matches!(t, ChatTurn::User { text, .. } if text.contains("without answering")))
            .count();
        let logged = count(events, |e| matches!(e, LoopEvent::Note { kind: NoteKind::AnswerCheckpoint, .. }));
        (in_history, logged)
    }

    #[tokio::test]
    async fn thirteen_quiet_reads_get_the_answer_checkpoint_once_appended_after_the_twelfth() {
        let provider = quiet_run(13, |_| false);
        let h = history(vec![user("check my config")]);
        let events = collect(AgentOptions { answer_checkpoint: 12, ..options(provider.clone(), &h, writing()) }).await;
        assert_eq!(end(&events), Some(StopReason::End));
        assert_eq!(checkpoint_notes(&h, &events), (1, 1));
        // Appended after the 12th result, so the 13th request is the 12th's history plus the note: nothing rewritten.
        let requests = provider.requests();
        let (twelfth, thirteenth) = (&requests[11].0, &requests[12].0);
        assert_eq!(thirteenth[..twelfth.len()], twelfth[..]);
        assert!(
            matches!(thirteenth.last(), Some(ChatTurn::User { text, .. }) if *text == answer_checkpoint_note(12)),
            "{thirteenth:?}"
        );
        assert_eq!(requests[12].1.system.as_deref(), Some("SYSTEM"), "the system prompt is untouched");
        assert!(answer_checkpoint_note(12).contains("You've run 12 tool calls without answering. If you can already answer the user, answer now and offer to go deeper; otherwise say in one line what's still missing."));
    }

    #[tokio::test]
    async fn a_turn_that_changed_a_file_or_has_the_checkpoint_off_gets_no_note() {
        let h = history(vec![user("fix it")]);
        let events = collect(AgentOptions { answer_checkpoint: 12, ..options(quiet_run(13, |i| i == 3), &h, writing()) }).await;
        assert_eq!(end(&events), Some(StopReason::End));
        assert_eq!(checkpoint_notes(&h, &events), (0, 0));
        // 0 turns it off (and is what a subagent or any other caller gets by default).
        let h = history(vec![user("check my config")]);
        let events = collect(options(quiet_run(13, |_| false), &h, writing())).await;
        assert_eq!(checkpoint_notes(&h, &events), (0, 0));
    }

    #[tokio::test]
    async fn text_to_the_user_starts_the_count_again() {
        let mut replies: Vec<Vec<ProviderEvent>> = Vec::new();
        for i in 0..8 {
            let mut step = use_tools(&[call(&format!("a{i}"), &format!("a{i}"))]);
            if i == 4 {
                step.insert(0, ProviderEvent::TextDelta("So far the config looks fine.".into()));
            }
            replies.push(step);
        }
        replies.push(say("Done."));
        let h = history(vec![user("check")]);
        let events =
            collect(AgentOptions { answer_checkpoint: 5, ..options(Arc::new(ScriptedProvider::new(replies)), &h, writing()) })
                .await;
        // Calls 1-4 quiet, text with the 5th, then 5..8 is four more: never five in a row.
        assert_eq!(checkpoint_notes(&h, &events), (0, 0));
    }

    #[tokio::test]
    async fn a_plain_answer_is_one_step() {
        let provider = Arc::new(ScriptedProvider::new(vec![say("Hi!")]));
        let h = history(vec![user("hello")]);
        let events = collect(options(provider, &h, plain())).await;
        assert_eq!(snapshot(&h), [user("hello"), said("Hi!")]);
        assert!(matches!(&events[..], [LoopEvent::TextDelta(_), LoopEvent::Assistant { .. }, LoopEvent::Done(StopReason::End)]));
    }

    #[tokio::test]
    async fn runs_the_tools_the_model_asks_for_then_sends_the_results_back() {
        let provider =
            Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts"), call("c2", "b.ts")]), say("Both read.")]));
        let h = history(vec![user("read a and b")]);
        let events = collect(options(provider.clone(), &h, plain())).await;
        assert_eq!(
            snapshot(&h),
            [
                user("read a and b"),
                ChatTurn::Assistant {
                    text: "".into(),
                    tool_calls: vec![call("c1", "a.ts"), call("c2", "b.ts")],
                    reasoning: None
                },
                tool("c1", "contents of a.ts"),
                tool("c2", "contents of b.ts"),
                said("Both read."),
            ]
        );
        // The second request carried the tool results.
        assert_eq!(provider.requests()[1].0.last(), Some(&tool("c2", "contents of b.ts")));
        let labels: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                LoopEvent::ToolStart { label, .. } => Some(label.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(labels, ["a.ts", "b.ts"]);
        assert_eq!(count(&events, |e| matches!(e, LoopEvent::ToolEnd { .. })), 2);
    }

    #[tokio::test]
    async fn every_request_extends_the_previous_one_exactly() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            use_tools(&[call("c1", "a.ts")]),
            use_tools(&[call("c2", "b.ts")]),
            say("Done."),
            use_tools(&[call("c3", "c.ts")]),
            say("Again."),
        ]));
        let h = history(vec![user("first")]);
        collect(options(provider.clone(), &h, plain())).await;
        h.lock().unwrap().push(user("second"));
        collect(options(provider.clone(), &h, plain())).await;

        let requests = provider.requests();
        assert_eq!(requests.len(), 5);
        for pair in requests.windows(2) {
            let (before, after) = (&pair[0], &pair[1]);
            assert_eq!(after.0[..before.0.len()], before.0[..], "only appended to");
            assert!(after.0.len() > before.0.len());
            assert_eq!(after.1.system, before.1.system, "same system prompt");
            assert_eq!(after.1.tools, before.1.tools, "the same tool definitions");
        }
    }

    /// #303: a new tool list mid-run goes out from the next request on, and only once it's set.
    #[tokio::test]
    async fn retool_changes_the_tools_from_the_next_request() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("Done.")]));
        let h = history(vec![user("go")]);
        let fewer: Vec<ToolSpec> = specs().into_iter().take(1).collect();
        let pending = Arc::new(Mutex::new(None::<Vec<ToolSpec>>));
        let mut options = options(provider.clone(), &h, plain());
        options.tools = fewer.clone();
        let taken = pending.clone();
        options.retool = Some(Arc::new(move || taken.lock().unwrap().take()));
        let mut events = std::pin::pin!(run_agent(options));
        while let Some(event) = events.next().await {
            if matches!(event, LoopEvent::ToolEnd { .. }) {
                *pending.lock().unwrap() = Some(specs());
            }
        }
        let requests = provider.requests();
        assert_eq!(requests[0].1.tools, fewer);
        assert_eq!(requests[1].1.tools, specs());
    }

    fn endless(n: usize) -> Vec<Vec<ProviderEvent>> {
        (0..n).map(|i| use_tools(&[call(&format!("c{i}"), &format!("file-{i}.ts"))])).collect()
    }

    fn on_limit(f: impl Fn(u32) -> LimitAnswer + Send + Sync + 'static) -> Option<OnLimit> {
        Some(Arc::new(move |steps| {
            let answer = f(steps);
            Box::pin(async move { answer })
        }))
    }

    #[tokio::test]
    async fn stops_after_max_steps_if_the_model_never_finishes() {
        let provider = Arc::new(ScriptedProvider::new(endless(10)));
        let h = history(vec![user("go")]);
        let events = collect(AgentOptions { max_steps: 3, ..options(provider.clone(), &h, plain()) }).await;
        assert_eq!(provider.requests().len(), 3);
        assert!(events.iter().any(|e| matches!(e, LoopEvent::Error(m) if m.contains("3 steps"))));
        assert_eq!(end(&events), Some(StopReason::MaxSteps));
    }

    #[tokio::test]
    async fn at_the_limit_it_asks_yes_buys_another_max_steps_no_stops() {
        let provider = Arc::new(ScriptedProvider::new(endless(10)));
        let h = history(vec![user("go")]);
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let events = collect(AgentOptions {
            max_steps: 2,
            on_limit: on_limit(move |steps| {
                seen.lock().unwrap().push(steps);
                if steps < 4 { LimitAnswer::Continue } else { LimitAnswer::Stop }
            }),
            ..options(provider.clone(), &h, plain())
        })
        .await;
        assert_eq!(*asked.lock().unwrap(), [2, 4]);
        assert_eq!(provider.requests().len(), 4);
        let limits: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                LoopEvent::StepLimit { steps, continued } => Some((*steps, *continued)),
                _ => None,
            })
            .collect();
        assert_eq!(limits, [(2, true), (4, false)]);
        assert!(events.iter().any(|e| matches!(e, LoopEvent::Error(m)
            if m == "Stopped at 4 steps, as you asked. Say \"continue\" to pick up where it left off.")));
        assert_eq!(end(&events), Some(StopReason::MaxSteps));
    }

    #[tokio::test]
    async fn it_asks_only_after_a_steps_tool_results_are_in() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("done")]));
        let h = history(vec![user("go")]);
        let seen = h.clone();
        collect(AgentOptions {
            max_steps: 1,
            on_limit: on_limit(move |_| {
                assert!(matches!(seen.lock().unwrap().last(), Some(ChatTurn::Tool { call_id, .. }) if call_id == "c1"));
                LimitAnswer::Continue
            }),
            ..options(provider, &h, plain())
        })
        .await;
        assert_eq!(snapshot(&h).last(), Some(&said("done")));
    }

    #[tokio::test]
    async fn esc_while_it_asks_is_an_interrupt() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("never")]));
        let h = history(vec![user("go")]);
        let opts = options(provider.clone(), &h, plain());
        let cancel = opts.cancel.clone();
        let events = collect(AgentOptions {
            max_steps: 1,
            on_limit: on_limit(move |_| {
                cancel.cancel();
                LimitAnswer::Stop
            }),
            ..opts
        })
        .await;
        assert_eq!(provider.requests().len(), 1);
        assert_eq!(end(&events), Some(StopReason::Aborted));
        assert!(!events.iter().any(|e| matches!(e, LoopEvent::Error(_))));
    }

    #[tokio::test]
    async fn tool_call_ids_are_unique_in_the_history() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            use_tools(&[call("call_0", "a.ts"), call("call_0", "b.ts"), call("", "c.ts")]),
            use_tools(&[call("call_0", "d.ts")]), // Ollama numbers each step's calls from call_0
            say("done"),
        ]));
        let h = history(vec![
            user("earlier"),
            ChatTurn::Assistant { text: "".into(), tool_calls: vec![call("call_0_1", "x")], reasoning: None }, // a resumed session
            tool("call_0_1", "x"),
            user("go"),
        ]);
        let events = collect(options(provider, &h, plain())).await;
        let turns = snapshot(&h);
        let ids: Vec<String> = turns
            .iter()
            .flat_map(|t| match t {
                ChatTurn::Assistant { tool_calls, .. } => tool_calls.iter().map(|c| c.id.clone()).collect(),
                _ => vec![],
            })
            .collect();
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), ids.len());
        assert!(ids.iter().all(|id| !id.is_empty()));
        // Each result answers its own call, and the events carry the same ids.
        let results: Vec<String> = turns
            .iter()
            .filter_map(|t| match t {
                ChatTurn::Tool { call_id, .. } => Some(call_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(results, ids);
        assert_eq!(starts(&events), ids[1..]);
    }

    #[tokio::test]
    async fn a_consumer_that_stops_mid_tools_still_leaves_every_call_answered() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts"), call("c2", "b.ts")])]));
        let h = history(vec![user("go")]);
        let mut stream = Box::pin(run_agent(options(provider, &h, plain())));
        while let Some(event) = stream.next().await {
            if matches!(event, LoopEvent::ToolStart { .. }) {
                break; // like the App failing while handling it
            }
        }
        drop(stream);
        let turns = snapshot(&h);
        assert_eq!(turns[turns.len() - 2..], [tool("c1", not_run::ABORTED), tool("c2", not_run::ABORTED)]);
    }

    #[tokio::test]
    async fn calls_answered_without_running_are_reported_too() {
        let provider =
            Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts"), call("c2", "b.ts"), call("c3", "c.ts")])]));
        let h = history(vec![user("go")]);
        let decline_first: RunFn =
            Arc::new(|c, _| Box::pin(async move { Ok(ToolRun { declined: c.id == "c1", ..ok("x", c.id.clone()) }) }));
        let events = collect(options(provider, &h, FakeRunner { run: decline_first, parallel: |_| false })).await;
        let skipped: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                LoopEvent::ToolSkipped { call, output } => Some((call.clone(), output.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(skipped, [(call("c2", "b.ts"), not_run::DECLINED.into()), (call("c3", "c.ts"), not_run::DECLINED.into())]);
    }

    #[tokio::test]
    async fn an_interrupt_mid_tools_still_answers_every_call() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts"), call("c2", "b.ts")])]));
        let h = history(vec![user("go")]);
        // The user presses ctrl+c while the first tool runs.
        let aborting: RunFn = Arc::new(|c, cancel| {
            cancel.cancel();
            fake_tool()(c, cancel)
        });
        let events = collect(options(provider, &h, FakeRunner { run: aborting, parallel: |_| false })).await;
        assert_eq!(tool_texts(&h), ["contents of a.ts", not_run::ABORTED]);
        assert_eq!(end(&events), Some(StopReason::Aborted));
    }

    #[tokio::test]
    async fn a_declined_action_stops_the_run_and_later_calls_are_answered_too() {
        let provider =
            Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts"), call("c2", "b.ts")]), say("never asked")]));
        let h = history(vec![user("change things")]);
        let declining: RunFn = Arc::new(|c, _| {
            Box::pin(async move { Ok(ToolRun { declined: true, ..ok("The user declined this.", c.id.clone()) }) })
        });
        let events = collect(options(provider.clone(), &h, FakeRunner { run: declining, parallel: |_| false })).await;
        assert_eq!(provider.requests().len(), 1, "no further request: the user decides what's next");
        assert_eq!(tool_texts(&h), ["The user declined this.", not_run::DECLINED]);
        assert_eq!(end(&events), Some(StopReason::Declined));
    }

    /// #327: a call that ends the turn (wake_me) lets the step's other calls run, then ends normally with no further
    /// request.
    #[tokio::test]
    async fn a_call_that_ends_the_turn_stops_after_its_step() {
        let provider =
            Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts"), call("c2", "b.ts")]), say("never asked")]));
        let h = history(vec![user("check back later")]);
        let ending: RunFn = Arc::new(|c, _| {
            Box::pin(async move { Ok(ToolRun { ends_turn: c.id == "c1", ..ok(format!("out {}", c.id), c.id.clone()) }) })
        });
        let events = collect(options(provider.clone(), &h, FakeRunner { run: ending, parallel: |_| false })).await;
        assert_eq!(provider.requests().len(), 1, "no request after the wake-up was set");
        assert_eq!(tool_texts(&h), ["out c1", "out c2"]);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn a_provider_error_ends_the_run_and_is_reported() {
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ProviderEvent::Error("Rate limited".into())]]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider, &h, plain())).await;
        assert!(matches!(
            &events[..],
            [LoopEvent::Error(m), LoopEvent::Done(StopReason::Error)] if m == "Rate limited"
        ));
    }

    #[tokio::test]
    async fn tool_call_fragments_are_passed_on_as_they_stream() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![
                ProviderEvent::ToolCallDelta { index: 0, name: "read_file".into(), text: r#"{"path":"#.into() },
                ProviderEvent::ToolCall(call("c1", "a.ts")),
                ProviderEvent::Done { reason: None },
            ],
            say("Done."),
        ]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider, &h, plain())).await;
        assert!(events.iter().any(|e| matches!(e, LoopEvent::ToolCallDelta { index: 0, name, text }
            if name == "read_file" && text == r#"{"path":"#)));
    }

    #[tokio::test]
    async fn a_retry_resets_this_steps_text_and_calls() {
        let c = call("c1", "a.ts");
        let provider = Arc::new(ScriptedProvider::new(vec![vec![
            ProviderEvent::TextDelta("Hel".into()),
            ProviderEvent::ToolCall(c.clone()),
            ProviderEvent::Retry { attempt: 1, max: 2, message: "lost".into(), continued: false, cause: Default::default() },
            ProviderEvent::TextDelta("Hello".into()),
            ProviderEvent::ToolCall(c),
            ProviderEvent::Done { reason: Some("tool_calls".into()) },
        ]]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider, &h, plain())).await;
        assert!(events.iter().any(|e| matches!(e, LoopEvent::Assistant { text } if text == "Hello")));
        assert_eq!(starts(&events).len(), 1);
        assert!(
            events.iter().any(
                |e| matches!(e, LoopEvent::Retry { attempt: 1, max: 2, message, continued: false, .. } if message == "lost")
            )
        );
    }

    // An empty reply (no text, no tool calls). Upstream hosts sometimes bill for a reply and send back
    // nothing (OpenRouter's Novita and SiliconFlow for qwen3-coder, gpt-oss-120b): the run ended as if
    // the model had finished. A third of the failed eval runs.

    fn empty() -> Vec<ProviderEvent> {
        vec![ProviderEvent::Done { reason: Some("stop".into()) }]
    }
    fn empties(events: &[LoopEvent]) -> Vec<EmptyNext> {
        events
            .iter()
            .filter_map(|e| match e {
                LoopEvent::EmptyReply { next } => Some(*next),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn an_empty_reply_is_asked_for_again_unchanged() {
        let provider = Arc::new(ScriptedProvider::new(vec![empty(), use_tools(&[call("c1", "a.ts")]), say("Done.")]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider.clone(), &h, plain())).await;
        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1].0, requests[0].0, "the prompt cache still hits");
        assert_eq!(empties(&events), [EmptyNext::Retry]);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn empty_again_the_model_is_told_once_a_third_time_the_run_ends() {
        let provider = Arc::new(ScriptedProvider::new(vec![empty(), empty(), empty(), say("never asked")]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider.clone(), &h, plain())).await;
        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].0.last(), Some(&user(&format!("go\n\n{EMPTY_REPLY_NOTE}"))));
        assert_eq!(empties(&events), [EmptyNext::Retry, EmptyNext::Nudge, EmptyNext::Stop]);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn whitespace_or_reasoning_only_is_empty_too_and_isnt_put_in_the_history() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ProviderEvent::TextDelta("\n\n".into()), ProviderEvent::Done { reason: Some("stop".into()) }],
            vec![ProviderEvent::ThinkingDelta("Hmm.".into()), ProviderEvent::Done { reason: Some("stop".into()) }],
            say("Done."),
        ]));
        let h = history(vec![user("go")]);
        collect(options(provider, &h, plain())).await;
        assert_eq!(snapshot(&h), [user(&format!("go\n\n{EMPTY_REPLY_NOTE}")), said("Done.")]);
    }

    /// The host's permits (Flologix/marv-os#6) as one semaphore, recording what each step asked for.
    struct Slots {
        slots: Arc<tokio::sync::Semaphore>,
        asked: std::sync::Mutex<Vec<marv_core::permits::Need>>,
    }
    impl marv_core::permits::Permits for Slots {
        fn acquire(&self, need: marv_core::permits::Need) -> marv_core::permits::PermitFuture {
            self.asked.lock().unwrap().push(need);
            let slots = self.slots.clone();
            Box::pin(async move { marv_core::permits::Permit::holding(slots.acquire_owned().await.unwrap()) })
        }
    }
    fn slots(n: usize) -> Arc<Slots> {
        Arc::new(Slots { slots: Arc::new(tokio::sync::Semaphore::new(n)), asked: Default::default() })
    }

    #[tokio::test]
    async fn each_request_waits_for_the_hosts_permit_and_gives_it_back_when_its_reply_is_done() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("Read.")]));
        let h = history(vec![user("read a")]);
        let host = slots(1);
        // Someone else holds the only permit: nothing is sent.
        let other = host.slots.clone().acquire_owned().await.unwrap();
        let run = tokio::spawn(collect(AgentOptions {
            permits: marv_core::permits::Gate::new(host.clone()),
            ..options(provider.clone(), &h, plain())
        }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(provider.requests().is_empty(), "waits for the permit");
        drop(other);
        // One permit, two requests: the first reply gave it back.
        let events = tokio::time::timeout(Duration::from_secs(5), run).await.expect("not stuck").unwrap();
        assert_eq!(end(&events), Some(StopReason::End));
        assert_eq!(provider.requests().len(), 2);
        let scripted = marv_core::permits::Need::ModelRequest { provider: "scripted".into() };
        assert_eq!(*host.asked.lock().unwrap(), [scripted.clone(), scripted]);
        assert_eq!(host.slots.available_permits(), 1);
    }

    #[tokio::test]
    async fn a_stop_while_waiting_for_a_permit_ends_the_run_unsent() {
        let provider = Arc::new(ScriptedProvider::new(vec![say("never asked")]));
        let h = history(vec![user("go")]);
        let host = slots(0);
        let cancel = CancellationToken::new();
        let run = tokio::spawn(collect(AgentOptions {
            permits: marv_core::permits::Gate::new(host.clone()),
            ..AgentOptions::new(provider.clone(), h.clone(), "S".into(), specs(), Arc::new(plain()), cancel.clone())
        }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
        let events = tokio::time::timeout(Duration::from_secs(5), run).await.expect("not stuck").unwrap();
        assert_eq!(end(&events), Some(StopReason::Aborted));
        assert_eq!(host.asked.lock().unwrap().len(), 1);
        assert!(provider.requests().is_empty() || provider.requests()[0].1.cancel.is_cancelled());
    }

    #[tokio::test]
    async fn each_step_gets_its_own_empty_retries() {
        let provider = Arc::new(ScriptedProvider::new(vec![empty(), use_tools(&[call("c1", "a.ts")]), empty(), say("Done.")]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider, &h, plain())).await;
        assert_eq!(empties(&events), [EmptyNext::Retry, EmptyNext::Retry]);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn not_empty_after_an_interrupt_or_an_error() {
        let h = history(vec![user("go")]);
        let cancel = CancellationToken::new();
        let provider = Arc::new(CancelsWhileStreaming { cancel: cancel.clone(), events: empty() });
        let events = collect(AgentOptions::new(provider, h.clone(), "S".into(), specs(), Arc::new(plain()), cancel)).await;
        assert!(matches!(&events[..], [LoopEvent::Done(StopReason::Aborted)]));

        let failing =
            Arc::new(ScriptedProvider::new(vec![vec![ProviderEvent::Error("Rate limited".into())], say("never asked")]));
        let events = collect(options(failing.clone(), &history(vec![user("go")]), plain())).await;
        assert!(empties(&events).is_empty());
        assert_eq!(failing.requests().len(), 1);
    }

    // A reply that announces its next step ("Now checking issue #7 before commenting:") but
    // makes no tool call ends the run halfway (#90). The loop says "continue" (again only after real work),
    // like a user would.

    fn announced(text: &str) -> Vec<ProviderEvent> {
        vec![ProviderEvent::TextDelta(text.into()), ProviderEvent::Done { reason: Some("stop".into()) }]
    }
    fn announced_steps(events: &[LoopEvent]) -> Vec<bool> {
        events
            .iter()
            .filter_map(|e| match e {
                LoopEvent::AnnouncedStep { continued } => Some(*continued),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn an_announced_step_with_no_tool_call_gets_one_continue() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            announced("Both modes work. Now let me look at issue #7 and comment:"),
            use_tools(&[call("c1", "a.ts")]),
            say("Done."),
        ]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider.clone(), &h, plain())).await;
        let requests = provider.requests();
        assert_eq!(requests.len(), 3, "the run did not stop at the announcement");
        assert_eq!(requests[1].0.last(), Some(&user(ANNOUNCED_STEP_NOTE)));
        // The announced reply stays in the history before the note (a valid, ordinary turn).
        assert_eq!(
            snapshot(&h)[1..3],
            [said("Both modes work. Now let me look at issue #7 and comment:"), user(ANNOUNCED_STEP_NOTE)]
        );
        assert_eq!(announced_steps(&events), [true]);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    // A reply that says the tests pass when a call in this turn changed a file and nothing ran after it
    // (`crate::claims`): once per turn, the loop asks for the run or a plain "not run".

    /// write_file changes its path, bash is a command (`Execute`), anything else reads.
    struct ClaimRunner;

    #[async_trait]
    impl ToolRunner for ClaimRunner {
        fn kind(&self, call: &ToolCall) -> ToolKind {
            match call.name.as_str() {
                "write_file" => ToolKind::Write,
                "bash" => ToolKind::Execute,
                _ => ToolKind::Read,
            }
        }
        async fn run(&self, call: ToolCall, _cancel: CancellationToken) -> Result<ToolRun, MarvError> {
            let mut run = ok("ok", call.name.clone());
            if call.name == "write_file" {
                run.changed = vec!["a.rs".into()];
            }
            // `false …` fails, any other command works.
            if let Some(command) = arg(&call, "command").as_str() {
                run.result.output = format!("ok\n\n[exit code {}]", if command.starts_with("false") { 101 } else { 0 });
            }
            Ok(run)
        }
    }

    fn named(id: &str, name: &str) -> ToolCall {
        ToolCall { id: id.into(), name: name.into(), arguments: "{}".into() }
    }
    fn claim_options(provider: Arc<ScriptedProvider>, history: &History) -> AgentOptions {
        AgentOptions::new(provider, history.clone(), "SYSTEM".into(), specs(), Arc::new(ClaimRunner), CancellationToken::new())
    }
    fn claim_notes(history: &History) -> usize {
        snapshot(history).iter().filter(|t| matches!(t, ChatTurn::User { text, .. } if text == UNCHECKED_CLAIM_NOTE)).count()
    }

    #[tokio::test]
    async fn a_passing_claim_after_an_unchecked_change_gets_one_note() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            use_tools(&[named("c1", "write_file")]),
            say("Fixed the parser. All tests pass."),
            use_tools(&[named("c2", "bash")]),
            say("Ran cargo test: 12 passed."),
        ]));
        let h = history(vec![user("go")]);
        let events = collect(claim_options(provider.clone(), &h)).await;
        let requests = provider.requests();
        assert_eq!(requests.len(), 4, "the run did not stop at the claim");
        assert_eq!(requests[2].0.last(), Some(&user(UNCHECKED_CLAIM_NOTE)));
        assert_eq!(claim_notes(&h), 1);
        assert!(events.iter().any(|e| matches!(e, LoopEvent::Note { kind: NoteKind::UncheckedClaim, .. })));
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn a_passing_claim_after_a_command_or_with_no_change_is_left_alone() {
        // A command ran after the change.
        let provider = Arc::new(ScriptedProvider::new(vec![
            use_tools(&[named("c1", "write_file")]),
            use_tools(&[named("c2", "bash")]),
            say("Fixed. All tests pass."),
            say("never asked"),
        ]));
        let h = history(vec![user("go")]);
        collect(claim_options(provider.clone(), &h)).await;
        assert_eq!(provider.requests().len(), 3);
        assert_eq!(claim_notes(&h), 0);

        // Nothing changed in this turn: the claim recalls an earlier run.
        let provider = Arc::new(ScriptedProvider::new(vec![
            use_tools(&[named("c1", "read_file")]),
            say("That's the fix from before; all tests pass."),
            say("never asked"),
        ]));
        let h = history(vec![user("what did you change?")]);
        collect(claim_options(provider.clone(), &h)).await;
        assert_eq!(provider.requests().len(), 2);
        assert_eq!(claim_notes(&h), 0);

        // The change came after the command: unchecked again.
        let provider = Arc::new(ScriptedProvider::new(vec![
            use_tools(&[named("c1", "bash")]),
            use_tools(&[named("c2", "write_file")]),
            say("Tests pass."),
            say("I didn't rerun them after the last edit."),
        ]));
        let h = history(vec![user("go")]);
        collect(claim_options(provider.clone(), &h)).await;
        assert_eq!(provider.requests().len(), 4);
        assert_eq!(claim_notes(&h), 1);
    }

    #[tokio::test]
    async fn a_passing_claim_after_a_look_at_the_diff_or_a_failed_run_gets_a_note() {
        for (commands, note) in [
            (vec!["git diff"], Some(UNCHECKED_CLAIM_NOTE.to_string())),
            (vec!["false && cargo test"], Some(failed_claim_note("exit code 101"))),
            (vec!["false && cargo test", "git status"], Some(failed_claim_note("exit code 101"))),
            (vec!["false && cargo test", "cargo test"], None),
            (vec!["cargo test", "false && git push"], None),
        ] {
            let mut script = vec![use_tools(&[named("c0", "write_file")])];
            script.extend(commands.iter().enumerate().map(|(i, c)| use_tools(&[bash_call(&format!("b{i}"), c)])));
            script.extend([say("Fixed. All tests pass."), say("Not run.")]);
            let provider = Arc::new(ScriptedProvider::new(script));
            let events = collect(claim_options(provider.clone(), &history(vec![user("go")]))).await;
            assert_eq!(notes(&events, NoteKind::UncheckedClaim), note.iter().cloned().collect::<Vec<_>>(), "{commands:?}");
            assert_eq!(provider.requests().len(), 2 + commands.len() + usize::from(note.is_some()));
            assert_eq!(end(&events), Some(StopReason::End));
        }
    }

    #[tokio::test]
    async fn a_second_passing_claim_ends_the_run() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            use_tools(&[named("c1", "write_file")]),
            say("All tests pass."),
            say("Yes, all tests pass."),
            say("never asked"),
        ]));
        let h = history(vec![user("go")]);
        let events = collect(claim_options(provider.clone(), &h)).await;
        assert_eq!(provider.requests().len(), 3, "one note per turn");
        assert_eq!(claim_notes(&h), 1);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn a_self_summary_with_no_tool_call_is_continued_up_to_three_times() {
        let summary = "<analysis>\nLet me work through the conversation chronologically.";
        let provider = Arc::new(ScriptedProvider::new(vec![
            announced(summary),
            use_tools(&[call("c1", "a.ts")]),
            announced(summary),
            announced(summary),
            announced(summary),
            say("never asked"),
        ]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider.clone(), &h, plain())).await;
        let requests = provider.requests();
        assert_eq!(requests.len(), 5, "three continues, then the fourth summary ends the run");
        assert_eq!(requests[1].0.last(), Some(&user(SELF_SUMMARY_NOTE)));
        assert_eq!(announced_steps(&events), [true, true, true, false]);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn a_second_announced_step_after_the_rescue_only_ends_the_run() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            announced("Now checking issue #7 before commenting:"),
            announced("Now also summarizing the diff:"),
            say("never asked"),
        ]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider.clone(), &h, plain())).await;
        assert_eq!(provider.requests().len(), 2, "one continue per turn: the second announcement stops the run");
        assert_eq!(announced_steps(&events), [true, false]);
        assert_eq!(end(&events), Some(StopReason::End));
        let notes =
            snapshot(&h).iter().filter(|t| matches!(t, ChatTurn::User { text, .. } if text == ANNOUNCED_STEP_NOTE)).count();
        assert_eq!(notes, 1);
    }

    #[tokio::test]
    async fn an_announced_step_after_real_work_is_continued_again_up_to_three_times() {
        let work = |round: usize, n: usize| {
            (0..n).map(move |i| use_tools(&[call(&format!("c{round}-{i}"), &format!("f{round}-{i}.ts"))]))
        };
        let run = async |n: usize| {
            let mut script = Vec::new();
            for round in 0..6 {
                script.extend(work(round, n));
                script.push(announced("Now running the tests:"));
            }
            collect(options(Arc::new(ScriptedProvider::new(script)), &history(vec![user("go")]), plain())).await
        };
        let events = run(TOOL_LOOP_PROGRESS).await;
        assert_eq!(announced_steps(&events), [true, true, true, false]);
        assert_eq!(end(&events), Some(StopReason::End));
        // Too little work in between: the second ends the run, as before.
        assert_eq!(announced_steps(&run(TOOL_LOOP_PROGRESS - 1).await), [true, false]);
    }

    #[tokio::test]
    async fn a_question_or_a_summary_ending_is_never_rescued() {
        // A plain answer (a question to the user, a summary) ends the run as before: no note,
        // no continue, no second request.
        let provider = Arc::new(ScriptedProvider::new(vec![announced("Should I also update the docs?"), say("never asked")]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider.clone(), &h, plain())).await;
        assert_eq!(provider.requests().len(), 1, "the question ended the run as before");
        assert_eq!(announced_steps(&events), Vec::<bool>::new());
        assert!(snapshot(&h).iter().all(|t| !matches!(t, ChatTurn::User { text, .. } if text == ANNOUNCED_STEP_NOTE)));
        assert_eq!(end(&events), Some(StopReason::End));

        let provider = Arc::new(ScriptedProvider::new(vec![announced("Done. Both modes work as expected."), say("never asked")]));
        let events = collect(options(provider, &history(vec![user("go")]), plain())).await;
        assert_eq!(announced_steps(&events), Vec::<bool>::new());
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn an_announced_step_counts_toward_the_step_limit_and_the_wrap_up_is_never_continued() {
        // #90 + #59: the continue is an ordinary step, so it can reach the limit; the wrap-up reply
        // that follows is tools-off and final even when it announces a next step itself.
        let mut script = steps(1);
        script.push(announced("Read a. Now let me fix b:"));
        script.push(announced("Read a; b is left. Next, let me fix b:"));
        script.push(say("never asked"));
        let provider = Arc::new(ScriptedProvider::new(script));
        let h = history(vec![user("go")]);
        let (_state, runner) = tracked(None);
        let events =
            collect(AgentOptions { max_steps: 2, wrap_up_at_limit: true, ..options(provider.clone(), &h, runner) }).await;
        let requests = provider.requests();
        assert_eq!(requests.len(), 3, "the continue used the last step; then only the wrap-up");
        assert!(matches!(requests[2].0.last(), Some(ChatTurn::User { text, .. }) if text.ends_with(STEP_LIMIT_NOTE)));
        assert!(crate::compact::alternates(&requests[2].0));
        assert_eq!(requests[2].1.tool_choice, ToolChoice::None);
        assert_eq!(announced_steps(&events), [true]);
        assert_eq!(end(&events), Some(StopReason::MaxSteps));
    }

    #[tokio::test]
    async fn an_announced_step_with_tool_calls_is_an_ordinary_step() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            // The same reply announced its step and called the tool: the calls run, nothing to rescue.
            vec![
                ProviderEvent::TextDelta("Now checking issue #7:".into()),
                ProviderEvent::ToolCall(call("c1", "a.ts")),
                ProviderEvent::Done { reason: Some("tool_calls".into()) },
            ],
            say("Done."),
        ]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider.clone(), &h, plain())).await;
        assert_eq!(provider.requests().len(), 2);
        assert_eq!(announced_steps(&events), Vec::<bool>::new());
        assert_eq!(end(&events), Some(StopReason::End));
    }

    // #90: debug recording is a plain option on its way to the provider (which collects the
    // raw payloads for the trajectory's request records when it's on).
    #[tokio::test]
    async fn debug_recording_reaches_the_provider() {
        let provider = Arc::new(ScriptedProvider::new(vec![say("Done.")]));
        let h = history(vec![user("go")]);
        let mut flagged = options(provider.clone(), &h, plain());
        flagged.debug_raw = true;
        collect(flagged).await;
        assert!(provider.requests()[0].1.debug_raw);

        let provider = Arc::new(ScriptedProvider::new(vec![say("Done.")]));
        collect(options(provider.clone(), &history(vec![user("go")]), plain())).await;
        assert!(!provider.requests()[0].1.debug_raw, "off by default");
    }

    // A reply cut off at the output limit.

    fn cut_offs(events: &[LoopEvent]) -> Vec<bool> {
        events
            .iter()
            .filter_map(|e| match e {
                LoopEvent::CutOff { continued } => Some(*continued),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn cut_off_calls_arent_run_each_gets_a_result_and_the_run_goes_on() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            cut_off(vec![ProviderEvent::ToolCall(call("c1", "a.ts"))]),
            say("Smaller steps, then."),
        ]));
        let h = history(vec![user("go")]);
        let ran = Arc::new(AtomicUsize::new(0));
        let counted = ran.clone();
        let counting: RunFn = Arc::new(move |c, cancel| {
            counted.fetch_add(1, Ordering::SeqCst);
            fake_tool()(c, cancel)
        });
        let events = collect(options(provider.clone(), &h, FakeRunner { run: counting, parallel: |_| false })).await;
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        assert_eq!(cut_offs(&events), [true]);
        assert!(events.iter().any(|e| matches!(e, LoopEvent::ToolSkipped { call: c, output }
            if *c == call("c1", "a.ts") && output == not_run::CUT_OFF)));
        assert_eq!(provider.requests()[1].0.last(), Some(&tool("c1", not_run::CUT_OFF)));
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn cut_off_with_nothing_to_run_the_model_is_told_once_a_second_ends_the_run() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            cut_off(vec![ProviderEvent::TextDelta("Here is the fi".into())]),
            cut_off(vec![]),
        ]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider.clone(), &h, plain())).await;
        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].0[requests[1].0.len() - 2..], [said("Here is the fi"), user(CUT_OFF_NOTE)]);
        assert_eq!(cut_offs(&events), [true, false]);
        assert_eq!(end(&events), Some(StopReason::Length));
    }

    #[tokio::test]
    async fn only_two_cut_offs_in_a_row_end_the_run() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            cut_off(vec![]),
            use_tools(&[call("c1", "a.ts")]),
            cut_off(vec![]),
            say("Done."),
        ]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider, &h, plain())).await;
        assert_eq!(cut_offs(&events), [true, true]);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn after_a_reply_cut_off_while_only_reasoning_the_retry_reasons_less_until_a_step_finishes() {
        // TB 2026-11-06 dna-insert: three 64k-token reasoning-only replies in a row, about 400 s each.
        let thinking = || cut_off(vec![ProviderEvent::ThinkingDelta("Let me reconsider the primers…".into())]);
        let provider = Arc::new(ScriptedProvider::new(vec![
            thinking(),
            thinking(),
            use_tools(&[call("c1", "a.ts")]),
            cut_off(vec![ProviderEvent::TextDelta("Here is the fi".into())]),
            say("Done."),
        ]));
        let events = collect(options(provider.clone(), &history(vec![user("go")]), plain())).await;
        assert_eq!(end(&events), Some(StopReason::End));
        let caps: Vec<_> = provider.requests().iter().map(|(_, o)| o.effort_cap).collect();
        let (high, low) = (Some(CUT_OFF_RETRY_EFFORT), Some(CUT_OFF_LAST_RETRY_EFFORT));
        // A second in a row goes lower still; a cut-off that wrote text isn't reasoning too much: no cap after it.
        assert_eq!(caps, [None, high, low, None, None]);
        assert_eq!(notes(&events, NoteKind::CutOff).len(), 3);
    }

    #[tokio::test]
    async fn replies_cut_off_while_only_reasoning_get_three_tries_then_the_run_ends() {
        let thinking = || cut_off(vec![ProviderEvent::ThinkingDelta("Let me consider every case…".into())]);
        let provider = Arc::new(ScriptedProvider::new(vec![thinking(), thinking(), thinking(), thinking(), say("never")]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider.clone(), &h, plain())).await;
        assert_eq!(provider.requests().len(), 4, "three more tries after the first cut-off, then the run ends");
        assert_eq!(cut_offs(&events), [true, true, true, false]);
        assert_eq!(end(&events), Some(StopReason::Length));
        // A second reasoning-only cut-off that then acts: the run goes on.
        let provider = Arc::new(ScriptedProvider::new(vec![thinking(), thinking(), say("Done.")]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider, &h, plain())).await;
        assert_eq!(cut_offs(&events), [true, true]);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn a_cut_off_reply_that_was_all_reasoning_is_told_to_reason_briefly() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            cut_off(vec![ProviderEvent::ThinkingDelta("Let me think about boids at length…".into())]),
            say("Done."),
        ]));
        let h = history(vec![user("go")]);
        collect(options(provider.clone(), &h, plain())).await;
        assert_eq!(
            provider.requests()[1].0.last(),
            Some(&user(&format!("go\n\n{CUT_OFF_REASONING_NOTE}"))),
            "joined, not a second user turn"
        );
    }

    #[tokio::test]
    async fn a_consumer_that_stops_at_the_cut_off_event_still_leaves_every_call_answered() {
        let provider = Arc::new(ScriptedProvider::new(vec![cut_off(vec![ProviderEvent::ToolCall(call("c1", "a.ts"))])]));
        let h = history(vec![user("go")]);
        let mut stream = Box::pin(run_agent(options(provider, &h, plain())));
        while let Some(event) = stream.next().await {
            if matches!(event, LoopEvent::CutOff { .. }) {
                break;
            }
        }
        drop(stream);
        let turns = snapshot(&h);
        assert_eq!(answer_all_calls(&turns), turns);
        assert_eq!(turns.last(), Some(&tool("c1", not_run::CUT_OFF)));
    }

    #[tokio::test]
    async fn cut_off_and_interrupted_reads_as_interrupted() {
        let cancel = CancellationToken::new();
        let provider = Arc::new(CancelsWhileStreaming {
            cancel: cancel.clone(),
            events: cut_off(vec![ProviderEvent::ToolCall(call("c1", "a.ts"))]),
        });
        let h = history(vec![user("go")]);
        let events = collect(AgentOptions::new(provider, h.clone(), "S".into(), specs(), Arc::new(plain()), cancel)).await;
        assert!(cut_offs(&events).is_empty());
        assert_eq!(snapshot(&h).last(), Some(&tool("c1", not_run::ABORTED)));
        assert_eq!(end(&events), Some(StopReason::Aborted));
    }

    // Parallel calls. Marv runs consecutive `agent` calls together; here the runner's `concurrent` decides (#58).

    fn sub(id: &str, ms: u64) -> ToolCall {
        ToolCall { id: id.into(), name: "agent".into(), arguments: serde_json::json!({"description": id, "ms": ms}).to_string() }
    }
    fn is_agent(call: &ToolCall) -> bool {
        call.name == "agent"
    }

    #[derive(Default)]
    struct Tracked {
        active: usize,
        max: usize,
        started: Vec<String>,
    }

    /// A runner that sleeps `ms` (from the arguments) and records how many run at once.
    fn tracked(decline: Option<&'static str>) -> (Arc<Mutex<Tracked>>, FakeRunner) {
        let state = Arc::new(Mutex::new(Tracked::default()));
        let shared = state.clone();
        let run: RunFn = Arc::new(move |c, _| {
            let state = shared.clone();
            {
                let mut s = state.lock().unwrap();
                s.started.push(c.id.clone());
                s.active += 1;
                s.max = s.max.max(s.active);
            }
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(arg(&c, "ms").as_u64().unwrap_or(0))).await;
                state.lock().unwrap().active -= 1;
                Ok(ToolRun { declined: Some(c.id.as_str()) == decline, ..ok(format!("out {}", c.id), c.id.clone()) })
            })
        });
        (state, FakeRunner { run, parallel: is_agent })
    }

    fn ends(events: &[LoopEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                LoopEvent::ToolEnd { call, .. } => Some(call.id.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn consecutive_parallel_calls_run_at_once_results_go_in_call_order() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[sub("a", 60), sub("b", 10)]), say("Both done.")]));
        let h = history(vec![user("go")]);
        let (state, runner) = tracked(None);
        let events = collect(options(provider, &h, runner)).await;
        assert_eq!(state.lock().unwrap().max, 2);
        // b finished first…
        assert_eq!(ends(&events), ["b", "a"]);
        // …but the history is in call order, so every request is deterministic (prompt cache).
        assert_eq!(tool_texts(&h), ["out a", "out b"]);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn at_most_max_parallel_run_at_once() {
        let calls: Vec<_> = (0..6).map(|i| sub(&format!("s{i}"), 20)).collect();
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&calls), say("ok")]));
        let (state, runner) = tracked(None);
        collect(options(provider, &history(vec![user("go")]), runner)).await;
        let state = state.lock().unwrap();
        assert_eq!(state.max, MAX_PARALLEL);
        assert_eq!(state.started.len(), 6);
    }

    #[tokio::test]
    async fn a_non_concurrent_call_between_them_splits_the_group() {
        let provider =
            Arc::new(ScriptedProvider::new(vec![use_tools(&[sub("a", 20), call("r", "x.ts"), sub("b", 20)]), say("ok")]));
        let (state, runner) = tracked(None);
        collect(options(provider, &history(vec![user("go")]), runner)).await;
        let state = state.lock().unwrap();
        assert_eq!(state.max, 1);
        assert_eq!(state.started, ["a", "r", "b"]);
    }

    #[tokio::test]
    async fn by_default_reads_run_together_and_a_write_is_a_barrier() {
        // #58: no `concurrent` override, so the runner's kinds decide.
        struct Kinds(FakeRunner);
        #[async_trait]
        impl ToolRunner for Kinds {
            fn kind(&self, call: &ToolCall) -> ToolKind {
                self.0.kind(call)
            }
            async fn run(&self, call: ToolCall, cancel: CancellationToken) -> Result<ToolRun, MarvError> {
                self.0.run(call, cancel).await
            }
        }
        let read = |id: &str| ToolCall { name: "read_file".into(), ..sub(id, 20) };
        let write = ToolCall { name: "write_file".into(), ..sub("w", 0) };
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[read("a"), read("b"), write, read("c")]), say("ok")]));
        let (state, runner) = tracked(None);
        let h = history(vec![user("go")]);
        let opts = AgentOptions::new(provider, h.clone(), "S".into(), specs(), Arc::new(Kinds(runner)), CancellationToken::new());
        collect(opts).await;
        assert_eq!(state.lock().unwrap().max, 2);
        assert_eq!(state.lock().unwrap().started, ["a", "b", "w", "c"]);
        assert_eq!(tool_texts(&h), ["out a", "out b", "out w", "out c"]);
    }

    #[tokio::test]
    async fn an_interrupt_answers_queued_calls_without_running_them() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[sub("a", 10), sub("b", 10), sub("c", 10)])]));
        let h = history(vec![user("go")]);
        let aborting: RunFn = Arc::new(|c, cancel| {
            cancel.cancel();
            Box::pin(async move { Ok(ok(format!("out {}", c.id), c.id.clone())) })
        });
        let events =
            collect(AgentOptions { max_parallel: 1, ..options(provider, &h, FakeRunner { run: aborting, parallel: is_agent }) })
                .await;
        assert_eq!(tool_texts(&h), ["out a", not_run::ABORTED, not_run::ABORTED]);
        assert_eq!(end(&events), Some(StopReason::Aborted));
    }

    #[tokio::test]
    async fn a_no_in_a_parallel_group_lets_the_running_ones_finish_then_stops() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[sub("a", 5), sub("b", 30)]), say("never")]));
        let h = history(vec![user("go")]);
        let (_, runner) = tracked(Some("a"));
        let events = collect(options(provider.clone(), &h, runner)).await;
        assert_eq!(tool_texts(&h), ["out a", "out b"]);
        assert_eq!(provider.requests().len(), 1);
        assert_eq!(end(&events), Some(StopReason::Declined));
    }

    /// Pulls until the first ToolStart, then stops (as a consumer whose handler fails would).
    async fn stop_at_first_tool_start(provider: Arc<ScriptedProvider>, runner: FakeRunner) {
        let mut stream = Box::pin(run_agent(options(provider, &history(vec![user("go")]), runner)));
        while let Some(event) = stream.next().await {
            if matches!(event, LoopEvent::ToolStart { .. }) {
                break;
            }
        }
        drop(stream);
        tokio::time::sleep(Duration::from_millis(20)).await; // anything already launched would have started by now
    }

    #[tokio::test]
    async fn a_tool_doesnt_start_until_its_tool_start_was_delivered_single_call() {
        let (state, runner) = tracked(None);
        stop_at_first_tool_start(Arc::new(ScriptedProvider::new(vec![use_tools(&[call("r", "x.ts")]), say("ok")])), runner).await;
        assert!(state.lock().unwrap().started.is_empty());
    }

    #[tokio::test]
    async fn a_tool_doesnt_start_until_its_tool_start_was_delivered_parallel_group() {
        let (state, runner) = tracked(None);
        stop_at_first_tool_start(
            Arc::new(ScriptedProvider::new(vec![use_tools(&[sub("a", 5), sub("b", 5)]), say("ok")])),
            runner,
        )
        .await;
        assert!(state.lock().unwrap().started.is_empty());
    }

    #[tokio::test]
    async fn a_no_in_a_parallel_group_answers_its_queued_calls_without_running_them() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[sub("a", 5), sub("b", 5), sub("c", 5)]), say("never")]));
        let h = history(vec![user("go")]);
        let (state, runner) = tracked(Some("a"));
        let events = collect(AgentOptions { max_parallel: 1, ..options(provider, &h, runner) }).await;
        assert_eq!(state.lock().unwrap().started, ["a"]);
        assert_eq!(tool_texts(&h), ["out a", not_run::DECLINED, not_run::DECLINED]);
        assert_eq!(end(&events), Some(StopReason::Declined));
    }

    #[tokio::test]
    async fn a_tool_that_fails_in_a_group_becomes_an_error_result_and_the_run_goes_on() {
        let provider =
            Arc::new(ScriptedProvider::new(vec![use_tools(&[sub("a", 0), sub("b", 0), sub("c", 0)]), say("Recovered.")]));
        let h = history(vec![user("go")]);
        let failing: RunFn = Arc::new(|c, _| {
            Box::pin(async move {
                match c.id.as_str() {
                    "a" => Err(MarvError::Tool("boom".into())),
                    "b" => Err(MarvError::Provider("not a tool error".into())),
                    _ => Ok(ok("out c", "c")),
                }
            })
        });
        let events = collect(options(provider.clone(), &h, FakeRunner { run: failing, parallel: is_agent })).await;
        assert_eq!(tool_texts(&h), ["agent failed: boom", "agent failed: provider: not a tool error", "out c"]);
        assert!(events.iter().any(|e| matches!(e, LoopEvent::ToolEnd { run, .. } if run.result.is_error)));
        assert_eq!(provider.requests().len(), 2);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn after_an_interrupt_reserved_and_queued_calls_are_answered_without_a_tool_start() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[sub("a", 10), sub("b", 10), sub("c", 10)])]));
        let h = history(vec![user("go")]);
        let started = Arc::new(Mutex::new(Vec::new()));
        let seen = started.clone();
        let aborting: RunFn = Arc::new(move |c, cancel| {
            seen.lock().unwrap().push(c.id.clone());
            cancel.cancel();
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Ok(ok(format!("out {}", c.id), c.id.clone()))
            })
        });
        let events =
            collect(AgentOptions { max_parallel: 2, ..options(provider, &h, FakeRunner { run: aborting, parallel: is_agent }) })
                .await;
        // b had a slot too, but the interrupt came before its ToolStart was delivered.
        assert_eq!(*started.lock().unwrap(), ["a"]);
        assert_eq!(starts(&events), ["a"]);
        assert_eq!(tool_texts(&h), ["out a", not_run::ABORTED, not_run::ABORTED]);
        assert_eq!(end(&events), Some(StopReason::Aborted));
    }

    #[tokio::test]
    async fn a_call_after_a_declined_parallel_group_isnt_run() {
        let provider =
            Arc::new(ScriptedProvider::new(vec![use_tools(&[sub("a", 5), sub("b", 5), call("r", "x.ts")]), say("never")]));
        let h = history(vec![user("go")]);
        let (state, runner) = tracked(Some("a"));
        let events = collect(options(provider, &h, runner)).await;
        assert_eq!(state.lock().unwrap().started, ["a", "b"]);
        assert_eq!(tool_texts(&h), ["out a", "out b", not_run::DECLINED]);
        assert_eq!(end(&events), Some(StopReason::Declined));
    }

    /// Esc at an approval declines what's waiting and aborts the run: the model must read that as an
    /// interrupt, not as the user saying no to those calls.
    fn esc_on(id: &'static str) -> FakeRunner {
        let run: RunFn = Arc::new(move |c, cancel| {
            if c.id == id {
                cancel.cancel();
            }
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(5)).await;
                Ok(ToolRun { declined: c.id == id, ..ok(format!("out {}", c.id), c.id.clone()) })
            })
        });
        FakeRunner { run, parallel: is_agent }
    }

    #[tokio::test]
    async fn after_esc_a_groups_queued_calls_read_as_interrupted() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[sub("a", 5), sub("b", 5), sub("c", 5)]), say("never")]));
        let h = history(vec![user("go")]);
        let events = collect(AgentOptions { max_parallel: 1, ..options(provider, &h, esc_on("a")) }).await;
        assert_eq!(tool_texts(&h), ["out a", not_run::ABORTED, not_run::ABORTED]);
        assert_eq!(end(&events), Some(StopReason::Aborted));
    }

    #[tokio::test]
    async fn after_esc_the_calls_after_the_group_read_as_interrupted_too() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[sub("a", 5), call("r", "x.ts")]), say("never")]));
        let h = history(vec![user("go")]);
        collect(options(provider, &h, esc_on("a"))).await;
        assert_eq!(tool_texts(&h), ["out a", not_run::ABORTED]);
    }

    #[tokio::test]
    async fn an_agent_call_is_labeled_with_its_type_and_description_while_it_runs() {
        let typed = ToolCall {
            id: "t".into(),
            name: "agent".into(),
            arguments: serde_json::json!({"type": "explore", "description": "Find the config"}).to_string(),
        };
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[sub("Read notes", 0), typed]), say("ok")]));
        let (_, runner) = tracked(None);
        let events = collect(options(provider, &history(vec![user("go")]), runner)).await;
        let labels: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                LoopEvent::ToolStart { label, .. } => Some(label.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(labels, ["general-purpose · Read notes", "explore · Find the config"]);
    }

    #[tokio::test]
    async fn a_tools_display_payload_is_for_the_transcript_the_model_gets_only_the_output() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("Done.")]));
        let with_diff: RunFn = Arc::new(|c, cancel| {
            Box::pin(async move {
                let run = fake_tool()(c, cancel).await?;
                Ok(ToolRun { display: Some(Arc::new("SECRET".to_string())), ..run })
            })
        });
        collect(options(provider.clone(), &history(vec![user("go")]), FakeRunner { run: with_diff, parallel: |_| false })).await;
        assert!(!format!("{:?}", provider.requests()[1].0).contains("SECRET"));
    }

    /// #321: a tool's images go after every result of the step, in one user turn of Marv's with the checks' note.
    #[tokio::test]
    async fn a_steps_figures_follow_its_results_in_one_user_turn() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts"), call("c2", "b.ts")]), say("Done.")]));
        let image = marv_core::ImagePart {
            media_type: "image/png".into(),
            name: "figure-1.png".into(),
            sha256: "0".repeat(64),
            width: 2,
            height: 2,
            bytes: 3,
            data: Arc::from("AAAA"),
        };
        let drawn = image.clone();
        let with_figure: RunFn = Arc::new(move |c, cancel| {
            let drawn = drawn.clone();
            Box::pin(async move {
                let run = fake_tool()(c.clone(), cancel).await?;
                Ok(ToolRun { images: if c.id == "c1" { vec![drawn] } else { vec![] }, ..run })
            })
        });
        collect(AgentOptions {
            after_step: after_step(|_| Some("checks: fine".into())),
            ..options(provider.clone(), &history(vec![user("go")]), FakeRunner { run: with_figure, parallel: |_| false })
        })
        .await;
        let sent = &provider.requests()[1].0;
        let tail: Vec<&ChatTurn> = sent.iter().rev().take(3).rev().collect();
        assert!(matches!(tail[0], ChatTurn::Tool { call_id, .. } if call_id == "c1"));
        assert!(matches!(tail[1], ChatTurn::Tool { call_id, .. } if call_id == "c2"));
        let ChatTurn::User { text, images } = tail[2] else { panic!("{tail:?}") };
        assert_eq!(images, &vec![image.clone()]);
        assert!(text.starts_with(&figures_note(&[image])) && text.ends_with("checks: fine"), "{text}");
    }

    // after_step.

    fn after_step(f: impl Fn(Vec<ToolRun>) -> Option<String> + Send + Sync + 'static) -> Option<AfterStep> {
        Some(Arc::new(move |runs| {
            let note = f(runs);
            Box::pin(async move { note })
        }))
    }

    #[tokio::test]
    async fn after_steps_note_goes_in_after_all_of_the_steps_results_before_the_next_request() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts"), call("c2", "b.ts")]), say("Fixed.")]));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        collect(AgentOptions {
            after_step: after_step(move |runs| {
                record.lock().unwrap().push(runs.iter().map(|r| r.result.output.clone()).collect::<Vec<_>>());
                Some("Marv: 1 new error".into())
            }),
            ..options(provider.clone(), &history(vec![user("go")]), plain())
        })
        .await;
        assert_eq!(*seen.lock().unwrap(), [["contents of a.ts", "contents of b.ts"]]);
        let requests = provider.requests();
        let second = &requests[1].0;
        assert!(matches!(&second[second.len() - 3..], [ChatTurn::Tool { .. }, ChatTurn::Tool { .. }, ChatTurn::User { .. }]));
        assert_eq!(second.last(), Some(&user("Marv: 1 new error")));
        // Appended, not inserted: the second request still starts with the first one (prompt cache).
        assert_eq!(second[..requests[0].0.len()], requests[0].0[..]);
    }

    #[tokio::test]
    async fn after_step_none_adds_nothing() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("Done.")]));
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        collect(AgentOptions {
            after_step: after_step(move |_| {
                counted.fetch_add(1, Ordering::SeqCst);
                None
            }),
            ..options(provider.clone(), &history(vec![user("go")]), plain())
        })
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(matches!(provider.requests()[1].0.last(), Some(ChatTurn::Tool { .. })));
    }

    /// How many times `after_step` ran in a run of `script` with `runner`.
    async fn after_step_calls(script: Vec<Vec<ProviderEvent>>, runner: FakeRunner) -> (usize, Vec<LoopEvent>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let events = collect(AgentOptions {
            after_step: after_step(move |_| {
                counted.fetch_add(1, Ordering::SeqCst);
                None
            }),
            ..options(Arc::new(ScriptedProvider::new(script)), &history(vec![user("go")]), runner)
        })
        .await;
        (calls.load(Ordering::SeqCst), events)
    }

    #[tokio::test]
    async fn after_step_is_not_called_after_a_plain_answer() {
        assert_eq!(after_step_calls(vec![say("Hi.")], plain()).await.0, 0);
    }

    #[tokio::test]
    async fn after_step_stopped_during_it_ends_the_run_with_every_call_answered_and_no_note() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("never asked")]));
        let h = history(vec![user("go")]);
        let opts = options(provider.clone(), &h, plain());
        let cancel = opts.cancel.clone();
        let events = collect(AgentOptions {
            after_step: after_step(move |_| {
                cancel.cancel();
                Some("Marv: too late".into())
            }),
            ..opts
        })
        .await;
        assert_eq!(end(&events), Some(StopReason::Aborted));
        assert_eq!(provider.requests().len(), 1);
        assert!(matches!(snapshot(&h).last(), Some(ChatTurn::Tool { .. })));
    }

    #[tokio::test]
    async fn after_step_is_not_called_after_a_declined_call() {
        let declining: RunFn =
            Arc::new(|c, cancel| Box::pin(async move { Ok(ToolRun { declined: true, ..fake_tool()(c, cancel).await? }) }));
        let (calls, events) = after_step_calls(
            vec![use_tools(&[call("c1", "a.ts")]), say("never asked")],
            FakeRunner { run: declining, parallel: |_| false },
        )
        .await;
        assert_eq!(end(&events), Some(StopReason::Declined));
        assert_eq!(calls, 0);
    }

    #[tokio::test]
    async fn after_step_is_not_called_after_a_cut_off_reply() {
        let script = vec![cut_off(vec![ProviderEvent::ToolCall(call("c1", "a.ts"))]), say("Smaller steps, then.")];
        assert_eq!(after_step_calls(script, plain()).await.0, 0);
    }

    #[tokio::test]
    async fn after_step_gets_a_parallel_groups_results_in_call_order() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("a", "a.ts"), call("b", "b.ts")]), say("Done.")]));
        let slow_a: RunFn = Arc::new(|c, cancel| {
            Box::pin(async move {
                if c.id == "a" {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
                fake_tool()(c, cancel).await
            })
        });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        collect(AgentOptions {
            after_step: after_step(move |runs| {
                record.lock().unwrap().push(runs.iter().map(|r| r.result.output.clone()).collect::<Vec<_>>());
                None
            }),
            ..options(provider, &history(vec![user("go")]), FakeRunner { run: slow_a, parallel: |_| true })
        })
        .await;
        assert_eq!(*seen.lock().unwrap(), [["contents of a.ts", "contents of b.ts"]]);
    }

    #[tokio::test]
    async fn at_the_step_limit_the_note_is_already_in_the_history_when_on_limit_is_asked() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("never")]));
        let h = history(vec![user("go")]);
        let seen = h.clone();
        let last = Arc::new(Mutex::new(None));
        let record = last.clone();
        collect(AgentOptions {
            max_steps: 1,
            after_step: after_step(|_| Some("Marv: note".into())),
            on_limit: on_limit(move |_| {
                *record.lock().unwrap() = seen.lock().unwrap().last().cloned();
                LimitAnswer::Stop
            }),
            ..options(provider, &h, plain())
        })
        .await;
        assert_eq!(*last.lock().unwrap(), Some(user("Marv: note")));
    }

    #[tokio::test]
    async fn on_full_compacts_mid_turn_and_the_next_request_starts_from_the_summary() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("Done.")]));
        let h = history(vec![user("go")]);
        let swapped = h.clone();
        let on_full: OnFull = Arc::new(move || {
            *swapped.lock().unwrap() = vec![user("summary"), user(crate::compact::MID_TURN_NOTE)];
            Box::pin(async { true })
        });
        let events = collect(AgentOptions { on_full: Some(on_full), ..options(provider.clone(), &h, plain()) }).await;
        assert!(events.iter().any(|e| matches!(e, LoopEvent::Compacted)));
        assert_eq!(provider.requests()[1].0, [user("summary"), user(crate::compact::MID_TURN_NOTE)]);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    // ---- Marv #63: overflow recovery ----

    const OVERFLOW: &str = "OpenRouter returned 400.\nThis endpoint's maximum context length is 1000 tokens. However, you requested about 1200 tokens (1200 of text input, 0 in the output).";

    fn overflow() -> Vec<ProviderEvent> {
        vec![ProviderEvent::TextDelta("partial".into()), ProviderEvent::Error(OVERFLOW.into())]
    }

    /// A hook answering from a list, recording each attempt; it swaps the history for `[user("fitted")]`.
    fn on_overflow(h: &History, answers: Vec<OverflowOutcome>) -> (OnOverflow, Arc<Mutex<Vec<u32>>>) {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let (seen, h, answers) = (attempts.clone(), h.clone(), Arc::new(Mutex::new(VecDeque::from(answers))));
        let hook: OnOverflow = Arc::new(move |error, attempt| {
            assert!(error.contains("maximum context length"));
            seen.lock().unwrap().push(attempt);
            *h.lock().unwrap() = vec![user("fitted")];
            let answer = answers.lock().unwrap().pop_front().unwrap_or(OverflowOutcome::Failed("gave up".into()));
            Box::pin(async move { answer })
        });
        (hook, attempts)
    }

    #[tokio::test]
    async fn an_overflow_with_the_hook_retries_the_same_step_with_nothing_of_the_failed_reply() {
        let provider = Arc::new(ScriptedProvider::new(vec![overflow(), say("Done.")]));
        let h = history(vec![user("go")]);
        let (hook, attempts) = on_overflow(&h, vec![OverflowOutcome::Recovered]);
        let events = collect(AgentOptions { on_overflow: Some(hook), ..options(provider.clone(), &h, plain()) }).await;
        assert!(events.iter().any(|e| matches!(e, LoopEvent::Overflow { attempt: 0 })));
        assert!(!events.iter().any(|e| matches!(e, LoopEvent::Error(_))));
        assert_eq!(*attempts.lock().unwrap(), [0]);
        assert_eq!(provider.requests()[1].0, [user("fitted")], "the failed reply's partial text never entered it");
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn an_overflow_hook_that_fails_ends_with_its_text_and_none_ends_as_before() {
        let provider = Arc::new(ScriptedProvider::new(vec![overflow()]));
        let h = history(vec![user("go")]);
        let (hook, _) = on_overflow(&h, vec![OverflowOutcome::Failed("too big".into())]);
        let events = collect(AgentOptions { on_overflow: Some(hook), ..options(provider, &h, plain()) }).await;
        assert!(
            matches!(&events[events.len() - 2..], [LoopEvent::Error(m), LoopEvent::Done(StopReason::Error)] if m == "too big")
        );

        let provider = Arc::new(ScriptedProvider::new(vec![overflow()]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider, &h, plain())).await;
        assert!(!events.iter().any(|e| matches!(e, LoopEvent::Overflow { .. })));
        assert!(
            matches!(&events[events.len() - 2..], [LoopEvent::Error(m), LoopEvent::Done(StopReason::Error)] if m == OVERFLOW)
        );
    }

    #[tokio::test]
    async fn at_most_four_recoveries_a_step_and_the_count_resets_after_a_good_step() {
        let mut script = vec![overflow(), use_tools(&[call("c1", "a.ts")])];
        script.extend((0..5).map(|_| overflow()));
        let provider = Arc::new(ScriptedProvider::new(script));
        let h = history(vec![user("go")]);
        let (hook, attempts) = on_overflow(&h, vec![OverflowOutcome::Recovered; 10]);
        let events = collect(AgentOptions { on_overflow: Some(hook), ..options(provider.clone(), &h, plain()) }).await;
        // Step 1: one recovery; step 2: four, then the fifth overflow gives up.
        assert_eq!(*attempts.lock().unwrap(), [0, 0, 1, 2, 3, 4]);
        assert_eq!(provider.requests().len(), 2 + 5);
        assert!(
            matches!(&events[events.len() - 2..], [LoopEvent::Error(m), LoopEvent::Done(StopReason::Error)] if m == OVERFLOW)
        );
    }

    #[tokio::test]
    async fn the_wrap_up_request_is_recovered_too_and_sent_again_as_the_wrap_up() {
        // max_steps 1, no on_limit: the step limit's tools-off wrap-up (#59) overflows, recovers, and is sent again.
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), overflow(), say("Wrapped up.")]));
        let h = history(vec![user("go")]);
        let (hook, attempts) = on_overflow(&h, vec![OverflowOutcome::Recovered]);
        let opts = AgentOptions {
            max_steps: 1,
            wrap_up_at_limit: true,
            on_overflow: Some(hook),
            ..options(provider.clone(), &h, plain())
        };
        let events = collect(opts).await;
        assert_eq!(*attempts.lock().unwrap(), [0]);
        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].1.tool_choice, ToolChoice::None, "still the wrap-up");
        assert_eq!(requests[2].0.last(), Some(&user(&format!("fitted\n\n{STEP_LIMIT_NOTE}"))), "its note again");
        assert_eq!(end(&events), Some(StopReason::MaxSteps));
    }

    #[tokio::test]
    async fn esc_during_the_overflow_hook_ends_aborted() {
        let provider = Arc::new(ScriptedProvider::new(vec![overflow(), say("never")]));
        let h = history(vec![user("go")]);
        let opts = options(provider.clone(), &h, plain());
        let cancel = opts.cancel.clone();
        let hook: OnOverflow = Arc::new(move |_, _| {
            cancel.cancel();
            Box::pin(async { OverflowOutcome::Recovered })
        });
        let events = collect(AgentOptions { on_overflow: Some(hook), ..opts }).await;
        assert_eq!(end(&events), Some(StopReason::Aborted));
        assert!(!events.iter().any(|e| matches!(e, LoopEvent::Error(_))));
        assert_eq!(provider.requests().len(), 1);

        let provider = Arc::new(ScriptedProvider::new(vec![overflow()]));
        let h = history(vec![user("go")]);
        let hook: OnOverflow = Arc::new(|_, _| Box::pin(async { OverflowOutcome::Stopped }));
        let events = collect(AgentOptions { on_overflow: Some(hook), ..options(provider, &h, plain()) }).await;
        assert_eq!(end(&events), Some(StopReason::Aborted));
        assert!(!events.iter().any(|e| matches!(e, LoopEvent::Error(_))));
    }

    #[tokio::test]
    async fn a_note_after_a_mid_turn_compaction_joins_its_note_and_every_request_alternates() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("Done.")]));
        let h = history(vec![user("go")]);
        let swapped = h.clone();
        let on_full: OnFull = Arc::new(move || {
            let ack = ChatTurn::Assistant { text: crate::compact::COMPACTED_ACK.into(), tool_calls: vec![], reasoning: None };
            *swapped.lock().unwrap() = vec![user("summary"), ack, user(crate::compact::MID_TURN_NOTE)];
            Box::pin(async { true })
        });
        let opts = AgentOptions {
            on_full: Some(on_full),
            after_step: after_step(|_| Some("Marv: the typecheck found 1 new error".into())),
            ..options(provider.clone(), &h, plain())
        };
        collect(opts).await;
        for (sent, _) in provider.requests() {
            assert!(crate::compact::alternates(&sent), "{sent:?}");
        }
        let last = provider.requests()[1].0.last().cloned().unwrap();
        assert_eq!(last, user(&format!("{}\n\nMarv: the typecheck found 1 new error", crate::compact::MID_TURN_NOTE)));
    }

    #[tokio::test]
    async fn esc_during_on_full_ends_the_run() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("never")]));
        let h = history(vec![user("go")]);
        let opts = options(provider.clone(), &h, plain());
        let cancel = opts.cancel.clone();
        let on_full: OnFull = Arc::new(move || {
            cancel.cancel();
            Box::pin(async { true })
        });
        let events = collect(AgentOptions { on_full: Some(on_full), ..opts }).await;
        assert_eq!(end(&events), Some(StopReason::Aborted));
        assert_eq!(provider.requests().len(), 1);
    }

    // Issue #5: whatever ends a run, the history it leaves must be one the API accepts. Each step mixes
    // plain calls with a parallel group of agent calls (a slow one in the middle), so the groups are
    // covered too.

    fn mixed(n: &str) -> Vec<ToolCall> {
        vec![
            call(&format!("{n}r1"), "a.ts"),
            sub(&format!("{n}a"), 5),
            sub(&format!("{n}b"), 30),
            sub(&format!("{n}c"), 5),
            call(&format!("{n}r2"), "b.ts"),
        ]
    }
    fn steps(n: usize) -> Vec<Vec<ProviderEvent>> {
        (1..=n).map(|i| use_tools(&mixed(&format!("s{i}")))).collect()
    }
    fn cut_off_calls(calls: Vec<ToolCall>) -> Vec<ProviderEvent> {
        cut_off(calls.into_iter().map(ProviderEvent::ToolCall).collect())
    }

    #[derive(Default)]
    struct Drive {
        /// The call to cancel on (ctrl+c while it runs), and to answer "no" (both: Esc at an approval).
        abort_on: Option<&'static str>,
        decline_on: Option<&'static str>,
        /// Where the consumer stops (it drops the stream: a break or a failure, alike here).
        stop_at: Option<StopAt>,
    }

    type StopAt = Box<dyn Fn(&LoopEvent) -> bool + Send>;
    /// The call of a tool event of one kind, for where a consumer stops.
    type PickCall = fn(&LoopEvent) -> Option<&ToolCall>;

    struct Driven {
        history: Vec<ChatTurn>,
        events: Vec<LoopEvent>,
        stopped: bool,
        calls: usize,
    }

    impl Driven {
        fn end(&self) -> Option<StopReason> {
            end(&self.events)
        }
    }

    async fn drive(script: Vec<Vec<ProviderEvent>>, how: Drive, configure: impl FnOnce(AgentOptions) -> AgentOptions) -> Driven {
        let Drive { abort_on, decline_on, stop_at } = how;
        let h = history(vec![user("go")]);
        let run: RunFn = Arc::new(move |c, cancel| {
            if Some(c.id.as_str()) == abort_on {
                cancel.cancel();
            }
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(arg(&c, "ms").as_u64().unwrap_or(0))).await;
                Ok(ToolRun { declined: Some(c.id.as_str()) == decline_on, ..ok(format!("out {}", c.id), c.id.clone()) })
            })
        });
        let opts = configure(AgentOptions {
            max_parallel: 2,
            ..options(Arc::new(ScriptedProvider::new(script)), &h, FakeRunner { run, parallel: is_agent })
        });
        let mut stream = Box::pin(run_agent(opts));
        let mut events = Vec::new();
        let mut stopped = false;
        while let Some(event) = stream.next().await {
            let stop = stop_at.as_ref().is_some_and(|f| f(&event));
            events.push(event);
            if stop {
                stopped = true;
                break;
            }
        }
        drop(stream);
        tokio::time::sleep(Duration::from_millis(50)).await; // tools still running after the consumer left must not add anything
        let history = snapshot(&h);
        let calls = history
            .iter()
            .map(|t| match t {
                ChatTurn::Assistant { tool_calls, .. } => tool_calls.len(),
                _ => 0,
            })
            .sum();
        Driven { history, events, stopped, calls }
    }

    fn same(o: AgentOptions) -> AgentOptions {
        o
    }

    #[tokio::test]
    async fn every_call_answered_a_run_that_answers() {
        let mut script = steps(2);
        script.push(say("Done."));
        let d = drive(script, Drive::default(), same).await;
        assert_eq!(d.calls, 10);
        assert_eq!(answer_problems(&d.history), Vec::<String>::new());
        assert_eq!(d.end(), Some(StopReason::End));
    }

    fn two_steps_then_never() -> Vec<Vec<ProviderEvent>> {
        let mut script = steps(2);
        script.push(say("never"));
        script
    }

    #[tokio::test]
    async fn every_call_answered_ctrl_c_mid_tools() {
        for id in ["s2r1", "s2a", "s2b", "s2r2"] {
            let d = drive(two_steps_then_never(), Drive { abort_on: Some(id), ..Default::default() }, same).await;
            assert_eq!(answer_problems(&d.history), Vec::<String>::new(), "while {id} runs");
            assert_eq!(d.end(), Some(StopReason::Aborted), "while {id} runs");
        }
    }

    #[tokio::test]
    async fn every_call_answered_a_no_from_the_approver() {
        for id in ["s2r1", "s2a", "s2b", "s2r2"] {
            let d = drive(two_steps_then_never(), Drive { decline_on: Some(id), ..Default::default() }, same).await;
            assert_eq!(answer_problems(&d.history), Vec::<String>::new(), "to {id}");
            assert_eq!(d.end(), Some(StopReason::Declined), "to {id}");
        }
    }

    #[tokio::test]
    async fn every_call_answered_esc_at_an_approval_in_the_group() {
        let d =
            drive(two_steps_then_never(), Drive { decline_on: Some("s2b"), abort_on: Some("s2b"), ..Default::default() }, same)
                .await;
        assert_eq!(answer_problems(&d.history), Vec::<String>::new());
        assert_eq!(d.end(), Some(StopReason::Aborted));
    }

    #[tokio::test]
    async fn every_call_answered_a_consumer_that_stops() {
        let cases: [(&str, PickCall, &str); 4] = [
            (
                "at a plain call's tool_start",
                |e| if let LoopEvent::ToolStart { call, .. } = e { Some(call) } else { None },
                "s2r1",
            ),
            (
                "at a group's first tool_start (the other has a slot)",
                |e| if let LoopEvent::ToolStart { call, .. } = e { Some(call) } else { None },
                "s2a",
            ),
            (
                "at a group's tool_end, with a call still running",
                |e| if let LoopEvent::ToolEnd { call, .. } = e { Some(call) } else { None },
                "s2a",
            ),
            ("at the last call's tool_end", |e| if let LoopEvent::ToolEnd { call, .. } = e { Some(call) } else { None }, "s2r2"),
        ];
        for (name, pick, id) in cases {
            let stop_at = Box::new(move |e: &LoopEvent| pick(e).is_some_and(|c| c.id == id));
            let d = drive(two_steps_then_never(), Drive { stop_at: Some(stop_at), ..Default::default() }, same).await;
            assert!(d.stopped, "{name}: never stopped");
            assert_eq!(pick(d.events.last().unwrap()).map(|c| c.id.as_str()), Some(id), "{name}: nothing came after it");
            assert_eq!(answer_problems(&d.history), Vec::<String>::new(), "{name}");
        }
    }

    /// A call that had finished when the consumer left did run: saying "Interrupted" had it run again.
    #[tokio::test]
    async fn a_consumer_that_stops_mid_group_keeps_the_finished_calls_output() {
        let stop_at: StopAt = Box::new(|e| matches!(e, LoopEvent::ToolEnd { call, .. } if call.id == "s1a"));
        let d = drive(steps(1), Drive { stop_at: Some(stop_at), ..Default::default() }, same).await;
        let text = |id: &str| {
            d.history.iter().find_map(|t| match t {
                ChatTurn::Tool { call_id, text, .. } if call_id == id => Some(text.to_string()),
                _ => None,
            })
        };
        assert_eq!(text("s1a").as_deref(), Some("out s1a"));
        assert_ne!(text("s1b").as_deref(), Some("out s1b"), "it was still running");
        assert_eq!(answer_problems(&d.history), Vec::<String>::new());
    }

    #[tokio::test]
    async fn every_call_answered_a_consumer_that_stops_at_a_tool_skipped_after_a_no() {
        let d = drive(
            two_steps_then_never(),
            Drive {
                decline_on: Some("s2r1"),
                stop_at: Some(Box::new(|e| matches!(e, LoopEvent::ToolSkipped { .. }))),
                ..Default::default()
            },
            same,
        )
        .await;
        assert!(matches!(d.events.last(), Some(LoopEvent::ToolSkipped { call, .. }) if call.id == "s2a"));
        assert_eq!(answer_problems(&d.history), Vec::<String>::new());
    }

    #[tokio::test]
    async fn every_call_answered_a_cut_off_once() {
        let mut script = steps(1);
        script.push(cut_off_calls(mixed("s2")));
        script.push(say("Smaller steps."));
        let d = drive(script, Drive::default(), same).await;
        assert_eq!(answer_problems(&d.history), Vec::<String>::new());
        assert_eq!(d.end(), Some(StopReason::End));
    }

    #[tokio::test]
    async fn every_call_answered_cut_off_twice_in_a_row() {
        let mut script = steps(1);
        script.push(cut_off_calls(mixed("s2")));
        script.push(cut_off_calls(mixed("s3")));
        let d = drive(script, Drive::default(), same).await;
        assert_eq!(d.calls, 15);
        assert_eq!(answer_problems(&d.history), Vec::<String>::new());
        assert_eq!(d.end(), Some(StopReason::Length));
    }

    #[tokio::test]
    async fn every_call_answered_a_consumer_that_stops_at_a_cut_off_calls_tool_skipped() {
        let d = drive(
            vec![cut_off_calls(mixed("s1"))],
            Drive { stop_at: Some(Box::new(|e| matches!(e, LoopEvent::ToolSkipped { .. }))), ..Default::default() },
            same,
        )
        .await;
        assert!(matches!(d.events.last(), Some(LoopEvent::ToolSkipped { call, .. }) if call.id == "s1r1"));
        assert_eq!(answer_problems(&d.history), Vec::<String>::new());
    }

    #[tokio::test]
    async fn every_call_answered_max_steps_0_turns_the_limit_off() {
        let mut script = steps(3);
        script.push(say("Done."));
        let d = drive(script, Drive::default(), |o| AgentOptions { max_steps: 0, ..o }).await;
        assert_eq!(d.calls, 15, "3 steps × 5 calls, none cut off by a limit");
        assert_eq!(answer_problems(&d.history), Vec::<String>::new());
        assert_eq!(d.end(), Some(StopReason::End));
    }

    #[tokio::test]
    async fn every_call_answered_without_on_limit_a_hard_stop() {
        let d = drive(steps(5), Drive::default(), |o| AgentOptions { max_steps: 2, ..o }).await;
        assert_eq!(d.calls, 10);
        assert_eq!(answer_problems(&d.history), Vec::<String>::new());
        assert_eq!(d.end(), Some(StopReason::MaxSteps));
    }

    #[tokio::test]
    async fn every_call_answered_with_on_limit_a_no_stops_it() {
        let d =
            drive(steps(5), Drive::default(), |o| AgentOptions { max_steps: 2, on_limit: on_limit(|_| LimitAnswer::Stop), ..o })
                .await;
        assert_eq!(answer_problems(&d.history), Vec::<String>::new());
        assert_eq!(d.end(), Some(StopReason::MaxSteps));
    }

    #[tokio::test]
    async fn every_call_answered_with_on_limit_unavailable_stops_like_a_hard_limit() {
        let d = drive(steps(5), Drive::default(), |o| AgentOptions {
            max_steps: 2,
            on_limit: on_limit(|_| LimitAnswer::Unavailable),
            ..o
        })
        .await;
        assert_eq!(answer_problems(&d.history), Vec::<String>::new());
        assert!(d.events.iter().any(|e| matches!(e, LoopEvent::StepLimit { steps: 2, continued: false })));
        assert!(d.events.iter().any(|e| matches!(e, LoopEvent::Error(m) if m.contains("without a final answer"))));
        assert_eq!(d.end(), Some(StopReason::MaxSteps));
    }

    #[tokio::test]
    async fn every_call_answered_with_on_limit_a_yes_goes_on_to_the_next_limit() {
        let d = drive(steps(5), Drive::default(), |o| AgentOptions {
            max_steps: 2,
            on_limit: on_limit(|n| if n < 4 { LimitAnswer::Continue } else { LimitAnswer::Stop }),
            ..o
        })
        .await;
        assert_eq!(d.calls, 20);
        assert_eq!(answer_problems(&d.history), Vec::<String>::new());
        assert_eq!(d.end(), Some(StopReason::MaxSteps));
    }

    #[tokio::test]
    async fn every_call_answered_with_on_limit_esc_while_it_asks() {
        let d = drive(steps(5), Drive::default(), |o| {
            let cancel = o.cancel.clone();
            AgentOptions {
                max_steps: 2,
                on_limit: on_limit(move |_| {
                    cancel.cancel();
                    LimitAnswer::Stop
                }),
                ..o
            }
        })
        .await;
        assert_eq!(answer_problems(&d.history), Vec::<String>::new());
        assert_eq!(d.end(), Some(StopReason::Aborted));
    }

    #[tokio::test]
    async fn every_call_answered_a_consumer_that_stops_at_the_step_limit_event() {
        let d = drive(
            steps(5),
            Drive { stop_at: Some(Box::new(|e| matches!(e, LoopEvent::StepLimit { .. }))), ..Default::default() },
            |o| AgentOptions { max_steps: 2, on_limit: on_limit(|_| LimitAnswer::Continue), ..o },
        )
        .await;
        assert!(matches!(d.events.last(), Some(LoopEvent::StepLimit { steps: 2, continued: true })));
        assert_eq!(answer_problems(&d.history), Vec::<String>::new());
    }

    #[tokio::test]
    async fn wrap_up_at_the_step_limit_asks_for_one_tools_off_reply() {
        // #59: tools still sent (the cache holds), any call answered without running, still MaxSteps.
        let mut script = steps(2);
        script.push(vec![
            ProviderEvent::TextDelta("Read both; next: fix b.".into()),
            ProviderEvent::ToolCall(call("late", "c.ts")),
            ProviderEvent::Done { reason: Some("tool_calls".into()) },
        ]);
        let provider = Arc::new(ScriptedProvider::new(script));
        let h = history(vec![user("go")]);
        let (state, runner) = tracked(None);
        let events =
            collect(AgentOptions { max_steps: 2, wrap_up_at_limit: true, ..options(provider.clone(), &h, runner) }).await;
        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        let (wrap_history, wrap_options) = &requests[2];
        assert_eq!(wrap_history.last(), Some(&user(STEP_LIMIT_NOTE)));
        assert_eq!(wrap_options.tool_choice, ToolChoice::None);
        assert_eq!(wrap_options.tools, requests[0].1.tools);
        assert_eq!(requests[0].1.tool_choice, ToolChoice::Auto);
        assert!(!state.lock().unwrap().started.contains(&"late".to_string()));
        let turns = snapshot(&h);
        assert_eq!(turns.last(), Some(&tool("late", not_run::STEP_LIMIT)));
        assert_eq!(answer_problems(&turns), Vec::<String>::new());
        assert!(events.iter().any(|e| matches!(e, LoopEvent::Assistant { text } if text == "Read both; next: fix b.")));
        assert!(events.iter().any(|e| matches!(e, LoopEvent::Error(m) if m.contains("without a final answer"))));
        assert_eq!(end(&events), Some(StopReason::MaxSteps));
    }

    #[tokio::test]
    async fn no_wrap_up_when_the_user_said_stop() {
        let provider = Arc::new(ScriptedProvider::new(steps(5)));
        let events = collect(AgentOptions {
            max_steps: 2,
            wrap_up_at_limit: true,
            on_limit: on_limit(|_| LimitAnswer::Stop),
            ..options(provider.clone(), &history(vec![user("go")]), tracked(None).1)
        })
        .await;
        assert_eq!(provider.requests().len(), 2);
        assert_eq!(end(&events), Some(StopReason::MaxSteps));
    }

    // Text loop detection.

    fn repeat(sentence: &str, n: usize) -> Vec<ProviderEvent> {
        vec![ProviderEvent::TextDelta(vec![sentence; n].join("\n")), ProviderEvent::Done { reason: Some("stop".into()) }]
    }
    fn text_loops(events: &[LoopEvent]) -> Vec<bool> {
        events
            .iter()
            .filter_map(|e| match e {
                LoopEvent::TextLoop { continued } => Some(*continued),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_sentence_repeated_8_plus_times_is_caught_and_the_reply_dropped() {
        let provider =
            Arc::new(ScriptedProvider::new(vec![repeat("Fix the test scripts now.", 10), say("I'll do something else.")]));
        let events = collect(options(provider.clone(), &history(vec![user("go")]), plain())).await;
        assert_eq!(text_loops(&events), [true]);
        assert!(matches!(provider.requests()[1].0.last(), Some(ChatTurn::User { text, .. }) if text.contains("stuck repeating")));
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn a_text_loop_is_stopped_while_streaming_and_none_of_it_reaches_the_next_request() {
        let sentence = "Fix the test scripts now. ";
        let mut looping: Vec<_> = (0..60).map(|_| ProviderEvent::TextDelta(sentence.into())).collect();
        looping.push(ProviderEvent::ToolCall(call("c9", "a.ts")));
        looping.push(ProviderEvent::Done { reason: Some("stop".into()) });
        let provider = Arc::new(ScriptedProvider::new(vec![looping, say("I'll do something else.")]));
        let events = collect(options(provider.clone(), &history(vec![user("go")]), plain())).await;
        assert_eq!(text_loops(&events), [true]);
        assert!(starts(&events).is_empty());
        // Stopped early: far fewer than 60 deltas were passed on.
        assert!(count(&events, |e| matches!(e, LoopEvent::TextDelta(_))) < 40);
        let next = &provider.requests()[1].0;
        assert!(!format!("{next:?}").contains(sentence.trim()));
        assert!(matches!(next.last(), Some(ChatTurn::User { text, .. }) if text.contains("stuck repeating")));
    }

    #[tokio::test]
    async fn a_second_text_loop_in_a_row_ends_the_run() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            repeat("Fix the test scripts now.", 10),
            repeat("Fix the test scripts now.", 10),
        ]));
        let events = collect(options(provider, &history(vec![user("go")]), plain())).await;
        assert_eq!(text_loops(&events), [true, false]);
        assert_eq!(end(&events), Some(StopReason::Loop));
    }

    #[tokio::test]
    async fn a_step_that_answered_resets_the_text_loop_count() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            repeat("Fix the test scripts now.", 10),
            use_tools(&[call("c1", "a.ts")]),
            repeat("Fix the test scripts now.", 10),
            say("Done."),
        ]));
        let events = collect(options(provider, &history(vec![user("go")]), plain())).await;
        assert_eq!(text_loops(&events), [true, true]);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    fn reason(pieces: impl Iterator<Item = String>) -> Vec<ProviderEvent> {
        let mut events: Vec<_> = pieces.map(ProviderEvent::ThinkingDelta).collect();
        events.push(ProviderEvent::ToolCall(call("c9", "a.ts")));
        events.push(ProviderEvent::Done { reason: Some("tool_calls".into()) });
        events
    }

    #[tokio::test]
    async fn reasoning_that_goes_round_in_circles_is_stopped_and_asked_again_with_less_effort() {
        let circles = || {
            reason((0..600).map(|i| {
                // Longer than the 64 bytes the provider's own guard looks for, in pieces that don't line up with it.
                let sentence = "Wait, let me reconsider whether the parser should handle the trailing comma in this case. ";
                sentence.chars().cycle().skip(i * 31).take(31).collect()
            }))
        };
        let provider =
            Arc::new(ScriptedProvider::new(vec![circles(), circles(), use_tools(&[call("c1", "a.ts")]), say("Done.")]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider.clone(), &h, plain())).await;
        assert_eq!(text_loops(&events), [true, true]);
        assert_eq!(end(&events), Some(StopReason::End));
        // Stopped after about 4 KB of it each time, not after all 18 KB; its call never ran.
        assert!(count(&events, |e| matches!(e, LoopEvent::ThinkingDelta(_))) < 2 * 250);
        assert_eq!(starts(&events), ["c1"]);
        let requests = provider.requests();
        assert_eq!(requests[1].0.last(), Some(&user(&format!("go\n\n{REASONING_LOOP_NOTE}"))));
        let caps: Vec<_> = requests.iter().map(|(_, o)| o.effort_cap).collect();
        assert_eq!(caps, [None, Some(CUT_OFF_RETRY_EFFORT), Some(CUT_OFF_LAST_RETRY_EFFORT), None]);

        let stuck = (0..5).map(|_| circles()).collect();
        let events = collect(options(Arc::new(ScriptedProvider::new(stuck)), &history(vec![user("go")]), plain())).await;
        assert_eq!(text_loops(&events), [true, true, false]);
        assert_eq!(end(&events), Some(StopReason::Loop));
    }

    #[tokio::test]
    async fn reasoning_through_many_similar_cases_is_left_alone() {
        let cases = (0..200).map(|i| {
            format!(
                "Wait, let me reconsider whether the parser should handle case {i} of the grammar in this way. Yes, it should.\n"
            )
        });
        // A short phrase it keeps coming back to, too.
        let musing = (0..100).map(|i| format!("Hmm, wait. Let me think about it. What about token {i}?\n"));
        let provider = Arc::new(ScriptedProvider::new(vec![reason(cases), reason(musing), say("Done.")]));
        let events = collect(options(provider, &history(vec![user("go")]), plain())).await;
        assert!(text_loops(&events).is_empty());
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn varied_text_doesnt_trigger_a_text_loop() {
        let text = [
            "- Install dependencies with `bun install`.",
            "- Run tests with `bun test`.",
            "- Check types with `bun run typecheck`.",
            "- Done at http://localhost:3000.",
        ]
        .join("\n");
        let provider = Arc::new(ScriptedProvider::new(vec![say(&text), say("Done.")]));
        let events = collect(options(provider, &history(vec![user("go")]), plain())).await;
        assert!(text_loops(&events).is_empty());
        assert_eq!(end(&events), Some(StopReason::End));
    }

    // marv-rs: a reply the provider gave up on for degenerating twice (#96).

    fn degenerated() -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::ThinkingDelta("####\n####\n".into()),
            ProviderEvent::Discard { cause: marv_core::RetryCause::Degenerate { discarded: 16_384 } },
            ProviderEvent::Error("openrouter: the model's reply degenerated again".into()),
        ]
    }
    fn degenerate_retries(events: &[LoopEvent]) -> Vec<(u32, u32)> {
        events
            .iter()
            .filter_map(|e| match e {
                LoopEvent::Retry { attempt, max, cause: marv_core::RetryCause::Degenerate { .. }, .. } => Some((*attempt, *max)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_reply_the_provider_gave_up_on_for_degenerating_is_not_the_end_of_the_run() {
        // TB 0.15.0 gcode-to-text: rendered '#' art in the reasoning, cut twice, and the run ended with 8 minutes left.
        let provider = Arc::new(ScriptedProvider::new(vec![
            use_tools(&[call("c1", "a.ts")]),
            degenerated(),
            use_tools(&[call("c2", "out.txt")]),
            say("Done."),
        ]));
        let history = history(vec![user("go")]);
        let events = collect(options(provider.clone(), &history, plain())).await;
        assert!(!events.iter().any(|e| matches!(e, LoopEvent::Error(_))), "{events:?}");
        assert_eq!(degenerate_retries(&events), [(1, MAX_DEGENERATE_RECOVERIES)]);
        assert_eq!(end(&events), Some(StopReason::End));
        // Nothing of the degenerate reply reached the history; the model was told after the last tool result.
        let requests = provider.requests();
        let after = &requests[2].0;
        assert_eq!(after[after.len() - 2..], [tool("c1", "contents of a.ts"), user(DEGENERATE_NOTE)]);
        assert!(!format!("{:?}", snapshot(&history)).contains("####"));
        assert_eq!(count(&events, |e| matches!(e, LoopEvent::ToolEnd { .. })), 2);
    }

    #[tokio::test]
    async fn degenerate_replies_past_the_recoveries_end_the_run_with_the_providers_error() {
        let script = (0..=MAX_DEGENERATE_RECOVERIES).map(|_| degenerated()).collect();
        let provider = Arc::new(ScriptedProvider::new(script));
        let events = collect(options(provider.clone(), &history(vec![user("go")]), plain())).await;
        assert_eq!(degenerate_retries(&events), [(1, 2), (2, 2)]);
        assert_eq!(provider.requests().len() as u32, MAX_DEGENERATE_RECOVERIES + 1);
        assert!(events.iter().any(|e| matches!(e, LoopEvent::Error(m) if m.contains("degenerated again"))));
        assert_eq!(end(&events), Some(StopReason::Error));
    }

    #[tokio::test]
    async fn degenerate_replies_with_work_between_them_never_end_a_long_run() {
        // Counted per turn, the third in hours of work ended it with an error.
        let mut script: Vec<_> =
            (0..6).flat_map(|i| [degenerated(), use_tools(&[call(&format!("c{i}"), &format!("f{i}.ts"))])]).collect();
        script.push(say("Done."));
        let events = collect(options(Arc::new(ScriptedProvider::new(script)), &history(vec![user("go")]), plain())).await;
        assert_eq!(degenerate_retries(&events), [(1, 2); 6]);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn another_provider_error_still_ends_the_run() {
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ProviderEvent::Error("401 unauthorized".into())]]));
        let events = collect(options(provider, &history(vec![user("go")]), plain())).await;
        assert!(degenerate_retries(&events).is_empty());
        assert_eq!(end(&events), Some(StopReason::Error));
    }

    // Tool loop detection.

    fn read_call(id: &str, path: &str, extra: serde_json::Value) -> ToolCall {
        let mut args = serde_json::json!({ "path": path });
        if let (Some(args), serde_json::Value::Object(extra)) = (args.as_object_mut(), extra) {
            args.extend(extra);
        }
        ToolCall { id: id.into(), name: "read_file".into(), arguments: args.to_string() }
    }
    fn tool_loops(events: &[LoopEvent]) -> Vec<bool> {
        events
            .iter()
            .filter_map(|e| match e {
                LoopEvent::ToolLoop { continued } => Some(*continued),
                _ => None,
            })
            .collect()
    }

    /// A call with side effects (not one of `repetition::READ_ONLY_TOOLS`, not a write tool that resets the history).
    fn side_call(id: &str, path: &str) -> ToolCall {
        ToolCall { id: id.into(), name: "process".into(), arguments: serde_json::json!({ "path": path }).to_string() }
    }

    #[tokio::test]
    async fn period_1_the_same_call_with_the_same_result_warns_on_the_4th_final_turn_on_the_5th_stops_on_the_6th() {
        // A call counts as a repeat when it also got the same result as last time, which the first call
        // can't have: calls 2, 3 and 4 are the three identical entries.
        let script = (1..=6).map(|i| use_tools(&[side_call(&format!("c{i}"), "a.ts")])).collect();
        let history = history(vec![user("go")]);
        let events = collect(options(Arc::new(ScriptedProvider::new(script)), &history, plain())).await;
        assert_eq!(tool_loops(&events), [true, true, false]);
        assert_eq!(end(&events), Some(StopReason::Loop));
        let texts = tool_texts(&history);
        assert!(
            texts[3].starts_with("Marv: you have made this exact call") && texts[3].contains(r#"process {"path":"a.ts"}"#),
            "{}",
            texts[3]
        );
        assert!(texts[4].contains("final turn"), "{}", texts[4]);
        // Marv answered these with the cut-off text ("your reply hit the output limit"), which wasn't true.
        assert_eq!(texts[5], not_run::TOOL_LOOP);
        assert!(!texts.iter().any(|t| t == not_run::CUT_OFF));
    }

    #[tokio::test]
    async fn the_final_turn_after_a_loop_can_save_the_work_and_answer() {
        // TB 0.15.0: the run had the fix but not yet the report the task asked for when the guard ended it.
        let read = |id: &str| use_tools(&[read_call(id, "a.py", serde_json::json!({}))]);
        let write = ToolCall {
            id: "w".into(),
            name: "write_file".into(),
            arguments: serde_json::json!({"path": "report.txt", "content": "fixed"}).to_string(),
        };
        let script =
            vec![read("c1"), read("c2"), read("c3"), read("c4"), read("c5"), use_tools(&[write]), say("Done: report.txt.")];
        let ran = Arc::new(Mutex::new(Vec::new()));
        let record = ran.clone();
        let run: RunFn = Arc::new(move |c, _| {
            record.lock().unwrap().push(c.name.clone());
            Box::pin(async move { Ok(ok("same text", c.id.clone())) })
        });
        let events = collect(options(
            Arc::new(ScriptedProvider::new(script)),
            &history(vec![user("go")]),
            FakeRunner { run, parallel: |_| false },
        ))
        .await;
        assert_eq!(tool_loops(&events), [true, true]);
        assert_eq!(ran.lock().unwrap().last().map(String::as_str), Some("write_file"));
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn progress_after_a_warning_means_a_later_unrelated_loop_is_warned_about_again() {
        // Marv never reset `warned`: one early warning made any later loop end the run without a word.
        let read = |id: String, path: &str| use_tools(&[read_call(&id, path, serde_json::json!({}))]);
        let mut script: Vec<_> = (1..=4).map(|i| read(format!("a{i}"), "a.ts")).collect();
        // Genuine progress: distinct calls that ran and succeeded.
        script.extend((0..TOOL_LOOP_PROGRESS).map(|i| read(format!("p{i}"), &format!("f{i}.ts"))));
        script.extend((1..=4).map(|i| read(format!("b{i}"), "b.ts")));
        script.push(say("Done."));
        let events = collect(options(Arc::new(ScriptedProvider::new(script)), &history(vec![user("go")]), plain())).await;
        // Two warnings, never a stop or a final turn.
        assert_eq!(tool_loops(&events), [true, true]);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn without_progress_a_later_loop_gets_the_final_turn_not_another_warning() {
        let side = |id: String, path: &str| use_tools(&[side_call(&id, path)]);
        let mut script: Vec<_> = (1..=4).map(|i| side(format!("a{i}"), "a.ts")).collect();
        script.extend((1..=4).map(|i| side(format!("b{i}"), "b.ts")));
        script.push(say("Done."));
        let history = history(vec![user("go")]);
        let events = collect(options(Arc::new(ScriptedProvider::new(script)), &history, plain())).await;
        assert_eq!(tool_loops(&events), [true, true]);
        assert!(tool_texts(&history)[7].contains("final turn"));
    }

    fn notes(events: &[LoopEvent], kind: NoteKind) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                LoopEvent::Note { kind: k, text } if *k == kind => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_read_only_loop_is_warned_about_five_times_and_only_a_truly_stuck_one_ends_the_run() {
        // TB 2026-11-06 schemelike-metacircular-eval: warn, final turn, stop in three steps, 22 s into 40 minutes.
        let script = (1..=10).map(|i| use_tools(&[read_call(&format!("c{i}"), "a.ts", serde_json::json!({}))])).collect();
        let history = history(vec![user("go")]);
        let events = collect(options(Arc::new(ScriptedProvider::new(script)), &history, plain())).await;
        assert_eq!(tool_loops(&events), [true, true, true, true, true, true, false]);
        assert_eq!(end(&events), Some(StopReason::Loop));
        let texts = tool_texts(&history);
        assert!(texts[3..8].iter().all(|t| t.starts_with("Marv: you have made this exact call") && !t.contains("final turn")));
        assert!(texts[8].contains("final turn"), "{}", texts[8]);
        // Each guard note is logged as it was given.
        assert_eq!(notes(&events, NoteKind::ToolLoop), texts[3..10]);
    }

    #[tokio::test]
    async fn a_read_only_loop_the_model_breaks_out_of_never_ends_the_run() {
        let read = |i: usize| use_tools(&[read_call(&format!("c{i}"), "a.ts", serde_json::json!({}))]);
        let mut script: Vec<_> = (1..=8).map(read).collect();
        script.push(use_tools(&[read_call("d", "b.ts", serde_json::json!({}))]));
        script.push(say("Done."));
        let events = collect(options(Arc::new(ScriptedProvider::new(script)), &history(vec![user("go")]), plain())).await;
        assert_eq!(tool_loops(&events), [true; 5]);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    /// `read_file` on a 586-line file, as marv-tools renders its pages (Marv's text).
    fn interp_page(call: &ToolCall) -> String {
        let offset = arg(call, "offset").as_u64().unwrap_or(1);
        if offset == 1 {
            "    1→#!/usr/bin/env python3\n  400→    return env\n\n(Showing lines 1-400 of 586. Use offset=401 to read more.)"
                .into()
        } else {
            format!("  {offset}→def main():\n  586→    main()\n\n(Showing lines {offset}-586 of 586.)")
        }
    }

    #[tokio::test]
    async fn the_schemelike_sequence_a_repeated_truncated_read_gets_the_next_page_and_the_run_goes_on() {
        // TB 2026-11-06 schemelike-metacircular-eval: `ls` and `read_file interp.py` (lines 1-400 of 586), then the
        // same `read_file {"path": "interp.py"}` four more times, the reasoning saying "I need offset=401" each time.
        let read = |id: &str| ToolCall { id: id.into(), name: "read_file".into(), arguments: r#"{"path": "interp.py"}"#.into() };
        let ls = ToolCall { id: "ls".into(), name: "bash".into(), arguments: r#"{"command": "ls -la /app"}"#.into() };
        let write = ToolCall {
            id: "w".into(),
            name: "write_file".into(),
            arguments: r#"{"path": "eval.scm", "content": "(define (eval e) e)"}"#.into(),
        };
        let script = vec![
            use_tools(&[ls, read("r1")]),
            use_tools(&[read("r2")]),
            use_tools(&[read("r3")]),
            use_tools(&[read("r4")]),
            use_tools(&[read("r5")]),
            use_tools(&[write]),
            say("Wrote eval.scm."),
        ];
        let ran = Arc::new(Mutex::new(Vec::new()));
        let record = ran.clone();
        let run: RunFn = Arc::new(move |c, _| {
            record.lock().unwrap().push((c.name.clone(), c.arguments.clone()));
            let output = if c.name == "read_file" { interp_page(&c) } else { "ok".to_string() };
            Box::pin(async move { Ok(ok(output, c.id.clone())) })
        });
        let provider = Arc::new(ScriptedProvider::new(script));
        let history = history(vec![user("Write eval.scm, an evaluator for interp.py's language.")]);
        let events = collect(options(provider.clone(), &history, FakeRunner { run, parallel: |_| false })).await;
        // Never stopped: the deliverable got written and the run ended on its answer.
        assert_eq!(end(&events), Some(StopReason::End), "{events:?}");
        assert!(tool_loops(&events).iter().all(|c| *c));
        let ran = ran.lock().unwrap().clone();
        assert_eq!(ran.last().map(|(n, _)| n.as_str()), Some("write_file"));
        // The first repeat read on from line 401, and its result says so (and where to go from there).
        let texts = tool_texts(&history);
        assert!(texts[1].ends_with("Use offset=401 to read more.)"));
        assert!(texts[2].starts_with(&read_on_note(401)) && texts[2].contains("(Showing lines 401-586 of 586.)"), "{}", texts[2]);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&ran[2].1).unwrap()["offset"], 401);
        assert_eq!(notes(&events, NoteKind::ReadOn).len(), 2, "pages 401+ twice: r2 and r4");
        // The history keeps the call exactly as the model sent it (the prompt cache, and the record of what it did).
        let sent: Vec<String> = snapshot(&history)
            .into_iter()
            .flat_map(|t| match t {
                ChatTurn::Assistant { tool_calls, .. } => tool_calls.into_iter().map(|c| c.arguments).collect(),
                _ => vec![],
            })
            .filter(|a| a.contains("interp.py"))
            .collect();
        assert_eq!(sent, vec![r#"{"path": "interp.py"}"#; 5]);
        // Every request starts with the one before.
        let requests = provider.requests();
        assert!(requests.windows(2).all(|w| w[1].0.starts_with(&w[0].0)));
    }

    #[tokio::test]
    async fn a_read_after_a_change_is_not_moved_on() {
        let read = |id: &str| ToolCall { id: id.into(), name: "read_file".into(), arguments: r#"{"path": "interp.py"}"#.into() };
        let edit = ToolCall { id: "e".into(), name: "edit_file".into(), arguments: r#"{"path": "interp.py"}"#.into() };
        let script = vec![use_tools(&[read("r1")]), use_tools(&[edit]), use_tools(&[read("r2")]), say("Done.")];
        let run: RunFn = Arc::new(move |c, _| {
            let output = if c.name == "read_file" { interp_page(&c) } else { "ok".to_string() };
            Box::pin(async move { Ok(ok(output, c.id.clone())) })
        });
        let history = history(vec![user("go")]);
        let events =
            collect(options(Arc::new(ScriptedProvider::new(script)), &history, FakeRunner { run, parallel: |_| false })).await;
        assert!(notes(&events, NoteKind::ReadOn).is_empty());
        assert!(tool_texts(&history)[2].starts_with("    1→"));
    }

    // #267: repeated calls that failed validation.

    const HERDR_REASON: &str = "branch, base and task: only for action spawn";

    fn herdr_call(id: &str, args: serde_json::Value) -> ToolCall {
        ToolCall { id: id.into(), name: "herdr".into(), arguments: args.to_string() }
    }
    /// Refuses `branch` outside `spawn` before running, as the herdr tool's `check` does (marked `invalid`, the way
    /// the session's runner passes marv-tools' `ToolOutput::invalid` on); anything else runs.
    fn validating_runner(ran: Arc<AtomicUsize>) -> FakeRunner {
        let run: RunFn = Arc::new(move |c, _| {
            let ran = ran.clone();
            Box::pin(async move {
                if arg(&c, "branch").is_string() && arg(&c, "action") != "spawn" {
                    let output = format!("Invalid input for herdr:\n{HERDR_REASON}");
                    let result = ToolResult { output, summary: Some("error".into()), is_error: true };
                    return Ok(ToolRun { invalid: Some(HERDR_REASON.into()), ..ToolRun::new(result, "herdr") });
                }
                ran.fetch_add(1, Ordering::SeqCst);
                Ok(ok("agents: none", "list agents"))
            })
        });
        FakeRunner { run, parallel: |_| false }
    }

    #[tokio::test]
    async fn an_identical_invalid_call_is_refused_on_the_2nd_try_and_a_corrected_call_goes_through() {
        let bad = serde_json::json!({"action": "list", "branch": "x"});
        let script = vec![
            use_tools(&[herdr_call("c1", bad.clone())]),
            use_tools(&[herdr_call("c2", bad.clone())]),
            use_tools(&[herdr_call("c3", serde_json::json!({"action": "list"}))]),
            say("No agents."),
        ];
        let ran = Arc::new(AtomicUsize::new(0));
        let history = history(vec![user("go")]);
        let events = collect(options(Arc::new(ScriptedProvider::new(script)), &history, validating_runner(ran.clone()))).await;
        let refused = format!(
            "Marv: not run. This exact call was refused for: {HERDR_REASON}. Change the arguments (only send the fields this action uses), or tell the user it can't be done."
        );
        assert_eq!(refused_call_note(HERDR_REASON), refused);
        assert_eq!(tool_texts(&history), [format!("Invalid input for herdr:\n{HERDR_REASON}"), refused, "agents: none".into()]);
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        assert!(tool_loops(&events).is_empty());
        assert_eq!(end(&events), Some(StopReason::End));
        // The model read the refusal as sent: its arguments untouched (prompt cache).
        let ChatTurn::Assistant { tool_calls, .. } = &snapshot(&history)[3] else { panic!("the 2nd call's turn") };
        assert_eq!(tool_calls[0].arguments, bad.to_string());
    }

    #[tokio::test]
    async fn an_invalid_call_with_other_arguments_is_not_refused_as_a_repeat() {
        // Only the identical call is refused: a different invalid call gets its own validation error first.
        let script = vec![
            use_tools(&[herdr_call("c1", serde_json::json!({"action": "list", "branch": "x"}))]),
            use_tools(&[herdr_call("c2", serde_json::json!({"action": "list", "branch": "y"}))]),
            say("Stuck."),
        ];
        let history = history(vec![user("go")]);
        collect(options(Arc::new(ScriptedProvider::new(script)), &history, validating_runner(Arc::default()))).await;
        let invalid = format!("Invalid input for herdr:\n{HERDR_REASON}");
        assert_eq!(tool_texts(&history), [invalid.clone(), invalid]);
    }

    #[tokio::test]
    async fn a_model_that_keeps_sending_the_refused_call_is_still_stopped_by_the_loop_guard() {
        // The refusals are identical results, so #37's guard backs this one up: it warns once the refusal has come
        // back three times in a row (the 5th call) and ends the run on the 6th.
        let bad = serde_json::json!({"action": "list", "branch": "x"});
        let script = (1..=6).map(|i| use_tools(&[herdr_call(&format!("c{i}"), bad.clone())])).collect();
        let history = history(vec![user("go")]);
        let events = collect(options(Arc::new(ScriptedProvider::new(script)), &history, validating_runner(Arc::default()))).await;
        assert_eq!(tool_loops(&events), [true, true]);
        assert_eq!(end(&events), Some(StopReason::End)); // the script ran out during the final turn
        let texts = tool_texts(&history);
        assert!(texts[1..4].iter().all(|t| t.starts_with("Marv: not run. This exact call was refused")), "{texts:?}");
        assert!(texts[4].starts_with("Marv: you have made this exact call"), "{}", texts[4]);
    }

    #[tokio::test]
    async fn a_call_that_ran_and_failed_is_still_left_to_the_4_call_rule() {
        // A failure from a tool that ran (not marked invalid) is never refused early: warned on the 4th, stopped on
        // the 5th, as #37.
        let failing: RunFn = Arc::new(|c, _| {
            Box::pin(async move {
                let result = ToolResult { output: "ENOENT: a.ts".into(), summary: Some("error".into()), is_error: true };
                Ok(ToolRun::new(result, c.id.clone()))
            })
        });
        let script = (1..=5).map(|i| use_tools(&[read_call(&format!("c{i}"), "a.ts", serde_json::json!({}))])).collect();
        let history = history(vec![user("go")]);
        let events =
            collect(options(Arc::new(ScriptedProvider::new(script)), &history, FakeRunner { run: failing, parallel: |_| false }))
                .await;
        assert_eq!(tool_loops(&events), [true, true]);
        let texts = tool_texts(&history);
        assert_eq!(texts[..3], ["ENOENT: a.ts", "ENOENT: a.ts", "ENOENT: a.ts"]);
        assert!(texts[3].starts_with("Marv: you have made this exact call 4 times since anything changed"), "{}", texts[3]);
        assert!(!texts.iter().any(|t| t.contains("This exact call was refused")));
    }

    #[tokio::test]
    async fn period_2_alternating_offsets_are_caught() {
        // The exact pattern from issue #37: read_file with offset 95, then 98, alternating, each getting
        // the same result as the last time it ran.
        let script = [95, 98, 95, 98, 95, 98, 95]
            .iter()
            .enumerate()
            .map(|(i, offset)| {
                use_tools(&[read_call(
                    &format!("c{i}"),
                    "src/tools/index.ts",
                    serde_json::json!({"offset": offset, "limit": 40}),
                )])
            })
            .collect();
        let events = collect(options(Arc::new(ScriptedProvider::new(script)), &history(vec![user("go")]), plain())).await;
        assert_eq!(tool_loops(&events), [true]);
        assert_eq!(end(&events), Some(StopReason::End)); // no more scripted steps after the warning
    }

    /// Runs `script` against the plain runner: the events and what the calls returned.
    async fn reads(script: Vec<Vec<&str>>) -> (Vec<LoopEvent>, Vec<String>) {
        let mut n = 0;
        let mut script: Vec<_> = script
            .into_iter()
            .map(|step| {
                let calls: Vec<ToolCall> = step
                    .into_iter()
                    .map(|path| {
                        n += 1;
                        let name = if path.starts_with("write:") { "write_file" } else { "read_file" };
                        ToolCall { name: name.into(), ..read_call(&format!("c{n}"), path, serde_json::json!({})) }
                    })
                    .collect();
                use_tools(&calls)
            })
            .collect();
        script.push(say("Done."));
        let history = history(vec![user("go")]);
        let events = collect(options(Arc::new(ScriptedProvider::new(script)), &history, plain())).await;
        (events, tool_texts(&history))
    }

    #[tokio::test]
    async fn a_loop_over_three_reads_is_warned_about_in_the_fourth_round_and_ends_when_stuck() {
        let (events, texts) = reads(["a", "b", "c"].repeat(4).into_iter().map(|p| vec![p]).collect()).await;
        assert_eq!(tool_loops(&events), [true; 3]);
        assert_eq!(end(&events), Some(StopReason::End));
        // It ran (the result might have been new), and its result says how often it came back the same.
        assert_eq!(texts[9], format!("contents of a\n\n{}", crate::repetition::same_result_note(4)));
        assert!(!texts[8].contains("Marv:"));

        let (events, _) = reads(["a", "b", "c"].repeat(20).into_iter().map(|p| vec![p]).collect()).await;
        assert_eq!(tool_loops(&events), [true, true, true, true, true, true, false]);
        assert_eq!(notes(&events, NoteKind::ToolLoop).iter().filter(|n| *n == REPEATS_FINAL_NOTE).count(), 1);
        assert_eq!(end(&events), Some(StopReason::Loop));
    }

    #[tokio::test]
    async fn a_loop_whose_steps_differ_in_size_is_warned_about() {
        let round = || [vec!["a", "b"], vec!["c"]];
        let (events, _) = reads((0..4).flat_map(|_| round()).collect()).await;
        assert_eq!(tool_loops(&events), [true; 2]);
        // A change in between: reading again is legitimate.
        let (events, _) = reads((0..6).flat_map(|_| [vec!["a", "b"], vec!["c"], vec!["write:a"]]).collect()).await;
        assert!(tool_loops(&events).is_empty());
        // So is a repeated read next to a new one: told, never escalated.
        let names: Vec<String> = (0..12).map(|i| format!("f{i}")).collect();
        let (events, texts) = reads(names.iter().map(|f| vec!["a", f.as_str()]).collect()).await;
        assert!(tool_loops(&events).is_empty());
        assert!(texts[22].contains("Marv: this is the 12th time"), "{}", texts[22]);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    /// `edit_file` fails until `a.rs` was read since the runner started (never, when `never`); anything else is fine.
    fn editing(never: bool) -> (Arc<AtomicUsize>, FakeRunner) {
        let (edits, read) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let count = edits.clone();
        let run: RunFn = Arc::new(move |c, _| {
            let mut run = ok("ok", c.id.clone());
            match c.name.as_str() {
                "read_file" => _ = read.fetch_add(1, Ordering::SeqCst),
                "edit_file" => {
                    count.fetch_add(1, Ordering::SeqCst);
                    if never || read.load(Ordering::SeqCst) == 0 {
                        run.result = ToolResult { output: "Can't edit a.rs".into(), summary: None, is_error: true };
                    } else {
                        run.changed = vec!["a.rs".into()];
                    }
                }
                "bash" => run.result.output = "fn a() {}\n\n[exit code 0]".into(),
                _ => {}
            }
            Box::pin(async move { Ok(run) })
        });
        (edits, FakeRunner { run, parallel: |_| false })
    }
    fn edit_call(i: usize) -> ToolCall {
        ToolCall {
            id: format!("e{i}"),
            name: "edit_file".into(),
            arguments: r#"{"path":"a.rs","old_string":"x","new_string":"y"}"#.into(),
        }
    }

    #[tokio::test]
    async fn the_same_failing_edit_is_told_then_gets_a_final_turn_then_ends_the_run() {
        for between in [false, true] {
            // Alone, and with the same read before each try.
            let step = |i: usize| {
                let read = read_call(&format!("r{i}"), "a.rs", serde_json::json!({}));
                if between { vec![use_tools(&[read]), use_tools(&[edit_call(i)])] } else { vec![use_tools(&[edit_call(i)])] }
            };
            let (edits, runner) = editing(true);
            let history = history(vec![user("go")]);
            let script = Arc::new(ScriptedProvider::new((0..20).flat_map(step).collect()));
            let events = collect(options(script, &history, runner)).await;
            assert_eq!(end(&events), Some(StopReason::Loop), "{between}");
            assert_eq!(tool_loops(&events), [true, true, true, true, true, true, false]);
            assert!(edits.load(Ordering::SeqCst) <= 9);
            let told = notes(&events, NoteKind::ToolLoop);
            assert_eq!(told[0], crate::repetition::same_failure_note(3));
            assert!(told.iter().any(|n| n == REPEATS_FINAL_NOTE));
        }
    }

    #[tokio::test]
    async fn an_edit_refused_until_the_file_was_read_goes_through_with_no_note() {
        let (edits, runner) = editing(false);
        let read = read_call("r", "a.rs", serde_json::json!({}));
        let script = vec![
            use_tools(&[edit_call(1)]),
            use_tools(&[edit_call(2)]),
            use_tools(&[read]),
            use_tools(&[edit_call(3)]),
            say("Done."),
        ];
        let events = collect(options(Arc::new(ScriptedProvider::new(script)), &history(vec![user("go")]), runner)).await;
        assert!(tool_loops(&events).is_empty() && notes(&events, NoteKind::ToolLoop).is_empty());
        assert_eq!(edits.load(Ordering::SeqCst), 3);
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn the_same_read_only_command_is_told_and_then_stopped() {
        let cat = |i: usize| use_tools(&[bash_call(&format!("c{i}"), "cat src/a.rs")]);
        let history = history(vec![user("go")]);
        let script = Arc::new(ScriptedProvider::new((0..20).map(cat).collect()));
        let events = collect(options(script, &history, editing(false).1)).await;
        assert_eq!(tool_loops(&events), [true, true, true, true, true, true, false]);
        assert_eq!(end(&events), Some(StopReason::Loop));
        assert!(tool_texts(&history)[3].contains("the 4th time"));
    }

    /// Runs `calls`, one a step; the `n`th (from 1) returns what `output` says.
    async fn one_by_one(
        calls: Vec<ToolCall>,
        output: impl Fn(usize) -> String + Send + Sync + 'static,
    ) -> (Vec<LoopEvent>, usize) {
        let ran = Arc::new(AtomicUsize::new(0));
        let count = ran.clone();
        let run: RunFn = Arc::new(move |c, _| {
            let text = output(count.fetch_add(1, Ordering::SeqCst) + 1);
            Box::pin(async move { Ok(ok(text, c.id.clone())) })
        });
        let mut script: Vec<_> = calls.iter().map(|c| use_tools(std::slice::from_ref(c))).collect();
        script.push(say("Done."));
        let runner = FakeRunner { run, parallel: |_| false };
        let events = collect(options(Arc::new(ScriptedProvider::new(script)), &history(vec![user("go")]), runner)).await;
        (events, ran.load(Ordering::SeqCst))
    }
    fn tool_call(i: usize, name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall { id: format!("t{i}"), name: name.into(), arguments: args.to_string() }
    }

    #[tokio::test]
    async fn waiting_for_a_slow_job_is_not_a_loop() {
        // A 35-minute build awaited with the default 300 s: the 4th wait was refused and the 6th ended the run.
        let wait = |i| tool_call(i, "wait", serde_json::json!({"conditions": [{"type": "port", "port": 3000}]}));
        let timed_out = |n: usize| if n < 7 { "Timed out after 300 s: none fired.".into() } else { "After 12 s: open.".into() };
        let (events, ran) = one_by_one((1..=7).map(wait).collect(), timed_out).await;
        assert!(tool_loops(&events).is_empty() && notes(&events, NoteKind::ToolLoop).is_empty());
        assert_eq!((ran, end(&events)), (7, Some(StopReason::End)));

        // A quiet build's log: every look runs, so the one with something new gets through.
        let logs = |i| tool_call(i, "process", serde_json::json!({"action": "logs", "name": "build"}));
        let quiet = |n: usize| if n < 8 { "Logs of build (running), last 1 line:\n...".into() } else { "built".into() };
        let (events, ran) = one_by_one((1..=8).map(logs).collect(), quiet).await;
        assert!(tool_loops(&events).is_empty());
        assert_eq!(notes(&events, NoteKind::ToolLoop), (4..=7).map(crate::repetition::poll_note).collect::<Vec<_>>());
        assert_eq!((ran, end(&events)), (8, Some(StopReason::End)));

        // Reads between waits are looks at something that may have changed.
        let mixed =
            |i: usize| if i.is_multiple_of(2) { wait(i) } else { read_call(&format!("r{i}"), "log", serde_json::json!({})) };
        let (events, ran) = one_by_one((1..=30).map(mixed).collect(), |n| format!("{}", n % 2)).await;
        assert!(tool_loops(&events).is_empty() && notes(&events, NoteKind::ToolLoop).is_empty());
        assert_eq!((ran, end(&events)), (30, Some(StopReason::End)));
    }

    #[tokio::test]
    async fn waiting_for_what_never_happens_ends_in_the_end() {
        let wait = |i| tool_call(i, "wait", serde_json::json!({"conditions": [{"type": "port", "port": 3000}]}));
        let (events, ran) = one_by_one((1..=40).map(wait).collect(), |_| "Timed out after 300 s: none fired.".into()).await;
        assert_eq!(tool_loops(&events), [true, true, true, true, true, true, false]);
        assert_eq!((ran, end(&events)), (crate::repetition::WAIT_REPEATS + 6, Some(StopReason::Loop)));
    }

    #[tokio::test]
    async fn the_loop_note_counts_that_calls_own_repeats() {
        // Four other reads first: the note said 8 times in a row.
        let (events, _) = reads(["w", "x", "y", "z", "a", "a", "a", "a"].map(|p| vec![p]).to_vec()).await;
        let told = notes(&events, NoteKind::ToolLoop);
        assert_eq!(told.len(), 1);
        assert!(told[0].starts_with("Marv: you have made this exact call 4 times since anything changed"), "{}", told[0]);
    }

    #[tokio::test]
    async fn the_same_call_getting_a_new_result_each_time_is_new_work_not_a_loop() {
        // A tool that hands out the next queued item on each identical call.
        let n = Arc::new(AtomicUsize::new(0));
        let queue: RunFn = Arc::new(move |c, _| {
            let item = n.fetch_add(1, Ordering::SeqCst) + 1;
            Box::pin(async move { Ok(ok(format!("item {item}"), c.id.clone())) })
        });
        let script = (0..6).map(|i| use_tools(&[read_call(&format!("c{i}"), "queue", serde_json::json!({}))])).collect();
        let events = collect(options(
            Arc::new(ScriptedProvider::new(script)),
            &history(vec![user("go")]),
            FakeRunner { run: queue, parallel: |_| false },
        ))
        .await;
        assert!(tool_loops(&events).is_empty());
        assert_eq!(count(&events, |e| matches!(e, LoopEvent::ToolEnd { .. })), 6);
    }

    #[tokio::test]
    async fn a_write_tool_between_calls_resets_the_loop_counter() {
        let read = |id: &str| use_tools(&[read_call(id, "a.ts", serde_json::json!({}))]);
        let write = ToolCall {
            id: "c3".into(),
            name: "write_file".into(),
            arguments: serde_json::json!({"path": "a.ts", "content": "edited"}).to_string(),
        };
        let script = vec![read("c1"), read("c2"), use_tools(&[write]), read("c4"), read("c5"), say("Done.")];
        let events = collect(options(Arc::new(ScriptedProvider::new(script)), &history(vec![user("go")]), plain())).await;
        // The write_file reset, so 4 and 5 are fresh: history stays too short to trigger.
        assert!(tool_loops(&events).is_empty());
        assert_eq!(end(&events), Some(StopReason::End));
    }

    /// Runs `calls`, one a step, until the script ends; `output` gets the call and how many ran before it.
    async fn answered(
        calls: Vec<ToolCall>,
        background: Option<crate::background::BackgroundReports>,
        output: impl Fn(&ToolCall, usize) -> String + Send + Sync + 'static,
    ) -> (Vec<LoopEvent>, Vec<String>) {
        let ran = Arc::new(AtomicUsize::new(0));
        let run: RunFn = Arc::new(move |c, _| {
            let text = output(&c, ran.fetch_add(1, Ordering::SeqCst));
            Box::pin(async move { Ok(ok(text, c.id.clone())) })
        });
        let mut script: Vec<_> = calls.iter().map(|c| use_tools(std::slice::from_ref(c))).collect();
        script.push(say("Done."));
        let h = history(vec![user("go")]);
        let runner = FakeRunner { run, parallel: |_| false };
        let options = AgentOptions { background, ..options(Arc::new(ScriptedProvider::new(script)), &h, runner) };
        let events = collect(options).await;
        assert!(answer_problems(&h.lock().unwrap()).is_empty());
        (events, tool_texts(&h))
    }

    #[tokio::test]
    async fn a_look_repeated_between_steps_that_find_something_new_never_ends_the_run() {
        // `git status` before each file of a review: the 10th ended the run, though every other step read a new file.
        let review = |i: usize| match i % 2 {
            0 => bash_call(&format!("s{i}"), "git status"),
            _ => read_call(&format!("r{i}"), &format!("f{i}"), serde_json::json!({})),
        };
        let (events, _) = answered((0..80).map(review).collect(), None, |c, _| format!("{}\n\n[exit code 0]", c.name)).await;
        assert_eq!(end(&events), Some(StopReason::End));
        assert!(tool_loops(&events).len() <= 1, "{:?}", tool_loops(&events));

        // A build watched with a sleep and a look a step: the 26th sleep ended the run, though the log grew each time.
        for look in ["bash", "process"] {
            let watch = |i: usize| match (i % 2, look) {
                (0, _) => bash_call(&format!("s{i}"), "sleep 60"),
                (_, "bash") => bash_call(&format!("l{i}"), "tail -3 build.log"),
                _ => tool_call(i, "process", serde_json::json!({"action": "logs", "name": "build"})),
            };
            let log = |c: &ToolCall, n: usize| {
                if c.id.starts_with('s') { "(no output)\n\n[exit code 0]".into() } else { format!("[{n}/300]\n\n[exit code 0]") }
            };
            let (events, _) = answered((0..80).map(watch).collect(), None, log).await;
            assert_eq!(end(&events), Some(StopReason::End), "{look}");
            // A log that doesn't grow still ends it.
            let stuck = |_: &ToolCall, _: usize| "(no output)\n\n[exit code 0]".into();
            let (events, _) = answered((0..80).map(watch).collect(), None, stuck).await;
            assert_eq!(end(&events), Some(StopReason::Loop), "{look}");
        }
    }

    #[tokio::test]
    async fn a_check_that_fails_until_its_done_can_be_polled_with_a_sleep() {
        // `gh pr checks` exits 8 while checks are pending: the third look was refused, the fifth ended the run.
        const PENDING: &str = "build\tpending\t0\thttps://github.com/x/y/runs/1\n\n[exit code 8]";
        let apart = |i: usize| bash_call(&format!("c{i}"), if i.is_multiple_of(2) { "sleep 60" } else { "gh pr checks 12" });
        let joined = |i: usize| bash_call(&format!("c{i}"), "sleep 60 && gh pr checks 12");
        for calls in [(0..24).map(apart).collect::<Vec<_>>(), (0..12).map(joined).collect()] {
            let last = calls.len() - 1;
            let checks = move |c: &ToolCall, n: usize| match n {
                _ if !c.arguments.contains("gh") => "(no output)\n\n[exit code 0]".into(),
                n if n == last => "build\tpass\n\n[exit code 0]".into(),
                _ => PENDING.into(),
            };
            let (events, texts) = answered(calls, None, checks).await;
            assert!(tool_loops(&events).is_empty());
            assert_eq!(texts.last().map(String::as_str), Some("build\tpass\n\n[exit code 0]"));
        }
        // One that never passes ends, and without a wait in between it's refused as before.
        let (events, _) = answered((0..60).map(joined).collect(), None, |_, _| PENDING.into()).await;
        assert_eq!(end(&events), Some(StopReason::Loop));
        let quick = |i: usize| bash_call(&format!("c{i}"), "gh pr checks 12");
        let (events, _) = answered((0..60).map(quick).collect(), None, |_, _| PENDING.into()).await;
        assert_eq!((tool_loops(&events), end(&events)), (vec![true, true, false], Some(StopReason::Loop)));
    }

    #[tokio::test]
    async fn a_failing_test_runs_again_after_a_command_that_edited_and_then_failed() {
        // The same test still fails after each fix, and each fix was made in the shell, in a command that failed too.
        let fix = |i: usize| match i % 2 {
            0 => bash_call(&format!("t{i}"), "cargo test"),
            _ => bash_call(&format!("e{i}"), &format!("sed -i 's/{i}/x/' src/a.rs && cargo clippy")),
        };
        let (events, texts) =
            answered((0..20).map(fix).collect(), None, |_, _| "test a::b ... FAILED\n\n[exit code 101]".into()).await;
        assert!(tool_loops(&events).is_empty());
        assert!(!texts.iter().any(|t| t.contains("not run")));
        // The same failing edit and test over and over is a loop.
        let same = |i: usize| bash_call(&format!("c{i}"), ["cargo test", "sed -i s/a/b/ gone.rs"][i % 2]);
        let (events, _) = answered((0..40).map(same).collect(), None, |_, _| "error: no\n\n[exit code 1]".into()).await;
        assert_eq!(end(&events), Some(StopReason::Loop));
    }

    #[tokio::test]
    async fn a_warning_about_reads_is_not_a_warning_about_a_failing_command() {
        // The first refusal of the test run said "you were warned and sent it again, so this is your final turn".
        let script = |i: usize| bash_call(&format!("c{i}"), if i < 4 { "git status" } else { "cargo test" });
        let output = |c: &ToolCall, _: usize| format!("x\n\n[exit code {}]", if c.arguments.contains("git") { 0 } else { 101 });
        let (events, texts) = answered((0..8).map(script).collect(), None, output).await;
        assert_eq!(tool_loops(&events), [true, true, true]);
        assert!(texts[6].starts_with("Marv: not run.") && !texts[6].contains("final turn"), "{}", texts[6]);
        assert!(texts[7].contains("final turn"));
    }

    #[tokio::test]
    async fn a_loop_over_the_pages_of_one_file_is_noticed() {
        // The same call reads on page by page and then starts over: three pages were a loop no guard saw.
        let read = |i: usize| read_call(&format!("c{i}"), "big.rs", serde_json::json!({}));
        let page = |c: &ToolCall, _: usize| match arg(c, "offset").as_u64().unwrap_or(1) {
            801 => "  801→z\n\n(Showing lines 801-900 of 900.)".into(),
            n => format!("  {n}→x\n\n(Showing lines {n}-{} of 900. Use offset={} to read more.)", n + 399, n + 400),
        };
        let (events, _) = answered((0..60).map(read).collect(), None, page).await;
        assert_eq!(tool_loops(&events), [true, true, true, true, true, true, false]);
        assert_eq!(end(&events), Some(StopReason::Loop));
    }

    #[tokio::test]
    async fn a_file_a_background_agent_may_be_changing_is_read_again() {
        // The 4th read was refused, and every one after it, so the model never saw the change.
        let working = crate::background::BackgroundReports::default();
        working.started();
        let read = |i: usize| read_call(&format!("c{i}"), "status.md", serde_json::json!({}));
        let status = |_: &ToolCall, n: usize| if n < 5 { "working".into() } else { "done".into() };
        let (events, texts) = answered((0..6).map(read).collect(), Some(working.clone()), status).await;
        assert_eq!((texts[5].as_str(), end(&events)), ("done", Some(StopReason::End)));
        // One that never changes still ends the run.
        let (events, _) = answered((0..20).map(read).collect(), Some(working), |_, _| "working".into()).await;
        assert_eq!(end(&events), Some(StopReason::Loop));
    }

    // Issue #81: a clone that can't work without network, re-sent with another tail each time.
    fn bash_call(id: &str, command: &str) -> ToolCall {
        ToolCall { id: id.into(), name: "bash".into(), arguments: serde_json::json!({ "command": command }).to_string() }
    }
    /// Every bash command fails like a clone without network, counting how many ran.
    fn offline(ran: Arc<AtomicUsize>) -> FakeRunner {
        let run: RunFn = Arc::new(move |c, _| {
            ran.fetch_add(1, Ordering::SeqCst);
            let out = "fatal: unable to access 'https://github.com/x/y/': Could not resolve host: github.com\n\n[exit code 128]";
            Box::pin(async move { Ok(ok(out, c.id.clone())) })
        });
        FakeRunner { run, parallel: |_| false }
    }
    const CLONE: &str = "git clone https://github.com/x/y";

    #[tokio::test]
    async fn a_command_failing_the_same_way_with_another_tail_each_time_warns_then_stops() {
        let tails = ["2>&1 | tail -2", "&& du -sh y", "|| true", "&& command -v tokei", "; ls", "; pwd"];
        let mut script: Vec<_> =
            tails.iter().enumerate().map(|(i, t)| use_tools(&[bash_call(&format!("c{i}"), &format!("{CLONE} {t}"))])).collect();
        // A probe in between doesn't hide it.
        script.insert(1, use_tools(&[bash_call("p", "echo test")]));
        let ran = Arc::new(AtomicUsize::new(0));
        let history = history(vec![user("go")]);
        let events = collect(options(Arc::new(ScriptedProvider::new(script)), &history, offline(ran.clone()))).await;
        assert_eq!(tool_loops(&events), [true, true, false]);
        assert_eq!(end(&events), Some(StopReason::Loop));
        // The two clones and the probe ran; the third clone got the note, the fourth the final turn, the fifth
        // stopped the run.
        assert_eq!(ran.load(Ordering::SeqCst), 3);
        let turns = history.lock().unwrap();
        let noted = turns.iter().any(|t| {
            matches!(t, ChatTurn::Tool { text, .. } if text.starts_with("Marv: not run. This command already failed 2 times"))
        });
        assert!(noted, "{turns:?}");
        let final_turn = turns.iter().any(|t| matches!(t, ChatTurn::Tool { text, .. } if text.contains("final turn")));
        assert!(final_turn, "{turns:?}");
    }

    // Greptile on #111: each call is checked when it's about to run, after the calls before it in the reply.
    #[tokio::test]
    async fn an_edit_earlier_in_the_same_reply_resets_the_failures_before_the_retry_runs() {
        let edit = ToolCall {
            id: "e".into(),
            name: "edit_file".into(),
            arguments: serde_json::json!({"path": "a.rs", "old": "x", "new": "y"}).to_string(),
        };
        let script = vec![
            use_tools(&[bash_call("c1", "cargo test")]),
            use_tools(&[bash_call("c2", "cargo test")]),
            use_tools(&[edit, bash_call("c3", "cargo test")]),
            say("Done."),
        ];
        let (bash_runs, edits) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (b, e) = (bash_runs.clone(), edits.clone());
        let run: RunFn = Arc::new(move |c, _| {
            let out = if c.name == "bash" {
                b.fetch_add(1, Ordering::SeqCst);
                "error[E0308]: mismatched types\n\n[exit code 101]"
            } else {
                e.fetch_add(1, Ordering::SeqCst);
                "Edited a.rs"
            };
            Box::pin(async move { Ok(ok(out, c.id.clone())) })
        });
        let runner = FakeRunner { run, parallel: |_| false };
        let events = collect(options(Arc::new(ScriptedProvider::new(script)), &history(vec![user("go")]), runner)).await;
        assert!(tool_loops(&events).is_empty());
        assert_eq!((edits.load(Ordering::SeqCst), bash_runs.load(Ordering::SeqCst)), (1, 3));
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn a_failing_command_runs_again_when_the_person_says_so_or_a_background_agent_reports() {
        // Refused before: "nothing changed in between", though the person had just started the server.
        for person in [true, false] {
            let (q, r) = (SendNow::new(), crate::background::BackgroundReports::default());
            if !person {
                r.started();
            }
            let ran = Arc::new(AtomicUsize::new(0));
            let (queue, reports, count) = (q.clone(), r.clone(), ran.clone());
            let run: RunFn = Arc::new(move |c, _| {
                let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                // The third try was refused; then the word comes, during another call.
                if c.name == "read_file" {
                    if person {
                        _ = queue.push("I started it, retry".into())
                    } else {
                        reports.finished("Fixed it.".into())
                    }
                    return Box::pin(async move { Ok(ok("text", c.id.clone())) });
                }
                let out = if n > 3 { "hi\n\n[exit code 0]" } else { "curl: (7) Failed to connect\n\n[exit code 7]" };
                Box::pin(async move { Ok(ok(out, c.id.clone())) })
            });
            let curl = |i: usize| use_tools(&[bash_call(&format!("c{i}"), "curl localhost:3000")]);
            let read = use_tools(&[read_call("r", "a", serde_json::json!({}))]);
            let script = vec![curl(1), curl(2), curl(3), read, curl(4), say("It answers.")];
            let h = history(vec![user("go")]);
            let runner = FakeRunner { run, parallel: |_| false };
            let provider = Arc::new(ScriptedProvider::new(script));
            let events = collect(AgentOptions { send_now: Some(q), background: Some(r), ..options(provider, &h, runner) }).await;
            assert_eq!(tool_loops(&events), [true], "only the third try, before the news");
            assert_eq!(tool_texts(&h).last().map(String::as_str), Some("hi\n\n[exit code 0]"), "person: {person}");
            assert_eq!(end(&events), Some(StopReason::End));
        }
    }

    #[tokio::test]
    async fn a_read_runs_again_after_a_compaction_took_its_result_away() {
        let read = |i: usize| use_tools(&[read_call(&format!("c{i}"), "a.ts", serde_json::json!({}))]);
        let mut script: Vec<_> = (1..=4).map(read).collect();
        script.push(say("Done."));
        let h = history(vec![user("go")]);
        let (steps, compacted) = (Arc::new(AtomicUsize::new(0)), h.clone());
        let on_full: OnFull = Arc::new(move || {
            let full = steps.fetch_add(1, Ordering::SeqCst) == 2;
            if full {
                *compacted.lock().unwrap() = vec![user("(summary)")];
            }
            Box::pin(async move { full })
        });
        let events =
            collect(AgentOptions { on_full: Some(on_full), ..options(Arc::new(ScriptedProvider::new(script)), &h, plain()) })
                .await;
        assert!(tool_loops(&events).is_empty());
        assert_eq!(tool_texts(&h), ["contents of a.ts"]);
    }

    #[tokio::test]
    async fn re_running_a_failing_command_after_an_edit_isnt_a_loop() {
        let write = ToolCall {
            id: "w".into(),
            name: "write_file".into(),
            arguments: serde_json::json!({"path": "a.rs", "content": "fixed"}).to_string(),
        };
        let script = vec![
            use_tools(&[bash_call("c1", CLONE)]),
            use_tools(&[bash_call("c2", CLONE)]),
            use_tools(&[write]),
            use_tools(&[bash_call("c3", CLONE)]),
            say("Done."),
        ];
        let ran = Arc::new(AtomicUsize::new(0));
        let events =
            collect(options(Arc::new(ScriptedProvider::new(script)), &history(vec![user("go")]), offline(ran.clone()))).await;
        assert!(tool_loops(&events).is_empty());
        assert_eq!(end(&events), Some(StopReason::End));
        assert_eq!(ran.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn rewrite_call_changes_a_call_before_it_enters_the_history_and_it_runs_as_rewritten() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            use_tools(&[ToolCall { id: "c1".into(), name: "mcp__x__ping".into(), arguments: r#"{"a":1}"#.into() }]),
            say("Done."),
        ]));
        let ran = Arc::new(Mutex::new(Vec::new()));
        let record = ran.clone();
        let run: RunFn = Arc::new(move |c, _| {
            record.lock().unwrap().push(c.name.clone());
            Box::pin(async move { Ok(ok("ok", c.name.clone())) })
        });
        let rewrite: RewriteCall = Arc::new(|c| {
            (c.name == "mcp__x__ping").then(|| ToolCall {
                name: "mcp_call".into(),
                arguments: format!(r#"{{"tool":"mcp__x__ping","arguments":{}}}"#, c.arguments),
                ..c.clone()
            })
        });
        collect(AgentOptions {
            rewrite_call: Some(rewrite),
            tools: vec![],
            ..options(provider.clone(), &history(vec![user("ping")]), FakeRunner { run, parallel: |_| false })
        })
        .await;
        assert_eq!(*ran.lock().unwrap(), ["mcp_call"]);
        assert_eq!(
            provider.requests()[1].0[1],
            ChatTurn::Assistant {
                text: "".into(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "mcp_call".into(),
                    arguments: r#"{"tool":"mcp__x__ping","arguments":{"a":1}}"#.into()
                }],
                reasoning: None
            }
        );
    }

    // "Send now": the person's message at the next step boundary.

    /// A runner whose calls each push `text` into `q` while they run (the person typed it then).
    fn sending(q: &SendNow, text: &'static str) -> FakeRunner {
        let q = q.clone();
        let run: RunFn = Arc::new(move |c, cancel| {
            let _ = q.push(text.to_string());
            fake_tool()(c, cancel)
        });
        FakeRunner { run, parallel: |_| true }
    }

    #[tokio::test]
    async fn sent_now_while_tools_run_goes_in_after_every_result_of_the_step_before_the_next_request() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts"), call("c2", "b.ts")]), say("Done.")]));
        let q = SendNow::new();
        let h = history(vec![user("go")]);
        let events =
            collect(AgentOptions { send_now: Some(q.clone()), ..options(provider.clone(), &h, sending(&q, "also b")) }).await;
        let requests = provider.requests();
        let second = &requests[1].0;
        // Both calls ran (nothing was stopped for it), their results first, in call order, then the person's words.
        // Each call pushed it once: two messages, one user turn (never two in a row), in order.
        assert!(matches!(
            &second[second.len() - 3..],
            [ChatTurn::Tool { call_id: a, .. }, ChatTurn::Tool { call_id: b, .. }, ChatTurn::User { text, .. }]
                if a == "c1" && b == "c2" && text == "also b\n\nalso b"
        ));
        // Appended, not inserted: the second request starts with the first one (prompt cache).
        assert_eq!(second[..requests[0].0.len()], requests[0].0[..]);
        // The event comes once it's in the history, after the step's tool ends.
        let last_end = events.iter().rposition(|e| matches!(e, LoopEvent::ToolEnd { .. })).unwrap();
        let first_sent = events.iter().position(|e| matches!(e, LoopEvent::SentNow { .. })).unwrap();
        assert!(first_sent > last_end);
        assert_eq!(count(&events, |e| matches!(e, LoopEvent::SentNow { text } if text == "also b")), 2);
        assert_eq!(end(&events), Some(StopReason::End));
        assert!(q.close().is_empty());
    }

    #[tokio::test]
    async fn sent_now_follows_after_steps_note() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("Fixed.")]));
        let q = SendNow::new();
        let mut runner = sending(&q, "and the tests");
        runner.parallel = |_| false;
        collect(AgentOptions {
            send_now: Some(q.clone()),
            after_step: after_step(|_| Some("Marv: 1 new error".into())),
            ..options(provider.clone(), &history(vec![user("go")]), runner)
        })
        .await;
        let second = &provider.requests()[1].0;
        // The note was never sent: the person's words join it, after a blank line.
        assert_eq!(second.last(), Some(&user("Marv: 1 new error\n\nand the tests")));
        assert!(!matches!(&second[second.len() - 2], ChatTurn::User { .. }));
    }

    #[tokio::test]
    async fn sent_now_during_a_plain_answer_is_read_by_one_more_step() {
        let provider = Arc::new(ScriptedProvider::new(vec![say("Done."), say("Sure, b too.")]));
        let q = SendNow::new();
        let h = history(vec![user("go")]);
        let mut events = Vec::new();
        let mut stream =
            std::pin::pin!(run_agent(AgentOptions { send_now: Some(q.clone()), ..options(provider.clone(), &h, plain()) }));
        while let Some(event) = stream.next().await {
            // Typed while the reply streams: the run would end after it.
            if matches!(event, LoopEvent::TextDelta(_)) && events.is_empty() {
                q.push("and b".into()).unwrap();
            }
            events.push(event);
        }
        assert_eq!(provider.requests().len(), 2);
        assert_eq!(snapshot(&h), [user("go"), said("Done."), user("and b"), said("Sure, b too.")]);
        assert_eq!(count(&events, |e| matches!(e, LoopEvent::SentNow { .. })), 1);
        // Ahead of #90's "continue": no announced-step event either way here, and the run ends normally.
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn sent_now_before_the_first_request_goes_right_after_the_turns_message() {
        let provider = Arc::new(ScriptedProvider::new(vec![say("Ok.")]));
        let q = SendNow::new();
        q.push("in Rust".into()).unwrap();
        collect(AgentOptions { send_now: Some(q.clone()), ..options(provider.clone(), &history(vec![user("go")]), plain()) })
            .await;
        assert_eq!(provider.requests()[0].0, [user("go\n\nin Rust")]);
    }

    #[tokio::test]
    async fn sent_now_is_never_delivered_after_a_stop_or_a_decline_it_stays_for_the_session() {
        // A decline ends the run: the message isn't read, and the session gets it back.
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("never asked")]));
        let q = SendNow::new();
        let q2 = q.clone();
        let run: RunFn = Arc::new(move |c, cancel| {
            let _ = q2.push("do it this way".into());
            Box::pin(async move { Ok(ToolRun { declined: true, ..fake_tool()(c, cancel).await? }) })
        });
        let h = history(vec![user("go")]);
        let events = collect(AgentOptions {
            send_now: Some(q.clone()),
            ..options(provider.clone(), &h, FakeRunner { run, parallel: |_| false })
        })
        .await;
        assert_eq!(end(&events), Some(StopReason::Declined));
        assert_eq!(count(&events, |e| matches!(e, LoopEvent::SentNow { .. })), 0);
        assert!(!snapshot(&h).contains(&user("do it this way")));
        assert_eq!(q.close(), ["do it this way"]);

        // A stop while a tool runs: the call is answered "interrupted", the message stays waiting.
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("never asked")]));
        let q = SendNow::new();
        let (q2, stop) = (q.clone(), CancellationToken::new());
        let stopper = stop.clone();
        let run: RunFn = Arc::new(move |c, cancel| {
            let _ = q2.push("wait".into());
            stopper.cancel();
            fake_tool()(c, cancel)
        });
        let h = history(vec![user("go")]);
        let events = collect(AgentOptions {
            send_now: Some(q.clone()),
            cancel: stop,
            ..options(provider.clone(), &h, FakeRunner { run, parallel: |_| false })
        })
        .await;
        assert_eq!(end(&events), Some(StopReason::Aborted));
        assert_eq!(provider.requests().len(), 1);
        assert!(!snapshot(&h).contains(&user("wait")));
        assert_eq!(q.close(), ["wait"]);
    }

    #[tokio::test]
    async fn a_history_that_isnt_at_a_step_boundary_keeps_the_message_waiting() {
        // Whatever the phase: with a call still unanswered at the end of the history, nothing is appended.
        let h = history(vec![
            user("go"),
            ChatTurn::Assistant { text: String::new(), tool_calls: vec![call("c1", "a")], reasoning: None },
        ]);
        let q = SendNow::new();
        q.push("now".into()).unwrap();
        let provider = Arc::new(ScriptedProvider::new(vec![]));
        let mut state = LoopState::new(AgentOptions { send_now: Some(q.clone()), ..options(provider, &h, plain()) });
        assert!(!state.deliver_sent_now());
        assert!(state.queue.is_empty());
        assert_eq!(snapshot(&h).len(), 2);
        h.lock().unwrap().push(tool("c1", "ok"));
        assert!(state.deliver_sent_now());
        assert_eq!(snapshot(&h).last(), Some(&user("now")));
        assert!(matches!(state.queue.pop_front(), Some(LoopEvent::SentNow { text }) if text == "now"));
    }

    #[tokio::test]
    async fn sent_now_after_an_empty_reply_waits_rather_than_follow_or_rewrite_the_sent_message() {
        let empty = vec![ProviderEvent::Done { reason: Some("stop".into()) }];
        let provider = Arc::new(ScriptedProvider::new(vec![empty, say("Ok."), say("And b.")]));
        let q = SendNow::new();
        let h = history(vec![user("go")]);
        let mut stream =
            std::pin::pin!(run_agent(AgentOptions { send_now: Some(q.clone()), ..options(provider.clone(), &h, plain()) }));
        while let Some(event) = stream.next().await {
            if matches!(event, LoopEvent::EmptyReply { .. }) {
                q.push("and b".into()).unwrap();
            }
        }
        let requests = provider.requests();
        // The retry is the same request (cached): "go" was sent, so it isn't rewritten and nothing follows it.
        assert_eq!(requests[1].0, requests[0].0);
        assert_eq!(requests[2].0, [user("go"), said("Ok."), user("and b")]);
    }

    // #319: background subagents' reports.

    /// A runner whose calls each finish one background subagent with `report` while they run.
    fn reporting(r: &crate::background::BackgroundReports, report: &'static str) -> FakeRunner {
        let r = r.clone();
        let run: RunFn = Arc::new(move |c, cancel| {
            r.finished(report.to_string());
            fake_tool()(c, cancel)
        });
        FakeRunner { run, parallel: |_| true }
    }

    #[tokio::test]
    async fn a_background_report_goes_in_once_at_the_next_step_boundary_after_the_persons_words() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("Done."), say("Never.")]));
        let r = crate::background::BackgroundReports::new();
        r.started();
        let q = SendNow::new();
        let h = history(vec![user("go")]);
        let mut runner = reporting(&r, "[Marv: agent-1 finished]");
        let sending_q = q.clone();
        let inner = runner.run.clone();
        runner.run = Arc::new(move |c, cancel| {
            let _ = sending_q.push("also b".into());
            inner(c, cancel)
        });
        let events = collect(AgentOptions {
            send_now: Some(q.clone()),
            background: Some(r.clone()),
            ..options(provider.clone(), &h, runner)
        })
        .await;
        let requests = provider.requests();
        assert_eq!(requests.len(), 2, "delivered once, and nothing more after the plain answer");
        assert_eq!(requests[1].0.last(), Some(&ChatTurn::user("also b\n\n[Marv: agent-1 finished]")));
        assert_eq!(
            count(
                &events,
                |e| matches!(e, LoopEvent::Note { kind: NoteKind::BackgroundAgent, text } if text.contains("agent-1"))
            ),
            1
        );
        assert!(r.is_empty());
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn without_waiting_a_plain_answer_ends_the_run_and_a_later_report_waits_for_the_next_one() {
        let provider = Arc::new(ScriptedProvider::new(vec![say("Started it."), say("Read it.")]));
        let r = crate::background::BackgroundReports::new();
        r.started();
        let h = history(vec![user("go")]);
        let events = collect(AgentOptions { background: Some(r.clone()), ..options(provider.clone(), &h, plain()) }).await;
        assert_eq!(end(&events), Some(StopReason::End));
        assert_eq!(provider.requests().len(), 1);
        // It finishes after the turn: the next turn's first request carries it, after the person's new message.
        r.finished("[Marv: report]".into());
        h.lock().unwrap().push(user("next"));
        collect(AgentOptions { background: Some(r.clone()), ..options(provider.clone(), &h, plain()) }).await;
        assert_eq!(provider.requests()[1].0.last(), Some(&ChatTurn::user("next\n\n[Marv: report]")));
    }

    #[tokio::test]
    async fn waiting_for_background_holds_the_run_until_the_report_and_reads_it() {
        let provider = Arc::new(ScriptedProvider::new(vec![say("Waiting on it."), say("Final, with the report.")]));
        let r = crate::background::BackgroundReports::new();
        r.started();
        let h = history(vec![user("go")]);
        let finisher = {
            let r = r.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                r.finished("[Marv: late report]".into());
            })
        };
        let events = collect(AgentOptions {
            background: Some(r.clone()),
            wait_for_background: true,
            ..options(provider.clone(), &h, plain())
        })
        .await;
        finisher.await.unwrap();
        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].0.last(), Some(&ChatTurn::user("[Marv: late report]")));
        assert_eq!(end(&events), Some(StopReason::End));
    }

    #[tokio::test]
    async fn waiting_for_background_stops_with_a_stop() {
        let provider = Arc::new(ScriptedProvider::new(vec![say("Waiting on it.")]));
        let r = crate::background::BackgroundReports::new();
        r.started();
        let cancel = CancellationToken::new();
        let stopper = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                cancel.cancel();
            })
        };
        let events = collect(AgentOptions {
            background: Some(r.clone()),
            wait_for_background: true,
            cancel,
            ..options(provider.clone(), &history(vec![user("go")]), plain())
        })
        .await;
        stopper.await.unwrap();
        assert_eq!(end(&events), Some(StopReason::Aborted));
        assert_eq!(r.running(), 1, "the subagent itself isn't the loop's to stop");
    }

    /// A run with `max_steps` 1 whose only step's call runs while the person sends "and b"; `on_limit` answers.
    async fn at_the_limit(answer: Option<LimitAnswer>) -> (Arc<ScriptedProvider>, SendNow, Vec<LoopEvent>) {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("Wrapped up.")]));
        let q = SendNow::new();
        let mut runner = sending(&q, "and b");
        runner.parallel = |_| false;
        let on_limit: Option<OnLimit> = answer.map(|a| -> OnLimit { Arc::new(move |_| Box::pin(async move { a })) });
        let events = collect(AgentOptions {
            send_now: Some(q.clone()),
            max_steps: 1,
            on_limit,
            wrap_up_at_limit: true,
            ..options(provider.clone(), &history(vec![user("go")]), runner)
        })
        .await;
        (provider, q, events)
    }

    #[tokio::test]
    async fn sent_now_waits_at_the_step_limit_goes_in_on_continue_and_comes_back_on_a_stop() {
        let mentions = |p: &ScriptedProvider| {
            p.requests().iter().any(|(h, _)| h.iter().any(|t| matches!(t, ChatTurn::User { text, .. } if text.contains("and b"))))
        };
        // "Continue": read by the next request.
        let (provider, q, _) = at_the_limit(Some(LimitAnswer::Continue)).await;
        assert!(mentions(&provider));
        assert!(q.close().is_empty());
        // "Stop": not read, and back to the person.
        let (provider, q, events) = at_the_limit(Some(LimitAnswer::Stop)).await;
        assert!(!mentions(&provider));
        assert_eq!(end(&events), Some(StopReason::MaxSteps));
        assert_eq!(q.close(), ["and b"]);
        // A hard stop's wrap-up reply doesn't get it either.
        let (provider, q, events) = at_the_limit(None).await;
        assert_eq!(provider.requests().len(), 2);
        assert!(!mentions(&provider));
        assert_eq!(end(&events), Some(StopReason::MaxSteps));
        assert_eq!(q.close(), ["and b"]);
    }

    #[tokio::test]
    async fn sent_now_during_a_plain_answer_at_the_limit_ends_the_turn_and_comes_back() {
        let provider = Arc::new(ScriptedProvider::new(vec![say("Done.")]));
        let q = SendNow::new();
        let h = history(vec![user("go")]);
        let mut events = Vec::new();
        let mut stream = std::pin::pin!(run_agent(AgentOptions {
            send_now: Some(q.clone()),
            max_steps: 1,
            ..options(provider.clone(), &h, plain())
        }));
        while let Some(event) = stream.next().await {
            if matches!(event, LoopEvent::TextDelta(_)) && events.is_empty() {
                q.push("and b".into()).unwrap();
            }
            events.push(event);
        }
        assert_eq!(provider.requests().len(), 1);
        assert_eq!(end(&events), Some(StopReason::End));
        assert_eq!(q.close(), ["and b"]);
    }

    #[tokio::test]
    async fn sent_now_during_an_overflow_recovery_goes_in_once_and_requests_keep_alternating() {
        let provider =
            Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), overflow(), say("Done."), say("And b.")]));
        let h = history(vec![user("go")]);
        let q = SendNow::new();
        // The person types while the history is being made to fit.
        let (hook, attempts) = on_overflow(&h, vec![OverflowOutcome::Recovered]);
        let typed = q.clone();
        let hook: OnOverflow = Arc::new(move |error, attempt| {
            typed.push("and b".into()).unwrap();
            hook(error, attempt)
        });
        let events = collect(AgentOptions {
            on_overflow: Some(hook),
            send_now: Some(q.clone()),
            ..options(provider.clone(), &h, plain())
        })
        .await;
        assert_eq!(*attempts.lock().unwrap(), [0]);
        let requests = provider.requests();
        // The resend is the fitted history as the hook left it: the message waits for the next boundary.
        assert_eq!(requests[2].0, [user("fitted")]);
        // Then it goes in once, as its own turn after the reply: never merged into "fitted", which the resend carried.
        assert_eq!(requests[3].0, [user("fitted"), said("Done."), user("and b")]);
        for (n, (sent, _)) in requests.iter().enumerate() {
            let roles: Vec<bool> =
                sent.iter().filter(|t| !matches!(t, ChatTurn::Tool { .. })).map(|t| matches!(t, ChatTurn::User { .. })).collect();
            assert!(roles.windows(2).all(|w| !(w[0] && w[1])), "request {n}: {sent:?}");
        }
        assert_eq!(count(&events, |e| matches!(e, LoopEvent::SentNow { .. })), 1);
        assert_eq!(end(&events), Some(StopReason::End));
        assert!(q.close().is_empty());
    }

    // marv-rs: the run's deadline (`marv -p --time-limit`), the module doc's "Run deadline".

    #[test]
    fn the_deadline_margin_is_a_quarter_of_the_budget_at_most_90_s() {
        assert_eq!(deadline_margin(Duration::from_secs(120)), Duration::from_secs(30));
        assert_eq!(deadline_margin(Duration::from_secs(600)), DEADLINE_WRAP_UP_MAX);
        assert_eq!(deadline_margin(Duration::ZERO), Duration::ZERO);
        let soon = std::time::Instant::now() + Duration::from_secs(300);
        assert!(time_left_note(Some(soon)).starts_with("\n[time left in this run: 4m 5"), "{}", time_left_note(Some(soon)));
        assert_eq!(time_left_note(None), "");
        assert!(deadline_note(Duration::from_secs(42)).contains("About 42 s are left"));
    }

    fn notes_in(turns: &[ChatTurn]) -> usize {
        turns
            .iter()
            .filter(|t| matches!(t, ChatTurn::User { text, .. } if text.contains("before the time limit stops this run")))
            .count()
    }

    #[tokio::test]
    async fn near_the_deadline_the_model_is_told_once_and_every_result_says_the_time_left() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            use_tools(&[call("c1", "a.ts")]),
            use_tools(&[call("c2", "b.ts")]),
            say("Saved."),
        ]));
        let h = history(vec![user("go")]);
        let mut o = options(provider.clone(), &h, plain());
        o.deadline = Some(std::time::Instant::now() + Duration::from_secs(60));
        let mut state = LoopState::new(o);
        // A margin wider than the time left: the first step is already within it (a real run reaches it later).
        state.margin = Duration::from_secs(120);
        let mut events = Vec::new();
        while let Some(event) = state.next_event().await {
            events.push(event);
        }
        assert_eq!(end(&events), Some(StopReason::End));
        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        // In from the first request on, once, appended (each request starts with the one before: the cache holds).
        assert!(requests.iter().all(|(turns, _)| notes_in(turns) == 1));
        assert!(requests[1].0.starts_with(&requests[0].0) && requests[2].0.starts_with(&requests[1].0));
        assert!(requests.iter().all(|(_, o)| o.tool_choice == ToolChoice::Auto), "tools stay on: saving takes a call");
        // Every tool's result (read_file here, not only bash) ends with the time left.
        let texts = tool_texts(&h);
        assert_eq!(texts.len(), 2);
        for (text, path) in texts.iter().zip(["a.ts", "b.ts"]) {
            assert!(text.starts_with(&format!("contents of {path}\n[time left in this run: 0m 5")), "{text}");
        }
    }

    #[tokio::test]
    async fn without_a_deadline_there_is_no_note_and_no_footer() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("Done.")]));
        let h = history(vec![user("go")]);
        let events = collect(options(provider.clone(), &h, plain())).await;
        assert_eq!(end(&events), Some(StopReason::End));
        assert_eq!(tool_texts(&h), ["contents of a.ts"]);
        assert!(provider.requests().iter().all(|(turns, _)| notes_in(turns) == 0));
    }

    #[tokio::test]
    async fn the_deadline_note_and_the_time_left_footers_are_logged_as_the_model_got_them() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "a.ts")]), say("Saved.")]));
        let h = history(vec![user("go")]);
        let mut o = options(provider, &h, plain());
        o.deadline = Some(std::time::Instant::now() + Duration::from_secs(60));
        let mut state = LoopState::new(o);
        state.margin = Duration::from_secs(120);
        let mut events = Vec::new();
        while let Some(event) = state.next_event().await {
            events.push(event);
        }
        let deadline = notes(&events, NoteKind::Deadline);
        assert_eq!(deadline.len(), 1);
        assert!(matches!(snapshot(&h)[0].clone(), ChatTurn::User { text, .. } if text.ends_with(&deadline[0])));
        let footers = notes(&events, NoteKind::TimeLeft);
        assert_eq!(footers.len(), 1);
        assert!(tool_texts(&h)[0].ends_with(&footers[0]), "{footers:?}");
    }

    /// The first request reasons and never ends (ignoring its stop, as a slow provider might); later ones answer.
    struct ReasonsForever {
        requests: Mutex<Vec<(Vec<ChatTurn>, CancellationToken)>>,
        first: Vec<ProviderEvent>,
    }
    impl Provider for ReasonsForever {
        fn name(&self) -> &str {
            "reasons-forever"
        }
        fn context_length(&self) -> Option<u64> {
            None
        }
        fn stream(&self, history: &[ChatTurn], options: StreamOptions) -> EventStream {
            let mut requests = self.requests.lock().unwrap();
            requests.push((history.to_vec(), options.cancel));
            if requests.len() == 1 {
                Box::pin(futures::stream::iter(self.first.clone()).chain(futures::stream::pending()))
            } else {
                Box::pin(futures::stream::iter(say("Saved; done.")))
            }
        }
    }

    async fn run_to_the_margin(first: Vec<ProviderEvent>) -> (Arc<ReasonsForever>, History, Vec<LoopEvent>) {
        let provider = Arc::new(ReasonsForever { requests: Mutex::default(), first });
        let h = history(vec![user("go")]);
        let mut o =
            AgentOptions::new(provider.clone(), h.clone(), "S".into(), specs(), Arc::new(plain()), CancellationToken::new());
        o.deadline = Some(std::time::Instant::now() + Duration::from_millis(1500));
        let mut state = LoopState::new(o);
        // The margin starts 0.2 s in.
        state.margin = Duration::from_millis(1300);
        let events = tokio::time::timeout(Duration::from_secs(10), async {
            let mut events = Vec::new();
            while let Some(event) = state.next_event().await {
                events.push(event);
            }
            events
        })
        .await
        .expect("the run ended");
        (provider, h, events)
    }

    #[tokio::test]
    async fn a_reply_still_only_reasoning_when_the_margin_starts_is_dropped_and_asked_again_with_the_note() {
        // TB 2026-11-06 dna-insert: the last request started 317 s before the deadline and reasoned until it.
        let (provider, h, events) = run_to_the_margin(vec![ProviderEvent::ThinkingDelta("Let me reconsider…".into())]).await;
        assert_eq!(end(&events), Some(StopReason::End));
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].1.is_cancelled(), "only the dropped request was stopped");
        assert!(!requests[1].1.is_cancelled());
        // The second request is the first plus the note (nothing of the dropped reply), and the note is logged.
        assert_eq!(notes_in(&requests[0].0), 0);
        assert_eq!(notes_in(&requests[1].0), 1);
        assert_eq!(notes(&events, NoteKind::Deadline).len(), 1);
        assert!(!format!("{:?}", snapshot(&h)).contains("reconsider"));
        assert!(events.iter().any(|e| matches!(e, LoopEvent::Assistant { text } if text == "Saved; done.")));
    }

    #[tokio::test]
    async fn a_reply_already_writing_when_the_margin_starts_is_left_to_finish() {
        // Its text (or the call saving the deliverable) would be lost: the deadline itself still stops it.
        let (provider, _h, events) = run_to_the_margin(vec![ProviderEvent::TextDelta("Writing the report".into())]).await;
        assert_eq!(end(&events), Some(StopReason::TimeLimit));
        assert_eq!(provider.requests.lock().unwrap().len(), 1);
        assert!(notes(&events, NoteKind::Deadline).is_empty());
    }

    /// A reply that streams a little, then never ends (and ignores the stop), as a model deep in reasoning would.
    struct Hanging;
    impl Provider for Hanging {
        fn name(&self) -> &str {
            "hanging"
        }
        fn context_length(&self) -> Option<u64> {
            None
        }
        fn stream(&self, _history: &[ChatTurn], _options: StreamOptions) -> EventStream {
            let start = futures::stream::iter(vec![ProviderEvent::TextDelta("Writing the report".into())]);
            Box::pin(start.chain(futures::stream::pending()))
        }
    }

    #[tokio::test]
    async fn at_the_deadline_a_reply_in_flight_is_dropped_and_the_run_ends_time_limit() {
        let h = history(vec![user("go")]);
        let mut o =
            AgentOptions::new(Arc::new(Hanging), h.clone(), "S".into(), specs(), Arc::new(plain()), CancellationToken::new());
        o.deadline = Some(std::time::Instant::now() + Duration::from_millis(300));
        let events = tokio::time::timeout(Duration::from_secs(10), collect(o)).await.expect("the run ended at its deadline");
        assert_eq!(end(&events), Some(StopReason::TimeLimit));
        assert!(events.iter().any(|e| matches!(e, LoopEvent::Error(m) if m == TIME_LIMIT_MESSAGE)));
        // What streamed so far is kept, so `marv -p` has a reply to print.
        assert!(events.iter().any(|e| matches!(e, LoopEvent::Assistant { text } if text == "Writing the report")));
        assert_eq!(snapshot(&h).last(), Some(&said("Writing the report")));
    }

    #[tokio::test]
    async fn at_the_deadline_running_tools_are_stopped_and_the_rest_not_run() {
        let provider = Arc::new(ScriptedProvider::new(vec![use_tools(&[call("c1", "slow"), call("c2", "next")])]));
        let h = history(vec![user("go")]);
        // The first call runs until it's stopped, as a long command would.
        let run: RunFn = Arc::new(|_, cancel| {
            Box::pin(async move {
                cancel.cancelled().await;
                Ok(ok("stopped", "slow"))
            })
        });
        let mut o = options(provider, &h, FakeRunner { run, parallel: |_| false });
        o.deadline = Some(std::time::Instant::now() + Duration::from_millis(300));
        let events = tokio::time::timeout(Duration::from_secs(10), collect(o)).await.expect("the run ended at its deadline");
        assert_eq!(end(&events), Some(StopReason::TimeLimit));
        let texts = tool_texts(&h);
        assert!(texts[0].starts_with("stopped\n[time left in this run: 0m 00s]"), "{}", texts[0]);
        assert_eq!(texts[1], not_run::TIME_LIMIT);
    }

    #[tokio::test]
    async fn a_persons_stop_under_a_deadline_is_still_aborted() {
        let provider = Arc::new(ScriptedProvider::new(vec![say("hi")]));
        let h = history(vec![user("go")]);
        let mut o = options(provider, &h, plain());
        o.deadline = Some(std::time::Instant::now() + Duration::from_secs(60));
        o.cancel.cancel();
        let events = collect(o).await;
        assert_eq!(end(&events), Some(StopReason::Aborted));
        assert!(!events.iter().any(|e| matches!(e, LoopEvent::Error(m) if m == TIME_LIMIT_MESSAGE)));
    }

    #[tokio::test]
    async fn a_run_that_starts_past_its_deadline_ends_without_a_request() {
        let provider = Arc::new(ScriptedProvider::new(vec![say("hi")]));
        let h = history(vec![user("go")]);
        let mut o = options(provider.clone(), &h, plain());
        o.deadline = Some(std::time::Instant::now());
        let events = collect(o).await;
        assert_eq!(end(&events), Some(StopReason::TimeLimit));
        assert!(provider.requests().is_empty());
    }
}
