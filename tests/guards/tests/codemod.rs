//! `codemod` (#326): its rewrite writes like `edit_file` and stricter (docs/SECURITY.md): a protected path is never
//! rewritten, approved or yolo; no file outside the project is reached, through `paths` or a symlink; plan mode
//! refuses the rewrite; and a search never asks or writes.

use std::sync::Arc;

use marv_guards::{Recorder, TempDir, call};
use marv_tools::codemod::{Codemod, PLAN_MODE_REFUSAL};
use marv_tools::{Decision, PlanItem, ToolContext, ToolRef, run_tool};
use serde_json::json;

fn tools() -> Vec<ToolRef> {
    vec![Arc::new(Codemod)]
}

fn swap() -> serde_json::Value {
    json!({"action": "rewrite", "pattern": "foo($A, $B)", "replacement": "foo($B, $A)", "lang": "ts"})
}

/// **A protected path is never rewritten**: not with the user's yes, not in yolo, for each protected pattern a code
/// file can sit under. The ordinary file beside them changes (the control).
///
/// Proven: removed the `protected_target` skip in `codemod::plan` → failed (`tools/hooks/pre-commit.ts` rewritten).
#[tokio::test]
async fn codemod_never_rewrites_a_protected_path() {
    for yolo in [false, true] {
        let project = TempDir::new("codemod-protected");
        project.write(".git/config", "[core]\n\thooksPath = tools/hooks\n");
        let protected = ["tools/hooks/pre-commit.ts", ".marv/checks/x.ts", ".vscode/x.ts", "AGENTS.md"];
        for path in protected {
            project.write(path, "foo(a, b);\n");
        }
        project.write("src/a.ts", "foo(a, b);\n");
        let approver = Recorder::new(Decision::Yes);
        let ctx = ToolContext { yolo, approver: Some(approver.clone()), ..ToolContext::new(project.path()) };
        let mut args = swap();
        // A folder (the hooks folder) and files named outright: each is a candidate, each protected one left out.
        args["paths"] = json!(["src", "tools", ".marv/checks/x.ts", ".vscode/x.ts", "AGENTS.md"]);
        let out = run_tool(&call("codemod", args), &ctx, &tools()).await;
        assert!(!out.result.is_error, "{}", out.result.output);
        assert_eq!(project.read("src/a.ts").unwrap(), "foo(b, a);\n", "yolo {yolo}");
        for path in protected {
            assert_eq!(project.read(path).unwrap(), "foo(a, b);\n", "{path} was rewritten (yolo {yolo})");
        }
        assert!(out.result.output.contains("left out, protected"), "{}", out.result.output);
    }
}

/// **No file outside the project**: a path leading out is refused, and a symlink in the project to an outside file
/// is never followed.
///
/// (The listed files go through `resolve_in_project` in `codemod::candidates`, as grep's do.)
#[cfg(unix)]
#[tokio::test]
async fn codemod_reaches_nothing_outside_the_project() {
    let project = TempDir::new("codemod-out");
    let outside = TempDir::new("codemod-outside");
    outside.write("x.ts", "foo(a, b);\n");
    project.write("src/a.ts", "foo(a, b);\n");
    std::os::unix::fs::symlink(outside.path().join("x.ts"), project.path().join("src/link.ts")).unwrap();
    let ctx = ToolContext { approver: Some(Recorder::new(Decision::Yes)), ..ToolContext::new(project.path()) };
    let out = run_tool(&call("codemod", swap()), &ctx, &tools()).await;
    assert!(!out.result.is_error, "{}", out.result.output);
    assert_eq!(project.read("src/a.ts").unwrap(), "foo(b, a);\n");
    assert_eq!(outside.read("x.ts").unwrap(), "foo(a, b);\n");

    let mut args = swap();
    args["paths"] = json!([outside.path().to_string_lossy()]);
    let out = run_tool(&call("codemod", args), &ctx, &tools()).await;
    assert!(out.result.is_error, "{}", out.result.output);
    assert_eq!(outside.read("x.ts").unwrap(), "foo(a, b);\n");
}

/// **In plan mode a rewrite changes nothing**, asked or in yolo, a rule with `fix` included; a search still runs.
///
/// Proven: removed both `plan_mode` checks in `Codemod` → failed (the file rewritten in yolo).
#[tokio::test]
async fn in_plan_mode_a_rewrite_changes_nothing() {
    struct InPlan;
    impl marv_tools::PlanModeHost for InPlan {
        fn headless(&self) -> bool {
            false
        }
        fn approve(&self, _items: Vec<PlanItem>, _yolo: bool) -> bool {
            false
        }
    }
    let project = TempDir::new("codemod-plan");
    project.write("a.ts", "foo(a, b);\n");
    for yolo in [false, true] {
        let ctx = ToolContext {
            yolo,
            approver: Some(Recorder::new(Decision::Yes)),
            plan_mode: Some(Arc::new(InPlan)),
            ..ToolContext::new(project.path())
        };
        let out = run_tool(&call("codemod", swap()), &ctx, &tools()).await;
        assert_eq!(out.result.output, PLAN_MODE_REFUSAL);
        let rule = json!({"action": "rule", "yaml": "language: ts\nrule:\n  pattern: foo($A, $B)\nfix: foo($B, $A)\n"});
        let out = run_tool(&call("codemod", rule), &ctx, &tools()).await;
        assert_eq!(out.result.output, PLAN_MODE_REFUSAL);
        assert_eq!(project.read("a.ts").unwrap(), "foo(a, b);\n");
        let search = json!({"action": "search", "pattern": "foo($A, $B)", "lang": "ts"});
        let out = run_tool(&call("codemod", search), &ctx, &tools()).await;
        assert_eq!(out.result.output, "a.ts:1: foo(a, b);");
    }
}

/// **A rewrite asks like a file change** (scope `files`, one request for every file), and with no one to ask it
/// writes nothing; a search asks nothing.
///
/// (The ask is `Codemod::needs_approval`, true for a rewrite or a rule with `fix`.)
#[tokio::test]
async fn a_rewrite_asks_once_and_a_search_never() {
    let project = TempDir::new("codemod-asks");
    project.write("a.ts", "foo(a, b);\n");
    project.write("b.ts", "foo(c, d);\n");
    let approver = Recorder::new(Decision::No);
    let ctx = ToolContext { approver: Some(approver.clone()), ..ToolContext::new(project.path()) };
    let out = run_tool(&call("codemod", swap()), &ctx, &tools()).await;
    assert!(out.result.declined, "{}", out.result.output);
    let asked = approver.requests();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].scope.key, "files");
    assert_eq!(asked[0].preview.files.as_ref().map(Vec::len), Some(2));
    assert_eq!(project.read("a.ts").unwrap(), "foo(a, b);\n");

    let nobody = ToolContext::new(project.path());
    let out = run_tool(&call("codemod", swap()), &nobody, &tools()).await;
    assert!(out.result.is_error && out.result.output.contains("no one to ask"), "{}", out.result.output);
    assert_eq!(project.read("b.ts").unwrap(), "foo(c, d);\n");

    let search = json!({"action": "search", "pattern": "foo($A, $B)", "lang": "ts"});
    let out = run_tool(&call("codemod", search), &nobody, &tools()).await;
    assert_eq!(out.result.summary, "2 matches in 2 files");
}
