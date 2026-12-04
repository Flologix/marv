//! `/rewind` and `/fork` (#308): going back to one of the person's earlier messages (the conversation, the files the
//! checkpoints hold, or both) and copying a conversation into a session of its own. UI-free: the TUI's picker, Marv
//! desktop and the SDK call [`MarvSession::rewind_points`], [`MarvSession::rewind`] and [`MarvSession::fork`].
//!
//! - **A point per message.** Each turn the person started records where its message starts in the conversation and
//!   the transcript, and what the conversation's own state was before it: the plan, the undo note it carried, whether
//!   it carried the session-start hooks' output, the mode the model had been told, the MCP listing. Saved with the
//!   session. A compaction (or `/clear`) empties the list: the turns it pointed into are summarized away.
//! - **Files** go back through `/undo`'s own machinery: every turn from the point on that kept a checkpoint pair is
//!   undone, newest first (each with its pre-undo snapshot and `undo` marker, so `/undo` and a later rewind agree). A
//!   turn whose checkpoint failed, one left on a chain a resume couldn't read, or checkpoints that are off make the
//!   files "missing": only the conversation can go back then.
//! - **The conversation** is cut to just before the message, and the message comes back for editing. The conversation
//!   being left is saved first as a session of its own (a new id, "… (before rewind)", `forkedFrom`): `/resume`
//!   lists it, nothing is deleted.
//! - **Prompt cache:** cutting the history is the one sanctioned exception to append-only besides compaction. The next
//!   request is a new conversation from the cache's view: it misses once past the cut (the system prompt and the tool
//!   list are unchanged, so a provider that caches the prefix still has the part up to the cut).
//! - `/fork` saves the conversation as it is, then carries on in a copy with a new id (`forkedFrom`, a title); the
//!   original stays resumable. Both share the checkpoint chain: there's one working tree, and `/undo` in either takes
//!   back its newest change.
//! - **Background subagents** (#319) belong to the conversation they were started in: a rewind of the conversation
//!   and a fork stop the running ones and drop their reports (`Subagents::new_conversation`), as `/clear` and
//!   `/resume` do. A files-only rewind leaves them running.

use std::collections::HashSet;

use marv_core::ChatTurn;
use marv_tools::PlanItem;
use serde::{Deserialize, Serialize};

use super::{MarvSession, SessionError, SessionMode, lock};
use crate::checkpoints::store::{Checkpoint, CheckpointKind};
use crate::checkpoints::undo::{plan_undo, undo_note, undo_summary};
use crate::sessions::{McpListing, SavedSession, new_session, title_of, titled};
use crate::types::{Message, Role};

/// One of the person's messages, as `/rewind` can go back to it. Saved with the session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewindPoint {
    /// The turn's number (its checkpoints' "turn"): what names the point.
    pub turn: u32,
    /// The checkpoint chain the turn went on.
    pub chain: String,
    pub at_ms: u64,
    /// What the person typed (the transcript's line): it comes back into the prompt.
    pub text: String,
    /// What the message said to the model, Marv's notes aside: the end of the user turn it went into.
    pub for_model: String,
    /// Where its user turn is in the conversation, and its line in the transcript.
    pub history: usize,
    pub transcript: usize,
    /// The conversation's state just before the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Vec<PlanItem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_note: Option<String>,
    #[serde(default)]
    pub hooks_sent: bool,
    #[serde(default)]
    pub mode_told: SessionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpListing>,
}

/// What a rewind puts back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewindKind {
    /// The conversation and the files.
    Both,
    Conversation,
    Files,
}

/// Whether a point's files can be put back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RewindFiles {
    /// The turns (newest first) whose changes would be undone.
    Restore { turns: Vec<u32> },
    /// No turn since changed a file the checkpoints hold.
    Unchanged,
    /// A checkpoint they'd need is missing, and why.
    Missing(String),
}

/// One entry of `/rewind`'s list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindChoice {
    pub turn: u32,
    pub at_ms: u64,
    pub text: String,
    pub files: RewindFiles,
}

/// What a rewind did.
#[derive(Debug, Clone, PartialEq)]
pub struct Rewound {
    pub kind: RewindKind,
    pub turn: u32,
    /// The message, back for editing (a conversation rewind).
    pub prompt: Option<String>,
    /// The transcript now (cut before the message for a conversation rewind). A client that keeps its own cuts it at
    /// the same message.
    pub transcript: Vec<Message>,
    pub plan: Option<Vec<PlanItem>>,
    /// The id the conversation that was left is saved under ("… (before rewind)"); `None` without a session store.
    pub saved_as: Option<String>,
    /// One line per undone turn (`undo_summary`).
    pub files: Vec<String>,
}

/// What `/fork` made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forked {
    /// The session now current.
    pub id: String,
    /// The one it was copied from (saved, still resumable).
    pub from: String,
    pub title: String,
}

pub const BEFORE_REWIND: &str = " (before rewind)";
pub const FORK_SUFFIX: &str = " (fork)";

/// Told to the model after a rewind of the conversation alone, when later turns had changed files.
pub const FILES_CHANGED_NOTE: &str = "Marv: the user went back to this point of the conversation, but the files later turns changed weren't put back: they may not be as you remember them. Re-read files before editing them.";

/// What a conversation left by a rewind tells the model at its next message, if it's ever resumed.
pub const LEFT_NOTE: &str = "Marv: the user went back to an earlier point of this conversation and carried on from there in another session; the files may have changed since. Re-read files before editing them.";

const GONE: &str = "That message can't be gone back to any more (a compaction or /clear came since)";

/// Frees the session when a rewind or fork ends, however it ends.
struct Hold<'a>(&'a MarvSession);

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        self.0.state().running = false;
        self.0.schedule_save();
    }
}

/// Whether a point's files can go back: every turn from it on that kept a pair, unless one of them failed, was left
/// on another chain, or the checkpoints can't be read.
fn files_of(
    point: &RewindPoint,
    chain: &Result<Vec<Checkpoint>, String>,
    chain_id: &str,
    failed: &std::collections::BTreeSet<u32>,
    undone_now: &HashSet<u32>,
) -> RewindFiles {
    let chain = match chain {
        Ok(chain) => chain,
        Err(why) => return RewindFiles::Missing(why.clone()),
    };
    if point.chain != chain_id {
        return RewindFiles::Missing("its checkpoints were left behind when this session was resumed".into());
    }
    if let Some(turn) = failed.range(point.turn..).next() {
        return RewindFiles::Missing(format!("turn {turn}'s checkpoint failed"));
    }
    let undone: HashSet<u32> =
        chain.iter().filter(|c| c.kind == CheckpointKind::Undo).map(|c| c.turn).chain(undone_now.iter().copied()).collect();
    let has = |turn: u32, kind: CheckpointKind| chain.iter().any(|c| c.turn == turn && c.kind == kind);
    let mut turns: Vec<u32> = chain
        .iter()
        .filter(|c| c.kind == CheckpointKind::Before && c.turn >= point.turn && !undone.contains(&c.turn))
        .map(|c| c.turn)
        .collect();
    turns.sort_unstable_by(|a, b| b.cmp(a));
    turns.dedup();
    if let Some(turn) = turns.iter().find(|t| !has(**t, CheckpointKind::After)) {
        return RewindFiles::Missing(format!("turn {turn} has no checkpoint for after its changes"));
    }
    if turns.is_empty() { RewindFiles::Unchanged } else { RewindFiles::Restore { turns } }
}

/// The point's user turn in `history`: where it was recorded, or (a resume's repair moved it) the user turn ending
/// with its message nearest to there.
fn locate(history: &[ChatTurn], point: &RewindPoint) -> Option<usize> {
    let ends = |i: usize| matches!(history.get(i), Some(ChatTurn::User { text, .. }) if text.ends_with(&point.for_model));
    if ends(point.history) {
        return Some(point.history);
    }
    (0..history.len()).filter(|i| ends(*i)).min_by_key(|i| i.abs_diff(point.history))
}

/// The point's line in the transcript: where it was recorded, or the person's line with its text nearest to there;
/// failing both, the recorded place (never past the end).
fn locate_line(transcript: &[Message], point: &RewindPoint) -> usize {
    let is = |i: usize| transcript.get(i).is_some_and(|m| m.role == Role::User && m.text == point.text);
    if is(point.transcript) {
        return point.transcript;
    }
    (0..transcript.len())
        .filter(|i| is(*i))
        .min_by_key(|i| i.abs_diff(point.transcript))
        .unwrap_or(point.transcript.min(transcript.len()))
}

fn joined(first: Option<String>, second: Option<String>) -> Option<String> {
    match (first, second) {
        (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
        (a, b) => a.or(b),
    }
}

impl MarvSession {
    /// The checkpoint chain as it is now, or why its files can't be put back at all.
    async fn rewind_chain(&self) -> Result<Vec<Checkpoint>, String> {
        if !self.state().checkpoints {
            return Err("checkpoints are off (/checkpoints on turns them on)".into());
        }
        let store = &self.inner.checkpoints;
        if let Some(off) = store.off() {
            return Err(format!("checkpoints are off for this project: {off}"));
        }
        store.locate().await.map_err(|e| format!("no checkpoints here: {e}"))?;
        store.chain().await
    }

    /// `/rewind`'s list: the person's messages in this conversation, newest first, and whether each one's files can go
    /// back. Fails during a turn.
    pub async fn rewind_points(&self) -> Result<Vec<RewindChoice>, SessionError> {
        let points = {
            let s = self.state();
            self.idle(&s)?;
            s.rewind_points.clone()
        };
        if points.is_empty() {
            return Ok(Vec::new());
        }
        let chain = self.rewind_chain().await;
        let (chain_id, failed) = {
            let s = self.state();
            (s.chain_id.clone(), s.failed_turns.clone())
        };
        let undone = self.inner.checkpoints.undone_turns();
        Ok(points
            .iter()
            .rev()
            .map(|p| RewindChoice {
                turn: p.turn,
                at_ms: p.at_ms,
                text: p.text.clone(),
                files: files_of(p, &chain, &chain_id, &failed, &undone),
            })
            .collect())
    }

    /// Goes back to the message of turn `turn` (from `rewind_points`): its files (every later change the checkpoints
    /// hold, undone), the conversation (cut to just before it, the message back in `Rewound::prompt`; the conversation
    /// left is saved as a session of its own first), or both. Files that can't go back refuse a rewind that includes
    /// them, before anything is changed. Fails during a turn.
    pub async fn rewind(&self, turn: u32, kind: RewindKind) -> Result<Rewound, SessionError> {
        let point = {
            let mut s = self.state();
            self.idle(&s)?;
            // The newest with that number: after a resume onto a chain of its own (the saved one couldn't be read),
            // numbering starts over, and the older points' files are "missing" anyway.
            let point = s.rewind_points.iter().rev().find(|p| p.turn == turn).cloned();
            let point = point.ok_or_else(|| SessionError::Invalid(format!("{GONE}.")))?;
            s.running = true; // no turn may start while files or the conversation are being put back
            point
        };
        let _hold = Hold(self);
        let conversation = kind != RewindKind::Files;
        let cut = if conversation {
            let history = self.state().conversation.clone();
            let at = locate(&lock(&history), &point);
            Some(at.ok_or_else(|| SessionError::Invalid(format!("{GONE}: it isn't in the conversation any more.")))?)
        } else {
            None
        };
        let files = {
            let chain = self.rewind_chain().await;
            let (chain_id, failed) = {
                let s = self.state();
                (s.chain_id.clone(), s.failed_turns.clone())
            };
            files_of(&point, &chain, &chain_id, &failed, &self.inner.checkpoints.undone_turns())
        };
        if kind != RewindKind::Conversation
            && let RewindFiles::Missing(why) = &files
        {
            return Err(SessionError::Invalid(format!(
                "The files can't be put back: {why}. Rewind the conversation only, or /undo turn by turn."
            )));
        }
        // The conversation being left, saved as it is before anything changes.
        let saved_as = if conversation { self.save_copy(BEFORE_REWIND).await? } else { None };
        let mut lines = Vec::new();
        let mut refused = Vec::new();
        if kind != RewindKind::Conversation {
            // Newest first, as /undo goes; each undo is told to the model only when the conversation stays.
            let mut applied = Vec::new();
            let restored = self.restore_files(point.turn, !conversation, &mut applied).await;
            for (plan, result) in &applied {
                refused.extend(result.refused.iter().map(|r| r.path.clone()));
                lines.push(undo_summary(plan, result));
            }
            if let Err(error) = restored {
                // The conversation stays then: the model hears of what was put back, as after /undo, and the copy
                // saved for the rewind goes (nothing was left behind).
                if conversation {
                    for note in applied.iter().filter_map(|(plan, result)| undo_note(plan, result)) {
                        let mut s = self.state();
                        s.pending_note = joined(s.pending_note.take(), Some(note));
                    }
                    if let (Some(store), Some(id)) = (&self.inner.init.sessions, &saved_as) {
                        let _ = store.remove(&self.inner.init.root, id).await;
                    }
                }
                return Err(error);
            }
        }
        if let Some(at) = cut {
            // #319: background subagents were started for messages that are now cut: stopped, their reports dropped.
            self.inner.subagents.new_conversation();
            // #320: the browser's page belongs to the messages that were cut.
            self.inner.browser.close();
            // #321: and the Python state those messages built goes with them (it can't be rewound).
            self.inner.python.shutdown().await;
            let files_note = match (&files, kind) {
                (RewindFiles::Unchanged, _) => None,
                (_, RewindKind::Conversation) => Some(FILES_CHANGED_NOTE.to_string()),
                _ if !refused.is_empty() => Some(format!(
                    "Marv: the user went back to this point of the conversation, but {} couldn't be put back as {}: re-read before editing.",
                    refused.join(", "),
                    if refused.len() == 1 { "it was" } else { "they were" }
                )),
                _ => None,
            };
            let mut s = self.state();
            lock(&s.conversation).truncate(at);
            let line = locate_line(&s.messages, &point);
            s.messages.truncate(line);
            s.plan = if self.inner.init.plan { point.plan.clone() } else { None };
            // The undo note the message carried goes again; whatever was waiting was about turns now gone.
            s.pending_note = joined(point.pending_note.clone(), files_note);
            // The message that carried the session-start hooks' output is gone: the next one carries it.
            s.hooks_unsent |= point.hooks_sent;
            // The session's own settings stay as they are now: its mode (told again below if the model last heard
            // another) and its output style (#310, in the system prompt, which a rewind doesn't touch).
            s.mode_told = point.mode_told;
            s.listing = point.mcp.clone();
            // This point and the ones after it (in the order they were made: numbering can start over after a resume).
            if let Some(at) = s.rewind_points.iter().rposition(|p| *p == point) {
                s.rewind_points.truncate(at);
            }
            s.person_message = None;
            s.last = None;
            s.cut_off_notice = None;
            drop(s);
            // As after /clear: what the cut turns read or were told is gone from what the model remembers. The taint
            // stays (the conservative side: their outside text may live on in files and in what's left).
            lock(&self.inner.loaded).clear();
            self.inner.file_versions.forget_all();
            self.inner.nested.reset();
        }
        let (transcript, plan) = {
            let s = self.state();
            (s.messages.clone(), s.plan.clone())
        };
        self.changed();
        Ok(Rewound {
            kind,
            turn: point.turn,
            prompt: conversation.then(|| point.text.clone()),
            transcript,
            plan,
            saved_as,
            files: lines,
        })
    }

    /// Undoes every turn from `turn` on that kept a checkpoint pair, newest first, into `applied`; stops at the first
    /// failure (what was put back before it stays in `applied`).
    async fn restore_files(
        &self,
        turn: u32,
        tell: bool,
        applied: &mut Vec<(crate::checkpoints::undo::UndoPlan, crate::checkpoints::undo::UndoResult)>,
    ) -> Result<(), SessionError> {
        let store = &self.inner.checkpoints;
        loop {
            let reported = |t: u32| self.state().reported.get(&t).cloned().unwrap_or_default();
            let plan = match plan_undo(store, reported, None).await {
                Ok(plan) if plan.turn >= turn => plan,
                Ok(_) => return Ok(()),
                Err(refusal) if refusal.failed => return Err(SessionError::Undo(refusal.reason)),
                Err(_) => return Ok(()),
            };
            let result = self.apply_undo_logged(&plan, tell).await?;
            applied.push((plan, result));
        }
    }

    /// Saves the conversation as it is now under a new id (`suffix` on its title, `forkedFrom` this one), with a copy
    /// of its saved pages; this session carries on under its own id. `None` without a session store.
    async fn save_copy(&self, suffix: &str) -> Result<Option<String>, SessionError> {
        let Some(store) = self.inner.init.sessions.clone() else { return Ok(None) };
        let transcript = self.transcript();
        let now = self.snapshot(&mut self.state(), transcript);
        let id = new_session(&self.inner.init.root, "", "", crate::time::now_ms()).id;
        // Resumed later, its files will have moved on (this rewind's, the new branch's turns): the model hears so first.
        let copy = SavedSession {
            id: id.clone(),
            title: Some(titled(&title_of(&now), suffix)),
            forked_from: Some(now.id.clone()),
            pending_note: joined(now.pending_note(), Some(LEFT_NOTE.into())).map(serde_json::Value::String),
            ..now.clone()
        };
        store.save(&copy).await?;
        store.copy_pages(&self.inner.init.root, &now.id, &id);
        // #175: the copy keeps every image its turns name, whatever the rewind then cuts from this one.
        store.copy_images(&self.inner.init.root, &now.id, &id);
        Ok(Some(id))
    }

    /// `/fork [title]`: saves this conversation, then carries on in a copy of it with a new id and `title` (default:
    /// "<its title> (fork)"); the original stays as it was, for `/resume`. Fails during a turn, without a session
    /// store, and before the conversation has had a turn.
    pub async fn fork(&self, title: Option<&str>) -> Result<Forked, SessionError> {
        let Some(store) = self.inner.init.sessions.clone() else {
            return Err(SessionError::Invalid("Sessions aren't saved here, so there's nothing to fork.".into()));
        };
        {
            let mut s = self.state();
            self.idle(&s)?;
            let had_a_turn = s.messages.iter().any(|m| matches!(m.role, Role::User | Role::Assistant)) || s.totals.requests > 0;
            if !had_a_turn {
                return Err(SessionError::Invalid("Nothing to fork yet: send a message first.".into()));
            }
            s.running = true;
            if let Some(timer) = s.save_timer.take() {
                timer.abort();
            }
        }
        let _hold = Hold(self);
        // The original, complete, under its own id.
        self.save().await?;
        let root = &self.inner.init.root;
        let (from, title) = {
            let transcript = self.transcript();
            let now = self.snapshot(&mut self.state(), transcript);
            let title = match title.map(str::trim).filter(|t| !t.is_empty()) {
                Some(given) => given.to_string(),
                None => titled(&title_of(&now), FORK_SUFFIX),
            };
            (now.id, title)
        };
        let fresh = new_session(root, "", "", crate::time::now_ms());
        {
            let mut s = self.state();
            s.saved.id = fresh.id.clone();
            s.saved.created_at = fresh.created_at;
            s.saved.forked_from = Some(from.clone());
            s.saved.title = Some(title.clone());
            s.cut_off_notice = None;
        }
        // #319: running background subagents aren't carried into the copy: their reports were for the original, which
        // is saved and can't receive them. Stopped, their reports dropped (the copy starts with none).
        self.inner.subagents.new_conversation();
        // #320: nor is the browser (its page was the original's).
        self.inner.browser.close();
        // #322: the original's language servers end with it; the copy starts its own when it needs them.
        self.inner.lsp.shutdown_all().await;
        // #321: the copy starts with a fresh interpreter too: the original's state was the original's.
        self.inner.python.shutdown().await;
        store.copy_pages(root, &from, &fresh.id);
        // #175: the copy's turns name the original's images: its own copies, so either can be deleted alone.
        store.copy_images(root, &from, &fresh.id);
        // The copy's saved outputs go in its own folder from now on (#61); the original's stay where it can find them.
        self.hold_tool_output();
        self.save().await?;
        self.changed();
        Ok(Forked { id: fresh.id, from, title })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(turn: u32, chain: &str) -> RewindPoint {
        RewindPoint {
            turn,
            chain: chain.into(),
            at_ms: 0,
            text: "fix it".into(),
            for_model: "fix it".into(),
            history: 2,
            transcript: 2,
            plan: None,
            pending_note: None,
            hooks_sent: false,
            mode_told: SessionMode::Default,
            mcp: None,
        }
    }

    fn checkpoint(turn: u32, kind: CheckpointKind) -> Checkpoint {
        Checkpoint {
            sha: format!("{turn}{}", kind.as_str()),
            tree: String::new(),
            turn,
            kind,
            label: String::new(),
            nested: vec![],
        }
    }

    #[test]
    fn files_go_back_through_every_later_pair_and_are_missing_when_one_cant() {
        use CheckpointKind::*;
        let none = Default::default();
        let chain = Ok(vec![checkpoint(4, After), checkpoint(4, Before), checkpoint(2, After), checkpoint(2, Before)]);
        assert_eq!(files_of(&point(2, "c"), &chain, "c", &none, &HashSet::new()), RewindFiles::Restore { turns: vec![4, 2] });
        assert_eq!(files_of(&point(3, "c"), &chain, "c", &none, &HashSet::new()), RewindFiles::Restore { turns: vec![4] });
        assert_eq!(files_of(&point(5, "c"), &chain, "c", &none, &HashSet::new()), RewindFiles::Unchanged);
        // Undone already (a marker, or in memory): nothing left to put back for it.
        assert_eq!(files_of(&point(3, "c"), &chain, "c", &none, &HashSet::from([4])), RewindFiles::Unchanged);
        let marked = Ok(vec![checkpoint(4, Undo), checkpoint(4, PreUndo), checkpoint(4, After), checkpoint(4, Before)]);
        assert_eq!(files_of(&point(3, "c"), &marked, "c", &none, &HashSet::new()), RewindFiles::Unchanged);
        assert!(matches!(files_of(&point(2, "old"), &chain, "c", &none, &HashSet::new()), RewindFiles::Missing(_)));
        let failed = std::collections::BTreeSet::from([3]);
        assert_eq!(
            files_of(&point(2, "c"), &chain, "c", &failed, &HashSet::new()),
            RewindFiles::Missing("turn 3's checkpoint failed".into())
        );
        assert_eq!(files_of(&point(4, "c"), &chain, "c", &failed, &HashSet::new()), RewindFiles::Restore { turns: vec![4] });
        let half = Ok(vec![checkpoint(4, Before)]);
        assert!(matches!(files_of(&point(1, "c"), &half, "c", &none, &HashSet::new()), RewindFiles::Missing(_)));
        assert_eq!(files_of(&point(1, "c"), &Err("off".into()), "c", &none, &HashSet::new()), RewindFiles::Missing("off".into()));
    }

    #[test]
    fn a_point_is_found_where_it_was_or_nearest_to_there() {
        let user = |t: &str| ChatTurn::user(t);
        let reply = ChatTurn::Assistant { text: "ok".into(), tool_calls: vec![], reasoning: None };
        let history = vec![user("a"), reply.clone(), user("note\n\nfix it"), reply.clone(), user("fix it"), reply];
        assert_eq!(locate(&history, &point(1, "c")), Some(2));
        assert_eq!(locate(&history, &RewindPoint { history: 3, ..point(1, "c") }), Some(2));
        assert_eq!(locate(&history, &RewindPoint { history: 5, ..point(1, "c") }), Some(4));
        assert_eq!(locate(&history, &RewindPoint { for_model: "gone".into(), ..point(1, "c") }), None);
        let lines =
            vec![Message::new(1, Role::User, "a"), Message::new(2, Role::Assistant, "ok"), Message::new(3, Role::User, "fix it")];
        assert_eq!(locate_line(&lines, &point(1, "c")), 2);
        assert_eq!(locate_line(&lines, &RewindPoint { transcript: 9, text: "other".into(), ..point(1, "c") }), 3);
    }
}
