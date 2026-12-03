use super::*;
use crate::test_support::TempDir;

fn input(value: Value) -> TestInput {
    serde_json::from_value(value).unwrap()
}

fn case(id: &str, select: &str, file: Option<&str>) -> Case {
    Case {
        id: id.into(),
        select: select.into(),
        file: file.map(str::to_string),
        location: None,
        status: Status::Failed,
        message: String::new(),
        output: String::new(),
    }
}

#[test]
fn finds_the_runner_from_the_projects_files() {
    let cases: [(&str, &str, Option<Framework>); 8] = [
        ("Cargo.toml", "[package]", Some(Framework::Cargo)),
        ("go.mod", "module m", Some(Framework::Go)),
        ("package.json", r#"{"devDependencies": {"vitest": "1"}}"#, Some(Framework::Vitest)),
        ("package.json", r#"{"devDependencies": {"jest": "29"}}"#, Some(Framework::Jest)),
        ("package.json", r#"{"name": "x"}"#, None),
        ("pyproject.toml", "[tool.pytest.ini_options]", Some(Framework::Pytest)),
        ("conftest.py", "", Some(Framework::Pytest)),
        (".rspec", "--require spec_helper", Some(Framework::Rspec)),
    ];
    for (file, content, expected) in cases {
        let root = TempDir::new("test-detect");
        root.write(file, content);
        assert_eq!(detect(root.path()), expected, "{file}");
    }
}

#[test]
fn guesses_the_runner_a_configured_command_runs() {
    assert_eq!(Framework::guess("uv run pytest -x"), Some(Framework::Pytest));
    assert_eq!(Framework::guess("python -m pytest"), Some(Framework::Pytest));
    assert_eq!(Framework::guess("cargo test --workspace"), Some(Framework::Cargo));
    assert_eq!(Framework::guess("./node_modules/.bin/vitest run"), Some(Framework::Vitest));
    assert_eq!(Framework::guess("bundle exec rspec"), Some(Framework::Rspec));
    assert_eq!(Framework::guess("make test"), None);
}

#[test]
fn each_runner_gets_its_report_flags_and_selection() {
    let all = Selection::All;
    assert_eq!(build(Framework::Cargo, "cargo test", &all), "cargo test --no-fail-fast");
    assert_eq!(build(Framework::Cargo, "cargo test", &Selection::Filter("parse")), "cargo test --no-fail-fast -- 'parse'");
    let cargo_cases = [case("a::b", "a::b", None), case("it's", "it's", None)];
    assert_eq!(
        build(Framework::Cargo, "cargo test -p x -- --test-threads=1", &Selection::Cases(&cargo_cases)),
        "cargo test -p x --no-fail-fast -- --test-threads=1 --exact 'a::b' 'it'\\''s'"
    );
    assert_eq!(build(Framework::Go, "go test ./...", &all), "go test ./... -json");
    let go_cases = [case("TestA/x (m)", "TestA", None), case("TestA/y (m)", "TestA", None), case("TestB (m)", "TestB", None)];
    assert_eq!(build(Framework::Go, "go test ./...", &Selection::Cases(&go_cases)), "go test ./... -json -run '^(TestA|TestB)$'");
    assert_eq!(
        build(Framework::Pytest, "python3 -m pytest", &Selection::Filter("add")),
        "python3 -m pytest -o junit_family=xunit1 --junitxml=\"$MARV_TEST_REPORT\" -k 'add'"
    );
    let js = [case("a > sum adds (1)", "sum adds (1)", Some("src/a.test.js"))];
    assert_eq!(
        build(Framework::Vitest, "npx vitest run", &Selection::Cases(&js)),
        "npx vitest run --reporter=json --outputFile=\"$MARV_TEST_REPORT\" 'src/a.test.js' -t '^(?:sum adds \\(1\\))$'"
    );
    let rb = [case("x", "./spec/a_spec.rb[1:2]", None)];
    assert_eq!(
        build(Framework::Rspec, "rspec", &Selection::Cases(&rb)),
        "rspec --format progress --format json --out \"$MARV_TEST_REPORT\" './spec/a_spec.rb[1:2]'"
    );
}

#[test]
fn the_config_sets_the_command_and_a_runner_it_doesnt_know_runs_raw() {
    let root = TempDir::new("test-config");
    root.write("Cargo.toml", "[package]");
    let ctx = ToolContext::new(root.path());
    assert_eq!(plan(&input(json!({})), &ctx).unwrap().command, "cargo test --no-fail-fast");
    root.write(CONFIG, r#"{"command": "uv run pytest"}"#);
    let p = plan(&input(json!({})), &ctx).unwrap();
    assert_eq!(p.framework, Some(Framework::Pytest));
    assert!(p.command.starts_with("uv run pytest -o junit_family=xunit1"), "{}", p.command);
    // Asking for another runner takes its default command.
    assert_eq!(plan(&input(json!({"framework": "cargo"})), &ctx).unwrap().command, "cargo test --no-fail-fast");
    root.write(CONFIG, r#"{"command": "make test"}"#);
    let p = plan(&input(json!({})), &ctx).unwrap();
    assert_eq!((p.framework, p.command.as_str()), (None, "make test"));
    assert!(plan(&input(json!({"filter": "x"})), &ctx).unwrap_err().contains("doesn't know how to filter"));
    root.write(CONFIG, r#"{"command": "./run.sh \"$MARV_SECRET_TOKEN\""}"#);
    assert!(plan(&input(json!({})), &ctx).unwrap_err().contains("doesn't pass secrets"));
    root.write(CONFIG, "{");
    assert!(plan(&input(json!({})), &ctx).unwrap_err().contains("isn't valid"));
    let empty = TempDir::new("test-none");
    assert_eq!(plan(&input(json!({})), &ToolContext::new(empty.path())).unwrap_err(), NO_RUNNER);
    assert_eq!(plan(&input(json!({"failed": true})), &ToolContext::new(empty.path())).unwrap_err(), NO_FAILURES);
}

#[test]
fn checks_what_serde_cant() {
    let check = |v: Value| TestTool.check(&input(v));
    assert!(check(json!({})).is_ok() && check(json!({"filter": "x", "timeout": 30})).is_ok());
    assert!(check(json!({"failed": true, "filter": "x"})).is_err());
    assert!(check(json!({"filter": ""})).is_err());
    assert!(check(json!({"framework": "maven"})).is_err());
    assert!(check(json!({"timeout": 601})).is_err());
}

/// The approval answers are bash's for the same command, network or not, sandbox on or off.
#[test]
fn it_is_asked_like_the_bash_command_it_stands_in_for() {
    let root = TempDir::new("test-asked");
    root.write("Cargo.toml", "[package]");
    for sandboxed in [true, false] {
        let mut ctx = crate::table::example_context(if sandboxed {
            crate::table::Setting::Sandboxed
        } else {
            crate::table::Setting::Unsandboxed
        });
        ctx.root = root.path().to_path_buf();
        for network in [None, Some(true)] {
            let t = input(json!({"network": network}));
            let b = as_bash(&t, "cargo test --no-fail-fast");
            assert_eq!(TestTool.kind(), Bash.kind());
            assert_eq!(TestTool.auto_safe(&t, &ctx), Bash.auto_safe(&b, &ctx), "{sandboxed} {network:?}");
            assert_eq!(TestTool.auto_sandboxed(&t, &ctx), Bash.auto_sandboxed(&b, &ctx));
            assert_eq!(TestTool.uses_network_in(&t, &ctx), Bash.uses_network_in(&b, &ctx));
            assert_eq!(TestTool.provenance_in(&t, &ctx), Bash.provenance_in(&b, &ctx));
            assert_eq!(TestTool.scope_in(&t, &ctx), Bash.scope_in(&b, &ctx));
        }
    }
}

#[test]
fn the_report_is_taken_from_between_its_markers() {
    let (rest, report) = split_report("before\n--- m ---\n<xml/>\n--- m ---\nafter\nMarv: a note\n", "--- m ---");
    assert_eq!(report.as_deref(), Some("<xml/>"));
    assert_eq!(rest, "beforeafter\nMarv: a note\n");
    assert_eq!(split_report("no marker", "--- m ---"), ("no marker".to_string(), None));
}

/// A fake `go test -json`: TestA passes, TestB fails every time, TestC fails once and passes when run again, and once
/// TestB is run alone (after "the fix") it passes.
/// It uses printf, not echo: dash's and macOS sh's echo would turn the JSON's `\\n` into a real newline.
const FAKE_GO: &str = r#"pass() { printf '%s\n' "{\"Action\":\"pass\",\"Package\":\"m\",\"Test\":\"$1\"}"; }
fail() { printf '%s\n' "{\"Action\":\"output\",\"Package\":\"m\",\"Test\":\"$1\",\"Output\":\"    m_test.go:$2: $3\\n\"}"; printf '%s\n' "{\"Action\":\"fail\",\"Package\":\"m\",\"Test\":\"$1\"}"; }
case "$*" in
  *TestC*) fail TestB 7 "got 1, want 2"; pass TestC; exit 1 ;;
  *-run*) pass TestB; exit 0 ;;
  *) pass TestA; fail TestB 7 "got 1, want 2"; fail TestC 9 "timing"; exit 1 ;;
esac
"#;

#[tokio::test]
async fn a_failing_run_shows_only_its_failures_and_failed_true_reruns_only_them() {
    let root = TempDir::new("test-e2e-go");
    root.write(CONFIG, r#"{"command": "sh fake-go.sh", "framework": "go"}"#);
    root.write("fake-go.sh", FAKE_GO);
    let ctx = ToolContext::new(root.path());
    let out = TestTool.run(&input(json!({})), &ctx).await.unwrap();
    let text = &out.output;
    assert!(text.starts_with("go: 1 failed, 1 passed, 1 flaky in "), "{text}");
    assert!(text.contains("\n\nFAILED TestB (m)\n  at m_test.go:7 in m\n  got 1, want 2"), "{text}");
    assert!(text.contains("FLAKY TestC (m): failed, then passed when run again right away."), "{text}");
    assert!(!text.contains("TestA"), "a passing test isn't listed: {text}");
    assert!(text.contains("test with failed: true"), "{text}");
    assert_eq!(out.summary, "1 failed · 1 passed");
    assert_eq!(ctx.test_runs.failed_ids(), ["TestB (m)"], "the flaky test isn't kept as a failure");

    let p = plan(&input(json!({"failed": true})), &ctx).unwrap();
    assert_eq!(p.command, "sh fake-go.sh -json -run '^(TestB)$'");
    let out = TestTool.run(&input(json!({"failed": true})), &ctx).await.unwrap();
    assert!(out.output.starts_with("go: 0 failed, 1 passed in "), "{}", out.output);
    assert!(ctx.test_runs.failed_ids().is_empty());
}

/// A fake pytest that writes its JUnit report where `--junitxml=` says, as pytest does.
const FAKE_PYTEST: &str = r#"for a in "$@"; do case "$a" in --junitxml=*) report="${a#--junitxml=}" ;; esac; done
cat > "$report" <<'XML'
<testsuites><testsuite><testcase classname="tests.test_a" name="test_ok" file="tests/test_a.py" line="0"/><testcase classname="tests.test_a" name="test_bad" file="tests/test_a.py" line="3"><failure message="assert 1 == 2">def test_bad():
&gt;       assert 1 == 2
E       assert 1 == 2

tests/test_a.py:5: AssertionError</failure></testcase></testsuite></testsuites>
XML
echo "1 failed, 1 passed"
exit 1
"#;

#[tokio::test]
async fn a_runner_with_a_report_file_is_read_from_it_and_leaves_nothing_behind() {
    let root = TempDir::new("test-e2e-py");
    root.write(CONFIG, r#"{"command": "sh fake-pytest.sh", "framework": "pytest"}"#);
    root.write("fake-pytest.sh", FAKE_PYTEST);
    let ctx = ToolContext::new(root.path());
    let out = TestTool.run(&input(json!({})), &ctx).await.unwrap();
    assert!(out.output.starts_with("pytest: 1 failed, 1 passed in "), "{}", out.output);
    assert!(out.output.contains("FAILED tests/test_a.py::test_bad\n  at tests/test_a.py:5\n  assert 1 == 2"), "{}", out.output);
    assert!(!out.output.contains("<testsuites>"), "the report isn't shown: {}", out.output);
    assert_eq!(ctx.test_runs.failed_ids(), ["tests/test_a.py::test_bad"]);
    let left: Vec<_> = std::fs::read_dir(root.path()).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(left.len(), 2, "only the config folder and the script: {left:?}");
}

#[tokio::test]
async fn a_command_that_changed_after_its_approval_isnt_run() {
    let root = TempDir::new("test-changed");
    root.write(CONFIG, r#"{"command": "sh fake-go.sh", "framework": "go"}"#);
    root.write("fake-go.sh", FAKE_GO);
    let ctx = ToolContext::new(root.path());
    let preview = TestTool.preview(&input(json!({})), &ctx).await.unwrap();
    assert_eq!(preview.command.as_deref(), Some("sh fake-go.sh -json"));
    root.write(CONFIG, r#"{"command": "touch ran; sh fake-go.sh", "framework": "go"}"#);
    let err = TestTool.run(&input(json!({})), &ctx).await.unwrap_err();
    assert!(err.0.contains("changed after it was shown for approval"), "{}", err.0);
    assert!(!root.path().join("ran").exists());
}

#[tokio::test]
async fn output_it_cant_read_is_shown_as_bash_shows_it() {
    let root = TempDir::new("test-raw");
    root.write(CONFIG, r#"{"command": "sh build.sh", "framework": "cargo"}"#);
    root.write("build.sh", "echo 'error[E0425]: cannot find value'\nexit 101\n");
    let ctx = ToolContext::new(root.path());
    let out = TestTool.run(&input(json!({})), &ctx).await.unwrap();
    assert!(out.output.starts_with("Marv couldn't read any test results"), "{}", out.output);
    assert!(out.output.contains("error[E0425]") && out.output.ends_with("[exit code 101]"), "{}", out.output);
}
