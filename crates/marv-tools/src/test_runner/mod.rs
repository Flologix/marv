//! `test` (#325): runs the project's tests and hands the model the results in short, instead of the thousands of lines
//! a `cargo test` through bash prints (often cut in the middle, where the failures were).
//!
//! marv-rs only.
//!
//! - The runner is found from the project's files ([`detect`]: cargo, go test, vitest/jest, pytest, rspec), or set in
//!   `.marv/test.json` (`{"command": "uv run pytest", "framework": "pytest"}`; without `framework` it's guessed from
//!   the command, and a command Marv can't read the results of is still run, its output shown as bash shows it).
//!   Marv adds the runner's machine-readable flags to the command ([`build`]) and parses what comes back
//!   ([`parse`]). Runners that write a report file (pytest's JUnit XML, the jest-shaped JSON, rspec's JSON) write it
//!   to a temporary folder inside the sandbox (`$MARV_TEST_REPORT`), which the same command prints after a marker and
//!   removes: the sandbox can't write the session's tool-output folder, and the project isn't the place for it.
//! - It runs project code, so it runs exactly as bash does: [`crate::bash::run_in_project`] with a [`BashInput`]
//!   built from the command (sandbox, `.git` guard, protected files, notes), never on the host. It is asked like that
//!   bash command too: same kind (`Execute`), same `auto_safe`/`auto_sandboxed`, network and provenance rules, and
//!   bash's scope key for the command shown (`bash::<command>`, as `wait`'s command condition), so an "always"
//!   answers both and `--approve network` covers both. It never passes the person's secrets: a command that names
//!   one is refused.
//! - The command is worked out again from the project's files when the call runs; when it isn't the one the approval
//!   showed (`.marv/test.json` changed while the person was deciding), the call is refused rather than run.
//! - The last run's failures are kept for the session ([`TestRuns`]), so `failed: true` runs only those. A failing test
//!   is run once more right away, in the same call ([`FLAKY_RERUN_MAX`] at most); one that passes then is marked
//!   flaky and not kept as a failure.
//! - The model reads counts, then each failure (id, `file:line`, message, the end of its output), at most
//!   [`MAX_FAILURES_SHOWN`]; the whole output is saved to the session's tool-output folder and named.
//! - Not in plan mode (it runs commands). Subagents have it (`marv_session::agents::SUBAGENT_TOOLS`), each with its own
//!   last run. In the tool list it comes just before bash, so process keeps its place right after bash (Marv's order).

pub mod parse;

use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::bash::{Bash, BashInput, CommandResult, MAX_TIMEOUT_S, format_output_with, timeout_within_deadline};
use crate::output::cut_for_call;
use crate::repair::repair_timeout_field;
use crate::types::{Preview, Repaired, Scope, Tool, ToolContext, ToolError, ToolOutput};
use parse::{Case, Status};

/// Where a project sets its test command.
pub const CONFIG: &str = ".marv/test.json";
/// A whole suite takes longer than bash's 120 s default.
pub const DEFAULT_TIMEOUT_S: u64 = 300;
/// Failures shown in full; the rest are named only.
pub const MAX_FAILURES_SHOWN: usize = 20;
/// At most this many failures are run again to spot flaky ones; more than that is a real breakage, not flakiness.
pub const FLAKY_RERUN_MAX: usize = 10;
const MESSAGE_LINES: usize = 12;
const OUTPUT_LINES: usize = 20;
const LINE_CHARS: usize = 300;

/// The runners Marv reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framework {
    Cargo,
    Pytest,
    Go,
    Jest,
    Vitest,
    Rspec,
}

const FRAMEWORKS: [Framework; 6] =
    [Framework::Cargo, Framework::Pytest, Framework::Go, Framework::Jest, Framework::Vitest, Framework::Rspec];

impl Framework {
    pub fn name(self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::Pytest => "pytest",
            Self::Go => "go",
            Self::Jest => "jest",
            Self::Vitest => "vitest",
            Self::Rspec => "rspec",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        FRAMEWORKS.into_iter().find(|f| f.name() == name)
    }

    /// The runner a command runs, from its words (`uv run pytest` is pytest).
    fn guess(command: &str) -> Option<Self> {
        let words: Vec<&str> = command.split_whitespace().collect();
        let has = |w: &str| words.iter().any(|x| *x == w || x.ends_with(&format!("/{w}")));
        let pair = |a: &str, b: &str| words.windows(2).any(|p| (p[0] == a || p[0].ends_with(&format!("/{a}"))) && p[1] == b);
        if pair("cargo", "test") {
            Some(Self::Cargo)
        } else if pair("go", "test") {
            Some(Self::Go)
        } else if has("vitest") {
            Some(Self::Vitest)
        } else if has("jest") {
            Some(Self::Jest)
        } else if has("pytest") || pair("-m", "pytest") {
            Some(Self::Pytest)
        } else if has("rspec") {
            Some(Self::Rspec)
        } else {
            None
        }
    }

    /// Whether results come in a report file (`$MARV_TEST_REPORT`) rather than on stdout.
    fn writes_report(self) -> bool {
        matches!(self, Self::Pytest | Self::Jest | Self::Vitest | Self::Rspec)
    }
}

/// The runner the project's files point to, in this order.
pub fn detect(root: &Path) -> Option<Framework> {
    let read = |name: &str| std::fs::read_to_string(root.join(name)).ok();
    let exists = |name: &str| root.join(name).exists();
    if exists("Cargo.toml") {
        return Some(Framework::Cargo);
    }
    if exists("go.mod") {
        return Some(Framework::Go);
    }
    if let Some(package) = read("package.json").and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        let has = |dep: &str| ["dependencies", "devDependencies"].iter().any(|k| package[k].get(dep).is_some());
        if has("vitest") {
            return Some(Framework::Vitest);
        }
        if has("jest") {
            return Some(Framework::Jest);
        }
    }
    let mentions = |name: &str| read(name).is_some_and(|t| t.contains("pytest"));
    if exists("pytest.ini")
        || exists("conftest.py")
        || exists("tests/conftest.py")
        || ["pyproject.toml", "setup.cfg", "tox.ini"].iter().any(|n| mentions(n))
    {
        return Some(Framework::Pytest);
    }
    if exists(".rspec") || (exists("Gemfile") && exists("spec")) {
        return Some(Framework::Rspec);
    }
    None
}

/// The command a runner starts with when `.marv/test.json` doesn't say.
fn default_base(framework: Framework, root: &Path) -> String {
    match framework {
        Framework::Cargo => "cargo test".into(),
        Framework::Go => "go test ./...".into(),
        // --no-install: offline in the sandbox, a missing runner should fail at once, not try the registry.
        Framework::Jest => "npx --no-install jest".into(),
        Framework::Vitest => "npx --no-install vitest run".into(),
        Framework::Pytest if root.join(".venv/bin/python").exists() => ".venv/bin/python -m pytest".into(),
        Framework::Pytest => "python3 -m pytest".into(),
        Framework::Rspec if root.join("Gemfile").exists() => "bundle exec rspec".into(),
        Framework::Rspec => "rspec".into(),
    }
}

/// Single-quoted for the shell: test ids and filters come from the model and from the project's own output.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Which tests a run takes.
enum Selection<'a> {
    All,
    Filter(&'a str),
    Cases(&'a [Case]),
}

/// The command for `framework`: `base` with the runner's machine-readable flags and the selection added at the end.
fn build(framework: Framework, base: &str, selection: &Selection) -> String {
    const REPORT: &str = "\"$MARV_TEST_REPORT\"";
    let ids = |cases: &[Case]| cases.iter().map(|c| quote(&c.select)).collect::<Vec<_>>().join(" ");
    let mut names: Vec<&str> = match selection {
        Selection::Cases(cases) => cases.iter().map(|c| c.select.as_str()).collect(),
        _ => Vec::new(),
    };
    names.sort();
    names.dedup();
    let alternatives = |names: &[&str]| names.iter().map(|n| regex::escape(n)).collect::<Vec<_>>().join("|");
    match framework {
        Framework::Cargo => {
            // --no-fail-fast: every test binary runs even when one has failures. Cargo's own flags go before `--`,
            // libtest's after; a configured command may already have a `--`.
            let args = match selection {
                Selection::All => String::new(),
                Selection::Filter(filter) => quote(filter),
                Selection::Cases(cases) => format!("--exact {}", ids(cases)),
            };
            match base.split_once(" -- ") {
                Some((head, tail)) => {
                    format!("{head} --no-fail-fast -- {tail}{}", if args.is_empty() { args } else { format!(" {args}") })
                }
                None if args.is_empty() => format!("{base} --no-fail-fast"),
                None => format!("{base} --no-fail-fast -- {args}"),
            }
        }
        Framework::Go => match selection {
            Selection::All => format!("{base} -json"),
            Selection::Filter(filter) => format!("{base} -json -run {}", quote(filter)),
            Selection::Cases(_) => format!("{base} -json -run {}", quote(&format!("^({})$", alternatives(&names)))),
        },
        Framework::Pytest => {
            let command = format!("{base} -o junit_family=xunit1 --junitxml={REPORT}");
            match selection {
                Selection::All => command,
                Selection::Filter(filter) => format!("{command} -k {}", quote(filter)),
                Selection::Cases(cases) => format!("{command} {}", ids(cases)),
            }
        }
        Framework::Jest | Framework::Vitest => {
            let command = if framework == Framework::Jest {
                format!("{base} --json --outputFile={REPORT}")
            } else {
                format!("{base} --reporter=json --outputFile={REPORT}")
            };
            match selection {
                Selection::All => command,
                Selection::Filter(filter) => format!("{command} -t {}", quote(filter)),
                Selection::Cases(cases) => {
                    let mut files: Vec<&str> = cases.iter().filter_map(|c| c.file.as_deref()).collect();
                    files.sort();
                    files.dedup();
                    let files = files.iter().map(|f| quote(f)).collect::<Vec<_>>().join(" ");
                    format!("{command} {files} -t {}", quote(&format!("^(?:{})$", alternatives(&names))))
                }
            }
        }
        Framework::Rspec => {
            let command = format!("{base} --format progress --format json --out {REPORT}");
            match selection {
                Selection::All => command,
                Selection::Filter(filter) => format!("{command} -e {}", quote(filter)),
                Selection::Cases(cases) => format!("{command} {}", ids(cases)),
            }
        }
    }
}

/// `.marv/test.json`.
#[derive(Debug, Deserialize)]
struct Config {
    command: String,
    framework: Option<String>,
}

fn read_config(root: &Path) -> Result<Option<Config>, String> {
    let Ok(text) = std::fs::read_to_string(root.join(CONFIG)) else { return Ok(None) };
    let config: Config = serde_json::from_str(&text).map_err(|e| {
        format!("{CONFIG} isn't valid ({e}). It looks like {{\"command\": \"uv run pytest\", \"framework\": \"pytest\"}}.")
    })?;
    if config.command.trim().is_empty() {
        return Err(format!("{CONFIG}: command is empty."));
    }
    Ok(Some(config))
}

/// What a call runs: the runner (None: one Marv doesn't read) and the command shown, asked about and run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub framework: Option<Framework>,
    /// The command before Marv's flags, kept for `failed: true`.
    pub base: String,
    pub command: String,
}

/// A run's failures, kept for `failed: true`.
#[derive(Debug, Clone)]
struct LastRun {
    framework: Framework,
    base: String,
    failed: Vec<Case>,
}

/// The session's test runs: the last run's failures, and the command the last approval showed.
#[derive(Debug, Default)]
pub struct TestRuns(Mutex<RunsState>);

#[derive(Debug, Default)]
struct RunsState {
    last: Option<LastRun>,
    previewed: Option<String>,
}

impl TestRuns {
    fn state(&self) -> std::sync::MutexGuard<'_, RunsState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// The last run's failures that `failed: true` would run again.
    pub fn failed_ids(&self) -> Vec<String> {
        self.state().last.as_ref().map(|l| l.failed.iter().map(|c| c.id.clone()).collect()).unwrap_or_default()
    }
    /// Forgets the last run (a new conversation: its model never saw those failures).
    pub fn forget(&self) {
        *self.state() = RunsState::default();
    }
}

const NO_RUNNER: &str = "No test runner found here (looked for Cargo.toml, go.mod, vitest or jest in package.json, a pytest config, .rspec). Set the command in .marv/test.json, e.g. {\"command\": \"make test\"}, or run the tests with bash.";
const NO_FAILURES: &str =
    "There are no failing tests from an earlier test run in this conversation to run again. Run test without failed first.";

/// What a call runs, worked out from its input, the project's files and the last run.
pub fn plan(input: &TestInput, ctx: &ToolContext) -> Result<Plan, String> {
    let plan = if input.failed == Some(true) {
        let last = ctx.test_runs.state().last.clone().ok_or(NO_FAILURES)?;
        let cases: Vec<Case> = last.failed.into_iter().filter(|c| !c.select.is_empty()).collect();
        if cases.is_empty() {
            return Err(NO_FAILURES.into());
        }
        let command = build(last.framework, &last.base, &Selection::Cases(&cases));
        Plan { framework: Some(last.framework), base: last.base, command }
    } else {
        let requested = match input.framework.as_deref() {
            Some(name) => Some(Framework::from_name(name).ok_or_else(|| format!("framework: unknown runner \"{name}\""))?),
            None => None,
        };
        let config = read_config(&ctx.root)?;
        let configured = config.as_ref().and_then(|c| match c.framework.as_deref() {
            Some(name) => Framework::from_name(name),
            None => Framework::guess(&c.command),
        });
        let (framework, base) = match (requested, config) {
            (Some(f), Some(c)) if configured == Some(f) => (Some(f), c.command),
            (Some(f), _) => (Some(f), default_base(f, &ctx.root)),
            (None, Some(c)) => (configured, c.command),
            (None, None) => {
                let f = detect(&ctx.root).ok_or(NO_RUNNER)?;
                (Some(f), default_base(f, &ctx.root))
            }
        };
        let selection = match input.filter.as_deref() {
            Some(filter) => Selection::Filter(filter),
            None => Selection::All,
        };
        let command = match framework {
            Some(f) => build(f, &base, &selection),
            None if input.filter.is_some() => {
                return Err(format!(
                    "Marv doesn't know how to filter `{base}`'s tests. Set \"framework\" in {CONFIG}, or run it with bash."
                ));
            }
            None => base.clone(),
        };
        Plan { framework, base, command }
    };
    if !crate::secrets::referenced(&plan.command).is_empty() {
        return Err(
            "The test command names a secret ($MARV_SECRET_…), and the test tool doesn't pass secrets. Run it with bash.".into(),
        );
    }
    Ok(plan)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestInput {
    pub filter: Option<String>,
    pub failed: Option<bool>,
    pub framework: Option<String>,
    pub timeout: Option<u64>,
    pub network: Option<bool>,
}

/// The bash call a test run stands in for: what decides its approval and how it runs.
fn as_bash(input: &TestInput, command: &str) -> BashInput {
    BashInput { command: command.into(), timeout: input.timeout, network: input.network, git_write: None, sandbox: None }
}

/// The shell text that runs `plan`: for a runner with a report file, a temporary folder for it, then the report
/// printed between two markers and the folder removed, keeping the command's own exit code.
fn script(plan: &Plan, marker: &str) -> String {
    if !plan.framework.is_some_and(Framework::writes_report) {
        return plan.command.clone();
    }
    format!(
        "export MARV_TEST_REPORT=\"$(mktemp -d \"${{TMPDIR:-/tmp}}/test-report.XXXXXX\")/report\"\n{}\n__marv_status=$?\nprintf '\\n%s\\n' '{marker}'\ncat \"$MARV_TEST_REPORT\" 2>/dev/null\nprintf '\\n%s\\n' '{marker}'\nrm -rf \"${{MARV_TEST_REPORT%/report}}\"\nexit $__marv_status",
        plan.command
    )
}

/// The report between the markers, and the output around it.
fn split_report(output: &str, marker: &str) -> (String, Option<String>) {
    let line = format!("\n{marker}\n");
    let Some(start) = output.find(&line) else { return (output.to_string(), None) };
    let after = &output[start + line.len()..];
    let Some(end) = after.find(&line) else { return (output[..start].to_string(), Some(after.to_string())) };
    (format!("{}{}", &output[..start], &after[end + line.len()..]), Some(after[..end].to_string()))
}

/// One run of the tests.
struct Ran {
    result: CommandResult,
    source: marv_core::Provenance,
    /// None: nothing could be read (a build error, an unknown runner, a timeout before the report).
    cases: Option<Vec<Case>>,
    seconds: f64,
}

async fn execute(plan: &Plan, input: &TestInput, ctx: &ToolContext) -> Result<Ran, ToolError> {
    let marker = format!(
        "--- marv test report {:x} ---",
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
    );
    let timeout = timeout_within_deadline(input.timeout.unwrap_or(DEFAULT_TIMEOUT_S), ctx.deadline);
    let started = Instant::now();
    let (mut result, source, _) = crate::bash::run_in_project(&as_bash(input, &script(plan, &marker)), ctx, timeout).await?;
    let seconds = started.elapsed().as_secs_f64();
    let (output, report) = split_report(&result.output, &marker);
    result.output = output;
    let root = ctx.root.to_string_lossy();
    let cases = plan.framework.map(|f| match f {
        Framework::Cargo => parse::cargo(&result.output),
        Framework::Go => parse::go(&result.output),
        Framework::Pytest => parse::junit(report.as_deref().unwrap_or("")),
        Framework::Jest | Framework::Vitest => parse::jest(report.as_deref().unwrap_or(""), &root),
        Framework::Rspec => parse::rspec(report.as_deref().unwrap_or("")),
    });
    Ok(Ran { result, source, cases: cases.filter(|c| !c.is_empty()), seconds })
}

pub struct TestTool;

pub const TEST_DESCRIPTION: &str = "Run the project's tests and get the results in short: the counts, then each failing test with its file:line, message and the end of its output. Prefer it to bash for running tests. The runner (cargo, pytest, go test, vitest, jest, rspec) is found from the project's files; .marv/test.json sets the command, e.g. {\"command\": \"uv run pytest\", \"framework\": \"pytest\"}. A failing test is run once more right away and marked flaky if it then passes. Runs in the sandbox and is asked like the same bash command.";

#[async_trait]
impl Tool for TestTool {
    type Input = TestInput;

    fn name(&self) -> &str {
        "test"
    }
    fn description(&self) -> &str {
        TEST_DESCRIPTION
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "filter": {"type": "string", "minLength": 1, "description": "Run only the tests this matches, with the runner's own filter (cargo's name filter, pytest -k, go -run, jest/vitest -t, rspec -e)."},
                "failed": {"type": "boolean", "description": "true runs only the tests that failed in the last test run, e.g. after a fix."},
                "framework": {"type": "string", "enum": FRAMEWORKS.iter().map(|f| f.name()).collect::<Vec<_>>(), "description": "The runner, when the project has more than one."},
                "timeout": {"type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_S, "description": format!("Seconds before it's stopped. Default {DEFAULT_TIMEOUT_S}.")},
                "network": {"type": "boolean", "description": "Allow network access, as for bash. Off by default; asking for it makes the user approve the run."}
            },
            "additionalProperties": false
        })
    }
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Execute
    }
    fn check(&self, input: &TestInput) -> Result<(), String> {
        if input.filter.as_deref().is_some_and(str::is_empty) {
            return Err("filter: must not be empty".into());
        }
        if input.failed == Some(true) && (input.filter.is_some() || input.framework.is_some()) {
            return Err("failed: true runs the last run's failures again; leave out filter and framework".into());
        }
        if let Some(name) = input.framework.as_deref()
            && Framework::from_name(name).is_none()
        {
            return Err(format!("framework: must be one of {}", FRAMEWORKS.map(Framework::name).join(", ")));
        }
        if input.timeout.is_some_and(|t| !(1..=MAX_TIMEOUT_S).contains(&t)) {
            return Err(format!("timeout: must be between 1 and {MAX_TIMEOUT_S}"));
        }
        Ok(())
    }
    fn label(&self, input: &TestInput) -> String {
        match (&input.filter, input.failed) {
            (_, Some(true)) => "failed tests".into(),
            (Some(filter), _) => format!("tests matching {filter}"),
            _ => "all tests".into(),
        }
    }
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::Project
    }
    // From here on, bash's answers for the same command: a test run is asked and confined like it.
    fn provenance_in(&self, input: &TestInput, ctx: &ToolContext) -> marv_core::Provenance {
        Bash.provenance_in(&as_bash(input, ""), ctx)
    }
    fn uses_network(&self, input: &TestInput) -> bool {
        Bash.uses_network(&as_bash(input, ""))
    }
    fn uses_network_in(&self, input: &TestInput, ctx: &ToolContext) -> bool {
        Bash.uses_network_in(&as_bash(input, ""), ctx)
    }
    fn auto_safe(&self, input: &TestInput, ctx: &ToolContext) -> bool {
        Bash.auto_safe(&as_bash(input, ""), ctx)
    }
    fn auto_sandboxed(&self, input: &TestInput, ctx: &ToolContext) -> bool {
        Bash.auto_sandboxed(&as_bash(input, ""), ctx)
    }
    /// Bash's key for the command shown (`bash::cargo test --no-fail-fast`): an "always" answers both tools.
    fn scope_in(&self, input: &TestInput, ctx: &ToolContext) -> Option<Scope> {
        let plan = plan(input, ctx).ok()?;
        Bash.scope_in(&as_bash(input, &plan.command), ctx)
    }
    fn repair(&self, raw: &Value, _ctx: &ToolContext) -> Option<Repaired> {
        repair_timeout_field(raw, MAX_TIMEOUT_S)
    }

    async fn preview(&self, input: &TestInput, ctx: &ToolContext) -> Result<Preview, ToolError> {
        let plan = plan(input, ctx).map_err(ToolError::new)?;
        // Bash's card for the same command (without its secrets line: `plan` refuses a command that names one).
        let mut preview = Bash.preview_without_secrets(&as_bash(input, &plan.command), ctx)?;
        preview.title = "Run the tests".into();
        if plan.framework.is_some() {
            let again = "failing tests run once more to spot flaky ones";
            preview.note = Some(preview.note.take().map_or(again.to_string(), |n| format!("{n} · {again}")));
        }
        ctx.test_runs.state().previewed = Some(plan.command);
        Ok(preview)
    }

    async fn run(&self, input: &TestInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let plan = plan(input, ctx).map_err(ToolError::new)?;
        let previewed = ctx.test_runs.state().previewed.take();
        if let Some(shown) = previewed.filter(|shown| *shown != plan.command) {
            return Err(ToolError::new(format!(
                "The test command changed after it was shown for approval (`{shown}`, now `{}`), so it wasn't run. Call test again to be asked about the new one.",
                plan.command
            )));
        }
        let first = execute(&plan, input, ctx).await?;
        let Some(framework) = plan.framework else {
            let text = format!(
                "Marv doesn't read this runner's results, so here is its output.\n$ {}\n\n{}",
                plan.command,
                format_output_with(&first.result, |t| cut_for_call(t, ctx, first.source))
            );
            let mut out = ToolOutput::ok(text, exit_summary(&first.result));
            out.provenance = first.source;
            return Ok(out);
        };
        let Some(cases) = first.cases.clone() else {
            let text = format!(
                "Marv couldn't read any test results from this run (a build error, a missing runner, or it was stopped before the end). The command's output:\n$ {}\n\n{}",
                plan.command,
                format_output_with(&first.result, |t| cut_for_call(t, ctx, first.source))
            );
            let mut out = ToolOutput::ok(text, format!("no results · {}", exit_summary(&first.result)));
            out.provenance = first.source;
            return Ok(out);
        };
        let failed: Vec<Case> = cases.iter().filter(|c| c.status == Status::Failed).cloned().collect();
        let selectable: Vec<Case> = failed.iter().filter(|c| !c.select.is_empty()).cloned().collect();
        // The immediate rerun: the same command for the failures alone. Nothing has changed in between, so a test that
        // passes now is flaky, not fixed.
        let mut flaky: Vec<String> = Vec::new();
        let mut source = first.source;
        if !selectable.is_empty()
            && selectable.len() <= FLAKY_RERUN_MAX
            && !first.result.timed_out
            && !first.result.aborted
            && !ctx.aborted()
        {
            let again = Plan { command: build(framework, &plan.base, &Selection::Cases(&selectable)), ..plan.clone() };
            if let Ok(rerun) = execute(&again, input, ctx).await {
                source = source.least_trusted(rerun.source);
                if let Some(rerun_cases) = rerun.cases {
                    flaky = selectable
                        .iter()
                        .filter(|f| rerun_cases.iter().any(|r| r.id == f.id && r.status == Status::Passed))
                        .map(|f| f.id.clone())
                        .collect();
                }
            }
        }
        let still_failing: Vec<Case> = failed.iter().filter(|c| !flaky.contains(&c.id)).cloned().collect();
        ctx.test_runs.state().last = Some(LastRun { framework, base: plan.base.clone(), failed: still_failing.clone() });

        let count = |s: Status| cases.iter().filter(|c| c.status == s).count();
        let (passed, skipped) = (count(Status::Passed), count(Status::Skipped));
        let mut counts = vec![format!("{} failed", still_failing.len()), format!("{passed} passed")];
        if skipped > 0 {
            counts.push(format!("{skipped} skipped"));
        }
        if !flaky.is_empty() {
            counts.push(format!("{} flaky", flaky.len()));
        }
        let ending = match (first.result.timed_out, first.result.exit_code) {
            (true, _) => " · timed out".to_string(),
            (false, Some(code)) => format!(" · exit code {code}"),
            (false, None) => " · stopped".to_string(),
        };
        let mut text =
            format!("{}: {} in {:.1}s{ending}\n$ {}", framework.name(), counts.join(", "), first.seconds, plan.command);
        for case in still_failing.iter().take(MAX_FAILURES_SHOWN) {
            text.push_str(&format!("\n\nFAILED {}", case.id));
            if let Some(at) = &case.location {
                text.push_str(&format!("\n  at {at}"));
            }
            if !case.message.is_empty() {
                text.push_str(&format!("\n{}", indent(&head_lines(&case.message, MESSAGE_LINES), "  ")));
            }
            // The message is often the output's last lines again (pytest's `E` lines, a go `t.Error`).
            if !case.output.is_empty() && case.output.trim() != case.message.trim() {
                text.push_str(&format!("\n  output:\n{}", indent(&tail_lines(&case.output, OUTPUT_LINES), "    ")));
            }
        }
        if still_failing.len() > MAX_FAILURES_SHOWN {
            let rest: Vec<&str> = still_failing[MAX_FAILURES_SHOWN..].iter().map(|c| c.id.as_str()).collect();
            text.push_str(&format!("\n\n{} more failed: {}", rest.len(), rest.join(", ")));
        }
        for id in &flaky {
            text.push_str(&format!("\n\nFLAKY {id}: failed, then passed when run again right away."));
        }
        if still_failing.is_empty() && first.result.exit_code.is_some_and(|c| c != 0) && !first.result.timed_out {
            text.push_str(&format!(
                "\n\nThe command exited with code {} although no test failed. The end of its output:\n{}",
                first.result.exit_code.unwrap_or_default(),
                indent(&tail_lines(&first.result.output, OUTPUT_LINES * 2), "  ")
            ));
        }
        if first.result.timed_out {
            text.push_str(
                "\n\nThe run timed out, so these are the results of the tests that finished. Set a longer timeout, or a filter.",
            );
        }
        if !still_failing.is_empty() || first.result.exit_code != Some(0) {
            if let (Some(dir), Some(call_id)) = (&ctx.tool_output, &ctx.call_id)
                && let Ok(path) = crate::output::spill_whole(&first.result.output, dir, call_id, source)
            {
                text.push_str(&format!("\n\nFull output: {} (read_file or grep it).", path.display()));
            }
            if still_failing.iter().any(|c| !c.select.is_empty()) {
                text.push_str("\nTo run only the failing tests again: test with failed: true.");
            }
        }
        let summary = if still_failing.is_empty() {
            format!("{passed} passed{}", if flaky.is_empty() { String::new() } else { format!(" · {} flaky", flaky.len()) })
        } else {
            format!("{} failed · {passed} passed", still_failing.len())
        };
        let mut out = ToolOutput::ok(cut_for_call(&text, ctx, source), summary);
        out.provenance = source;
        Ok(out)
    }
}

fn exit_summary(result: &CommandResult) -> String {
    match (result.timed_out, result.exit_code) {
        (true, _) => "timed out".into(),
        (false, Some(code)) => format!("exit {code}"),
        (false, None) => "stopped".into(),
    }
}

fn clip(line: &str) -> String {
    if line.chars().count() <= LINE_CHARS {
        return line.to_string();
    }
    format!("{}…", line.chars().take(LINE_CHARS).collect::<String>())
}

/// The first `n` lines, each clipped, and how many were left out.
fn head_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<String> = lines.iter().take(n).map(|l| clip(l)).collect();
    if lines.len() > n {
        out.push(format!("… ({} more lines)", lines.len() - n));
    }
    out.join("\n")
}

/// The last `n` lines, each clipped, after how many were left out: a failure's cause is usually at the end.
fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let skip = lines.len().saturating_sub(n);
    let mut out: Vec<String> = Vec::new();
    if skip > 0 {
        out.push(format!("… ({skip} lines before)"));
    }
    out.extend(lines[skip..].iter().map(|l| clip(l)));
    out.join("\n")
}

fn indent(text: &str, by: &str) -> String {
    text.lines().map(|l| if l.is_empty() { String::new() } else { format!("{by}{l}") }).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests;
