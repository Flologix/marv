//! The main agent's subagents, kept for the session (marv-rs #319): their ids, the ones running in the background,
//! and the finished ones' conversations for `send_to_agent`.
//!
//! - **Ids.** Every subagent gets one (`agent-1`, `agent-2`, … for the session), named in its report, so the main
//!   agent can send it a follow-up.
//! - **Background runs.** `agent` with `run_in_background` starts the subagent on its own task and returns at once.
//!   It runs under the session's stop, not the turn's: Esc stops the main turn only; `/agents stop <id>` stops one;
//!   closing the session stops them all. Its report goes to [`BackgroundReports`], which the main loop reads at its
//!   next step boundary, or with the person's next message if the turn already ended (then the person is told, through
//!   `on_notice`). At most [`MAX_BACKGROUND`] at once.
//! - **Kept conversations.** A finished subagent's conversation stays in memory for the session, the last
//!   [`MAX_KEPT`] of them (the oldest goes first); `send_to_agent` with an id that's gone says so. A running one
//!   takes a message at its next step boundary (its own "send now"). A worktree subagent can't carry on: its worktree
//!   is finished (committed and removed) when it ends.
//! - **A subagent belongs to its conversation.** A new one (`/clear`, `/resume`, a `/rewind` of the conversation,
//!   `/fork`) stops the running ones, drops the reports not yet delivered and forgets the finished ones
//!   ([`Subagents::new_conversation`]): their work was for messages that are gone (or, after a fork, for the saved
//!   original, which can't receive them). Ids keep counting, so an old id never names a new subagent.
//! - Nothing here decides an approval: a background subagent asks through the session's approver like any other
//!   (`SubagentApprover`), and a person's answer is never assumed because nobody is watching.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use marv_agent::History;
use marv_agent::background::BackgroundReports;
use marv_agent::send_now::SendNow;
use marv_core::ChatTurn;
use marv_sandbox::taint::TaintState;
use marv_tools::agent::{AgentInput, Isolation};
use tokio_util::sync::CancellationToken;

/// Finished subagents whose conversations are kept for `send_to_agent`.
pub const MAX_KEPT: usize = 8;
/// Background subagents running at once (the same as a step's parallel agent calls).
pub const MAX_BACKGROUND: usize = 4;

/// One subagent as `/agents` and the status line show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentInfo {
    pub id: String,
    /// "explore · find callers" (the model's words: shown through `printable()`).
    pub label: String,
    pub running: bool,
    pub background: bool,
    /// Its progress line while it runs ("shared folder · 3 tools · grep foo").
    pub line: String,
}

struct Entry {
    id: String,
    /// The conversation it was started (or last resumed) in ([`Kept::conversation`]).
    conversation: u64,
    label: String,
    input: AgentInput,
    history: History,
    /// Its own taint after it last ran: a follow-up starts from it (its conversation still holds that text).
    taint: Option<Arc<TaintState>>,
    running: Option<Running>,
    background: bool,
    line: String,
}

struct Running {
    cancel: CancellationToken,
    send_now: SendNow,
    /// Its taint while it runs ([`Subagents::runs_with`]).
    taint: Option<Arc<TaintState>>,
}

#[derive(Default)]
struct Kept {
    next: u32,
    /// Counts the session's conversations: a report from an earlier one is dropped.
    conversation: u64,
    /// Oldest first.
    entries: Vec<Entry>,
}

/// What a run needs from the registry: its id, the conversation to go on with, its "send now" and its stop.
pub struct Launch {
    pub id: String,
    pub label: String,
    pub input: AgentInput,
    pub history: History,
    pub send_now: SendNow,
    pub cancel: CancellationToken,
    pub taint: Option<Arc<TaintState>>,
    /// The follow-up this run is for; `None`: its first run.
    pub message: Option<String>,
}

/// The answer to a follow-up: it went to a running subagent, or a finished one carries on.
pub enum FollowUp {
    Queued,
    Resume(Launch),
}

/// The session's subagents. Cheap to clone; one per session.
#[derive(Clone, Default)]
pub struct Subagents {
    inner: Arc<Mutex<Kept>>,
    /// The background subagents' reports, read by the main loop (`AgentOptions::background`).
    pub reports: BackgroundReports,
    /// The session's stop: background subagents run under it, not under a turn's.
    pub cancel: CancellationToken,
    /// A turn runs (the session sets it): a report that finishes outside one is announced through `on_notice`.
    turn_open: Arc<AtomicBool>,
    /// One ended ([`Self::settled`]).
    ended: Arc<tokio::sync::Notify>,
    on_change: Option<crate::session::Notify>,
    on_notice: Option<crate::session::Warn>,
}

impl Subagents {
    pub fn new(on_change: Option<crate::session::Notify>, on_notice: Option<crate::session::Warn>) -> Self {
        Self { on_change, on_notice, ..Self::default() }
    }

    fn kept(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn changed(&self) {
        if let Some(f) = &self.on_change {
            // A UI callback that panics mustn't take a subagent down with it.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f()));
        }
    }

    pub fn set_turn_open(&self, open: bool) {
        self.turn_open.store(open, Ordering::SeqCst);
    }

    /// A new subagent, running, with a fresh conversation (just its prompt). Its stop is a child of `parent`: the
    /// turn's for one the turn waits on, the session's for one in the background.
    pub fn start(&self, input: &AgentInput, label: &str, background: bool, parent: &CancellationToken) -> Launch {
        let cancel = parent.child_token();
        let send_now = SendNow::new();
        let history: History = Arc::new(Mutex::new(vec![ChatTurn::user(input.prompt.clone())]));
        let launch = {
            let mut kept = self.kept();
            kept.next += 1;
            let id = format!("agent-{}", kept.next);
            let conversation = kept.conversation;
            kept.entries.push(Entry {
                id: id.clone(),
                conversation,
                label: label.to_string(),
                input: input.clone(),
                history: history.clone(),
                taint: None,
                running: Some(Running { cancel: cancel.clone(), send_now: send_now.clone(), taint: None }),
                background,
                line: String::new(),
            });
            Launch { id, label: label.into(), input: input.clone(), history, send_now, cancel, taint: None, message: None }
        };
        self.changed();
        launch
    }

    /// The run of `id` carries `taint` (its tool context's own).
    pub fn runs_with(&self, id: &str, taint: Arc<TaintState>) {
        if let Some(running) = self.kept().entries.iter_mut().find(|e| e.id == id).and_then(|e| e.running.as_mut()) {
            running.taint = Some(taint);
        }
    }

    /// A message for the running subagent `id` comes from a conversation tainted as `from`: so is the subagent, from
    /// before it can read it. Nothing for one that isn't running.
    pub fn taint_running(&self, id: &str, from: &TaintState) {
        let taint = self.kept().entries.iter().find(|e| e.id == id).and_then(|e| e.running.as_ref()?.taint.clone());
        if let Some(taint) = taint {
            taint.absorb(from);
        }
    }

    /// How many background subagents run now.
    pub fn background_running(&self) -> usize {
        self.kept().entries.iter().filter(|e| e.background && e.running.is_some()).count()
    }

    /// A follow-up for `id`: queued for a running subagent's next step, or a finished one's conversation with
    /// `message` appended, running again. `Err`: why it can't go (the model reads it).
    pub fn follow_up(&self, id: &str, message: &str, background: bool, parent: &CancellationToken) -> Result<FollowUp, String> {
        let launch = {
            let mut kept = self.kept();
            let current = kept.conversation;
            let Some(entry) = kept.entries.iter_mut().find(|e| e.id == id && e.conversation == current) else {
                return Err(format!(
                    "There's no subagent {id} any more: Marv keeps the last {MAX_KEPT} finished subagents' conversations, and older ones are dropped. Start a new subagent with what it needs."
                ));
            };
            if let Some(running) = &entry.running {
                // Closed: it's just ending, and its report is on the way. Then it carries on as a finished one would,
                // but only once its run let go of it.
                return match running.send_now.push(message.to_string()) {
                    Ok(()) => Ok(FollowUp::Queued),
                    Err(_) => Err(format!("{id} is just finishing: wait for its report, then send this again.")),
                };
            }
            if entry.input.isolation == Some(Isolation::Worktree) {
                return Err(format!(
                    "{id} worked in its own worktree, which was closed when it finished (its changes are on its branch). Start a new subagent and point it at that branch."
                ));
            }
            marv_agent::compact::push_user(&mut entry.history.lock().unwrap_or_else(|e| e.into_inner()), message);
            let cancel = parent.child_token();
            let send_now = SendNow::new();
            entry.running = Some(Running { cancel: cancel.clone(), send_now: send_now.clone(), taint: None });
            entry.background = background;
            entry.line.clear();
            Launch {
                id: entry.id.clone(),
                label: entry.label.clone(),
                input: entry.input.clone(),
                history: entry.history.clone(),
                send_now,
                cancel,
                taint: entry.taint.clone(),
                message: Some(message.to_string()),
            }
        };
        self.changed();
        Ok(FollowUp::Resume(launch))
    }

    /// Its progress line changed.
    pub fn progress(&self, id: &str, line: &str) {
        let background = {
            let mut kept = self.kept();
            let Some(entry) = kept.entries.iter_mut().find(|e| e.id == id) else { return };
            entry.line = line.to_string();
            entry.background
        };
        // Only a background subagent is shown outside its call's card.
        if background {
            self.changed();
        }
    }

    /// It ended: its conversation is kept (the oldest finished one beyond [`MAX_KEPT`] goes), what it still had
    /// waiting is dropped (it was answered by the report, which the main agent reads next), and a background one's
    /// `report` goes to [`Self::reports`].
    pub fn finished(&self, id: &str, taint: Arc<TaintState>, report: Option<String>) {
        self.end(id, taint, report);
        self.ended.notify_waiters();
    }

    fn end(&self, id: &str, taint: Arc<TaintState>, report: Option<String>) {
        let (label, stale) = {
            let mut kept = self.kept();
            let current = kept.conversation;
            let stale = !kept.entries.iter().any(|e| e.id == id && e.conversation == current);
            if stale {
                kept.entries.retain(|e| e.id != id);
            }
            let label = kept.entries.iter_mut().find(|e| e.id == id).map(|entry| {
                if let Some(running) = entry.running.take() {
                    running.send_now.close();
                }
                entry.taint = Some(taint);
                entry.label.clone()
            });
            let finished = kept.entries.iter().filter(|e| e.running.is_none()).count();
            let mut extra = finished.saturating_sub(MAX_KEPT);
            kept.entries.retain(|e| {
                let drop = extra > 0 && e.running.is_none();
                extra -= usize::from(drop);
                !drop
            });
            (label, stale)
        };
        if stale {
            if report.is_some() {
                self.reports.dropped();
            }
            self.changed();
            return;
        }
        if let Some(report) = report {
            self.reports.finished(report);
            if !self.turn_open.load(Ordering::SeqCst)
                && let Some(notice) = &self.on_notice
            {
                let label = label.unwrap_or_default();
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    notice(format!("Subagent {id} ({label}) finished: its report goes with your next message."))
                }));
            }
        }
        self.changed();
    }

    /// Stops a running subagent. False: no running one has that id.
    pub fn stop(&self, id: &str) -> bool {
        let kept = self.kept();
        match kept.entries.iter().find(|e| e.id == id).and_then(|e| e.running.as_ref()) {
            Some(running) => {
                running.cancel.cancel();
                true
            }
            None => false,
        }
    }

    /// The session left its conversation (module docs): running subagents are stopped and their reports will be
    /// dropped, waiting reports are dropped, finished subagents are forgotten.
    pub fn new_conversation(&self) {
        let had_any = {
            let mut kept = self.kept();
            kept.conversation += 1;
            let had_any = !kept.entries.is_empty();
            kept.entries.retain(|e| e.running.is_some());
            for entry in &kept.entries {
                if let Some(running) = &entry.running {
                    running.cancel.cancel();
                }
            }
            had_any
        };
        self.reports.discard();
        // Only a change the UI shows: a session that never had a subagent says nothing.
        if had_any {
            self.changed();
        }
    }

    /// Stops every background subagent (the session is closing).
    pub fn stop_all(&self) {
        self.cancel.cancel();
    }

    /// Whether any subagent, one the turn waits on or one in the background, is still running.
    pub fn any_running(&self) -> bool {
        self.kept().entries.iter().any(|e| e.running.is_some())
    }

    /// Once no subagent runs, or after `limit`. A stopped one still commits its worktree's changes: left alone, they
    /// stay behind uncommitted.
    pub async fn settled(&self, limit: std::time::Duration) {
        let all = async {
            loop {
                let mut ended = std::pin::pin!(self.ended.notified());
                // Before the look: one that ends in between is heard.
                ended.as_mut().enable();
                if !self.any_running() {
                    return;
                }
                ended.await;
            }
        };
        let _ = tokio::time::timeout(limit, all).await;
    }

    /// Every kept subagent, oldest first.
    pub fn list(&self) -> Vec<SubagentInfo> {
        self.kept()
            .entries
            .iter()
            .map(|e| SubagentInfo {
                id: e.id.clone(),
                label: e.label.clone(),
                running: e.running.is_some(),
                background: e.background,
                line: e.line.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(prompt: &str) -> AgentInput {
        AgentInput { agent_type: None, description: "d".into(), prompt: prompt.into(), isolation: None, run_in_background: false }
    }

    #[test]
    fn ids_count_up_and_only_the_last_finished_ones_are_kept() {
        let s = Subagents::default();
        let stop = CancellationToken::new();
        let ids: Vec<String> = (0..MAX_KEPT + 2)
            .map(|i| {
                let l = s.start(&input(&format!("p{i}")), "x", false, &stop);
                s.finished(&l.id, Arc::new(TaintState::new()), None);
                l.id
            })
            .collect();
        assert_eq!(ids[0], "agent-1");
        let kept: Vec<String> = s.list().into_iter().map(|i| i.id).collect();
        assert_eq!(kept, ids[2..]);
        let gone = s.follow_up("agent-1", "more", false, &stop).err().unwrap();
        assert!(gone.contains("no subagent agent-1 any more") && gone.contains("last 8"), "{gone}");
    }

    #[test]
    fn a_running_one_queues_and_a_finished_one_resumes_with_its_conversation() {
        let s = Subagents::default();
        let stop = CancellationToken::new();
        let l = s.start(&input("find it"), "x", true, &stop);
        assert!(matches!(s.follow_up(&l.id, "also b", false, &stop), Ok(FollowUp::Queued)));
        s.finished(&l.id, Arc::new(TaintState::new()), Some("report".into()));
        assert_eq!(s.reports.take(), vec!["report"]);
        let Ok(FollowUp::Resume(again)) = s.follow_up(&l.id, "and c?", false, &stop) else { panic!("resumes") };
        assert!(Arc::ptr_eq(&again.history, &l.history));
        // Never two user turns in a row (here its run never replied).
        assert_eq!(*again.history.lock().unwrap(), vec![ChatTurn::user("find it\n\nand c?")]);
        assert!(s.stop(&l.id) && again.cancel.is_cancelled());
    }

    #[test]
    fn a_new_conversation_stops_them_and_drops_their_reports() {
        let s = Subagents::default();
        let stop = CancellationToken::new();
        let done = s.start(&input("p"), "x", true, &stop);
        s.reports.started();
        s.finished(&done.id, Arc::new(TaintState::new()), Some("old report".into()));
        let running = s.start(&input("p"), "x", true, &stop);
        s.reports.started();
        s.new_conversation();
        assert!(running.cancel.is_cancelled() && s.reports.is_empty());
        assert!(s.follow_up(&done.id, "m", false, &stop).is_err(), "forgotten");
        s.finished(&running.id, Arc::new(TaintState::new()), Some("late report".into()));
        assert!(s.reports.is_empty() && s.reports.running() == 0 && s.list().is_empty());
        assert_eq!(s.start(&input("p"), "x", false, &stop).id, "agent-3", "ids keep counting");
    }

    #[test]
    fn a_worktree_one_cant_carry_on() {
        let s = Subagents::default();
        let stop = CancellationToken::new();
        let l = s.start(&AgentInput { isolation: Some(Isolation::Worktree), ..input("p") }, "x", false, &stop);
        s.finished(&l.id, Arc::new(TaintState::new()), None);
        assert!(s.follow_up(&l.id, "m", false, &stop).err().unwrap().contains("own worktree"));
    }

    #[test]
    fn a_report_after_the_turn_is_announced() {
        let said = Arc::new(Mutex::new(Vec::<String>::new()));
        let heard = said.clone();
        let s = Subagents::new(None, Some(Arc::new(move |t: String| heard.lock().unwrap().push(t))));
        let stop = CancellationToken::new();
        s.set_turn_open(true);
        let a = s.start(&input("p"), "explore · a", true, &stop);
        s.finished(&a.id, Arc::new(TaintState::new()), Some("r".into()));
        assert!(said.lock().unwrap().is_empty(), "the turn reads it itself");
        s.set_turn_open(false);
        let b = s.start(&input("p"), "explore · b", true, &stop);
        s.finished(&b.id, Arc::new(TaintState::new()), Some("r".into()));
        assert_eq!(*said.lock().unwrap(), ["Subagent agent-2 (explore · b) finished: its report goes with your next message."]);
    }
}
