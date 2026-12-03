//! The session's Python interpreter (#321): one long-lived process running [`DRIVER`], spawned in the same sandbox a
//! bash command gets, spoken to over line-delimited JSON on its stdin and stdout. New module (no Marv file).
//!
//! - **Started at the first call, not with the session**, so a session that never runs Python never looks for one.
//!   The interpreter: the project's `.venv/bin/python` when there is one (uv makes `.venv` too), else `python3` from
//!   `PATH`; a `.venv` whose Python can't start in the sandbox (uv's link into `~/.local/share/uv`, which the
//!   sandbox hides) falls back to `python3`, and the result says so.
//! - **The sandbox is bash's, fixed at the start**: only the project writable (plus Marv's state folder for the
//!   figures, bound at [`STATE_MOUNT`]), no network ever, `.git` and nested `.git` folders read-only (as for a command
//!   that runs without asking: an interpreter kept across turns has no reason to write the repository, and a planted
//!   hook would run outside the sandbox). New protected files are found after each run, removed and noted, as bash
//!   does. A change of `/sandbox` restarts it, so it never keeps running in a sandbox the person turned off or on.
//! - **A run that times out, or that the person stops, is interrupted** (SIGINT to the interpreter's main thread, by
//!   the driver's reader thread): what was defined is kept. One that doesn't stop within [`INTERRUPT_GRACE`] (a C
//!   extension that doesn't check for signals) is killed, and the next run starts fresh; the result says so.
//! - **Killed** by [`PythonKernel::shutdown`] (the session's `/clear`, `/resume`, a rewind of the conversation,
//!   `/fork`), [`PythonKernel::close`] (the session's end: nothing starts after it), and on drop. bwrap's
//!   `--die-with-parent` takes it down if Marv dies harder; the spawn runs on an async task, like bash's, never on a
//!   blocking-pool thread that could exit and take it along.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use marv_sandbox::git_guard::git_guard;
use marv_sandbox::protected::{created_note, nested_git_dirs, protected_snapshot, revert_created, scan_created};
use marv_sandbox::{Bind, CommandMounts, Prepared, Sandbox};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

use crate::types::ToolError;

/// The driver, run with `python -c` (no file to keep in step, and nothing in the project to shadow it).
pub const DRIVER: &str = include_str!("driver.py");
/// Where the state folder (figures, the capture file) appears inside the sandbox.
pub const STATE_MOUNT: &str = "/run/marv-python";
/// How long the interpreter has to start and say it's ready.
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an interrupted run has to stop before the interpreter is killed.
pub const INTERRUPT_GRACE: Duration = Duration::from_secs(5);
/// The capture file's name in the state folder: read back when the interpreter died mid-run.
const CAPTURE: &str = "output.txt";
/// What a crash's last output keeps.
const CRASH_TAIL: usize = 4000;

/// The interpreter a kernel runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interpreter {
    /// As the model reads it: `.venv/bin/python` or `python3`.
    pub shown: String,
    /// `3.12.1`.
    pub version: String,
    /// Which of numpy, pandas and matplotlib it can't import.
    pub missing: Vec<String>,
    /// The project's own environment (its packages are installed with `uv pip install`).
    pub venv: bool,
}

/// What one run came back with.
#[derive(Debug, Default)]
pub struct RunReport {
    /// Said before the output: the interpreter started, restarted, fell back.
    pub notes: Vec<String>,
    /// What it printed (stdout and stderr, in order).
    pub output: String,
    /// The last expression's `repr`, when it had a value.
    pub result: Option<String>,
    /// The traceback, trimmed to the code that ran.
    pub error: Option<String>,
    /// A module the code couldn't import (`pandas`), for the install hint.
    pub missing: Option<String>,
    /// Figures saved, as host paths.
    pub figures: Vec<PathBuf>,
    /// Figures that couldn't be saved (no state folder here, or savefig failed).
    pub figures_skipped: usize,
    /// The interpreter has no folder to save figures in (no output folder in this session, or macOS for now).
    pub no_figure_folder: bool,
    /// How it ended, when not by itself.
    pub ended: Option<Ended>,
    /// Marv's notes after it (protected files it created and that were removed).
    pub after: Vec<String>,
    /// The interpreter it ran in.
    pub interpreter: Option<Interpreter>,
}

/// A run that didn't end by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// Interrupted at its timeout; what was defined is kept.
    TimedOut(u64),
    /// Interrupted because the person stopped it.
    Stopped,
    /// Interrupted by an `interrupt` call.
    Interrupted,
    /// Didn't stop when interrupted (`TimedOut`, `Stopped` or `Interrupted` first): killed, everything defined is gone.
    Killed(Cause),
    /// The interpreter exited or crashed during the run: everything defined is gone.
    Died(Option<i32>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Timeout(u64),
    Stop,
    Interrupt,
}

/// Where a kernel keeps its files and how it's sandboxed: taken from the call that starts it.
#[derive(Debug, Clone)]
pub struct StartContext {
    pub root: PathBuf,
    pub sandbox: Arc<Sandbox>,
    /// Marv's state folder for it (`<tool-output>/python`). None: figures aren't saved.
    pub state: Option<PathBuf>,
}

struct Running {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    /// The sandbox's clean-up; dropping it while it runs kills it (bwrap's pid).
    prepared: Option<Prepared>,
    pid: Option<u32>,
    sandboxed: bool,
    interpreter: Interpreter,
    state: Option<PathBuf>,
    next_id: u64,
}

impl Running {
    async fn kill(mut self, sandbox: &Sandbox) {
        if let Some(pid) = self.pid {
            if self.sandboxed {
                sandbox.backend().kill(pid);
            } else {
                // Its own process group: everything it started goes too.
                let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGKILL);
            }
        }
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        if let Some(prepared) = self.prepared.as_mut() {
            prepared.finish();
        }
    }
}

#[derive(Deserialize)]
struct Ready {
    version: String,
    #[serde(default)]
    missing: Vec<String>,
}

#[derive(Deserialize, Default)]
struct Reply {
    #[serde(default)]
    output: String,
    result: Option<String>,
    error: Option<String>,
    missing: Option<String>,
    #[serde(default)]
    interrupted: bool,
    #[serde(default)]
    figures: Vec<String>,
    #[serde(default)]
    figures_skipped: usize,
}

/// The session's interpreter. One per session, shared by the main agent's turns.
pub struct PythonKernel {
    running: Mutex<Option<(Running, Arc<Sandbox>)>>,
    interrupt: Notify,
    busy: AtomicBool,
    closed: AtomicBool,
    next_figure: AtomicU64,
}

impl Default for PythonKernel {
    fn default() -> Self {
        Self::new()
    }
}

impl PythonKernel {
    pub fn new() -> Self {
        Self {
            running: Mutex::new(None),
            interrupt: Notify::new(),
            busy: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            next_figure: AtomicU64::new(0),
        }
    }

    /// Whether an interpreter is running now.
    pub async fn is_running(&self) -> bool {
        self.running.lock().await.is_some()
    }

    /// Ends the interpreter (what was defined goes); the next run starts a fresh one.
    pub async fn shutdown(&self) -> bool {
        let taken = self.running.lock().await.take();
        match taken {
            Some((running, sandbox)) => {
                running.kill(&sandbox).await;
                true
            }
            None => false,
        }
    }

    /// The session's end: the interpreter goes, and nothing starts after it.
    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.interrupt.notify_waiters();
        self.shutdown().await;
    }

    /// Interrupts a run in progress. False: nothing was running.
    pub fn interrupt(&self) -> bool {
        if !self.busy.load(Ordering::SeqCst) {
            return false;
        }
        self.interrupt.notify_waiters();
        true
    }

    fn check_open(&self) -> Result<(), ToolError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(ToolError::new("The Python session is shut down: Marv is closing."));
        }
        Ok(())
    }

    /// Runs `code`, starting the interpreter first if needed. `first_figure`'s numbering continues across restarts.
    pub async fn run(
        &self,
        code: &str,
        timeout: Duration,
        start: &StartContext,
        cancel: &CancellationToken,
    ) -> Result<RunReport, ToolError> {
        self.check_open()?;
        let mut guard = self.running.lock().await;
        let mut report = RunReport::default();
        self.ensure(&mut guard, start, cancel, &mut report.notes).await?;
        let Some((running, sandbox)) = guard.as_mut() else { return Err(ToolError::new("The interpreter didn't start.")) };
        report.interpreter = Some(running.interpreter.clone());
        report.no_figure_folder = running.state.is_none();
        let first_figure = self.next_figure_number(running.state.as_deref());
        running.next_id += 1;
        let request = json!({"id": running.next_id, "op": "run", "code": code, "first_figure": first_figure});
        let snapshot = (running.sandboxed && !marv_sandbox::home_project(&start.root, &sandbox.home))
            .then(|| protected_snapshot(&start.root));
        self.busy.store(true, Ordering::SeqCst);
        let outcome = self.exchange(running, &request, Some(timeout), cancel).await;
        self.busy.store(false, Ordering::SeqCst);
        match outcome {
            Exchange::Reply(reply, cause) => {
                let reply: Reply = serde_json::from_value(reply).unwrap_or_default();
                report.output = reply.output;
                report.result = reply.result;
                report.missing = reply.missing;
                report.figures_skipped = reply.figures_skipped;
                report.error = reply.error;
                if let Some(state) = &running.state {
                    report.figures =
                        reply.figures.iter().filter(|name| valid_figure_name(name)).map(|name| state.join(name)).collect();
                }
                self.next_figure.fetch_max(first_figure - 1 + reply.figures.len() as u64, Ordering::SeqCst);
                report.ended = match cause {
                    Some(Cause::Timeout(s)) => Some(Ended::TimedOut(s)),
                    Some(Cause::Stop) => Some(Ended::Stopped),
                    Some(Cause::Interrupt) => Some(Ended::Interrupted),
                    None if reply.interrupted => Some(Ended::Interrupted),
                    None => None,
                };
                if report.ended.is_some() && report.error.as_deref() == Some("KeyboardInterrupt") {
                    report.error = None;
                }
            }
            Exchange::Unresponsive(cause) => {
                if let Some((running, sandbox)) = guard.take() {
                    running.kill(&sandbox).await;
                }
                report.ended = Some(Ended::Killed(cause));
            }
            Exchange::Died => {
                let (running, sandbox) = guard.take().expect("running");
                let state = running.state.clone();
                let mut running = running;
                let code = match tokio::time::timeout(Duration::from_secs(2), running.child.wait()).await {
                    Ok(Ok(status)) => status.code(),
                    _ => None,
                };
                running.kill(&sandbox).await;
                report.output = state.map(|s| crash_tail(&s.join(CAPTURE))).unwrap_or_default();
                report.ended = Some(Ended::Died(code));
            }
        }
        if let Some(before) = snapshot {
            let mut created = scan_created(&start.root, &before);
            revert_created(&start.root, &mut created);
            if let Some(note) = created_note(&created) {
                report.after.push(note);
            }
        }
        Ok(report)
    }

    /// What's defined, as the driver describes it. None: no interpreter is running (nothing is defined).
    pub async fn vars(&self, cancel: &CancellationToken) -> Result<Option<String>, ToolError> {
        self.check_open()?;
        let mut guard = self.running.lock().await;
        let Some((running, _)) = guard.as_mut() else { return Ok(None) };
        running.next_id += 1;
        let request = json!({"id": running.next_id, "op": "vars"});
        match self.exchange(running, &request, Some(Duration::from_secs(30)), cancel).await {
            Exchange::Reply(reply, _) => Ok(Some(reply.get("output").and_then(|o| o.as_str()).unwrap_or_default().to_string())),
            Exchange::Unresponsive(_) | Exchange::Died => {
                if let Some((running, sandbox)) = guard.take() {
                    running.kill(&sandbox).await;
                }
                Err(ToolError::new("The interpreter didn't answer, so it was stopped: everything defined is gone."))
            }
        }
    }

    /// The next figure's number: after what this kernel saved and after any figure already in the folder (a resumed
    /// session's), so an earlier figure is never written over.
    fn next_figure_number(&self, state: Option<&Path>) -> u64 {
        let on_disk = state
            .and_then(|dir| std::fs::read_dir(dir).ok())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| figure_number(&e.file_name().to_string_lossy()))
            .max()
            .unwrap_or(0);
        self.next_figure.load(Ordering::SeqCst).max(on_disk) + 1
    }

    async fn ensure(
        &self,
        guard: &mut Option<(Running, Arc<Sandbox>)>,
        start: &StartContext,
        cancel: &CancellationToken,
        notes: &mut Vec<String>,
    ) -> Result<(), ToolError> {
        if let Some((running, sandbox)) = guard.as_mut() {
            let exited = matches!(running.child.try_wait(), Ok(Some(_)) | Err(_));
            let switched = running.sandboxed != start.sandbox.active();
            if !exited && !switched {
                return Ok(());
            }
            let sandbox = sandbox.clone();
            if let Some((running, _)) = guard.take() {
                running.kill(&sandbox).await;
            }
            notes.push(if switched {
                "The sandbox setting changed, so Python was restarted: everything defined before is gone.".into()
            } else {
                "The interpreter had exited, so Python was restarted: everything defined before is gone.".into()
            });
        }
        let venv = start.root.join(".venv/bin/python");
        let running = if std::fs::metadata(&venv).is_ok() {
            match spawn(&venv.to_string_lossy(), ".venv/bin/python", true, start, cancel).await {
                Ok(running) => running,
                Err(why) => {
                    if cancel.is_cancelled() {
                        return Err(why);
                    }
                    notes.push(format!(
                        "The project's .venv/bin/python couldn't start here ({}); using python3 instead, without the \
                         .venv's packages. (A uv-made .venv links to a Python under ~/.local/share/uv, which the \
                         sandbox hides; uv venv --python /usr/bin/python3 makes one that works.)",
                        why.0.trim_end_matches('.')
                    ));
                    spawn("python3", "python3", false, start, cancel).await?
                }
            }
        } else {
            spawn("python3", "python3", false, start, cancel).await?
        };
        let shown = &running.interpreter;
        notes.push(format!("Started Python {} ({}).", shown.version, shown.shown));
        *guard = Some((running, start.sandbox.clone()));
        Ok(())
    }

    /// Sends one request and reads its reply, interrupting it at `timeout`, a stop or an `interrupt` call.
    async fn exchange(
        &self,
        running: &mut Running,
        request: &serde_json::Value,
        timeout: Option<Duration>,
        cancel: &CancellationToken,
    ) -> Exchange {
        let line = format!("{request}\n");
        if running.stdin.write_all(line.as_bytes()).await.is_err() || running.stdin.flush().await.is_err() {
            return Exchange::Died;
        }
        let limit = timeout.map(|t| tokio::time::Instant::now() + t);
        let cause = tokio::select! {
            line = running.lines.next_line() => return reply_of(line),
            () = sleep_until(limit) => Cause::Timeout(timeout.map_or(0, |t| t.as_secs())),
            () = cancel.cancelled() => Cause::Stop,
            () = self.interrupt.notified() => Cause::Interrupt,
        };
        let interrupt = "{\"op\": \"interrupt\"}\n";
        if running.stdin.write_all(interrupt.as_bytes()).await.is_err() || running.stdin.flush().await.is_err() {
            return Exchange::Died;
        }
        match tokio::time::timeout(INTERRUPT_GRACE, running.lines.next_line()).await {
            Ok(line) => match reply_of(line) {
                Exchange::Reply(reply, _) => Exchange::Reply(reply, Some(cause)),
                other => other,
            },
            Err(_) => Exchange::Unresponsive(cause),
        }
    }
}

impl Drop for PythonKernel {
    fn drop(&mut self) {
        // A session dropped without close(): kill it now (kill_on_drop and the Prepared's drop do the rest).
        if let Ok(mut guard) = self.running.try_lock()
            && let Some((running, sandbox)) = guard.take()
            && let Some(pid) = running.pid
        {
            if running.sandboxed {
                sandbox.backend().kill(pid);
            } else {
                let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGKILL);
            }
        }
    }
}

enum Exchange {
    /// The reply, and why it was interrupted (None: it ended by itself).
    Reply(serde_json::Value, Option<Cause>),
    /// Interrupted, and it didn't stop.
    Unresponsive(Cause),
    /// Its pipes closed: it exited.
    Died,
}

fn reply_of(line: std::io::Result<Option<String>>) -> Exchange {
    match line {
        Ok(Some(line)) => match serde_json::from_str(&line) {
            Ok(reply) => Exchange::Reply(reply, None),
            Err(_) => Exchange::Died,
        },
        _ => Exchange::Died,
    }
}

async fn sleep_until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// `figure-12.png` → 12.
fn figure_number(name: &str) -> Option<u64> {
    name.strip_prefix("figure-")?.strip_suffix(".png")?.parse().ok()
}

/// Only names the driver makes: never a path, so a reply can't point Marv at another file.
pub fn valid_figure_name(name: &str) -> bool {
    figure_number(name).is_some() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

/// The end of what a crashed run printed: read without following a link (the sandbox can write the folder).
fn crash_tail(path: &Path) -> String {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::OpenOptionsExt;
    let Ok(mut file) = std::fs::OpenOptions::new().read(true).custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits()).open(path)
    else {
        return String::new();
    };
    let Ok(meta) = file.metadata() else { return String::new() };
    if !meta.is_file() {
        return String::new();
    }
    let skip = meta.len().saturating_sub(CRASH_TAIL as u64);
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(skip)).is_err() || file.take(CRASH_TAIL as u64).read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Makes the state folder (0700), never through a symlink.
fn state_folder(dir: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    if std::fs::symlink_metadata(dir).is_err() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).ok()?;
    }
    let meta = std::fs::symlink_metadata(dir).ok()?;
    (meta.is_dir() && !meta.file_type().is_symlink()).then(|| dir.to_path_buf())
}

/// Starts `program` with the driver, sandboxed as bash is when the sandbox is on, and waits for it to say it's ready.
async fn spawn(
    program: &str,
    shown: &str,
    venv: bool,
    start: &StartContext,
    cancel: &CancellationToken,
) -> Result<Running, ToolError> {
    let root = &start.root;
    let sandbox = &start.sandbox;
    let sandboxed = sandbox.active();
    // Seatbelt can't bind a folder yet (#152, as for the process door's relay): there the figures aren't saved.
    let binds_work = !sandboxed || sandbox.backend().processes();
    let state = start.state.as_deref().filter(|_| binds_work).and_then(state_folder);
    let mut binds = Vec::new();
    let (fig_arg, capture_arg) = match &state {
        Some(dir) => {
            let bind = Bind { source: dir.clone(), dest: STATE_MOUNT.into(), writable: true };
            let guest = if sandboxed { sandbox.backend().guest_path(&bind) } else { dir.clone() };
            binds.push(bind);
            (guest.to_string_lossy().into_owned(), guest.join(CAPTURE).to_string_lossy().into_owned())
        }
        None => (String::new(), String::new()),
    };
    let inner: Vec<OsString> = vec![program.into(), "-u".into(), "-c".into(), DRIVER.into(), fig_arg.into(), capture_arg.into()];
    let mut prepared = None;
    let mut cmd = if sandboxed {
        let guard = git_guard(root);
        let mut read_only = guard.read_only.clone();
        read_only.extend(nested_git_dirs(root));
        let mounts =
            CommandMounts { network: false, read_only, placeholders: guard.placeholders, binds, ..CommandMounts::default() };
        let command = sandbox.prepare(root, &mounts, &inner).map_err(ToolError::from)?;
        let cmd = tokio::process::Command::from(command.to_command(root));
        prepared = Some(command);
        cmd
    } else {
        let mut cmd = tokio::process::Command::new(&inner[0]);
        cmd.args(&inner[1..])
            .env_clear()
            .env("PATH", &sandbox.path)
            .env("HOME", &sandbox.home)
            .env("LANG", &sandbox.lang)
            .current_dir(root)
            .process_group(0);
        cmd
    };
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).spawn().map_err(
        |e| match e.kind() {
            std::io::ErrorKind::NotFound => ToolError::new(no_python()),
            _ => ToolError::new(format!("Couldn't start {shown}: {e}.")),
        },
    )?;
    let pid = child.id();
    if let Some(prepared) = prepared.as_mut() {
        prepared.spawned(pid);
    }
    let stdin = child.stdin.take().ok_or_else(|| ToolError::new("No stdin for the interpreter."))?;
    let stdout = child.stdout.take().ok_or_else(|| ToolError::new("No stdout for the interpreter."))?;
    let mut stderr = child.stderr.take();
    let mut lines = BufReader::new(stdout).lines();
    let ready = tokio::select! {
        line = tokio::time::timeout(START_TIMEOUT, lines.next_line()) => line,
        () = cancel.cancelled() => return Err(ToolError::new("Stopped before Python started.")),
    };
    let ready: Option<Ready> = match ready {
        Ok(Ok(Some(line))) => serde_json::from_str(&line).ok(),
        _ => None,
    };
    let Some(ready) = ready else {
        let _ = child.start_kill();
        let mut said = String::new();
        if let Some(stderr) = stderr.as_mut() {
            let _ = tokio::time::timeout(Duration::from_secs(2), stderr.take(4000).read_to_string(&mut said)).await;
        }
        let said = said.trim();
        // bwrap's `execvp python3: No such file or directory`, a shell's `not found`.
        if said.contains("No such file") || said.contains("not found") {
            if program == "python3" {
                return Err(ToolError::new(no_python()));
            }
            return Err(ToolError::new(format!("{shown} can't run in the sandbox: {said}")));
        }
        let said = if said.is_empty() { "it exited without saying why".to_string() } else { said.to_string() };
        return Err(ToolError::new(format!("{shown} didn't start: {said}")));
    };
    // After the start the driver's stderr goes to its capture file; anything bwrap says later is drained here.
    if let Some(mut stderr) = stderr {
        tokio::spawn(async move {
            let mut sink = Vec::new();
            let _ = stderr.read_to_end(&mut sink).await;
        });
    }
    let interpreter = Interpreter { shown: shown.to_string(), version: ready.version, missing: ready.missing, venv };
    Ok(Running { child, stdin, lines, prepared, pid, sandboxed, interpreter, state, next_id: 0 })
}

fn no_python() -> String {
    "No Python here: python3 isn't on PATH and the project has no .venv. Install Python 3 (or make a .venv in the \
     project), then try again."
        .into()
}
