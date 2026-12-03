//! Reading a test run's results: one parser per runner, each turning its machine-readable output into [`Case`]s.
//!
//! - cargo: libtest's stable text (`test a::b ... FAILED`, the `---- a::b stdout ----` blocks, the panic line). Its
//!   JSON (`--format json`) needs a nightly toolchain (`-Z unstable-options`), so it isn't used.
//! - pytest: its JUnit XML (`--junitxml`, `junit_family=xunit1`, which keeps each case's `file`).
//! - go: `go test -json` events, one JSON object a line.
//! - jest and vitest: the jest-shaped JSON report both write (`--json` / `--reporter=json`, `--outputFile`).
//! - rspec: `--format json`.
//!
//! Every parser is tolerant: what it can't read is skipped, and a run it reads nothing from is shown raw by the tool.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::documents::xml::{Ev, walk};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Passed,
    Failed,
    Skipped,
}

/// One test's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Case {
    /// How the model reads it: the runner's own name for the test.
    pub id: String,
    /// What selects it in a rerun (cargo's exact name, pytest's node id, rspec's example id, go's top-level test name,
    /// jest's full name); empty when it can't be selected alone (a file that failed to load).
    pub select: String,
    /// jest and vitest: the test file, which a rerun names along with `-t`.
    pub file: Option<String>,
    /// `file:line` of the failure, when the runner says.
    pub location: Option<String>,
    pub status: Status,
    /// The assertion message.
    pub message: String,
    /// What the test printed, or the traceback.
    pub output: String,
}

impl Case {
    fn new(id: impl Into<String>, select: impl Into<String>, status: Status) -> Self {
        Self {
            id: id.into(),
            select: select.into(),
            file: None,
            location: None,
            status,
            message: String::new(),
            output: String::new(),
        }
    }
}

static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]").unwrap());

/// Colour codes out: jest and vitest colour their failure messages even in a report file.
pub fn strip_ansi(text: &str) -> String {
    ANSI.replace_all(text, "").into_owned()
}

/// A path as the project knows it: `root/` taken off the front.
fn relative(path: &str, root: &str) -> String {
    let root = root.trim_end_matches('/');
    path.strip_prefix(root).and_then(|p| p.strip_prefix('/')).unwrap_or(path).to_string()
}

// --- cargo ---

static CARGO_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^test (.+?) \.\.\. (ok|FAILED|ignored\b.*)$").unwrap());
static CARGO_BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^---- (.+?) stdout ----$").unwrap());
/// Rust 1.73+: `thread 'a::b' panicked at src/lib.rs:10:5:` and the message on the lines after.
static PANIC_AT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^thread '.*' panicked at (\S+?):(\d+):\d+:$").unwrap());
/// Before 1.73: `thread 'a::b' panicked at 'message', src/lib.rs:10:5`.
static PANIC_OLD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^thread '.*' panicked at '(.*)', (\S+?):(\d+):\d+$").unwrap());

/// libtest's text, from every test binary (and the doc-tests) of a `cargo test`.
pub fn cargo(output: &str) -> Vec<Case> {
    let mut cases: Vec<Case> = Vec::new();
    let mut blocks: HashMap<String, Vec<&str>> = HashMap::new();
    let mut current: Option<String> = None;
    for line in output.lines() {
        if let Some(c) = CARGO_LINE.captures(line) {
            let status = match &c[2] {
                "ok" => Status::Passed,
                "FAILED" => Status::Failed,
                _ => Status::Skipped,
            };
            cases.push(Case::new(&c[1], &c[1], status));
            current = None;
            continue;
        }
        if let Some(c) = CARGO_BLOCK.captures(line) {
            current = Some(c[1].to_string());
            continue;
        }
        // The list of failed names after the blocks, and the binary's summary, end a block.
        if line == "failures:" || line.starts_with("test result: ") {
            current = None;
            continue;
        }
        if let Some(name) = &current {
            blocks.entry(name.clone()).or_default().push(line);
        }
    }
    for case in cases.iter_mut().filter(|c| c.status == Status::Failed) {
        let Some(lines) = blocks.remove(&case.id) else { continue };
        let mut message = Vec::new();
        let mut output = Vec::new();
        let mut in_message = false;
        for line in lines {
            if let Some(c) = PANIC_AT.captures(line) {
                case.location = Some(format!("{}:{}", &c[1], &c[2]));
                in_message = true;
            } else if let Some(c) = PANIC_OLD.captures(line) {
                case.location = Some(format!("{}:{}", &c[2], &c[3]));
                message.push(c[1].to_string());
            } else if in_message && line.starts_with("note: run with `RUST_BACKTRACE") {
                in_message = false;
            } else if in_message {
                message.push(line.to_string());
            } else if !line.starts_with("note: run with `RUST_BACKTRACE") {
                output.push(line.to_string());
            }
        }
        case.message = message.join("\n").trim().to_string();
        case.output = output.join("\n").trim().to_string();
    }
    cases
}

// --- pytest (JUnit XML) ---

/// The last `file.py:line: ` of a traceback: where the assertion failed.
static PY_LOCATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^(\S+?\.py):(\d+): ").unwrap());

/// pytest's JUnit XML (xunit1). The node id is rebuilt from `file` and `classname` (`tests/a.py` + `tests.a.TestX` +
/// `test_y` is `tests/a.py::TestX::test_y`), which is what selects it again.
pub fn junit(xml: &str) -> Vec<Case> {
    let mut cases = Vec::new();
    let mut case: Option<Case> = None;
    // The child whose text is being read: "failure"/"error" goes to the output, "system-out"/"system-err" too.
    let mut reading: Option<Vec<u8>> = None;
    let _ = walk(xml, "the report", |ev| {
        match &ev {
            Ev::Open { name, empty, .. } if name == b"testcase" => {
                let name_attr = ev.attr(b"name").unwrap_or("").to_string();
                let classname = ev.attr(b"classname").unwrap_or("").to_string();
                let file = ev.attr(b"file").map(str::to_string);
                let id = pytest_id(file.as_deref(), &classname, &name_attr);
                let mut c = Case::new(id.clone(), id, Status::Passed);
                // xunit1's `line` is 0-based.
                if let (Some(file), Some(line)) = (&file, ev.attr(b"line").and_then(|l| l.parse::<u32>().ok())) {
                    c.location = Some(format!("{file}:{}", line + 1));
                }
                c.file = file;
                if *empty {
                    cases.push(c);
                } else {
                    case = Some(c);
                }
            }
            Ev::Open { name, empty, .. } if case.is_some() => {
                let c = case.as_mut().unwrap();
                match name.as_slice() {
                    b"failure" | b"error" => {
                        c.status = Status::Failed;
                        if c.message.is_empty() {
                            c.message = ev.attr(b"message").unwrap_or("").trim().to_string();
                        }
                    }
                    b"skipped" => c.status = Status::Skipped,
                    _ => {}
                }
                if !*empty {
                    reading = Some(name.clone());
                }
            }
            Ev::Text(text) if case.is_some() && reading.is_some() => {
                let c = case.as_mut().unwrap();
                if matches!(reading.as_deref(), Some(b"failure" | b"error" | b"system-out" | b"system-err")) {
                    if !c.output.is_empty() {
                        c.output.push('\n');
                    }
                    c.output.push_str(text.trim_end());
                }
            }
            Ev::Close(name) if name == b"testcase" => {
                if let Some(mut c) = case.take() {
                    if c.status == Status::Failed
                        && let Some(at) = PY_LOCATION.captures_iter(&c.output).last()
                    {
                        c.location = Some(format!("{}:{}", &at[1], &at[2]));
                    }
                    cases.push(c);
                }
                reading = None;
            }
            Ev::Close(_) => reading = None,
            _ => {}
        }
        true
    });
    cases
}

fn pytest_id(file: Option<&str>, classname: &str, name: &str) -> String {
    let file = match file {
        Some(f) => f.to_string(),
        // Without `file` (xunit2), `classname` is the module's dotted path, possibly with classes after it.
        None if classname.is_empty() => return name.to_string(),
        None => format!("{}.py", classname.replace('.', "/")),
    };
    let module = file.trim_end_matches(".py").replace('/', ".");
    let classes: Vec<&str> =
        classname.strip_prefix(&module).map(|rest| rest.split('.').filter(|p| !p.is_empty()).collect()).unwrap_or_default();
    let mut id = file;
    for class in classes {
        id.push_str("::");
        id.push_str(class);
    }
    if !name.is_empty() {
        id.push_str("::");
        id.push_str(name);
    }
    id
}

// --- go test -json ---

/// `    math_test.go:12: got 3, want 4`: where `t.Error` and friends were called.
static GO_LOCATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s+(\S+\.go):(\d+): ?(.*)$").unwrap());

/// `go test -json`'s events. A test whose subtests failed isn't listed as a failure of its own (its subtests are); a
/// package that failed without a failing test (it didn't build) is one, with its output.
pub fn go(output: &str) -> Vec<Case> {
    #[derive(Default)]
    struct Pkg {
        output: String,
        failed: bool,
    }
    let mut outputs: HashMap<(String, String), String> = HashMap::new();
    let mut ended: Vec<(String, String, Status)> = Vec::new();
    let mut packages: HashMap<String, Pkg> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut stray = String::new();
    for line in output.lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            if !line.trim().is_empty() {
                stray.push_str(line);
                stray.push('\n');
            }
            continue;
        };
        let action = event["Action"].as_str().unwrap_or("");
        let package = event["Package"].as_str().or(event["ImportPath"].as_str()).unwrap_or("").to_string();
        let test = event["Test"].as_str().unwrap_or("").to_string();
        let text = event["Output"].as_str().unwrap_or("");
        if !package.is_empty() && !packages.contains_key(&package) {
            order.push(package.clone());
        }
        let pkg = packages.entry(package.clone()).or_default();
        match (action, test.is_empty()) {
            ("output" | "build-output", true) => pkg.output.push_str(text),
            ("output", false) => outputs.entry((package, test)).or_default().push_str(text),
            ("fail" | "build-fail", true) => pkg.failed = true,
            ("pass", false) => ended.push((package, test, Status::Passed)),
            ("fail", false) => ended.push((package, test, Status::Failed)),
            ("skip", false) => ended.push((package, test, Status::Skipped)),
            _ => {}
        }
    }
    let failed_parents: Vec<(String, String)> = ended
        .iter()
        .filter(|(_, _, s)| *s == Status::Failed)
        .filter_map(|(p, t, _)| t.rsplit_once('/').map(|(parent, _)| (p.clone(), parent.to_string())))
        .collect();
    let mut cases = Vec::new();
    for (package, test, status) in &ended {
        let has_failed_child =
            failed_parents.iter().any(|(p, parent)| p == package && (parent == test || parent.starts_with(&format!("{test}/"))));
        if *status == Status::Failed && has_failed_child {
            continue;
        }
        let top = test.split('/').next().unwrap_or(test);
        let mut case = Case::new(format!("{test} ({package})"), top, *status);
        if *status == Status::Failed {
            let text = outputs.get(&(package.clone(), test.clone())).map(String::as_str).unwrap_or("");
            let lines: Vec<&str> = text
                .lines()
                .filter(|l| {
                    let t = l.trim_start();
                    !(t.starts_with("=== RUN")
                        || t.starts_with("=== PAUSE")
                        || t.starts_with("=== CONT")
                        || t.starts_with("--- "))
                })
                .collect();
            if let Some(at) = lines.iter().position(|l| GO_LOCATION.is_match(l)) {
                let c = GO_LOCATION.captures(lines[at]).unwrap();
                case.location = Some(format!("{}:{} in {package}", &c[1], &c[2]));
                // The message is the call's text and the lines indented under it.
                let indent = lines[at].len() - lines[at].trim_start().len();
                let mut message = vec![c[3].to_string()];
                message.extend(
                    lines[at + 1..]
                        .iter()
                        .take_while(|l| l.len() - l.trim_start().len() > indent && !GO_LOCATION.is_match(l))
                        .map(|l| l.trim().to_string()),
                );
                case.message = message.join("\n").trim().to_string();
            }
            case.output = lines.join("\n").trim().to_string();
        }
        cases.push(case);
    }
    for package in order {
        let pkg = &packages[&package];
        if pkg.failed && !cases.iter().any(|c| c.status == Status::Failed && c.id.ends_with(&format!(" ({package})"))) {
            let mut case = Case::new(format!("{package} (the package)"), "", Status::Failed);
            let text = format!("{stray}{}", pkg.output);
            case.message = text.lines().find(|l| !l.trim().is_empty() && !l.starts_with('#')).unwrap_or("").trim().to_string();
            case.output = text.trim().to_string();
            cases.push(case);
        }
    }
    cases
}

// --- jest / vitest ---

/// A stack frame's `(path:line:col)` or `path:line:col`.
static JS_FRAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\(?([^\s()]+):(\d+):\d+\)?\s*$").unwrap());

/// The jest-shaped JSON report jest and vitest write. A test file that failed before any test ran (a syntax error)
/// is one failure, with the file's message.
pub fn jest(report: &str, root: &str) -> Vec<Case> {
    let Ok(value) = serde_json::from_str::<Value>(report) else { return Vec::new() };
    let mut cases = Vec::new();
    for file in value["testResults"].as_array().into_iter().flatten() {
        let path = relative(file["name"].as_str().unwrap_or(""), root);
        let assertions = file["assertionResults"].as_array().cloned().unwrap_or_default();
        if assertions.is_empty() && file["status"].as_str() == Some("failed") {
            let mut case = Case::new(path.clone(), "", Status::Failed);
            case.file = Some(path.clone());
            let message = strip_ansi(file["message"].as_str().unwrap_or("").trim());
            let (head, rest) = split_js_message(&message);
            case.message = head;
            case.output = rest;
            cases.push(case);
            continue;
        }
        for a in &assertions {
            let full = a["fullName"].as_str().map(str::to_string).unwrap_or_else(|| {
                let mut parts: Vec<String> =
                    a["ancestorTitles"].as_array().into_iter().flatten().filter_map(|t| t.as_str().map(str::to_string)).collect();
                parts.push(a["title"].as_str().unwrap_or("").to_string());
                parts.join(" ")
            });
            let status = match a["status"].as_str().unwrap_or("") {
                "passed" => Status::Passed,
                "failed" => Status::Failed,
                _ => Status::Skipped,
            };
            let mut case = Case::new(format!("{path} > {full}"), full, status);
            case.file = Some(path.clone());
            if status == Status::Failed {
                let message = strip_ansi(
                    &a["failureMessages"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
                let (head, rest) = split_js_message(&message);
                case.message = head;
                case.output = rest;
                let base = path.rsplit('/').next().unwrap_or(&path).to_string();
                case.location = match a["location"]["line"].as_u64() {
                    Some(line) => Some(format!("{path}:{line}")),
                    None => message
                        .lines()
                        .filter_map(|l| JS_FRAME.captures(l.trim()))
                        .find(|c| c[1].ends_with(&base))
                        .map(|c| format!("{}:{}", relative(&c[1], root), &c[2])),
                };
            }
            cases.push(case);
        }
    }
    cases
}

/// A failure message's text, and its stack (from the first `at …` line).
fn split_js_message(message: &str) -> (String, String) {
    let lines: Vec<&str> = message.lines().collect();
    let at = lines.iter().position(|l| l.trim_start().starts_with("at ")).unwrap_or(lines.len());
    (lines[..at].join("\n").trim().to_string(), lines[at..].join("\n").trim().to_string())
}

// --- rspec ---

/// rspec's JSON report. Errors outside any example (a spec file that didn't load) are one failure, not rerunnable alone.
pub fn rspec(report: &str) -> Vec<Case> {
    let Ok(value) = serde_json::from_str::<Value>(report) else { return Vec::new() };
    let mut cases = Vec::new();
    for e in value["examples"].as_array().into_iter().flatten() {
        let id = e["id"].as_str().unwrap_or("").to_string();
        let status = match e["status"].as_str().unwrap_or("") {
            "passed" => Status::Passed,
            "failed" => Status::Failed,
            _ => Status::Skipped,
        };
        let description = e["full_description"].as_str().unwrap_or(&id);
        let mut case = Case::new(format!("{id} {description}"), id, status);
        if status == Status::Failed {
            let file = e["file_path"].as_str().unwrap_or("").trim_start_matches("./").to_string();
            let exception = &e["exception"];
            let class = exception["class"].as_str().unwrap_or("");
            let message = exception["message"].as_str().unwrap_or("").trim();
            case.message = if class.is_empty() { message.to_string() } else { format!("{class}: {message}") };
            let backtrace: Vec<&str> =
                exception["backtrace"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            // The first frame in the spec file is the failing line; the example's own line otherwise.
            case.location = backtrace
                .iter()
                .find_map(|frame| {
                    let frame = frame.trim_start_matches("./");
                    let rest = frame.strip_prefix(&file)?.strip_prefix(':')?;
                    let line: String = rest.chars().take_while(char::is_ascii_digit).collect();
                    (!line.is_empty()).then(|| format!("{file}:{line}"))
                })
                .or_else(|| e["line_number"].as_u64().map(|l| format!("{file}:{l}")));
            case.output = backtrace.join("\n");
        }
        cases.push(case);
    }
    let outside = value["summary"]["errors_outside_of_examples_count"].as_u64().unwrap_or(0);
    if outside > 0 {
        let messages: Vec<&str> = value["messages"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let text = strip_ansi(&messages.join("\n"));
        let mut case = Case::new("errors outside the examples (a spec file didn't load)", "", Status::Failed);
        case.message = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
        case.output = text.trim().to_string();
        cases.push(case);
    }
    cases
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(cases: &[Case]) -> Vec<&Case> {
        cases.iter().filter(|c| c.status == Status::Failed).collect()
    }

    #[test]
    fn cargo_text_gives_each_failure_its_panic_message_and_place() {
        let out = "\
   Compiling demo v0.1.0
     Running unittests src/lib.rs (target/debug/deps/demo-1)

running 4 tests
test tests::adds ... ok
test tests::subtracts ... FAILED
test tests::old ... FAILED
test tests::slow ... ignored, takes a minute

failures:

---- tests::subtracts stdout ----
debug line from the test

thread 'tests::subtracts' panicked at src/lib.rs:12:9:
assertion `left == right` failed
  left: 1
 right: 2
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

---- tests::old stdout ----
thread 'tests::old' panicked at 'boom', src/lib.rs:20:5


failures:
    tests::old
    tests::subtracts

test result: FAILED. 1 passed; 2 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s

   Doc-tests demo

running 1 test
test src/lib.rs - add (line 3) ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
";
        let cases = cargo(out);
        assert_eq!(cases.len(), 5);
        assert_eq!(cases.iter().filter(|c| c.status == Status::Skipped).count(), 1);
        let f = failed(&cases);
        assert_eq!(f[0].id, "tests::subtracts");
        assert_eq!(f[0].location.as_deref(), Some("src/lib.rs:12"));
        assert_eq!(f[0].message, "assertion `left == right` failed\n  left: 1\n right: 2");
        assert_eq!(f[0].output, "debug line from the test");
        assert_eq!(f[1].message, "boom");
        assert_eq!(f[1].location.as_deref(), Some("src/lib.rs:20"));
        assert_eq!(cases[4].select, "src/lib.rs - add (line 3)");
    }

    #[test]
    fn pytest_junit_gives_node_ids_and_the_failing_line() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?><testsuites><testsuite name="pytest" errors="0" failures="1" skipped="1" tests="4" time="0.05">
<testcase classname="tests.test_math" name="test_add" file="tests/test_math.py" line="2" time="0.001" />
<testcase classname="tests.test_math.TestSub" name="test_sub[1-2]" file="tests/test_math.py" line="9" time="0.001"><failure message="assert -1 == 1&#10; +  where -1 = sub(1, 2)">def test_sub():
&gt;       assert sub(1, 2) == 1
E       assert -1 == 1

tests/test_math.py:11: AssertionError</failure><system-out>printed &amp; kept</system-out></testcase>
<testcase classname="tests.test_math" name="test_skip" file="tests/test_math.py" line="14" time="0"><skipped type="pytest.skip" message="later" /></testcase>
<testcase classname="" name="tests.test_broken" time="0"><error message="collection failure">SyntaxError</error></testcase>
</testsuite></testsuites>"#;
        let cases = junit(xml);
        assert_eq!(cases.len(), 4);
        assert_eq!(cases[0].status, Status::Passed);
        assert_eq!(cases[0].select, "tests/test_math.py::test_add");
        let sub = &cases[1];
        assert_eq!(sub.status, Status::Failed);
        assert_eq!(sub.select, "tests/test_math.py::TestSub::test_sub[1-2]");
        assert_eq!(sub.location.as_deref(), Some("tests/test_math.py:11"));
        assert_eq!(sub.message, "assert -1 == 1\n +  where -1 = sub(1, 2)");
        assert!(sub.output.contains(">       assert sub(1, 2) == 1") && sub.output.ends_with("printed & kept"), "{}", sub.output);
        assert_eq!(cases[2].status, Status::Skipped);
        assert_eq!(cases[3].status, Status::Failed);
        assert_eq!(cases[3].message, "collection failure");
    }

    #[test]
    fn go_json_reports_leaf_failures_and_packages_that_didnt_build() {
        let out = r#"{"Action":"run","Package":"example.com/m","Test":"TestAdd"}
{"Action":"output","Package":"example.com/m","Test":"TestAdd","Output":"=== RUN   TestAdd\n"}
{"Action":"pass","Package":"example.com/m","Test":"TestAdd","Elapsed":0}
{"Action":"run","Package":"example.com/m","Test":"TestTable"}
{"Action":"run","Package":"example.com/m","Test":"TestTable/neg"}
{"Action":"output","Package":"example.com/m","Test":"TestTable/neg","Output":"    math_test.go:21: got 3, want 4\n"}
{"Action":"output","Package":"example.com/m","Test":"TestTable/neg","Output":"        extra detail\n"}
{"Action":"output","Package":"example.com/m","Test":"TestTable/neg","Output":"    --- FAIL: TestTable/neg (0.00s)\n"}
{"Action":"fail","Package":"example.com/m","Test":"TestTable/neg","Elapsed":0}
{"Action":"fail","Package":"example.com/m","Test":"TestTable","Elapsed":0}
{"Action":"skip","Package":"example.com/m","Test":"TestLater","Elapsed":0}
{"Action":"fail","Package":"example.com/m","Elapsed":0.01}
# example.com/m/broken
broken/x.go:3:2: undefined: nope
{"Action":"output","Package":"example.com/m/broken","Output":"FAIL\texample.com/m/broken [build failed]\n"}
{"Action":"fail","Package":"example.com/m/broken","Elapsed":0}
"#;
        let cases = go(out);
        let f = failed(&cases);
        assert_eq!(f.len(), 2, "{f:?}");
        assert_eq!(f[0].id, "TestTable/neg (example.com/m)");
        assert_eq!(f[0].select, "TestTable");
        assert_eq!(f[0].location.as_deref(), Some("math_test.go:21 in example.com/m"));
        assert_eq!(f[0].message, "got 3, want 4\nextra detail");
        assert_eq!(f[1].select, "");
        assert!(f[1].output.contains("undefined: nope"), "{}", f[1].output);
        assert_eq!(cases.iter().filter(|c| c.status == Status::Passed).count(), 1);
        assert_eq!(cases.iter().filter(|c| c.status == Status::Skipped).count(), 1);
    }

    #[test]
    fn jest_json_gives_full_names_files_and_lines() {
        let report = serde_json::json!({
            "numFailedTests": 1,
            "testResults": [
                {"name": "/p/src/sum.test.js", "status": "failed", "assertionResults": [
                    {"ancestorTitles": ["sum"], "title": "adds", "fullName": "sum adds", "status": "passed", "failureMessages": []},
                    {"ancestorTitles": ["sum"], "title": "carries", "fullName": "sum carries", "status": "failed",
                     "failureMessages": ["\u{1b}[31mError: expect(received).toBe(expected)\u{1b}[39m\n\nExpected: 4\nReceived: 3\n    at Object.<anonymous> (/p/src/sum.test.js:9:17)\n    at node_modules/jest/x.js:1:1"]},
                    {"ancestorTitles": [], "title": "todo", "status": "todo", "failureMessages": []}
                ]},
                {"name": "/p/src/broken.test.js", "status": "failed", "message": "SyntaxError: Unexpected token (3:4)", "assertionResults": []}
            ]
        })
        .to_string();
        let cases = jest(&report, "/p");
        assert_eq!(cases.len(), 4);
        let f = failed(&cases);
        assert_eq!(f[0].id, "src/sum.test.js > sum carries");
        assert_eq!(f[0].select, "sum carries");
        assert_eq!(f[0].file.as_deref(), Some("src/sum.test.js"));
        assert_eq!(f[0].location.as_deref(), Some("src/sum.test.js:9"));
        assert_eq!(f[0].message, "Error: expect(received).toBe(expected)\n\nExpected: 4\nReceived: 3");
        assert!(f[0].output.starts_with("at Object."));
        assert_eq!(f[1].select, "");
        assert_eq!(f[1].message, "SyntaxError: Unexpected token (3:4)");
        assert_eq!(cases[2].status, Status::Skipped);
    }

    #[test]
    fn rspec_json_gives_example_ids_and_the_failing_line() {
        let report = serde_json::json!({
            "examples": [
                {"id": "./spec/calc_spec.rb[1:1]", "full_description": "Calc adds", "status": "passed", "file_path": "./spec/calc_spec.rb", "line_number": 4},
                {"id": "./spec/calc_spec.rb[1:2]", "full_description": "Calc divides", "status": "failed", "file_path": "./spec/calc_spec.rb", "line_number": 8,
                 "exception": {"class": "RSpec::Expectations::ExpectationNotMetError", "message": "\nexpected: 2\n     got: 3\n",
                               "backtrace": ["./lib/calc.rb:3:in `div'", "./spec/calc_spec.rb:9:in `block (2 levels)'"]}},
                {"id": "./spec/calc_spec.rb[1:3]", "full_description": "Calc later", "status": "pending", "file_path": "./spec/calc_spec.rb", "line_number": 12}
            ],
            "summary": {"duration": 0.01, "example_count": 3, "failure_count": 1, "pending_count": 1, "errors_outside_of_examples_count": 0}
        })
        .to_string();
        let cases = rspec(&report);
        let f = failed(&cases);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].select, "./spec/calc_spec.rb[1:2]");
        assert_eq!(f[0].location.as_deref(), Some("spec/calc_spec.rb:9"));
        assert_eq!(f[0].message, "RSpec::Expectations::ExpectationNotMetError: expected: 2\n     got: 3");
        assert_eq!(cases[2].status, Status::Skipped);
        let outside = serde_json::json!({"examples": [], "messages": ["An error occurred while loading ./spec/x_spec.rb."], "summary": {"errors_outside_of_examples_count": 1}}).to_string();
        let cases = rspec(&outside);
        assert_eq!(cases.len(), 1);
        assert!(cases[0].select.is_empty() && cases[0].message.contains("x_spec.rb"));
    }

    #[test]
    fn unreadable_reports_give_nothing() {
        assert!(jest("not json", "/p").is_empty() && rspec("{").is_empty() && junit("<a").is_empty());
        assert!(cargo("error[E0425]: cannot find value `x`").is_empty() && go("# pkg\nx.go:1: bad").is_empty());
    }
}
