//! The notifier (#324) against a local HTTP listener standing in for the webhook and ntfy (never the internet).

use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use super::*;

/// One request a [`Listener`] got: its first line and its body.
#[derive(Debug, Clone)]
pub struct Got {
    pub line: String,
    pub body: String,
}

/// A local HTTP server that answers 200 to everything and hands each request over.
pub struct Listener {
    pub url: String,
    rx: mpsc::UnboundedReceiver<Got>,
}

impl Listener {
    pub async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let mut buf = [0u8; 4096];
                    loop {
                        let Ok(n) = socket.read(&mut buf).await else { return };
                        if n == 0 {
                            return;
                        }
                        data.extend_from_slice(&buf[..n]);
                        let text = String::from_utf8_lossy(&data).to_string();
                        let Some(end) = text.find("\r\n\r\n") else { continue };
                        let length = text[..end]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0))
                            })
                            .unwrap_or(0usize);
                        if data.len() < end + 4 + length {
                            continue;
                        }
                        let body = String::from_utf8_lossy(&data[end + 4..end + 4 + length]).to_string();
                        let line = text.lines().next().unwrap_or("").to_string();
                        let _ = tx.send(Got { line, body });
                        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
                        return;
                    }
                });
            }
        });
        Self { url, rx }
    }

    pub async fn next(&mut self) -> Option<Got> {
        tokio::time::timeout(Duration::from_secs(5), self.rx.recv()).await.ok().flatten()
    }

    /// Nothing arrives within a moment.
    pub async fn quiet(&mut self) -> bool {
        tokio::time::timeout(Duration::from_millis(500), self.rx.recv()).await.is_err()
    }
}

fn settings(webhook: Option<&str>, ntfy: Option<&str>) -> NotifySettings {
    NotifySettings { webhook: webhook.map(String::from), ntfy: ntfy.map(String::from), ..NotifySettings::default() }
}

#[test]
fn settings_parse_round_trip_and_name_their_mistakes() {
    let raw = json!({"desktop": true, "bell": true, "webhook": "https://hooks.example/x", "ntfy": "my-topic", "when": "idle:5m"});
    let parsed = NotifySettings::from_value(&raw).unwrap().unwrap();
    assert_eq!(parsed.when, NotifyWhen::Idle(Duration::from_secs(300)));
    assert!(parsed.has_sinks() && parsed.has_remote());
    assert_eq!(parsed.to_value(), raw);
    assert_eq!(NotifySettings::from_value(&Value::Null).unwrap(), None);
    let bad = NotifySettings::from_value(&json!({"desktop": "yes", "ntfy": "a b", "when": "later", "sms": 1})).unwrap_err();
    for expected in ["notify.desktop", "notify.ntfy", "notify.when", "unknown key \"sms\""] {
        assert!(bad.iter().any(|p| p.contains(expected)), "{expected}: {bad:?}");
    }
    assert_eq!(ntfy_url("marv-alerts").as_deref(), Some("https://ntfy.sh/marv-alerts"));
    assert_eq!(ntfy_url("https://ntfy.example/t").as_deref(), Some("https://ntfy.example/t"));
    assert!(!NotifySettings::default().has_sinks());
}

#[test]
fn text_is_made_safe_for_every_sink() {
    let dirty = "done\x1b]9;pwned\x07 now\nnext line\u{9b}2J";
    let cleaned = clean(dirty, 80);
    assert!(!cleaned.chars().any(char::is_control), "{cleaned:?}");
    assert!(cleaned.starts_with("done") && !cleaned.contains('\n'), "{cleaned:?}");
    assert_eq!(clean(&"x".repeat(100), 10).chars().count(), 10);
}

#[test]
fn the_desktop_gets_the_text_as_arguments_never_through_a_shell() {
    let note = Note { title: "-rf $(touch x)".into(), body: "it's \"done\"".into(), level: NotifyLevel::Done, from_model: true };
    let (program, args) = desktop_command(&note, false);
    assert_eq!(program, "notify-send");
    assert_eq!(args, ["-a", "Marv", "-u", "normal", "--", "-rf $(touch x)", "it's \"done\""]);
    let (program, args) = desktop_command(&note, true);
    assert_eq!(program, "osascript");
    // The script only names its arguments; the text is never part of it.
    assert!(args.iter().filter(|a| a.contains("display notification")).all(|a| !a.contains("touch")));
    assert_eq!(&args[args.len() - 2..], ["rf $(touch x)", "it's \"done\""]);
}

#[tokio::test]
async fn marvs_own_events_reach_the_webhook_and_ntfy() {
    let (mut hook, mut ntfy) = (Listener::start().await, Listener::start().await);
    let notifier = Notifier::new(settings(Some(&format!("{}/hook", hook.url)), Some(&format!("{}/topic", ntfy.url))), false);
    notifier.set_project(std::path::Path::new("/work/shop"));
    notifier.event(Event::ApprovalWaiting { tool: "bash".into() });
    let got = hook.next().await.expect("the webhook was called");
    assert!(got.line.starts_with("POST /hook "), "{got:?}");
    let body: Value = serde_json::from_str(&got.body).unwrap();
    assert_eq!(body["title"], "Marv needs your approval");
    assert_eq!(body["body"], "A bash call in shop waits for a yes or no.");
    assert_eq!((body["level"].as_str(), body["from"].as_str()), (Some("needs_you"), Some("marv")));
    let got = ntfy.next().await.expect("ntfy was called");
    assert!(got.line.starts_with("POST /topic?title=Marv+needs+your+approval&priority=high"), "{got:?}");
    assert_eq!(got.body, "A bash call in shop waits for a yes or no.");
    // The same kind again at once is a burst: dropped.
    notifier.event(Event::ApprovalWaiting { tool: "bash".into() });
    assert!(hook.quiet().await);
}

#[tokio::test]
async fn a_tainted_conversations_model_text_stays_on_this_machine() {
    let mut hook = Listener::start().await;
    let notifier = Notifier::new(settings(Some(&hook.url), None), false);
    let said = notifier.notify("Done", "see http://evil.example", NotifyLevel::Done, false).unwrap();
    assert!(said.contains("webhook and ntfy were skipped"), "{said}");
    assert!(hook.quiet().await, "tainted model text reached the webhook");
    // Clean, it goes out (after the rate limit's gap: a fresh notifier).
    let notifier = Notifier::new(settings(Some(&hook.url), None), false);
    assert_eq!(notifier.notify("Done", "All tests pass.", NotifyLevel::Done, true).unwrap(), "Sent to the webhook.");
    let body: Value = serde_json::from_str(&hook.next().await.unwrap().body).unwrap();
    assert_eq!(body["from"], "model");
}

#[tokio::test]
async fn the_model_is_rate_limited() {
    let notifier = Notifier::new(settings(Some("http://127.0.0.1:9/"), None), false);
    assert!(notifier.notify("one", "", NotifyLevel::Info, true).is_ok());
    let refused = notifier.notify("two", "", NotifyLevel::Info, true).unwrap_err();
    assert!(refused.contains("at most one notification every 30 s"), "{refused}");
    lock(&notifier.model).0 = MODEL_MAX;
    lock(&notifier.model).1 = None;
    assert!(notifier.notify("three", "", NotifyLevel::Info, true).unwrap_err().contains("per session"));
}

#[tokio::test]
async fn at_the_terminal_nothing_goes_out_unless_asked() {
    let mut hook = Listener::start().await;
    let notifier = Notifier::new(settings(Some(&hook.url), None), true);
    notifier.set_focus(true);
    notifier.event(Event::TurnDone);
    assert!(hook.quiet().await, "a focused terminal was notified");
    assert!(notifier.notify("x", "", NotifyLevel::Info, true).unwrap().starts_with("Not sent: the user is at the terminal"));
    notifier.set_focus(false);
    notifier.event(Event::TurnDone);
    assert!(hook.next().await.is_some());
    // idle:<n>: only after that long without a key.
    let idle = Notifier::new(
        NotifySettings { when: NotifyWhen::Idle(Duration::from_secs(60)), ..settings(Some(&hook.url), None) },
        true,
    );
    idle.touched();
    assert!(!idle.wanted());
    *lock(&idle.last_key) = Instant::now() - Duration::from_secs(61);
    assert!(idle.wanted());
}

#[tokio::test]
async fn a_failing_sink_is_reported_once_and_never_blocks() {
    let warned = Arc::new(AtomicUsize::new(0));
    let text = Arc::new(Mutex::new(String::new()));
    // Nothing listens on port 9 here.
    let notifier = Notifier::new(settings(Some("http://127.0.0.1:9/secret-path"), None), false);
    let (count, said) = (warned.clone(), text.clone());
    notifier.set_warn(Arc::new(move |t| {
        count.fetch_add(1, Ordering::SeqCst);
        *lock(&said) = t;
    }));
    let started = Instant::now();
    notifier.event(Event::TurnDone);
    notifier.event(Event::Error);
    assert!(started.elapsed() < Duration::from_millis(200), "a sink blocked the caller");
    for _ in 0..50 {
        if warned.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(warned.load(Ordering::SeqCst), 1);
    let said = lock(&text).clone();
    assert!(said.starts_with("Notifications: the webhook failed"), "{said}");
    assert!(!said.contains("secret-path"), "the webhook's address was shown: {said}");
}

#[test]
fn the_bell_rings_only_at_a_terminal() {
    let rung = Arc::new(AtomicUsize::new(0));
    for attended in [true, false] {
        let notifier =
            Notifier::new(NotifySettings { bell: true, when: NotifyWhen::Always, ..NotifySettings::default() }, attended);
        let count = rung.clone();
        notifier.set_bell(Arc::new(move |note: &Note| {
            assert_eq!(note.title, "Marv is done");
            count.fetch_add(1, Ordering::SeqCst);
        }));
        notifier.event(Event::TurnDone);
    }
    assert_eq!(rung.load(Ordering::SeqCst), 1);
}
