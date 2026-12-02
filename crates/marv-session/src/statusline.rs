//! Custom status line (#312, new in marv-rs): a command from the user's own config whose output fills the TUI's
//! status bar (what Claude Code's `statusLine` does).
//!
//! ```json
//! "statusLine": { "command": "~/.marv/statusline.sh", "refreshMs": 1000 }
//! ```
//!
//! - **Only from the user's own config** (`~/.marv/config.json`, or `$MARV_CONFIG_DIR`), like session-start hooks
//!   ([`crate::hooks`]): [`crate::config::FileConfig::status_line`] is read from nowhere else, and a project's
//!   `.marv/config.json` naming `statusLine` gets the startup note ([`crate::hooks::project_hooks_refusal`]) and is
//!   never run. Cloning a repository must never run its commands.
//! - **Run like a session-start hook**: bash, the project folder, outside the sandbox, the host door's environment
//!   ([`marv_sandbox::host_env_now`]), in its own process group, killed with it after `timeoutMs` (default
//!   [`DEFAULT_TIMEOUT`]). [`StatusPayload`] goes in on stdin as one JSON object.
//! - **Shown, never sent**: the output only reaches the bar, never the model, so it taints nothing. The first line of
//!   stdout is shown through `printable()`, which drops escape sequences, colours included (the simplest safe choice:
//!   no terminal control from a script), cut to [`MAX_CHARS`].
//! - **When it runs** ([`StatusLineRunner`]): once at the start, then when something it's given changes (the client
//!   pokes it on every UI event; a run happens only when the JSON differs from the last run's), at most once per
//!   `refreshMs` (or [`DEBOUNCE`] without it). Only with `refreshMs` does it also run on a timer, for a script showing
//!   something Marv doesn't know about (a clock, the git branch): without it, an idle Marv runs nothing. Always on
//!   the Tokio runtime, never the UI thread; the bar keeps the last output meanwhile.
//! - **Failure falls back**: a non-zero exit, a timeout or no output puts the built-in bar back, and the error is told
//!   once ([`StatusUpdate::Fallback`]); the next good run fills the bar again.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// The command's time limit when the config gives none: a status line that takes longer is too slow to be one.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(1);
/// The longest `timeoutMs` the config may ask for.
pub const MAX_TIMEOUT_MS: u64 = 10_000;
/// The shortest `refreshMs`: anything faster spends the CPU on a bar.
pub const MIN_REFRESH_MS: u64 = 250;
/// Without `refreshMs`, the least time between two runs: a streaming reply pokes many times a second.
pub const DEBOUNCE: Duration = Duration::from_millis(300);
/// What's read of the command's stdout (and stderr), at most.
pub const OUTPUT_CAP: u64 = 16 * 1024;
/// The longest line the bar shows (characters).
pub const MAX_CHARS: usize = 300;

/// The config's `statusLine`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusLine {
    pub command: String,
    /// `refreshMs`: also run on this timer. `None`: only when something changes.
    pub refresh: Option<Duration>,
    pub timeout: Duration,
}

impl StatusLine {
    pub fn new(command: impl Into<String>) -> Self {
        Self { command: command.into(), refresh: None, timeout: DEFAULT_TIMEOUT }
    }

    /// Validates `statusLine` from the user's config file: a command, or `{"command": …, "refreshMs": …, "timeoutMs":
    /// …}`. Claude Code's `"type": "command"` and `"padding"` are accepted and ignored, so its entry can be copied over.
    pub fn from_value(raw: &Value) -> Result<Self, String> {
        let o = match raw {
            Value::String(command) if !command.trim().is_empty() => return Ok(Self::new(command.clone())),
            Value::Object(o) => o,
            _ => return Err("statusLine: expected { \"command\": …, \"refreshMs\": milliseconds }".into()),
        };
        let command = o.get("command").and_then(Value::as_str).filter(|c| !c.trim().is_empty());
        let Some(command) = command else { return Err("statusLine.command: expected a non-empty command".into()) };
        if o.get("type").is_some_and(|t| t != "command") {
            return Err("statusLine.type: only \"command\" is supported".into());
        }
        if let Some(key) = o.keys().find(|k| !["command", "refreshMs", "timeoutMs", "type", "padding"].contains(&k.as_str())) {
            return Err(format!("statusLine: unknown key \"{key}\""));
        }
        let ms = |key: &str, min: u64, max: u64| -> Result<Option<Duration>, String> {
            match o.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => match v.as_u64().filter(|n| (min..=max).contains(n)) {
                    Some(n) => Ok(Some(Duration::from_millis(n))),
                    None => Err(format!("statusLine.{key}: expected milliseconds, {min} to {max}")),
                },
            }
        };
        Ok(Self {
            command: command.to_string(),
            refresh: ms("refreshMs", MIN_REFRESH_MS, 24 * 3600 * 1000)?,
            timeout: ms("timeoutMs", 100, MAX_TIMEOUT_MS)?.unwrap_or(DEFAULT_TIMEOUT),
        })
    }

    /// As saved: a plain command where nothing else differs from the defaults.
    pub fn to_value(&self) -> Value {
        if self.refresh.is_none() && self.timeout == DEFAULT_TIMEOUT {
            return Value::from(self.command.clone());
        }
        let mut entry = Map::from_iter([("command".to_string(), Value::from(self.command.clone()))]);
        if let Some(refresh) = self.refresh {
            entry.insert("refreshMs".into(), Value::from(refresh.as_millis() as u64));
        }
        if self.timeout != DEFAULT_TIMEOUT {
            entry.insert("timeoutMs".into(), Value::from(self.timeout.as_millis() as u64));
        }
        Value::Object(entry)
    }
}

/// The status line a client starting in `root` runs: from `user`, the user's own config file, and from nowhere else.
/// A project's `.marv/config.json` naming one is only told about, with the hooks' note
/// ([`crate::hooks::session_start_hooks`] returns it).
pub fn status_line_command(user: Option<&crate::config::FileConfig>) -> Option<StatusLine> {
    user.and_then(|f| f.status_line.clone())
}

/// What the command gets on stdin, one JSON object.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusPayload {
    pub marv_version: String,
    pub session_id: String,
    /// The project folder, in full.
    pub cwd: String,
    /// The provider's id (`openrouter`, `ollama`…).
    pub provider: String,
    pub model: String,
    /// The session's cost so far in USD, when known (reported or estimated); `None` for a local model or before any.
    pub cost: Option<f64>,
    pub context: StatusContext,
    pub yolo: bool,
    /// The session's mode (#303): `default` or `plan`.
    pub mode: String,
    /// The output style's name (#310): `default` unless one was chosen.
    pub style: String,
    /// A turn is running.
    pub busy: bool,
    /// Background processes running.
    pub processes: usize,
}

/// The context window as the built-in bar shows it: the last request's size against the window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct StatusContext {
    pub used: Option<u64>,
    pub limit: Option<u64>,
    /// `used` of `limit`, 0–100, when both are known.
    pub percent: Option<u64>,
}

impl StatusContext {
    pub fn new(used: Option<u64>, limit: Option<u64>) -> Self {
        let percent = match (used, limit) {
            (Some(u), Some(l)) if l > 0 => Some((u * 100 + l / 2) / l),
            _ => None,
        };
        Self { used, limit: limit.filter(|l| *l > 0), percent }
    }
}

/// What the bar shows from `stdout`: its first line, printable, tabs as spaces, cut to [`MAX_CHARS`]. `None` when
/// that's empty.
pub fn first_line(stdout: &str) -> Option<String> {
    let line = marv_core::printable(stdout.lines().next().unwrap_or_default()).replace('\t', " ");
    let line = line.trim_end();
    if line.trim().is_empty() {
        return None;
    }
    Some(if line.chars().count() > MAX_CHARS { line.chars().take(MAX_CHARS).collect() } else { line.to_string() })
}

/// Runs the command once with `input` on stdin: the line to show, or why there's none (one line, not yet printable).
pub async fn run_status_line(config: &StatusLine, root: &Path, input: &str) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new("bash");
    cmd.arg("-c")
        .arg(&config.command)
        .current_dir(root)
        .env_clear()
        .envs(marv_sandbox::host_env::host_env_now())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // Its own group, so a timeout also ends what it started.
        .process_group(0)
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| format!("couldn't run: {e}"))?;
    let pid = child.id();
    let (Some(mut stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
        return Err("couldn't run: no pipes".into());
    };
    let input = input.to_string();
    let work = async move {
        let write = async move {
            // A script that never reads its stdin is fine: the broken pipe isn't its error.
            let _ = stdin.write_all(input.as_bytes()).await;
            drop(stdin);
        };
        let read = |pipe: Box<dyn tokio::io::AsyncRead + Unpin + Send>| async move {
            let mut bytes = Vec::new();
            let _ = pipe.take(OUTPUT_CAP).read_to_end(&mut bytes).await;
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let ((), out, err) = tokio::join!(write, read(Box::new(stdout)), read(Box::new(stderr)));
        let status = child.wait().await;
        (status, out, err)
    };
    let (status, out, err) = match tokio::time::timeout(config.timeout, work).await {
        Ok(done) => done,
        Err(_) => {
            if let Some(pid) = pid {
                marv_sandbox::kill_group(pid);
            }
            return Err(format!("timed out after {} ms", config.timeout.as_millis()));
        }
    };
    match status.map(|s| s.code()) {
        Ok(Some(0)) => first_line(&out).ok_or_else(|| "printed nothing".to_string()),
        Ok(code) => {
            let why = err.lines().find(|l| !l.trim().is_empty()).map(|l| format!(": {}", l.trim())).unwrap_or_default();
            Err(match code {
                Some(code) => format!("failed (exit {code}){why}"),
                None => format!("was killed{why}"),
            })
        }
        Err(e) => Err(format!("couldn't run: {e}")),
    }
}

/// What the client does with a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusUpdate {
    /// Show this line in the bar.
    Show(String),
    /// Show the built-in bar. `error` is the one-line note to tell the person, only the first time a run fails.
    Fallback { error: Option<String> },
}

/// Runs the status line in the background: see the module doc for when. Dropping it stops it (and kills a run).
pub struct StatusLineRunner {
    poke: Arc<Notify>,
    stop: CancellationToken,
}

impl StatusLineRunner {
    /// Starts it on the current Tokio runtime (`None` outside one). `payload` is asked for what the command gets each
    /// time a run is due; `on_update` hears each change of what the bar should show.
    pub fn start(
        config: StatusLine,
        root: PathBuf,
        payload: impl Fn() -> StatusPayload + Send + Sync + 'static,
        on_update: impl Fn(StatusUpdate) + Send + Sync + 'static,
    ) -> Option<Self> {
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let (poke, stop) = (Arc::new(Notify::new()), CancellationToken::new());
        let runner = Self { poke: poke.clone(), stop: stop.clone() };
        handle.spawn(async move {
            tokio::select! {
                () = stop.cancelled() => {}
                () = run_loop(config, root, poke, payload, on_update) => {}
            }
        });
        Some(runner)
    }

    /// Something the bar might show changed: a run follows unless the JSON is the same as last time.
    pub fn poke(&self) {
        self.poke.notify_one();
    }
}

impl Drop for StatusLineRunner {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

async fn run_loop(
    config: StatusLine,
    root: PathBuf,
    poke: Arc<Notify>,
    payload: impl Fn() -> StatusPayload,
    on_update: impl Fn(StatusUpdate),
) {
    let gap = config.refresh.unwrap_or(DEBOUNCE);
    let mut last_run: Option<Instant> = None;
    let mut last_input: Option<String> = None;
    let mut shown: Option<StatusUpdate> = None;
    let mut told = false;
    // The first run is due at once; later ones on a poke, or on the timer when there's one.
    let mut timed = true;
    loop {
        if last_run.is_some() {
            let tick = async {
                match (config.refresh, last_run) {
                    (Some(refresh), Some(at)) => tokio::time::sleep_until((at + refresh).into()).await,
                    _ => std::future::pending().await,
                }
            };
            timed = tokio::select! {
                () = poke.notified() => false,
                () = tick => true,
            };
            // At most once per gap: pokes meanwhile fold into this run.
            if let Some(at) = last_run {
                tokio::time::sleep_until((at + gap).into()).await;
            }
        }
        let input = serde_json::to_string(&payload()).unwrap_or_default();
        if !timed && last_input.as_deref() == Some(input.as_str()) {
            continue;
        }
        let result = run_status_line(&config, &root, &input).await;
        last_run = Some(Instant::now());
        last_input = Some(input);
        let update = match result {
            Ok(line) => StatusUpdate::Show(line),
            Err(error) => {
                let error = (!told).then(|| format!("Status line {}: {error}", one_line(&config.command)));
                told = true;
                StatusUpdate::Fallback { error }
            }
        };
        let quiet = |u: &StatusUpdate| match u {
            StatusUpdate::Fallback { .. } => StatusUpdate::Fallback { error: None },
            show => show.clone(),
        };
        if shown.as_ref() != Some(&quiet(&update)) || matches!(&update, StatusUpdate::Fallback { error: Some(_) }) {
            shown = Some(quiet(&update));
            on_update(update);
        }
    }
}

/// A command on one line, for the note.
fn one_line(command: &str) -> String {
    let first = command.trim().lines().next().unwrap_or_default();
    if command.trim().lines().nth(1).is_some() { format!("{first} …") } else { first.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A temp folder, removed when the test ends (CI fails on leftovers in /tmp).
    fn temp() -> crate::worktree::tests::Temp {
        crate::worktree::tests::Temp::new("statusline")
    }

    #[test]
    fn the_config_parses_and_round_trips() {
        let full = json!({"command": "~/.marv/statusline.sh", "refreshMs": 1000});
        let line = StatusLine::from_value(&full).unwrap();
        assert_eq!(line.command, "~/.marv/statusline.sh");
        assert_eq!(line.refresh, Some(Duration::from_millis(1000)));
        assert_eq!(line.timeout, DEFAULT_TIMEOUT);
        assert_eq!(line.to_value(), full);
        assert_eq!(StatusLine::from_value(&json!("date")).unwrap(), StatusLine::new("date"));
        assert_eq!(StatusLine::new("date").to_value(), json!("date"));
        // Claude Code's entry, copied over.
        let theirs = StatusLine::from_value(&json!({"type": "command", "command": "x.sh", "padding": 0})).unwrap();
        assert_eq!(theirs, StatusLine::new("x.sh"));
        let timeout = StatusLine::from_value(&json!({"command": "x", "timeoutMs": 500})).unwrap();
        assert_eq!(timeout.timeout, Duration::from_millis(500));
        for (bad, says) in [
            (json!({"refreshMs": 1000}), "statusLine.command"),
            (json!({"command": ""}), "statusLine.command"),
            (json!({"command": "x", "refreshMs": 10}), "statusLine.refreshMs"),
            (json!({"command": "x", "timeoutMs": 60_000}), "statusLine.timeoutMs"),
            (json!({"command": "x", "type": "static"}), "statusLine.type"),
            (json!({"command": "x", "every": 1}), "unknown key \"every\""),
            (json!(true), "statusLine:"),
        ] {
            let error = StatusLine::from_value(&bad).unwrap_err();
            assert!(error.contains(says), "{bad}: {error}");
        }
    }

    #[test]
    fn the_payload_has_every_field_the_issue_names() {
        let payload = StatusPayload {
            marv_version: "0.16.5".into(),
            session_id: "abc".into(),
            cwd: "/p".into(),
            provider: "openrouter".into(),
            model: "x/y".into(),
            cost: Some(0.25),
            context: StatusContext::new(Some(8_000), Some(32_000)),
            yolo: true,
            mode: "plan".into(),
            style: "explain".into(),
            busy: false,
            processes: 2,
        };
        assert_eq!(
            serde_json::to_value(&payload).unwrap(),
            json!({
                "marvVersion": "0.16.5", "sessionId": "abc", "cwd": "/p", "provider": "openrouter", "model": "x/y",
                "cost": 0.25, "context": {"used": 8000, "limit": 32000, "percent": 25}, "yolo": true, "mode": "plan",
                "style": "explain", "busy": false, "processes": 2
            })
        );
        assert_eq!(StatusContext::new(Some(5), None).percent, None);
        assert_eq!(StatusContext::new(None, Some(0)).limit, None);
    }

    #[test]
    fn only_the_first_line_shows_without_escapes() {
        assert_eq!(first_line("\u{1b}[32mmain\u{1b}[0m\tok\nsecond").as_deref(), Some("main ok"));
        assert_eq!(first_line("\u{1b}]0;title\u{7}x").as_deref(), Some("x"));
        assert_eq!(first_line("  \n"), None);
        assert_eq!(first_line("").as_deref(), None);
        assert_eq!(first_line(&"é".repeat(400)).unwrap().chars().count(), MAX_CHARS);
    }

    #[tokio::test]
    async fn the_command_reads_the_json_on_stdin() {
        let temp = temp();
        let root = temp.0.clone();
        let line = StatusLine::new("read -r json; echo \"got $json\"; echo second");
        let shown = run_status_line(&line, &root, r#"{"model":"m"}"#).await;
        assert_eq!(shown.as_deref(), Ok(r#"got {"model":"m"}"#));
        // A script that ignores stdin is fine.
        assert_eq!(run_status_line(&StatusLine::new("echo hi"), &root, &"x".repeat(200_000)).await.as_deref(), Ok("hi"));
    }

    #[tokio::test]
    async fn failure_timeout_and_silence_are_errors() {
        let temp = temp();
        let root = temp.0.clone();
        let failed = run_status_line(&StatusLine::new("echo oops >&2; exit 3"), &root, "{}").await.unwrap_err();
        assert_eq!(failed, "failed (exit 3): oops");
        assert_eq!(run_status_line(&StatusLine::new("true"), &root, "{}").await.unwrap_err(), "printed nothing");
        let slow = StatusLine { timeout: Duration::from_millis(200), ..StatusLine::new("sleep 5; echo late") };
        let started = Instant::now();
        assert_eq!(run_status_line(&slow, &root, "{}").await.unwrap_err(), "timed out after 200 ms");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    fn collect() -> (Arc<std::sync::Mutex<Vec<StatusUpdate>>>, impl Fn(StatusUpdate) + Send + Sync + 'static) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let into = seen.clone();
        (seen, move |u| into.lock().unwrap().push(u))
    }

    async fn wait_for(seen: &std::sync::Mutex<Vec<StatusUpdate>>, n: usize) {
        for _ in 0..200 {
            if seen.lock().unwrap().len() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("only {:?}", seen.lock().unwrap());
    }

    /// It runs at the start, again when the payload changes, not when it doesn't, and a failure falls back with the
    /// error told once; the next good run shows again.
    #[tokio::test]
    async fn the_runner_runs_on_changes_and_falls_back_on_failure() {
        let temp = temp();
        let root = temp.0.clone();
        let model = Arc::new(std::sync::Mutex::new("a".to_string()));
        let m = model.clone();
        let payload = move || StatusPayload { model: m.lock().unwrap().clone(), ..Default::default() };
        // Prints the model; "bad" fails.
        let line = StatusLine::new(r#"m=$(sed 's/.*"model":"\([^"]*\)".*/\1/'); [ "$m" = bad ] && exit 1; echo "model $m""#);
        let (seen, on_update) = collect();
        let runner = StatusLineRunner::start(line, root, payload, on_update).unwrap();
        wait_for(&seen, 1).await;
        assert_eq!(seen.lock().unwrap()[0], StatusUpdate::Show("model a".into()));
        // A poke with nothing changed runs nothing new.
        runner.poke();
        tokio::time::sleep(DEBOUNCE * 2).await;
        assert_eq!(seen.lock().unwrap().len(), 1);
        *model.lock().unwrap() = "bad".into();
        runner.poke();
        wait_for(&seen, 2).await;
        assert!(matches!(&seen.lock().unwrap()[1], StatusUpdate::Fallback { error: Some(e) } if e.contains("failed (exit 1)")));
        *model.lock().unwrap() = "b".into();
        runner.poke();
        wait_for(&seen, 3).await;
        *model.lock().unwrap() = "bad".into();
        runner.poke();
        wait_for(&seen, 4).await;
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen[2], StatusUpdate::Show("model b".into()));
        assert_eq!(seen[3], StatusUpdate::Fallback { error: None }, "the error is told once");
    }

    /// With `refreshMs` it also runs on the timer, whatever changed.
    #[tokio::test]
    async fn refresh_runs_on_a_timer() {
        let temp = temp();
        let root = temp.0.clone();
        let count = root.join("count");
        let line = StatusLine {
            refresh: Some(Duration::from_millis(MIN_REFRESH_MS)),
            // tr: macOS's wc pads the number with spaces.
            ..StatusLine::new(format!("echo x >> '{}'; wc -l < '{}' | tr -d ' '", count.display(), count.display()))
        };
        let (seen, on_update) = collect();
        let _runner = StatusLineRunner::start(line, root, StatusPayload::default, on_update).unwrap();
        wait_for(&seen, 3).await;
        assert_eq!(seen.lock().unwrap()[2], StatusUpdate::Show("3".into()));
    }
}
