//! One served session's live side (#315): its numbered event log, fanned out to every connected client, and the
//! approvals and questions waiting for an answer from one of them.
//!
//! Events are `marv -p --output stream-json`'s lines (`headless::Collector::event` makes them), so a client written
//! for stream-json reads this stream too. What a person answers arrives as events of its own: `approval_request` /
//! `approval_resolved` and `question` / `question_resolved`. Each event gets a sequence number (the SSE `id`), and the
//! last [`LOG_CAP`] are kept, so a client that connects late or reconnects (`Last-Event-ID`) misses nothing recent,
//! pending requests included. One that missed more is told so first (a `reset` event): it reads the conversation again.
//!
//! The safety model is the TUI's: the session's own approval layer ("always" scopes, must-ask, once) runs first, and
//! only what it would ask a person reaches [`ServeApprover`]. A request waits (an event in the log, listed under
//! `pending`) until someone answers, the session stops waiting for it (an interrupted turn, a stopped subagent), or its
//! [`Patience`] runs out: then it's refused the way `marv -p` refuses what nobody can approve, and the model works
//! around it. By default that clock runs only while no client is there (#362): a person who reads the request takes
//! all the time they need, but a client that disappeared mid-turn doesn't block the session for every other one.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use marv_tools::{ApprovalRequest, Approver, AskAnswer, AskRequest, Asker, Decision};
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Events kept for clients that connect late.
pub const LOG_CAP: usize = 2000;

/// One logged event: its number and its JSON text.
pub type Logged = (u64, Arc<str>);

/// [`Live::subscribe`]'s answer.
pub struct Subscription {
    /// Events before the backlog are gone (dropped past [`LOG_CAP`], or from before the session was resumed).
    pub missed: bool,
    pub backlog: Vec<Logged>,
    pub rx: broadcast::Receiver<Logged>,
}

/// How long a request waits for an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Patience {
    /// Until this long has passed with no client there ([`Live::client_seen`]). The default, with [`ALONE`].
    WhileWatched(Duration),
    /// This long at most, whoever is there (`--approval-timeout <s>`).
    AtMost(Duration),
    /// Until answered or withdrawn (`--approval-timeout 0`).
    Forever,
}

/// How long a request waits with no client connected, unless `--approval-timeout` says otherwise.
pub const ALONE: Duration = Duration::from_secs(600);

/// How often a waiting request looks whether a client is still connected.
const LOOK: Duration = Duration::from_secs(1);

impl Patience {
    pub fn from_flag(seconds: Option<u64>) -> Self {
        match seconds {
            None => Self::WhileWatched(ALONE),
            Some(0) => Self::Forever,
            Some(n) => Self::AtMost(Duration::from_secs(n)),
        }
    }
}

/// A session's event log and the requests waiting on a person.
pub struct Live {
    log: Mutex<Log>,
    tx: broadcast::Sender<Logged>,
    approvals: Mutex<BTreeMap<String, PendingApproval>>,
    questions: Mutex<BTreeMap<String, PendingQuestion>>,
    next_id: AtomicU64,
    patience: Patience,
    /// When a client was last there ([`Live::client_seen`]).
    seen: Mutex<Instant>,
    /// Notified when something a client shows may have changed (`SessionOptions::on_change`).
    pub changed: Notify,
    /// Cancelled when the session is closed: open streams end.
    pub closed: CancellationToken,
}

struct Log {
    /// The last event's number.
    next: u64,
    /// The number before the first event's.
    start: u64,
    events: VecDeque<Logged>,
}

impl Log {
    /// Numbers start at the clock's milliseconds, not at 1: a session resumed (or a server restarted) numbers past
    /// everything a client saw before, so its old `Last-Event-ID` can't pass for one of this log's.
    fn new() -> Self {
        let start = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        Self { next: start, start, events: VecDeque::new() }
    }

    /// A client that has the events up to `after` (0: none) can't be brought up to date from what's kept.
    fn missed(&self, after: u64) -> bool {
        let kept_from = self.events.front().map_or(self.next, |(n, _)| n - 1);
        if after == 0 { kept_from > self.start } else { after < kept_from || after > self.next }
    }
}

struct PendingApproval {
    event: Value,
    once: bool,
    reason: bool,
    answer: oneshot::Sender<Decision>,
}

struct PendingQuestion {
    event: Value,
    count: usize,
    answer: oneshot::Sender<AskAnswer>,
}

/// Why an answer wasn't taken.
#[derive(Debug, PartialEq, Eq)]
pub enum AnswerError {
    /// No such request waits (answered already, or never asked).
    Unknown,
    /// The answer doesn't fit the request.
    Invalid(String),
}

impl Live {
    pub fn new(patience: Patience) -> Arc<Self> {
        let (tx, _) = broadcast::channel(1024);
        Arc::new(Self {
            log: Mutex::new(Log::new()),
            tx,
            approvals: Mutex::default(),
            questions: Mutex::default(),
            next_id: AtomicU64::new(1),
            patience,
            seen: Mutex::new(Instant::now()),
            changed: Notify::new(),
            closed: CancellationToken::new(),
        })
    }

    /// A client is there: it called this session's API (one that only polls `pending` counts), or its event stream is
    /// open (looked at while a request waits).
    pub fn client_seen(&self) {
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    /// Logs an event and sends it to every connected client.
    pub fn publish(&self, event: Value) {
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        log.next += 1;
        let entry: Logged = (log.next, event.to_string().into());
        if log.events.len() == LOG_CAP {
            log.events.pop_front();
        }
        log.events.push_back(entry.clone());
        // Sent under the lock, so a subscriber's backlog and its live events never overlap or leave a gap.
        let _ = self.tx.send(entry);
    }

    /// What a client that has the events up to `after` (0: none) gets first, and a receiver for what comes next.
    pub fn subscribe(&self, after: u64) -> Subscription {
        let log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        let rx = self.tx.subscribe();
        let missed = log.missed(after);
        // A number from another run of the session says nothing about this one's events: all of them.
        let after = if after > log.next { 0 } else { after };
        Subscription { missed, backlog: log.events.iter().filter(|(n, _)| *n > after).cloned().collect(), rx }
    }

    pub fn new_id(&self, prefix: &str) -> String {
        format!("{prefix}{}", self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    /// The requests waiting on a person, as their events.
    pub fn pending(&self) -> Value {
        let approvals: Vec<Value> =
            self.approvals.lock().unwrap_or_else(|e| e.into_inner()).values().map(|p| p.event.clone()).collect();
        let questions: Vec<Value> =
            self.questions.lock().unwrap_or_else(|e| e.into_inner()).values().map(|p| p.event.clone()).collect();
        json!({"approvals": approvals, "questions": questions})
    }

    /// A person's answer to approval `id`: `yes`, `always`, `no`, or `no` with a reason the model reads.
    pub fn answer_approval(&self, id: &str, decision: &str, reason: Option<&str>) -> Result<(), AnswerError> {
        let mut approvals = self.approvals.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pending) = approvals.get(id) else { return Err(AnswerError::Unknown) };
        let reason = reason.map(str::trim).filter(|r| !r.is_empty());
        let answer = match decision {
            "yes" => Decision::Yes,
            // A yes-or-no request (a host command, /mcp add) takes "always" as one yes, as the TUI's prompt does.
            "always" if pending.once => Decision::Yes,
            "always" => Decision::Always,
            "no" => match reason {
                Some(why) if pending.reason => Decision::Declined(why.to_string()),
                _ => Decision::No,
            },
            other => return Err(AnswerError::Invalid(format!("decision must be yes, always or no, not \"{other}\""))),
        };
        let pending = approvals.remove(id).expect("checked above");
        drop(approvals);
        let _ = pending.answer.send(answer);
        self.publish(json!({"type": "approval_resolved", "id": id, "decision": decision}));
        Ok(())
    }

    /// A person's answer to question `id`: one list of picks (labels or their own words) per question, or dismissed.
    pub fn answer_question(&self, id: &str, answers: Option<Vec<Vec<String>>>) -> Result<(), AnswerError> {
        let mut questions = self.questions.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pending) = questions.get(id) else { return Err(AnswerError::Unknown) };
        let answer = match answers {
            None => AskAnswer::Dismissed,
            Some(list) if list.len() != pending.count => {
                return Err(AnswerError::Invalid(format!("{} answers expected, one per question", pending.count)));
            }
            Some(list) => AskAnswer::Answered(list),
        };
        let pending = questions.remove(id).expect("checked above");
        drop(questions);
        let dismissed = answer == AskAnswer::Dismissed;
        let _ = pending.answer.send(answer);
        self.publish(json!({"type": "question_resolved", "id": id, "dismissed": dismissed}));
        Ok(())
    }

    /// The session is closing: every waiting approval is answered "no" and every question dismissed. An interrupt
    /// needs none of this: what the stopped turn asked is withdrawn as its wait is dropped ([`Withdraw`]), and a
    /// background subagent's question isn't the turn's, so it keeps waiting for its answer.
    pub fn refuse_all(&self) {
        let approvals = std::mem::take(&mut *self.approvals.lock().unwrap_or_else(|e| e.into_inner()));
        for (id, pending) in approvals {
            let _ = pending.answer.send(Decision::No);
            self.publish(json!({"type": "approval_resolved", "id": id, "decision": "interrupted"}));
        }
        let questions = std::mem::take(&mut *self.questions.lock().unwrap_or_else(|e| e.into_inner()));
        for (id, pending) in questions {
            let _ = pending.answer.send(AskAnswer::Dismissed);
            self.publish(json!({"type": "question_resolved", "id": id, "dismissed": true}));
        }
    }

    /// Waits for an answer until [`Patience`] runs out.
    async fn wait<T>(&self, rx: oneshot::Receiver<T>) -> Result<T, Waited> {
        let answered = async { rx.await.map_err(|_| Waited::Gone) };
        tokio::select! {
            biased;
            answer = answered => answer,
            () = self.out_of_patience() => Err(Waited::TimedOut),
        }
    }

    async fn out_of_patience(&self) {
        let limit = match self.patience {
            Patience::Forever => return std::future::pending().await,
            Patience::AtMost(limit) => return tokio::time::sleep(limit).await,
            Patience::WhileWatched(limit) => limit,
        };
        // Asked with nobody there, it still gets the whole time from now.
        self.client_seen();
        loop {
            tokio::time::sleep(LOOK.min(limit / 10)).await;
            if self.tx.receiver_count() > 0 {
                self.client_seen();
            }
            if self.seen.lock().unwrap_or_else(|e| e.into_inner()).elapsed() >= limit {
                return;
            }
        }
    }
}

/// Withdraws a request whose wait was dropped (its turn or its subagent was stopped): it leaves `pending`, so a later
/// answer is told nothing waits, and the clients hear it's over. An answered one is gone from `pending` already.
struct Withdraw<'a>(&'a Live, &'a str);

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        let Self(live, id) = self;
        if live.approvals.lock().unwrap_or_else(|e| e.into_inner()).remove(*id).is_some() {
            live.publish(json!({"type": "approval_resolved", "id": id, "decision": "interrupted"}));
        }
        if live.questions.lock().unwrap_or_else(|e| e.into_inner()).remove(*id).is_some() {
            live.publish(json!({"type": "question_resolved", "id": id, "dismissed": true}));
        }
    }
}

enum Waited {
    TimedOut,
    Gone,
}

/// What a client sees of an approval request: the TUI prompt's content, as JSON.
pub fn approval_event(id: &str, request: &ApprovalRequest) -> Value {
    let preview = &request.preview;
    let mut event = json!({
        "type": "approval_request",
        "id": id,
        "tool": request.tool,
        "label": request.label,
        "title": preview.title,
        "scope": {"key": request.scope.key, "description": request.scope.description},
        "once": request.once,
        "must_ask": request.must_ask,
        "network": request.network,
        "can_give_reason": request.reason,
    });
    let fields = [
        ("command", preview.command.as_ref()),
        ("text", preview.text.as_ref()),
        ("note", preview.note.as_ref()),
        ("warning", preview.warning.as_ref()),
        ("agent", request.agent.as_ref()),
    ];
    for (key, value) in fields {
        if let Some(value) = value {
            event[key] = value.clone().into();
        }
    }
    if let Some(diff) = &preview.diff {
        event["diff"] = json!(diff);
    }
    if let Some(files) = &preview.files {
        event["files"] =
            files.iter().map(|f| json!({"title": f.title, "diff": f.diff, "note": f.note})).collect::<Vec<_>>().into();
    }
    if let Some(door) = request.door {
        event["door"] = json!(door);
    }
    if let Some(rule) = request.protected {
        event["protected"] = json!({"pattern": rule.info().pattern, "why": rule.info().why});
    }
    event
}

/// The session's approver: asks the connected clients.
pub struct ServeApprover(pub Arc<Live>);

#[async_trait]
impl Approver for ServeApprover {
    async fn approve(&self, request: ApprovalRequest) -> Decision {
        let live = &self.0;
        let id = live.new_id("a");
        let event = approval_event(&id, &request);
        let (tx, rx) = oneshot::channel();
        let pending = PendingApproval { event: event.clone(), once: request.once, reason: request.reason, answer: tx };
        live.approvals.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), pending);
        let _withdraw = Withdraw(live, &id);
        live.publish(event);
        match live.wait(rx).await {
            Ok(decision) => decision,
            Err(Waited::TimedOut) => {
                live.approvals.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                live.publish(json!({"type": "approval_resolved", "id": id, "decision": "timed_out"}));
                Decision::Unavailable
            }
            Err(Waited::Gone) => Decision::No,
        }
    }
}

/// The session's asker (`ask_user`, `exit_plan`): asks the connected clients.
pub struct ServeAsker(pub Arc<Live>);

#[async_trait]
impl Asker for ServeAsker {
    async fn ask(&self, request: AskRequest) -> AskAnswer {
        let live = &self.0;
        let id = live.new_id("q");
        let mut event = json!({"type": "question", "id": id, "questions": request.questions});
        if let Some(plan) = &request.plan {
            event["plan"] = plan.clone().into();
        }
        let (tx, rx) = oneshot::channel();
        let pending = PendingQuestion { event: event.clone(), count: request.questions.len(), answer: tx };
        live.questions.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), pending);
        let _withdraw = Withdraw(live, &id);
        live.publish(event);
        match live.wait(rx).await {
            Ok(answer) => answer,
            Err(Waited::TimedOut) => {
                live.questions.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                live.publish(json!({"type": "question_resolved", "id": id, "dismissed": false, "timed_out": true}));
                AskAnswer::Unavailable(format!(
                    "{}: nobody answered in time. Decide yourself and say what you assumed.",
                    marv_tools::ask_user::NO_ONE_TO_ASK
                ))
            }
            Err(Waited::Gone) => AskAnswer::Dismissed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use marv_tools::{Preview, Scope};

    fn request(once: bool) -> ApprovalRequest {
        ApprovalRequest {
            reason: true,
            persists: false,
            tool: "bash".into(),
            label: "make".into(),
            preview: Preview { title: "Run a command".into(), command: Some("make".into()), ..Preview::default() },
            scope: Scope { key: "bash:net:make".into(), description: "make".into() },
            agent: None,
            network: true,
            once,
            must_ask: false,
            protected: None,
            door: None,
        }
    }

    async fn first_pending(live: &Live) -> String {
        for _ in 0..100 {
            if let Some(id) = live.pending()["approvals"][0]["id"].as_str() {
                return id.to_string();
            }
            tokio::task::yield_now().await;
        }
        panic!("no request arrived");
    }

    #[tokio::test]
    async fn an_approval_waits_for_a_client_and_takes_its_answer() {
        let live = Live::new(Patience::Forever);
        let approver = ServeApprover(live.clone());
        let asked = tokio::spawn(async move { approver.approve(request(false)).await });
        let id = first_pending(&live).await;
        assert_eq!(
            live.answer_approval(&id, "maybe", None),
            Err(AnswerError::Invalid("decision must be yes, always or no, not \"maybe\"".into()))
        );
        live.answer_approval(&id, "no", Some("use the cached build")).unwrap();
        assert_eq!(asked.await.unwrap(), Decision::Declined("use the cached build".into()));
        assert_eq!(live.answer_approval(&id, "yes", None), Err(AnswerError::Unknown), "answered once");
        let log = live.subscribe(0).backlog;
        let types: Vec<String> =
            log.iter().map(|(_, e)| serde_json::from_str::<Value>(e).unwrap()["type"].as_str().unwrap().to_string()).collect();
        assert_eq!(types, ["approval_request", "approval_resolved"]);
    }

    #[tokio::test]
    async fn always_on_a_yes_or_no_request_is_one_yes() {
        let live = Live::new(Patience::Forever);
        let approver = ServeApprover(live.clone());
        let asked = tokio::spawn(async move { approver.approve(request(true)).await });
        let id = first_pending(&live).await;
        live.answer_approval(&id, "always", None).unwrap();
        assert_eq!(asked.await.unwrap(), Decision::Yes);
    }

    #[tokio::test]
    async fn an_interrupt_refuses_what_waits_and_a_timeout_withdraws_it() {
        let live = Live::new(Patience::Forever);
        let approver = ServeApprover(live.clone());
        let asked = tokio::spawn(async move { approver.approve(request(false)).await });
        first_pending(&live).await;
        live.refuse_all();
        assert_eq!(asked.await.unwrap(), Decision::No);

        let live = Live::new(Patience::AtMost(Duration::from_millis(20)));
        assert_eq!(ServeApprover(live.clone()).approve(request(false)).await, Decision::Unavailable);
        assert_eq!(live.pending()["approvals"], json!([]));
    }

    /// #362: the clock runs only while no client is there.
    #[tokio::test]
    async fn a_request_nobody_can_answer_is_withdrawn_but_a_watched_one_waits() {
        assert_eq!(Patience::from_flag(None), Patience::WhileWatched(ALONE));
        assert_eq!(Patience::from_flag(Some(0)), Patience::Forever);
        let limit = Duration::from_secs(1);
        let live = Live::new(Patience::WhileWatched(limit));
        // Nobody there: refused as unanswerable once the time is up, not before, and never approved.
        let asked = Instant::now();
        assert_eq!(ServeApprover(live.clone()).approve(request(false)).await, Decision::Unavailable);
        assert!(asked.elapsed() >= limit, "{:?}", asked.elapsed());
        assert_eq!(live.pending()["approvals"], json!([]));
        let last = live.subscribe(0).backlog.pop().unwrap().1;
        assert!(last.contains("timed_out"), "{last}");
        let questions = AskRequest { questions: Vec::new(), plan: None };
        assert!(matches!(ServeAsker(live.clone()).ask(questions).await, AskAnswer::Unavailable(_)));

        // With a client connected it waits on. One that only polls counts too; then nobody, and it's withdrawn.
        let client = live.subscribe(0);
        let approver = ServeApprover(live.clone());
        let waiting = tokio::spawn(async move { approver.approve(request(false)).await });
        tokio::time::sleep(limit * 2).await;
        assert!(!waiting.is_finished());
        drop(client);
        for _ in 0..20 {
            tokio::time::sleep(limit / 10).await;
            live.client_seen();
        }
        assert!(!waiting.is_finished());
        assert_eq!(waiting.await.unwrap(), Decision::Unavailable);
    }

    #[tokio::test]
    async fn a_request_whose_turn_stopped_leaves_pending() {
        let live = Live::new(Patience::Forever);
        let approver = ServeApprover(live.clone());
        let asked = tokio::spawn(async move { approver.approve(request(false)).await });
        let id = first_pending(&live).await;
        // The session's approver drops the wait when its turn is stopped (`SessionApprover`).
        asked.abort();
        let _ = asked.await;
        assert_eq!(live.pending()["approvals"], json!([]));
        assert_eq!(live.answer_approval(&id, "yes", None), Err(AnswerError::Unknown), "nothing waits for it");
        let last = live.subscribe(0).backlog.pop().unwrap().1;
        assert!(last.contains("\"interrupted\""), "{last}");
    }

    #[test]
    fn a_late_subscriber_gets_the_backlog_after_its_last_id() {
        let live = Live::new(Patience::Forever);
        for n in 0..3 {
            live.publish(json!({"type": "note", "n": n}));
        }
        let first = live.subscribe(0).backlog[0].0;
        let log = live.subscribe(first).backlog;
        assert_eq!(log.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [first + 1, first + 2]);
    }

    #[test]
    fn a_client_that_missed_events_is_told() {
        let live = Live::new(Patience::Forever);
        assert!(!live.subscribe(0).missed, "nothing happened yet");
        for n in 0..LOG_CAP {
            live.publish(json!({"n": n}));
        }
        let all = live.subscribe(0);
        assert!(!all.missed);
        let (first, last) = (all.backlog[0].0, all.backlog[LOG_CAP - 1].0);
        assert!(!live.subscribe(first).missed && !live.subscribe(last).missed);
        live.publish(json!({"n": "one more"}));
        live.publish(json!({"n": "two more"}));
        assert!(live.subscribe(0).missed && live.subscribe(first).missed);
        assert!(!live.subscribe(first + 1).missed, "it has the last one dropped");
        // A number from before a resume, or from a clock set back since: everything kept, and the word that it isn't all.
        for elsewhere in [3, last + 1_000_000] {
            let got = live.subscribe(elsewhere);
            assert!(got.missed && got.backlog.len() == LOG_CAP, "{elsewhere}");
        }
    }
}
