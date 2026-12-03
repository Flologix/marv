//! #320: the browser tool with a real Chromium in a real sandbox, opening a page a background process serves through
//! the relay. Skipped where bubblewrap or a Chromium isn't there; nothing reaches the internet.

mod support;

use std::sync::Arc;

use marv_core::ToolCall;
use marv_tools::browser::{BROWSER, Browser, BrowserSlot};
use marv_tools::{ProcessForwards, ProcessHost, ToolContext, ToolRef};
use serde_json::{Value, json};
use support::{Dirs, free_port};

fn call(args: Value) -> ToolCall {
    ToolCall { id: "b1".into(), name: BROWSER.into(), arguments: args.to_string() }
}

#[tokio::test]
async fn the_browser_opens_a_dev_server_clicks_and_takes_a_screenshot_then_dies_with_close() {
    require_bwrap!();
    let path = std::env::var("PATH").unwrap_or_default();
    if marv_tools::browser::launch::find_browser(&path, std::env::var("MARV_BROWSER").ok().as_deref()).is_none() {
        eprintln!("skipped: no Chromium here");
        return;
    }
    let dirs = Dirs::new("browser");
    let manager = support::manager(&dirs, 5000);
    let port = free_port();
    let page = "<!doctype html><title>Settings</title><h1>Settings</h1><button onclick=\"document.title=1;console.error(2)\">Save</button>";
    manager.start(&support::serve(&[port], page), Some("dev"), false).await.unwrap();
    assert!(support::until(|| manager.list().iter().any(|p| p.ports.contains(&port)), std::time::Duration::from_secs(10)).await);

    let mut ctx = ToolContext::new(&dirs.root);
    let mut sandbox = marv_sandbox::Sandbox::from_env(true);
    sandbox.home = dirs.home.clone();
    ctx.home = dirs.home.clone();
    ctx.sandbox = Arc::new(sandbox);
    ctx.processes = Some(Arc::new(manager.clone()) as Arc<dyn ProcessHost>);
    ctx.forwards = Some(Arc::new(manager.clone()) as Arc<dyn ProcessForwards>);
    ctx.tool_output = Some(dirs.root.parent().unwrap().join("out"));
    let slot = Arc::new(BrowserSlot::with_socket_parent(dirs.runtime.clone()));
    ctx.browser = Some(slot.clone());
    let tools: Vec<ToolRef> = vec![Arc::new(Browser)];

    let out =
        marv_tools::run_tool(&call(json!({"action": "open", "url": format!("localhost:{port}/")})), &ctx, &tools).await.result;
    assert!(!out.is_error, "{}", out.output);
    assert!(
        out.output.contains("- heading \"Settings\" [e1] level=1") && out.output.contains("- button \"Save\" [e2]"),
        "{}",
        out.output
    );
    assert!(ctx.taint.is_tainted());

    let out = marv_tools::run_tool(&call(json!({"action": "click", "ref": "e2"})), &ctx, &tools).await.result;
    assert!(
        out.output.contains("Page: http://localhost") && out.output.contains("· 1\n"),
        "the click ran the page's handler: {}",
        out.output
    );
    let out = marv_tools::run_tool(&call(json!({"action": "console", "level": "error"})), &ctx, &tools).await.result;
    assert!(out.output.starts_with("[error] 2"), "{}", out.output);

    let out = marv_tools::run_tool(&call(json!({"action": "screenshot"})), &ctx, &tools).await.result;
    let png = std::fs::read(&out.figures[0]).expect("a screenshot");
    assert!(png.starts_with(b"\x89PNG"), "a PNG");

    // Another site needs the network, which this sandbox never gives without asking (and no one is here to ask).
    let out = marv_tools::run_tool(&call(json!({"action": "open", "url": "https://example.com/"})), &ctx, &tools).await.result;
    assert!(out.is_error && out.output.contains("no one to ask"), "{}", out.output);

    assert!(slot.close());
    assert!(!slot.is_open());
    // The profile was thrown away; the screenshot stays in the tool-output folder.
    let folder = dirs.root.parent().unwrap().join("out/browser");
    assert!(support::until(|| !folder.join("profile").exists(), std::time::Duration::from_secs(5)).await);
    assert!(dirs.root.parent().unwrap().join("out/browser-screenshots").read_dir().unwrap().count() == 1);
    manager.close_all().await;
}
