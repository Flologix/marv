//! The `code` tool through `run_tool`, against the stand-in server (`lsp::fake`): each action, a cold server, what
//! asks and what doesn't, and the rename as one call and one approval (#322's "done when").

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use marv_core::ToolCall;
use serde_json::json;

use super::*;
use crate::lsp::fake::{self, Behavior};
use crate::registry::{builtin_tools, run_tool};
use crate::test_support::TempDir;
use crate::types::{ApprovalRequest, Approver, Checkpoint, Decision};

/// A small Rust project where `SessionStore` is defined once and used in two other files.
fn project(tag: &str) -> TempDir {
    let root = TempDir::new(tag);
    root.write("Cargo.toml", "[package]\nname = \"demo\"\n");
    root.write("src/store.rs", "pub struct SessionStore;\n\nimpl SessionStore {\n    pub fn new() -> Self { SessionStore }\n}\n");
    root.write("src/main.rs", "use crate::store::SessionStore;\n\nfn main() {\n    let s = SessionStore::new();\n}\n");
    root.write("src/other.rs", "// SessionStoreX is another thing\nfn f(_: crate::store::SessionStore) {}\n");
    root
}

#[derive(Default)]
struct Recorded {
    asked: Mutex<Vec<ApprovalRequest>>,
}

#[async_trait]
impl Approver for Recorded {
    async fn approve(&self, request: ApprovalRequest) -> Decision {
        self.asked.lock().unwrap().push(request);
        Decision::Yes
    }
}

#[derive(Default)]
struct Counted(AtomicUsize);

#[async_trait]
impl Checkpoint for Counted {
    async fn checkpoint(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct Setup {
    ctx: ToolContext,
    asked: Arc<Recorded>,
    checkpoints: Arc<Counted>,
    lsp: Arc<Lsp>,
}

fn setup(root: &Path, behavior: Behavior) -> Setup {
    let (spawn, _, _) = fake::spawn(root, behavior);
    let lsp = Arc::new(Lsp::with_spawn(root, None, spawn));
    let asked = Arc::new(Recorded::default());
    let checkpoints = Arc::new(Counted::default());
    let mut ctx = ToolContext::new(root);
    ctx.lsp = Some(lsp.clone());
    ctx.approver = Some(asked.clone());
    ctx.checkpoint = Some(checkpoints.clone());
    // The TUI's default: a sandboxed start runs unasked.
    ctx.approve_sandboxed = true;
    Setup { ctx, asked, checkpoints, lsp }
}

async fn code(ctx: &ToolContext, args: serde_json::Value) -> ToolOutput {
    let call = ToolCall { id: "c1".into(), name: "code".into(), arguments: args.to_string() };
    run_tool(&call, ctx, builtin_tools()).await.result
}

#[tokio::test]
async fn definition_references_hover_and_symbols() {
    let root = project("code-read");
    let s = setup(root.path(), Behavior::default());
    let out = code(&s.ctx, json!({"action": "definition", "path": "src/main.rs", "line": 4, "symbol": "SessionStore"})).await;
    assert!(!out.is_error, "{}", out.output);
    assert_eq!(out.output, "src/store.rs:1:12  pub struct SessionStore;");

    let out = code(&s.ctx, json!({"action": "references", "path": "src/store.rs", "line": 1, "symbol": "SessionStore"})).await;
    assert!(
        out.output.starts_with("6 references to SessionStore in 3 files:\nsrc/main.rs\n  1:19  use crate::store::SessionStore;"),
        "{}",
        out.output
    );
    assert!(out.output.contains("src/other.rs\n  2:23  fn f(_: crate::store::SessionStore) {}"), "{}", out.output);
    assert!(!out.output.contains("SessionStoreX"), "{}", out.output);

    let out = code(&s.ctx, json!({"action": "hover", "path": "src/store.rs", "line": 1, "symbol": "SessionStore"})).await;
    assert!(out.output.contains("struct SessionStore") && out.output.contains("A thing."), "{}", out.output);

    let out = code(&s.ctx, json!({"action": "symbols", "query": "Session"})).await;
    assert_eq!(out.output, "SessionStore (struct) src/store.rs:1", "{}", out.output);
    // None of them changed anything, so none took a checkpoint or asked.
    assert_eq!(s.checkpoints.0.load(Ordering::SeqCst), 0);
    assert!(s.asked.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_line_a_little_off_is_forgiven_and_said() {
    let root = project("code-off");
    let s = setup(root.path(), Behavior::default());
    let out = code(&s.ctx, json!({"action": "definition", "path": "src/main.rs", "line": 3, "symbol": "SessionStore"})).await;
    assert!(out.output.starts_with("(\"SessionStore\" is on line 4, not 3.)\nsrc/store.rs:1:12"), "{}", out.output);
    let out = code(&s.ctx, json!({"action": "definition", "path": "src/main.rs", "line": 1, "symbol": "Nope"})).await;
    assert!(out.is_error && out.output.contains("Line 1 is: use crate::store::SessionStore;"), "{}", out.output);
    let out = code(&s.ctx, json!({"action": "definition", "path": "README.md", "line": 1, "symbol": "x"})).await;
    assert!(out.is_error, "{}", out.output);
}

#[tokio::test]
async fn a_location_outside_the_project_is_shown_by_path_and_never_read() {
    let root = project("code-outside");
    let secret = TempDir::new("code-outside-secret");
    secret.write("lib.rs", "the secret line\n");
    let uri = crate::lsp::file_uri(&secret.path().join("lib.rs"));
    let s = setup(
        root.path(),
        Behavior {
            definition: Some(
                json!({"uri": uri, "range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 5}}}),
            ),
            ..Behavior::default()
        },
    );
    let out = code(&s.ctx, json!({"action": "definition", "path": "src/main.rs", "line": 4, "symbol": "SessionStore"})).await;
    assert!(out.output.ends_with("lib.rs:1:5"), "{}", out.output);
    assert!(!out.output.contains("secret line"), "{}", out.output);
}

#[tokio::test]
async fn a_cold_server_answers_indexing_instead_of_blocking() {
    let root = project("code-cold");
    let s = setup(root.path(), Behavior { indexing: true, silent: true, ..Behavior::default() });
    let server = s.lsp.server(Language::Rust, &s.ctx.sandbox).unwrap();
    server.ready(std::time::Duration::from_secs(5)).await.unwrap();
    while !server.indexing() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // Its answer is empty while it indexes: not "nothing found".
    root.write("src/lonely.rs", "fn lonely() {}\n");
    let out = code(&s.ctx, json!({"action": "references", "path": "src/lonely.rs", "line": 1, "symbol": "missing_here"})).await;
    assert!(out.is_error, "the symbol isn't on the line: {}", out.output);
    let out = code(&s.ctx, json!({"action": "definition", "path": "src/lonely.rs", "line": 1, "symbol": "fn"})).await;
    assert!(out.output.contains("still indexing the project") && out.summary == "indexing", "{}", out.output);
}

#[tokio::test]
async fn a_server_that_is_slow_to_start_gets_a_bounded_wait() {
    let root = project("code-slow");
    let s = setup(root.path(), Behavior { start_delay: READY_WAIT + std::time::Duration::from_secs(20), ..Behavior::default() });
    let started = std::time::Instant::now();
    let out = code(&s.ctx, json!({"action": "hover", "path": "src/store.rs", "line": 1, "symbol": "SessionStore"})).await;
    assert!(out.output.contains("still indexing"), "{}", out.output);
    assert!(started.elapsed() < READY_WAIT + std::time::Duration::from_secs(3));
}

#[tokio::test]
async fn starting_a_server_asks_unless_sandboxed_runs_are_approved_and_a_running_one_never_asks() {
    let root = project("code-ask");
    let mut s = setup(root.path(), Behavior::default());
    s.ctx.approve_sandboxed = false;
    let args = json!({"action": "definition", "path": "src/main.rs", "line": 4, "symbol": "SessionStore"});
    let out = code(&s.ctx, args.clone()).await;
    assert!(!out.is_error, "{}", out.output);
    {
        let asked = s.asked.asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].scope.key, "code:start");
        assert_eq!(asked[0].preview.note.as_deref(), Some("sandboxed · project read-only · no network"));
    }
    code(&s.ctx, args).await;
    assert_eq!(s.asked.asked.lock().unwrap().len(), 1, "running: not asked again");
}

#[tokio::test]
async fn a_rename_across_the_repo_is_one_call_and_one_approval_and_one_checkpoint() {
    let root = project("code-rename");
    let s = setup(root.path(), Behavior::default());
    let out = code(
        &s.ctx,
        json!({"action": "rename", "path": "src/store.rs", "line": 1, "symbol": "SessionStore", "new_name": "SessionIndex"}),
    )
    .await;
    assert!(!out.is_error, "{}", out.output);
    assert!(
        out.output
            .starts_with("Renamed SessionStore to SessionIndex with fake-ls: 6 edits in 3 files.\nUpdated src/main.rs (+2 −2)"),
        "{}",
        out.output
    );
    let read = |rel: &str| std::fs::read_to_string(root.path().join(rel)).unwrap();
    assert!(!read("src/store.rs").contains("SessionStore;") && read("src/store.rs").contains("impl SessionIndex {"));
    assert_eq!(read("src/main.rs"), "use crate::store::SessionIndex;\n\nfn main() {\n    let s = SessionIndex::new();\n}\n");
    assert!(read("src/other.rs").contains("SessionStoreX is another thing"), "a longer name is another symbol");
    let asked = s.asked.asked.lock().unwrap();
    assert_eq!(asked.len(), 1, "one approval");
    assert_eq!(asked[0].scope.key, "files");
    assert_eq!(asked[0].preview.title, "Rename SessionStore to SessionIndex in 3 files");
    assert_eq!(asked[0].preview.files.as_ref().unwrap().len(), 3);
    assert_eq!(s.checkpoints.0.load(Ordering::SeqCst), 1, "one /undo point");
    assert_eq!(out.changed, vec!["src/main.rs", "src/other.rs", "src/store.rs"]);
    // The session's versions know the new files: an edit right after needs no read first.
    assert!(s.ctx.file_versions.is_current(&root.path().join("src/main.rs"), read("src/main.rs").as_bytes()));
}

#[tokio::test]
async fn a_file_that_changed_after_the_approval_is_refused_whole() {
    let root = project("code-drift");
    let s = setup(root.path(), Behavior::default());
    let tool = Code::default();
    let input: CodeInput = serde_json::from_value(
        json!({"action": "rename", "path": "src/store.rs", "line": 1, "symbol": "SessionStore", "new_name": "SessionIndex"}),
    )
    .unwrap();
    tool.preview(&input, &s.ctx).await.unwrap();
    root.write("src/other.rs", "// changed meanwhile\nfn f(_: crate::store::SessionStore) {}\n");
    let err = tool.run(&input, &s.ctx).await.unwrap_err();
    assert!(err.0.starts_with("src/other.rs changed since the rename was planned: nothing was written."), "{err}");
    assert!(std::fs::read_to_string(root.path().join("src/main.rs")).unwrap().contains("SessionStore"));
}

#[tokio::test]
async fn a_rename_outside_the_project_into_a_protected_path_or_moving_files_is_refused() {
    let root = project("code-rename-refused");
    let elsewhere = TempDir::new("code-rename-elsewhere");
    elsewhere.write("x.rs", "SessionStore\n");
    root.write(".marv/checks/x.rs", "SessionStore\n");
    let edit = |path: &Path| json!({"changes": {crate::lsp::file_uri(path): [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 12}}, "newText": "SessionIndex"}]}});
    let cases = [
        (edit(&elsewhere.path().join("x.rs")), "outside the project"),
        (edit(&root.path().join(".marv/checks/x.rs")), "a protected path"),
        (
            json!({"documentChanges": [{"kind": "rename", "oldUri": "file:///a.rs", "newUri": "file:///b.rs"}]}),
            "create, move or delete files",
        ),
    ];
    for (answer, why) in cases {
        let s = setup(root.path(), Behavior { rename: Some(answer), ..Behavior::default() });
        let out = code(
            &s.ctx,
            json!({"action": "rename", "path": "src/store.rs", "line": 1, "symbol": "SessionStore", "new_name": "SessionIndex"}),
        )
        .await;
        assert!(out.is_error && out.output.contains(why), "{why}: {}", out.output);
        assert!(s.asked.asked.lock().unwrap().is_empty(), "never asked: {why}");
    }
    assert_eq!(std::fs::read_to_string(elsewhere.path().join("x.rs")).unwrap(), "SessionStore\n");
    assert_eq!(std::fs::read_to_string(root.path().join(".marv/checks/x.rs")).unwrap(), "SessionStore\n");
}

#[tokio::test]
async fn without_the_sessions_servers_the_tool_says_so() {
    let root = project("code-nohost");
    let ctx = ToolContext::new(root.path());
    let out = code(&ctx, json!({"action": "symbols", "query": "x"})).await;
    assert!(out.is_error && out.output.contains("isn't available here"), "{}", out.output);
}

#[test]
fn each_action_says_what_it_needs() {
    let tool = Code::default();
    let parse = |v: serde_json::Value| DynTool::parse(&tool, v).err();
    use crate::types::DynTool;
    assert!(parse(json!({"action": "definition", "path": "a.rs"})).unwrap().contains("path, line and symbol"));
    assert!(parse(json!({"action": "symbols"})).unwrap().contains("query"));
    assert!(parse(json!({"action": "rename", "path": "a.rs", "line": 1, "symbol": "a"})).unwrap().contains("new_name"));
    assert!(parse(json!({"action": "rename", "path": "a.rs", "line": 1, "symbol": "a", "new_name": "b c"})).is_some());
    assert!(parse(json!({"action": "symbols", "path": "a.rs"})).is_none());
    assert!(
        parse(json!({"action": "call_hierarchy", "path": "a.rs", "line": 1, "symbol": "f", "direction": "outgoing"})).is_none()
    );
}

#[test]
fn workspace_edits_of_either_shape_are_read_and_merged() {
    let range = json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}});
    let both = workspace_edits(&json!({"documentChanges": [
        {"textDocument": {"uri": "file:///a.rs", "version": 1}, "edits": [{"range": range, "newText": "x"}]},
        {"textDocument": {"uri": "file:///a.rs", "version": 1}, "edits": [{"range": range, "newText": "y", "annotationId": "z"}]}
    ]}))
    .unwrap();
    assert_eq!(both.len(), 1);
    assert_eq!(both[0].1.len(), 2);
    let changes = workspace_edits(&json!({"changes": {"file:///b.rs": [{"range": range, "newText": "x"}]}})).unwrap();
    assert_eq!(changes[0].0, "file:///b.rs");
}
