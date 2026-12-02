//! Notifications (#324): telling the person when Marv is done or blocked, through the sinks their own config names.
//!
//! marv-rs only. The [`Notifier`] is the session's: the client makes it from the user's config (`"notify"`, read
//! only from `~/.marv/config.json`: `hooks::project_hooks_refusal` notes a project file's and ignores it) and hands it
//! to the session (`SessionInit::notify`), which sends it two kinds of notification:
//!
//! - **Marv's own events** ([`Event`]), with no model call: a turn finished, an approval or a question waiting (the
//!   session wraps the client's approver and asker: `NotifyingApprover`, `NotifyingAsker`), an error, the step or time
//!   limit. Their text is Marv's own, fixed words and the project folder's name, so every sink may carry it.
//! - **The model's `notify` tool** (`marv_tools::notify`, through [`NotifyHost`]): rate-limited ([`MODEL_EVERY`],
//!   [`MODEL_MAX`] per session). In a tainted conversation its text goes to the local sinks only: the webhook and ntfy
//!   leave the machine, and the text may carry what outside content planted (docs/SECURITY.md).
//!
//! Sinks: the terminal bell (the TUI writes BEL and an OSC 9 or OSC 777 notification, the text made printable), the
//! desktop (`notify-send`, or `osascript` on macOS, spawned without a shell, the text as its own arguments), a webhook
//! (POST JSON) and ntfy (a topic on ntfy.sh, or a full URL). None blocks the agent: each runs on its own thread or task,
//! and a failing sink is reported once per session (`SessionInit::on_warning`), then quiet.
//!
//! When (`"when"`): `unfocused` (default) only while the terminal doesn't have focus (focus reporting, the TUI's
//! `FocusGained`/`FocusLost`; before the terminal has said, it counts as unfocused), `always`, or `idle:5m` (no key
//! for that long). A run with no one at a terminal (`marv -p`, the SDK) notifies always, and has no bell.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use marv_tools::{ApprovalRequest, Approver, AskAnswer, AskRequest, Asker, Decision, NotifyHost, NotifyLevel};
use serde_json::{Map, Value, json};

/// The model's notifications: at most one in this long...
pub const MODEL_EVERY: Duration = Duration::from_secs(30);
/// ...and this many per session.
pub const MODEL_MAX: u32 = 20;
/// The same kind of event again within this long is dropped (parallel subagents' approvals come in bursts).
pub const EVENT_GAP: Duration = Duration::from_secs(10);
const SINK_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_TITLE_CHARS: usize = 80;
pub const MAX_BODY_CHARS: usize = 400;

/// When a notification goes out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NotifyWhen {
    /// Only while the terminal isn't focused (or hasn't said).
    #[default]
    Unfocused,
    Always,
    /// After this long without a key.
    Idle(Duration),
}

/// `"notify"` in the user's config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotifySettings {
    pub desktop: bool,
    pub bell: bool,
    pub webhook: Option<String>,
    /// A topic on ntfy.sh, or a full `https://…` URL of a topic.
    pub ntfy: Option<String>,
    pub when: NotifyWhen,
}

const KEYS: [&str; 5] = ["desktop", "bell", "webhook", "ntfy", "when"];

impl NotifySettings {
    /// Whether any sink is on: without one, the session offers no `notify` tool and sends nothing.
    pub fn has_sinks(&self) -> bool {
        self.desktop || self.bell || self.webhook.is_some() || self.ntfy.is_some()
    }

    /// Whether a sink leaves the machine.
    pub fn has_remote(&self) -> bool {
        self.webhook.is_some() || self.ntfy.is_some()
    }

    /// `"notify": {"desktop": true, "bell": true, "webhook": "https://…", "ntfy": "topic", "when": "unfocused"}`.
    pub fn from_value(value: &Value) -> Result<Option<Self>, Vec<String>> {
        let Value::Object(map) = value else {
            return match value {
                Value::Null => Ok(None),
                _ => Err(vec!["notify: expected an object, like {\"desktop\": true}".into()]),
            };
        };
        let mut problems = Vec::new();
        if let Some(key) = map.keys().find(|k| !KEYS.contains(&k.as_str())) {
            problems.push(format!("notify: unknown key \"{key}\" (one of {})", KEYS.join(", ")));
        }
        let mut flag = |key: &str| match map.get(key) {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                problems.push(format!("notify.{key}: expected true or false"));
                false
            }
        };
        let (desktop, bell) = (flag("desktop"), flag("bell"));
        let webhook = match map.get("webhook") {
            None | Some(Value::Null) => None,
            Some(Value::String(url)) if url.starts_with("https://") || url.starts_with("http://") => Some(url.clone()),
            Some(_) => {
                problems.push("notify.webhook: expected an http(s) address".into());
                None
            }
        };
        let ntfy = match map.get("ntfy") {
            None | Some(Value::Null) => None,
            Some(Value::String(topic)) if ntfy_url(topic).is_some() => Some(topic.clone()),
            Some(_) => {
                problems.push("notify.ntfy: expected a topic name (letters, digits, - and _) or an http(s) address".into());
                None
            }
        };
        let when = match map.get("when") {
            None | Some(Value::Null) => NotifyWhen::Unfocused,
            Some(Value::String(when)) => match parse_when(when) {
                Some(when) => when,
                None => {
                    problems.push(format!("notify.when: \"{when}\" isn't one of \"unfocused\", \"always\", \"idle:5m\""));
                    NotifyWhen::Unfocused
                }
            },
            Some(_) => {
                problems.push("notify.when: expected \"unfocused\", \"always\" or \"idle:<minutes>m\"".into());
                NotifyWhen::Unfocused
            }
        };
        if problems.is_empty() { Ok(Some(Self { desktop, bell, webhook, ntfy, when })) } else { Err(problems) }
    }

    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        if self.desktop {
            map.insert("desktop".into(), true.into());
        }
        if self.bell {
            map.insert("bell".into(), true.into());
        }
        if let Some(url) = &self.webhook {
            map.insert("webhook".into(), url.clone().into());
        }
        if let Some(topic) = &self.ntfy {
            map.insert("ntfy".into(), topic.clone().into());
        }
        let when = match self.when {
            NotifyWhen::Unfocused => None,
            NotifyWhen::Always => Some("always".to_string()),
            NotifyWhen::Idle(d) if d.as_secs() % 60 == 0 => Some(format!("idle:{}m", d.as_secs() / 60)),
            NotifyWhen::Idle(d) => Some(format!("idle:{}s", d.as_secs())),
        };
        if let Some(when) = when {
            map.insert("when".into(), when.into());
        }
        Value::Object(map)
    }
}

/// `unfocused`, `always`, `idle:5m`, `idle:90s`.
fn parse_when(text: &str) -> Option<NotifyWhen> {
    match text.trim() {
        "unfocused" => Some(NotifyWhen::Unfocused),
        "always" => Some(NotifyWhen::Always),
        other => {
            let idle = other.strip_prefix("idle:")?;
            let (number, unit) = idle.split_at(idle.find(|c: char| !c.is_ascii_digit()).unwrap_or(idle.len()));
            let n: u64 = number.parse().ok().filter(|n| *n > 0)?;
            let secs = match unit {
                "m" | "" => n * 60,
                "s" => n,
                _ => return None,
            };
            Some(NotifyWhen::Idle(Duration::from_secs(secs)))
        }
    }
}

/// Where a topic is published: a bare topic on ntfy.sh, or the address given.
pub fn ntfy_url(topic: &str) -> Option<String> {
    let topic = topic.trim();
    if topic.starts_with("https://") || topic.starts_with("http://") {
        return Some(topic.to_string());
    }
    let ok = !topic.is_empty() && topic.len() <= 64 && topic.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    ok.then(|| format!("https://ntfy.sh/{topic}"))
}

/// One notification, its text already safe for every sink ([`clean`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub title: String,
    pub body: String,
    pub level: NotifyLevel,
    /// The model wrote it (the `notify` tool); else it's Marv's own words.
    pub from_model: bool,
}

/// A notification's text as every sink may take it: printable, one line, no control characters (no escape sequence
/// can end an OSC early or move the cursor), capped.
pub fn clean(text: &str, max: usize) -> String {
    let printable = marv_core::printable(text);
    let one_line: String = printable.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let words = one_line.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.chars().count() <= max { words } else { format!("{}…", words.chars().take(max - 1).collect::<String>()) }
}

/// Marv's own events. Their text is fixed (and the project folder's name), never the model's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    TurnDone,
    /// A call waits for a yes or no; its tool's name.
    ApprovalWaiting {
        tool: String,
    },
    QuestionWaiting,
    Error,
    StepLimit,
    TimeLimit,
}

impl Event {
    fn kind(&self) -> &'static str {
        match self {
            Self::TurnDone => "done",
            Self::ApprovalWaiting { .. } => "approval",
            Self::QuestionWaiting => "question",
            Self::Error => "error",
            Self::StepLimit => "steps",
            Self::TimeLimit => "time",
        }
    }

    pub fn note(&self, project: &str) -> Note {
        let (title, body, level) = match self {
            Self::TurnDone => ("Marv is done".to_string(), format!("Finished in {project}."), NotifyLevel::Done),
            Self::ApprovalWaiting { tool } => {
                // A tool name, as MCP and Marv restrict them; anything else is left out.
                let tool: String =
                    tool.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').take(64).collect();
                let what = if tool.is_empty() { "A call".to_string() } else { format!("A {tool} call") };
                (
                    "Marv needs your approval".to_string(),
                    format!("{what} in {project} waits for a yes or no."),
                    NotifyLevel::NeedsYou,
                )
            }
            Self::QuestionWaiting => {
                ("Marv has a question".to_string(), format!("Answer it in the terminal ({project})."), NotifyLevel::NeedsYou)
            }
            Self::Error => (
                "Marv stopped on an error".to_string(),
                format!("The turn in {project} ended with an error."),
                NotifyLevel::NeedsYou,
            ),
            Self::StepLimit => (
                "Marv reached its step limit".to_string(),
                format!("The turn in {project} needs you to keep going."),
                NotifyLevel::NeedsYou,
            ),
            Self::TimeLimit => {
                ("Marv ran out of time".to_string(), format!("The run in {project} hit its time limit."), NotifyLevel::NeedsYou)
            }
        };
        Note { title: clean(&title, MAX_TITLE_CHARS), body: clean(&body, MAX_BODY_CHARS), level, from_model: false }
    }
}

/// How the TUI shows a note in the terminal (the bell sink). Set by the client; none: no bell.
pub type Bell = Arc<dyn Fn(&Note) + Send + Sync>;
pub type Warn = Arc<dyn Fn(String) + Send + Sync>;

const FOCUS_UNKNOWN: u8 = 0;
const FOCUSED: u8 = 1;
const UNFOCUSED: u8 = 2;

/// The session's notifications. Cheap to share (`Arc`).
pub struct Notifier {
    settings: NotifySettings,
    /// Someone is at a terminal (the TUI): `when` applies, and the bell can ring. Else every note goes out.
    attended: bool,
    focus: AtomicU8,
    last_key: Mutex<Instant>,
    project: Mutex<String>,
    bell: Mutex<Option<Bell>>,
    warn: Mutex<Option<Warn>>,
    /// Sinks that failed already: said once. Shared with the threads and tasks that send.
    failed: Arc<Mutex<HashSet<&'static str>>>,
    /// The model's notifications: how many, and the last one's time.
    model: Mutex<(u32, Option<Instant>)>,
    /// Each event kind's last time ([`EVENT_GAP`]).
    events: Mutex<HashMap<&'static str, Instant>>,
    /// Tests: sinks taken (in order), so a test can wait for one.
    sent: Mutex<Vec<&'static str>>,
    /// What's still being sent ([`Notifier::settle`]).
    pending: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl Notifier {
    /// A notifier for a session with someone at a terminal (`attended`: the TUI) or not (`marv -p`, the SDK).
    pub fn new(settings: NotifySettings, attended: bool) -> Arc<Self> {
        Arc::new(Self {
            settings,
            attended,
            focus: AtomicU8::new(FOCUS_UNKNOWN),
            last_key: Mutex::new(Instant::now()),
            project: Mutex::new("the project".into()),
            bell: Mutex::default(),
            warn: Mutex::default(),
            failed: Arc::default(),
            model: Mutex::new((0, None)),
            events: Mutex::default(),
            sent: Mutex::default(),
            pending: Mutex::default(),
        })
    }

    pub fn settings(&self) -> &NotifySettings {
        &self.settings
    }

    /// The project folder's name, for Marv's own texts (set by the session).
    pub fn set_project(&self, root: &std::path::Path) {
        let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| root.display().to_string());
        *lock(&self.project) = clean(&name, 60);
    }

    pub fn set_bell(&self, bell: Bell) {
        *lock(&self.bell) = Some(bell);
    }

    pub fn set_warn(&self, warn: Warn) {
        *lock(&self.warn) = Some(warn);
    }

    /// The terminal's focus changed (focus reporting).
    pub fn set_focus(&self, focused: bool) {
        self.focus.store(if focused { FOCUSED } else { UNFOCUSED }, Ordering::SeqCst);
    }

    /// The person pressed a key: they're here.
    pub fn touched(&self) {
        *lock(&self.last_key) = Instant::now();
    }

    /// Whether a note goes out now (`when`).
    pub fn wanted(&self) -> bool {
        if !self.attended {
            return true;
        }
        match self.settings.when {
            NotifyWhen::Always => true,
            NotifyWhen::Unfocused => self.focus.load(Ordering::SeqCst) != FOCUSED,
            NotifyWhen::Idle(after) => lock(&self.last_key).elapsed() >= after,
        }
    }

    /// One of Marv's own events: every sink may take its text.
    pub fn event(&self, event: Event) {
        if !self.settings.has_sinks() || !self.wanted() {
            return;
        }
        {
            let mut events = lock(&self.events);
            if events.get(event.kind()).is_some_and(|at| at.elapsed() < EVENT_GAP) {
                return;
            }
            events.insert(event.kind(), Instant::now());
        }
        let note = event.note(&lock(&self.project));
        self.deliver(&note, true);
    }

    /// The sinks `note` goes to (`remote`: the webhook and ntfy too), each on its own; what was used.
    fn deliver(&self, note: &Note, remote: bool) -> Vec<&'static str> {
        let mut used = Vec::new();
        if self.settings.bell && self.attended {
            let bell = lock(&self.bell).clone();
            if let Some(bell) = bell {
                bell(note);
                used.push("the terminal");
            }
        }
        if self.settings.desktop {
            self.desktop(note);
            used.push("the desktop");
        }
        if remote {
            if let Some(url) = self.settings.webhook.clone() {
                let body = json!({"title": note.title, "body": note.body, "level": note.level.as_str(), "from": if note.from_model { "model" } else { "marv" }});
                self.post("webhook", move |client| client.post(url).json(&body));
                used.push("the webhook");
            }
            if let Some(url) = self.settings.ntfy.as_deref().and_then(ntfy_url) {
                let priority = match note.level {
                    NotifyLevel::NeedsYou => "high",
                    NotifyLevel::Done => "default",
                    NotifyLevel::Info => "low",
                };
                let (title, body) =
                    (note.title.clone(), if note.body.is_empty() { note.title.clone() } else { note.body.clone() });
                // The title in the query, not a header: a header can't carry most of Unicode.
                self.post("ntfy", move |client| {
                    client.post(url).query(&[("title", title.as_str()), ("priority", priority), ("tags", "marv")]).body(body)
                });
                used.push("ntfy");
            }
        }
        lock(&self.sent).extend(used.iter().copied());
        used
    }

    /// The desktop notification, on a thread of its own: the program's argv, never a shell.
    fn desktop(&self, note: &Note) {
        let (program, args) = desktop_command(note, cfg!(target_os = "macos"));
        let failed = self.reporter("desktop notification");
        let show = move || {
            let status = std::process::Command::new(&program)
                .args(&args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            match status {
                Ok(s) if s.success() => {}
                Ok(s) => failed(format!("{program} exited with {s}")),
                Err(e) => failed(format!("couldn't run {program}: {e}")),
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => lock(&self.pending).push(handle.spawn_blocking(show)),
            Err(_) => {
                if let Err(e) = std::thread::Builder::new().name("marv-notify".into()).spawn(show) {
                    self.fail("desktop notification", format!("couldn't start a thread: {e}"));
                }
            }
        }
    }

    /// Waits up to `limit` for what's still being sent (the session's close: `marv -p` exits right after its reply,
    /// which would cut a webhook off mid-request).
    pub async fn settle(&self, limit: Duration) {
        let pending: Vec<_> = lock(&self.pending).drain(..).collect();
        let _ = tokio::time::timeout(limit, futures::future::join_all(pending)).await;
    }

    /// A POST on the session's runtime, never awaited by the caller.
    fn post(&self, sink: &'static str, request: impl FnOnce(&reqwest::Client) -> reqwest::RequestBuilder + Send + 'static) {
        let failed = self.reporter(sink);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            failed("no async runtime to send it from".into());
            return;
        };
        let task = handle.spawn(async move {
            let client = match reqwest::Client::builder().timeout(SINK_TIMEOUT).build() {
                Ok(client) => client,
                Err(e) => return failed(e.to_string()),
            };
            match request(&client).send().await {
                Ok(response) if response.status().is_success() => {}
                Ok(response) => failed(format!("it answered {}", response.status())),
                // Without the URL: a topic or a webhook's path can be its secret.
                Err(e) => failed(e.without_url().to_string()),
            }
        });
        let mut pending = lock(&self.pending);
        pending.retain(|t| !t.is_finished());
        pending.push(task);
    }

    /// Reports `sink`'s failure, once per session.
    fn reporter(&self, sink: &'static str) -> impl Fn(String) + Send + Sync + 'static {
        let (failed, warn) = (self.failed.clone(), lock(&self.warn).clone());
        move |error: String| {
            if !lock(&failed).insert(sink) {
                return;
            }
            if let Some(warn) = &warn {
                warn(format!("Notifications: the {sink} failed ({error}). Marv won't say so again this session."));
            }
        }
    }

    fn fail(&self, sink: &'static str, error: String) {
        self.reporter(sink)(error);
    }

    /// The sinks used so far (tests).
    pub fn sent(&self) -> Vec<&'static str> {
        lock(&self.sent).clone()
    }
}

/// The desktop notifier's argv: `notify-send` (its `--` ends the options, so a title starting with `-` is text), or
/// `osascript` reading the text from its own arguments (`item n of argv`), never spliced into the script.
pub fn desktop_command(note: &Note, macos: bool) -> (String, Vec<String>) {
    if macos {
        // osascript takes what follows the script as its arguments; a leading `-` could still read as an option.
        let arg = |t: &str| t.trim_start_matches('-').to_string();
        let args =
            ["-e", "on run argv", "-e", "display notification (item 2 of argv) with title (item 1 of argv)", "-e", "end run"]
                .iter()
                .map(|s| s.to_string())
                .chain([arg(&note.title), arg(&note.body)])
                .collect();
        return ("osascript".into(), args);
    }
    let urgency = match note.level {
        NotifyLevel::NeedsYou => "critical",
        NotifyLevel::Done => "normal",
        NotifyLevel::Info => "low",
    };
    let args = ["-a", "Marv", "-u", urgency, "--"]
        .iter()
        .map(|s| s.to_string())
        .chain([note.title.clone(), note.body.clone()])
        .collect();
    ("notify-send".into(), args)
}

impl NotifyHost for Notifier {
    fn has_remote(&self) -> bool {
        self.settings.has_remote()
    }

    fn notify(&self, title: &str, body: &str, level: NotifyLevel, remote: bool) -> Result<String, String> {
        {
            let mut model = lock(&self.model);
            if model.0 >= MODEL_MAX {
                return Err(format!(
                    "Not sent: at most {MODEL_MAX} notifications per session, and this session has sent them all."
                ));
            }
            if let Some(last) = model.1.filter(|at| at.elapsed() < MODEL_EVERY) {
                let wait = (MODEL_EVERY - last.elapsed()).as_secs() + 1;
                return Err(format!(
                    "Not sent: at most one notification every {} s (the next in {wait} s).",
                    MODEL_EVERY.as_secs()
                ));
            }
            if !self.wanted() {
                return Ok("Not sent: the user is at the terminal right now, so they'll read your reply.".into());
            }
            model.0 += 1;
            model.1 = Some(Instant::now());
        }
        let note = Note { title: clean(title, MAX_TITLE_CHARS), body: clean(body, MAX_BODY_CHARS), level, from_model: true };
        let used = self.deliver(&note, remote);
        let mut text = if used.is_empty() {
            "Not sent: no notification sink is on here.".to_string()
        } else {
            format!("Sent to {}.", used.join(", "))
        };
        if !remote && self.settings.has_remote() {
            text.push_str(" The webhook and ntfy were skipped: this conversation holds outside content, so your text only goes to notifications on this machine.");
        }
        Ok(text)
    }
}

/// The event a turn's end is (#324): none when the person ended it (Esc, a "no") or it was cut off.
pub fn turn_end_event(reason: crate::session::TurnEndReason) -> Option<Event> {
    use crate::session::TurnEndReason;
    use marv_core::StopReason;
    match reason {
        TurnEndReason::Done(StopReason::End) => Some(Event::TurnDone),
        TurnEndReason::Done(StopReason::MaxSteps) => Some(Event::StepLimit),
        TurnEndReason::Done(StopReason::TimeLimit) => Some(Event::TimeLimit),
        TurnEndReason::Done(StopReason::Error | StopReason::Loop | StopReason::Length) => Some(Event::Error),
        TurnEndReason::Done(StopReason::Aborted | StopReason::Declined) | TurnEndReason::Interrupted => None,
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The client's approver, with a notification when a person is about to be asked (not when a remembered "always"
/// answers: the session's own approver wraps this one). The step-limit question is the step-limit event.
pub struct NotifyingApprover {
    pub inner: Arc<dyn Approver>,
    pub notifier: Arc<Notifier>,
}

#[async_trait]
impl Approver for NotifyingApprover {
    async fn approve(&self, request: ApprovalRequest) -> Decision {
        let event = if request.tool == "continue" && request.scope.key == "continue" {
            Event::StepLimit
        } else {
            Event::ApprovalWaiting { tool: request.tool.clone() }
        };
        self.notifier.event(event);
        self.inner.approve(request).await
    }
}

/// The client's asker, with a notification when a question goes to the person (#305).
pub struct NotifyingAsker {
    pub inner: Arc<dyn Asker>,
    pub notifier: Arc<Notifier>,
}

#[async_trait]
impl Asker for NotifyingAsker {
    async fn ask(&self, request: AskRequest) -> AskAnswer {
        self.notifier.event(Event::QuestionWaiting);
        self.inner.ask(request).await
    }
}

#[cfg(test)]
pub(crate) mod tests;
