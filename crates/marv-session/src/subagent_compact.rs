//! Making a subagent's conversation fit its window (marv-rs; Marv's subagents never compacted and died with the
//! provider's error, on exactly the long explorations worth delegating to them).
//!
//! The same machinery as the main agent's (`marv_agent::compact`), on the subagent's own history, provider, system
//! prompt and tools:
//! - **Nearly full** ([`Compactor::if_full`], the loop's `on_full`): past 85% of the window, or the user's
//!   `compactTokens`, the conversation is replaced by the model's own summary.
//! - **Too long** ([`Compactor::recover`], the loop's `on_overflow`): a summary asked over a cut-down history at 70, 50
//!   and 35% of the window, then the oldest turns are dropped with no request.
//!
//! What it was asked (its task, the follow-up it works on, and what it was told while it ran) is put after the summary
//! word for word: nobody can repeat it to a subagent. Differences from the main agent: always the v1 summary (no `compaction: v2`), no saved pages
//! (a subagent has no `recall`), no preCompact hooks and no compaction notice. A summary's tokens count like any of its
//! requests'.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use marv_agent::History;
use marv_agent::agent::{OnFull, OnOverflow, OverflowOutcome};
use marv_agent::compact::{
    COMPACT_AT, COMPACTED_PREFIX, MESSAGE_CUT, MID_TURN_NOTE, OverflowRoom, SummarizeOptions, SummaryKind, TAINTED_DROP_NOTE,
    apply_drop, compacted_history, cut_with, fit_for_summary, is_ack, plan_drop, push_user, summarize, summary_instructions,
};
use marv_core::{ChatTurn, ToolSpec, Usage, estimate_tokens};
use marv_provider::Provider;
use marv_provider::errors::is_context_overflow;
use marv_sandbox::TaintState;
use tokio_util::sync::CancellationToken;

use crate::instructions::NestedInstructions;
use crate::session::{MAX_COMPACT_FAILURES, may_compact_again};

/// Before what a subagent was asked, after its summary or its dropped turns.
const ASKED: &str = "What you were asked, word for word:";
/// The main agent's `DROPPED_NOTE` says to ask the user, whom a subagent can't.
const DROPPED: &str =
    "(Automatic note from Marv) Older messages were dropped to fit the context window; look again at what you still need.";

pub(crate) struct Compactor {
    pub provider: Arc<dyn Provider>,
    pub system: String,
    pub tools: Vec<ToolSpec>,
    pub history: History,
    /// Its task, then the follow-up this run is for, then what it was told meanwhile ([`Self::told`]).
    pub asked: Mutex<Vec<String>>,
    pub taint: Arc<TaintState>,
    /// Its nested instruction files: the results that carried them go with the summary, so they're given again.
    pub nested: Option<Arc<NestedInstructions>>,
    pub cancel: CancellationToken,
    /// Its model's window, when known without the provider saying it.
    pub window: Option<u64>,
    /// The user's `compactTokens`.
    pub compact_tokens: Option<u64>,
    pub on_usage: Arc<dyn Fn(&Usage) + Send + Sync>,
    pub measured: Mutex<Measured>,
    /// Tokens its summaries took, not yet in the subagent's total ([`Self::take_spent`]).
    pub spent: AtomicU64,
}

#[derive(Default)]
pub(crate) struct Measured {
    /// The last request's prompt and reply, unless the history was replaced since.
    last: Option<u64>,
    failures: u32,
    failed_at: Option<u64>,
    /// The overflow level that last worked in this step.
    level: Option<u32>,
    last_attempt: bool,
}

impl Compactor {
    pub fn on_full(self: &Arc<Self>) -> OnFull {
        let this = self.clone();
        Arc::new(move || {
            let this = this.clone();
            Box::pin(async move { this.if_full().await })
        })
    }

    pub fn on_overflow(self: &Arc<Self>) -> OnOverflow {
        let this = self.clone();
        Arc::new(move |error, attempt| {
            let this = this.clone();
            Box::pin(async move { this.recover(&error, attempt).await })
        })
    }

    /// A request of the subagent's loop was counted.
    pub fn used(&self, usage: &Usage) {
        self.measured().last = Some(usage.prompt_tokens + usage.completion_tokens);
    }

    /// A message reached it while it runs.
    pub fn told(&self, text: String) {
        self.asked_so_far().push(text);
    }

    fn asked_so_far(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.asked.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn take_spent(&self) -> u64 {
        self.spent.swap(0, Ordering::SeqCst)
    }

    fn measured(&self) -> std::sync::MutexGuard<'_, Measured> {
        self.measured.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn window(&self) -> Option<u64> {
        self.provider.context_length().or(self.window).filter(|w| *w > 0)
    }

    /// True when it was nearly full and now starts from a summary.
    async fn if_full(&self) -> bool {
        let window = self.window();
        let limits = [window.map(|w| (w as f64 * COMPACT_AT) as u64), self.compact_tokens];
        let Some(threshold) = limits.into_iter().flatten().min() else { return false };
        let now = {
            let m = self.measured();
            if m.last.is_none_or(|last| last < threshold) || !may_compact_again(m.failures, m.failed_at, m.last, window) {
                return false;
            }
            m.last
        };
        let history = self.history();
        let Err(error) = self.summarize(&history, threshold / 4).await else { return true };
        self.failed(now);
        !self.cancel.is_cancelled() && is_context_overflow(&error) && self.recover(&error, 0).await == OverflowOutcome::Recovered
    }

    async fn recover(&self, error: &str, attempt: u32) -> OverflowOutcome {
        let (mut level, last_attempt) = {
            let mut m = self.measured();
            if attempt == 0 {
                (m.level, m.last_attempt) = (None, false);
            }
            (attempt.max(m.level.map_or(0, |l| l + 1)), m.last_attempt)
        };
        let before = self.measured().last;
        let history = self.history();
        let room = OverflowRoom::measure(&history, &self.system, &self.tools, self.window(), error);
        let instruction = summary_instructions(SummaryKind::V1, None);
        let keep = summary_head(&history);
        // The turn with what it works on now, if a summary hasn't replaced it: never left out of what's summarized.
        let newest = self.asked_so_far().last().and_then(|asked| {
            history.iter().rposition(|t| matches!(t, ChatTurn::User { text, .. } if text.contains(asked.as_str())))
        });
        loop {
            if level > 3 {
                return OverflowOutcome::Failed(if last_attempt { room.no_room() } else { error.to_string() });
            }
            if level == 3 || self.measured().failures >= MAX_COMPACT_FAILURES {
                let (budget, last) = match room.drop_budget() {
                    Ok(budget) => budget,
                    Err(why) => return OverflowOutcome::Failed(why),
                };
                self.drop_oldest(&history, budget, keep);
                let mut m = self.measured();
                (m.level, m.last_attempt) = (Some(3), last);
                return OverflowOutcome::Recovered;
            }
            let Some(budget) = room.summary_budget(level, &instruction) else {
                level += 1;
                continue;
            };
            let Err(error) = self.summarize(&fit_for_summary(&history, budget, keep, newest), budget / 2).await else {
                self.measured().level = Some(level);
                return OverflowOutcome::Recovered;
            };
            if self.cancel.is_cancelled() {
                return OverflowOutcome::Stopped;
            }
            self.failed(before);
            // Not a smaller one when the summary failed otherwise (a tool call, a cut-off): dropping needs no request,
            // and the run would end here with everything it found.
            level = if is_context_overflow(&error) { level + 1 } else { 3 };
        }
    }

    /// The model's summary of `request` in place of the history. `Err`: the history is as it was.
    async fn summarize(&self, request: &[ChatTurn], asked_tokens: u64) -> Result<(), String> {
        let on_usage = |usage: Usage| {
            self.spent.fetch_add(usage.prompt_tokens + usage.completion_tokens, Ordering::SeqCst);
            (self.on_usage)(&usage);
        };
        let summary = summarize(SummarizeOptions {
            provider: self.provider.as_ref(),
            history: request,
            system: &self.system,
            tools: &self.tools,
            cancel: self.cancel.clone(),
            focus: None,
            on_usage: Some(&on_usage),
            kind: SummaryKind::V1,
            nudge: false,
        })
        .await?;
        let mut new = compacted_history(&summary.text, self.asked(&[], asked_tokens).as_deref(), self.taint.is_tainted());
        push_user(&mut new, MID_TURN_NOTE);
        self.install(new);
        Ok(())
    }

    fn drop_oldest(&self, history: &[ChatTurn], budget: u64, keep: usize) {
        let note = |asked: Option<String>| {
            let tainted = self.taint.is_tainted().then(|| TAINTED_DROP_NOTE.to_string());
            tainted.into_iter().chain([DROPPED.to_string()]).chain(asked).collect::<Vec<_>>().join("\n\n")
        };
        let longest = note(self.asked(&history[..keep], budget / 2));
        let plan = plan_drop(history, budget, keep, estimate_tokens(&longest), None);
        let kept = [&history[..keep], &history[plan.start..]].concat();
        self.install(apply_drop(history, &plan, &note(self.asked(&kept, budget / 2))));
    }

    /// What it was asked, but for what `kept` still says; at most about `tokens`.
    fn asked(&self, kept: &[ChatTurn], tokens: u64) -> Option<String> {
        let said = |asked: &str| kept.iter().any(|t| matches!(t, ChatTurn::User { text, .. } if text.contains(asked)));
        let all = self.asked_so_far();
        let missing: Vec<&str> = all.iter().map(String::as_str).filter(|asked| !said(asked)).collect();
        (!missing.is_empty()).then(|| format!("{ASKED}\n\n{}", cut_with(&missing.join("\n\n"), tokens, MESSAGE_CUT)))
    }

    fn history(&self) -> Vec<ChatTurn> {
        self.history.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn failed(&self, at: Option<u64>) {
        let mut m = self.measured();
        m.failures += 1;
        m.failed_at = at;
    }

    /// In place: the loop, and the registry a follow-up resumes from, hold this very history.
    fn install(&self, new: Vec<ChatTurn>) {
        let calls: HashSet<String> = new
            .iter()
            .filter_map(|t| if let ChatTurn::Tool { call_id, .. } = t { Some(call_id.clone()) } else { None })
            .collect();
        *self.history.lock().unwrap_or_else(|e| e.into_inner()) = new;
        self.measured().last = None;
        if let Some(nested) = &self.nested {
            nested.keep_calls(&calls);
        }
    }
}

/// How many turns at the start are a summary and its acknowledgement. Only Marv writes that pair.
fn summary_head(history: &[ChatTurn]) -> usize {
    match history {
        [ChatTurn::User { text, .. }, ack, ..] if text.contains(COMPACTED_PREFIX) && is_ack(ack) => 2,
        _ => 0,
    }
}
