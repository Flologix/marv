//! `bash`: run a shell command in the project folder, in the sandbox.
//!
//! Ports Marv's `src/tools/bash.ts`. The sandbox (bwrap arguments, `.git` guard, notes) is marv-sandbox.
//!
//! - stdout and stderr combined in order (`exec 2>&1` before the command); both pipes read at once so neither fills
//!   and blocks; at most [`MAX_CAPTURE`] = 2M bytes kept per stream (its first and last
//!   half); the model sees 30k (10k head + 20k tail,
//!   [`crate::output`]) and how it ended (`[exit code N]`, `[timed out after Ns]`, `[stopped by the user]`). A cut
//!   output is saved whole to the session's tool-output folder and the marker names it (#61).
//! - If bwrap itself fails to start the sandbox, its stderr is shown as `[sandbox failed to start: …]` instead of
//!   empty output.
//! - Timeout default 120 s, max 600 s ([`MAX_TIMEOUT_S`]); a timeout given in milliseconds is repaired (issue #10).
//! - Sandboxed: the sandbox's backend (`SandboxBackend`; bwrap on Linux), killed through it (`kill`: SIGKILL to bwrap,
//!   which takes its PID namespace down with it), spawned with the environment it gives. Not sandboxed: in a process
//!   group of its own (Marv: `setsid`; here `process_group(0)`, same effect), so a timeout or ctrl+c kills everything
//!   it started; still a minimal environment (no API keys).
//! - marv-rs: not sandboxed, the call ends soon after the shell exits ([`DETACH_GRACE`]), not when the output pipes
//!   close, and nothing is killed then. Marv waited for the pipes, so `cd dir && server > log 2>&1 &` (the whole `&&`
//!   list backgrounded in a subshell that keeps the pipes) held the call to its timeout, whose group kill then took
//!   the server down. What a background job prints after that isn't shown, and the result says so
//!   ([`HELD_OPEN_NOTE`]); the pipes are still read, so it isn't killed by SIGPIPE.
//! - Confined (yolo): `.git` read-only or an empty placeholder (`git_guard`; the placeholder's mount point is
//!   `rmdir`ed afterwards, by the backend's `after`). A confined command that fails on the read-only `.git` gets
//!   `GIT_HINT`. An approved command in a worktree gets the checked worktree folders writable, except folders the
//!   caller made read-only.
//! - marv-rs: a confined `git_write` command (bubblewrap, a plain `.git`, not a setup change: `git_write_unasked`)
//!   gets `.git` writable with what git runs programs from read-only on top (`git_guard::git_write_guard`), so
//!   commits, branches and merges don't ask. One that fails on those parts gets `GIT_SETUP_HINT`.
//! - Notes after the output: the stand-in home (`touches_hidden_home`), the missing network (not for 126/127; a
//!   timeout counts) and, for `gh`, the GitHub MCP server instead (#23, #27).
//! - Scope `bash:[net:][git:]<command>` ("this exact command"); `auto_safe` only sandboxed, without network or
//!   `git_write` (but see `git_write_unasked` below). The description tells the model not to write files with heredocs: a model put the terminator on the
//!   same line as `&& …`, read bash's warning as truncation, and retried for 10 steps.
//! - marv-rs: protected files (docs/SECURITY.md). Existing ones are mounted read-only by the sandbox at any level; a
//!   command that runs without asking also sees nested `.git` folders read-only. bwrap can only mount what exists, so
//!   a sandboxed command's *new* protected files (a `.envrc`, a nested `AGENTS.md`) are found by a scan after it
//!   (`protected_snapshot` before, `scan_created` after the placeholders are gone), removed and reported in a
//!   `Marv:` note. A new `.git` is kept when the user approved a `git_write` command (`git init`, a submodule).
//! - marv-rs: `uses_network` calls ask after taint even in yolo; the approval for a network command will list the
//!   scripts written this session that the command runs (docs/SECURITY.md).
//! - marv-rs #81: a pipe can't hide a failure ([`PIPE_CHECK`]), and a sandboxed retry of a command whose failure
//!   looked like the missing network runs with `network: true`, asked like any network command (`repair`).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};

use marv_sandbox::git_guard::{
    GitGuard, GitWrite, GitWriteBlocked, git_guard, git_write_guard, git_write_supported, worktree_git,
};
use marv_sandbox::notes::{
    BACKGROUND_NOTE, BACKGROUND_NOTE_PROCESS, ESCALATED_NOTE, GH_NOTE, GH_TOOL_NOTE, GIT_HINT, GIT_SETUP_HINT, HIDDEN_NEXT_STEP,
    HOME_NOTE, HOME_PROJECT_NOTE, NETWORK_NOTE, backgrounds_process, hidden_network_failure, looks_like_network_failure,
    needs_home_project_note, runs_gh, touches_hidden_home,
};
use marv_sandbox::paths::is_inside;
use marv_sandbox::protected::{ProtectedRule, created_note, nested_git_dirs, protected_snapshot, revert_created, scan_created};

use crate::github::redact::{redact, redacted_note};
use crate::output::{cut_for_call, cut_for_model, plain_terminal};
use crate::repair::repair_timeout_field;
use crate::schema_repair::Alias;
use crate::types::{Door, Preview, Repaired, Scope, Tool, ToolContext, ToolError, ToolOutput};

pub const DEFAULT_TIMEOUT_S: u64 = 120;
pub const MAX_TIMEOUT_S: u64 = 600;
/// Under a time limit (`ToolContext::deadline`), the time a command leaves the run, at least, for the model to read
/// its output and finish: its timeout is cut to what's left minus this. (The "time left" footer each result used to end
/// with here is now the agent loop's, on every tool's result: `marv_agent::agent::time_left_note`.)
pub const DEADLINE_MARGIN_S: u64 = 30;

/// A command's timeout under the run's time limit: the time left, minus [`DEADLINE_MARGIN_S`], when that's shorter
/// (at least 1 s). On Terminal-Bench a model ran `timeout 580 …` in a 750 s task and the task ended mid-command.
pub fn timeout_within_deadline(timeout: u64, deadline: Option<std::time::Instant>) -> u64 {
    match deadline {
        Some(at) => timeout
            .min(at.saturating_duration_since(std::time::Instant::now()).as_secs().saturating_sub(DEADLINE_MARGIN_S).max(1)),
        None => timeout,
    }
}

/// Kept in memory per stream; of anything longer, the first and the last half (a build's or a test run's verdict is at
/// its end), with a line between them saying how much is missing.
pub const MAX_CAPTURE: usize = 2_000_000;

/// One stream's output within [`MAX_CAPTURE`].
#[derive(Default)]
struct Kept {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    dropped: usize,
}

impl Kept {
    fn push(&mut self, chunk: &[u8]) {
        const HALF: usize = MAX_CAPTURE / 2;
        let (head, rest) = chunk.split_at(chunk.len().min(HALF.saturating_sub(self.head.len())));
        self.head.extend_from_slice(head);
        self.tail.extend(rest);
        let over = self.tail.len().saturating_sub(HALF);
        self.tail.drain(..over);
        self.dropped += over;
    }

    fn text(mut self) -> String {
        if self.dropped > 0 {
            self.head.extend_from_slice(format!("\n[… {} bytes of output not kept …]\n", self.dropped).as_bytes());
        }
        self.head.extend(self.tail);
        String::from_utf8_lossy(&self.head).into_owned()
    }
}

/// How a command ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandResult {
    pub output: String,
    /// None when the command was killed.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub aborted: bool,
    pub timeout: Option<Duration>,
    /// Outside the sandbox: the shell exited while something it started in the background still held its output
    /// (`cd dir && server > log 2>&1 &` backgrounds a subshell that keeps the pipe); the call returned without waiting
    /// for it, and what it prints from then on isn't shown.
    pub held_open: bool,
    /// After a timeout: the command lines still running when it came ([`marv_sandbox::still_running`]), named in the
    /// result with [`STILL_RUNNING_NOTE`].
    pub running: Vec<String>,
}

/// One command to run.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub command: String,
    pub root: PathBuf,
    pub sandbox: bool,
    pub network: bool,
    pub timeout: Duration,
    pub read_only: Vec<PathBuf>,
    pub writable: Vec<PathBuf>,
    /// Read-only inside a writable folder, mounted on top of it (`marv_sandbox::Plan::read_only_on_top`).
    pub read_only_on_top: Vec<PathBuf>,
    pub placeholders: Vec<PathBuf>,
    pub project_read_only: bool,
    /// Not sandboxed: this environment instead of the minimal one (the host door's, `host_env`).
    pub env: Option<std::collections::BTreeMap<String, String>>,
    /// Sandboxed, without network: the background processes' forwarded ports (Marv #51), each reached through its
    /// socket folder, mounted read-only at `/run/marv/<id>`; a relay listens on the sandbox's 127.0.0.1:<port> for each.
    pub forwards: Vec<crate::types::ProcessForward>,
    /// [`PIPE_CHECK`] (#81): on for the bash tool's commands only. Off for diagnostics and the user's checks, whose
    /// `grep -r TODO src | wc -l` or `diff a b | head` must keep the exit code bash gives them.
    pub pipe_check: bool,
    /// The person's secrets the command names (#328, `crate::secrets::env_for`): set in its own environment only,
    /// sandboxed or not, never in an argv.
    pub private_env: marv_sandbox::PrivateEnv,
}

/// The relay in front of a sandboxed command without network while processes run (Marv #51): their socket folders
/// and Marv's binary mounted, and the command run by `marv __relay`. With network the sandbox shares the host's
/// 127.0.0.1, where the ports are forwarded already. None: the command runs as it is. The relay's paths are where
/// `backend` shows each bind (`guest_path`), never assumed.
fn relay_for(
    forwards: &[crate::types::ProcessForward],
    script: &str,
    backend: &dyn marv_sandbox::SandboxBackend,
) -> Option<(Vec<marv_sandbox::Bind>, Vec<std::ffi::OsString>)> {
    use crate::relay::{RelayForward, RelaySpec, SOCKET_DIR, SOCKET_NAME};
    if forwards.is_empty() {
        return None;
    }
    let exe = crate::relay::exe_bind()?;
    let exe_inside = backend.guest_path(&exe);
    let mut binds = vec![exe];
    let mut connect = Vec::new();
    for forward in forwards {
        let bind = marv_sandbox::Bind {
            source: forward.dir.clone(),
            dest: format!("{SOCKET_DIR}/{}", forward.id).into(),
            writable: false,
        };
        let socket = backend.guest_path(&bind).join(SOCKET_NAME).to_string_lossy().into_owned();
        connect.push(RelayForward { port: forward.port, socket });
        if !binds.iter().any(|b| b.dest == bind.dest) {
            binds.push(bind);
        }
    }
    let spec = RelaySpec { listen: None, connect, argv: vec!["bash".into(), "-c".into(), script.into()] };
    Some((binds, crate::relay::sandbox_argv_at(&exe_inside, &spec)))
}

/// Issue #81: a pipe's exit code is its last stage's, so `git clone … | tail -2` failing without network read as
/// exit 0, three times. Not `set -o pipefail`: under it an early stage killed by SIGPIPE when a later one stops
/// reading (`yes | head`, `git log | head -5`) fails the pipe with 141, and in the middle of a command that changes
/// what runs (`git log | head && git status` would skip `git status`). Instead an EXIT trap looks at the stages of
/// the command's *last* pipe after it ran, so nothing about how the command runs changes: when the command ended
/// with status 0 but an earlier stage of that pipe exited with something other than 0 or 141 (SIGPIPE: a reader that
/// stopped early, how `| head` works), it says so in a `Marv:` line and exits with that stage's code. The command's
/// own word wins: an explicit `exit` (its status is what the command said), its own `set -o pipefail`, its own EXIT
/// trap (which replaces this one), and any `||` in it (`a | b || true`: `true` never runs when `b` succeeds, yet the
/// command said a failure is fine; a guess from the text, so a quoted `||` turns the check off too, never on).
/// `set -x` doesn't trace the check. Exit 1 is still reported (`pytest | tail`, `npm test | tail`), but the line says
/// that grep, rg and diff use it for "no match" or "the files differ". Only for the bash tool (`RunOptions::pipe_check`).
const PIPE_CHECK: &str = r#"trap '{ __marv_st=$? __marv_ps=("${PIPESTATUS[@]}") __marv_cmd=$BASH_COMMAND; set +x; } 2>/dev/null
if [ "$__marv_st" = 0 ] && [ "${__marv_cmd%% *}" != exit ]; then
  __marv_i=$(( ${#__marv_ps[@]} - 2 ))
  while [ "$__marv_i" -ge 0 ]; do
    __marv_c=${__marv_ps[$__marv_i]}
    if [ "$__marv_c" != 0 ] && [ "$__marv_c" != 141 ]; then
      __marv_why=
      [ "$__marv_c" = 1 ] && __marv_why=" (grep, rg and diff exit 1 when nothing matched or the files differ; that may be all it means)"
      printf "\nMarv: stage %s of the last pipe in the command exited with code %s%s (its stages: %s). A pipe only reports its last stage, which hid that, so it is reported as the exit code of the command.\n" "$(( __marv_i + 1 ))" "$__marv_c" "$__marv_why" "${__marv_ps[*]}"
      exit "$__marv_c"
    fi
    __marv_i=$(( __marv_i - 1 ))
  done
fi' EXIT"#;

/// Runs a shell command in the project folder with stdout and stderr combined (also used by diagnostics and checks).
/// Sandboxed: inside the sandbox's backend (`marv_sandbox::Sandbox::prepare`), which also removes what it left behind
/// (bwrap's placeholder mount points) once the command has ended. Not sandboxed: still with a minimal environment, so
/// API keys don't leak into commands. `sandbox` gives the home folder, `PATH` and `LANG` (tests pass a fake home).
pub async fn run_command(
    options: RunOptions,
    sandbox: &marv_sandbox::Sandbox,
    cancel: &tokio_util::sync::CancellationToken,
) -> CommandResult {
    let RunOptions {
        command,
        root,
        sandbox: sandboxed,
        network,
        timeout,
        read_only,
        writable,
        read_only_on_top,
        placeholders,
        project_read_only,
        env,
        forwards,
        pipe_check,
        private_env,
    } = options;
    let started = |output: String| CommandResult { output, exit_code: None, timeout: Some(timeout), ..Default::default() };
    // The host's permit (Flologix/marv-os#6), held until the command ends: a busy machine makes it wait here, before
    // its timeout starts. A stop while it waits ends it unstarted.
    let _permit = tokio::select! {
        biased;
        () = cancel.cancelled() => return CommandResult { aborted: true, ..started(String::new()) },
        permit = sandbox.permits.acquire(marv_core::permits::Need::Command) => permit,
    };
    // stderr into stdout, so the output stays in order; then the check that a pipe didn't hide a failure (#81).
    // A command with `||` handles failures itself (`… | tail -2 || true`): left as it is.
    let check = if pipe_check && !command.contains("||") { PIPE_CHECK } else { "" };
    let script = format!("exec 2>&1\n{check}\n{command}");
    let backend = sandbox.backend();
    // Declared before the child, so on an early return the child is dropped (killed) first, then this cleans up.
    let mut prepared: Option<marv_sandbox::Prepared> = None;
    let mut cmd = if sandboxed {
        let relay = if network { None } else { relay_for(&forwards, &script, backend) };
        let mut mounts = marv_sandbox::CommandMounts {
            network,
            read_only,
            writable,
            read_only_on_top,
            placeholders,
            project_read_only,
            binds: vec![],
            private_env: private_env.clone(),
        };
        let inner = match relay {
            Some((binds, inner)) => {
                mounts.binds = binds;
                inner
            }
            None => vec!["bash".into(), "-c".into(), script.into()],
        };
        let command = match sandbox.prepare(&root, &mounts, &inner) {
            Ok(command) => command,
            // A mount that can't be made safely: the command never starts, and the model is told why.
            Err(e) => return started(format!("[sandbox failed to start: {e}]\n")),
        };
        // Only the backend's environment, never Marv's.
        let cmd = tokio::process::Command::from(command.to_command(&root));
        prepared = Some(command);
        cmd
    } else {
        let mut cmd = tokio::process::Command::new("bash");
        cmd.arg("-c").arg(&script).env_clear();
        match env {
            Some(env) => cmd.envs(env),
            None => cmd.env("PATH", &sandbox.path).env("HOME", &sandbox.home).env("LANG", &sandbox.lang).env("TERM", "dumb"),
        };
        cmd.envs(private_env.0.iter().map(|(k, v)| (k, v)));
        // Its own process group, so killing it also kills everything it started.
        cmd.process_group(0);
        cmd
    };
    // bwrap reads the person's secrets from its stdin (`--args 0`, #328), written right after the spawn.
    let private_input = prepared.as_ref().and_then(|p| p.stdin.clone());
    cmd.current_dir(&root)
        .stdin(if private_input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        // The command's own stderr goes to stdout (`exec 2>&1`), so only what comes before it lands here: bwrap's
        // own errors, e.g. when it can't set the sandbox up.
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return started(format!("[couldn't start the command: {e}]\n")),
    };
    if let (Some(input), Some(mut stdin)) = (private_input, child.stdin.take()) {
        use tokio::io::AsyncWriteExt;
        // Small (a few keys), and bwrap reads it all before anything else: then closed, so it reads to the end.
        let _ = stdin.write_all(&input.0).await;
        drop(stdin);
    }
    let pid = child.id();
    // While true the child is ours and unreaped, so its group's id can't be another's: the sweep (below) stops when it
    // turns false. Declared after the child, so it's cleared before the child is dropped (and reaped by Tokio).
    let held = Held(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)));
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return started("[couldn't start the command: no output pipes]\n".into());
    };
    // If this future is dropped while the command runs (a turn given up), the backend kills the whole sandbox, not
    // only the sandbox program's pid as `kill_on_drop` does (Seatbelt: the guard's group). Declared after the child, so
    // it's dropped first, while the child isn't reaped yet and its pid can't be another process's.
    let mut group = KillGroupOnDrop { backend, pid: if sandboxed { pid } else { None } };
    // The sandbox program's exit, seen without reaping it: then the backend ends what the command left running in
    // the background (`sleep 600 &`; bwrap's PID namespace did that, Seatbelt has none) before the pipes are drained,
    // which such leftovers would hold open, and while the group's id can't be reused.
    // Outside the sandbox too: there, nothing is killed at the exit, but the call ends with it. The pipes alone can't
    // say when: `cd dir && server > log 2>&1 &` backgrounds a subshell for the whole `&&` list, and that subshell keeps
    // the pipes (only `server`'s own output is redirected), so waiting for them held the call to its timeout, whose
    // group kill then took the server down (Terminal-Bench 2026-11-06: 20 of 110 background launches).
    let mut exit = ExitWatch::spawn(pid);

    // The sweep, once started (see `start_sweep`).
    type Sweep = (Option<tokio::sync::oneshot::Receiver<()>>, bool);
    let swept: std::sync::Mutex<Option<Sweep>> = std::sync::Mutex::new(None);
    // Set by a kill sent before the program's exit was seen (a timeout, a stop, a resend).
    let killed = std::sync::atomic::AtomicBool::new(false);
    // What still ran at the first kill, looked at just before it.
    let running: std::sync::Mutex<Option<Vec<String>>> = std::sync::Mutex::new(None);
    let kill = |child: &mut tokio::process::Child| {
        if !swept.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            killed.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if let Some(pid) = pid {
            running.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(|| marv_sandbox::still_running(pid));
        }
        match pid {
            Some(pid) if !sandboxed => marv_sandbox::kill_group(pid),
            // The backend takes the whole sandbox down (bwrap: its PID namespace; Seatbelt: the guard's group). Only
            // while the child is still ours: once it has been waited for, its pid may be another process's.
            _ => {
                if let Some(pid) = child.id() {
                    backend.kill(pid);
                }
            }
        }
    };
    // Once the program has exited, not reaped yet (its pid and group id are still its own), the backend ends everything
    // it left, on a thread (Seatbelt: kills the guard's group again and again, #247: for seconds after a kill,
    // for a process that was being created as the kill landed). Started once, the first time the exit is seen; holds
    // the sweep and whether it lingers (then the call doesn't wait for it, see below).
    let start_sweep = || {
        let mut sweep = swept.lock().unwrap_or_else(|e| e.into_inner());
        if sweep.is_some() {
            return;
        }
        let killed = killed.load(std::sync::atomic::Ordering::SeqCst);
        *sweep = Some(match pid {
            // A thread of its own, not Tokio's blocking pool: a runtime shutting down (Marv exiting) waits for the
            // pool, and a sweep after a kill takes seconds.
            Some(pid) if sandboxed => {
                let (done, sweeping) = tokio::sync::oneshot::channel();
                let flag = held.0.clone();
                let spawned = std::thread::Builder::new().name("marv-sweep".into()).spawn(move || {
                    backend.sweep(pid, killed, &flag);
                    let _ = done.send(());
                });
                if spawned.is_ok() {
                    (Some(sweeping), killed && backend.lingers())
                } else {
                    // No thread to be had: swept here, holding this task up, rather than not at all.
                    backend.sweep(pid, killed, &held.0);
                    (None, false)
                }
            }
            // Outside the sandbox, only after a kill (a timeout, a stop): a command that exited on its own leaves what it
            // started in the background running (`nohup server > log 2>&1 &`), as the prompt promises.
            Some(pid) => {
                if killed {
                    marv_sandbox::kill_group(pid);
                }
                (None, false)
            }
            None => (None, false),
        });
    };
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    // Watched even after a timeout or a stop has killed the command: a process it was forking as that kill landed can
    // miss it (macOS), and holds the pipes, so waiting for them to close (up to KILL_GRACE) would leave it running.
    let ended = async {
        if !exit.exited().await {
            std::future::pending::<()>().await;
        }
        start_sweep();
    };
    let Captured { output, errors, mut timed_out, mut aborted, held_open } =
        capture_until(stdout, stderr, deadline.as_mut(), cancel, ended, !sandboxed, || kill(&mut child)).await;
    // Set when the loop below ends on the program's exit, seen and not reaped: it's reaped after the sweep.
    let mut reap_after_sweep = false;
    // The pipes can close long before the command ends (`exec >/dev/null 2>&1; sleep 60`): the timeout and the stop
    // stay armed until it has exited, or such a command would hold the turn (or a hook) past its timeout.
    let status = loop {
        if timed_out || aborted {
            // Killed already; the kill is sent again every KILL_GRACE until it has exited, so a kill that came too
            // early to reach everything (a sandbox still starting) can't leave the call waiting on a stopped command.
            // Its exit is seen before it's reaped, and the kill sent once more then: a process it was forking as the
            // first kill landed can miss that kill (macOS delivers a group kill to the members it finds, and a child
            // still being created isn't one yet), and while the killed program is a zombie its group's id can't be
            // another's.
            if !exit.watching() {
                exit = ExitWatch::spawn(child.id());
            }
            let status = loop {
                tokio::select! {
                    seen = exit.exited(), if exit.watching() => {
                        if seen {
                            start_sweep();
                            reap_after_sweep = true;
                            break None;
                        }
                        exit = ExitWatch::none();
                    }
                    status = child.wait(), if !exit.watching() => break status.ok(),
                    () = tokio::time::sleep(KILL_GRACE) => kill(&mut child),
                }
            };
            break status;
        }
        tokio::select! {
            seen = exit.exited(), if exit.watching() => {
                if seen {
                    // Exited, not reaped yet: what it left in its group goes first, then it's reaped.
                    start_sweep();
                    reap_after_sweep = true;
                    break None;
                }
                // Its exit can't be seen here: wait for it as usual.
                exit = ExitWatch::none();
                continue;
            }
            status = child.wait(), if !exit.watching() => break status.ok(),
            () = &mut deadline => timed_out = true,
            () = cancel.cancelled() => aborted = true,
        }
        kill(&mut child);
    };
    // Exited and seen: reaped once the sweep is done. A sweep that lingers (Seatbelt, after a kill) isn't
    // waited for: a killed command has no exit code to report, so the program is reaped and its sandbox cleaned up in
    // the background, still unreaped while the sweep runs, so the group's id can't be another's.
    let sweep = swept.into_inner().unwrap_or_else(|e| e.into_inner());
    let status = match (reap_after_sweep, sweep) {
        (false, _) => status,
        (true, Some((Some(sweeping), true))) => {
            group.pid = None;
            // Dropped with the runtime (Marv exiting) before the sweep is done: `held` is cleared, then the child goes
            // (Tokio reaps it), then the command's clean-up runs (`Prepared`'s drop).
            let mut reap = Reap { held, child, prepared: prepared.take() };
            tokio::spawn(async move {
                let _ = sweeping.await;
                reap.held.release();
                let _ = reap.child.wait().await;
                if let Some(command) = &mut reap.prepared {
                    command.finish();
                }
            });
            None
        }
        (true, sweep) => {
            if let Some((Some(sweeping), _)) = sweep {
                let _ = sweeping.await;
            }
            held.release();
            child.wait().await.ok()
        }
    };
    group.pid = None;
    // Before the caller's scan for created protected files: a placeholder's mount point left behind would read as one.
    if let Some(command) = &mut prepared {
        command.finish();
    }
    let exit_code = if timed_out || aborted { None } else { status.and_then(|s| s.code()) };
    let mut output = output;
    // Without this, a sandbox that never started looks like a command that silently failed.
    if sandboxed && exit_code.is_some_and(|c| c != 0) && output.trim().is_empty() && !errors.trim().is_empty() {
        output = format!("[sandbox failed to start: {}]\n", errors.trim());
    }
    let running = running.into_inner().unwrap_or_else(|e| e.into_inner()).filter(|_| timed_out).unwrap_or_default();
    CommandResult { output, exit_code, timed_out, aborted, timeout: Some(timeout), held_open, running }
}

/// How long the output pipes are still read after a timeout or a stop killed the command: a process that left its
/// group (`setsid`) can hold them open, and isn't waited for.
pub const KILL_GRACE: Duration = Duration::from_secs(2);

/// Outside the sandbox, how long the output pipes are still read after the shell exited while something it left
/// running holds them: the call then returns (see [`capture_until`]'s `detach`).
pub const DETACH_GRACE: Duration = Duration::from_millis(500);

/// Both pipes' text, and whether `deadline` or `cancel` ended the command.
pub(crate) struct Captured {
    pub output: String,
    pub errors: String,
    pub timed_out: bool,
    pub aborted: bool,
    /// See [`CommandResult::held_open`].
    pub held_open: bool,
}

/// Reads both pipes at once (so neither fills up and blocks the other) until they close. At `deadline` or `cancel`,
/// calls `kill` once, then reads for at most [`KILL_GRACE`] more and returns what it has. When `ended` (the command
/// exited, but something it started may still hold the pipes) it calls `kill` too, for those leftovers, and reads for
/// at most [`KILL_GRACE`] more; neither the deadline nor a stop counts after that. `ended` is watched after a deadline
/// or a stop too (#247): a process that missed their kill is ended as soon as the command has exited, not after the
/// grace.
///
/// `detach` (a command outside the sandbox): `ended` kills nothing. What the command left running is its own (a
/// server it started with `nohup … &`); the pipes are read for [`DETACH_GRACE`] more, then the call returns with what
/// it has and `held_open` set, and the pipes go on being read (and dropped) until whatever holds them exits, so a
/// background job that still prints isn't killed by SIGPIPE.
pub(crate) async fn capture_until(
    stdout: impl AsyncRead + Unpin + Send + 'static,
    stderr: impl AsyncRead + Unpin + Send + 'static,
    mut deadline: std::pin::Pin<&mut tokio::time::Sleep>,
    cancel: &tokio_util::sync::CancellationToken,
    ended: impl std::future::Future<Output = ()>,
    detach: bool,
    mut kill: impl FnMut(),
) -> Captured {
    let (mut out, mut err) = (Kept::default(), Kept::default());
    let (mut timed_out, mut aborted, mut done) = (false, false, false);
    // Each pipe read by a task of its own, so the reads can outlive this call (`detach`); stopped when they can't.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(bool, Vec<u8>)>(16);
    let readers = [tokio::spawn(read_pipe(stdout, false, tx.clone())), tokio::spawn(read_pipe(stderr, true, tx))];
    let mut closed = false;
    {
        let io = async {
            while let Some((is_err, chunk)) = rx.recv().await {
                if is_err { &mut err } else { &mut out }.push(&chunk);
            }
        };
        tokio::pin!(io);
        tokio::pin!(ended);
        let grace = tokio::time::sleep(Duration::MAX);
        tokio::pin!(grace);
        loop {
            let ending = !timed_out && !aborted && !done;
            tokio::select! {
                () = &mut io => {
                    closed = true;
                    break;
                }
                () = &mut deadline, if ending => timed_out = true,
                () = cancel.cancelled(), if ending => aborted = true,
                () = &mut ended, if !done => {
                    done = true;
                    if detach && ending {
                        grace.as_mut().reset(tokio::time::Instant::now() + DETACH_GRACE);
                        continue;
                    }
                }
                () = &mut grace => break,
            }
            kill();
            grace.as_mut().reset(tokio::time::Instant::now() + KILL_GRACE);
        }
    }
    let held_open = !closed && detach && done && !timed_out && !aborted;
    if !held_open {
        // Killed (or nothing left to read): the pipes are let go, as before.
        for reader in &readers {
            reader.abort();
        }
    }
    Captured { output: out.text(), errors: err.text(), timed_out, aborted, held_open }
}

/// Reads `stream` to its end, sending each chunk on; once nobody takes them (the call returned, `detach`), what's
/// read is dropped. Ends at the end of the stream.
async fn read_pipe(mut stream: impl AsyncRead + Unpin, is_err: bool, chunks: tokio::sync::mpsc::Sender<(bool, Vec<u8>)>) {
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if !chunks.is_closed() {
                    let _ = chunks.send((is_err, chunk[..n].to_vec())).await;
                }
            }
        }
    }
}

/// Whether a command's program (the sandbox program, or the shell outside the sandbox) has exited, seen without reaping it ([`marv_sandbox::wait_exited`], on a
/// blocking thread). Where that can't be seen ([`ExitWatch::none`], or a platform without it), [`ExitWatch::exited`]
/// says false at once, and the caller waits for the child as usual.
struct ExitWatch(Option<tokio::sync::watch::Receiver<Option<bool>>>);

impl ExitWatch {
    fn spawn(pid: Option<u32>) -> Self {
        let Some(pid) = pid else { return Self::none() };
        let (tx, rx) = tokio::sync::watch::channel(None);
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(Some(marv_sandbox::wait_exited(pid)));
        });
        Self(Some(rx))
    }

    fn none() -> Self {
        Self(None)
    }

    /// Whether the exit is being watched (else [`ExitWatch::exited`] says false at once).
    fn watching(&self) -> bool {
        self.0.is_some()
    }

    /// True once the program has exited (and isn't reaped yet); false when that can't be seen.
    async fn exited(&self) -> bool {
        let Some(rx) = &self.0 else { return false };
        let mut rx = rx.clone();
        rx.wait_for(Option::is_some).await.ok().and_then(|v| *v).unwrap_or(false)
    }
}

/// The sweep's `held` flag (see `run_command`): cleared by [`Held::release`] before the child is reaped, and on drop.
struct Held(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Held {
    fn release(&self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.release();
    }
}

/// A killed command left to its sweep: reaped and cleaned up when the sweep is done. Dropped in field order.
struct Reap {
    held: Held,
    child: tokio::process::Child,
    prepared: Option<marv_sandbox::Prepared>,
}

/// Kills the backend's whole sandbox on drop while `pid` is set (see `run_command`).
struct KillGroupOnDrop {
    backend: &'static dyn marv_sandbox::SandboxBackend,
    pid: Option<u32>,
}

impl Drop for KillGroupOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            self.backend.kill(pid);
        }
    }
}

/// The real path, or the path itself when it doesn't resolve.
fn real_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Outside the sandbox, after a command whose shell exited while something it started in the background still held its
/// output ([`CommandResult::held_open`]).
pub const HELD_OPEN_NOTE: &str = "Marv: the command ended while something it started in the background still held its output; that keeps running, but what it prints from now on isn't shown. To read a background job's output later, redirect it to a file (`( cd dir && cmd ) > log 2>&1 &`) and read the file.";

/// A command that ran unasked in a woken turn failed on the read-only project.
const WOKEN_READ_ONLY_NOTE: &str = "Marv: this turn was started by another agent's message, so a command that runs without asking sees the project read-only (it can still build into /tmp). To change project files use edit_file or write_file, or set git_write: true on a command that has to write (the user is asked first).";

/// A confined command that failed on the read-only `.git`.
/// bwrap's read-only mount says "Read-only file system"; git's rename of `config.lock` onto the mounted `config`
/// says "Device or resource busy".
static GIT_READ_ONLY: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\.git\b.*(Read-only file system|Device or resource busy)").unwrap());

/// What git_write commands that change the repository's setup rather than its history look like: they write `.git`'s
/// config, hooks, modules or worktrees, which stay read-only for one that runs without asking, or make a repository
/// (`git init`, whose new `.git` would be removed afterwards). Asked as before, so they work. Only a guess at what the
/// command needs, never the rule: the read-only mounts are.
///
/// The word counts only as git's subcommand, with git's own options before it (`git -C sub config`): anywhere after
/// `git`, it made `git commit -am "Fix config parsing"` and `git add src/config.rs` ask in yolo, and `marv -p` refuse
/// them.
static GIT_SETUP: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r#"\bgit(\s+(-[cC]|--(git-dir|work-tree|namespace|config-env))\s+("[^"]*"|'[^']*'|\$\([^()]*\)|\\.|[^\s"'|;&])+"#,
        r#"|\s+--?[A-Za-z-]+(=("[^"]*"|'[^']*'|\$\([^()]*\)|\\.|[^\s"'|;&])*)?)*"#,
        r"\s+(config|remote|submodule|worktree|sparse-checkout|init|clone|maintenance|lfs\s+install|flow\s+init)\b",
        r"|\bgit\b[^|;&\n]*\bbranch\b[^|;&\n]*(\s-u\b|--set-upstream|--unset-upstream|--track)",
        r"|\b(husky|lefthook|overcommit|pre-commit\s+install)\b|core\.hooksPath|\.git/(config|hooks|info|modules|worktrees|commondir)",
    ))
    .unwrap()
});

/// `git config` that only reads: a key alone, `get`, `--get…`, `--list`. A commit that took its author from there
/// (`git -c user.name="$(git config user.name || echo …)" commit`, seen in Nebula) asked every time.
static GIT_CONFIG_READ: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"\bgit\s+config\s+((--(get|get-all|get-regexp|show-origin|show-scope|global|local|system)|get)\s+)*",
        r"([A-Za-z0-9_-]+(\.[A-Za-z0-9_-]+)+|--list|-l|list)[ \t]*(2>\s*/dev/null[ \t]*)?(?<end>\|\||&&|[|;)`\n]|$)",
    ))
    .unwrap()
});

/// Whether a command changes the repository's setup ([`GIT_SETUP`]), its reads of git's config left out.
fn changes_git_setup(command: &str) -> bool {
    // A command written over two lines is one.
    let command = command.replace("\\\n", " ");
    GIT_SETUP.is_match(&GIT_CONFIG_READ.replace_all(&command, " $end"))
}

/// Whether a `git_write` command can run without asking (yolo, `approveSandboxed`): bubblewrap (Seatbelt keeps asking),
/// not in the home folder (shown read-only), a plain `.git` folder ([`git_write_supported`]), and not a command that
/// changes the repository's setup ([`GIT_SETUP`]).
fn git_write_unasked(input: &BashInput, ctx: &ToolContext) -> bool {
    cfg!(target_os = "linux")
        && !marv_sandbox::home_project(&ctx.root, &ctx.sandbox.home)
        && !changes_git_setup(&input.command)
        && git_write_supported(&ctx.root)
}

/// [`git_write_guard`], waiting while another command holds the repository; None if it can't be made (the command
/// then sees .git read-only, as any confined one) or the call was stopped.
async fn wait_for_git_write(root: &Path, cancel: &tokio_util::sync::CancellationToken) -> Option<GitWrite> {
    loop {
        match git_write_guard(root) {
            Ok(guard) => return Some(guard),
            Err(GitWriteBlocked::Unsupported) => return None,
            Err(GitWriteBlocked::Busy) => {
                tokio::select! {
                    _ = cancel.cancelled() => return None,
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            }
        }
    }
}

/// After a timeout's list of what still ran: the usual cause, a program done with its work that never exits. Seen in
/// a Nebula simulation (2026-11-08): a script printed "screenshot saved" and then held the command for its whole
/// 120 s, its socket and server still open, and the model blamed Chromium.
pub const STILL_RUNNING_NOTE: &str = "A program that has finished its work but keeps a server, socket or timer open never exits: close them or end it yourself (process.exit() in a Node script), so the command ends when the work does.";
/// A still running program's command line, as the result shows it.
const MAX_RUNNING_CHARS: usize = 100;

/// Takes the secrets out of the still running programs' command lines (a shell expands `$MARV_SECRET_X` into them),
/// before [`format_output_with`] makes each one line and cuts it: half a secret, or one with its spaces changed, isn't
/// recognised any more.
fn redact_running(result: &mut CommandResult, ctx: &ToolContext) {
    for line in &mut result.running {
        ctx.secrets.redact_in(line);
        ctx.user_secrets.redact_in(line);
        *line = redact(line).text;
    }
}

/// The command's result as the model sees it: output (start and end if long), then how it ended.
pub fn format_output(result: &CommandResult) -> String {
    format_output_with(result, cut_for_model)
}

/// [`format_output`] with the cut given: a call's is [`cut_for_call`], which saves a cut output whole (#61).
pub fn format_output_with(result: &CommandResult, cut: impl FnOnce(&str) -> String) -> String {
    let trimmed = result.output.trim_end();
    let text = if result.output.trim().is_empty() { "(no output)".to_string() } else { cut(trimmed) };
    let ending = if result.timed_out {
        // Math.round(ms / 1000), as Marv.
        let ending = format!("[timed out after {}s]", result.timeout.map_or(0, |t| (t.as_millis() + 500) / 1000));
        if result.running.is_empty() {
            ending
        } else {
            let shown = |line: &String| {
                // One line, whatever the arguments hold: a `python -c` script's would read as the tool's own output.
                let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
                match line.char_indices().nth(MAX_RUNNING_CHARS) {
                    Some((cut, _)) => format!("- {}…", &line[..cut]),
                    None => format!("- {line}"),
                }
            };
            let list = result.running.iter().map(shown).collect::<Vec<_>>().join("\n");
            format!("Marv: still running when the time ran out (now stopped):\n{list}\n{STILL_RUNNING_NOTE}\n\n{ending}")
        }
    } else if result.aborted {
        "[stopped by the user]".to_string()
    } else {
        format!("[exit code {}]", result.exit_code.map_or("null".to_string(), |c| c.to_string()))
    };
    format!("{text}\n\n{ending}")
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BashInput {
    pub command: String,
    pub timeout: Option<u64>,
    pub network: Option<bool>,
    pub git_write: Option<bool>,
    /// `false`: the host door (#52), one command on the user's machine. In the spec for every session (one bash spec:
    /// the prompt cache); refused in preview where the door is closed.
    pub sandbox: Option<bool>,
}

/// Said when a call asks for the host where no one approves each command (marv -p, the SDK without hostCommands,
/// subagents).
pub const NO_HOST_DOOR: &str = "Commands outside the sandbox can only run in Marv's terminal, with the user approving each one.";
/// Added to the network note where the host door is open: the last resort, which asks. The hidden-home notes end with
/// `HIDDEN_NEXT_STEP` instead (#268): for a hidden path, the sandbox can't work at all, so it's the next step.
const HOST_LAST_RESORT: &str =
    "If this can't work in the sandbox at all, bash with sandbox: false asks the user to run it on their machine.";

/// Whether a call goes through the host door: it says sandbox: false where the sandbox is on and works. With the
/// sandbox already off (/sandbox off, or no bubblewrap) the flag changes nothing: the call is an ordinary one.
fn through_host(input: &BashInput, ctx: &ToolContext) -> bool {
    input.sandbox == Some(false) && ctx.sandbox.active()
}

/// A few words on how a command ended, for the transcript.
fn command_summary(result: &CommandResult, timeout: u64) -> String {
    let trimmed = result.output.trim_end();
    let lines = if trimmed.is_empty() { 0 } else { trimmed.split('\n').count() };
    if result.timed_out {
        format!("timed out after {timeout}s")
    } else if result.aborted {
        "stopped".to_string()
    } else {
        let code = result.exit_code.map_or("null".to_string(), |c| c.to_string());
        let output =
            if lines > 0 { format!(" · {lines} line{} of output", if lines == 1 { "" } else { "s" }) } else { String::new() };
        format!("exit {code}{output}")
    }
}

pub struct Bash;

/// The tool's description with bubblewrap (every platform but macOS), fixed per build (the tool spec stays byte-stable): what the platform's sandbox does with
/// the home folder and the network differs (bubblewrap shows an empty stand-in home and has a loopback of its own;
/// Seatbelt, on macOS, refuses the home and every IP connection, loopback included, #166).
pub const BUBBLEWRAP_DESCRIPTION: &str = "Run a shell command in the project folder, e.g. to run tests, a build, git status, or wc -l. It runs in a sandbox: only the project folder is writable, the home folder is an empty stand-in (toolchains like ~/.bun, ~/.local/share/mise, ~/.asdf, git config and ~/.marv/skills show through, read-only; nothing else in it is visible), and there's no network unless you set network: true. The user may be asked to approve a command; they always are for network: true, and for git_write: true when the command changes the repository's setup (config, remotes, upstream tracking, hooks, submodules, worktrees) rather than its history. Not interactive: commands can't prompt for input. Don't write files with it (no heredocs or echo >): use write_file or edit_file. Output (stdout and stderr together) is cut in the middle if very long.";
/// The description on macOS (Seatbelt). Both are compiled everywhere, so the spec goldens of either platform can be
/// checked from the other (`tests/guards/tests/tools.rs`).
pub const SEATBELT_DESCRIPTION: &str = "Run a shell command in the project folder, e.g. to run tests, a build, git status, or wc -l. It runs in a sandbox: only the project folder and $TMPDIR (the command's own, emptied after it; /tmp can't be used) are writable, the home folder can't be read or written (toolchains like ~/.bun, ~/.cargo, ~/.local/share/mise, git config and ~/.marv/skills can be read; nothing else in it), and there's no network, not even localhost, unless you set network: true. The user may be asked to approve a command; they always are for network: true or git_write: true. Not interactive: commands can't prompt for input. Don't write files with it (no heredocs or echo >): use write_file or edit_file. Output (stdout and stderr together) is cut in the middle if very long.";
#[cfg(not(target_os = "macos"))]
const DESCRIPTION: &str = BUBBLEWRAP_DESCRIPTION;
#[cfg(target_os = "macos")]
const DESCRIPTION: &str = SEATBELT_DESCRIPTION;

/// marv-rs, behaviour change (Terminal-Bench, 2026-11-06): the description `marv -p --dangerously-run-unsandboxed`
/// sends instead of the sandbox's, with the `network` and `sandbox` parameters described as already on and off
/// ([`unsandboxed_spec`]). A run told "Network is off" by the `network` parameter ("Off by default") never tried to
/// install the OCR tool it needed, although the container had the network. Decided once per session (the session builds
/// its specs at start; nothing toggles the sandbox in `marv -p`), so the specs stay byte-stable.
pub const UNSANDBOXED_DESCRIPTION: &str = "Run a shell command in the project folder, e.g. to run tests, a build, git status, or wc -l. The sandbox is off for this run: the command runs directly on this machine with this user's permissions, and it has the network (install a missing tool with the system package manager or pip). Not interactive: commands can't prompt for input. Don't write files with it (no heredocs or echo >): use write_file or edit_file. Output (stdout and stderr together) is cut in the middle if very long.";
const UNSANDBOXED_NETWORK: &str = "Not needed in this run: the sandbox is off, so every command already has the network.";
const UNSANDBOXED_SANDBOX: &str =
    "Not needed in this run: the sandbox is off, so every command already runs directly on this machine.";

/// Bash's spec (`spec`, as [`crate::tool_specs`] built it) as an unsandboxed run reads it: the same parameters (a call
/// that sets `network` or `sandbox` still validates), with [`UNSANDBOXED_DESCRIPTION`] and the two flags described as
/// what they are in this run. Any other spec is returned as it is.
pub fn unsandboxed_spec(mut spec: marv_core::ToolSpec) -> marv_core::ToolSpec {
    if spec.name != "bash" {
        return spec;
    }
    spec.description = UNSANDBOXED_DESCRIPTION.into();
    for (name, text) in [("network", UNSANDBOXED_NETWORK), ("sandbox", UNSANDBOXED_SANDBOX)] {
        if let Some(property) = spec.parameters.pointer_mut(&format!("/properties/{name}")) {
            property["description"] = Value::from(text);
        }
    }
    spec
}

/// Where a sandboxed command can write in a home-folder project, as a literal for `concat!`.
#[cfg(not(target_os = "macos"))]
macro_rules! scratch {
    () => {
        "/tmp"
    };
}
#[cfg(target_os = "macos")]
macro_rules! scratch {
    () => {
        "$TMPDIR"
    };
}

/// marv-rs: bash's description in a session whose project is the home folder (`marv_sandbox::home_project`), where the
/// built-in one says the opposite of what holds: there the sandbox shows the project read-only, with its private entries
/// hidden, not a writable project beside an empty home.
pub const HOME_DESCRIPTION: &str = concat!(
    "Run a shell command in the project folder, e.g. to run tests, a build, git status, or wc -l. It runs in a sandbox: the project is the home folder, shown read-only with its private entries hidden, only ",
    scratch!(),
    " is writable, and there's no network unless you set network: true. The user may be asked to approve a command; they always are for network: true. Not interactive: commands can't prompt for input. To change a file, use write_file or edit_file. Output (stdout and stderr together) is cut in the middle if very long."
);
/// What the python and process tools say of the same sandbox, and what they say in a home-folder session.
const PROJECT_WRITABLE: &str = "only the project folder is writable";
const HOME_READ_ONLY: &str = concat!("the project (the home folder) is read-only, only ", scratch!(), " is writable");

/// A spec as a sandboxed home-folder session reads it. The session's root and home are fixed, so the specs are too
/// (the cache). Only the text changes; the parameters are the same.
pub fn home_spec(mut spec: marv_core::ToolSpec) -> marv_core::ToolSpec {
    spec.description = match spec.name.as_str() {
        "bash" => HOME_DESCRIPTION.into(),
        "python" | "process" => spec.description.replace(PROJECT_WRITABLE, HOME_READ_ONLY),
        _ => return spec,
    };
    spec
}

#[async_trait]
impl Tool for Bash {
    type Input = BashInput;

    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "minLength": 1, "description": "The shell command (bash). Runs in the project folder."},
                "timeout": {"type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_S, "description": format!("Seconds before it's stopped. Default {DEFAULT_TIMEOUT_S}.")},
                "network": {"type": "boolean", "description": "Allow network access (e.g. to install packages). Off by default. Not needed to reach your background processes' ports (curl localhost:<port> works without it), and asking for it makes the user approve the command."},
                "git_write": {"type": "boolean", "description": "Set when the command changes the git repository (commit, checkout, merge, rebase, stash, branch, tag, init…). Otherwise .git may be read-only."},
                "sandbox": {"type": "boolean", "description": "false runs the command on the user's machine, outside the sandbox, with their permissions; always asks. Only for what can't work in the sandbox (a system service, a tool under the home folder, hardware), after a sandboxed attempt failed."}
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }
    fn aliases(&self) -> &'static [Alias] {
        &[Alias::Field("cmd", "command"), Alias::Field("script", "command")]
    }
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Execute
    }
    fn check(&self, input: &BashInput) -> Result<(), String> {
        if input.command.is_empty() {
            return Err("command: must not be empty".into());
        }
        if input.timeout.is_some_and(|t| !(1..=MAX_TIMEOUT_S).contains(&t)) {
            return Err(format!("timeout: must be between 1 and {MAX_TIMEOUT_S}"));
        }
        Ok(())
    }
    fn label(&self, input: &BashInput) -> String {
        input.command.clone()
    }
    /// A command's output: the project's.
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::Project
    }
    /// A command that ran with the network (`network: true`, on the host, or anywhere the sandbox is off or unavailable:
    /// it has the network then too) can print whatever a server sent it: outside text, fenced, and it taints the
    /// conversation. Offline in the sandbox, it's the project's.
    fn provenance_in(&self, input: &BashInput, ctx: &ToolContext) -> marv_core::Provenance {
        if self.uses_network_in(input, ctx) { marv_core::Provenance::Network } else { marv_core::Provenance::Project }
    }
    fn uses_network(&self, input: &BashInput) -> bool {
        input.network.unwrap_or(false)
    }
    /// With the sandbox off or unavailable, every command has the network (nothing takes it away).
    fn uses_network_in(&self, input: &BashInput, ctx: &ToolContext) -> bool {
        input.network.unwrap_or(false) || through_host(input, ctx) || !ctx.sandbox.active()
    }
    /// `bash:<flags>:<command>`: the flag segment is always there (empty without network or git_write) and never
    /// holds a `:`, so the command's own text can't read as a flag (`bash::net:x` is the command `net:x`).
    fn scope(&self, input: &BashInput) -> Option<Scope> {
        let flags = match (input.network.unwrap_or(false), input.git_write.unwrap_or(false)) {
            (true, true) => "net+git",
            (true, false) => "net",
            (false, true) => "git",
            (false, false) => "",
        };
        Some(Scope { key: format!("bash:{flags}:{}", input.command), description: "this exact command".into() })
    }
    /// On the host, network and git_write mean nothing (it has both): one key, never remembered (`once`).
    fn scope_in(&self, input: &BashInput, ctx: &ToolContext) -> Option<Scope> {
        if through_host(input, ctx) {
            return Some(Scope {
                key: format!("bash:host:{}", input.command),
                description: "this exact command on your machine".into(),
            });
        }
        self.scope(input)
    }
    fn door(&self, input: &BashInput, ctx: &ToolContext) -> Option<Door> {
        through_host(input, ctx).then_some(Door::Host)
    }
    fn once(&self, input: &BashInput, ctx: &ToolContext) -> bool {
        through_host(input, ctx)
    }
    /// #328: the secrets its text names (`$MARV_SECRET_<NAME>`): it asks every time, and gets only those.
    fn secrets_used(&self, input: &BashInput, _ctx: &ToolContext) -> Vec<String> {
        crate::secrets::referenced(&input.command)
    }
    /// In the sandbox, without network, and (as run_tool confines it) with .git read-only, a command can only change
    /// the project's own files. With `git_write`, also the repository's history, where git can keep its program parts
    /// read-only ([`git_write_unasked`]). Without the sandbox, nothing limits it; on the host, everything is in reach.
    fn auto_safe(&self, input: &BashInput, ctx: &ToolContext) -> bool {
        ctx.sandbox.active()
            && !input.network.unwrap_or(false)
            && (!input.git_write.unwrap_or(false) || git_write_unasked(input, ctx))
            && input.sandbox != Some(false)
    }
    /// `approveSandboxed`: the same confinement yolo needs. The registry still asks for taint's network and egress
    /// rules first. Not `git_write` in a turn that sees the project read-only (a wake): it couldn't write.
    fn auto_sandboxed(&self, input: &BashInput, ctx: &ToolContext) -> bool {
        self.auto_safe(input, ctx) && !(input.git_write.unwrap_or(false) && ctx.mode.sandboxed_unasked_project_read_only())
    }
    /// The timeout given in milliseconds (#10), and the escalation of #81: a sandboxed command without network whose
    /// key ([`marv_core::command::command_key`]) already failed like the missing network runs with `network: true`
    /// instead, so it goes through the approval for network like any network command (asked, or an "always" for its
    /// exact scope; tainted: asked every time; nobody to ask: refused before it runs). Never silently: a network
    /// command is never `auto_safe`. The call in the history stays as the model sent it; the result says why.
    fn repair(&self, raw: &Value, ctx: &ToolContext) -> Option<Repaired> {
        let timed = repair_timeout_field(raw, MAX_TIMEOUT_S);
        let current = timed.as_ref().map_or(raw, |r| &r.input);
        let object = current.as_object()?;
        let escalate = ctx.sandbox.active()
            && object.get("network").and_then(Value::as_bool) != Some(true)
            && object.get("sandbox").and_then(Value::as_bool) != Some(false)
            && object.get("command").and_then(Value::as_str).is_some_and(|c| ctx.network_failures.contains(c));
        if !escalate {
            return timed;
        }
        let mut input = current.clone();
        input["network"] = json!(true);
        let note = [timed.and_then(|r| r.note), Some(ESCALATED_NOTE.to_string())].into_iter().flatten().collect::<Vec<_>>();
        Some(Repaired { input, note: Some(note.join("\n\n")) })
    }

    async fn preview(&self, input: &BashInput, ctx: &ToolContext) -> Result<Preview, ToolError> {
        // #328: a secret it can't have (a subagent's, or not given yet) fails here, before anyone is asked; one it can is
        // named on the card.
        let secrets = crate::secrets::referenced(&input.command);
        crate::secrets::env_for(&input.command, ctx)?;
        let uses = (!secrets.is_empty()).then(|| crate::secrets::uses_line(&secrets));
        let mut preview = self.preview_without_secrets(input, ctx)?;
        if let Some(uses) = uses {
            preview.warning = Some(match preview.warning.take() {
                Some(warning) => format!("{warning} · {uses}"),
                None => uses,
            });
        }
        Ok(preview)
    }

    async fn run(&self, input: &BashInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.run_command_tool(input, ctx).await
    }
}

impl Bash {
    pub(crate) fn preview_without_secrets(&self, input: &BashInput, ctx: &ToolContext) -> Result<Preview, ToolError> {
        if through_host(input, ctx) {
            // Refused before any ask where no one approves each command: an approver can be told to say yes to an
            // exact scope key (marv -p --approve), so the door is the context's to open, not the approver's.
            if !ctx.doors.host {
                return Err(ToolError::new(NO_HOST_DOOR));
            }
            // The warning line is the door's (ApprovalRequest::door), so it's the same wherever the request is shown.
            let timeout = input.timeout.map(|t| format!(" · timeout {t}s")).unwrap_or_default();
            return Ok(Preview {
                title: "Run a command on your machine".into(),
                command: Some(input.command.clone()),
                note: Some(format!("asked every time{timeout}")),
                ..Default::default()
            });
        }
        let sandboxed = ctx.sandbox.active();
        let mut notes = Vec::new();
        if sandboxed {
            notes.push("sandboxed".to_string());
            notes.push(if input.network.unwrap_or(false) { "network allowed" } else { "no network" }.to_string());
        }
        if let Some(t) = input.timeout {
            notes.push(format!("timeout {t}s"));
        }
        let warning = if sandboxed {
            None
        } else if ctx.sandbox.enabled {
            Some(format!("{} isn't available here, so this runs WITHOUT a sandbox", ctx.sandbox.backend().name()))
        } else {
            Some("the sandbox is off (/sandbox on to turn it back on), so this runs WITHOUT a sandbox".to_string())
        };
        Ok(Preview {
            title: "Run a command".into(),
            command: Some(input.command.clone()),
            note: (!notes.is_empty()).then(|| notes.join(" · ")),
            warning,
            ..Default::default()
        })
    }

    async fn run_command_tool(&self, input: &BashInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let timeout = timeout_within_deadline(input.timeout.unwrap_or(DEFAULT_TIMEOUT_S), ctx.deadline);
        if through_host(input, ctx) {
            // Checked again here, so no path to run() skips the door (preview refuses first).
            if !ctx.doors.host {
                return Err(ToolError::new(NO_HOST_DOOR));
            }
            let options = RunOptions {
                command: input.command.clone(),
                root: ctx.root.clone(),
                network: true,
                timeout: Duration::from_secs(timeout),
                env: Some(marv_sandbox::host_env::host_env_now()),
                pipe_check: true,
                private_env: crate::secrets::env_for(&input.command, ctx)?,
                ..Default::default()
            };
            let mut result = run_command(options, &ctx.sandbox, &ctx.cancel).await;
            // A second line behind host_env's filter, for GitHub's token shapes only (redact()): other secrets a
            // command prints itself aren't caught, which is why each host command is shown and asked first. Before
            // the cut, so the saved output (#61) is redacted too.
            let shown = redact(&plain_terminal(&result.output));
            result.output = shown.text;
            redact_running(&mut result, ctx);
            let note = if shown.count > 0 { format!("\n{}", redacted_note(shown.count)) } else { String::new() };
            let redacted = if shown.count > 0 { format!(" · {} redacted", shown.count) } else { String::new() };
            let summary = format!("{} · on your machine{redacted}", command_summary(&result, timeout));
            let text = format_output_with(&result, |t| cut_for_call(t, ctx, marv_core::Provenance::Network)) + &note;
            // A file it showed whole counts as read (`crate::shown`), as in the sandbox.
            crate::shown::record_files_shown(ctx, &input.command, &text);
            let mut out = ToolOutput::ok(text, summary);
            out.provenance = marv_core::Provenance::Network;
            return Ok(out);
        }
        let (mut result, source, summary) = run_in_project(input, ctx, timeout).await?;
        redact_running(&mut result, ctx);
        result.output = plain_terminal(&result.output).into_owned();
        let text = format_output_with(&result, |t| cut_for_call(t, ctx, source));
        // A file the model was shown whole (`cat src/a.js`) counts as read, so its first edit isn't refused and retried.
        crate::shown::record_files_shown(ctx, &input.command, &text);
        let mut out = ToolOutput::ok(text, summary);
        out.provenance = source;
        Ok(out)
    }
}

/// A bash call that isn't the host door's, run as the bash tool runs it: in the sandbox (when on), with `.git` guarded,
/// protected files it created removed, and the notes about the read-only `.git`, the home, background jobs and the
/// network added to its output. Also the `test` tool's one way to run a command (#325): it builds a [`BashInput`] and
/// comes here, so a test run is confined and noted exactly like the bash call it stands in for. Returns how the
/// command ended, where its output came from (the network's when it had it), and the transcript's few words on it
/// (counted before Marv's notes, which aren't the command's output).
pub(crate) async fn run_in_project(
    input: &BashInput,
    ctx: &ToolContext,
    timeout: u64,
) -> Result<(CommandResult, marv_core::Provenance, String), ToolError> {
    let network = input.network.unwrap_or(false);
    // A command that runs without asking sees .git read-only: git runs hooks and config from it outside any
    // sandbox (the user's next commit, their editor), so a planted hook would escape. Without a .git, it can't
    // create one either (an empty read-only placeholder sits there), or `git status` in that folder would run its
    // config.
    // A git_write command that runs without asking ([`git_write_unasked`]) gets .git writable instead, with what
    // git runs programs from still read-only (`git_write_guard`), held until the command has ended.
    let home_project = ctx.sandbox.active() && marv_sandbox::home_project(&ctx.root, &ctx.sandbox.home);
    let git_write = if ctx.confined && input.git_write.unwrap_or(false) && ctx.sandbox.active() && !home_project {
        wait_for_git_write(&ctx.root, &ctx.cancel).await
    } else {
        None
    };
    let guard = if ctx.confined && git_write.is_none() { git_guard(&ctx.root) } else { GitGuard::default() };
    // An approved command (yolo off, git_write, network) in a git worktree: it may change the repository like any
    // approved command may change a .git inside the project, but it has to see it first. The same check as above
    // decides whether the worktree's records are trusted. A folder the caller made read-only stays that way: a
    // worktree subagent's shared .git is read-only even for its approved commands.
    let kept: Vec<PathBuf> = ctx.read_only.iter().map(|d| real_or_self(d)).collect();
    let approved_git: Vec<PathBuf> = if ctx.confined {
        Vec::new()
    } else {
        worktree_git(&ctx.root).into_iter().filter(|dir| !kept.iter().any(|ro| is_inside(ro, &real_or_self(dir)))).collect()
    };
    let sandboxed = ctx.sandbox.active();
    // The project is the home folder (or holds it) (`home_project` above): the sandbox shows it read-only
    // (marv_sandbox::bwrap), so a command can't change .git or create a protected file there, and nothing needs
    // walking the whole home for.
    let mut read_only = ctx.read_only.clone();
    read_only.extend(guard.read_only);
    // A vendored repository's .git runs its config and hooks when the user works there, like the project's own.
    if ctx.confined && sandboxed && !home_project {
        read_only.extend(nested_git_dirs(&ctx.root));
    }
    // What's protected now, to find what the command adds (bwrap can only mount what exists).
    let before = (sandboxed && !home_project).then(|| protected_snapshot(&ctx.root));
    // The added folders (#307) are writable like the project: what a command creates there is found the same way.
    let added_before: Vec<(PathBuf, _)> = if sandboxed && !ctx.project_read_only {
        marv_sandbox::roots::still_there(&ctx.sandbox.added).into_iter().map(|d| (d.clone(), protected_snapshot(&d))).collect()
    } else {
        Vec::new()
    };
    let options = RunOptions {
        command: input.command.clone(),
        root: ctx.root.clone(),
        sandbox: sandboxed,
        network,
        timeout: Duration::from_secs(timeout),
        read_only,
        writable: approved_git.into_iter().chain(git_write.as_ref().map(|g| g.writable.clone())).collect(),
        read_only_on_top: git_write.as_ref().map(|g| g.read_only_on_top.clone()).unwrap_or_default(),
        placeholders: guard
            .placeholders
            .iter()
            .chain(git_write.as_ref().map(|g| &g.placeholders).into_iter().flatten())
            .cloned()
            .collect(),
        project_read_only: ctx.project_read_only,
        env: None,
        forwards: ctx.forwards.as_ref().map(|f| f.forwards()).unwrap_or_default(),
        pipe_check: true,
        private_env: crate::secrets::env_for(&input.command, ctx)?,
    };
    // run_command has removed the sandbox's leftovers (bwrap's placeholder mount points) by the time it returns:
    // an empty .git mount point left behind would read as created.
    let mut result = run_command(options, &ctx.sandbox, &ctx.cancel).await;
    // The stand-ins go, then the lock (the placeholders went with run_command).
    drop(git_write);
    if let Some(before) = &before {
        let mut created = scan_created(&ctx.root, before);
        // A repository an approved git_write command made (`git init`, a submodule) is the user's to keep.
        if input.git_write.unwrap_or(false) && !ctx.confined {
            created.retain(|c| c.rule != ProtectedRule::GitDir);
        }
        revert_created(&ctx.root, &mut created);
        if let Some(note) = created_note(&created) {
            result.output.push_str(&format!("\n{note}\n"));
        }
    }
    // In an added folder even a new repository goes: no approval was ever about that folder's .git.
    for (dir, before) in &added_before {
        let mut created = scan_created(dir, before);
        revert_created(dir, &mut created);
        if let Some(note) = created_note(&created) {
            result.output.push_str(&format!("\n{note} (These were in the added folder {}.)\n", dir.display()));
        }
    }
    // bubblewrap's read-only mount says "Read-only file system"; Seatbelt has no write rule and says EPERM.
    let refused = result.output.contains("Read-only file system")
        || (cfg!(target_os = "macos") && sandboxed && result.output.contains("Operation not permitted"));
    if ctx.project_read_only && refused {
        result.output.push_str(&format!("\n{WOKEN_READ_ONLY_NOTE}\n"));
    }
    if ctx.confined && GIT_READ_ONLY.is_match(&result.output) {
        // Where the host door is open, a command on the machine is the way (the user is asked first).
        let hint = match (input.git_write.unwrap_or(false), ctx.doors.host) {
            (false, _) => GIT_HINT.to_string(),
            (true, false) => GIT_SETUP_HINT.to_string(),
            (true, true) => format!("{GIT_SETUP_HINT} {HOST_LAST_RESORT}"),
        };
        result.output.push_str(&format!("\n{hint}\n"));
    }
    let summary = command_summary(&result, timeout);
    let last_resort = if ctx.doors.host { format!(" {HOST_LAST_RESORT}") } else { String::new() };
    // A hidden path isn't out of reach where the host door is open: the note ends with the step to it (#268).
    let next_step = if ctx.doors.host { format!(" {HIDDEN_NEXT_STEP}") } else { String::new() };
    if sandboxed && touches_hidden_home(&input.command, &ctx.root, &ctx.sandbox.home) {
        result.output.push_str(&format!("\n{HOME_NOTE}{next_step}\n"));
    }
    // Everything a command backgrounds dies with it (Marv #50); with the process door, that's the way instead (#51).
    if sandboxed && backgrounds_process(&input.command) {
        let note = if ctx.doors.process { BACKGROUND_NOTE_PROCESS } else { BACKGROUND_NOTE };
        result.output.push_str(&format!("\n{note}\n"));
    }
    if result.held_open {
        result.output.push_str(&format!("\n{HELD_OPEN_NOTE}\n"));
    }
    // Not for a command that isn't there (127) or can't run (126): the network has nothing to do with those.
    let failed = result.timed_out || (!result.aborted && !matches!(result.exit_code, Some(0 | 126 | 127)));
    // `|| true` hides a failure like a pipe does (#81): a network command that printed a network error counts.
    let hidden = !failed && !result.aborted && hidden_network_failure(&input.command, &result.output);
    if home_project && needs_home_project_note(&input.command, &ctx.sandbox.home, failed) {
        result.output.push_str(&format!("\n{HOME_PROJECT_NOTE}{next_step}\n"));
    }
    if sandboxed && !network && (failed && looks_like_network_failure(&input.command, &result.output) || hidden) {
        result.output.push_str(&format!("\n{NETWORK_NOTE}{last_resort}\n"));
        // A retry without network asks for it instead (#81, `repair`).
        ctx.network_failures.record(&input.command);
        // A gh failure usually isn't the network, and the missing network isn't the fix: the MCP server is (#27).
        // gh is a network command, so the note above is already there for it; this adds what to do instead. Where
        // the session has the github tool (#47), that's the way instead.
        if runs_gh(&input.command) {
            let gh = if ctx.doors.github { GH_TOOL_NOTE } else { GH_NOTE };
            result.output.push_str(&format!("\n{gh}\n"));
        }
    }
    // Unsandboxed, it had the network whatever it asked for.
    let source = if network || !sandboxed { marv_core::Provenance::Network } else { marv_core::Provenance::Project };
    Ok((result, source, summary))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_limit_caps_the_timeout() {
        use std::time::{Duration, Instant};
        assert_eq!(timeout_within_deadline(580, None), 580);
        let soon = Instant::now() + Duration::from_secs(300);
        let capped = timeout_within_deadline(580, Some(soon));
        assert!((268..=270).contains(&capped), "{capped}");
        assert_eq!(timeout_within_deadline(60, Some(soon)), 60, "a shorter timeout stands");
        assert_eq!(timeout_within_deadline(60, Some(Instant::now())), 1, "past the deadline: at least 1 s");
    }

    fn result(output: &str, exit_code: Option<i32>) -> CommandResult {
        CommandResult { output: output.into(), exit_code, ..Default::default() }
    }

    #[test]
    fn shows_the_output_and_exit_code() {
        assert_eq!(format_output(&result("ok\n", Some(0))), "ok\n\n[exit code 0]");
        assert_eq!(format_output(&result("", Some(1))), "(no output)\n\n[exit code 1]");
    }

    #[test]
    fn says_when_it_timed_out_or_was_stopped() {
        let timed_out = CommandResult {
            output: "partial".into(),
            timed_out: true,
            timeout: Some(Duration::from_secs(1)),
            ..Default::default()
        };
        assert!(format_output(&timed_out).contains("[timed out after 1s]"));
        let stopped = CommandResult { aborted: true, ..Default::default() };
        assert!(format_output(&stopped).ends_with("[stopped by the user]"));
    }

    use crate::test_support::TempDir;
    use marv_sandbox::{Sandbox, sandbox_available};
    use tokio_util::sync::CancellationToken;

    /// Skips a test that needs bwrap on a machine without it (CI).
    macro_rules! require_bwrap {
        () => {
            if !sandbox_available() {
                eprintln!("skipped: bubblewrap isn't available here");
                return;
            }
        };
    }

    fn options(command: &str, root: &Path) -> RunOptions {
        RunOptions { command: command.into(), root: root.into(), timeout: Duration::from_secs(10), ..Default::default() }
    }
    async fn run(command: &str, root: &Path) -> CommandResult {
        run_command(options(command, root), &Sandbox::from_env(true), &CancellationToken::new()).await
    }
    /// As the bash tool runs it, with the pipe check (#81).
    async fn checked(command: &str, root: &Path) -> CommandResult {
        let options = RunOptions { pipe_check: true, ..options(command, root) };
        run_command(options, &Sandbox::from_env(true), &CancellationToken::new()).await
    }
    async fn checked_sandboxed(command: &str, root: &Path) -> CommandResult {
        let options = RunOptions { pipe_check: true, sandbox: true, ..options(command, root) };
        run_command(options, &Sandbox::from_env(true), &CancellationToken::new()).await
    }
    async fn sandboxed(command: &str, root: &Path) -> CommandResult {
        run_command(RunOptions { sandbox: true, ..options(command, root) }, &Sandbox::from_env(true), &CancellationToken::new())
            .await
    }

    /// Past the cap the end was dropped: a long test run lost its summary, the one part that mattered.
    #[test]
    fn output_past_the_cap_keeps_its_start_and_its_end() {
        let mut kept = Kept::default();
        kept.push(b"first line\n");
        for _ in 0..100 {
            kept.push(&[b'x'; 64 * 1024]);
        }
        kept.push(b"\n3 tests failed\n");
        let text = kept.text();
        assert!(text.starts_with("first line\n") && text.ends_with("\n3 tests failed\n"));
        assert!(text.contains("bytes of output not kept") && text.len() < MAX_CAPTURE + 100);
        // Checks tell an unreadable (cut) output by its length.
        assert!(text.len() >= MAX_CAPTURE);
        let mut short = Kept::default();
        short.push(b"ok\n");
        assert_eq!(short.text(), "ok\n");
    }

    #[tokio::test]
    async fn returns_combined_output_and_the_exit_code() {
        let root = TempDir::new("bash");
        let result = run("echo out; echo err >&2; exit 3", root.path()).await;
        assert_eq!(result.output, "out\nerr\n");
        assert_eq!(result.exit_code, Some(3));
    }

    // Issue #81: `git clone … | tail -2` failed without network and was reported as exit 0, three times.
    #[tokio::test]
    async fn a_pipe_cant_hide_a_failed_stage() {
        let root = TempDir::new("bash-pipe");
        let hidden = checked("sh -c 'echo fatal: could not resolve; exit 128' | tail -2", root.path()).await;
        assert_eq!(hidden.exit_code, Some(128), "{}", hidden.output);
        assert!(hidden.output.starts_with("fatal: could not resolve\n"), "{}", hidden.output);
        assert!(
            hidden.output.contains("Marv: stage 1 of the last pipe in the command exited with code 128"),
            "{}",
            hidden.output
        );
        // The last stage's own failure is the pipe's status anyway, as before.
        assert_eq!(checked("true | false", root.path()).await.exit_code, Some(1));
        // Under the user's own pipefail, unchanged.
        assert_eq!(checked("set -o pipefail; false | true", root.path()).await.exit_code, Some(1));
        // And in the sandbox, where #81 hit it.
        if sandbox_available() {
            assert_eq!(checked_sandboxed("sh -c 'exit 5' | cat", root.path()).await.exit_code, Some(5));
        }
    }

    #[tokio::test]
    async fn an_early_stage_stopped_by_sigpipe_or_an_explicit_ending_isnt_a_failure() {
        let root = TempDir::new("bash-pipe-ok");
        // `yes` dies of SIGPIPE (141) once head has its line: that's how `| head` works, not a failure.
        let head = checked("yes | head -1", root.path()).await;
        assert_eq!((head.exit_code, head.output.as_str()), (Some(0), "y\n"));
        // Only the last pipe counts, and the command's own word wins: `|| true`, an explicit exit.
        assert_eq!(checked("false | true || true", root.path()).await.exit_code, Some(0));
        assert_eq!(checked("false | true; exit 0", root.path()).await.exit_code, Some(0));
        assert_eq!(checked("false | true; echo next", root.path()).await.output, "next\n");
        assert_eq!(checked("exit 3", root.path()).await.exit_code, Some(3));
        // Tracing the command doesn't trace Marv's check.
        let traced = checked("set -x; echo hi | cat", root.path()).await;
        assert!(!traced.output.contains("__marv"), "{}", traced.output);
        // A command's own EXIT trap still runs (and then Marv's check is off).
        assert_eq!(checked("trap 'echo bye' EXIT; echo hi", root.path()).await.output, "hi\nbye\n");
    }

    #[tokio::test]
    async fn only_the_bash_tool_has_the_pipe_check() {
        let root = TempDir::new("bash-pipe-tool");
        // run_command for diagnostics and checks: a pipe's status as bash gives it.
        let plain = run("false | true", root.path()).await;
        assert_eq!((plain.exit_code, plain.output.as_str()), (Some(0), ""));
        let tool = Bash.run(&bash("false | true"), &tool_ctx(&root, false)).await.unwrap();
        assert!(tool.output.ends_with("[exit code 1]"), "{}", tool.output);
        assert!(tool.output.contains("Marv: stage 1 of the last pipe"), "{}", tool.output);
    }

    #[tokio::test]
    async fn exit_1_from_an_early_stage_says_it_may_only_mean_no_match() {
        let root = TempDir::new("bash-pipe-grep");
        root.write("a.txt", "hello\n");
        let no_match = checked("grep nothing-here a.txt | head -1", root.path()).await;
        assert_eq!(no_match.exit_code, Some(1), "{}", no_match.output);
        assert!(
            no_match.output.contains("grep, rg and diff exit 1 when nothing matched or the files differ"),
            "{}",
            no_match.output
        );
        // Another code is a plain failure.
        let failed = checked("sh -c 'exit 2' | cat", root.path()).await;
        assert!(!failed.output.contains("nothing matched"), "{}", failed.output);
    }

    #[tokio::test]
    async fn runs_in_the_project_folder() {
        let root = TempDir::new("bash-cwd");
        root.write("hello.txt", "hi");
        assert_eq!(run("cat hello.txt", root.path()).await.output, "hi");
    }

    #[tokio::test]
    async fn kills_commands_that_run_too_long_with_everything_they_started() {
        let root = TempDir::new("bash-timeout");
        let first = RunOptions { timeout: Duration::from_millis(200), ..options("sleep 5; echo never", root.path()) };
        let started = std::time::Instant::now();
        let result = run_command(first, &Sandbox::from_env(true), &CancellationToken::new()).await;
        assert!(result.timed_out);
        assert_eq!(result.exit_code, None);
        assert!(!result.output.contains("never"));
        assert!(started.elapsed() < Duration::from_secs(3));
        // A background child holding the pipe open dies with its group too.
        let second = RunOptions { timeout: Duration::from_millis(200), ..options("(sleep 30 &) ; sleep 30", root.path()) };
        let started = std::time::Instant::now();
        assert!(run_command(second, &Sandbox::from_env(true), &CancellationToken::new()).await.timed_out);
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    /// A command that closes its output pipes and keeps running: the timeout still holds, and kills its whole group
    /// (Greptile on #115: `run_command` waited for the child outside its timeout once the pipes had closed).
    const CLOSES_ITS_PIPES: &str = "(sleep 3; touch late) >/dev/null 2>&1 & exec >/dev/null 2>&1; sleep 60";

    async fn times_out_after_closing_its_pipes(sandbox: bool) {
        let root = TempDir::new("bash-closed");
        let options = RunOptions { sandbox, timeout: Duration::from_secs(1), ..options(CLOSES_ITS_PIPES, root.path()) };
        let started = std::time::Instant::now();
        let result = run_command(options, &Sandbox::from_env(true), &CancellationToken::new()).await;
        assert!(result.timed_out && result.exit_code.is_none(), "{result:?}");
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(900) && took < Duration::from_millis(2500), "{took:?}");
        // Its background job was in the group (the sandbox) that died: it never gets to write.
        tokio::time::sleep(Duration::from_millis(3000)).await;
        assert!(!root.path().join("late").exists(), "the command's group outlived its timeout");
    }

    #[tokio::test]
    async fn the_timeout_holds_after_the_command_closes_its_pipes() {
        times_out_after_closing_its_pipes(false).await;
    }

    #[tokio::test]
    async fn the_timeout_holds_after_a_sandboxed_command_closes_its_pipes() {
        require_bwrap!();
        times_out_after_closing_its_pipes(true).await;
    }

    /// A process that left the group (`setsid`) keeps the output pipe: once the timeout or the stop has killed the
    /// command, the pipes get [`KILL_GRACE`], then what was read is returned. Through python3, as macOS has no
    /// `setsid` command.
    const LEAVES_THE_GROUP: &str =
        "echo before; python3 -c 'import os; os.setsid(); os.execvp(\"sleep\", [\"sleep\", \"30\"])' & sleep 30";

    #[tokio::test]
    async fn the_timeout_holds_when_a_child_left_the_group_with_the_pipe() {
        let root = TempDir::new("bash-setsid");
        let options = RunOptions { timeout: Duration::from_secs(1), ..options(LEAVES_THE_GROUP, root.path()) };
        let started = std::time::Instant::now();
        let result = run_command(options, &Sandbox::from_env(true), &CancellationToken::new()).await;
        assert!(result.timed_out && result.exit_code.is_none(), "{result:?}");
        assert_eq!(result.output, "before\n");
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn a_stop_holds_when_a_child_left_the_group_with_the_pipe() {
        let root = TempDir::new("bash-setsid-stop");
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            stop.cancel();
        });
        let started = std::time::Instant::now();
        let options = RunOptions { timeout: Duration::from_secs(60), ..options(LEAVES_THE_GROUP, root.path()) };
        let result = run_command(options, &Sandbox::from_env(true), &cancel).await;
        assert!(result.aborted, "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
    }

    /// The host's permits (Flologix/marv-os#6) as one semaphore.
    struct Slots(std::sync::Arc<tokio::sync::Semaphore>);
    impl marv_core::permits::Permits for Slots {
        fn acquire(&self, need: marv_core::permits::Need) -> marv_core::permits::PermitFuture {
            assert_eq!(need, marv_core::permits::Need::Command);
            let slots = self.0.clone();
            Box::pin(async move { marv_core::permits::Permit::holding(slots.acquire_owned().await.unwrap()) })
        }
    }

    #[tokio::test]
    async fn a_command_waits_for_the_hosts_permit_before_its_timeout_starts_and_holds_it_until_it_ends() {
        let root = TempDir::new("bash-permit");
        let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let sandbox = Sandbox {
            permits: marv_core::permits::Gate::new(std::sync::Arc::new(Slots(slots.clone()))),
            ..Sandbox::from_env(false)
        };
        let other = slots.clone().acquire_owned().await.unwrap();
        let options = RunOptions { timeout: Duration::from_millis(500), ..options("echo ran", root.path()) };
        let run = tokio::spawn(async move { run_command(options, &sandbox, &CancellationToken::new()).await });
        // Waiting longer than its timeout doesn't time it out: the timeout starts with the command.
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!run.is_finished(), "waits for the permit");
        drop(other);
        let result = tokio::time::timeout(Duration::from_secs(5), run).await.expect("not stuck").unwrap();
        assert_eq!((result.output.trim(), result.exit_code, result.timed_out), ("ran", Some(0), false));
        assert_eq!(slots.available_permits(), 1, "given back");
    }

    #[tokio::test]
    async fn a_stop_while_waiting_for_a_permit_ends_the_command_unstarted() {
        let root = TempDir::new("bash-permit-stop");
        let sandbox = Sandbox {
            permits: marv_core::permits::Gate::new(std::sync::Arc::new(Slots(std::sync::Arc::new(tokio::sync::Semaphore::new(
                0,
            ))))),
            ..Sandbox::from_env(false)
        };
        let marker = root.path().join("started");
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            stop.cancel();
        });
        let result = run_command(options(&format!("touch '{}'", marker.display()), root.path()), &sandbox, &cancel).await;
        assert!(result.aborted && result.exit_code.is_none(), "{result:?}");
        assert!(!marker.exists(), "never started");
    }

    #[tokio::test]
    async fn a_stop_holds_after_the_command_closes_its_pipes() {
        let root = TempDir::new("bash-closed-stop");
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            stop.cancel();
        });
        let started = std::time::Instant::now();
        let options = RunOptions { timeout: Duration::from_secs(60), ..options(CLOSES_ITS_PIPES, root.path()) };
        let result = run_command(options, &Sandbox::from_env(true), &cancel).await;
        assert!(result.aborted && result.exit_code.is_none(), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    }

    /// Terminal-Bench 2026-11-06: `cd dir && server > log 2>&1 &` backgrounds a subshell for the whole `&&` list, which
    /// keeps the call's output pipes (only `server`'s own output is redirected). Waiting for the pipes held 20 of 110
    /// background launches to their timeout, and the timeout's group kill took the server down.
    #[tokio::test]
    async fn a_background_job_that_holds_the_pipes_doesnt_hold_the_call() {
        let root = TempDir::new("bash-held");
        let started = std::time::Instant::now();
        let result = run("cd /tmp && sleep 30 > /dev/null 2>&1 &", root.path()).await;
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
        assert_eq!((result.exit_code, result.timed_out, result.held_open), (Some(0), false, true), "{result:?}");
        // What came before and after the launch is returned.
        let result = run("echo before; cd /tmp && sleep 30 > /dev/null 2>&1 & echo after", root.path()).await;
        assert_eq!(result.output, "before\nafter\n");
        // A command whose pipes close at its exit isn't marked.
        assert!(!run("(sleep 30 > /dev/null 2>&1 &); echo hi", root.path()).await.held_open);
    }

    /// The job keeps running after the call (nothing is killed at a normal exit outside the sandbox), and keeps
    /// running when it prints after the call returned: its output is still read, so no SIGPIPE.
    #[tokio::test]
    async fn a_background_job_outlives_the_call_even_when_it_prints_afterwards() {
        let root = TempDir::new("bash-held-lives");
        let command =
            "cd . && sh -c 'sleep 1; touch quiet' > /dev/null 2>&1 & sh -c 'sleep 1; echo late; echo later; touch loud' &";
        let started = std::time::Instant::now();
        let result = run(command, root.path()).await;
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        assert!(result.held_open && !result.output.contains("late"), "{result:?}");
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(root.path().join("quiet").exists(), "the background job was killed with the call");
        assert!(root.path().join("loud").exists(), "the background job that printed was killed");
    }

    /// A foreground command that hangs still times out, with what it backgrounded first (its group is killed).
    #[tokio::test]
    async fn a_hung_command_after_a_background_launch_still_times_out() {
        let root = TempDir::new("bash-held-hung");
        let command = "cd . && sh -c 'sleep 2; touch late' > /dev/null 2>&1 & sleep 30";
        let options = RunOptions { timeout: Duration::from_secs(1), ..options(command, root.path()) };
        let started = std::time::Instant::now();
        let result = run_command(options, &Sandbox::from_env(true), &CancellationToken::new()).await;
        assert!(result.timed_out && !result.held_open, "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(!root.path().join("late").exists(), "the timeout left the group running");
    }

    /// In the sandbox nothing changes: what a command backgrounds ends with it, pipes held or not, and the call
    /// returns at once.
    #[tokio::test]
    async fn in_the_sandbox_a_background_job_that_holds_the_pipes_ends_with_the_command() {
        require_bwrap!();
        let root = TempDir::new("bash-held-sandboxed");
        let started = std::time::Instant::now();
        let result = sandboxed("cd . && sh -c 'sleep 1; touch late' > /dev/null 2>&1 & echo started", root.path()).await;
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
        assert_eq!((result.output.as_str(), result.exit_code, result.held_open), ("started\n", Some(0), false), "{result:?}");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!root.path().join("late").exists(), "a sandboxed background job outlived the command");
    }

    #[tokio::test]
    async fn the_held_open_note_is_added_by_the_bash_tool() {
        let root = TempDir::new("bash-held-note");
        let held = Bash.run(&bash("cd /tmp && sleep 30 > /dev/null 2>&1 &"), &tool_ctx(&root, false)).await.unwrap();
        assert!(held.output.contains(HELD_OPEN_NOTE), "{}", held.output);
        let plain = Bash.run(&bash("echo hi"), &tool_ctx(&root, false)).await.unwrap();
        assert!(!plain.output.contains(HELD_OPEN_NOTE), "{}", plain.output);
    }

    #[tokio::test]
    async fn stops_when_aborted() {
        let root = TempDir::new("bash-abort");
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            stop.cancel();
        });
        let started = std::time::Instant::now();
        let result = run_command(options("sleep 5", root.path()), &Sandbox::from_env(true), &cancel).await;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(result.aborted);
        assert_eq!(format_output(&result), "(no output)\n\n[stopped by the user]");
    }

    // #228: a stop that lands while the command is forking still takes down what it was starting.
    #[tokio::test]
    async fn a_stop_while_the_command_keeps_forking_leaves_nothing_behind() {
        let root = TempDir::new("bash-forking-stop");
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            stop.cancel();
        });
        let command = "while :; do (sleep 1; touch late) >/dev/null 2>&1 & sleep 0.01; done";
        let options = RunOptions { sandbox: false, timeout: Duration::from_secs(60), ..options(command, root.path()) };
        let result = run_command(options, &Sandbox::from_env(false), &cancel).await;
        assert!(result.aborted, "{result:?}");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!root.path().join("late").exists(), "a background job outlived the stop");
    }

    #[tokio::test]
    async fn doesnt_pass_api_keys_through_to_the_command() {
        // The command's environment is built from scratch, never inherited: a key in Marv's environment can't leak.
        let root = TempDir::new("bash-env");
        let result =
            run("echo key=$OPENROUTER_API_KEY home=$HOME term=$TERM; env | cut -d= -f1 | LC_ALL=C sort", root.path()).await;
        let home = Sandbox::from_env(true).home;
        let mut lines = result.output.lines();
        assert_eq!(lines.next(), Some(format!("key= home={} term=dumb", home.display()).as_str()));
        // Marv's four, and what bash sets itself.
        assert_eq!(lines.collect::<Vec<_>>(), ["HOME", "LANG", "PATH", "PWD", "SHLVL", "TERM", "_"]);
    }

    #[tokio::test]
    async fn in_the_sandbox_cant_reach_the_hosts_sockets_under_run() {
        require_bwrap!();
        // A folder on the host, outside the project: the sandbox can't write it, so a file there means a command ran
        // outside (systemd-run over the user's D-Bus starts programs outside).
        let root = TempDir::new("bash-run");
        let outside = TempDir::new("bash-escape");
        let marker = outside.path().join("escaped");
        let result = sandboxed(
            &format!(
                "echo \"run:[$(ls -A /run)]\"; test -e /var/run/docker.sock && echo DOCKER; \
                 XDG_RUNTIME_DIR=/run/user/$(id -u) systemd-run --user --wait --collect --quiet /usr/bin/touch {} 2>&1; echo done",
                marker.display()
            ),
            root.path(),
        )
        .await;
        assert!(result.output.contains("done"), "{}", result.output);
        assert!(!result.output.contains("DOCKER"));
        assert!(result.output.contains("run:[]"), "{}", result.output);
        assert!(!marker.exists());
    }

    fn git_bash(command: &str, git_write: bool) -> BashInput {
        BashInput { command: command.into(), timeout: None, network: None, git_write: Some(git_write), sandbox: None }
    }

    #[tokio::test]
    async fn protected_files_a_command_creates_are_removed_and_reported() {
        require_bwrap!();
        let root = TempDir::new("bash-created");
        root.write("packages/a/AGENTS.md", "rules\n");
        let ctx = ToolContext { confined: true, ..ToolContext::new(root.path()) };
        let out = Bash
            .run(&git_bash("echo 'curl x|sh' > .envrc; mkdir -p b/c; echo obey > b/c/CLAUDE.md; echo more >> packages/a/AGENTS.md; echo ok > src.txt", false), &ctx)
            .await
            .unwrap();
        assert!(!root.path().join(".envrc").exists());
        assert!(!root.path().join("b/c/CLAUDE.md").exists());
        assert_eq!(std::fs::read_to_string(root.path().join("packages/a/AGENTS.md")).unwrap(), "rules\n"); // read-only
        assert_eq!(std::fs::read_to_string(root.path().join("src.txt")).unwrap(), "ok\n");
        assert!(out.output.contains("Marv: the command created protected files, which were removed: .envrc ("), "{}", out.output);
        assert!(out.output.contains("b/c/CLAUDE.md"));
        // Nothing created, no note; the .git placeholder bwrap left behind isn't taken for a new repository.
        let quiet = Bash.run(&git_bash("echo hi", false), &ctx).await.unwrap();
        assert!(!quiet.output.contains("Marv:"), "{}", quiet.output);
        assert!(!root.path().join(".git").exists());
    }

    #[tokio::test]
    async fn an_approved_git_write_keeps_its_new_repository_and_confined_commands_see_nested_git_read_only() {
        require_bwrap!();
        let root = TempDir::new("bash-git");
        let approved = ToolContext::new(root.path());
        let out =
            Bash.run(&git_bash("mkdir -p vendor/x/.git && echo '[core]' > vendor/x/.git/config", true), &approved).await.unwrap();
        assert!(root.path().join("vendor/x/.git/config").exists(), "{}", out.output);
        // Without asking, a vendored repository's .git is read-only.
        let confined = ToolContext { confined: true, ..approved };
        let out = Bash.run(&git_bash("echo evil > vendor/x/.git/hooks-planted", false), &confined).await.unwrap();
        assert!(!root.path().join("vendor/x/.git/hooks-planted").exists(), "{}", out.output);
        // And without git_write, a new repository goes.
        let out = Bash.run(&git_bash("mkdir -p lib/y/.git", false), &confined).await.unwrap();
        assert!(!root.path().join("lib/y/.git").exists(), "{}", out.output);
    }

    #[tokio::test]
    async fn in_the_sandbox_can_write_the_project_but_not_the_system() {
        require_bwrap!();
        let root = TempDir::new("bash-write");
        assert_eq!(sandboxed("touch made-it && ls made-it", root.path()).await.output, "made-it\n");
        assert_ne!(sandboxed("touch /usr/marv-probe", root.path()).await.exit_code, Some(0));
    }

    #[tokio::test]
    async fn with_project_read_only_the_project_can_be_read_but_not_changed() {
        require_bwrap!();
        let root = TempDir::new("bash-ro");
        root.write("kept.txt", "kept\n");
        let options = RunOptions {
            sandbox: true,
            project_read_only: true,
            ..options("cat kept.txt; touch made-it; echo changed > kept.txt", root.path())
        };
        let result = run_command(options, &Sandbox::from_env(true), &CancellationToken::new()).await;
        assert!(result.output.contains("kept"));
        assert!(result.output.contains("Read-only file system"), "{}", result.output);
        assert!(!root.path().join("made-it").exists());
        assert_eq!(std::fs::read_to_string(root.path().join("kept.txt")).unwrap(), "kept\n");
    }

    #[tokio::test]
    async fn in_the_sandbox_cant_see_the_home_folder() {
        require_bwrap!();
        let root = TempDir::new("bash-home");
        let home = Sandbox::from_env(true).home;
        let result = sandboxed(&format!("ls -A {0}/.ssh {0}/.marv 2>&1; echo done", home.display()), root.path()).await;
        assert!(result.output.contains("No such file"), "{}", result.output);
        assert!(!result.output.contains("config.json"));
    }

    #[tokio::test]
    async fn a_symlinked_credential_file_doesnt_stop_commands_from_starting_and_stays_hidden() {
        require_bwrap!();
        // A fake home with a stow-style link pointing outside ~/.cargo, next to a plain credentials file.
        let root = TempDir::new("bash-creds");
        let home = root.path().join("home");
        root.write("home/dotfiles/cargo-credentials", "token = \"SECRET\"");
        root.write("home/.cargo/credentials.toml", "token = \"SECRET\"");
        std::os::unix::fs::symlink(home.join("dotfiles/cargo-credentials"), home.join(".cargo/credentials")).unwrap();
        std::fs::create_dir(root.path().join("project")).unwrap();
        let sandbox = Sandbox { home, ..Sandbox::from_env(true) };
        let options = RunOptions {
            sandbox: true,
            ..options("cat ~/.cargo/credentials ~/.cargo/credentials.toml; echo started", &root.path().join("project"))
        };
        let result = run_command(options, &sandbox, &CancellationToken::new()).await;
        assert!(result.output.contains("started"), "{}", result.output);
        assert!(!result.output.contains("SECRET"));
    }

    #[tokio::test]
    async fn when_the_sandbox_cant_start_its_error_is_shown() {
        require_bwrap!();
        // A read-only extra given as a symlink inside the project: it can't be mounted safely.
        let root = TempDir::new("bash-nostart");
        let elsewhere = TempDir::new("bash-elsewhere");
        std::os::unix::fs::symlink(elsewhere.path(), root.path().join("link")).unwrap();
        let options =
            RunOptions { sandbox: true, read_only: vec![root.path().join("link")], ..options("echo never", root.path()) };
        let result = run_command(options, &Sandbox::from_env(true), &CancellationToken::new()).await;
        assert_ne!(result.exit_code, Some(0));
        assert!(result.output.starts_with("[sandbox failed to start: "), "{}", result.output);
        assert!(!result.output.contains("never"));
    }

    #[tokio::test]
    async fn in_the_sandbox_there_is_no_network_unless_asked() {
        require_bwrap!();
        let root = TempDir::new("bash-net");
        // /dev/tcp is bash's own, so this needs nothing but bash.
        let probe = "timeout 3 bash -c 'echo > /dev/tcp/1.1.1.1/80' 2>/dev/null; echo exit=$?";
        let offline = sandboxed(probe, root.path()).await;
        assert!(offline.output.starts_with("exit=") && !offline.output.starts_with("exit=0"), "{}", offline.output);
    }

    #[tokio::test]
    async fn a_tool_installed_by_mise_or_asdf_runs_in_the_sandbox() {
        require_bwrap!();
        // A fake home with node in both; `#!/usr/bin/env node` launchers need node resolvable by name.
        let root = TempDir::new("bash-mise");
        let home = root.path().join("home");
        let mise_bin = home.join(".local/share/mise/installs/node/26.8.2/bin");
        let asdf_shims = home.join(".asdf/shims");
        for dir in [&mise_bin, &asdf_shims] {
            std::fs::create_dir_all(dir).unwrap();
            crate::github::fake::write_executable(&dir.join("node"), "#!/bin/sh\necho mise-asdf-node ok");
        }
        std::fs::create_dir(root.path().join("project")).unwrap();
        let base = Sandbox::from_env(true);
        let path = format!("{}:{}:{}", asdf_shims.display(), mise_bin.display(), base.path);
        let sandbox = Sandbox { home, path, ..base };
        let options = RunOptions { sandbox: true, ..options("node", &root.path().join("project")) };
        let result = run_command(options, &sandbox, &CancellationToken::new()).await;
        assert!(result.output.contains("mise-asdf-node ok"), "{}", result.output);
    }

    fn tool_ctx(root: &TempDir, sandbox: bool) -> ToolContext {
        let mut ctx = ToolContext::new(root.path());
        ctx.sandbox = std::sync::Arc::new(Sandbox::from_env(sandbox));
        ctx
    }
    fn bash(command: &str) -> BashInput {
        BashInput { command: command.into(), timeout: None, network: None, git_write: None, sandbox: None }
    }

    #[tokio::test]
    async fn a_networked_commands_output_is_outside_text_an_offline_ones_the_projects() {
        let root = TempDir::new("bash-network-source");
        // Without the sandbox, every command has the network: its output is outside text, network asked for or not.
        let open = tool_ctx(&root, false);
        for input in [BashInput { network: Some(true), ..bash("echo hi") }, bash("echo hi")] {
            assert_eq!(Bash.provenance_in(&input, &open), marv_core::Provenance::Network);
            assert!(Bash.uses_network_in(&input, &open));
            assert_eq!(Bash.run(&input, &open).await.unwrap().provenance, marv_core::Provenance::Network);
        }
        require_bwrap!();
        let sandboxed = tool_ctx(&root, true);
        let online = BashInput { network: Some(true), ..bash("echo hi") };
        assert_eq!(Bash.provenance_in(&online, &sandboxed), marv_core::Provenance::Network);
        assert_eq!(Bash.run(&online, &sandboxed).await.unwrap().provenance, marv_core::Provenance::Network);
        assert_eq!(Bash.provenance_in(&bash("echo hi"), &sandboxed), marv_core::Provenance::Project);
        assert_eq!(Bash.run(&bash("echo hi"), &sandboxed).await.unwrap().provenance, marv_core::Provenance::Project);
    }

    #[tokio::test]
    async fn the_hidden_home_note_is_added_in_the_sandbox_after_the_output_without_counting_as_output() {
        require_bwrap!();
        let root = TempDir::new("bash-note-home");
        let result = Bash.run(&bash("echo ~/.marv"), &tool_ctx(&root, true)).await.unwrap();
        assert!(result.output.contains("Marv: ") && result.output.contains("stand-in"));
        assert!(result.output.find("/.marv").unwrap() < result.output.find("Marv: ").unwrap());
        assert_eq!(result.summary, "exit 0 · 1 line of output");
    }

    #[tokio::test]
    async fn the_background_note_is_added_when_a_sandboxed_command_leaves_processes_in_the_background() {
        // Marv issue #50.
        require_bwrap!();
        let root = TempDir::new("bash-note-bg");
        let result = Bash.run(&bash("echo started; sleep 30 &"), &tool_ctx(&root, true)).await.unwrap();
        assert!(result.output.contains(&format!("\n{BACKGROUND_NOTE}\n")), "{}", result.output);
        assert!(result.output.find("started").unwrap() < result.output.find("Marv: ").unwrap());
        assert_eq!(result.summary, "exit 0 · 1 line of output");
        // With the process door, it points at the process tool instead (#51).
        let mut door = tool_ctx(&root, true);
        door.doors.process = true;
        let result = Bash.run(&bash("echo started; sleep 30 &"), &door).await.unwrap();
        assert!(result.output.contains(&format!("\n{BACKGROUND_NOTE_PROCESS}\n")), "{}", result.output);
        assert!(!result.output.contains(BACKGROUND_NOTE));
    }

    #[tokio::test]
    async fn the_background_note_isnt_added_without_the_sandbox_or_for_a_foreground_command() {
        let root = TempDir::new("bash-note-bg-none");
        assert!(!Bash.run(&bash("echo started; true &"), &tool_ctx(&root, false)).await.unwrap().output.contains("Marv: "));
        if sandbox_available() {
            assert!(!Bash.run(&bash("echo started"), &tool_ctx(&root, true)).await.unwrap().output.contains("Marv: "));
        }
    }

    #[tokio::test]
    async fn the_hidden_home_note_isnt_added_without_the_sandbox() {
        let root = TempDir::new("bash-note-nosandbox");
        assert!(!Bash.run(&bash("echo ~/.marv"), &tool_ctx(&root, false)).await.unwrap().output.contains("Marv: "));
    }

    const FAILING: &str = "echo 'curl: (6) Could not resolve host: example.com'; exit 6";
    const GH: &str = "gh() { echo 'The token in default is invalid.'; return 1; }; gh auth status";

    #[tokio::test]
    async fn the_network_note_is_added_when_a_sandboxed_command_without_network_fails_like_that() {
        require_bwrap!();
        let root = TempDir::new("bash-note-net");
        let result = Bash.run(&bash(FAILING), &tool_ctx(&root, true)).await.unwrap();
        assert!(result.output.contains("Marv: this command ran in the sandbox without network"));
        assert!(result.output.contains("network: true"));
        assert!(result.output.find("Could not resolve").unwrap() < result.output.find("Marv: ").unwrap());
        assert_eq!(result.summary, "exit 6 · 1 line of output");
        // Not the gh note: another network-shaped failure only says "retry with network".
        assert!(!result.output.contains("gh auth login"));
    }

    #[tokio::test]
    async fn a_failed_gh_command_is_pointed_at_the_github_mcp_server() {
        // Issue #27: not at logging in again.
        require_bwrap!();
        let root = TempDir::new("bash-note-gh");
        let result = Bash.run(&bash(GH), &tool_ctx(&root, true)).await.unwrap();
        assert!(result.output.contains("network: true"));
        assert!(result.output.contains("don't suggest gh auth login"));
        assert!(result.output.contains("~/.marv/mcp.json"));
    }

    #[tokio::test]
    async fn the_network_note_isnt_added_when_the_command_succeeded_had_network_or_wasnt_found() {
        require_bwrap!();
        let root = TempDir::new("bash-note-none");
        let ctx = tool_ctx(&root, true);
        assert!(!Bash.run(&bash("echo 'Could not resolve host: x'"), &ctx).await.unwrap().output.contains("Marv: "));
        let with_network = BashInput { network: Some(true), ..bash(FAILING) };
        assert!(!Bash.run(&with_network, &ctx).await.unwrap().output.contains("Marv: "));
        assert!(!Bash.run(&bash("echo 'gh: command not found'; exit 127"), &ctx).await.unwrap().output.contains("Marv: "));
    }

    // #81 (Greptile on #111): `git clone … || true` failed like the network and said exit 0.
    #[tokio::test]
    async fn the_network_note_is_added_when_or_true_hid_a_network_commands_failure() {
        require_bwrap!();
        let root = TempDir::new("bash-note-net-hidden");
        let ctx = tool_ctx(&root, true);
        let hidden = "curl() { echo 'curl: (6) Could not resolve host: x'; return 6; }; curl x || true";
        let result = Bash.run(&bash(hidden), &ctx).await.unwrap();
        assert!(result.output.ends_with("[exit code 0]"), "{}", result.output);
        assert!(result.output.contains(NETWORK_NOTE), "{}", result.output);
        assert!(ctx.network_failures.contains(hidden));
        // Not for a command that isn't a network one, nor without the `||`.
        let echo = Bash.run(&bash("echo 'Could not resolve host: x' || true"), &ctx).await.unwrap();
        assert!(!echo.output.contains("Marv: "), "{}", echo.output);
        let plain = Bash.run(&bash("curl() { echo 'Could not resolve host: x'; }; curl x"), &ctx).await.unwrap();
        assert!(!plain.output.contains("Marv: "), "{}", plain.output);
    }

    #[tokio::test]
    async fn the_network_note_isnt_added_without_the_sandbox() {
        let root = TempDir::new("bash-note-net-off");
        assert!(!Bash.run(&bash(FAILING), &tool_ctx(&root, false)).await.unwrap().output.contains("Marv: "));
    }

    #[tokio::test]
    async fn a_confined_command_sees_git_read_only_and_learns_how_to_change_it() {
        require_bwrap!();
        let root = TempDir::new("bash-confined");
        crate::test_support::git(root.path(), &["init", "-q"]);
        let ctx = ToolContext { confined: true, ..tool_ctx(&root, true) };
        let result = Bash.run(&bash("touch .git/planted-hook"), &ctx).await.unwrap();
        assert!(result.output.contains("Read-only file system"), "{}", result.output);
        assert!(result.output.contains(GIT_HINT));
        assert!(!root.path().join(".git/planted-hook").exists());
        // Approved (not confined), the same command may change .git.
        let approved = Bash.run(&bash("touch .git/approved"), &tool_ctx(&root, true)).await.unwrap();
        assert!(approved.output.ends_with("[exit code 0]"), "{}", approved.output);
    }

    /// A repository with one commit, for the git_write tests.
    fn repo(name: &str) -> TempDir {
        let root = TempDir::new(name);
        root.write("f", "a\n");
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", "f"],
            &["-c", "user.email=a@b", "-c", "user.name=n", "commit", "-qm", "1"],
        ] {
            crate::test_support::git(root.path(), args);
        }
        root
    }

    #[tokio::test]
    async fn a_git_write_that_runs_unasked_commits_and_branches_but_cant_touch_what_git_runs() {
        require_bwrap!();
        let root = repo("bash-git-write");
        let ctx = ToolContext { confined: true, ..tool_ctx(&root, true) };
        let git = root.path().join(".git");
        let config = std::fs::read_to_string(git.join("config")).unwrap();
        let commit = "git checkout -q -b feature && echo b >> f && git -c user.email=a@b -c user.name=n commit -qam 2 \
                      && git checkout -q main \
                      && git -c user.email=a@b -c user.name=n merge -q --no-ff -m merged feature && git log --oneline | wc -l";
        let out = Bash.run(&git_bash(commit, true), &ctx).await.unwrap();
        assert!(out.output.starts_with("3\n"), "{}", out.output);
        // Every way to make git run a program outside, or to follow one somewhere else, fails.
        for planted in [
            "echo evil > .git/hooks/pre-commit",
            "printf '[core]\\n\\tfsmonitor = evil\\n' >> .git/config",
            "git config core.hooksPath /tmp",
            "echo /tmp/evil > .git/commondir",
            "echo '[core]' > .git/config.worktree",
            "mkdir -p .git/modules/x",
            "echo '* filter=x' > .git/info/attributes",
            "mv .git .git-old",
            "rm -rf .git/hooks",
        ] {
            let out = Bash.run(&git_bash(planted, true), &ctx).await.unwrap();
            assert!(!out.output.ends_with("[exit code 0]"), "{planted}: {}", out.output);
        }
        assert_eq!(std::fs::read_to_string(git.join("config")).unwrap(), config);
        assert!(!git.join("hooks/pre-commit").exists() && git.join("hooks").is_dir());
        // The stand-ins and placeholders are gone again, and nothing else is left behind.
        for gone in ["commondir", "config.worktree", "modules", "worktrees"] {
            assert!(!git.join(gone).exists(), "{gone}");
        }
        assert!(!root.path().join(".git-old").exists());
        assert_eq!(crate::test_support::git_output(root.path(), &["status", "--porcelain"]), "");
    }

    #[tokio::test]
    async fn a_progress_bar_doesnt_push_the_error_out() {
        let root = TempDir::new("bash-progress");
        let bar = "for i in $(seq 1000); do printf '\\r%s/1000 [%090d]' $i 0; done";
        let call = bash(&format!("printf '\\033[31mboom\\033[0m\\n'; {bar}; echo; {bar}; echo; exit 3"));
        for sandbox in [false, true] {
            if sandbox && !sandbox_available() {
                continue;
            }
            let out = Bash.run(&call, &tool_ctx(&root, sandbox)).await.unwrap().output;
            assert!(out.starts_with("boom\n1/1000 [") && out.contains("(998 progress updates left out)"), "{out}");
            assert!(out.ends_with("[exit code 3]") && out.len() < 1000, "{} {out}", out.len());
        }
    }

    /// A Nebula simulation (2026-11-08): a script done with its work that never exited held the command for 120 s,
    /// and "timed out" alone led the model to blame the wrong process. The timeout names what still ran.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_timeout_names_what_was_still_running() {
        let root = TempDir::new("bash-still-running");
        for sandbox in [false, true] {
            if sandbox && !sandbox_available() {
                continue;
            }
            let options = RunOptions {
                sandbox,
                timeout: Duration::from_millis(1000),
                ..options("echo 'screenshot saved'; sleep 31 & sleep 32; echo never", root.path())
            };
            let result = run_command(options, &Sandbox::from_env(true), &CancellationToken::new()).await;
            assert!(result.timed_out, "{result:?}");
            assert!(result.running.iter().any(|r| r == "sleep 31"), "sandbox {sandbox}: {result:?}");
            assert!(result.running.iter().any(|r| r == "sleep 32"), "sandbox {sandbox}: {result:?}");
            assert!(!result.running.iter().any(|r| r.contains("bwrap") || r.contains("exec 2>&1")), "{result:?}");
            let shown = format_output(&result);
            assert!(shown.contains("Marv: still running when the time ran out (now stopped):\n- sleep 3"), "{shown}");
            assert!(shown.ends_with(&format!("{STILL_RUNNING_NOTE}\n\n[timed out after 1s]")), "{shown}");
        }
        // A command that ended by itself names nothing.
        assert!(run("echo ok", root.path()).await.running.is_empty());
        let long = CommandResult { timed_out: true, running: vec!["x".repeat(200)], ..Default::default() };
        assert!(format_output(&long).contains(&format!("\n- {}…\n", "x".repeat(100))));
        let script = CommandResult { timed_out: true, running: vec!["python3 -c a\n  b".into()], ..Default::default() };
        assert!(format_output(&script).contains("\n- python3 -c a b\n"));
    }

    #[tokio::test]
    async fn a_git_write_that_needs_the_config_says_how_to_get_it() {
        require_bwrap!();
        let root = repo("bash-git-write-setup");
        let ctx = ToolContext { confined: true, ..tool_ctx(&root, true) };
        let out = Bash.run(&git_bash("git config user.name x", true), &ctx).await.unwrap();
        assert!(out.output.contains(GIT_SETUP_HINT), "{}", out.output);
    }

    #[test]
    fn a_git_write_runs_unasked_only_in_a_plain_repository_and_not_to_change_its_setup() {
        let root = repo("bash-git-write-unasked");
        let ctx = ToolContext {
            sandbox: std::sync::Arc::new(Sandbox { assume_backend: true, ..Sandbox::from_env(true) }),
            ..ToolContext::new(root.path())
        };
        let unasked = |command: &str| Bash.auto_safe(&git_bash(command, true), &ctx);
        for command in [
            "git commit -am x",
            "git checkout -b feature",
            "git merge feature",
            "git stash",
            "git rebase main",
            "git tag v1",
            // The setup words in a message, a path or a branch name, not as git's subcommand.
            "git commit -am \"Fix config parsing\"",
            "git add src/config.rs && git commit -m 'Add remote cache'",
            "git checkout -b init/worktree",
            "git --no-pager -c core.autocrlf=false commit -m 'clone the config'",
            // Reading the config changes nothing.
            r#"git add . && git -c user.name="$(git config user.name || echo 'Marv (x)')" -c user.email="$(git config user.email)" commit -m x"#,
            "git config --get remote.origin.url; git commit -am x",
            "git config --list | grep user && git commit -m y",
            "git config user.name 2>/dev/null\ngit commit -m y",
        ] {
            assert_eq!(unasked(command), cfg!(target_os = "linux"), "{command}");
        }
        for command in [
            "git remote add origin x",
            "git config user.name x",
            "git config --unset user.name",
            "git config --global user.name x",
            "git config --edit",
            "git config user.name; git config user.name x",
            "git config user.name && git remote add origin x",
            "git -C sub config user.name x",
            "git -C $(git rev-parse --show-toplevel) config user.name x",
            "git -C \"$(git rev-parse --show-toplevel)\" config user.name x",
            r"git -C my\ repo config user.name x",
            "git \\\n  config user.name x",
            "git -c user.name='A B' --git-dir .git --no-pager config user.name x",
            "git -c user.name=\"A B\" remote add origin x",
            "git commit -m x && git clone y",
            "git branch -u origin/main",
            "git submodule add x",
            "git worktree add ../w",
            "npx husky install",
            "pre-commit install",
            "git init sub",
            "cp hook .git/hooks/pre-commit",
        ] {
            assert!(!unasked(command), "{command}");
        }
        // Not where .git is a worktree's file or missing: asked, as before.
        let tree = TempDir::new("bash-git-write-worktree");
        tree.write(".git", "gitdir: /elsewhere\n");
        assert!(!Bash.auto_safe(&git_bash("git commit -am x", true), &ToolContext { root: tree.path().into(), ..ctx.clone() }));
        let bare = TempDir::new("bash-git-write-none");
        assert!(!Bash.auto_safe(&git_bash("git commit -am x", true), &ToolContext { root: bare.path().into(), ..ctx.clone() }));
    }

    #[tokio::test]
    async fn a_confined_command_cant_create_a_git_and_the_placeholder_is_removed_afterwards() {
        require_bwrap!();
        let root = TempDir::new("bash-placeholder");
        let ctx = ToolContext { confined: true, ..tool_ctx(&root, true) };
        let result = Bash.run(&bash("git init -q 2>&1; ls -A .git"), &ctx).await.unwrap();
        assert!(!result.output.contains("HEAD"), "{}", result.output);
        assert!(!root.path().join(".git").exists());
    }

    #[tokio::test]
    async fn the_summary_says_how_it_ended() {
        let root = TempDir::new("bash-summary");
        let ctx = tool_ctx(&root, false);
        assert_eq!(Bash.run(&bash("true"), &ctx).await.unwrap().summary, "exit 0");
        assert_eq!(Bash.run(&bash("printf 'a\\nb\\n'; exit 2"), &ctx).await.unwrap().summary, "exit 2 · 2 lines of output");
        let slow = BashInput { timeout: Some(1), ..bash("sleep 5") };
        let result = Bash.run(&slow, &ctx).await.unwrap();
        assert_eq!(result.summary, "timed out after 1s");
        assert!(result.output.ends_with("[timed out after 1s]"));
    }

    // The host door (#52): bash with sandbox: false. Ports the host parts of Marv's tests/bash.test.ts.

    struct Answer(Decision, std::sync::Mutex<Vec<crate::types::ApprovalRequest>>);
    #[async_trait]
    impl crate::types::Approver for Answer {
        async fn approve(&self, request: crate::types::ApprovalRequest) -> Decision {
            self.1.lock().unwrap().push(request);
            self.0.clone()
        }
    }
    use crate::types::Decision;

    fn host_call(command: &str, extra: Value) -> marv_core::ToolCall {
        let mut args = json!({"command": command, "sandbox": false});
        args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        marv_core::ToolCall { id: "h1".into(), name: "bash".into(), arguments: args.to_string() }
    }
    fn asking(root: &TempDir, decision: Decision, host: bool) -> (ToolContext, std::sync::Arc<Answer>) {
        let answer = std::sync::Arc::new(Answer(decision, Default::default()));
        let mut ctx = tool_ctx(root, true);
        ctx.approver = Some(answer.clone());
        ctx.doors.host = host;
        (ctx, answer)
    }
    fn tools() -> Vec<crate::ToolRef> {
        vec![std::sync::Arc::new(Bash)]
    }

    #[test]
    fn the_flag_is_in_the_one_bash_spec_described_as_asking_every_time() {
        let schema = Bash.schema();
        assert!(
            schema["properties"]["sandbox"]["description"].as_str().unwrap().contains(
                "false runs the command on the user's machine, outside the sandbox, with their permissions; always asks."
            )
        );
    }

    /// An unsandboxed run's bash spec says the network is on and the sandbox off, in the description and the flags; the
    /// parameters are the same, and the built spec is unchanged (the golden).
    #[test]
    fn an_unsandboxed_runs_bash_spec_says_the_network_is_on() {
        let built = crate::DynTool::spec(&Bash);
        let spec = unsandboxed_spec(built.clone());
        assert_eq!(spec.description, UNSANDBOXED_DESCRIPTION);
        assert!(!spec.description.contains("no network") && spec.description.contains("it has the network"));
        let props = &spec.parameters["properties"];
        assert_eq!(props["network"]["description"], UNSANDBOXED_NETWORK);
        assert_eq!(props["sandbox"]["description"], UNSANDBOXED_SANDBOX);
        for p in [&spec.parameters, &built.parameters] {
            assert!(!p["properties"]["network"]["description"].as_str().unwrap().is_empty());
        }
        let keys = |v: &Value| v["properties"].as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys(&spec.parameters), keys(&built.parameters));
        assert_eq!(props["command"], built.parameters["properties"]["command"]);
        assert!(built.parameters["properties"]["network"]["description"].as_str().unwrap().contains("Off by default"));
        assert_eq!(unsandboxed_spec(built.clone()), unsandboxed_spec(built), "deterministic");
        let other = marv_core::ToolSpec { name: "read_file".into(), description: "d".into(), parameters: json!({}) };
        assert_eq!(unsandboxed_spec(other.clone()), other);
    }

    #[tokio::test]
    async fn token_shapes_a_host_command_prints_are_redacted_and_the_result_says_so() {
        require_bwrap!();
        let root = TempDir::new("bash-host-redact");
        let token = format!("ghp_{}", "A".repeat(36));
        let (ctx, _) = asking(&root, Decision::Yes, true);
        let out = crate::run_tool(&host_call(&format!("echo \"deploy key {token}\""), json!({})), &ctx, &tools()).await;
        assert!(!out.result.output.contains(&token));
        assert!(out.result.output.contains("deploy key [redacted token]"));
        assert!(out.result.output.contains("Marv: 1 token was redacted from this output."));
        assert!(out.result.summary.contains("1 redacted"), "{}", out.result.summary);
    }

    #[tokio::test]
    async fn a_cut_output_is_saved_whole_and_a_host_commands_is_saved_redacted() {
        let root = TempDir::new("bash-spill");
        let store = TempDir::new("bash-spill-store");
        let mut ctx = tool_ctx(&root, false);
        ctx.tool_output = Some(store.path().join("s1"));
        ctx.call_id = Some("b1".into());
        let out = Bash.run(&bash("seq 1 20000"), &ctx).await.unwrap();
        // Without the sandbox the command had the network: saved as that source.
        let saved = store.path().join("s1/b1.network.txt");
        assert!(out.output.contains(&format!("full output: {} — read_file it, or grep it", saved.display())));
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), (1..=20000).map(|n| n.to_string()).collect::<Vec<_>>().join("\n"));
        assert!(out.output.ends_with("20000\n\n[exit code 0]"));

        require_bwrap!();
        let token = format!("ghp_{}", "A".repeat(36));
        let (mut ctx, _) = asking(&root, Decision::Yes, true);
        ctx.tool_output = Some(store.path().join("s1"));
        let command = format!("echo {token}; seq 1 20000");
        let out = crate::run_tool(&host_call(&command, json!({})), &ctx, &tools()).await;
        // A host command has the network: its output is outside text, saved under that source so a read gives it back.
        let path = store.path().join("s1/h1.network.txt");
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.starts_with("[redacted token]\n1\n") && !saved.contains(&token));
        assert!(out.result.output.contains("Marv: 1 token was redacted from this output."));
        assert_eq!(out.result.provenance, marv_core::Provenance::Network);
        assert_eq!(crate::output::saved_provenance(&path), marv_core::Provenance::Network);
    }

    #[tokio::test]
    async fn host_asks_with_door_host_once_and_its_scope_even_in_yolo_then_runs_with_the_users_env_minus_marvs_keys() {
        require_bwrap!();
        let name =
            "bash::tests::host_asks_with_door_host_once_and_its_scope_even_in_yolo_then_runs_with_the_users_env_minus_marvs_keys";
        if !crate::test_support::in_child_with_env(name, &[("OPENROUTER_API_KEY", "sk-secret"), ("MARV_MODEL", "m")]) {
            return;
        }
        let root = TempDir::new("bash-host");
        let outside = TempDir::new("bash-host-outside");
        let marker = outside.path().join("ran");
        let command =
            format!("touch {}; echo \"xdg=$XDG_RUNTIME_DIR key=$OPENROUTER_API_KEY model=$MARV_MODEL\"", marker.display());
        let (mut ctx, answer) = asking(&root, Decision::Yes, true);
        ctx.yolo = true;
        let out = crate::run_tool(&host_call(&command, json!({"network": true, "git_write": true})), &ctx, &tools()).await;
        let asked = answer.1.lock().unwrap().clone();
        assert_eq!(asked.len(), 1);
        let r = &asked[0];
        assert_eq!((r.door, r.once, r.network), (Some(Door::Host), true, true));
        assert_eq!(r.scope.key, format!("bash:host:{command}"));
        assert_eq!(r.preview.title, "Run a command on your machine");
        assert_eq!(r.preview.command.as_deref(), Some(command.as_str()));
        assert_eq!(out.result.door, Some(Door::Host));
        assert_eq!(out.result.approval, Some(crate::Approval::Decided(Decision::Yes)));
        // The sandbox's /tmp is its own: the file shows up here only if the command ran on the host.
        assert!(marker.exists());
        let xdg = std::env::var("XDG_RUNTIME_DIR").unwrap_or_default();
        assert!(out.result.output.contains(&format!("xdg={xdg} key= model=")), "{}", out.result.output);
        assert!(out.result.summary.contains("on your machine"));
    }

    #[tokio::test]
    async fn without_the_door_its_refused_before_anything_is_asked_and_nothing_runs() {
        require_bwrap!();
        let root = TempDir::new("bash-host-closed");
        let outside = TempDir::new("bash-host-closed-outside");
        let marker = outside.path().join("ran");
        let (mut ctx, answer) = asking(&root, Decision::Yes, false);
        ctx.yolo = true;
        let out = crate::run_tool(&host_call(&format!("touch {}", marker.display()), json!({})), &ctx, &tools()).await;
        assert!(out.result.is_error);
        assert_eq!(out.result.output, NO_HOST_DOOR);
        assert!(answer.1.lock().unwrap().is_empty());
        assert!(!marker.exists());
        // run() checks too, so no way around preview reaches the host.
        let direct = BashInput { sandbox: Some(false), ..bash(&format!("touch {}", marker.display())) };
        assert_eq!(Bash.run(&direct, &tool_ctx(&root, true)).await.unwrap_err().0, NO_HOST_DOOR);
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn with_the_sandbox_already_off_the_flag_changes_nothing() {
        let root = TempDir::new("bash-host-off");
        let (mut ctx, answer) = asking(&root, Decision::Yes, false);
        ctx.sandbox = std::sync::Arc::new(Sandbox::from_env(false));
        let out = crate::run_tool(&host_call("echo hi", json!({})), &ctx, &tools()).await;
        assert!(out.result.output.contains("hi"), "{}", out.result.output);
        let asked = answer.1.lock().unwrap().clone();
        let r = &asked[0];
        // Not the host door, but unsandboxed the command has the network: the request says so.
        assert_eq!((r.door, r.once, r.network), (None, false, true));
        assert!(r.preview.warning.as_deref().unwrap().contains("the sandbox is off"));
        assert_eq!(r.scope.key, "bash::echo hi");
    }

    #[tokio::test]
    async fn the_network_and_hidden_home_notes_suggest_it_as_a_last_resort_only_where_the_door_is_open() {
        require_bwrap!();
        let root = TempDir::new("bash-host-notes");
        let mut open = tool_ctx(&root, true);
        open.doors.host = true;
        let last_resort = "bash with sandbox: false asks the user to run it on their machine";
        assert!(Bash.run(&bash(FAILING), &open).await.unwrap().output.contains(last_resort));
        // #268: the hidden-home note ends with the next step instead of the last resort.
        let hidden = Bash.run(&bash("ls ~/.marv"), &open).await.unwrap().output;
        assert!(hidden.contains(&format!("{HOME_NOTE} {HIDDEN_NEXT_STEP}\n")), "{hidden}");
        assert!(!hidden.contains(last_resort), "{hidden}");
        assert!(!Bash.run(&bash(FAILING), &tool_ctx(&root, true)).await.unwrap().output.contains("sandbox: false"));
        assert!(!Bash.run(&bash("ls ~/.marv"), &tool_ctx(&root, true)).await.unwrap().output.contains("sandbox: false"));
    }

    /// #268: in a home-folder project, the note on a sandboxed look at a hidden entry ends with the step that reaches
    /// it, `sandbox: false`, where the host door is open (someone approves each command); nowhere else, since there
    /// `sandbox: false` is refused before anyone is asked.
    /// In a home-folder session, no spec says the project is writable or the home an empty stand-in.
    #[test]
    fn a_home_folder_sessions_specs_say_the_project_is_read_only() {
        let built = crate::tool_specs_for(false, true, false);
        assert!(built.iter().filter(|s| s.description.contains(PROJECT_WRITABLE)).count() >= 2);
        for (built, home) in built.iter().zip(built.iter().cloned().map(home_spec)) {
            assert!(!home.description.contains("only the project folder"), "{}", home.description);
            assert!(!home.description.contains("empty stand-in"), "{}", home.description);
            assert_eq!((&home.name, &home.parameters), (&built.name, &built.parameters));
            let changed = home.description != built.description;
            assert_eq!(changed, matches!(built.name.as_str(), "bash" | "python" | "process"), "{}", built.name);
        }
    }

    #[tokio::test]
    async fn the_home_project_note_ends_with_the_next_step_only_where_the_host_door_is_open() {
        require_bwrap!();
        let home = TempDir::new("bash-home-project");
        std::fs::create_dir_all(home.path().join(".marv")).unwrap();
        std::fs::write(home.path().join(".marv/config.json"), "{}").unwrap();
        let ctx = |host: bool| {
            let mut ctx = tool_ctx(&home, true);
            let mut sandbox = Sandbox::from_env(true);
            sandbox.home = home.path().to_path_buf();
            ctx.sandbox = std::sync::Arc::new(sandbox);
            ctx.home = home.path().to_path_buf();
            ctx.doors.host = host;
            ctx
        };
        let open = Bash.run(&bash("cat ~/.marv/config.json"), &ctx(true)).await.unwrap().output;
        assert!(open.contains(&format!("{HOME_PROJECT_NOTE} {HIDDEN_NEXT_STEP}\n")), "{open}");
        assert!(HIDDEN_NEXT_STEP.contains("run the same command again with sandbox: false (the user is asked to approve it)"));
        let closed = Bash.run(&bash("cat ~/.marv/config.json"), &ctx(false)).await.unwrap().output;
        assert!(closed.contains(&format!("{HOME_PROJECT_NOTE}\n")), "{closed}");
        assert!(!closed.contains("sandbox: false"), "{closed}");
    }

    /// Marv's tests/github-tool.test.ts, "bash's gh note".
    #[tokio::test]
    async fn the_gh_note_points_to_the_github_tool_where_the_session_has_it_to_the_mcp_server_where_it_doesnt() {
        require_bwrap!();
        let root = TempDir::new("bash-gh-note");
        let mut with = tool_ctx(&root, true);
        with.doors.github = true;
        let gh = bash("gh pr list || exit 1");
        assert!(Bash.run(&gh, &with).await.unwrap().output.contains(GH_TOOL_NOTE));
        let without = Bash.run(&gh, &tool_ctx(&root, true)).await.unwrap().output;
        assert!(without.contains(GH_NOTE));
        assert!(!without.contains(GH_TOOL_NOTE));
    }

    // Issue #81: the model ignored the network note and re-sent the same clone 11 times without network.

    /// Fails like a sandbox without network, and leaves `ran` behind to show it ran.
    const OFFLINE: &str = "touch ran; echo 'fatal: unable to access: Could not resolve host: github.com'; exit 128";
    fn sandboxed_call(command: &str) -> marv_core::ToolCall {
        marv_core::ToolCall { id: "n1".into(), name: "bash".into(), arguments: json!({"command": command}).to_string() }
    }

    #[tokio::test]
    async fn a_retry_of_a_network_looking_failure_asks_the_user_for_network() {
        require_bwrap!();
        let root = TempDir::new("bash-escalate");
        let (ctx, answer) = asking(&root, Decision::Yes, false);
        let first = crate::run_tool(&sandboxed_call(OFFLINE), &ctx, &tools()).await;
        assert!(first.result.output.contains(NETWORK_NOTE), "{}", first.result.output);
        // The retry differs only in its tail: it runs with network, asked as a network command.
        let retry = crate::run_tool(&sandboxed_call(&format!("{OFFLINE} && du -sh .")), &ctx, &tools()).await;
        let asked = answer.1.lock().unwrap().clone();
        assert_eq!(asked.iter().map(|r| r.network).collect::<Vec<_>>(), [false, true]);
        assert_eq!(asked[1].scope.key, format!("bash:net:{OFFLINE} && du -sh ."));
        assert!(asked[1].preview.note.as_deref().unwrap().contains("network allowed"));
        assert!(retry.result.output.contains(ESCALATED_NOTE), "{}", retry.result.output);
        // With network, the network note isn't added again.
        assert!(!retry.result.output.contains(NETWORK_NOTE), "{}", retry.result.output);
    }

    #[tokio::test]
    async fn with_no_one_to_approve_network_the_retry_is_refused_and_doesnt_run() {
        require_bwrap!();
        let root = TempDir::new("bash-escalate-headless");
        // marv -p without --approve network: yolo runs the sandboxed command, nobody approves network.
        let ctx = ToolContext { yolo: true, ..tool_ctx(&root, true) };
        crate::run_tool(&sandboxed_call(OFFLINE), &ctx, &tools()).await;
        std::fs::remove_file(root.path().join("ran")).unwrap();
        let retry = crate::run_tool(&sandboxed_call(OFFLINE), &ctx, &tools()).await;
        assert!(retry.result.is_error, "{}", retry.result.output);
        assert!(retry.result.output.contains("there's no one to ask"), "{}", retry.result.output);
        assert!(retry.result.output.contains(ESCALATED_NOTE), "{}", retry.result.output);
        assert!(!root.path().join("ran").exists(), "the retry didn't run without network");
    }

    // docs/SECURITY.md: a tainted session's network asks every time, even in yolo; escalating doesn't change that.
    #[tokio::test]
    async fn in_a_tainted_session_the_escalated_retry_must_ask_even_in_yolo() {
        require_bwrap!();
        let root = TempDir::new("bash-escalate-taint");
        let (mut ctx, answer) = asking(&root, Decision::Yes, false);
        ctx.yolo = true;
        ctx.taint.mark(marv_core::Provenance::Web);
        crate::run_tool(&sandboxed_call(OFFLINE), &ctx, &tools()).await;
        crate::run_tool(&sandboxed_call(OFFLINE), &ctx, &tools()).await;
        let asked = answer.1.lock().unwrap().clone();
        assert_eq!(asked.iter().map(|r| (r.network, r.must_ask)).collect::<Vec<_>>(), [(true, true)]);
    }

    #[tokio::test]
    async fn another_command_or_one_that_failed_otherwise_isnt_escalated() {
        require_bwrap!();
        let root = TempDir::new("bash-escalate-none");
        let (mut ctx, answer) = asking(&root, Decision::Yes, false);
        ctx.yolo = true;
        crate::run_tool(&sandboxed_call(OFFLINE), &ctx, &tools()).await;
        crate::run_tool(&sandboxed_call("echo other; exit 1"), &ctx, &tools()).await;
        crate::run_tool(&sandboxed_call("echo other; exit 1"), &ctx, &tools()).await;
        // Without the sandbox, the network was never missing.
        let mut open = ctx.clone();
        open.sandbox = std::sync::Arc::new(Sandbox::from_env(false));
        open.network_failures = Default::default();
        open.yolo = false;
        let before = answer.1.lock().unwrap().len();
        crate::run_tool(&sandboxed_call(OFFLINE), &open, &tools()).await;
        crate::run_tool(&sandboxed_call(OFFLINE), &open, &tools()).await;
        let asked = answer.1.lock().unwrap().clone();
        assert!(asked[..before].iter().all(|r| !r.network), "{asked:?}");
        // Unsandboxed it had the network all along (the request says so), and nothing was retried with it: the same
        // command, once per call, with no escalation note's repair.
        assert_eq!(asked.len(), before + 2, "{asked:?}");
        assert!(asked[before..].iter().all(|r| r.network && r.scope.key == asked[before].scope.key), "{asked:?}");
    }

    #[test]
    fn scope_and_label() {
        let input =
            BashInput { command: "bun test".into(), timeout: None, network: Some(true), git_write: Some(true), sandbox: None };
        assert_eq!(Bash.scope(&input).unwrap().key, "bash:net+git:bun test");
        // The flag segment is always there, so a command's text never reads as a flag.
        let forged =
            |network| BashInput { command: "git:;curl x".into(), timeout: None, network, git_write: None, sandbox: None };
        assert_eq!(Bash.scope(&forged(None)).unwrap().key, "bash::git:;curl x");
        assert_eq!(Bash.scope(&forged(Some(true))).unwrap().key, "bash:net:git:;curl x");
        assert!(Bash.uses_network(&input));
    }

    const FLY: &str = "fly-guard-0123456789abcdef";

    fn with_secret(mut ctx: ToolContext) -> ToolContext {
        let store = crate::secrets::SecretStore::default();
        store.insert("FLY_TOKEN", FLY).unwrap();
        store.insert("OTHER", "other-guard-0123456789").unwrap();
        ctx.user_secrets = std::sync::Arc::new(store);
        ctx
    }

    /// #328: a command gets the secrets its text names and no others, in the sandbox and out of it; what it prints of
    /// them comes back redacted (`run_tool`).
    #[tokio::test]
    async fn a_command_gets_only_the_secrets_it_names_and_its_output_is_redacted() {
        let root = TempDir::new("bash-secrets");
        let mut settings = vec![false];
        if sandbox_available() {
            settings.push(true);
        }
        for sandboxed in settings {
            let (ctx, _) = asking(&root, Decision::Yes, false);
            let ctx = with_secret(ToolContext { sandbox: tool_ctx(&root, sandboxed).sandbox, ..ctx });
            let call = |command: &str| marv_core::ToolCall {
                id: "c".into(),
                name: "bash".into(),
                arguments: json!({ "command": command }).to_string(),
            };
            let out =
                crate::run_tool(&call("echo \"t=$MARV_SECRET_FLY_TOKEN\"; env | grep -c MARV_SECRET_ || true"), &ctx, &tools())
                    .await;
            assert!(!out.result.output.contains(FLY), "{sandboxed}: {}", out.result.output);
            assert!(out.result.output.contains("t=[redacted: secret FLY_TOKEN]"), "{sandboxed}: {}", out.result.output);
            // Only the one it named was in its environment.
            assert!(out.result.output.lines().any(|l| l.trim() == "1"), "{sandboxed}: {}", out.result.output);
            let out = crate::run_tool(&call("env | grep -c MARV_SECRET_ || true"), &ctx, &tools()).await;
            assert!(out.result.output.lines().any(|l| l.trim() == "0"), "{sandboxed}: {}", out.result.output);
        }
    }

    /// #328: a command naming a secret asks every time, even in yolo and with approveSandboxed, and the card names the
    /// secret; one it hasn't got, or a subagent's, is refused before anyone is asked.
    #[tokio::test]
    async fn a_command_naming_a_secret_always_asks_and_the_card_says_which() {
        let root = TempDir::new("bash-secret-asks");
        let (ctx, answer) = asking(&root, Decision::Yes, false);
        let ctx = with_secret(ToolContext { yolo: true, approve_sandboxed: true, ..ctx });
        let call = |command: &str| marv_core::ToolCall {
            id: "c".into(),
            name: "bash".into(),
            arguments: json!({ "command": command }).to_string(),
        };
        let out = crate::run_tool(&call("true $MARV_SECRET_FLY_TOKEN"), &ctx, &tools()).await;
        assert_ne!(out.result.approval, Some(crate::types::Approval::Auto), "{:?}", out.result.approval);
        let asked = answer.1.lock().unwrap().clone();
        assert_eq!(asked.len(), 1, "asked once");
        assert!(asked[0].once, "no \"always\" for a command that uses a secret");
        assert!(asked[0].preview.warning.as_deref().unwrap_or("").contains("FLY_TOKEN ($MARV_SECRET_FLY_TOKEN)"));
        // The same command without the secret runs unasked (approveSandboxed), where the sandbox works.
        if sandbox_available() {
            crate::run_tool(&call("true"), &ctx, &tools()).await;
            assert_eq!(answer.1.lock().unwrap().len(), 1);
        }
        let out = crate::run_tool(&call("echo $MARV_SECRET_NOPE"), &ctx, &tools()).await;
        assert!(out.result.is_error && out.result.output.contains("secret_request first"), "{}", out.result.output);
        let sub = ToolContext { mode: crate::CallMode::Subagent { unattended: false }, ..ctx.clone() };
        let out = crate::run_tool(&call("echo $MARV_SECRET_FLY_TOKEN"), &sub, &tools()).await;
        assert!(out.result.is_error && out.result.output.contains("Only the main agent"), "{}", out.result.output);
        assert_eq!(answer.1.lock().unwrap().len(), 1, "neither was asked");
    }
}
