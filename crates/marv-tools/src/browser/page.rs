//! What the browser tool does to the page (#320), each as a few DevTools commands: navigate and wait for the load,
//! read the accessibility tree, click and type like a person (real mouse and key events at the element, not a
//! JavaScript `click()`), screenshots, and the page's console and network since the last look.

use std::time::Duration;

use base64::Engine;
use serde_json::{Value, json};

use super::cdp::{ConsoleEntry, NetworkEntry};
use super::launch::{Running, VIEWPORT};
use super::snapshot;

/// How long a navigation may take to load before the tool answers with what's there.
pub const LOAD_WAIT: Duration = Duration::from_secs(15);
/// After a click, key or scroll: how long a page it starts loading may take.
const ACTION_WAIT: Duration = Duration::from_secs(5);
/// A full-page screenshot's tallest part (CSS pixels); the image is scaled to 1568 px on its long side anyway.
pub const MAX_FULL_PAGE: f64 = 6_000.0;
/// What `eval` returns at most.
pub const MAX_EVAL_CHARS: usize = 20_000;

/// The connection's setup after the start: a page of its own on a flattened session, the domains whose events the
/// tool keeps, downloads into the browser's folder, and the viewport.
pub async fn prepare(running: &Running, downloads: &str) -> Result<(), String> {
    let cdp = &running.cdp;
    // Not every build has it (the old headless shell answers "not found"): downloads are then refused by the browser.
    let _ = cdp.browser_call("Browser.setDownloadBehavior", json!({"behavior": "allow", "downloadPath": downloads})).await;
    let target = cdp.browser_call("Target.createTarget", json!({"url": "about:blank"})).await?;
    let target = target["targetId"].as_str().ok_or("the browser made no page")?.to_string();
    let session = cdp.browser_call("Target.attachToTarget", json!({"targetId": target, "flatten": true})).await?;
    cdp.set_session(session["sessionId"].as_str().ok_or("the browser gave no session for the page")?.to_string());
    for domain in ["Page", "Runtime", "Network", "Log", "DOM"] {
        cdp.call(&format!("{domain}.enable"), json!({})).await?;
    }
    let (width, height) = VIEWPORT;
    cdp.call(
        "Emulation.setDeviceMetricsOverride",
        json!({"width": width, "height": height, "deviceScaleFactor": 1, "mobile": false}),
    )
    .await?;
    Ok(())
}

/// The page's title and address.
pub async fn location(running: &Running) -> (String, String) {
    let value = eval_value(running, "JSON.stringify([document.title, location.href])").await.ok();
    let parsed: Option<(String, String)> = value.as_ref().and_then(Value::as_str).and_then(|s| serde_json::from_str(s).ok());
    parsed.unwrap_or_default()
}

async fn eval_value(running: &Running, expression: &str) -> Result<Value, String> {
    let result = running.cdp.call("Runtime.evaluate", json!({"expression": expression, "returnByValue": true})).await?;
    Ok(result["result"]["value"].clone())
}

/// Waits until the document has loaded, at most `limit`. False: it was still loading.
async fn wait_loaded(running: &Running, limit: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if eval_value(running, "document.readyState").await.ok().as_ref().and_then(Value::as_str) == Some("complete") {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Goes to `url` and waits for it to load. `Ok(false)`: it was still loading after [`LOAD_WAIT`].
pub async fn navigate(running: &Running, url: &str) -> Result<bool, String> {
    let result = running.cdp.call("Page.navigate", json!({"url": url})).await?;
    if let Some(error) = result["errorText"].as_str().filter(|e| !e.is_empty()) {
        return Err(format!("The page didn't load: {error}"));
    }
    running.refs.lock().unwrap_or_else(|e| e.into_inner()).clear();
    // The new document may not have replaced the old one yet: a moment before asking it whether it's loaded.
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(wait_loaded(running, LOAD_WAIT).await)
}

/// The accessibility tree as text; its refs replace the last snapshot's.
pub async fn snapshot(running: &Running) -> Result<snapshot::Snapshot, String> {
    let tree = running.cdp.call("Accessibility.getFullAXTree", json!({})).await?;
    let nodes = tree["nodes"].as_array().cloned().unwrap_or_default();
    let snap = snapshot::render(&nodes);
    *running.refs.lock().unwrap_or_else(|e| e.into_inner()) = snap.refs.clone();
    Ok(snap)
}

/// The element a ref names (`e12`, or `12`).
pub fn node_of(running: &Running, element: &str) -> Result<i64, String> {
    let number = element.trim().trim_start_matches(['e', 'E']).parse::<usize>().ok().filter(|n| *n > 0);
    let refs = running.refs.lock().unwrap_or_else(|e| e.into_inner());
    match number.and_then(|n| refs.get(n - 1)) {
        Some(id) => Ok(*id),
        None if refs.is_empty() => Err(format!("ref {element}: there's no snapshot of this page yet; take one to get refs.")),
        None => Err(format!("ref {element} isn't in the last snapshot (e1 to e{}); take a new snapshot.", refs.len())),
    }
}

/// A node error in plain words: the element went away (the page changed).
fn gone(element: &str, e: String) -> String {
    if e.contains("No node") || e.contains("not found") || e.contains("Could not compute") {
        format!("The element {element} is gone or not visible (the page changed?): take a new snapshot. ({e})")
    } else {
        e
    }
}

/// The element's box in the viewport (CSS pixels): x, y, width, height. Scrolled into view first.
async fn box_of(running: &Running, element: &str) -> Result<(f64, f64, f64, f64), String> {
    let node = node_of(running, element)?;
    let cdp = &running.cdp;
    let _ = cdp.call("DOM.scrollIntoViewIfNeeded", json!({"backendNodeId": node})).await;
    let quads = cdp.call("DOM.getContentQuads", json!({"backendNodeId": node})).await.map_err(|e| gone(element, e))?;
    let quad: Vec<f64> = quads["quads"][0].as_array().map(|q| q.iter().filter_map(Value::as_f64).collect()).unwrap_or_default();
    if quad.len() < 8 {
        return Err(format!("The element {element} has no box on the page (hidden?): take a new snapshot or a screenshot."));
    }
    let xs = [quad[0], quad[2], quad[4], quad[6]];
    let ys = [quad[1], quad[3], quad[5], quad[7]];
    let (x0, x1) = (xs.iter().cloned().fold(f64::MAX, f64::min), xs.iter().cloned().fold(f64::MIN, f64::max));
    let (y0, y1) = (ys.iter().cloned().fold(f64::MAX, f64::min), ys.iter().cloned().fold(f64::MIN, f64::max));
    Ok((x0, y0, x1 - x0, y1 - y0))
}

/// A real click at the middle of the element.
pub async fn click(running: &Running, element: &str) -> Result<(), String> {
    let (x, y, w, h) = box_of(running, element).await?;
    let (x, y) = (x + w / 2.0, y + h / 2.0);
    let cdp = &running.cdp;
    cdp.call("Input.dispatchMouseEvent", json!({"type": "mouseMoved", "x": x, "y": y})).await?;
    for kind in ["mousePressed", "mouseReleased"] {
        cdp.call("Input.dispatchMouseEvent", json!({"type": kind, "x": x, "y": y, "button": "left", "clickCount": 1})).await?;
    }
    settle(running).await;
    Ok(())
}

/// A moment for what the action started (a navigation, a re-render), then its load if it navigated.
async fn settle(running: &Running) {
    tokio::time::sleep(Duration::from_millis(250)).await;
    wait_loaded(running, ACTION_WAIT).await;
}

/// The element as a JavaScript object, for a function to run on it.
async fn object_of(running: &Running, element: &str) -> Result<String, String> {
    let node = node_of(running, element)?;
    let resolved = running.cdp.call("DOM.resolveNode", json!({"backendNodeId": node})).await.map_err(|e| gone(element, e))?;
    resolved["object"]["objectId"].as_str().map(String::from).ok_or_else(|| gone(element, "No node".into()))
}

async fn call_on(running: &Running, object: &str, function: &str, args: Vec<Value>) -> Result<Value, String> {
    let args: Vec<Value> = args.into_iter().map(|v| json!({"value": v})).collect();
    let result = running
        .cdp
        .call(
            "Runtime.callFunctionOn",
            json!({"objectId": object, "functionDeclaration": function, "arguments": args, "returnByValue": true}),
        )
        .await?;
    if let Some(details) = result.get("exceptionDetails") {
        return Err(details["exception"]["description"].as_str().unwrap_or("the page threw").to_string());
    }
    Ok(result["result"]["value"].clone())
}

/// Replaces the field's text with `text` (focused, cleared, then typed as one input). `submit`: Enter after it.
pub async fn type_text(running: &Running, element: &str, text: &str, submit: bool) -> Result<(), String> {
    let node = node_of(running, element)?;
    running.cdp.call("DOM.focus", json!({"backendNodeId": node})).await.map_err(|e| gone(element, e))?;
    let object = object_of(running, element).await?;
    // Cleared the way a framework hears it: an input event after the value changes.
    let clear = "function() { if ('value' in this && this.value !== '') { this.value = ''; this.dispatchEvent(new Event('input', {bubbles: true})); } else if (this.isContentEditable) { this.textContent = ''; } }";
    call_on(running, &object, clear, vec![]).await?;
    running.cdp.call("Input.insertText", json!({"text": text})).await?;
    if submit {
        press(running, "Enter").await?;
    } else {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// Picks the option whose value or visible text is `value` in a `<select>`.
pub async fn select(running: &Running, element: &str, value: &str) -> Result<(), String> {
    let object = object_of(running, element).await?;
    let pick = "function(v) { if (!this.options) return 'not a select: ' + this.tagName.toLowerCase(); const o = [...this.options].find(o => o.value === v || o.label === v || o.text.trim() === v); if (!o) return 'no option \"' + v + '\"; the options are: ' + [...this.options].map(o => JSON.stringify(o.text.trim())).join(', '); this.value = o.value; this.dispatchEvent(new Event('input', {bubbles: true})); this.dispatchEvent(new Event('change', {bubbles: true})); return 'ok'; }";
    match call_on(running, &object, pick, vec![json!(value)]).await?.as_str() {
        Some("ok") => {
            settle(running).await;
            Ok(())
        }
        Some(why) => Err(format!("Couldn't select in {element}: {why}")),
        None => Err(format!("Couldn't select in {element}.")),
    }
}

/// A key's DevTools description: key, code, Windows key code, and the text it types.
fn key_of(key: &str) -> Option<(String, String, i64, Option<String>)> {
    let named = |code: &str, vk: i64, text: Option<&str>| Some((key.to_string(), code.to_string(), vk, text.map(String::from)));
    match key {
        "Enter" => named("Enter", 13, Some("\r")),
        "Tab" => named("Tab", 9, None),
        "Escape" => named("Escape", 27, None),
        "Backspace" => named("Backspace", 8, None),
        "Delete" => named("Delete", 46, None),
        "ArrowUp" => named("ArrowUp", 38, None),
        "ArrowDown" => named("ArrowDown", 40, None),
        "ArrowLeft" => named("ArrowLeft", 37, None),
        "ArrowRight" => named("ArrowRight", 39, None),
        "Home" => named("Home", 36, None),
        "End" => named("End", 35, None),
        "PageUp" => named("PageUp", 33, None),
        "PageDown" => named("PageDown", 34, None),
        " " | "Space" => Some((" ".into(), "Space".into(), 32, Some(" ".into()))),
        _ => {
            let mut chars = key.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            let upper = c.to_ascii_uppercase();
            let code = if c.is_ascii_alphabetic() {
                format!("Key{upper}")
            } else if c.is_ascii_digit() {
                format!("Digit{c}")
            } else {
                String::new()
            };
            let vk = if c.is_ascii_alphanumeric() { upper as i64 } else { 0 };
            Some((c.to_string(), code, vk, Some(c.to_string())))
        }
    }
}

/// The keys `press` knows, for its error.
pub const KEYS: &str = "Enter, Tab, Escape, Backspace, Delete, ArrowUp, ArrowDown, ArrowLeft, ArrowRight, Home, End, PageUp, PageDown, Space, or one character";

/// Presses and releases a key in whatever has focus.
pub async fn press(running: &Running, key: &str) -> Result<(), String> {
    let Some((key, code, vk, text)) = key_of(key) else {
        return Err(format!("key: \"{}\" isn't a key press knows ({KEYS}).", marv_core::printable(key)));
    };
    let mut down = json!({"type": if text.is_some() { "keyDown" } else { "rawKeyDown" }, "key": key, "code": code, "windowsVirtualKeyCode": vk});
    if let Some(text) = &text {
        down["text"] = json!(text);
        down["unmodifiedText"] = json!(text);
    }
    running.cdp.call("Input.dispatchKeyEvent", down).await?;
    running
        .cdp
        .call("Input.dispatchKeyEvent", json!({"type": "keyUp", "key": key, "code": code, "windowsVirtualKeyCode": vk}))
        .await?;
    settle(running).await;
    Ok(())
}

/// Scrolls the element into view, or the page by `amount` pixels in `direction`.
pub async fn scroll(running: &Running, element: Option<&str>, direction: &str, amount: f64) -> Result<(), String> {
    if let Some(element) = element {
        box_of(running, element).await?;
    } else {
        let (dx, dy) = match direction {
            "up" => (0.0, -amount),
            "left" => (-amount, 0.0),
            "right" => (amount, 0.0),
            _ => (0.0, amount),
        };
        let (w, h) = VIEWPORT;
        running
            .cdp
            .call(
                "Input.dispatchMouseEvent",
                json!({"type": "mouseWheel", "x": f64::from(w) / 2.0, "y": f64::from(h) / 2.0, "deltaX": dx, "deltaY": dy}),
            )
            .await?;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
    Ok(())
}

/// A PNG of the viewport, the whole page (at most [`MAX_FULL_PAGE`] tall: `true` when it was cut), or one element.
pub async fn screenshot(running: &Running, element: Option<&str>, full_page: bool) -> Result<(Vec<u8>, bool), String> {
    let mut params = json!({"format": "png"});
    let mut cut = false;
    if let Some(element) = element {
        let (x, y, w, h) = box_of(running, element).await?;
        let scroll = eval_value(running, "JSON.stringify([scrollX, scrollY])").await?;
        let (sx, sy): (f64, f64) = scroll.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or((0.0, 0.0));
        params["clip"] = json!({"x": x + sx, "y": y + sy, "width": w.max(1.0), "height": h.max(1.0), "scale": 1});
        params["captureBeyondViewport"] = json!(true);
    } else if full_page {
        let metrics = running.cdp.call("Page.getLayoutMetrics", json!({})).await?;
        let size = &metrics["cssContentSize"];
        let width = size["width"].as_f64().unwrap_or(f64::from(VIEWPORT.0));
        let height = size["height"].as_f64().unwrap_or(f64::from(VIEWPORT.1));
        cut = height > MAX_FULL_PAGE;
        params["clip"] = json!({"x": 0, "y": 0, "width": width, "height": height.min(MAX_FULL_PAGE), "scale": 1});
        params["captureBeyondViewport"] = json!(true);
    }
    let shot = running.cdp.call("Page.captureScreenshot", params).await?;
    let data = shot["data"].as_str().ok_or("the browser sent no image")?;
    let png =
        base64::engine::general_purpose::STANDARD.decode(data).map_err(|e| format!("the browser's image isn't readable: {e}"))?;
    Ok((png, cut))
}

/// Runs JavaScript in the page and returns its value as JSON text (a promise is awaited), or what it threw.
pub async fn eval(running: &Running, js: &str) -> Result<String, String> {
    let result = running
        .cdp
        .call(
            "Runtime.evaluate",
            json!({"expression": js, "returnByValue": true, "awaitPromise": true, "userGesture": true, "timeout": 10_000}),
        )
        .await?;
    if let Some(details) = result.get("exceptionDetails") {
        let text = details["exception"]["description"].as_str().or(details["text"].as_str()).unwrap_or("it threw");
        return Err(format!("The script threw: {text}"));
    }
    let value = &result["result"];
    let text = match value.get("value") {
        Some(Value::String(s)) => s.clone(),
        Some(v) => serde_json::to_string_pretty(v).unwrap_or_default(),
        None => value["description"].as_str().unwrap_or("undefined").to_string(),
    };
    let mut shown: String = text.chars().take(MAX_EVAL_CHARS).collect();
    if text.chars().count() > MAX_EVAL_CHARS {
        shown.push_str(&format!("\n… cut at {MAX_EVAL_CHARS} characters"));
    }
    Ok(shown)
}

/// The console since the last call, at `level` or worse (`error`, `warning`, `info`, `log`/`all`).
pub fn console(running: &Running, level: &str) -> (Vec<ConsoleEntry>, usize) {
    let rank = |l: &str| match l {
        "error" => 0,
        "warning" => 1,
        "info" => 2,
        "log" => 3,
        _ => 4,
    };
    let limit = rank(level);
    let (entries, dropped) = running.cdp.events.lock().unwrap_or_else(|e| e.into_inner()).take_console();
    (entries.into_iter().filter(|e| rank(&e.level) <= limit).collect(), dropped)
}

/// How many console errors are waiting (not taken).
pub fn errors_waiting(running: &Running) -> usize {
    running.cdp.events.lock().unwrap_or_else(|e| e.into_inner()).console.iter().filter(|e| e.level == "error").count()
}

/// The requests since the last call (only failed ones: no response, or 400 and up).
pub fn network(running: &Running, failed_only: bool) -> (Vec<NetworkEntry>, usize) {
    let (entries, dropped) = running.cdp.events.lock().unwrap_or_else(|e| e.into_inner()).take_network();
    (entries.into_iter().filter(|e| !failed_only || e.is_failure()).collect(), dropped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_have_their_devtools_codes() {
        assert_eq!(key_of("Enter"), Some(("Enter".into(), "Enter".into(), 13, Some("\r".into()))));
        assert_eq!(key_of("a"), Some(("a".into(), "KeyA".into(), 65, Some("a".into()))));
        assert_eq!(key_of("7"), Some(("7".into(), "Digit7".into(), 55, Some("7".into()))));
        assert_eq!(key_of("Space").unwrap().0, " ");
        assert_eq!(key_of("Control+A"), None);
        assert_eq!(key_of(""), None);
    }
}
