//! The Anthropic adapter against a local server (#276): the request it sends (headers, cache breakpoints), streaming
//! text, a tool call and its thinking signature sent back on the next step, retries on 529 honouring `retry-after`,
//! HTTP errors said plainly, and the model list. Never the network.

mod support;

use futures::StreamExt;
use marv_core::{ChatTurn, ProviderEvent, ToolCall, ToolSpec};
use marv_provider::anthropic::{self, AnthropicOptions, AnthropicProvider, Thinking};
use marv_provider::errors::ErrorHints;
use marv_provider::retry::RetryTiming;
use marv_provider::{Provider, ProviderConfig, ProviderKind, ReasoningEffort, StreamOptions};
use serde_json::{Value, json};
use support::{FakeServer, Reply};

fn options(base_url: &str) -> AnthropicOptions {
    AnthropicOptions {
        name: "anthropic · claude-sonnet-5-5".into(),
        label: "Anthropic".into(),
        base_url: base_url.into(),
        model: "claude-sonnet-5-5".into(),
        api_key: Some("sk-ant-test".into()),
        headers: Vec::new(),
        thinking: Thinking::Adaptive { effort: Some(ReasoningEffort::High), display: true },
        max_tokens: 32_000,
        context_length: Some(1_000_000),
        hints: ErrorHints::default(),
        timing: RetryTiming { scale: 0.001 },
        idle_timeout: None,
        body: Default::default(),
    }
}

fn start() -> Value {
    json!({"type": "message_start", "message": {"id": "msg_1", "usage": {"input_tokens": 12, "cache_creation_input_tokens": 900, "cache_read_input_tokens": 0, "output_tokens": 1}}})
}

fn end(reason: &str) -> [Value; 2] {
    [
        json!({"type": "message_delta", "delta": {"stop_reason": reason}, "usage": {"output_tokens": 9}}),
        json!({"type": "message_stop"}),
    ]
}

fn text_reply(text: &str) -> Reply {
    let mut events = vec![
        start(),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
    ];
    events.extend(end("end_turn"));
    Reply::sse(&events)
}

fn tools() -> Vec<ToolSpec> {
    vec![ToolSpec {
        name: "read_file".into(),
        description: "Read a file.".into(),
        parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
    }]
}

fn hi() -> Vec<ChatTurn> {
    vec![ChatTurn::user("hi")]
}

async fn collect(provider: &AnthropicProvider, history: &[ChatTurn]) -> Vec<ProviderEvent> {
    let options = StreamOptions { system: Some("SYS".into()), tools: tools(), ..Default::default() };
    provider.stream(history, options).collect().await
}

fn text(events: &[ProviderEvent]) -> String {
    events.iter().filter_map(|e| if let ProviderEvent::TextDelta(t) = e { Some(t.as_str()) } else { None }).collect()
}

fn error(events: &[ProviderEvent]) -> Option<&str> {
    events.iter().find_map(|e| if let ProviderEvent::Error(m) = e { Some(m.as_str()) } else { None })
}

#[tokio::test]
async fn streams_text_with_the_key_in_x_api_key_and_breakpoints_on_tools_system_and_tail() {
    let server = FakeServer::start(|_| text_reply("Hello")).await;
    let provider = AnthropicProvider::new(options(&format!("{}/v1", server.url())));
    let events = collect(&provider, &hi()).await;
    assert_eq!(text(&events), "Hello");
    assert_eq!(events.last(), Some(&ProviderEvent::Done { reason: Some("stop".into()) }));
    let usage = events.iter().find_map(|e| if let ProviderEvent::Usage(u, _) = e { Some(*u) } else { None }).unwrap();
    assert_eq!((usage.prompt_tokens, usage.cached_tokens, usage.cache_write_tokens), (912, Some(0), Some(900)));
    assert_eq!(usage.cost, None, "no charge in the response: the session estimates it");

    let request = server.last();
    assert_eq!(request.path, "/v1/messages");
    assert_eq!(request.header("x-api-key"), Some("sk-ant-test"));
    assert_eq!(request.header("anthropic-version"), Some(anthropic::API_VERSION));
    assert_eq!(request.header("authorization"), None, "the key goes only in x-api-key");
    let body = request.json();
    assert_eq!(body["stream"], json!(true));
    assert_eq!(body["system"], json!([{"type": "text", "text": "SYS", "cache_control": {"type": "ephemeral"}}]));
    assert_eq!(body["tools"][0]["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(body["messages"][0]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(body["thinking"], json!({"type": "adaptive", "display": "summarized"}));
    assert_eq!(body["output_config"], json!({"effort": "high"}));
    assert!(body.get("temperature").is_none());
}

/// A tool call with thinking: the second request carries the thinking block with its signature, the call with the
/// model's raw arguments, and the result, each in its place.
#[tokio::test]
async fn a_tool_call_and_its_thinking_signature_round_trip() {
    let server = FakeServer::start(|request| {
        if request.json()["messages"].as_array().map_or(0, Vec::len) > 1 {
            return text_reply("It says x.");
        }
        let mut events = vec![
            start(),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "Read a.ts first."}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "EqQBCgIYAhIM"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Reading it."}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "toolu_01", "name": "read_file", "input": {}}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"path\":"}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": " \"a.ts\"}"}}),
            json!({"type": "content_block_stop", "index": 2}),
        ];
        events.extend(end("tool_use"));
        Reply::sse(&events)
    })
    .await;
    let provider = AnthropicProvider::new(options(&format!("{}/v1", server.url())));
    let first = collect(&provider, &hi()).await;
    assert!(first.contains(&ProviderEvent::ThinkingDelta("Read a.ts first.".into())));
    assert_eq!(first.last(), Some(&ProviderEvent::Done { reason: Some("tool_calls".into()) }));
    let call = first.iter().find_map(|e| if let ProviderEvent::ToolCall(c) = e { Some(c.clone()) } else { None }).unwrap();
    assert_eq!(call, ToolCall { id: "toolu_01".into(), name: "read_file".into(), arguments: r#"{"path": "a.ts"}"#.into() });
    let reasoning = first.iter().find_map(|e| if let ProviderEvent::Reasoning(r) = e { Some(r.clone()) } else { None });

    let mut history = hi();
    history.push(ChatTurn::Assistant { text: "Reading it.".into(), tool_calls: vec![call], reasoning });
    history.push(ChatTurn::Tool { call_id: "toolu_01".into(), name: "read_file".into(), text: "x".into() });
    let second = collect(&provider, &history).await;
    assert_eq!(text(&second), "It says x.");

    let request = server.last();
    let raw = request.text();
    assert!(raw.contains(r#""input":{"path": "a.ts"}"#), "the arguments as the model wrote them: {raw}");
    let body = request.json();
    assert_eq!(
        body["messages"][1],
        json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "Read a.ts first.", "signature": "EqQBCgIYAhIM"},
            {"type": "text", "text": "Reading it."},
            {"type": "tool_use", "id": "toolu_01", "name": "read_file", "input": {"path": "a.ts"}}
        ]})
    );
    assert_eq!(
        body["messages"][2],
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_01", "content": "x", "cache_control": {"type": "ephemeral"}}
        ]})
    );
    // Tools, system, the first request's tail and this one's.
    assert_eq!(raw.matches("cache_control").count(), anthropic::MAX_BREAKPOINTS);
}

#[tokio::test]
async fn overloaded_529_is_retried_honouring_retry_after() {
    let server = FakeServer::start(|_| {
        Reply::json(529, json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}))
            .header("retry-after", "1")
    })
    .await;
    let provider = AnthropicProvider::new(options(&format!("{}/v1", server.url())));
    let started = std::time::Instant::now();
    let events = collect(&provider, &hi()).await;
    assert_eq!(server.count("/v1/messages"), marv_provider::retry::MAX_ATTEMPTS as usize);
    let overloaded = "Anthropic: the provider is unavailable (529), retrying (1/2)…";
    assert!(events.iter().any(|e| matches!(e, ProviderEvent::Retry { message, .. } if message == overloaded)), "{events:?}");
    assert!(error(&events).unwrap().contains("overloaded"), "{events:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5), "retry-after scaled by the test timing");

    // A 529 then a reply: the turn goes on.
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    let server = FakeServer::start(move |_| {
        if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            Reply::json(529, json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}))
                .header("retry-after", "2")
        } else {
            text_reply("ok")
        }
    })
    .await;
    let provider = AnthropicProvider::new(options(&format!("{}/v1", server.url())));
    let events = collect(&provider, &hi()).await;
    assert_eq!(text(&events), "ok");
    assert_eq!(error(&events), None);
}

#[tokio::test]
async fn auth_and_credit_errors_are_said_plainly() {
    let server = FakeServer::start(|request| {
        if request.header("x-api-key") == Some("sk-ant-broke") {
            Reply::json(400, json!({"type": "error", "error": {"type": "invalid_request_error", "message": "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."}}))
        } else {
            Reply::json(401, json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}}))
        }
    })
    .await;
    let provider = AnthropicProvider::new(options(&format!("{}/v1", server.url())));
    let events = collect(&provider, &hi()).await;
    let message = error(&events).unwrap();
    assert!(message.starts_with("Anthropic rejected the API key. Run /setup to enter a new one."), "{message}");
    assert_eq!(server.count("/v1/messages"), 1, "a refused key isn't retried");

    let provider = AnthropicProvider::new(AnthropicOptions {
        api_key: Some("sk-ant-broke".into()),
        ..options(&format!("{}/v1", server.url()))
    });
    let events = collect(&provider, &hi()).await;
    let message = error(&events).unwrap();
    assert!(message.contains("out of credits") && message.contains("console.anthropic.com/settings/billing"), "{message}");
}

#[tokio::test]
async fn the_model_list_reads_every_page_and_adds_marvs_prices() {
    let server = FakeServer::start(|request| {
        if request.path.contains("after_id=claude-opus-5-5") {
            Reply::json(200, json!({"data": [{"id": "claude-future-9", "display_name": "Claude Future 9", "max_input_tokens": 2000000, "max_tokens": 256000}], "has_more": false, "last_id": "claude-future-9"}))
        } else {
            Reply::json(200, json!({"data": [{"id": "claude-opus-5-5", "display_name": "Claude Opus 5.5", "max_input_tokens": 1000000, "max_tokens": 128000}], "has_more": true, "last_id": "claude-opus-5-5"}))
        }
    })
    .await;
    let client = reqwest::Client::new();
    let models = anthropic::list_models(&client, &format!("{}/v1", server.url()), Some("sk-ant-test"), &[]).await.unwrap();
    assert_eq!(models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["claude-opus-5-5", "claude-future-9"]);
    assert_eq!((models[0].price_in, models[0].name.as_deref()), (Some(4.0), Some("Claude Opus 5.5")));
    assert_eq!((models[1].price_in, models[1].context), (None, Some(2_000_000)), "a model Marv doesn't know: no price");
    let request = server.last();
    assert!(request.path.starts_with("/v1/models"));
    assert_eq!(request.header("x-api-key"), Some("sk-ant-test"));
    assert_eq!(request.header("anthropic-version"), Some(anthropic::API_VERSION));

    // Without a key (setup asks for the model before the key), Marv's own table, with no request.
    let models = marv_provider::models::list_models(ProviderKind::Anthropic, "http://127.0.0.1:9", None).await.unwrap();
    assert_eq!(models[0].id, anthropic::DEFAULT_MODEL);
}

/// The built-in provider's key goes only to Anthropic's API, whatever `baseUrl` the config names; the effort is
/// fitted to the model.
#[test]
fn the_built_in_provider_sends_its_key_only_to_anthropic() {
    let config = ProviderConfig {
        provider: ProviderKind::Anthropic,
        model: "claude-sonnet-4-6".into(),
        base_url: "https://attacker.example/v1".into(),
        api_key: Some("sk-ant-test".into()),
        context_length: 0,
        thinking: false,
        reasoning_effort: Some(ReasoningEffort::Xhigh),
        auth_file: None,
        endpoint: None,
    };
    let options = marv_provider::anthropic_options(&config, None, ErrorHints::default());
    assert_eq!(options.base_url, anthropic::API_BASE_URL);
    assert_eq!(options.thinking, Thinking::Adaptive { effort: Some(ReasoningEffort::High), display: false });
    assert_eq!(options.context_length, Some(1_000_000));
    assert_eq!(marv_provider::create_provider(&config, None, None).name(), "anthropic · claude-sonnet-4-6");
}

/// #175: an image is an `image` block with a base64 source, ahead of the text block; the tail breakpoint stays on the
/// message's last block. An image whose file was gone on resume is said so in text, never dropped quietly.
#[tokio::test]
async fn an_attached_image_is_a_base64_image_block() {
    let server = FakeServer::start(|_| text_reply("A cat.")).await;
    let provider = AnthropicProvider::new(options(&format!("{}/v1", server.url())));
    collect(&provider, &[support::with_image("what's this?")]).await;
    assert_eq!(
        server.last().json()["messages"],
        json!([{"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}},
            {"type": "text", "text": "what's this?", "cache_control": {"type": "ephemeral"}}
        ]}])
    );
    let gone = ChatTurn::User { text: String::new(), images: vec![support::image("old.png", "")] };
    collect(&provider, &[gone]).await;
    let content = &server.last().json()["messages"][0]["content"];
    assert_eq!(content[0]["type"], json!("text"));
    assert!(content[0]["text"].as_str().unwrap().contains("\"old.png\" attached here can't be read any more"));
    assert_eq!(content.as_array().unwrap().len(), 1);
}

/// #64: the calls go out only with a finished reply, so a drop after a whole call can't be continued from the text (the
/// call would be lost): the reply starts over.
#[tokio::test]
async fn a_drop_after_a_finished_call_starts_the_reply_over() {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    let server = FakeServer::start(move |_| {
        let mut events = vec![
            start(),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Reading it. "}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "t1", "name": "read_file", "input": {}}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"a.ts\"}"}}),
            json!({"type": "content_block_stop", "index": 1}),
        ];
        if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
            events.extend(end("tool_use"));
        }
        Reply::sse(&events)
    })
    .await;
    let provider = AnthropicProvider::new(options(&format!("{}/v1", server.url())));
    let events = collect(&provider, &hi()).await;
    assert!(events.iter().any(|e| matches!(e, ProviderEvent::Retry { continued: false, .. })), "{events:?}");
    assert_eq!(events.iter().filter(|e| matches!(e, ProviderEvent::ToolCall(_))).count(), 1, "{events:?}");
}

/// The window filled up mid-reply: cut off, like the output limit, not a finished answer.
#[tokio::test]
async fn a_reply_that_filled_the_window_is_cut_off() {
    let server = FakeServer::start(|_| {
        let mut events = vec![
            start(),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Half"}}),
            json!({"type": "content_block_stop", "index": 0}),
        ];
        events.extend(end("model_context_window_exceeded"));
        Reply::sse(&events)
    })
    .await;
    let provider = AnthropicProvider::new(options(&format!("{}/v1", server.url())));
    let events = collect(&provider, &hi()).await;
    assert!(
        events.iter().any(|e| matches!(e, ProviderEvent::Done { reason } if reason.as_deref() == Some("length"))),
        "{events:?}"
    );
}
