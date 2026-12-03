//! The python tool against a real interpreter, in the sandbox where this machine has one. Every test that needs
//! Python returns early (passing) when `python3` isn't on PATH; the figure test also needs matplotlib.

use std::sync::Arc;
use std::time::{Duration, Instant};

use marv_core::ToolCall;

use super::kernel::{Ended, PythonKernel, StartContext, valid_figure_name};
use super::*;
use crate::registry::run_tool;
use crate::test_support::TempDir;
use crate::types::{ApprovalRequest, Approver, Decision};

fn has_python() -> bool {
    std::process::Command::new("python3").arg("-c").arg("pass").output().is_ok_and(|o| o.status.success())
}

fn has_module(name: &str) -> bool {
    std::process::Command::new("python3").arg("-c").arg(format!("import {name}")).output().is_ok_and(|o| o.status.success())
}

struct Yes;
#[async_trait]
impl Approver for Yes {
    async fn approve(&self, _request: ApprovalRequest) -> Decision {
        Decision::Yes
    }
}

/// A main agent's context: the kernel, an output folder, and someone who says yes (the sandbox may be unavailable
/// here, and then a run asks).
fn ctx(root: &TempDir, out: &TempDir, kernel: &Arc<PythonKernel>) -> ToolContext {
    let mut ctx = ToolContext::new(root.path());
    ctx.python = Some(kernel.clone());
    ctx.tool_output = Some(out.path().to_path_buf());
    ctx.approver = Some(Arc::new(Yes));
    ctx.approve_sandboxed = true;
    ctx
}

async fn call(ctx: &ToolContext, args: Value) -> ToolOutput {
    let call = ToolCall { id: "p1".into(), name: PYTHON.into(), arguments: args.to_string() };
    let out = run_tool(&call, ctx, crate::registry::builtin_tools()).await;
    out.result
}

#[tokio::test]
async fn state_persists_across_runs_and_the_last_expression_is_shown() {
    if !has_python() {
        return;
    }
    let (root, out) = (TempDir::new("py-state"), TempDir::new("py-state-out"));
    root.write("data.csv", "a,b\n1,2\n3,4\n");
    let kernel = Arc::new(PythonKernel::new());
    let ctx = ctx(&root, &out, &kernel);
    let first =
        call(&ctx, json!({"code": "import csv\nrows = list(csv.DictReader(open('data.csv')))\nprint('loaded', len(rows))"}))
            .await;
    assert!(first.output.contains("Started Python") && first.output.contains("loaded 2"), "{}", first.output);
    assert!(!first.is_error);
    let second = call(&ctx, json!({"action": "run", "code": "sum(int(r['b']) for r in rows)"})).await;
    assert!(second.output.contains("Out: 6") && !second.output.contains("Started Python"), "{}", second.output);
    let error = call(&ctx, json!({"code": "def f():\n    return 1/0\nf()"})).await;
    assert!(error.is_error && error.output.contains("ZeroDivisionError"), "{}", error.output);
    assert!(error.output.contains("<cell 3>") && !error.output.contains("driver"), "{}", error.output);
    // Still there after an error.
    let after = call(&ctx, json!({"code": "len(rows)"})).await;
    assert!(after.output.contains("Out: 2"), "{}", after.output);
    kernel.close().await;
}

#[tokio::test]
async fn vars_lists_what_is_defined_and_reset_forgets_it() {
    if !has_python() {
        return;
    }
    let (root, out) = (TempDir::new("py-vars"), TempDir::new("py-vars-out"));
    let kernel = Arc::new(PythonKernel::new());
    let ctx = ctx(&root, &out, &kernel);
    let none = call(&ctx, json!({"action": "vars"})).await;
    assert!(none.output.contains("No interpreter is running"), "{}", none.output);
    call(&ctx, json!({"code": "import os\nnumbers = [1, 2, 3]\nname = 'x'"})).await;
    let vars = call(&ctx, json!({"action": "vars"})).await;
    assert!(vars.output.contains("numbers: list, len 3") && vars.output.contains("name: str"), "{}", vars.output);
    assert!(vars.output.contains("Modules: os"), "{}", vars.output);
    let reset = call(&ctx, json!({"action": "reset"})).await;
    assert!(reset.output.contains("everything defined is gone"), "{}", reset.output);
    assert!(!kernel.is_running().await);
    let gone = call(&ctx, json!({"code": "numbers"})).await;
    assert!(gone.is_error && gone.output.contains("NameError") && gone.output.contains("Started Python"), "{}", gone.output);
    kernel.close().await;
}

#[tokio::test]
async fn a_run_past_its_timeout_is_interrupted_and_keeps_what_was_defined() {
    if !has_python() {
        return;
    }
    let (root, out) = (TempDir::new("py-timeout"), TempDir::new("py-timeout-out"));
    let kernel = Arc::new(PythonKernel::new());
    let ctx = ctx(&root, &out, &kernel);
    call(&ctx, json!({"code": "kept = 41"})).await;
    let started = Instant::now();
    let slow = call(&ctx, json!({"code": "import time\ntime.sleep(60)", "timeout": 1})).await;
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert!(slow.output.contains("[timed out after 1s: interrupted; everything defined is kept]"), "{}", slow.output);
    assert_eq!(slow.summary, "timed out after 1s");
    let kept = call(&ctx, json!({"code": "kept + 1"})).await;
    assert!(kept.output.contains("Out: 42"), "{}", kept.output);
    kernel.close().await;
}

#[tokio::test]
async fn interrupt_stops_a_run_in_progress_and_says_when_nothing_runs() {
    if !has_python() {
        return;
    }
    let (root, out) = (TempDir::new("py-interrupt"), TempDir::new("py-interrupt-out"));
    let kernel = Arc::new(PythonKernel::new());
    let ctx = ctx(&root, &out, &kernel);
    let idle = call(&ctx, json!({"action": "interrupt"})).await;
    assert!(idle.output.starts_with("Nothing is running"), "{}", idle.output);
    call(&ctx, json!({"code": "x = 1"})).await;
    let runner = {
        let ctx = ctx.clone();
        tokio::spawn(async move { call(&ctx, json!({"code": "while True:\n    x += 1"})).await })
    };
    let started = Instant::now();
    while !kernel.interrupt() {
        assert!(started.elapsed() < Duration::from_secs(10), "the run never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let out = tokio::time::timeout(Duration::from_secs(10), runner).await.unwrap().unwrap();
    assert!(out.output.contains("[interrupted; everything defined is kept]"), "{}", out.output);
    let after = call(&ctx, json!({"code": "x > 1"})).await;
    assert!(after.output.contains("Out: True"), "{}", after.output);
    kernel.close().await;
}

#[tokio::test]
async fn a_stopped_run_is_interrupted_and_a_crash_starts_fresh() {
    if !has_python() {
        return;
    }
    let (root, out) = (TempDir::new("py-stop"), TempDir::new("py-stop-out"));
    let kernel = PythonKernel::new();
    let start = StartContext {
        root: root.path().to_path_buf(),
        sandbox: Arc::new(marv_sandbox::Sandbox::from_env(true)),
        state: Some(out.path().join("python")),
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        stop.cancel();
    });
    let report = kernel.run("import time\ntime.sleep(60)", Duration::from_secs(60), &start, &cancel).await.unwrap();
    assert_eq!(report.ended, Some(Ended::Stopped));
    let fresh = tokio_util::sync::CancellationToken::new();
    let died =
        kernel.run("print('bye', flush=True)\nimport os\nos._exit(3)", Duration::from_secs(30), &start, &fresh).await.unwrap();
    assert_eq!(died.ended, Some(Ended::Died(Some(3))), "{died:?}");
    assert!(died.output.contains("bye"), "{died:?}");
    let again = kernel.run("1 + 1", Duration::from_secs(30), &start, &fresh).await.unwrap();
    assert_eq!(again.result.as_deref(), Some("2"));
    assert!(again.notes.iter().any(|n| n.starts_with("Started Python")), "{again:?}");
    kernel.close().await;
    let closed = kernel.run("1", Duration::from_secs(5), &start, &fresh).await;
    assert!(closed.is_err());
}

#[tokio::test]
async fn a_missing_package_is_named_with_the_command_that_installs_it() {
    if !has_python() {
        return;
    }
    let (root, out) = (TempDir::new("py-missing"), TempDir::new("py-missing-out"));
    let kernel = Arc::new(PythonKernel::new());
    let ctx = ctx(&root, &out, &kernel);
    let missing = call(&ctx, json!({"code": "import surely_not_installed_marv"})).await;
    assert!(missing.output.contains("surely_not_installed_marv isn't installed for this Python (python3)"), "{}", missing.output);
    assert!(missing.output.contains("uv pip install surely_not_installed_marv"), "{}", missing.output);
    kernel.close().await;
}

#[tokio::test]
async fn the_interpreter_has_no_network_in_the_sandbox() {
    if !has_python() || !marv_sandbox::Sandbox::from_env(true).active() {
        return;
    }
    let (root, out) = (TempDir::new("py-net"), TempDir::new("py-net-out"));
    let kernel = Arc::new(PythonKernel::new());
    let ctx = ctx(&root, &out, &kernel);
    let net = call(
        &ctx,
        json!({"code": "import socket\ntry:\n    socket.create_connection(('1.1.1.1', 53), timeout=3)\n    seen = 'reached'\nexcept OSError:\n    seen = 'no network'\nseen"}),
    )
    .await;
    assert!(net.output.contains("Out: 'no network'"), "{}", net.output);
    assert_eq!(net.provenance, marv_core::Provenance::Project);
    kernel.close().await;
}

#[tokio::test]
async fn figures_are_saved_as_png_and_returned_as_paths() {
    if !has_python() || !has_module("matplotlib") {
        return;
    }
    let (root, out) = (TempDir::new("py-fig"), TempDir::new("py-fig-out"));
    let kernel = Arc::new(PythonKernel::new());
    let ctx = ctx(&root, &out, &kernel);
    let drawn = call(&ctx, json!({"code": "import matplotlib.pyplot as plt\nplt.plot([1, 2, 3])\nplt.show()"})).await;
    assert_eq!(drawn.figures, vec![out.path().join("python/figure-1.png")], "{}", drawn.output);
    assert!(drawn.output.contains("figure-1.png") && drawn.summary == "1 figure", "{}", drawn.output);
    let bytes = std::fs::read(&drawn.figures[0]).unwrap();
    assert!(bytes.starts_with(b"\x89PNG"));
    // Closed after it was saved: the next run draws only its own, numbered on (a run without one takes no number).
    call(&ctx, json!({"code": "1"})).await;
    let next = call(&ctx, json!({"code": "plt.figure(); plt.bar([1], [2]); None"})).await;
    assert_eq!(next.figures, vec![out.path().join("python/figure-2.png")]);
    kernel.close().await;
}

#[test]
fn only_names_the_driver_makes_are_figures() {
    assert!(valid_figure_name("figure-12.png"));
    for bad in ["../figure-1.png", "figure-1.png/..", "figure-x.png", "figure-1.jpg", "/etc/passwd", "figure-1.png\n"] {
        assert!(!valid_figure_name(bad), "{bad}");
    }
}

#[test]
fn approvals_are_bash_s_for_a_sandboxed_command_without_network() {
    let tool = PythonTool;
    let run: PythonInput = serde_json::from_value(json!({"code": "1"})).unwrap();
    let vars: PythonInput = serde_json::from_value(json!({"action": "vars"})).unwrap();
    let mut ctx = ToolContext::new("/tmp");
    let mut sandbox = marv_sandbox::Sandbox::from_env(true);
    sandbox.assume_backend = true;
    ctx.sandbox = Arc::new(sandbox.clone());
    assert!(tool.auto_safe(&run, &ctx) && tool.auto_sandboxed(&run, &ctx));
    assert_eq!(tool.needs_approval(&run), None);
    assert_eq!(tool.needs_approval(&vars), Some(false));
    assert_eq!(tool.provenance_in(&run, &ctx), marv_core::Provenance::Project);
    ctx.mode = crate::CallMode::Woken;
    assert!(tool.auto_safe(&run, &ctx) && !tool.auto_sandboxed(&run, &ctx), "a woken turn asks");
    sandbox.enabled = false;
    ctx.sandbox = Arc::new(sandbox);
    assert!(!tool.auto_safe(&run, &ctx));
    assert_eq!(tool.provenance_in(&run, &ctx), marv_core::Provenance::Network);
    assert!(tool.uses_network_in(&run, &ctx));
    assert_eq!(tool.scope(&run).unwrap().key, "python:1");
    assert!(tool.check(&serde_json::from_value(json!({"action": "run"})).unwrap()).is_err());
}

#[tokio::test]
async fn a_subagent_has_no_interpreter() {
    let out = PythonTool.run(&serde_json::from_value(json!({"code": "1"})).unwrap(), &ToolContext::new("/tmp")).await;
    assert_eq!(out.unwrap_err().0, NO_KERNEL);
}
