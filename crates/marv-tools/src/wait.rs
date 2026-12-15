//! `wait` (#323): blocks until the first of several conditions fires, or a timeout, so the model stops polling (a
//! `curl`, a `sleep`, a look at the logs, again: each one a step, a request and its tokens).
//!
//! marv-rs only. Each condition is watched inside the tool, on its own interval, and the first to fire ends the call
//! with what fired, its matching lines and how long it took. Esc (`ToolContext::cancel`) stops it at once.
//!
//! - `process_output`: a regex over a background process's output (`ProcessHost::logs`, the whole kept tail, so a
//!   line printed before the call counts too). Its process ending first ends the wait with its last lines.
//! - `port`: something listens on the port: a background process's forwarded port (`ProcessInfo::ports`, the only way
//!   to see a sandboxed server, which has a network of its own), or a listener in the host's `/proc/net/tcp{,6}`
//!   (`marv_tools::relay::parse_net_tcp`, shared with the process manager; a connect where there's no `/proc`).
//! - `http`: a GET answers (with `status`, or any 2xx/3xx). localhost only, without asking; any other site goes through
//!   `web_fetch`'s address checks and approval (`web:<domain>` scope, the same "always"; egress in a tainted
//!   conversation), and its result is the web's.
//! - `file`: a file in the project or an added folder exists, changes (size or mtime) or is gone.
//! - `command`: a check re-run every `interval_s` until it exits with `until_exit_code`, in the sandbox, without
//!   network, with the project read-only (a check reads, it doesn't build): bash's sandboxed command, asked like one
//!   (scope `bash::<cmd>`, so an "always" covers both), unasked where `approveSandboxed` or yolo would run it. No
//!   sandbox: refused (nothing would confine a command run over and over).
//! - `github_check`: a pull request's or commit's checks through the github door (`Github::read_for`, a plain read:
//!   never asks), until every check has finished; the result is GitHub's (`Provenance::Github`).
//!
//! At most one condition per call asks (a command or another site), so a call has one scope. The timeout is capped at
//! [`MAX_TIMEOUT_S`] and at the run's time limit (`marv -p --time-limit`, `bash::timeout_within_deadline`).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::BoxFuture;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::bash::{RunOptions, run_command, timeout_within_deadline};
use crate::github::Github;
use crate::types::{Door, Preview, ProcessState, Repaired, Scope, Tool, ToolContext, ToolError, ToolOutput};
use crate::web::address::{CheckOptions, check_address_unresolved};
use crate::web::fetch::{GetOptions, get, parse_url};
use crate::web_fetch::{domain_of, egress_key, web_scope};

pub const WAIT: &str = "wait";
pub const DEFAULT_TIMEOUT_S: u64 = 300;
/// 30 minutes: longer than any build or CI run worth waiting on in one call, short enough that a forgotten wait ends.
pub const MAX_TIMEOUT_S: u64 = 1800;
pub const MAX_CONDITIONS: usize = 8;
/// The matching lines a result shows, at most (the newest).
pub const MAX_LINES: usize = 20;
const MAX_LINE_CHARS: usize = 300;
/// How often the local conditions (a process's output, a port, a file) are looked at.
const TICK: Duration = Duration::from_millis(250);
const HTTP_LOCAL_EVERY: Duration = Duration::from_secs(1);
const HTTP_REMOTE_EVERY: Duration = Duration::from_secs(5);
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_INTERVAL_S: u64 = 5;
pub const MAX_INTERVAL_S: u64 = 300;
/// One run of a `command` check, at most.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// GitHub's API is rate-limited: CI takes minutes, a look every 15 s is plenty.
const GITHUB_EVERY: Duration = Duration::from_secs(15);
const GITHUB_TIMEOUT: Duration = Duration::from_secs(30);

pub const WAIT_DESCRIPTION: &str = "Wait until something happens, without polling: use it instead of sleep loops and repeated checks (curl, logs, CI status). Returns as soon as the first condition fires, with which one, the matching lines and how long it took, or at timeout_s; the user can stop it with Esc. Conditions (type and its fields): process_output {name, pattern}: a regex in a background process's output, what it printed already included. port {port}: something listens on that local port (your background processes' forwarded ports too). http {url, status}: a GET answers with status (default any 2xx or 3xx); localhost runs at once, another site asks like web_fetch. file {path, until}: a project file exists, changes or is gone. command {cmd, until_exit_code, interval_s}: a check re-run in the sandbox (no network, the project read-only) every interval_s until it exits with until_exit_code (default 0); asks like a sandboxed bash command. github_check {pr or sha}: a pull request's or commit's CI checks, until they all finish, and how they ended. An agent in a Herdr pane (a worker you spawned): the herdr tool's action wait, not this tool.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConditionKind {
    ProcessOutput,
    Port,
    Http,
    File,
    Command,
    GithubCheck,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FileUntil {
    #[default]
    Exists,
    Changed,
    Gone,
}

/// One condition, flat: `type` says which fields count. A flat object rather than a `oneOf` per type: providers
/// differ in what they take of JSON Schema's combinators, and every model reads a flat list of fields.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    #[serde(rename = "type")]
    pub kind: ConditionKind,
    pub name: Option<String>,
    pub pattern: Option<String>,
    pub port: Option<u64>,
    pub url: Option<String>,
    pub status: Option<u64>,
    pub path: Option<String>,
    pub until: Option<FileUntil>,
    pub cmd: Option<String>,
    pub until_exit_code: Option<i64>,
    pub interval_s: Option<u64>,
    pub pr: Option<Value>,
    pub sha: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitInput {
    pub conditions: Vec<Condition>,
    pub timeout_s: Option<u64>,
}

/// localhost, 127.0.0.1 or ::1, over http(s): the user's own machine, reached without asking.
pub fn is_local_url(url: &str) -> bool {
    let Ok(parsed) = parse_url(url) else { return false };
    matches!(parsed.scheme(), "http" | "https") && matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]" | "::1"))
}

fn remote_http(c: &Condition) -> bool {
    c.kind == ConditionKind::Http && !c.url.as_deref().is_some_and(is_local_url)
}

/// The conditions that ask: a command (like a sandboxed bash command) and a site other than localhost (like web_fetch).
fn asks(c: &Condition) -> bool {
    c.kind == ConditionKind::Command || remote_http(c)
}

/// A pull request as gh takes it: a number (`12`, `#12`) or a branch name, never something that reads as a flag.
fn pr_arg(value: &Value) -> Option<String> {
    let text = match value {
        Value::Number(n) => n.as_u64()?.to_string(),
        Value::String(s) => s.trim().trim_start_matches('#').to_string(),
        _ => return None,
    };
    let ok = !text.is_empty()
        && !text.starts_with('-')
        && text.len() <= 200
        && text.chars().all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c));
    ok.then_some(text)
}

fn sha_ok(sha: &str) -> bool {
    (4..=40).contains(&sha.len()) && sha.chars().all(|c| c.is_ascii_hexdigit())
}

/// The condition in a few words, for the label, the progress line and the result.
pub fn describe(c: &Condition) -> String {
    let s = |o: &Option<String>| o.clone().unwrap_or_default();
    match c.kind {
        ConditionKind::ProcessOutput => format!("/{}/ in {}'s output", s(&c.pattern), s(&c.name)),
        ConditionKind::Port => format!("port {}", c.port.unwrap_or(0)),
        ConditionKind::Http => match c.status {
            Some(status) => format!("{} answering {status}", s(&c.url)),
            None => format!("{} answering", s(&c.url)),
        },
        ConditionKind::File => {
            let until = match c.until.unwrap_or_default() {
                FileUntil::Exists => "existing",
                FileUntil::Changed => "changing",
                FileUntil::Gone => "gone",
            };
            format!("{} {until}", s(&c.path))
        }
        ConditionKind::Command => format!("$ {} exiting {}", s(&c.cmd), c.until_exit_code.unwrap_or(0)),
        ConditionKind::GithubCheck => match (&c.pr, &c.sha) {
            (Some(pr), _) => format!("CI of PR {}", pr_arg(pr).unwrap_or_default()),
            (None, sha) => format!("CI of {}", s(sha)),
        },
    }
}

/// Checks serde can't express, per condition type.
fn check_condition(i: usize, c: &Condition) -> Result<(), String> {
    let at = format!("conditions[{i}]");
    let missing = |field: &str| format!("{at}: {} needs {field}", type_name(c.kind));
    match c.kind {
        ConditionKind::ProcessOutput => {
            if c.name.as_deref().is_none_or(str::is_empty) {
                return Err(missing("name (the background process, as process list shows it)"));
            }
            let pattern = c.pattern.as_deref().filter(|p| !p.is_empty()).ok_or_else(|| missing("pattern (a regex)"))?;
            pattern_regex(pattern).map_err(|e| format!("{at}.pattern: {e}"))?;
        }
        ConditionKind::Port => {
            if !c.port.is_some_and(|p| (1..=65535).contains(&p)) {
                return Err(missing("port (1-65535)"));
            }
        }
        ConditionKind::Http => {
            let url = c.url.as_deref().filter(|u| !u.is_empty()).ok_or_else(|| missing("url"))?;
            let parsed = parse_url(url).map_err(|e| format!("{at}.url: {e}"))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(format!("{at}.url: only http and https"));
            }
            if c.status.is_some_and(|s| !(100..=599).contains(&s)) {
                return Err(format!("{at}.status: must be between 100 and 599"));
            }
        }
        ConditionKind::File => {
            if c.path.as_deref().is_none_or(str::is_empty) {
                return Err(missing("path"));
            }
        }
        ConditionKind::Command => {
            if c.cmd.as_deref().is_none_or(|s| s.trim().is_empty()) {
                return Err(missing("cmd (the shell command to re-run)"));
            }
            if c.until_exit_code.is_some_and(|e| !(0..=255).contains(&e)) {
                return Err(format!("{at}.until_exit_code: must be between 0 and 255"));
            }
            if c.interval_s.is_some_and(|s| !(1..=MAX_INTERVAL_S).contains(&s)) {
                return Err(format!("{at}.interval_s: must be between 1 and {MAX_INTERVAL_S}"));
            }
        }
        ConditionKind::GithubCheck => match (&c.pr, &c.sha) {
            (Some(pr), None) if pr_arg(pr).is_some() => {}
            (Some(_), None) => return Err(format!("{at}.pr: a pull request number or branch name")),
            (None, Some(sha)) if sha_ok(sha) => {}
            (None, Some(_)) => return Err(format!("{at}.sha: a commit hash (4-40 hex characters)")),
            _ => return Err(missing("either pr or sha, not both")),
        },
    }
    Ok(())
}

fn type_name(kind: ConditionKind) -> &'static str {
    match kind {
        ConditionKind::ProcessOutput => "process_output",
        ConditionKind::Port => "port",
        ConditionKind::Http => "http",
        ConditionKind::File => "file",
        ConditionKind::Command => "command",
        ConditionKind::GithubCheck => "github_check",
    }
}

/// A model's regex, size-limited (a pattern compiled per call must not take seconds or megabytes).
fn pattern_regex(pattern: &str) -> Result<Regex, String> {
    regex::RegexBuilder::new(pattern).size_limit(1 << 20).build().map_err(|e| e.to_string())
}

/// What ended a wait: the condition that fired (or that can't fire any more), in Marv's words, and its lines.
struct Fired {
    index: usize,
    /// "port 3000 is listening", "dev exited (code 1) before printing a match".
    what: String,
    lines: Vec<String>,
}

/// What each condition last saw, for the timeout's answer ("last run: exit 7").
type Seen = Arc<Mutex<Vec<Option<String>>>>;

fn note(seen: &Seen, index: usize, text: impl Into<String>) {
    if let Some(slot) = seen.lock().unwrap_or_else(|e| e.into_inner()).get_mut(index) {
        *slot = Some(text.into());
    }
}

fn short(line: &str) -> String {
    let line = line.trim_end();
    if line.chars().count() <= MAX_LINE_CHARS {
        return line.to_string();
    }
    format!("{}…", line.chars().take(MAX_LINE_CHARS).collect::<String>())
}

fn last_lines(text: &str, n: usize) -> Vec<String> {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].iter().map(|l| short(l)).collect()
}

fn seconds(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s < 10.0 { format!("{s:.1} s") } else { format!("{} s", d.as_secs()) }
}

/// The wait tool. `Wait::default()` reaches GitHub through the github tool's own environment.
#[derive(Clone)]
pub struct Wait {
    github: Github,
    /// How often `github_check` looks (tests shorten it).
    github_every: Duration,
}

impl Default for Wait {
    fn default() -> Self {
        Self { github: Github::default(), github_every: GITHUB_EVERY }
    }
}

impl Wait {
    /// A wait whose GitHub reads go through `github` and look every `every` (tests: a fake gh).
    pub fn with_github(github: Github, every: Duration) -> Self {
        Self { github, github_every: every }
    }

    async fn watch(&self, index: usize, c: &Condition, ctx: &ToolContext, seen: Seen) -> Fired {
        let fired = |what: String, lines: Vec<String>| Fired { index, what, lines };
        match c.kind {
            ConditionKind::ProcessOutput => {
                let (name, pattern) = (c.name.clone().unwrap_or_default(), c.pattern.clone().unwrap_or_default());
                let Ok(re) = pattern_regex(&pattern) else { return fired("its pattern doesn't compile".into(), vec![]) };
                let Some(processes) = &ctx.processes else { return fired(NO_PROCESSES.into(), vec![]) };
                loop {
                    // The state first: once it has exited, the logs read after are its last.
                    let state = processes.list().into_iter().find(|p| p.name == name);
                    let text = match processes.logs(&name, crate::process::MAX_LOG_LINES) {
                        Ok(text) => text,
                        Err(e) => return fired(format!("{name} can't be read: {e}"), vec![]),
                    };
                    let hits: Vec<&str> = text.lines().filter(|l| re.is_match(l)).collect();
                    if !hits.is_empty() {
                        let lines = hits[hits.len().saturating_sub(MAX_LINES)..].iter().map(|l| short(l)).collect();
                        return fired(format!("{name} printed a line matching /{pattern}/"), lines);
                    }
                    match state {
                        Some(info) if info.state == ProcessState::Exited => {
                            let code = info.exit_code.map_or("?".into(), |c| c.to_string());
                            return fired(
                                format!(
                                    "{name} exited (code {code}) without printing a line matching /{pattern}/; its last lines"
                                ),
                                last_lines(&text, 10),
                            );
                        }
                        None => return fired(format!("{name} is gone (stopped)"), vec![]),
                        _ => {}
                    }
                    note(&seen, index, format!("{name}'s last line: {}", last_lines(&text, 1).join("")));
                    tokio::time::sleep(TICK).await;
                }
            }
            ConditionKind::Port => {
                let port = c.port.unwrap_or(0) as u16;
                loop {
                    let forwarded = ctx
                        .processes
                        .as_ref()
                        .and_then(|p| p.list().into_iter().find(|i| i.state == ProcessState::Running && i.ports.contains(&port)));
                    if let Some(info) = forwarded {
                        return fired(format!("port {port} is listening ({}, on the user's localhost)", info.name), vec![]);
                    }
                    if host_listening(port).await {
                        return fired(format!("port {port} is listening"), vec![]);
                    }
                    tokio::time::sleep(TICK).await;
                }
            }
            ConditionKind::Http => {
                let url = c.url.clone().unwrap_or_default();
                let local = is_local_url(&url);
                loop {
                    let answer = if local { get_local(&url).await } else { get_remote(&url, ctx).await };
                    match answer {
                        Ok(status) if c.status.map_or((200..400).contains(&status), |want| want == u64::from(status)) => {
                            return fired(format!("{url} answered {status}"), vec![]);
                        }
                        Ok(status) => note(&seen, index, format!("{url} last answered {status}")),
                        Err(e) => note(&seen, index, format!("{url}: {e}")),
                    }
                    tokio::time::sleep(if local { HTTP_LOCAL_EVERY } else { HTTP_REMOTE_EVERY }).await;
                }
            }
            ConditionKind::File => {
                let shown = c.path.clone().unwrap_or_default();
                let path = match crate::files::resolve_in_project(ctx, &shown) {
                    Ok(path) => path,
                    Err(e) => return fired(format!("{shown} can't be watched: {e}"), vec![]),
                };
                let until = c.until.unwrap_or_default();
                let first = file_state(&path);
                loop {
                    let now = file_state(&path);
                    let done = match until {
                        FileUntil::Exists => now.is_some(),
                        FileUntil::Gone => now.is_none(),
                        FileUntil::Changed => now != first,
                    };
                    if done {
                        let what = match until {
                            FileUntil::Exists => "exists",
                            FileUntil::Gone => "is gone",
                            FileUntil::Changed if now.is_none() => "changed (it's gone)",
                            FileUntil::Changed => "changed",
                        };
                        return fired(format!("{shown} {what}"), vec![]);
                    }
                    tokio::time::sleep(TICK).await;
                }
            }
            ConditionKind::Command => {
                let cmd = c.cmd.clone().unwrap_or_default();
                let want = c.until_exit_code.unwrap_or(0) as i32;
                let every = Duration::from_secs(c.interval_s.unwrap_or(DEFAULT_INTERVAL_S));
                let mut runs = 0;
                loop {
                    runs += 1;
                    let options = RunOptions {
                        command: cmd.clone(),
                        root: ctx.root.clone(),
                        sandbox: true,
                        network: false,
                        timeout: COMMAND_TIMEOUT,
                        read_only: ctx.read_only.clone(),
                        project_read_only: true,
                        forwards: ctx.forwards.as_ref().map(|f| f.forwards()).unwrap_or_default(),
                        ..RunOptions::default()
                    };
                    let result = run_command(options, &ctx.sandbox, &ctx.cancel).await;
                    if result.output.starts_with("[sandbox failed to start") {
                        return fired(format!("$ {cmd} couldn't run"), last_lines(&result.output, 5));
                    }
                    if result.exit_code == Some(want) {
                        let runs = if runs == 1 { "on its first run".to_string() } else { format!("on run {runs}") };
                        return fired(format!("$ {cmd} exited with code {want} {runs}"), last_lines(&result.output, 10));
                    }
                    let code = match (result.exit_code, result.timed_out) {
                        (_, true) => format!("timed out after {} s", COMMAND_TIMEOUT.as_secs()),
                        (Some(code), _) => format!("exit code {code}"),
                        (None, _) => "stopped".into(),
                    };
                    let tail = last_lines(&result.output, 3).join("\n");
                    note(
                        &seen,
                        index,
                        format!(
                            "$ {cmd}, run {runs}: {code}{}",
                            if tail.is_empty() { String::new() } else { format!("\n{tail}") }
                        ),
                    );
                    tokio::time::sleep(every).await;
                }
            }
            ConditionKind::GithubCheck => {
                let args = match (&c.pr, &c.sha) {
                    (Some(pr), _) => ["pr", "checks", &pr_arg(pr).unwrap_or_default(), "--json", "name,state,bucket"]
                        .map(String::from)
                        .to_vec(),
                    (None, sha) => vec![
                        "api".into(),
                        format!("repos/{{owner}}/{{repo}}/commits/{}/check-runs", sha.clone().unwrap_or_default()),
                    ],
                };
                loop {
                    let result = match self.github.read_for(&args, ctx, GITHUB_TIMEOUT).await {
                        Ok(result) => result,
                        Err(e) => return fired(format!("GitHub can't be read: {e}"), vec![]),
                    };
                    match parse_checks(&result.output) {
                        Some(checks) if !checks.is_empty() && checks.iter().all(|c| c.done) => {
                            let failed: Vec<&Check> = checks.iter().filter(|c| !c.ok).collect();
                            let what = if failed.is_empty() {
                                format!("{}: all {} checks passed", describe(c), checks.len())
                            } else {
                                format!("{}: {} of {} checks failed", describe(c), failed.len(), checks.len())
                            };
                            // The failures first: they're what the model reads on.
                            let mut lines: Vec<String> = failed
                                .iter()
                                .chain(checks.iter().filter(|c| c.ok).collect::<Vec<_>>().iter())
                                .map(|c| short(&format!("{}: {}", c.name, c.conclusion)))
                                .collect();
                            lines.truncate(MAX_LINES);
                            return fired(what, lines);
                        }
                        Some(checks) => {
                            let running = checks.iter().filter(|c| !c.done).count();
                            note(
                                &seen,
                                index,
                                if checks.is_empty() {
                                    "no checks yet".to_string()
                                } else {
                                    format!("{running} of {} checks still running", checks.len())
                                },
                            );
                        }
                        None if result.exit_code != Some(0) => {
                            return fired("gh failed".into(), last_lines(&result.output, 5));
                        }
                        None => note(&seen, index, "gh's answer wasn't a list of checks"),
                    }
                    tokio::time::sleep(self.github_every).await;
                }
            }
        }
    }
}

const NO_PROCESSES: &str = "This agent has no background processes (only the main agent's process tool starts them).";

/// What a file looks like now: none when it doesn't exist.
fn file_state(path: &std::path::Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    std::fs::metadata(path).ok().map(|m| (m.len(), m.modified().ok()))
}

/// Whether something on this machine listens on `port`: the host's `/proc/net/tcp{,6}`, or a connect where there's
/// no `/proc` (macOS).
async fn host_listening(port: u16) -> bool {
    let v4 = std::fs::read_to_string("/proc/net/tcp");
    let v6 = std::fs::read_to_string("/proc/net/tcp6");
    if v4.is_err() && v6.is_err() {
        let connect = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port));
        return matches!(tokio::time::timeout(Duration::from_millis(200), connect).await, Ok(Ok(_)));
    }
    [v4, v6]
        .into_iter()
        .flatten()
        .any(|text| crate::relay::parse_net_tcp(&text).iter().any(|row| row.listening && row.port == port))
}

/// A GET to the user's own machine: no proxy (a proxy would answer for it), no redirects followed.
async fn get_local(url: &str) -> Result<u16, String> {
    let parsed = parse_url(url).map_err(|e| e.to_string())?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let response = client.get(parsed.as_str()).send().await.map_err(|e| connect_error(&e))?;
    Ok(response.status().as_u16())
}

fn connect_error(e: &reqwest::Error) -> String {
    if e.is_connect() {
        "nothing answers yet".into()
    } else if e.is_timeout() {
        format!("no answer within {} s", HTTP_TIMEOUT.as_secs())
    } else {
        e.to_string()
    }
}

/// A GET to another site: web_fetch's own (address checks on every hop, after the approval).
async fn get_remote(url: &str, ctx: &ToolContext) -> Result<u16, String> {
    let options = GetOptions { timeout: HTTP_TIMEOUT * 2, max_bytes: 64 * 1024, ..GetOptions::default() };
    get(url, &options, &ctx.cancel).await.map(|got| got.status).map_err(|e| e.to_string())
}

/// One CI check: finished or not, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Check {
    name: String,
    done: bool,
    ok: bool,
    conclusion: String,
}

/// gh's answer, either shape: `pr checks --json name,state,bucket` (a list with gh's buckets: pass, fail, pending,
/// skipping, cancel) or the REST check runs of a commit (`check_runs` with status and conclusion). None: neither.
fn parse_checks(output: &str) -> Option<Vec<Check>> {
    let value: Value = serde_json::from_str(output.trim()).ok()?;
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    if let Some(list) = value.as_array() {
        return Some(
            list.iter()
                .map(|c| {
                    let bucket = text(c, "bucket");
                    let done = !bucket.is_empty() && bucket != "pending";
                    let ok = matches!(bucket.as_str(), "pass" | "skipping");
                    let conclusion = if done { bucket } else { "running".into() };
                    Check { name: text(c, "name"), done, ok, conclusion }
                })
                .collect(),
        );
    }
    let runs = value.get("check_runs")?.as_array()?;
    Some(
        runs.iter()
            .map(|c| {
                let done = text(c, "status") == "completed";
                let conclusion = text(c, "conclusion");
                let ok = matches!(conclusion.as_str(), "success" | "neutral" | "skipped");
                Check { name: text(c, "name"), done, ok, conclusion: if done { conclusion } else { "running".into() } }
            })
            .collect(),
    )
}

/// A call that can't succeed here, refused in the preview (before anyone is asked) and again in `run`.
fn refusal(input: &WaitInput, ctx: &ToolContext) -> Option<ToolError> {
    for c in &input.conditions {
        match c.kind {
            ConditionKind::Command if !ctx.sandbox.active() => {
                return Some(ToolError::new(
                    "command: a command condition runs only in the sandbox, which is off here. Use another condition, or run the check with bash.",
                ));
            }
            ConditionKind::ProcessOutput => {
                let Some(processes) = &ctx.processes else { return Some(ToolError::new(NO_PROCESSES)) };
                let name = c.name.as_deref().unwrap_or("");
                if let Err(e) = processes.logs(name, 1) {
                    return Some(e);
                }
            }
            ConditionKind::GithubCheck if !ctx.doors.github => {
                return Some(ToolError::new(
                    "github_check: this session has no GitHub access (gh isn't logged in, or this agent can't use it).",
                ));
            }
            ConditionKind::Http if remote_http(c) => {
                let url = c.url.as_deref().unwrap_or("");
                if let Err(e) = parse_url(url).and_then(|u| check_address_unresolved(&u, &CheckOptions::default())) {
                    return Some(e);
                }
            }
            _ => {}
        }
    }
    None
}

#[async_trait]
impl Tool for Wait {
    type Input = WaitInput;

    fn name(&self) -> &str {
        WAIT
    }
    fn description(&self) -> &str {
        WAIT_DESCRIPTION
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "conditions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_CONDITIONS,
                    "description": "What to wait for; the first one that happens ends the wait.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "type": {"type": "string", "enum": ["process_output", "port", "http", "file", "command", "github_check"]},
                            "name": {"type": "string", "description": "process_output: the background process (as process list names it)."},
                            "pattern": {"type": "string", "description": "process_output: a regex matched against each line of its output, e.g. ready|listening on"},
                            "port": {"type": "integer", "minimum": 1, "maximum": 65535, "description": "port: the local port."},
                            "url": {"type": "string", "description": "http: the address, e.g. http://localhost:3000/health."},
                            "status": {"type": "integer", "minimum": 100, "maximum": 599, "description": "http: the status to wait for (default any 2xx or 3xx)."},
                            "path": {"type": "string", "description": "file: the file, in the project or an added folder."},
                            "until": {"type": "string", "enum": ["exists", "changed", "gone"], "description": "file: what to wait for (default exists)."},
                            "cmd": {"type": "string", "description": "command: the shell command (bash) to re-run, e.g. test -s dist/index.html"},
                            "until_exit_code": {"type": "integer", "minimum": 0, "maximum": 255, "description": "command: the exit code that ends the wait (default 0)."},
                            "interval_s": {"type": "integer", "minimum": 1, "maximum": MAX_INTERVAL_S, "description": format!("command: seconds between runs (default {DEFAULT_INTERVAL_S}).")},
                            "pr": {"type": ["integer", "string"], "description": "github_check: the pull request (number or branch)."},
                            "sha": {"type": "string", "description": "github_check: the commit (instead of pr)."}
                        },
                        "required": ["type"],
                        "additionalProperties": false
                    }
                },
                "timeout_s": {"type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_S, "description": format!("Give up after this many seconds. Default {DEFAULT_TIMEOUT_S}.")}
            },
            "required": ["conditions"],
            "additionalProperties": false
        })
    }
    /// Whether it asks is `needs_approval`'s: a command runs project code (in the sandbox), like bash.
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Execute
    }
    /// It changes nothing: its command sees the project read-only.
    fn checkpoint(&self) -> bool {
        false
    }
    fn check(&self, input: &WaitInput) -> Result<(), String> {
        if input.conditions.is_empty() || input.conditions.len() > MAX_CONDITIONS {
            return Err(format!("conditions: between 1 and {MAX_CONDITIONS}"));
        }
        if input.timeout_s.is_some_and(|t| !(1..=MAX_TIMEOUT_S).contains(&t)) {
            return Err(format!("timeout_s: must be between 1 and {MAX_TIMEOUT_S}"));
        }
        for (i, c) in input.conditions.iter().enumerate() {
            check_condition(i, c)?;
        }
        if input.conditions.iter().filter(|c| asks(c)).count() > 1 {
            return Err(
                "conditions: at most one command or non-localhost http condition per wait (each is asked on its own)".into()
            );
        }
        Ok(())
    }
    /// #265: a model on the Responses API sends every field it doesn't use as `""`, inside each condition too: a
    /// condition's empty fields are taken as absent (`until: ""` isn't a mistake to refuse).
    fn repair(&self, raw: &Value, _ctx: &ToolContext) -> Option<Repaired> {
        let conditions = raw.get("conditions")?.as_array()?;
        let padded = |c: &Value| c.as_object().is_some_and(|o| o.iter().any(|(k, v)| k != "type" && v == ""));
        if !conditions.iter().any(padded) {
            return None;
        }
        let mut input = raw.clone();
        for c in input["conditions"].as_array_mut()?.iter_mut().filter_map(Value::as_object_mut) {
            c.retain(|k, v| k == "type" || v != "");
        }
        Some(Repaired { input, note: None })
    }
    fn label(&self, input: &WaitInput) -> String {
        input.conditions.iter().map(describe).collect::<Vec<_>>().join(" · ")
    }
    /// A wait's own lines are the project's; a networked process's output, another site and GitHub are outside text.
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::Project
    }
    fn provenance_in(&self, input: &WaitInput, ctx: &ToolContext) -> marv_core::Provenance {
        use marv_core::Provenance;
        let networked =
            |name: &str| ctx.processes.as_ref().is_some_and(|p| p.list().iter().any(|info| info.name == name && info.network));
        input
            .conditions
            .iter()
            .map(|c| match c.kind {
                ConditionKind::GithubCheck => Provenance::Github,
                ConditionKind::Http if remote_http(c) => Provenance::Web,
                ConditionKind::ProcessOutput if networked(c.name.as_deref().unwrap_or("")) => Provenance::Network,
                _ => Provenance::Project,
            })
            .fold(Provenance::Project, Provenance::least_trusted)
    }
    /// A command (bash's sandboxed command) or another site (web_fetch) asks; the rest only looks.
    fn needs_approval(&self, input: &WaitInput) -> Option<bool> {
        Some(input.conditions.iter().any(asks))
    }
    fn uses_network(&self, input: &WaitInput) -> bool {
        input.conditions.iter().any(remote_http)
    }
    /// The scope of what it mirrors: bash's for the exact command (one "always" covers both), web_fetch's for the site.
    fn scope(&self, input: &WaitInput) -> Option<Scope> {
        let c = input.conditions.iter().find(|c| asks(c))?;
        Some(match c.kind {
            ConditionKind::Command => {
                Scope { key: format!("bash::{}", c.cmd.as_deref().unwrap_or("")), description: "this exact command".into() }
            }
            _ => {
                let url = c.url.as_deref().unwrap_or("");
                Scope { key: web_scope(url), description: format!("fetching from {}", domain_of(url)) }
            }
        })
    }
    fn egress_url(&self, input: &WaitInput) -> Option<String> {
        input.conditions.iter().find(|c| remote_http(c)).and_then(|c| egress_key(c.url.as_deref().unwrap_or("")))
    }
    fn door(&self, input: &WaitInput, _ctx: &ToolContext) -> Option<Door> {
        input.conditions.iter().any(|c| c.kind == ConditionKind::GithubCheck).then_some(Door::Github)
    }
    /// What yolo needs of bash: in the sandbox, no network. (The command sees even less: the project read-only.)
    fn auto_safe(&self, input: &WaitInput, ctx: &ToolContext) -> bool {
        ctx.sandbox.active() && !input.conditions.iter().any(remote_http)
    }
    /// `approveSandboxed`: a sandboxed check without network, as bash's.
    fn auto_sandboxed(&self, input: &WaitInput, ctx: &ToolContext) -> bool {
        self.auto_safe(input, ctx)
    }

    async fn preview(&self, input: &WaitInput, ctx: &ToolContext) -> Result<Preview, ToolError> {
        if let Some(refused) = refusal(input, ctx) {
            return Err(refused);
        }
        let timeout = input.timeout_s.unwrap_or(DEFAULT_TIMEOUT_S);
        let others = input.conditions.iter().filter(|c| !asks(c)).map(describe).collect::<Vec<_>>();
        let or = if others.is_empty() { String::new() } else { format!(" · or {}", others.join(", ")) };
        match input.conditions.iter().find(|c| asks(c)) {
            Some(c) if c.kind == ConditionKind::Command => Ok(Preview {
                title: "Re-run a check until it passes".into(),
                command: c.cmd.clone(),
                note: Some(format!(
                    "sandboxed · no network · the project read-only · every {} s until exit code {}, at most {timeout} s{or}",
                    c.interval_s.unwrap_or(DEFAULT_INTERVAL_S),
                    c.until_exit_code.unwrap_or(0)
                )),
                ..Preview::default()
            }),
            Some(c) => Ok(Preview {
                title: "Wait for a web page".into(),
                text: c.url.clone(),
                note: Some(format!("GET until it answers · fetched by Marv, not in the sandbox · at most {timeout} s{or}")),
                ..Preview::default()
            }),
            None => Ok(Preview { title: "Wait".into(), text: Some(self.label(input)), ..Preview::default() }),
        }
    }

    async fn run(&self, input: &WaitInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if let Some(refused) = refusal(input, ctx) {
            return Err(refused);
        }
        let timeout = Duration::from_secs(timeout_within_deadline(input.timeout_s.unwrap_or(DEFAULT_TIMEOUT_S), ctx.deadline));
        let label = self.label(input);
        ctx.report_progress(format!("waiting for {label}"));
        let seen: Seen = Arc::new(Mutex::new(vec![None; input.conditions.len()]));
        let watchers: Vec<BoxFuture<'_, Fired>> = input
            .conditions
            .iter()
            .enumerate()
            .map(|(i, c)| Box::pin(self.watch(i, c, ctx, seen.clone())) as BoxFuture<'_, Fired>)
            .collect();
        let started = Instant::now();
        let outcome = tokio::select! {
            (fired, _, _) = futures::future::select_all(watchers) => Some(fired),
            () = tokio::time::sleep(timeout) => None,
            () = ctx.cancel.cancelled() => {
                return Ok(ToolOutput::ok(
                    format!("Stopped by the user after {}, before any condition fired.", seconds(started.elapsed())),
                    "stopped",
                ));
            }
        };
        let elapsed = seconds(started.elapsed());
        let Some(fired) = outcome else {
            let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let mut text = format!("Timed out after {elapsed}: none of the conditions fired.");
            for (c, last) in input.conditions.iter().zip(seen) {
                text.push_str(&format!("\n- {}", describe(c)));
                if let Some(last) = last {
                    text.push_str(&format!(" (last seen: {last})"));
                }
            }
            return Ok(ToolOutput::ok(text, format!("timed out · {elapsed}")));
        };
        let mut text = format!("After {elapsed}: {}.", fired.what);
        if input.conditions.len() > 1 {
            text.push_str(&format!(" (condition {} of {})", fired.index + 1, input.conditions.len()));
        }
        if !fired.lines.is_empty() {
            text.push('\n');
            text.push_str(&fired.lines.join("\n"));
        }
        Ok(ToolOutput::ok(text, format!("{} · {elapsed}", describe(&input.conditions[fired.index]))))
    }
}

#[cfg(test)]
mod tests;
