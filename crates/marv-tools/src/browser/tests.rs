//! The browser tool against a fake DevTools server: what it sends, what it answers, and what asks.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine;
use marv_core::{Provenance, ToolCall};
use serde_json::{Value, json};

use super::cdp::{Cdp, fake};
use super::launch::Running;
use super::*;
use crate::test_support::TempDir;
use crate::types::{ApprovalRequest, Approver, Decision, ProcessHost, ProcessInfo, StartResult};
use crate::{ToolRef, run_tool};

struct Dev {
    network: bool,
}

#[async_trait]
impl ProcessHost for Dev {
    async fn start(&self, _: &str, _: Option<&str>, _: bool) -> Result<StartResult, ToolError> {
        unreachable!()
    }
    fn logs(&self, _: &str, _: usize) -> Result<String, ToolError> {
        Ok(String::new())
    }
    async fn stop(&self, _: &str) -> bool {
        false
    }
    fn list(&self) -> Vec<ProcessInfo> {
        vec![ProcessInfo {
            name: "dev".into(),
            command: "npm run dev".into(),
            network: self.network,
            state: ProcessState::Running,
            exit_code: None,
            ports: vec![5173],
            notes: vec![],
            started_at: 0,
        }]
    }
}

#[derive(Default)]
struct Asked(Mutex<Vec<ApprovalRequest>>);

#[async_trait]
impl Approver for Asked {
    async fn approve(&self, request: ApprovalRequest) -> Decision {
        self.0.lock().unwrap().push(request);
        Decision::Yes
    }
}

fn tree() -> Value {
    json!({"nodes": [
        {"nodeId": "1", "role": {"value": "RootWebArea"}, "name": {"value": "Settings"}, "childIds": ["2", "3"], "backendDOMNodeId": 1},
        {"nodeId": "2", "parentId": "1", "role": {"value": "heading"}, "name": {"value": "Settings"}, "childIds": [], "backendDOMNodeId": 20},
        {"nodeId": "3", "parentId": "1", "role": {"value": "button"}, "name": {"value": "Save"}, "childIds": [], "backendDOMNodeId": 30}
    ]})
}

fn answer() -> fake::Answer {
    Arc::new(|method, params| {
        Some(match method {
            "Target.createTarget" => json!({"targetId": "T1"}),
            "Target.attachToTarget" => json!({"sessionId": "S1"}),
            "Page.navigate" => json!({"frameId": "F"}),
            "DOM.resolveNode" => json!({"object": {"objectId": "O1"}}),
            "Runtime.callFunctionOn" => json!({"result": {"type": "string", "value": "ok"}}),
            "Accessibility.getFullAXTree" => tree(),
            "DOM.getContentQuads" => json!({"quads": [[10, 20, 110, 20, 110, 60, 10, 60]]}),
            "Page.captureScreenshot" => json!({"data": base64::engine::general_purpose::STANDARD.encode(b"\x89PNG fake")}),
            "Runtime.evaluate" => match params["expression"].as_str().unwrap_or_default() {
                "document.readyState" => json!({"result": {"type": "string", "value": "complete"}}),
                "JSON.stringify([document.title, location.href])" => {
                    json!({"result": {"type": "string", "value": "[\"Settings\",\"http://localhost:5173/settings\"]"}})
                }
                _ => json!({"result": {"type": "object", "value": {"answer": 42}}}),
            },
            "Nope" => return None,
            _ => json!({}),
        })
    })
}

/// A context whose browser is the fake, and the log of what the fake was sent.
async fn fake_ctx(dir: &TempDir, network: bool) -> (ToolContext, fake::Log, Arc<BrowserSlot>) {
    let (client, server) = tokio::io::duplex(1 << 22);
    let log: fake::Log = Arc::default();
    let error = json!({"type": "error", "args": [{"type": "string", "value": "Failed to load settings"}]});
    let failed = json!({"requestId": "r1", "request": {"method": "GET", "url": "http://localhost:5173/api/settings"}});
    let events = vec![
        ("Page.navigate".to_string(), "Runtime.consoleAPICalled".to_string(), error),
        ("Page.navigate".to_string(), "Network.requestWillBeSent".to_string(), failed),
        (
            "Page.navigate".to_string(),
            "Network.responseReceived".to_string(),
            json!({"requestId": "r1", "response": {"status": 500}}),
        ),
    ];
    tokio::spawn(fake::serve(server, answer(), log.clone(), events));
    let cdp = Cdp::connect(client, "127.0.0.1:1", "/devtools/browser/x").await.unwrap();
    let slot = Arc::new(BrowserSlot::default());
    *slot.fake.lock().unwrap() = Some(Running::attached(cdp, dir.path().join("browser"), network, vec![5173]));
    let mut ctx = ToolContext::new(dir.path());
    ctx.browser = Some(slot.clone());
    ctx.processes = Some(Arc::new(Dev { network: false }));
    (ctx, log, slot)
}

fn call(args: Value) -> ToolCall {
    ToolCall { id: "c1".into(), name: BROWSER.into(), arguments: args.to_string() }
}

fn tools() -> Vec<ToolRef> {
    vec![Arc::new(Browser)]
}

fn sent(log: &fake::Log, method: &str) -> Vec<Value> {
    log.lock().unwrap().iter().filter(|(m, ..)| m == method).map(|(_, p, _)| p.clone()).collect()
}

#[tokio::test]
async fn opening_marvs_own_dev_server_asks_nothing_answers_with_the_tree_and_taints() {
    let dir = TempDir::new("browser-open");
    let (mut ctx, log, _) = fake_ctx(&dir, false).await;
    let asked = Arc::new(Asked::default());
    ctx.approver = Some(asked.clone());
    let out = run_tool(&call(json!({"action": "open", "url": "localhost:5173/settings"})), &ctx, &tools()).await.result;
    assert!(!out.is_error, "{}", out.output);
    assert!(asked.0.lock().unwrap().is_empty(), "Marv's own process doesn't ask");
    assert_eq!(sent(&log, "Page.navigate")[0]["url"], "http://localhost:5173/settings");
    assert!(
        out.output.starts_with("Opened http://localhost:5173/settings.\nPage: http://localhost:5173/settings · Settings\n\n"),
        "{}",
        out.output
    );
    assert!(out.output.contains("- heading \"Settings\" [e1]\n- button \"Save\" [e2]\n"), "{}", out.output);
    assert!(out.output.ends_with("1 console error since the last look: call console to read them."), "{}", out.output);
    assert_eq!(out.provenance, Provenance::Web);
    assert!(ctx.taint.is_tainted(), "page content is outside text");

    // A click lands in the middle of the element's box, as a real mouse.
    let out = run_tool(&call(json!({"action": "click", "ref": "e2"})), &ctx, &tools()).await.result;
    assert!(out.output.starts_with("Clicked e2."), "{}", out.output);
    let mouse = sent(&log, "Input.dispatchMouseEvent");
    assert_eq!(mouse.len(), 3);
    assert_eq!(
        (mouse[1]["type"].as_str(), mouse[1]["x"].as_f64(), mouse[1]["y"].as_f64()),
        (Some("mousePressed"), Some(60.0), Some(40.0))
    );
    assert_eq!(sent(&log, "DOM.getContentQuads")[0]["backendNodeId"], 30);
    let out = run_tool(&call(json!({"action": "click", "ref": "e9"})), &ctx, &tools()).await.result;
    assert!(out.is_error && out.output.contains("isn't in the last snapshot (e1 to e2)"), "{}", out.output);

    // Typing replaces the field's text in one input, then Enter.
    let out =
        run_tool(&call(json!({"action": "type", "ref": "e1", "text": "hello", "submit": true})), &ctx, &tools()).await.result;
    assert!(out.output.starts_with("Typed into e1 and pressed Enter."), "{}", out.output);
    assert_eq!(sent(&log, "Input.insertText")[0]["text"], "hello");
    assert_eq!(sent(&log, "Input.dispatchKeyEvent")[0]["key"], "Enter");

    let out = run_tool(&call(json!({"action": "console", "level": "error"})), &ctx, &tools()).await.result;
    assert_eq!(out.output, "[error] Failed to load settings\n");
    let out = run_tool(&call(json!({"action": "console"})), &ctx, &tools()).await.result;
    assert_eq!(out.output, "No console messages since the last look.\n", "taken once");
    let out = run_tool(&call(json!({"action": "network"})), &ctx, &tools()).await.result;
    assert_eq!(out.output, "GET http://localhost:5173/api/settings → 500\n");
}

#[tokio::test]
async fn a_screenshot_comes_back_as_an_image_and_a_file() {
    let dir = TempDir::new("browser-shot");
    let (ctx, log, _) = fake_ctx(&dir, false).await;
    run_tool(&call(json!({"action": "open", "url": "http://localhost:5173/"})), &ctx, &tools()).await;
    let out = run_tool(&call(json!({"action": "screenshot", "full_page": true})), &ctx, &tools()).await.result;
    // Saved beside the browser's folder (its sandbox can't write there), and handed on as a figure.
    let file = dir.path().join("browser-screenshots").join(format!("{}-1.png", std::process::id()));
    assert_eq!(out.figures, vec![file.clone()]);
    assert_eq!(std::fs::read(&file).unwrap(), b"\x89PNG fake");
    assert_eq!(
        out.output,
        format!("Screenshot of the whole page at http://localhost:5173/settings, saved as {}.", file.display())
    );
    assert_eq!(sent(&log, "Page.captureScreenshot")[0]["captureBeyondViewport"], true);
}

/// A second browser in the session counts from 1 again, in the same folder ("File exists").
#[tokio::test]
async fn a_screenshot_never_collides_with_an_earlier_browsers() {
    let dir = TempDir::new("browser-shot-again");
    let (ctx, _log, _) = fake_ctx(&dir, false).await;
    let shots = dir.path().join("browser-screenshots");
    std::fs::create_dir_all(&shots).unwrap();
    std::fs::write(shots.join(format!("{}-1.png", std::process::id())), "earlier").unwrap();
    run_tool(&call(json!({"action": "open", "url": "http://localhost:5173/"})), &ctx, &tools()).await;
    let out = run_tool(&call(json!({"action": "screenshot"})), &ctx, &tools()).await.result;
    assert_eq!(out.figures, vec![shots.join(format!("{}-2.png", std::process::id()))], "{}", out.output);
}

#[tokio::test]
async fn another_site_asks_per_site_and_never_runs_on_yolo_and_eval_asks_every_time() {
    let dir = TempDir::new("browser-ask");
    let (mut ctx, _log, _) = fake_ctx(&dir, true).await;
    let asked = Arc::new(Asked::default());
    ctx.approver = Some(asked.clone());
    ctx.yolo = true;
    let out = run_tool(&call(json!({"action": "open", "url": "https://example.com/docs/x"})), &ctx, &tools()).await.result;
    assert!(!out.is_error, "{}", out.output);
    {
        let asked = asked.0.lock().unwrap();
        assert_eq!(asked.len(), 1, "yolo doesn't open another site");
        assert_eq!(asked[0].scope.key, "web:example.com", "web_fetch's scope");
        assert!(asked[0].network);
    }
    for _ in 0..2 {
        let out = run_tool(&call(json!({"action": "eval", "js": "document.title"})), &ctx, &tools()).await.result;
        assert!(out.output.contains("\"answer\": 42"), "{}", out.output);
    }
    let asked = asked.0.lock().unwrap();
    assert_eq!(asked.len(), 3);
    assert!(asked[1].once && asked[2].once, "eval is asked every time");
}

#[tokio::test]
async fn a_tainted_conversation_asks_before_input_to_a_networked_page_but_not_to_marvs_own() {
    let dir = TempDir::new("browser-taint");
    let (mut ctx, _log, slot) = fake_ctx(&dir, true).await;
    let asked = Arc::new(Asked::default());
    ctx.approver = Some(asked.clone());
    run_tool(&call(json!({"action": "open", "url": "https://example.com/"})), &ctx, &tools()).await;
    assert!(ctx.taint.is_tainted());
    let before = asked.0.lock().unwrap().len();
    run_tool(&call(json!({"action": "type", "ref": "e1", "text": "secret"})), &ctx, &tools()).await;
    {
        let asked_now = asked.0.lock().unwrap();
        assert_eq!(asked_now.len(), before + 1);
        assert!(asked_now.last().unwrap().must_ask, "a person answers it");
    }
    // Snapshot and screenshot only read.
    run_tool(&call(json!({"action": "snapshot"})), &ctx, &tools()).await;
    assert_eq!(asked.0.lock().unwrap().len(), before + 1);
    assert!(slot.close());
    assert!(!slot.close());
    let out = run_tool(&call(json!({"action": "snapshot"})), &ctx, &tools()).await.result;
    assert!(out.is_error && out.output.contains("call open"), "{}", out.output);
}

#[tokio::test]
async fn without_a_browser_slot_the_tool_refuses_before_asking() {
    let mut ctx = ToolContext::new("/tmp");
    let asked = Arc::new(Asked::default());
    ctx.approver = Some(asked.clone());
    let out = run_tool(&call(json!({"action": "open", "url": "https://example.com"})), &ctx, &tools()).await.result;
    assert!(out.is_error && out.output.contains(NO_BROWSER), "{}", out.output);
    assert!(asked.0.lock().unwrap().is_empty());
    let out = run_tool(&call(json!({"action": "snapshot"})), &ctx, &tools()).await.result;
    assert!(out.is_error && out.output.contains(NO_BROWSER));
    let out = run_tool(&call(json!({"action": "click"})), &ctx, &tools()).await.result;
    assert!(out.invalid.as_deref().is_some_and(|i| i.contains("ref: click needs ref")), "{out:?}");
}

#[tokio::test]
async fn the_page_gets_its_own_session_and_the_domains_whose_events_are_kept() {
    let dir = TempDir::new("browser-prepare");
    let (client, server) = tokio::io::duplex(1 << 20);
    let log: fake::Log = Arc::default();
    tokio::spawn(fake::serve(server, answer(), log.clone(), vec![]));
    let cdp = Cdp::connect(client, "h", "/").await.unwrap();
    let running = Running::attached(cdp, dir.path().to_path_buf(), false, vec![]);
    page::prepare(&running, "/run/marv-browser/downloads").await.unwrap();
    let log = log.lock().unwrap().clone();
    let methods: Vec<&str> = log.iter().map(|(m, ..)| m.as_str()).collect();
    assert_eq!(methods[..3], ["Browser.setDownloadBehavior", "Target.createTarget", "Target.attachToTarget"]);
    assert_eq!(log[0].1["downloadPath"], "/run/marv-browser/downloads");
    assert!(log[3..].iter().all(|(_, _, s)| s.as_deref() == Some("S1")), "page commands go on the page's session");
    for domain in ["Page.enable", "Runtime.enable", "Network.enable", "Log.enable"] {
        assert!(methods.contains(&domain), "{domain}");
    }
}

#[test]
fn addresses_are_judged_against_marvs_running_processes() {
    let mut ctx = ToolContext::new("/tmp");
    ctx.processes = Some(Arc::new(Dev { network: false }));
    let at = |u: &str| destination(&normalize_url(u).unwrap(), &ctx);
    assert_eq!(at("localhost:5173/x"), Destination::Own { port: 5173, network: false });
    assert_eq!(at("http://127.0.0.1:5173"), Destination::Own { port: 5173, network: false });
    assert_eq!(at("http://[::1]:5173"), Destination::Own { port: 5173, network: false });
    assert_eq!(at("localhost:3000"), Destination::Other, "not a port of Marv's");
    assert_eq!(at("http://evil.example:5173"), Destination::Other);
    assert_eq!(at("about:blank"), Destination::Blank);
    assert_eq!(normalize_url("example.com").unwrap().as_str(), "https://example.com/");
    assert!(normalize_url("file:///etc/passwd").is_err());
    assert!(normalize_url("javascript:alert(1)").is_err());
    ctx.processes = Some(Arc::new(Dev { network: true }));
    assert_eq!(destination(&normalize_url("localhost:5173").unwrap(), &ctx), Destination::Own { port: 5173, network: true });
}
