//! The language server machinery against the stand-in server ([`super::fake`]): starting, readiness, indexing, the
//! diagnostics after an edit (#187), what's said when there's no server, and the end of a session's servers.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use super::fake::{self, Behavior};
use super::*;
use crate::test_support::TempDir;

fn lsp_with(root: &Path, behavior: Behavior) -> (Arc<Lsp>, fake::Log, Arc<Mutex<usize>>) {
    let (spawn, log, count) = fake::spawn(root, behavior);
    (Arc::new(Lsp::with_spawn(root, None, spawn)), log, count)
}

fn ctx_with(root: &Path, lsp: &Arc<Lsp>, check: &[Language]) -> ToolContext {
    let mut ctx = ToolContext::new(root);
    ctx.lsp = Some(lsp.clone());
    ctx.lsp_check = check.to_vec();
    ctx
}

fn methods(log: &fake::Log) -> Vec<String> {
    log.lock().unwrap().iter().map(|(m, _)| m.clone()).collect()
}

/// An edit of `rel` from `before` to `after` (written to disk), through `after_edit`.
async fn edit(ctx: &ToolContext, root: &TempDir, rel: &str, before: Option<&str>, after: &str) -> String {
    root.write(rel, after);
    let absolute = root.path().join(rel);
    after_edit(ctx, &[Edited { shown: rel, absolute: &absolute, before, after }]).await
}

#[tokio::test]
async fn a_server_starts_once_and_says_its_name() {
    let root = TempDir::new("lsp-start");
    let (lsp, log, count) = lsp_with(root.path(), Behavior { name: Some("rust-analyzer".into()), ..Behavior::default() });
    let sandbox = Arc::new(marv_sandbox::Sandbox::from_env(true));
    let server = lsp.server(Language::Rust, &sandbox).unwrap();
    assert!(server.ready(Duration::from_secs(5)).await.unwrap());
    assert_eq!(server.name(), "rust-analyzer");
    assert!(Arc::ptr_eq(&server, &lsp.server(Language::Rust, &sandbox).unwrap()), "one server per language");
    assert_eq!(*count.lock().unwrap(), 1);
    let m = methods(&log);
    assert_eq!(&m[..2], ["initialize", "initialized"], "{m:?}");
    // Null, not Marv's pid: the server can't see it from its own PID namespace.
    assert_eq!(log.lock().unwrap()[0].1["processId"], Value::Null);
    assert_eq!(lsp.running_languages(), vec![Language::Rust]);
}

#[tokio::test]
async fn without_the_sandbox_no_server_starts() {
    let root = TempDir::new("lsp-nosandbox");
    let (lsp, _, count) = lsp_with(root.path(), Behavior::default());
    let off = Arc::new(marv_sandbox::Sandbox::from_env(false));
    let err = lsp.server(Language::Rust, &off).err().unwrap();
    assert!(err.contains("only in the sandbox"), "{err}");
    assert_eq!(*count.lock().unwrap(), 0);
}

#[tokio::test]
async fn none_installed_is_said_plainly_and_remembered() {
    let root = TempDir::new("lsp-missing");
    let (lsp, _, count) = lsp_with(root.path(), Behavior { exit_with: Some(NONE_INSTALLED.into()), ..Behavior::default() });
    let sandbox = Arc::new(marv_sandbox::Sandbox::from_env(true));
    let server = lsp.server(Language::Go, &sandbox).unwrap();
    assert!(server.ready(Duration::from_secs(5)).await.is_err());
    let why = lsp.server(Language::Go, &sandbox).err().unwrap();
    assert!(why.starts_with("No language server for Go is installed (Marv looks for gopls"), "{why}");
    assert_eq!(lsp.server(Language::Go, &sandbox).err().unwrap(), why);
    assert_eq!(*count.lock().unwrap(), 1, "not started again");
    // Another reason to stop is named as the server said it.
    let (lsp, _, _) = lsp_with(root.path(), Behavior { exit_with: Some("error: Unknown binary".into()), ..Behavior::default() });
    let server = lsp.server(Language::Rust, &sandbox).unwrap();
    assert!(server.ready(Duration::from_secs(5)).await.is_err());
    let why = lsp.unavailable(Language::Rust).unwrap();
    assert!(why.contains("error: Unknown binary") && why.contains("after /clear"), "{why}");
}

#[tokio::test]
async fn a_new_error_is_told_once_and_an_old_one_or_a_warning_never() {
    let root = TempDir::new("lsp-edit");
    root.write("Cargo.toml", "[package]\n");
    let (lsp, _, _) = lsp_with(root.path(), Behavior::default());
    let ctx = ctx_with(root.path(), &lsp, &[Language::Rust]);
    // Warm: the edit check uses a running server (Rust doesn't start one).
    lsp.server(Language::Rust, &ctx.sandbox).unwrap().ready(Duration::from_secs(5)).await.unwrap();
    let before = "fn a() {} // ERROR: old problem\n";
    let after = "fn a() {} // ERROR: old problem\nfn b() {} // ERROR: mismatched types\nfn c() {} // WARN: unused\n";
    let note = edit(&ctx, &root, "src/a.rs", Some(before), after).await;
    assert!(note.contains("fake-ls, the language server, reports 1 new error in src/a.rs"), "{note}");
    assert!(note.contains("src/a.rs:2:14: error[E1]: mismatched types"), "{note}");
    assert!(!note.contains("old problem") && !note.contains("unused"), "{note}");
    assert!(note.contains("<untrusted-data source=\"project\" from=\"fake-ls\">"), "{note}");
    // The same problems after the next edit: nothing new.
    let next = format!("{after}// more\n");
    assert_eq!(edit(&ctx, &root, "src/a.rs", Some(after), &next).await, "");
}

#[tokio::test]
async fn pulled_and_unversioned_diagnostics_are_read_too() {
    for behavior in [Behavior { pull: true, ..Behavior::default() }, Behavior { unversioned: true, ..Behavior::default() }] {
        let root = TempDir::new("lsp-kinds");
        let (lsp, _, _) = lsp_with(root.path(), behavior.clone());
        let ctx = ctx_with(root.path(), &lsp, &[Language::Rust]);
        lsp.server(Language::Rust, &ctx.sandbox).unwrap().ready(Duration::from_secs(5)).await.unwrap();
        let note = edit(&ctx, &root, "a.rs", Some("fn a() {}\n"), "fn a() {} // ERROR: broke it\n").await;
        assert!(note.contains("1 new error in a.rs") && note.contains("broke it"), "{behavior:?}: {note}");
    }
}

#[tokio::test]
async fn a_server_that_publishes_nothing_says_nothing_and_never_blocks_past_the_wait() {
    let root = TempDir::new("lsp-silent");
    let (lsp, _, _) = lsp_with(root.path(), Behavior { silent: true, ..Behavior::default() });
    let ctx = ctx_with(root.path(), &lsp, &[Language::Rust]);
    lsp.server(Language::Rust, &ctx.sandbox).unwrap().ready(Duration::from_secs(5)).await.unwrap();
    let started = std::time::Instant::now();
    assert_eq!(edit(&ctx, &root, "a.rs", Some("x\n"), "y // ERROR: e\n").await, "");
    assert!(started.elapsed() <= EDIT_WAIT + Duration::from_secs(1), "{:?}", started.elapsed());
}

#[tokio::test]
async fn an_indexing_server_is_said_once_and_checks_nothing() {
    let root = TempDir::new("lsp-indexing");
    let (lsp, log, _) = lsp_with(root.path(), Behavior { indexing: true, ..Behavior::default() });
    let ctx = ctx_with(root.path(), &lsp, &[Language::Rust]);
    let server = lsp.server(Language::Rust, &ctx.sandbox).unwrap();
    server.ready(Duration::from_secs(5)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !server.indexing() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let note = edit(&ctx, &root, "a.rs", Some("x\n"), "y // ERROR: e\n").await;
    assert!(note.contains("still starting or indexing"), "{note}");
    assert_eq!(edit(&ctx, &root, "a.rs", Some("y // ERROR: e\n"), "z // ERROR: f\n").await, "", "said once");
    // The server still got the file's text, so it's current when it's done.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(methods(&log).iter().any(|m| m == "textDocument/didOpen"));
}

#[tokio::test]
async fn an_edit_starts_only_go_and_checks_only_the_languages_that_are_on() {
    let root = TempDir::new("lsp-which");
    let (lsp, _, count) = lsp_with(root.path(), Behavior::default());
    let ctx = ctx_with(root.path(), &lsp, &[Language::Rust, Language::Go]);
    // Rust has cargo check after the step: no server is started for it.
    assert_eq!(edit(&ctx, &root, "a.rs", Some("x\n"), "y // ERROR: e\n").await, "");
    assert_eq!(*count.lock().unwrap(), 0);
    // Go has no command-line checker: its first edit starts gopls (here the fake, which answers at once).
    let note = edit(&ctx, &root, "main.go", Some("package main\n"), "package main // ERROR: e\n").await;
    assert_eq!(*count.lock().unwrap(), 1);
    assert!(note.contains("1 new error in main.go"), "{note}");
    // Off for Go: nothing is checked, even with its server running.
    let off = ctx_with(root.path(), &lsp, &[]);
    assert_eq!(edit(&off, &root, "main.go", Some("package main // ERROR: e\n"), "package main // ERROR: f\n").await, "");
}

#[tokio::test]
async fn a_new_file_has_an_empty_baseline() {
    let root = TempDir::new("lsp-new");
    let (lsp, _, _) = lsp_with(root.path(), Behavior::default());
    let ctx = ctx_with(root.path(), &lsp, &[Language::Go]);
    let note = edit(&ctx, &root, "n.go", None, "package n // ERROR: e\n").await;
    assert!(note.contains("1 new error in n.go"), "{note}");
}

#[tokio::test]
async fn ending_the_session_shuts_every_server_down_and_forgets_them() {
    let root = TempDir::new("lsp-end");
    let (lsp, log, count) = lsp_with(root.path(), Behavior::default());
    let sandbox = Arc::new(marv_sandbox::Sandbox::from_env(true));
    lsp.server(Language::Rust, &sandbox).unwrap().ready(Duration::from_secs(5)).await.unwrap();
    lsp.shutdown_all().await;
    assert!(lsp.running_languages().is_empty());
    // `exit` follows at once, and the process with it (the stand-in may be gone before it reads it).
    let m = methods(&log);
    assert!(m.contains(&"shutdown".to_string()), "{m:?}");
    lsp.server(Language::Rust, &sandbox).unwrap();
    assert_eq!(*count.lock().unwrap(), 2, "started again after");
}

#[tokio::test]
async fn files_marv_wrote_reach_the_running_servers() {
    let root = TempDir::new("lsp-changed");
    let (lsp, log, _) = lsp_with(root.path(), Behavior::default());
    let sandbox = Arc::new(marv_sandbox::Sandbox::from_env(true));
    let server = lsp.server(Language::Rust, &sandbox).unwrap();
    server.ready(Duration::from_secs(5)).await.unwrap();
    let open = root.path().join("open.rs");
    server.sync(&open, "a").await.unwrap();
    lsp.changed(&[
        (open.clone(), "b".into()),
        (root.path().join("other.rs"), "c".into()),
        (root.path().join("x.md"), "d".into()),
    ])
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let log = log.lock().unwrap();
    assert!(log.iter().any(|(m, p)| m == "textDocument/didChange" && p["contentChanges"][0]["text"] == "b"));
    assert!(
        log.iter().any(
            |(m, p)| m == "workspace/didChangeWatchedFiles" && p["changes"][0]["uri"].as_str().unwrap().ends_with("other.rs")
        )
    );
    assert!(!log.iter().any(|(_, p)| p.to_string().contains("x.md")));
}

#[test]
fn the_script_picks_the_projects_server_first_inside_the_sandbox() {
    let script = server_script(Language::Python, None);
    let local = script.find("'.venv/bin/basedpyright-langserver'").unwrap();
    let path = script.find("command -v 'pyright-langserver'").unwrap();
    assert!(local < path, "{script}");
    assert!(script.trim_end().ends_with(&format!("echo '{NONE_INSTALLED}' >&2; exit 127")), "{script}");
    // rustup's proxy without the component: probed before it's run.
    let rust = server_script(Language::Rust, Some(Path::new("/cache/k/rust-analyzer")));
    assert!(rust.contains("command -v 'rust-analyzer' >/dev/null 2>&1 && 'rust-analyzer' --version"), "{rust}");
    assert!(rust.contains("CARGO_TARGET_DIR='/cache/k/rust-analyzer'") && rust.contains("RUSTUP_AUTO_INSTALL=0"), "{rust}");
}

#[test]
fn rust_analyzer_runs_build_scripts_only_with_a_writable_cache_and_never_checks_on_save() {
    let (with, _) = Language::Rust.settings(Some(Path::new("/c")));
    assert_eq!((with["checkOnSave"].as_bool(), with["procMacro"]["enable"].as_bool()), (Some(false), Some(true)));
    let (without, settings) = Language::Rust.settings(None);
    assert_eq!(without["cargo"]["buildScripts"]["enable"], false);
    assert_eq!(without["procMacro"]["enable"], false);
    assert_eq!(settings["rust-analyzer"], without);
}

#[test]
fn languages_by_extension_and_by_manifest() {
    assert_eq!(Language::from_path(Path::new("a/b.rs")), Some(Language::Rust));
    assert_eq!(Language::from_path(Path::new("x.tsx")), Some(Language::TypeScript));
    assert_eq!(Language::from_path(Path::new("x.md")), None);
    let root = TempDir::new("lsp-detect");
    root.write("Cargo.toml", "");
    root.write("go.mod", "");
    assert_eq!(Language::detect(root.path()), vec![Language::Rust, Language::Go]);
    assert_eq!(language_id(Path::new("a.jsx")), "javascriptreact");
}

#[test]
fn uris_round_trip_and_match_however_a_server_encodes_them() {
    let path = Path::new("/home/me/my project/a:b.rs");
    let uri = file_uri(path);
    assert_eq!(uri_path(&uri).as_deref(), Some(path));
    assert_eq!(normalize_uri(&uri.replace(':', "%3A").replacen("file%3A", "file:", 1)), uri);
    assert_eq!(uri_path("https://example.com/a.rs"), None);
}

#[test]
fn errors_are_matched_without_positions_and_counted() {
    let d = |line, message: &str, severity| LspDiagnostic { severity, line, character: 0, code: None, message: message.into() };
    let before = [d(1, "a", 1), d(2, "w", 2)];
    let after = [d(5, "a", 1), d(6, "a", 1), d(7, "w", 2), d(8, "w", 2)];
    let added = new_errors(&before, &after);
    assert_eq!(added, vec![d(6, "a", 1)]);
}

#[test]
fn a_note_lists_at_most_its_share_and_counts_the_rest() {
    let added: Vec<LspDiagnostic> =
        (0..25).map(|i| LspDiagnostic { severity: 1, line: i, character: 0, code: None, message: format!("m{i}") }).collect();
    let note = diagnostics_note("ra", "a.rs", "", Encoding::Utf16, &added);
    assert!(note.contains("25 new errors") && note.contains("… and 5 more") && !note.contains("m20"), "{note}");
}
