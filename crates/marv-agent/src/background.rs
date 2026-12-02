//! Background subagents' reports (new in marv-rs, #319): what the main agent's subagents that run in the background
//! send back, delivered to the main loop at its **next step boundary**, as "send now" messages are
//! ([`crate::send_now`]).
//!
//! Unlike "send now", this outlives a turn: a report that comes in after the turn ended waits here, and the next
//! turn's first step boundary (right after the person's new message) delivers it. So it's the session's, shared by
//! every turn, not the turn's.
//!
//! - A report goes in as Marv's note, appended like "send now" (never between a call and its result, never a second
//!   user turn in a row), and the loop yields a [`crate::agent::LoopEvent::Note`] of kind `BackgroundAgent` for it.
//! - It's delivered exactly once: [`BackgroundReports::take`] empties the queue.
//! - `running` counts the subagents still going, so a run that must not end before them (`marv -p`,
//!   `AgentOptions::wait_for_background`) can wait instead of ending on a plain answer.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

/// The session's background subagents: how many still run, and the reports not yet delivered. Cheap to clone.
#[derive(Debug, Clone, Default)]
pub struct BackgroundReports {
    inner: Arc<Mutex<State>>,
    changed: Arc<Notify>,
}

#[derive(Debug, Default)]
struct State {
    running: usize,
    waiting: VecDeque<String>,
}

impl BackgroundReports {
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A background subagent started: the count goes up until its [`Self::finished`].
    pub fn started(&self) {
        self.state().running += 1;
        self.changed.notify_waiters();
    }

    /// A background subagent ended; `report` (its note for the main agent) waits for the next step boundary.
    pub fn finished(&self, report: String) {
        {
            let mut s = self.state();
            s.running = s.running.saturating_sub(1);
            s.waiting.push_back(report);
        }
        self.changed.notify_waiters();
    }

    /// A background subagent ended whose report no one should read any more (its conversation was left: `/clear`,
    /// a rewind, a fork): the count goes down, nothing is queued.
    pub fn dropped(&self) {
        {
            let mut s = self.state();
            s.running = s.running.saturating_sub(1);
        }
        self.changed.notify_waiters();
    }

    /// Drops every report not yet delivered (the conversation they were for was left).
    pub fn discard(&self) {
        self.state().waiting.clear();
        self.changed.notify_waiters();
    }

    /// How many background subagents still run.
    pub fn running(&self) -> usize {
        self.state().running
    }

    /// No report is waiting.
    pub fn is_empty(&self) -> bool {
        self.state().waiting.is_empty()
    }

    /// Every waiting report, in the order they finished. Each is handed out once.
    pub fn take(&self) -> Vec<String> {
        self.state().waiting.drain(..).collect()
    }

    /// Waits until a report comes in or none is running any more (returns at once if so already).
    pub async fn wait(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            // Registered before the check, so a change between the check and the await isn't missed.
            changed.as_mut().enable();
            {
                let s = self.state();
                if !s.waiting.is_empty() || s.running == 0 {
                    return;
                }
            }
            changed.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reports_wait_in_order_and_are_taken_once() {
        let r = BackgroundReports::new();
        r.started();
        r.started();
        assert_eq!(r.running(), 2);
        r.finished("one".into());
        r.finished("two".into());
        assert_eq!(r.running(), 0);
        assert_eq!(r.take(), vec!["one", "two"]);
        assert!(r.take().is_empty() && r.is_empty());
        r.started();
        r.finished("left".into());
        r.discard();
        r.started();
        r.dropped();
        assert!(r.is_empty() && r.running() == 0);
    }

    #[tokio::test]
    async fn wait_returns_when_a_report_comes_in() {
        let r = BackgroundReports::new();
        r.wait().await; // nothing running: at once
        r.started();
        let waiting = tokio::spawn({
            let r = r.clone();
            async move { r.wait().await }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        r.finished("done".into());
        waiting.await.unwrap();
        assert_eq!(r.take(), vec!["done"]);
    }
}
