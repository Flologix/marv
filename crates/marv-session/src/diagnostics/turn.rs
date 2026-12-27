//! The checks after a step's file changes, per turn and per session. Ports Marv's `src/diagnostics/turn.ts`.
//!
//! A [`CheckKind`] says what to run (the baseline, then a step's changed files), how to parse it, and what to tell the
//! model; a [`Checker`] holds what lasts across turns (timeouts, notices given) and makes each turn's [`TurnChecks`]:
//! - `before_change`: the baseline before the turn's first change, started (not awaited) by the edit tools' preview
//!   and awaited before writing, so it's right in yolo too. Later calls wait for the same one.
//! - `after_step`: after a step that changed files, the new problems only (counted, matched without line numbers),
//!   as a note appended as a user message from Marv; each check becomes the next baseline, so a problem is told once.
//!
//! What runs is the project's own code (its compiler, its check scripts), which a cloned repository could have
//! planted, so it runs only sandboxed with the project read-only and without network ([`sandboxed_options`]); without
//! the sandbox it doesn't run at all (said once: `Off { NoSandbox }`). 60 s per check (TypeScript 7 checks Marv's 24k
//! lines in half a second; TypeScript 5 is about ten times slower); two timeouts turn a kind off for the session. Main
//! agent only.
//!
//! Port notes: Marv's `RunCheck` took `{root, signal, timeoutMs}`; here it takes a [`CheckRun`], which also carries
//! the pass's extra read-only mounts (the `marv` binary for the project checks' runner). A runner that throws (Marv)
//! is one whose output can't be read (here): a spawn failure comes back as `[couldn't start the command: …]`.
//!
//! New in marv-rs (#187, `docs/specs/2026-10-25-lsp-checker.md` §6.1–§6.3), for the command-line checkers that keep
//! a build cache (cargo check, go vet); tsc and the project checks keep the defaults, so they behave as before:
//! - **Per-kind policy** on [`CheckKind`]: a `label` for notices, a `timeout`, whether it needs a `cache` folder
//!   ([`super::cache`]) and a `warm_up`, and after how many unreadable runs in a row it turns off
//!   (`max_unreadable`, [`MAX_UNREADABLE`] for the kinds that opt in).
//! - **The cache folder** is mounted writable for that check only, exactly the key's folder ([`CheckRun::writable`]);
//!   a key folder that isn't Marv's plain folder is refused (`CacheRefused`, said once), and nothing starts with too
//!   little free disk (`LowDisk`, said once).
//! - **The warm-up**: at the session's first change (never in a session that doesn't edit, so a read-only session
//!   never runs the project's build scripts), one background run of the baseline fills the cache, for up to
//!   [`WARM_UP_TIMEOUT`], not counted as a timeout, its output thrown away. It lasts for the session: `stop()` (a
//!   switch to off, the session's end) cancels it, the turn's Esc doesn't. A baseline due while it runs waits up to
//!   [`BASELINE_WAIT`], then the turn is `Pending`: it says nothing, and the session's first such turn says why.
//! - **The per-key lock** (`flock` on `<cache root>/<key>.lock`, outside the mount) is taken before each check and
//!   warm-up, so worktrees and sessions sharing a key never contend inside cargo, and lock waits never count as
//!   timeouts: the check's own timeout starts once it holds the lock. A baseline waits up to [`BASELINE_WAIT`] for
//!   it (then `Pending`); a step's check skips silently when another session holds it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::FutureExt;
use futures::future::BoxFuture;
use marv_agent::ToolRun;
use marv_tools::bash::{MAX_CAPTURE, RunOptions};
use tokio_util::sync::CancellationToken;

use super::Diagnostic;
use super::cache::{CheckCache, KeyLock, repo_key};
use super::tsc::format_error;

pub const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
/// Timeouts after which a session stops checking: a huge project would otherwise add a minute to every step.
pub const MAX_TIMEOUTS: u32 = 2;
/// Unreadable runs in a row after which a kind that opts in stops for the session: an output past `MAX_CAPTURE`
/// (thousands of baseline errors) would otherwise rerun a slow check on every step and never say anything.
pub const MAX_UNREADABLE: u32 = 2;
/// How long the session's warm-up run may take (its lock wait included).
pub const WARM_UP_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long a baseline waits for the warm-up, or for another session's lock, before the turn is pending.
pub const BASELINE_WAIT: Duration = Duration::from_secs(10);
/// Errors one step's joined diagnostics note may list, all kinds together (#187 §6.7; each kind lists up to
/// `tsc::MAX_REPORTED`): [`combine_checks_within`] fills the kinds in order, each keeping its count ("and 12 more").
pub const MAX_REPORTED_PER_STEP: usize = 40;
/// Errors the transcript shows (the model gets up to `MAX_REPORTED`).
const NOTICE_LINES: usize = 5;
/// The typecheck's label: its notices keep their words from before #187.
pub const TSC_LABEL: &str = "tsc";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailReason {
    Timeout,
    Unreadable,
    /// The checker's interpreter isn't in the sandbox (tsc's `node` from a hidden toolchain folder).
    MissingInterpreter,
    /// The warm-up is still filling the cache, or another session holds the key's lock: nothing was checked.
    Pending,
    /// Less free disk than the guard: nothing was started.
    LowDisk,
    /// The cache folder isn't Marv's plain folder (a symlink, someone else's): nothing was started. `tool` says why.
    CacheRefused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OffReason {
    NoSandbox,
    Timeouts,
    /// [`MAX_UNREADABLE`] unreadable runs in a row.
    Unreadable,
    /// The kind's cache folder passed its cap, and was deleted.
    CacheTooBig,
    /// Its tool isn't in the sandbox (cargo on a machine without Rust): off quietly, as the formatter skips (#187).
    NotInstalled,
}

/// How a check went, for one kind of problem `E`.
#[derive(Debug, Clone, PartialEq)]
pub enum CheckOutcome<E> {
    /// It ran. `added`: the new problems; `told`: how many of them the model's note lists (a step's kinds share one
    /// budget, so a kind can get none; the note still counts them).
    Done { ms: u64, before: usize, errors: usize, added: Vec<E>, told: usize },
    /// It couldn't tell what's new, so nothing was said. `notify`: the session's first such result.
    Failed { ms: u64, reason: FailReason, tool: Option<String>, notify: bool },
    /// No checks from here on (said once per session).
    Off { reason: OffReason },
}

/// A diagnostics checker's result (tsc's today).
pub type CheckResult = CheckOutcome<Diagnostic>;

/// A finished check command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandResult {
    pub output: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    /// Stopped by the turn's stop (Esc): not a failure.
    pub aborted: bool,
}

/// One check command to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRun {
    pub command: String,
    pub root: PathBuf,
    /// Extra paths the command may read (the pass's [`CheckPass::read_only`]).
    pub read_only: Vec<PathBuf>,
    /// The one path it may write besides its throwaway temp: the kind's cache key folder, exactly, for a kind with a
    /// cache; empty otherwise.
    pub writable: Vec<PathBuf>,
    pub timeout: Duration,
}

/// Runs a check command; tests pass a stand-in. The default is [`sandboxed`].
pub type RunCheck = Arc<dyn Fn(CheckRun, CancellationToken) -> BoxFuture<'static, CommandResult> + Send + Sync>;

/// How a check command runs: in the sandbox, the project read-only, no network, and the repository's `.git` (a
/// worktree's common one too) read-only, so a check can ask git what changed. Writable: only the run's cache key
/// folder (none for tsc). The guard test holds this to it.
pub fn sandboxed_options(run: &CheckRun) -> RunOptions {
    let mut read_only = marv_sandbox::git_guard::worktree_git(&run.root);
    read_only.extend(run.read_only.iter().cloned());
    RunOptions {
        command: run.command.clone(),
        root: run.root.clone(),
        sandbox: true,
        network: false,
        timeout: run.timeout,
        read_only,
        writable: run.writable.clone(),
        read_only_on_top: Vec::new(),
        placeholders: Vec::new(),
        project_read_only: true,
        env: None,
        forwards: Vec::new(),
        // A check's exit code is bash's own: `grep -r TODO src | wc -l` mustn't turn into a failure (#81).
        pipe_check: false,
        private_env: marv_sandbox::PrivateEnv::default(),
    }
}

/// The real runner: [`sandboxed_options`] through `marv_tools::bash::run_command`.
pub fn sandboxed() -> RunCheck {
    sandboxed_with(marv_core::permits::Gate::default())
}

/// [`sandboxed`], each command asking `permits` for its permit first.
pub fn sandboxed_with(permits: marv_core::permits::Gate) -> RunCheck {
    Arc::new(move |run: CheckRun, cancel: CancellationToken| {
        let sandbox = marv_sandbox::Sandbox { permits: permits.clone(), ..marv_sandbox::Sandbox::from_env(true) };
        async move {
            let result = marv_tools::bash::run_command(sandboxed_options(&run), &sandbox, &cancel).await;
            CommandResult {
                output: result.output,
                exit_code: result.exit_code,
                timed_out: result.timed_out,
                aborted: result.aborted,
            }
        }
        .boxed()
    })
}

/// A command at low priority (#187 §6.1): the whole of it (pipes, `&&`, redirections and all) run by `bash -c` (as
/// the bash tool runs commands: `sh` is dash on Debian and Ubuntu) under `nice -n 10` and, where the sandbox has it,
/// `ionice -c3` (Linux; both resolved inside the sandbox, never on the host). Each is probed first and left out when
/// it's refused or says anything: under Seatbelt, macOS's `nice` prints "setpriority: Operation not permitted" and
/// runs the command anyway, and that line in the output would make every check unreadable; some containers refuse
/// I/O classes. A check without priority beats no check. `env` is exported first, since the sandbox's environment is
/// built from scratch.
pub fn low_priority(env: &[(&str, String)], command: &str) -> String {
    let exports: String = env.iter().map(|(k, v)| format!("export {k}={}; ", shell_quote(v))).collect();
    let inner = shell_quote(command);
    format!(
        "{exports}marv_nice=; marv_ionice=; \
         marv_out=$(nice -n 10 true 2>&1) && [ -z \"$marv_out\" ] && marv_nice='nice -n 10'; \
         command -v ionice >/dev/null 2>&1 && marv_out=$(ionice -c3 true 2>&1) && [ -z \"$marv_out\" ] && marv_ionice='ionice -c3'; \
         exec $marv_nice $marv_ionice bash -c {inner}"
    )
}

/// `s` as one shell word.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Half the logical cores, at least one: the build jobs a checker may use, since several can run side by side.
pub fn build_jobs() -> usize {
    std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1))
}

/// Which problems a pass re-checks (the rest of the baseline stands).
pub type Covers<E> = Box<dyn Fn(&E) -> bool + Send + Sync>;

/// One pass of a check: the command, and which problems it can report (all, when `covers` is `None`).
pub struct CheckPass<E> {
    pub command: String,
    pub covers: Option<Covers<E>>,
    /// Paths outside the project the command must read, mounted read-only (the `marv` binary for the project checks).
    pub read_only: Vec<PathBuf>,
}

/// What one kind of check is. The policy methods' defaults are tsc's: 60 s, no cache, no warm-up, and unreadable
/// runs never turn it off.
pub trait CheckKind<E>: Send + Sync {
    /// Its name in notices and `/diagnostics`: "tsc", "cargo check".
    fn label(&self) -> &'static str;
    /// Its trajectory records' `source` (`None`: the typecheck's, as before #187).
    fn source(&self) -> Option<&'static str> {
        None
    }
    /// Each check's timeout, counted from when it holds its lock.
    fn timeout(&self) -> Duration {
        CHECK_TIMEOUT
    }
    /// Whether it needs a writable cache folder ([`super::cache`]), mounted for each of its runs.
    fn cache(&self) -> bool {
        false
    }
    /// Whether the session's first change starts a warm-up of its cache (only asked of a kind with a cache); `cache` is
    /// its key folder, so a kind can warm up only when that's empty.
    fn warm_up(&self, _cache: &Path) -> bool {
        false
    }
    /// After how many unreadable runs in a row it's off for the session (`None`: never).
    fn max_unreadable(&self) -> Option<u32> {
        None
    }
    /// Whether a run says its tool isn't installed in the sandbox: then the kind is off for the session, quietly (a
    /// trajectory record, no notice), since Marv never installs a toolchain. Learned from the sandboxed run, never by
    /// looking on the host.
    fn not_installed(&self, _output: &str, _exit_code: Option<i32>) -> bool {
        false
    }
    /// Whether anything can run in this project this turn (a compiler, some checks). Only looks at files.
    fn prepare(&self, root: &Path) -> bool;
    /// For a project `prepare` accepts, why this kind still can't check it, said in `/diagnostics` and nowhere else
    /// (cargo check without a `Cargo.lock`: the read-only project can't get one). Only looks at files.
    fn skip(&self, _root: &Path) -> Option<&'static str> {
        None
    }
    /// `None` = the baseline (everything); `Some(files)` = a step that changed those (project-relative). `None` back:
    /// nothing it checks could have changed, which costs nothing. `cache`: the key folder, for a kind with one.
    fn pass(&self, root: &Path, cache: Option<&Path>, changed: Option<&[String]>) -> Option<CheckPass<E>>;
    fn parse(&self, output: &str, exit_code: Option<i32>) -> Option<Vec<E>>;
    /// [`Self::parse`], for a kind whose tool names files by their absolute paths (pyright): `root` is the project
    /// the run was in, so they can be made relative (and files outside it dropped).
    fn parse_in(&self, _root: &Path, output: &str, exit_code: Option<i32>) -> Option<Vec<E>> {
        self.parse(output, exit_code)
    }
    fn missing(&self, output: &str, exit_code: Option<i32>) -> Option<String>;
    /// An interpreter the project's checker needs that the sandbox hides, found before anything runs by reading
    /// links on the host, never by running anything (a uv venv's `python` linking into the hidden
    /// `~/.local/share/uv/python`, #187 §6.5). Then nothing runs, and the session's first such turn says so.
    fn hidden(&self, _root: &Path) -> Option<String> {
        None
    }
    /// For `/diagnostics` when the sandbox found no tool: where the host has one the sandbox hides (under the home,
    /// e.g. `~/.local/bin`), found by looking at paths only, never by running it.
    fn hidden_install(&self) -> Option<String> {
        None
    }
    fn key(&self, problem: &E) -> String;
    fn note(&self, added: &[E]) -> String;
    /// [`Self::note`] listing at most `limit` problems (counting the rest), for a step whose kinds share
    /// [`MAX_REPORTED_PER_STEP`]. The default ignores the limit.
    fn note_within(&self, added: &[E], _limit: usize) -> String {
        self.note(added)
    }
}

/// The problems in `now` that `before` didn't have, matched by `key`; counted, so a second copy of an old one is new.
pub fn new_problems<E: Clone>(before: &[E], now: &[E], key: impl Fn(&E) -> String) -> Vec<E> {
    let mut left: std::collections::HashMap<String, usize> = Default::default();
    for e in before {
        *left.entry(key(e)).or_default() += 1;
    }
    now.iter()
        .filter(|e| match left.get_mut(&key(e)) {
            Some(n) if *n > 0 => {
                *n -= 1;
                false
            }
            _ => true,
        })
        .cloned()
        .collect()
}

/// Whether a tool's result changed a file (it has a diff).
fn has_diff(run: &ToolRun) -> bool {
    run.display.as_ref().and_then(|d| d.downcast_ref::<crate::runner::ToolDisplay>()).is_some_and(|d| d.diff.is_some())
}

/// The files a step's results changed, or `None` when a change doesn't say which (then everything is checked).
pub fn changed_files(runs: &[ToolRun]) -> Option<Vec<String>> {
    let mut files = Vec::new();
    for run in runs.iter().filter(|r| has_diff(r)) {
        if run.changed.is_empty() {
            return None;
        }
        files.extend(run.changed.iter().cloned());
    }
    Some(files)
}

/// What the session hands the tools (`before_change`) and the loop (`after_step`) for one turn.
#[derive(Clone)]
pub struct TurnChecks {
    pub before_change: Arc<dyn marv_tools::BeforeChange>,
    pub after_step: marv_agent::agent::AfterStep,
    /// `after_step` before its note is written, for [`combine_checks_within`] (`None`: only `after_step`).
    pub notes: Option<StepNotes>,
}

/// A step's new problems for one kind: how many, and its note listing at most the given number of them (the rest
/// counted). `None` from the note: writing it failed.
pub struct StepNote {
    pub count: usize,
    pub note: Box<dyn FnOnce(usize) -> Option<String> + Send>,
}

/// A step's [`StepNote`], or `None` when it added nothing (or nothing was checked).
pub type StepNotes = Arc<dyn Fn(Vec<ToolRun>) -> BoxFuture<'static, Option<StepNote>> + Send + Sync>;

/// Turn options: the session's sandbox setting, the turn's stop (must cancel when the turn ends, however it ends: a
/// baseline started by a declined call's preview would otherwise run on and its timeout count against the session),
/// and where status ("Checking…") and results go.
pub struct TurnOptions<E> {
    pub root: PathBuf,
    pub sandbox: bool,
    pub cancel: CancellationToken,
    pub on_status: Arc<dyn Fn(bool) + Send + Sync>,
    pub on_result: Arc<dyn Fn(CheckOutcome<E>) + Send + Sync>,
    /// The host's permits (`marv_core::permits`): each check command waits for one like the agent's commands.
    pub permits: marv_core::permits::Gate,
}

/// Locks a std mutex, through a poisoning (a panicked holder left nothing half-done here).
fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The session's warm-up: not started, running (the receiver turns true when it's done; a dropped sender is done
/// too), or done.
enum Warm {
    NotStarted,
    Running(tokio::sync::watch::Receiver<bool>),
    Done,
}

/// What lasts for the session until `stop()`: the warm-up and what cancels it.
struct Scope {
    cancel: CancellationToken,
    warm: Warm,
}

impl Scope {
    fn new() -> Self {
        Self { cancel: CancellationToken::new(), warm: Warm::NotStarted }
    }
}

/// What background tasks (the warm-up, sizing) share with their checker without keeping it alive.
#[derive(Default)]
struct Shared {
    /// Off for the session for a reason told at the next turn's first change (`CacheTooBig`) or right away
    /// (`Unreadable`).
    off: Mutex<Option<OffReason>>,
    told_off: AtomicBool,
    /// The last sizing task, for [`Checker::settle`].
    sizing: Mutex<Option<tokio::task::JoinHandle<()>>>,
    warm_ups: AtomicU32,
}

/// One per kind of check and session: survives `clear()` and `resume()`.
pub struct Checker<E> {
    pub kind: Arc<dyn CheckKind<E>>,
    /// `None`: [`sandboxed`].
    pub run: Option<RunCheck>,
    pub timeout: Duration,
    /// Whether the sandbox works here; `None`: the backend's `available()`. Tests pass a stand-in.
    pub sandbox_works: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Where a kind with a cache keeps its folder; without one, such a kind doesn't run (quietly).
    pub cache: Option<Arc<CheckCache>>,
    /// [`BASELINE_WAIT`] and [`WARM_UP_TIMEOUT`]; tests shorten them.
    pub baseline_wait: Duration,
    pub warm_up_timeout: Duration,
    timeouts: AtomicU32,
    unreadable: AtomicU32,
    told_no_sandbox: AtomicBool,
    told_unreadable: AtomicBool,
    told_pending: AtomicBool,
    told_low_disk: AtomicBool,
    shared: Arc<Shared>,
    scope: Mutex<Scope>,
}

impl<E> Drop for Checker<E> {
    /// The session is gone: so is its warm-up.
    fn drop(&mut self) {
        locked(&self.scope).cancel.cancel();
    }
}

impl<E: Clone + Send + Sync + 'static> Checker<E> {
    pub fn new(kind: Arc<dyn CheckKind<E>>, run: Option<RunCheck>) -> Self {
        Self {
            timeout: kind.timeout(),
            kind,
            run,
            sandbox_works: None,
            cache: None,
            baseline_wait: BASELINE_WAIT,
            warm_up_timeout: WARM_UP_TIMEOUT,
            timeouts: Default::default(),
            unreadable: Default::default(),
            told_no_sandbox: Default::default(),
            told_unreadable: Default::default(),
            told_pending: Default::default(),
            told_low_disk: Default::default(),
            shared: Default::default(),
            scope: Mutex::new(Scope::new()),
        }
    }

    /// Checking was turned off and on again: forget what made the session give up, and the notices given.
    pub fn reset(&self) {
        self.timeouts.store(0, Ordering::SeqCst);
        self.unreadable.store(0, Ordering::SeqCst);
        self.told_no_sandbox.store(false, Ordering::SeqCst);
        self.told_unreadable.store(false, Ordering::SeqCst);
        self.told_pending.store(false, Ordering::SeqCst);
        self.told_low_disk.store(false, Ordering::SeqCst);
        *locked(&self.shared.off) = None;
        self.shared.told_off.store(false, Ordering::SeqCst);
        self.stop();
    }

    /// Checking was turned off, or the session ends: the warm-up stops (the next first change starts a new one).
    pub fn stop(&self) {
        let mut scope = locked(&self.scope);
        scope.cancel.cancel();
        *scope = Scope::new();
    }

    /// How many warm-ups this checker started (tests, `/diagnostics`).
    pub fn warm_ups(&self) -> u32 {
        self.shared.warm_ups.load(Ordering::SeqCst)
    }

    /// Whether the warm-up is running now.
    pub fn warming(&self) -> bool {
        matches!(&locked(&self.scope).warm, Warm::Running(rx) if !*rx.borrow() && rx.has_changed().is_ok())
    }

    /// Waits for the last background sizing to finish (tests; the session never needs to).
    pub async fn settle(&self) {
        let task = locked(&self.shared.sizing).take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    /// Its state for `/diagnostics`, in a few words.
    pub fn state(&self) -> String {
        match *locked(&self.shared.off) {
            Some(OffReason::Unreadable) => return "off for this session: its output couldn't be read twice in a row".into(),
            Some(OffReason::CacheTooBig) => return "off for this session: its cache passed the size limit".into(),
            Some(OffReason::NotInstalled) => {
                return match self.kind.hidden_install() {
                    Some(at) => {
                        format!("installed at {at}, under your home, which the sandbox hides (Marv doesn't install toolchains)")
                    }
                    None => "not installed (Marv doesn't install toolchains)".into(),
                };
            }
            _ => {}
        }
        if self.timeouts.load(Ordering::SeqCst) >= MAX_TIMEOUTS {
            return "off for this session: it timed out twice".into();
        }
        if self.warming() {
            return "building its cache for this project (first run)".into();
        }
        "ready".into()
    }

    /// Its state in this project, for `/diagnostics`: why it can't check it, if it can't ([`CheckKind::skip`]).
    pub fn state_at(&self, root: &Path) -> String {
        match self.kind.prepare(root).then(|| self.kind.skip(root)).flatten() {
            Some(why) => why.into(),
            None => self.state(),
        }
    }

    /// This turn's hooks; `None` when nothing can run (no compiler, no checks, two timeouts already, a project the
    /// kind skips).
    pub fn turn(self: &Arc<Self>, options: TurnOptions<E>) -> Option<TurnChecks> {
        if self.timeouts.load(Ordering::SeqCst) >= MAX_TIMEOUTS
            || !self.kind.prepare(&options.root)
            || self.kind.skip(&options.root).is_some()
        {
            return None;
        }
        if self.kind.cache() && self.cache.is_none() {
            return None;
        }
        if let Some(reason) = *locked(&self.shared.off) {
            if self.shared.told_off.load(Ordering::SeqCst) {
                return None;
            }
            // Said at the first change, like the sandbox's notice.
            return Some(TurnChecks {
                before_change: Arc::new(Tell {
                    told: self.shared.clone(),
                    outcome: CheckOutcome::Off { reason },
                    on_result: options.on_result,
                }),
                after_step: Arc::new(|_| async { None }.boxed()),
                notes: None,
            });
        }
        let works = self.sandbox_works.as_ref().map_or_else(|| marv_sandbox::backend().available(), |f| f());
        if !options.sandbox || !works {
            // Said when it would have mattered (the first change), not on every turn of a project nobody edits.
            return Some(TurnChecks {
                before_change: Arc::new(NoSandbox { checker: self.clone(), on_result: options.on_result }),
                after_step: Arc::new(|_| async { None }.boxed()),
                notes: None,
            });
        }
        let turn = Arc::new(Turn {
            checker: self.clone(),
            run: self.run.clone().unwrap_or_else(|| sandboxed_with(options.permits.clone())),
            options,
            unavailable: AtomicBool::new(false),
            baseline: tokio::sync::Mutex::new(Baseline::NotTaken),
            ahead: Mutex::default(),
        });
        let before = turn.clone();
        let kind = self.kind.clone();
        let notes: StepNotes = Arc::new(move |runs| {
            let (turn, kind) = (turn.clone(), kind.clone());
            async move {
                let (added, tell) = turn.step_added(runs).await?;
                let count = added.len();
                let note = Box::new(move |limit: usize| {
                    tell(limit.min(count));
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| kind.note_within(&added, limit))).ok()
                });
                Some(StepNote { count, note: note as Box<dyn FnOnce(usize) -> Option<String> + Send> })
            }
            .boxed()
        });
        let after = notes.clone();
        Some(TurnChecks {
            before_change: Arc::new(BaselineHook(before)),
            after_step: Arc::new(move |runs| {
                let notes = after.clone();
                async move { notes(runs).await.and_then(|n| (n.note)(super::tsc::MAX_REPORTED)) }.boxed()
            }),
            notes: Some(notes),
        })
    }
}

/// Calls a UI callback: whatever it does, a check never panics into the turn.
fn quietly(f: impl FnOnce()) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
}

/// Without the sandbox: nothing runs, and the session's first change says so once.
struct NoSandbox<E> {
    checker: Arc<Checker<E>>,
    on_result: Arc<dyn Fn(CheckOutcome<E>) + Send + Sync>,
}

#[async_trait::async_trait]
impl<E: Send + Sync + 'static> marv_tools::BeforeChange for NoSandbox<E> {
    async fn before_change(&self) {
        if !self.checker.told_no_sandbox.swap(true, Ordering::SeqCst) {
            quietly(|| (self.on_result)(CheckOutcome::Off { reason: OffReason::NoSandbox }));
        }
    }
}

/// A kind that went off between turns: the first change says so, once per session.
struct Tell<E> {
    told: Arc<Shared>,
    outcome: CheckOutcome<E>,
    on_result: Arc<dyn Fn(CheckOutcome<E>) + Send + Sync>,
}

#[async_trait::async_trait]
impl<E: Clone + Send + Sync + 'static> marv_tools::BeforeChange for Tell<E> {
    async fn before_change(&self) {
        if !self.told.told_off.swap(true, Ordering::SeqCst) {
            quietly(|| (self.on_result)(self.outcome.clone()));
        }
    }
}

/// The turn's baseline: not taken yet, or taken (`None`: it couldn't be, so this turn says nothing).
enum Baseline<E> {
    NotTaken,
    Taken(Option<Vec<E>>),
}

/// One turn of one kind of check.
struct Turn<E> {
    checker: Arc<Checker<E>>,
    run: RunCheck,
    options: TurnOptions<E>,
    /// A check that failed (not one Esc stopped) makes checking unavailable for the rest of this turn.
    unavailable: AtomicBool,
    /// Held while the baseline is taken, so later callers wait for the same one, and while a step is checked.
    baseline: tokio::sync::Mutex<Baseline<E>>,
    /// The baseline's command, started before the edit's call was all there ([`Turn::start_ahead`]).
    ahead: Mutex<Option<Ahead>>,
}

/// A baseline's command already running: its result and how long it took, `None` when it couldn't run after all.
/// Dropped, it stops.
struct Ahead {
    _stop: tokio_util::sync::DropGuard,
    task: tokio::task::JoinHandle<Option<(CommandResult, u64)>>,
}

struct BaselineHook<E>(Arc<Turn<E>>);

#[async_trait::async_trait]
impl<E: Clone + Send + Sync + 'static> marv_tools::BeforeChange for BaselineHook<E> {
    /// Takes the baseline before the turn's first change; later calls wait for the same one. Never fails. The
    /// session's first change also starts the warm-up, for a kind that has one.
    async fn before_change(&self) {
        let turn = &self.0;
        turn.start_warm_up();
        let mut baseline = turn.baseline.lock().await;
        if let Baseline::NotTaken = *baseline {
            *baseline = Baseline::Taken(turn.take_baseline().await);
        }
    }
    fn ahead(&self) {
        self.0.start_ahead();
    }
    fn drop_ahead(&self) {
        locked(&self.0.ahead).take();
    }
}

/// Ends "checking" however the step's check ends, a dropped future included.
struct Checking<'a>(&'a (dyn Fn(bool) + Send + Sync));

impl Drop for Checking<'_> {
    fn drop(&mut self) {
        quietly(|| (self.0)(false));
    }
}

/// Where a kind with a cache runs: its key and folder.
struct CacheAt {
    key: String,
    dir: PathBuf,
}

/// After a run that used a key: its record, written while the run's lock is still held (so an eviction never sees a
/// stale last use), then the lock let go, then (at most once a minute, off the step's path) its size, the per-key cap
/// and the total cap.
fn after_cache_run(cache: &Arc<CheckCache>, shared: &Arc<Shared>, key: &str, root: &Path, lock: KeyLock) {
    let now = crate::time::now_ms();
    cache.touch(key, root, now);
    drop(lock);
    if !cache.due_for_sizing(key, now) {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
    let (cache, sized, key) = (cache.clone(), shared.clone(), key.to_string());
    let task = handle.spawn_blocking(move || {
        let (_, too_big) = cache.measure(&key, crate::time::now_ms());
        if too_big {
            locked(&sized.off).get_or_insert(OffReason::CacheTooBig);
        }
        cache.evict(&key, crate::time::now_ms());
    });
    *locked(&shared.sizing) = Some(task);
}

impl<E: Clone + Send + Sync + 'static> Turn<E> {
    fn tell(&self, result: CheckOutcome<E>) {
        quietly(|| (self.options.on_result)(result));
    }

    /// The session's first unreadable-or-worse result asks for a notice; later ones don't repeat it.
    fn notify_once(&self) -> bool {
        !self.checker.told_unreadable.swap(true, Ordering::SeqCst)
    }

    /// The kind's cache key folder: `Ok(None)` for a kind without a cache; `Err` when it was refused (then it was told
    /// and the rest of the turn is unchecked).
    fn cache_at(&self) -> Result<Option<CacheAt>, ()> {
        let checker = &self.checker;
        let Some(cache) = checker.cache.as_ref().filter(|_| checker.kind.cache()) else { return Ok(None) };
        let key = repo_key(&self.options.root);
        match cache.key_dir(&key) {
            Ok(dir) => Ok(Some(CacheAt { key, dir })),
            Err(why) => {
                self.unavailable.store(true, Ordering::SeqCst);
                self.tell(CheckOutcome::Failed {
                    ms: 0,
                    reason: FailReason::CacheRefused,
                    tool: Some(why),
                    notify: self.notify_once(),
                });
                Err(())
            }
        }
    }

    /// The session's first change: one background run of the baseline, to fill the kind's cache.
    fn start_warm_up(&self) {
        let checker = &self.checker;
        let Some(cache) = checker.cache.clone().filter(|_| checker.kind.cache()) else { return };
        let mut scope = locked(&checker.scope);
        if !matches!(scope.warm, Warm::NotStarted) {
            return;
        }
        let root = self.options.root.clone();
        let key = repo_key(&root);
        cache.prune_once(&key);
        // Refused or out of disk: the baseline says so; a later turn tries again.
        let Ok(dir) = cache.key_dir(&key) else { return };
        if cache.low_on_space().is_some() {
            return;
        }
        let pass = if checker.kind.warm_up(&dir) { checker.kind.pass(&root, Some(&dir), None) } else { None };
        let Some(pass) = pass else {
            scope.warm = Warm::Done;
            return;
        };
        let (done, waiting) = tokio::sync::watch::channel(false);
        scope.warm = Warm::Running(waiting);
        checker.shared.warm_ups.fetch_add(1, Ordering::SeqCst);
        let (run, cancel, shared, limit) =
            (self.run.clone(), scope.cancel.clone(), checker.shared.clone(), checker.warm_up_timeout);
        let (command, read_only) = (pass.command, pass.read_only);
        tokio::spawn(async move {
            let started = Instant::now();
            // Another session's check or warm-up of this key: wait for it (it fills the same cache).
            let Some(lock) = cache.lock(&key, limit, &cancel).await else { return };
            // Checked again under the lock, right before it's mounted: evicted meanwhile (made again), or swapped for
            // a symlink (refused).
            let Ok(checked) = cache.key_dir(&key) else { return };
            debug_assert_eq!(checked, dir);
            let timeout = limit.saturating_sub(started.elapsed());
            let writable = vec![checked];
            // Its output is thrown away: its only job is the cache.
            let _ = run(CheckRun { command, root: root.clone(), read_only, writable, timeout }, cancel.clone()).await;
            if cancel.is_cancelled() {
                drop(lock);
            } else {
                after_cache_run(&cache, &shared, &key, &root, lock);
            }
            let _ = done.send(true);
        });
    }

    /// Runs the baseline's command now, for the [`Self::check`] that takes the baseline to use. Only the command: what it
    /// says about the project, and everything the person hears of it, waits for an edit that really runs. A kind whose
    /// cache isn't ready (cold, held by another session, low on space) starts nothing.
    fn start_ahead(&self) {
        let checker = &self.checker;
        if self.unavailable.load(Ordering::SeqCst)
            || checker.timeouts.load(Ordering::SeqCst) >= MAX_TIMEOUTS
            || !self.baseline.try_lock().is_ok_and(|b| matches!(*b, Baseline::NotTaken))
        {
            return;
        }
        let cache = checker.cache.clone().filter(|_| checker.kind.cache());
        if cache.is_some() && !matches!(locked(&checker.scope).warm, Warm::Done) {
            return;
        }
        let stop = self.options.cancel.child_token();
        let (kind, shared, run, root, timeout) =
            (checker.kind.clone(), checker.shared.clone(), self.run.clone(), self.options.root.clone(), checker.timeout);
        let cancel = stop.clone();
        let task = tokio::spawn(async move {
            if kind.hidden(&root).is_some() {
                return None;
            }
            let mut held = None;
            if let Some(cache) = cache {
                let key = repo_key(&root);
                if cache.low_on_space().is_some() {
                    return None;
                }
                let lock = cache.lock(&key, super::cache::LOCK_GRACE, &cancel).await?;
                let dir = cache.key_dir(&key).ok()?;
                held = Some((cache, key, lock, dir));
            }
            let dir = held.as_ref().map(|(.., dir)| dir.clone());
            let pass = kind.pass(&root, dir.as_deref(), None)?;
            let run = run(
                CheckRun {
                    command: pass.command,
                    root: root.clone(),
                    read_only: pass.read_only,
                    writable: dir.into_iter().collect(),
                    timeout,
                },
                cancel.clone(),
            );
            let started = Instant::now();
            let result = run.await;
            let ms = started.elapsed().as_millis() as u64;
            if result.aborted || cancel.is_cancelled() {
                return None;
            }
            if let Some((cache, key, lock, _)) = held {
                after_cache_run(&cache, &shared, &key, &root, lock);
            }
            Some((result, ms))
        });
        *locked(&self.ahead) = Some(Ahead { _stop: stop.drop_guard(), task });
    }

    /// The warm-up, if it's running: waits up to `baseline_wait` for it. `false`: it's still running.
    async fn wait_for_warm_up(&self) -> bool {
        let waiting = match &locked(&self.checker.scope).warm {
            Warm::Running(rx) => rx.clone(),
            _ => return true,
        };
        let mut waiting = waiting;
        let wait = tokio::time::timeout(self.checker.baseline_wait, waiting.wait_for(|done| *done));
        tokio::select! {
            // Done, or its sender is gone (cancelled, panicked): either way, not running.
            r = wait => r.is_ok(),
            _ = self.options.cancel.cancelled() => true,
        }
    }

    fn pending(&self, ms: u64, notify: bool) {
        let notify = notify && !self.checker.told_pending.swap(true, Ordering::SeqCst);
        self.tell(CheckOutcome::Failed { ms, reason: FailReason::Pending, tool: None, notify });
    }

    /// The turn's baseline: its problems, or `None` when it couldn't be taken (then this turn says nothing).
    async fn take_baseline(&self) -> Option<Vec<E>> {
        let started = Instant::now();
        // An interpreter the sandbox hides: running would only fail (or check against the wrong Python).
        if let Some(tool) = self.checker.kind.hidden(&self.options.root) {
            self.unavailable.store(true, Ordering::SeqCst);
            let notify = self.notify_once();
            self.tell(CheckOutcome::Failed { ms: 0, reason: FailReason::MissingInterpreter, tool: Some(tool), notify });
            return None;
        }
        if !self.wait_for_warm_up().await {
            if !self.options.cancel.is_cancelled() {
                self.pending(started.elapsed().as_millis() as u64, true);
            }
            return None;
        }
        let at = self.cache_at().ok()?;
        match self.checker.kind.pass(&self.options.root, at.as_ref().map(|a| a.dir.as_path()), None) {
            Some(pass) => self.check(&pass, at.as_ref(), true).await.map(|(errors, _)| errors),
            None => Some(Vec::new()),
        }
    }

    /// Runs a pass's command: its problems and how long it took, or `None` (stopped, failed: then it was told). With a
    /// cache: the free-space guard, then the key's lock (a baseline waits for it; a step skips when it's held), and
    /// the key folder mounted writable for this run only.
    async fn check(&self, pass: &CheckPass<E>, at: Option<&CacheAt>, baseline: bool) -> Option<(Vec<E>, u64)> {
        let (checker, cancel) = (&self.checker, &self.options.cancel);
        // Before the key's lock, which it holds while it runs.
        let ahead = if baseline { locked(&self.ahead).take() } else { None };
        let ahead = match ahead {
            Some(Ahead { _stop, task }) => task.await.ok().flatten(),
            None => None,
        };
        let mut lock = None;
        let mut writable = Vec::new();
        if let (Some(at), Some(cache)) = (at, checker.cache.as_ref()) {
            if cache.low_on_space().is_some() {
                let notify = !checker.told_low_disk.swap(true, Ordering::SeqCst);
                self.tell(CheckOutcome::Failed { ms: 0, reason: FailReason::LowDisk, tool: None, notify });
                return None;
            }
            let waited = Instant::now();
            // A step's check only bridges the moment a just-released lock can look held (`LOCK_GRACE`).
            let wait = if baseline { checker.baseline_wait } else { super::cache::LOCK_GRACE };
            lock = cache.lock(&at.key, wait, cancel).await;
            if lock.is_none() {
                if !cancel.is_cancelled() {
                    self.pending(waited.elapsed().as_millis() as u64, baseline);
                }
                return None;
            }
            // Checked again under the lock, right before it's mounted: a folder evicted since `cache_at` is made
            // again, and one swapped for a symlink or someone else's is refused.
            match cache.key_dir(&at.key) {
                Ok(dir) => writable.push(dir),
                Err(why) => {
                    self.unavailable.store(true, Ordering::SeqCst);
                    let notify = self.notify_once();
                    self.tell(CheckOutcome::Failed { ms: 0, reason: FailReason::CacheRefused, tool: Some(why), notify });
                    return None;
                }
            }
        }
        let run = CheckRun {
            command: pass.command.clone(),
            root: self.options.root.clone(),
            read_only: pass.read_only.clone(),
            writable,
            timeout: checker.timeout,
        };
        // The timeout starts here, once the lock is held: a wait for it never counts as one.
        let started = Instant::now();
        let (result, ms) = match ahead {
            Some(done) => done,
            None => {
                let result = (self.run)(run, cancel.clone()).await;
                (result, started.elapsed().as_millis() as u64)
            }
        };
        if let (Some(at), Some(cache), Some(lock)) = (at, checker.cache.as_ref(), lock.take()) {
            after_cache_run(cache, &checker.shared, &at.key, &self.options.root, lock);
        }
        if result.aborted || cancel.is_cancelled() {
            return None; // Esc: the turn is ending, nothing to say
        }
        if result.timed_out {
            let timeouts = checker.timeouts.fetch_add(1, Ordering::SeqCst) + 1;
            self.unavailable.store(true, Ordering::SeqCst);
            self.tell(CheckOutcome::Failed { ms, reason: FailReason::Timeout, tool: None, notify: false });
            if timeouts == MAX_TIMEOUTS {
                self.tell(CheckOutcome::Off { reason: OffReason::Timeouts });
            }
            return None;
        }
        // The tool isn't in the sandbox: quietly off for the session (recorded, never a notice).
        if checker.kind.not_installed(&result.output, result.exit_code) {
            self.unavailable.store(true, Ordering::SeqCst);
            *locked(&checker.shared.off) = Some(OffReason::NotInstalled);
            checker.shared.told_off.store(true, Ordering::SeqCst);
            self.tell(CheckOutcome::Off { reason: OffReason::NotInstalled });
            return None;
        }
        // A `#!/usr/bin/env node` launcher whose node the sandbox can't see (hidden home, e.g. mise's): that's worth
        // saying plainly, not as an unreadable output.
        let missing = checker.kind.missing(&result.output, result.exit_code);
        // Output at the capture limit was cut off, maybe mid-list: what's left would make problems look fixed or new.
        let errors = if missing.is_none() && result.output.len() < MAX_CAPTURE {
            // A bug in reading the output must never end the turn.
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                checker.kind.parse_in(&self.options.root, &result.output, result.exit_code)
            }))
            .ok()
            .flatten()
        } else {
            None
        };
        let Some(errors) = errors else {
            self.unavailable.store(true, Ordering::SeqCst);
            let reason = if missing.is_some() { FailReason::MissingInterpreter } else { FailReason::Unreadable };
            self.tell(CheckOutcome::Failed { ms, reason, tool: missing, notify: self.notify_once() });
            if reason == FailReason::Unreadable {
                let streak = checker.unreadable.fetch_add(1, Ordering::SeqCst) + 1;
                if checker.kind.max_unreadable().is_some_and(|max| streak >= max) {
                    *locked(&checker.shared.off) = Some(OffReason::Unreadable);
                    if !checker.shared.told_off.swap(true, Ordering::SeqCst) {
                        self.tell(CheckOutcome::Off { reason: OffReason::Unreadable });
                    }
                }
            }
            return None;
        };
        checker.unreadable.store(0, Ordering::SeqCst);
        Some((errors, ms))
    }

    /// After a step: the problems its file changes added (never empty), otherwise `None`.
    /// Nothing is told for them yet: the caller tells the [`CheckOutcome::Done`] once it knows how many its note lists
    /// (an empty step is told here).
    async fn step_added(&self, runs: Vec<ToolRun>) -> Option<(Vec<E>, Box<dyn FnOnce(usize) + Send>)> {
        let (added, ms, before, errors) = self.step_checked(runs).await?;
        if added.is_empty() {
            self.tell(CheckOutcome::Done { ms, before, errors, added, told: 0 });
            return None;
        }
        let options = self.options.on_result.clone();
        let kept = added.clone();
        Some((
            added,
            Box::new(move |told: usize| quietly(|| options(CheckOutcome::Done { ms, before, errors, added: kept, told }))),
        ))
    }

    /// [`Self::step_added`] before anything is told: the new problems, the check's time, and the baseline's and the
    /// new run's sizes.
    async fn step_checked(&self, runs: Vec<ToolRun>) -> Option<(Vec<E>, u64, usize, usize)> {
        if !runs.iter().any(has_diff) {
            return None;
        }
        let mut baseline = self.baseline.lock().await;
        let before = match &*baseline {
            Baseline::Taken(Some(before)) => before.clone(),
            // No baseline this turn (nothing was changed through the edit tools), or it couldn't be taken.
            _ => return None,
        };
        let checker = &self.checker;
        if self.unavailable.load(Ordering::SeqCst)
            || self.options.cancel.is_cancelled()
            || checker.timeouts.load(Ordering::SeqCst) >= MAX_TIMEOUTS
            || locked(&checker.shared.off).is_some()
        {
            return None;
        }
        let kind = &checker.kind;
        let at = self.cache_at().ok()?;
        // Nothing this kind checks could have changed.
        let pass = kind.pass(&self.options.root, at.as_ref().map(|a| a.dir.as_path()), changed_files(&runs).as_deref())?;
        // The status goes back after the result is told, so the client sees checking, the check, then running.
        quietly(|| (self.options.on_status)(true));
        let _checking = Checking(&*self.options.on_status);
        let (now, ms) = self.check(&pass, at.as_ref(), false).await?;
        if self.options.cancel.is_cancelled() {
            return None;
        }
        let covers = |e: &E| pass.covers.as_ref().is_none_or(|c| c(e));
        // Each problem is told once, when it first appears; what this pass didn't re-check stands.
        let checked: Vec<E> = before.iter().filter(|e| covers(e)).cloned().collect();
        let added = new_problems(&checked, &now, |e| kind.key(e));
        let count = before.len();
        let mut next: Vec<E> = before.iter().filter(|e| !covers(e)).cloned().collect();
        next.extend(now);
        let errors = next.len();
        *baseline = Baseline::Taken(Some(next));
        Some((added, ms, count, errors))
    }
}

/// The typecheck: the project's own tsgo or tsc (Marv's `typecheck` kind).
pub struct Typecheck;

impl CheckKind<Diagnostic> for Typecheck {
    fn label(&self) -> &'static str {
        TSC_LABEL
    }
    fn prepare(&self, root: &Path) -> bool {
        super::tsc::detect_checker(root).is_some()
    }
    fn pass(&self, root: &Path, _cache: Option<&Path>, _changed: Option<&[String]>) -> Option<CheckPass<Diagnostic>> {
        super::tsc::detect_checker(root).map(|bin| CheckPass {
            command: super::tsc::check_command(&bin),
            covers: None,
            read_only: Vec::new(),
        })
    }
    fn parse(&self, output: &str, exit_code: Option<i32>) -> Option<Vec<Diagnostic>> {
        super::tsc::parse_tsc(output, exit_code)
    }
    fn missing(&self, output: &str, exit_code: Option<i32>) -> Option<String> {
        super::tsc::missing_interpreter(output, exit_code)
    }
    fn key(&self, problem: &Diagnostic) -> String {
        super::tsc::ts_error_key(problem)
    }
    fn note(&self, added: &[Diagnostic]) -> String {
        super::tsc::diagnostics_note(added)
    }
    fn note_within(&self, added: &[Diagnostic], limit: usize) -> String {
        super::tsc::diagnostics_note_within(added, limit)
    }
}

/// Several kinds as one: their baselines taken together, their after-step checks side by side, their notes joined
/// into one message. The status is "checking" while any of them runs.
pub fn combine_checks(parts: Vec<TurnChecks>) -> Option<TurnChecks> {
    match parts.len() {
        0 => None,
        1 => parts.into_iter().next(),
        _ => {
            let befores: Vec<_> = parts.iter().map(|p| p.before_change.clone()).collect();
            let afters: Vec<_> = parts.into_iter().map(|p| p.after_step).collect();
            Some(TurnChecks {
                before_change: Arc::new(Together(befores)),
                after_step: Arc::new(move |runs: Vec<ToolRun>| {
                    let steps: Vec<_> = afters.iter().map(|after| after(runs.clone())).collect();
                    async move {
                        let notes: Vec<String> = futures::future::join_all(steps).await.into_iter().flatten().collect();
                        (!notes.is_empty()).then(|| notes.join("\n\n"))
                    }
                    .boxed()
                }),
                notes: None,
            })
        }
    }
}

/// [`combine_checks`] for the diagnostics kinds, whose notes share one budget (#187 §6.7): a step's joined note lists
/// at most `budget` problems in all. The kinds run side by side, then are filled in order, each listing what's left
/// of the budget (at most its own `tsc::MAX_REPORTED`) and counting the rest, so every kind's count is kept even when
/// the budget is spent. A part without `notes` adds its note as it is.
pub fn combine_checks_within(parts: Vec<TurnChecks>, budget: usize) -> Option<TurnChecks> {
    if parts.is_empty() {
        return None;
    }
    let befores: Vec<_> = parts.iter().map(|p| p.before_change.clone()).collect();
    let befores: Arc<dyn marv_tools::BeforeChange> =
        if befores.len() == 1 { befores.into_iter().next().unwrap() } else { Arc::new(Together(befores)) };
    enum Part {
        Budgeted(StepNotes),
        Plain(marv_agent::agent::AfterStep),
    }
    let parts: Arc<Vec<Part>> = Arc::new(
        parts
            .into_iter()
            .map(|p| match p.notes {
                Some(notes) => Part::Budgeted(notes),
                None => Part::Plain(p.after_step),
            })
            .collect(),
    );
    Some(TurnChecks {
        before_change: befores,
        after_step: Arc::new(move |runs: Vec<ToolRun>| {
            enum Got {
                Budgeted(Option<StepNote>),
                Plain(Option<String>),
            }
            let steps: Vec<BoxFuture<'static, Got>> = parts
                .iter()
                .map(|part| match part {
                    Part::Budgeted(notes) => notes(runs.clone()).map(Got::Budgeted).boxed(),
                    Part::Plain(after) => after(runs.clone()).map(Got::Plain).boxed(),
                })
                .collect();
            async move {
                let mut left = budget;
                let mut notes = Vec::new();
                for got in futures::future::join_all(steps).await {
                    match got {
                        Got::Budgeted(Some(step)) => {
                            let limit = left.min(super::tsc::MAX_REPORTED);
                            left -= limit.min(step.count);
                            notes.extend((step.note)(limit));
                        }
                        Got::Plain(Some(note)) => notes.push(note),
                        Got::Budgeted(None) | Got::Plain(None) => {}
                    }
                }
                (!notes.is_empty()).then(|| notes.join("\n\n"))
            }
            .boxed()
        }),
        notes: None,
    })
}

/// Several baselines, taken together.
struct Together(Vec<Arc<dyn marv_tools::BeforeChange>>);

#[async_trait::async_trait]
impl marv_tools::BeforeChange for Together {
    async fn before_change(&self) {
        futures::future::join_all(self.0.iter().map(|b| b.before_change())).await;
    }
    fn ahead(&self) {
        self.0.iter().for_each(|b| b.ahead());
    }
    fn drop_ahead(&self) {
        self.0.iter().for_each(|b| b.drop_ahead());
    }
}

/// What the transcript shows for a checker's result, by its label: tsc's words as before (#187 kept them), the same
/// shape for the others ("✻ cargo check: 2 new errors, told the model:"). Error messages quote the project: printable.
pub fn notice(label: &str, result: &CheckResult) -> Option<String> {
    if label == TSC_LABEL { check_notice(result) } else { generic_notice(label, result) }
}

/// [`notice`] for any checker but tsc (and for tsc's results that didn't exist before #187).
fn generic_notice(label: &str, result: &CheckResult) -> Option<String> {
    use marv_core::printable;
    match result {
        CheckOutcome::Off { reason: OffReason::NoSandbox } => Some(format!(
            "✻ Marv runs {label} after the model's edits only in the sandbox (it runs the project's own toolchain), so it won't here."
        )),
        CheckOutcome::Off { reason: OffReason::Timeouts } => {
            Some(format!("✻ {label} timed out twice, so Marv stopped running it for this session."))
        }
        CheckOutcome::Off { reason: OffReason::Unreadable } => {
            Some(format!("✻ Marv couldn't read {label}'s output twice in a row, so it stopped running it for this session."))
        }
        CheckOutcome::Off { reason: OffReason::CacheTooBig } => Some(format!(
            "✻ {label}'s cache for this project passed its size limit, so Marv deleted it and stopped running {label} for this session."
        )),
        // Quiet: most projects of a language the machine has no toolchain for aren't worth a line (`/diagnostics` says).
        CheckOutcome::Off { reason: OffReason::NotInstalled } => None,
        CheckOutcome::Failed { notify: false, .. } => None,
        CheckOutcome::Failed { reason: FailReason::Pending, .. } => Some(format!(
            "✻ {label} is still building its cache for this project (first run); Marv will tell the model about new errors once it's ready."
        )),
        CheckOutcome::Failed { reason: FailReason::LowDisk, .. } => {
            Some(format!("✻ Less than 5 GB free; Marv isn't running {label}."))
        }
        CheckOutcome::Failed { reason: FailReason::CacheRefused, tool, .. } => Some(format!(
            "✻ Marv won't use {label}'s cache folder ({}), so it isn't running {label}.",
            printable(tool.as_deref().unwrap_or("refused"))
        )),
        CheckOutcome::Failed { reason: FailReason::MissingInterpreter, tool, .. } => Some(format!(
            "✻ {label} needs {}, which the sandbox can't see (Marv's sandbox hides the home folder except known toolchains). Marv can't tell the model about new errors.",
            printable(tool.as_deref().unwrap_or("its interpreter"))
        )),
        CheckOutcome::Failed { .. } => {
            Some(format!("✻ Marv couldn't read {label}'s output here, so it can't tell the model about new errors."))
        }
        CheckOutcome::Done { added, .. } if added.is_empty() => None,
        CheckOutcome::Done { added, told, .. } => {
            let n = added.len();
            let s = if n == 1 { "" } else { "s" };
            if *told == 0 {
                return Some(format!("✻ {label}: {n} new error{s}, not listed to the model (this step's note was full)."));
            }
            let shown = (*told).min(NOTICE_LINES);
            let mut lines = vec![format!("✻ {label}: {n} new error{s}, told the model:")];
            lines.extend(added.iter().take(shown).map(|e| printable(&format_error(e))));
            if n > shown {
                lines.push(format!("… and {} more", n - shown));
            }
            Some(lines.join("\n"))
        }
    }
}

/// What the transcript shows for a typecheck, or `None`. Error messages quote the project's code: printable.
pub fn check_notice(result: &CheckResult) -> Option<String> {
    use marv_core::printable;
    match result {
        CheckOutcome::Off { reason: OffReason::NoSandbox } => Some("✻ Marv typechecks after the model's edits only in the sandbox (it runs the project's own compiler), so it won't here.".into()),
        CheckOutcome::Off { reason: OffReason::Timeouts } => Some("✻ The typecheck timed out twice, so Marv stopped running it for this session.".into()),
        CheckOutcome::Off { .. } => generic_notice(TSC_LABEL, result),
        CheckOutcome::Failed { reason: FailReason::MissingInterpreter, tool, notify: true, .. } => Some(format!(
            "✻ tsc needs {}, which the sandbox can't see (Marv's sandbox hides the home folder except known toolchains). Marv can't tell the model about new type errors.",
            printable(tool.as_deref().unwrap_or("node"))
        )),
        CheckOutcome::Failed { reason: FailReason::Unreadable, notify: true, .. } => Some("✻ Marv couldn't read the typecheck's output here, so it can't tell the model about new errors.".into()),
        CheckOutcome::Failed { reason: FailReason::Pending | FailReason::LowDisk | FailReason::CacheRefused, notify: true, .. } => {
            generic_notice(TSC_LABEL, result)
        }
        CheckOutcome::Failed { .. } => None,
        CheckOutcome::Done { added, .. } if added.is_empty() => None,
        CheckOutcome::Done { added, told, .. } => {
            let n = added.len();
            let s = if n == 1 { "" } else { "s" };
            if *told == 0 {
                return Some(format!("✻ Typecheck: {n} new error{s}, not listed to the model (this step's note was full)."));
            }
            let shown = (*told).min(NOTICE_LINES);
            let mut lines = vec![format!("✻ Typecheck: {n} new error{s}, told the model:")];
            lines.extend(added.iter().take(shown).map(|e| printable(&format_error(e))));
            if n > shown {
                lines.push(format!("… and {} more", n - shown));
            }
            Some(lines.join("\n"))
        }
    }
}

/// What tests share: tool runs with and without a change, and a stand-in runner.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// A step's result that changed `path` (it has a diff).
    pub fn edited(path: Option<&str>) -> ToolRun {
        let mut run = ToolRun::new(
            marv_core::ToolResult { output: "Edited".into(), summary: Some("+1 −1".into()), is_error: false },
            "a.ts",
        );
        run.changed = path.into_iter().map(String::from).collect();
        run.display = Some(Arc::new(crate::runner::ToolDisplay { diff: Some(Default::default()), plan: None }));
        run
    }

    /// A step's result that changed nothing.
    pub fn read() -> ToolRun {
        ToolRun::new(marv_core::ToolResult { output: "contents".into(), summary: Some("1 line".into()), is_error: false }, "a.ts")
    }

    pub fn ok(output: &str) -> CommandResult {
        CommandResult { output: output.into(), exit_code: Some(0), ..Default::default() }
    }
    pub fn failed(output: &str) -> CommandResult {
        CommandResult { output: output.into(), exit_code: Some(2), ..Default::default() }
    }
    pub fn timed_out() -> CommandResult {
        CommandResult { timed_out: true, ..Default::default() }
    }
    pub fn aborted() -> CommandResult {
        CommandResult { aborted: true, ..Default::default() }
    }

    /// A runner that answers each run with `answer(n)` (n from 0), counting the runs and keeping what they ran.
    pub struct Fake {
        pub runs: Arc<std::sync::Mutex<Vec<CheckRun>>>,
        pub run: RunCheck,
    }

    impl Fake {
        pub fn new(answer: impl Fn(usize, &CheckRun, &CancellationToken) -> CommandResult + Send + Sync + 'static) -> Self {
            let runs: Arc<std::sync::Mutex<Vec<CheckRun>>> = Default::default();
            let kept = runs.clone();
            let run: RunCheck = Arc::new(move |run: CheckRun, cancel: CancellationToken| {
                let n = {
                    let mut runs = kept.lock().unwrap();
                    runs.push(run.clone());
                    runs.len() - 1
                };
                let result = answer(n, &run, &cancel);
                async move { result }.boxed()
            });
            Self { runs, run }
        }
        /// Answers in order, then `ok("")`.
        pub fn answers(answers: Vec<CommandResult>) -> Self {
            Self::new(move |n, _, _| answers.get(n).cloned().unwrap_or_else(|| ok("")))
        }
        pub fn count(&self) -> usize {
            self.runs.lock().unwrap().len()
        }
    }

    /// One turn's checks and what they reported.
    pub struct TurnLog<E> {
        pub checks: Option<TurnChecks>,
        pub results: Arc<std::sync::Mutex<Vec<CheckOutcome<E>>>>,
        pub statuses: Arc<std::sync::Mutex<Vec<bool>>>,
    }

    impl<E: Clone + Send + Sync + 'static> TurnLog<E> {
        pub fn new(checker: &Arc<Checker<E>>, root: &Path, sandbox: bool, cancel: CancellationToken) -> Self {
            let results: Arc<std::sync::Mutex<Vec<CheckOutcome<E>>>> = Default::default();
            let statuses: Arc<std::sync::Mutex<Vec<bool>>> = Default::default();
            let (r, st) = (results.clone(), statuses.clone());
            let checks = checker.turn(TurnOptions {
                root: root.to_path_buf(),
                sandbox,
                cancel,
                on_status: Arc::new(move |s| st.lock().unwrap().push(s)),
                on_result: Arc::new(move |x| r.lock().unwrap().push(x)),
                permits: Default::default(),
            });
            Self { checks, results, statuses }
        }
        pub async fn before_change(&self) {
            if let Some(c) = &self.checks {
                c.before_change.before_change().await;
            }
        }
        pub async fn after_step(&self, runs: Vec<ToolRun>) -> Option<String> {
            match &self.checks {
                Some(c) => (c.after_step)(runs).await,
                None => None,
            }
        }
        pub fn results(&self) -> Vec<CheckOutcome<E>> {
            self.results.lock().unwrap().clone()
        }
        pub fn statuses(&self) -> Vec<bool> {
            self.statuses.lock().unwrap().clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::testing::*;
    use crate::checks::Scratch;

    const ERR_X: &str = "src/a.ts(1,1): error TS2304: Cannot find name 'x'.\n";
    const ERR_Y: &str = "src/b.ts(2,3): error TS2304: Cannot find name 'y'.\n";

    /// A TypeScript project with its own tsc (empty: the runner is a stand-in).
    fn project() -> Scratch {
        let dir = Scratch::new();
        dir.put("tsconfig.json", "{}");
        dir.put("node_modules/.bin/tsc", "");
        dir
    }

    fn diagnostics(run: &Fake, works: bool) -> Arc<Checker<Diagnostic>> {
        let mut checker = Checker::new(Arc::new(Typecheck), Some(run.run.clone()));
        checker.sandbox_works = Some(Arc::new(move || works));
        Arc::new(checker)
    }

    fn turn(checker: &Arc<Checker<Diagnostic>>, dir: &Scratch) -> TurnLog<Diagnostic> {
        TurnLog::new(checker, &dir.0, true, CancellationToken::new())
    }

    fn notify(results: &[CheckResult]) -> Vec<bool> {
        results.iter().map(|r| matches!(r, CheckOutcome::Failed { notify: true, .. })).collect()
    }

    fn unreadable(r: &CheckResult) -> bool {
        matches!(r, CheckOutcome::Failed { reason: FailReason::Unreadable, notify: true, tool: None, .. })
    }

    // The baseline waited for the whole edit to be written, though its name came seconds before.
    #[tokio::test]
    async fn a_baseline_started_ahead_is_used_once_and_a_dropped_one_says_nothing() {
        let dir = project();
        let fake = Fake::answers(vec![ok(ERR_X), ok(ERR_X)]);
        let checker = diagnostics(&fake, true);
        let log = turn(&checker, &dir);
        let hook = log.checks.as_ref().unwrap().before_change.clone();
        let ran = async |n| {
            for _ in 0..200 {
                if fake.count() == n {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            false
        };
        hook.ahead();
        assert!(ran(1).await);
        // Another tool ran first: what it changed belongs in the baseline.
        hook.drop_ahead();
        hook.ahead();
        assert!(ran(2).await);
        log.before_change().await;
        hook.ahead();
        assert_eq!(log.after_step(vec![edited(Some("src/a.ts"))]).await, None, "nothing new");
        assert_eq!(fake.count(), 3, "one ahead, dropped; one used; the step's own");

        // Unreadable, and no edit came: not a word, and it doesn't count.
        let fake = Fake::answers(vec![failed("Segmentation fault")]);
        let checker = diagnostics(&fake, true);
        let log = turn(&checker, &dir);
        let hook = log.checks.as_ref().unwrap().before_change.clone();
        hook.ahead();
        tokio::time::sleep(Duration::from_millis(20)).await;
        hook.drop_ahead();
        assert_eq!((fake.count(), log.results().len(), log.statuses().len()), (1, 0, 0));
        assert!(!checker.told_unreadable.load(Ordering::SeqCst));
    }

    // #81's pipe check is the bash tool's: a user's check like `grep -r TODO src | wc -l` keeps its exit code.
    #[tokio::test]
    async fn a_check_command_runs_without_the_pipe_check() {
        let dir = Scratch::new();
        let run = CheckRun {
            command: "false | true".into(),
            root: dir.0.clone(),
            read_only: vec![],
            writable: vec![],
            timeout: Duration::from_secs(10),
        };
        assert!(!sandboxed_options(&run).pipe_check);
        if marv_sandbox::sandbox_available() {
            let result = sandboxed()(run, CancellationToken::new()).await;
            assert_eq!(result.exit_code, Some(0), "{}", result.output);
            assert!(!result.output.contains("Marv:"), "{}", result.output);
        }
    }

    #[tokio::test]
    async fn the_baseline_is_taken_once_however_many_changes_ask_for_it() {
        let dir = project();
        let run = Fake::answers(vec![ok("")]);
        let t = turn(&diagnostics(&run, true), &dir);
        tokio::join!(t.before_change(), t.before_change());
        t.before_change().await;
        assert_eq!(run.count(), 1);
    }

    #[tokio::test]
    async fn only_the_errors_a_step_added_are_told_and_they_become_the_next_baseline() {
        let dir = project();
        let both = format!("{ERR_X}{ERR_Y}");
        let run = Fake::answers(vec![failed(ERR_X), failed(&both), failed(&both)]);
        let t = turn(&diagnostics(&run, true), &dir);
        t.before_change().await;
        let note = t.after_step(vec![edited(Some("src/b.ts"))]).await.unwrap();
        assert!(note.contains("found 1 new error"), "{note}");
        assert!(note.contains("src/b.ts:2:3 TS2304 Cannot find name 'y'."));
        assert!(!note.contains("'x'"));
        match t.results().as_slice() {
            [CheckOutcome::Done { before: 1, errors: 2, added, .. }] => assert_eq!(added[0].file.as_deref(), Some("src/b.ts")),
            other => panic!("{other:?}"),
        }
        assert_eq!(t.statuses(), [true, false]);
        // The same errors again: nothing new.
        assert_eq!(t.after_step(vec![edited(Some("src/b.ts"))]).await, None);
    }

    #[tokio::test]
    async fn a_step_that_changed_no_file_isnt_checked() {
        let dir = project();
        let run = Fake::answers(vec![ok("")]);
        let t = turn(&diagnostics(&run, true), &dir);
        t.before_change().await;
        assert_eq!(t.after_step(vec![read()]).await, None);
        assert_eq!(run.count(), 1);
    }

    #[tokio::test]
    async fn without_a_baseline_this_turn_nothing_runs() {
        let dir = project();
        let run = Fake::answers(vec![]);
        let t = turn(&diagnostics(&run, true), &dir);
        assert_eq!(t.after_step(vec![edited(None)]).await, None);
        assert_eq!(run.count(), 0);
    }

    #[tokio::test]
    async fn not_a_typescript_project_nothing_runs() {
        let dir = project();
        std::fs::remove_file(dir.0.join("tsconfig.json")).unwrap();
        let run = Fake::answers(vec![]);
        let t = turn(&diagnostics(&run, true), &dir);
        assert!(t.checks.is_none());
        t.before_change().await;
        assert_eq!(t.after_step(vec![edited(None)]).await, None);
        assert_eq!((run.count(), t.results().len()), (0, 0));
    }

    #[tokio::test]
    async fn without_the_sandbox_nothing_runs_and_the_first_change_says_so_once_per_session() {
        let dir = project();
        let run = Fake::answers(vec![]);
        let checker = diagnostics(&run, true);
        let first = TurnLog::new(&checker, &dir.0, false, CancellationToken::new());
        first.before_change().await;
        first.before_change().await;
        assert_eq!(first.after_step(vec![edited(None)]).await, None);
        let second = TurnLog::new(&checker, &dir.0, false, CancellationToken::new());
        second.before_change().await;
        assert_eq!(run.count(), 0);
        let all: Vec<_> = first.results().into_iter().chain(second.results()).collect();
        assert_eq!(all, [CheckOutcome::Off { reason: OffReason::NoSandbox }]);
    }

    #[tokio::test]
    async fn bwrap_not_working_counts_as_no_sandbox() {
        let dir = project();
        let run = Fake::answers(vec![]);
        let t = turn(&diagnostics(&run, false), &dir);
        t.before_change().await;
        assert_eq!(run.count(), 0);
        assert_eq!(t.results(), [CheckOutcome::Off { reason: OffReason::NoSandbox }]);
    }

    #[tokio::test]
    async fn two_timeouts_turn_checking_off_for_the_session_said_once() {
        let dir = project();
        let run = Fake::answers(vec![timed_out(), timed_out()]);
        let checker = diagnostics(&run, true);
        let first = turn(&checker, &dir);
        first.before_change().await;
        assert_eq!(first.after_step(vec![edited(None)]).await, None); // no baseline: nothing to compare with
        let second = turn(&checker, &dir);
        second.before_change().await;
        let third = turn(&checker, &dir);
        assert!(third.checks.is_none());
        assert_eq!(run.count(), 2);
        let all: Vec<_> = first.results().into_iter().chain(second.results()).collect();
        assert!(matches!(
            all.as_slice(),
            [
                CheckOutcome::Failed { reason: FailReason::Timeout, notify: false, .. },
                CheckOutcome::Failed { reason: FailReason::Timeout, notify: false, .. },
                CheckOutcome::Off { reason: OffReason::Timeouts }
            ]
        ));
    }

    #[tokio::test]
    async fn output_that_cant_be_read_tells_the_model_nothing() {
        let dir = project();
        let run = Fake::answers(vec![ok(""), failed("Segmentation fault\n")]);
        let t = turn(&diagnostics(&run, true), &dir);
        t.before_change().await;
        assert_eq!(t.after_step(vec![edited(None)]).await, None);
        let results = t.results();
        assert!(results.len() == 1 && unreadable(&results[0]), "{results:?}");
    }

    #[tokio::test]
    async fn a_missing_interpreter_is_its_own_failure_and_counts_as_unreadable_for_the_repeat_notices() {
        let dir = project();
        let lost = CommandResult {
            output: "env: ‘node’: No such file or directory\n".into(),
            exit_code: Some(127),
            ..Default::default()
        };
        let run = Fake::answers(vec![ok(""), lost.clone(), lost]);
        let checker = diagnostics(&run, true);
        let t = turn(&checker, &dir);
        t.before_change().await;
        assert_eq!(t.after_step(vec![edited(None)]).await, None);
        assert!(matches!(
            t.results().as_slice(),
            [CheckOutcome::Failed { reason: FailReason::MissingInterpreter, tool: Some(node), notify: true, .. }] if node == "node"
        ));
        // The next turn of the same session: the notice was given.
        let again = turn(&checker, &dir);
        again.before_change().await;
        assert!(matches!(
            again.results().as_slice(),
            [CheckOutcome::Failed { reason: FailReason::MissingInterpreter, notify: false, .. }]
        ));
    }

    #[tokio::test]
    async fn only_the_sessions_first_unreadable_result_asks_for_a_notice() {
        let dir = project();
        let run = Fake::answers(vec![failed("Segmentation fault\n"), failed("Segmentation fault\n")]);
        let checker = diagnostics(&run, true);
        let first = turn(&checker, &dir);
        first.before_change().await;
        let second = turn(&checker, &dir);
        second.before_change().await;
        assert_eq!(notify(&[first.results(), second.results()].concat()), [true, false]);
    }

    #[tokio::test]
    async fn a_result_arriving_after_the_turn_was_stopped_isnt_reported_and_doesnt_use_up_the_notice() {
        let dir = project();
        let run = Fake::new(|n, _, cancel| {
            if n == 0 {
                cancel.cancel();
            }
            failed("Segmentation fault\n")
        });
        let checker = diagnostics(&run, true);
        let first = turn(&checker, &dir);
        first.before_change().await;
        assert_eq!(first.results(), []);
        // The same session, in a new turn: the stopped one didn't spend the notice.
        let again = turn(&checker, &dir);
        again.before_change().await;
        let results = again.results();
        assert!(results.len() == 1 && unreadable(&results[0]), "{results:?}");
    }

    #[tokio::test]
    async fn reset_brings_back_checking_after_timeouts_and_the_one_time_notices() {
        let dir = project();
        let run = Fake::answers(vec![timed_out(), timed_out(), failed("Segmentation fault\n")]);
        let checker = diagnostics(&run, true);
        for _ in 0..2 {
            turn(&checker, &dir).before_change().await;
        }
        assert_eq!(run.count(), 2);
        turn(&checker, &dir).before_change().await;
        assert_eq!(run.count(), 2); // off
        checker.reset();
        let t = turn(&checker, &dir);
        t.before_change().await;
        assert_eq!(run.count(), 3);
        let results = t.results();
        assert!(results.len() == 1 && unreadable(&results[0]), "{results:?}");
    }

    #[tokio::test]
    async fn output_at_the_capture_limit_may_be_cut_mid_list_so_its_unreadable() {
        let dir = project();
        let run = Fake::answers(vec![ok(""), failed(&ERR_Y.repeat(MAX_CAPTURE / ERR_Y.len() + 1))]);
        let t = turn(&diagnostics(&run, true), &dir);
        t.before_change().await;
        assert_eq!(t.after_step(vec![edited(None)]).await, None);
        assert!(unreadable(&t.results()[0]));
    }

    #[tokio::test]
    async fn a_check_stopped_by_esc_tells_the_model_nothing_and_isnt_a_failure() {
        let dir = project();
        let run = Fake::answers(vec![ok(""), aborted()]);
        let t = turn(&diagnostics(&run, true), &dir);
        t.before_change().await;
        assert_eq!(t.after_step(vec![edited(None)]).await, None);
        assert_eq!(t.results(), []);
        // The status still ends.
        assert_eq!(t.statuses(), [true, false]);
    }

    #[tokio::test]
    async fn a_runner_that_cant_start_counts_as_unreadable() {
        let dir = project();
        let run =
            Fake::answers(vec![CommandResult { output: "[couldn't start the command: boom]\n".into(), ..Default::default() }]);
        let t = turn(&diagnostics(&run, true), &dir);
        t.before_change().await;
        assert!(unreadable(&t.results()[0]));
    }

    #[tokio::test]
    async fn a_step_check_that_cant_be_read_leaves_the_rest_of_the_turn_unchecked_the_next_starts_fresh() {
        let dir = project();
        let run = Fake::answers(vec![ok(""), failed("Segmentation fault\n"), ok(""), failed(ERR_X)]);
        let checker = diagnostics(&run, true);
        let first = turn(&checker, &dir);
        first.before_change().await;
        assert_eq!(first.after_step(vec![edited(None)]).await, None);
        assert_eq!(first.after_step(vec![edited(None)]).await, None);
        assert_eq!(run.count(), 2);
        let second = turn(&checker, &dir);
        second.before_change().await;
        assert!(second.after_step(vec![edited(None)]).await.unwrap().contains("found 1 new error"));
        assert_eq!(run.count(), 4);
    }

    #[tokio::test]
    async fn after_a_step_check_times_out_no_more_checks_run_this_turn_the_next_starts_fresh() {
        let dir = project();
        let run = Fake::answers(vec![ok(""), timed_out(), ok(""), failed(ERR_X)]);
        let checker = diagnostics(&run, true);
        let first = turn(&checker, &dir);
        first.before_change().await;
        assert_eq!(first.after_step(vec![edited(None)]).await, None);
        assert_eq!(first.after_step(vec![edited(None)]).await, None);
        assert_eq!(run.count(), 2);
        let second = turn(&checker, &dir);
        second.before_change().await;
        assert!(second.after_step(vec![edited(None)]).await.is_some());
    }

    #[tokio::test]
    async fn the_second_timeout_of_a_session_in_a_step_check_turns_checking_off() {
        let dir = project();
        let run = Fake::answers(vec![timed_out(), ok(""), timed_out()]);
        let checker = diagnostics(&run, true);
        turn(&checker, &dir).before_change().await;
        let second = turn(&checker, &dir);
        second.before_change().await;
        assert_eq!(second.after_step(vec![edited(None)]).await, None);
        assert_eq!(second.results().last(), Some(&CheckOutcome::Off { reason: OffReason::Timeouts }));
        assert_eq!(second.after_step(vec![edited(None)]).await, None);
        assert_eq!(run.count(), 3);
    }

    #[tokio::test]
    async fn a_stop_before_the_step_nothing_runs_no_status() {
        let dir = project();
        let run = Fake::answers(vec![ok("")]);
        let stop = CancellationToken::new();
        let t = TurnLog::new(&diagnostics(&run, true), &dir.0, true, stop.clone());
        t.before_change().await;
        stop.cancel();
        assert_eq!(t.after_step(vec![edited(None)]).await, None);
        assert_eq!(run.count(), 1);
        assert!(t.statuses().is_empty());
    }

    #[tokio::test]
    async fn esc_right_as_a_check_finishes_nothing_is_told_or_emitted() {
        let dir = project();
        let run = Fake::new(|n, _, cancel| {
            if n == 0 {
                return ok("");
            }
            cancel.cancel();
            failed(ERR_X)
        });
        let t = turn(&diagnostics(&run, true), &dir);
        t.before_change().await;
        assert_eq!(t.after_step(vec![edited(None)]).await, None);
        assert_eq!(t.results(), []);
    }

    #[tokio::test]
    async fn callbacks_that_panic_cant_make_the_hooks_panic() {
        let dir = project();
        let both = format!("{ERR_X}{ERR_Y}");
        let run = Fake::answers(vec![failed(ERR_X), failed(&both)]);
        let checks = diagnostics(&run, true)
            .turn(TurnOptions {
                root: dir.0.clone(),
                sandbox: true,
                cancel: CancellationToken::new(),
                on_status: Arc::new(|_| panic!("ui")),
                on_result: Arc::new(|_| panic!("ui")),
                permits: Default::default(),
            })
            .unwrap();
        checks.before_change.before_change().await;
        assert!((checks.after_step)(vec![edited(None)]).await.unwrap().contains("found 1 new error"));
    }

    #[tokio::test]
    async fn combined_baselines_go_together_and_notes_join_with_a_blank_line() {
        let dir = project();
        let (a, b) = (Fake::answers(vec![ok(""), failed(ERR_X)]), Fake::answers(vec![ok(""), failed(ERR_Y)]));
        let (ta, tb) = (turn(&diagnostics(&a, true), &dir), turn(&diagnostics(&b, true), &dir));
        let both = combine_checks(vec![ta.checks.clone().unwrap(), tb.checks.clone().unwrap()]).unwrap();
        both.before_change.before_change().await;
        assert_eq!((a.count(), b.count()), (1, 1));
        let note = (both.after_step)(vec![edited(None)]).await.unwrap();
        let parts: Vec<&str> = note.split("\n\n").collect();
        assert!(parts.len() >= 2 && note.contains("'x'") && note.contains("'y'"), "{note}");
        assert!(combine_checks(vec![]).is_none());
    }

    /// #187 §6.7: three kinds each adding 25 errors in one step share 40: the first lists 20, the second the 20 left,
    /// the third none, and each keeps its count. A kind's own note (alone) still lists 20.
    #[tokio::test]
    async fn a_steps_kinds_share_the_budget_in_order_each_keeping_its_count() {
        let dir = project();
        let errors: String =
            (0..25).map(|i| format!("src/a.ts({},1): error TS2304: Cannot find name 'v{i}'.\n", i + 1)).collect();
        let fakes: Vec<Fake> = (0..3).map(|_| Fake::answers(vec![ok(""), failed(&errors)])).collect();
        let turns: Vec<_> = fakes.iter().map(|f| turn(&diagnostics(f, true), &dir)).collect();
        let all =
            combine_checks_within(turns.iter().map(|t| t.checks.clone().unwrap()).collect(), MAX_REPORTED_PER_STEP).unwrap();
        all.before_change.before_change().await;
        let note = (all.after_step)(vec![edited(None)]).await.unwrap();
        let notes: Vec<&str> = note.split("(Automatic note from Marv").skip(1).collect();
        assert_eq!(notes.len(), 3, "{note}");
        let listed = |n: &str| n.matches(" TS2304 ").count();
        assert_eq!(notes.iter().map(|n| listed(n)).collect::<Vec<_>>(), [20, 20, 0], "{note}");
        assert_eq!(notes.iter().filter(|n| n.contains("found 25 new errors")).count(), 3, "{note}");
        assert_eq!(notes.iter().filter(|n| n.contains("\nand 5 more.\n")).count(), 2, "{note}");
        assert!(notes[2].contains("\nand 25 more.\n"), "{note}");
        // One kind alone, through its own `after_step`: its 20.
        let one = Fake::answers(vec![ok(""), failed(&errors)]);
        let alone = turn(&diagnostics(&one, true), &dir);
        alone.before_change().await;
        let note = alone.after_step(vec![edited(None)]).await.unwrap();
        assert_eq!(note.matches(" TS2304 ").count(), 20, "{note}");
        // A smaller budget is spent part-way through a kind.
        let fakes: Vec<Fake> = (0..2).map(|_| Fake::answers(vec![ok(""), failed(&errors)])).collect();
        let turns: Vec<_> = fakes.iter().map(|f| turn(&diagnostics(f, true), &dir)).collect();
        let two = combine_checks_within(turns.iter().map(|t| t.checks.clone().unwrap()).collect(), 23).unwrap();
        two.before_change.before_change().await;
        let note = (two.after_step)(vec![edited(None)]).await.unwrap();
        assert_eq!(note.matches(" TS2304 ").count(), 23, "{note}");
        assert!(note.contains("\nand 22 more.\n"), "{note}");
        assert!(combine_checks_within(vec![], 40).is_none());
    }

    #[test]
    fn a_kind_with_no_share_of_the_budget_is_counted_not_listed_in_the_transcript() {
        let added: Vec<Diagnostic> = (0..3).map(ts).collect();
        let none = generic_notice("pyright", &CheckOutcome::Done { ms: 1, before: 0, errors: 3, added: added.clone(), told: 0 });
        let none = none.unwrap();
        assert!(!none.contains("told the model") && !none.contains("TS2304") && none.contains("3 new errors"), "{none}");
        let two = generic_notice("pyright", &CheckOutcome::Done { ms: 1, before: 0, errors: 3, added, told: 2 }).unwrap();
        assert_eq!(two.lines().count(), 1 + 2 + 1, "{two}");
        assert!(two.contains("told the model:") && two.contains("… and 1 more"), "{two}");
    }

    #[test]
    fn checks_run_sandboxed_read_only_without_network() {
        let run = CheckRun {
            command: "tsc".into(),
            root: "/project".into(),
            read_only: vec!["/opt/marv".into()],
            writable: vec![],
            timeout: CHECK_TIMEOUT,
        };
        let options = sandboxed_options(&run);
        assert!(options.sandbox && options.project_read_only && !options.network);
        assert!(options.writable.is_empty());
        assert!(options.read_only.contains(&PathBuf::from("/opt/marv")));
    }

    #[test]
    fn new_problems_are_counted_not_a_set() {
        let key = |s: &&str| s.to_string();
        assert_eq!(new_problems(&["a", "b"], &["a", "a", "c"], key), vec!["a", "c"]);
        assert!(new_problems(&["a"], &["a"], key).is_empty());
    }

    fn ts(i: u64) -> Diagnostic {
        Diagnostic {
            file: Some("a.ts".into()),
            line: Some(i + 1),
            column: Some(1),
            code: "TS2304".into(),
            message: format!("Cannot find name 'v{i}'."),
        }
    }

    #[test]
    fn new_errors_the_first_five_then_how_many_more() {
        let text =
            check_notice(&CheckOutcome::Done { ms: 5, before: 0, errors: 7, added: (0..7).map(ts).collect(), told: 7 }).unwrap();
        let lines: Vec<&str> = text.split('\n').collect();
        assert_eq!(lines[0], "✻ Typecheck: 7 new errors, told the model:");
        assert_eq!(lines.len(), 1 + 5 + 1);
        assert!(text.contains("… and 2 more"));
    }

    #[test]
    fn nothing_for_a_clean_check_or_a_failure_one_line_when_checking_is_off() {
        let failed =
            |reason, tool: Option<&str>, notify| CheckOutcome::Failed { ms: 5, reason, tool: tool.map(String::from), notify };
        assert_eq!(check_notice(&failed(FailReason::Timeout, None, false)), None);
        assert_eq!(check_notice(&failed(FailReason::Unreadable, None, false)), None);
        assert_eq!(
            check_notice(&failed(FailReason::Unreadable, None, true)).as_deref(),
            Some("✻ Marv couldn't read the typecheck's output here, so it can't tell the model about new errors.")
        );
        assert_eq!(check_notice(&failed(FailReason::MissingInterpreter, Some("node"), false)), None);
        assert_eq!(
            check_notice(&failed(FailReason::MissingInterpreter, Some("node"), true)).as_deref(),
            Some(
                "✻ tsc needs node, which the sandbox can't see (Marv's sandbox hides the home folder except known toolchains). Marv can't tell the model about new type errors."
            )
        );
        assert!(check_notice(&CheckOutcome::Off { reason: OffReason::NoSandbox }).unwrap().contains("sandbox"));
        // Off after timeouts doesn't name a duration.
        assert_eq!(
            check_notice(&CheckOutcome::Off { reason: OffReason::Timeouts }).as_deref(),
            Some("✻ The typecheck timed out twice, so Marv stopped running it for this session.")
        );
    }

    #[test]
    fn notices() {
        assert!(check_notice(&CheckOutcome::Done { ms: 1, before: 0, errors: 0, added: vec![], told: 0 }).is_none());
        let e = Diagnostic { file: None, line: None, column: None, code: "TS1".into(), message: "m\u{1b}[2J".into() };
        let n = check_notice(&CheckOutcome::Done { ms: 1, before: 0, errors: 1, added: vec![e], told: 1 }).unwrap();
        assert!(n.starts_with("✻ Typecheck: 1 new error, told the model:"));
        assert!(!n.contains('\u{1b}'));
    }
}
