//! `notebook_edit` (#314) is a file change gated exactly like `edit_file` (docs/SECURITY.md, "Protected paths" and
//! "No write over a change the session hasn't seen"): a protected path asks even in yolo, and a notebook that changed
//! since the session read it (or that it never read) is refused with nothing written.

use std::sync::Arc;

use marv_guards::{Recorder, TempDir, call};
use marv_sandbox::ProtectedRule;
use marv_tools::notebook_edit::NotebookEdit;
use marv_tools::{Decision, ToolContext, ToolRef, run_tool};
use serde_json::json;

const NOTEBOOK: &str = "{\n \"cells\": [\n  {\n   \"cell_type\": \"code\",\n   \"metadata\": {},\n   \"outputs\": [],\n   \"source\": [\n    \"1 + 1\"\n   ]\n  }\n ],\n \"metadata\": {},\n \"nbformat\": 4,\n \"nbformat_minor\": 4\n}\n";

fn tools() -> Vec<ToolRef> {
    vec![Arc::new(NotebookEdit)]
}

fn replace(path: &str) -> serde_json::Value {
    json!({"path": path, "cell": 1, "source": "planted()"})
}

/// **A notebook at a protected path asks even in yolo**, and is declined with nothing written; an ordinary notebook
/// runs unasked in yolo (the control).
///
/// Proven: made `NotebookEdit::protected_target` return None → failed (the `.vscode` notebook was written unasked).
#[tokio::test]
async fn a_protected_notebook_asks_even_in_yolo() {
    let project = TempDir::new("nb-protected");
    for path in [".vscode/scratch.ipynb", ".marv/notes.ipynb", "nb.ipynb"] {
        project.write(path, NOTEBOOK);
    }
    for (path, rule) in [(".vscode/scratch.ipynb", ProtectedRule::EditorConfig), (".marv/notes.ipynb", ProtectedRule::MarvDir)] {
        let approver = Recorder::new(Decision::No);
        let ctx = ToolContext { yolo: true, approver: Some(approver.clone()), ..ToolContext::new(project.path()) };
        marv_guards::have_read(&ctx, &[path]);
        let out = run_tool(&call("notebook_edit", replace(path)), &ctx, &tools()).await;
        let asked = approver.requests();
        assert_eq!(asked.len(), 1, "{path} didn't ask: {}", out.result.output);
        assert!(asked[0].must_ask && asked[0].protected == Some(rule), "{path}");
        assert!(out.result.declined);
        assert_eq!(project.read(path).as_deref(), Some(NOTEBOOK), "{path} written");
    }
    let approver = Recorder::new(Decision::No);
    let ctx = ToolContext { yolo: true, approver: Some(approver.clone()), ..ToolContext::new(project.path()) };
    marv_guards::have_read(&ctx, &["nb.ipynb"]);
    let out = run_tool(&call("notebook_edit", replace("nb.ipynb")), &ctx, &tools()).await;
    assert!(!out.result.is_error && approver.requests().is_empty(), "{}", out.result.output);
    assert!(project.read("nb.ipynb").unwrap().contains("planted()"));
}

/// **A notebook changed since the session read it, or never read, is refused and nothing is written.**
///
/// Proven: removed the `file_versions.check` from `notebook_edit::plan` → failed (both edits went through).
#[tokio::test]
async fn a_stale_or_unread_notebook_is_refused() {
    let project = TempDir::new("nb-stale");
    project.write("nb.ipynb", NOTEBOOK);
    let ctx = ToolContext { yolo: true, ..ToolContext::new(project.path()) };
    let unread = run_tool(&call("notebook_edit", replace("nb.ipynb")), &ctx, &tools()).await.result;
    assert!(unread.is_error && unread.output.contains("haven't read it"), "{}", unread.output);
    marv_guards::have_read(&ctx, &["nb.ipynb"]);
    let theirs = NOTEBOOK.replace("1 + 1", "theirs()");
    project.write("nb.ipynb", &theirs);
    let stale = run_tool(&call("notebook_edit", replace("nb.ipynb")), &ctx, &tools()).await.result;
    assert!(stale.is_error && stale.output.contains("changed since you last read it"), "{}", stale.output);
    assert_eq!(project.read("nb.ipynb"), Some(theirs));
}
