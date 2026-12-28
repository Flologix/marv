//! `create_provider` and `ConfigFactory` against a local server. Ported from Marv's
//! `tests/provider-index.test.ts` and `tests/provider-factory.test.ts` (the SDK's
//! `providerFactory` moves to marv-session; its hint test is here through `create_provider`).

mod support;

use std::sync::{Arc, Mutex};

use futures::StreamExt;
use marv_core::{ChatTurn, ProviderEvent};
use marv_provider::errors::SDK_HINTS;
use marv_provider::factory::{ConfigFactory, ProviderFactory};
use marv_provider::models::ModelInfo;
use marv_provider::{ErrorHints, ProviderConfig, ProviderKind, ReasoningSupport, StreamOptions, create_provider};
use serde_json::{Value, json};
use support::{FakeServer, Reply};

fn openrouter(base_url: &str, thinking: bool) -> ProviderConfig {
    ProviderConfig {
        provider: ProviderKind::OpenRouter,
        model: "acme/m".into(),
        base_url: base_url.into(),
        api_key: Some("k".into()),
        context_length: 32768,
        thinking,
        reasoning_effort: None,
        auth_file: None,
        endpoint: None,
    }
}

fn hi() -> Vec<ChatTurn> {
    vec![ChatTurn::user("hi")]
}

async fn body_sent(thinking: bool, reasoning: Option<ReasoningSupport>) -> Value {
    let server =
        FakeServer::start(|_| Reply::sse(&[json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}), json!("[DONE]")])).await;
    let info = reasoning.map(|r| ModelInfo { id: "acme/m".into(), reasoning: Some(r), ..Default::default() });
    let provider = create_provider(&openrouter(&format!("{}/v1", server.url()), thinking), info.as_ref(), None);
    provider.stream(&hi(), StreamOptions::default()).collect::<Vec<_>>().await;
    server.last().json()
}

// OpenRouter's reasoning switch: "off" must only be sent where the model's reasoning is optional
// (for a model that always reasons, OpenRouter rejects the request).

#[tokio::test]
async fn think_on_turns_reasoning_on_for_models_that_can_reason() {
    assert_eq!(body_sent(true, Some(ReasoningSupport::Optional)).await["reasoning"], json!({"enabled": true}));
    assert_eq!(body_sent(true, Some(ReasoningSupport::Mandatory)).await["reasoning"], json!({"enabled": true}));
}

#[tokio::test]
async fn think_off_turns_it_off_only_where_its_optional() {
    assert_eq!(body_sent(false, Some(ReasoningSupport::Optional)).await["reasoning"], json!({"enabled": false}));
    assert_eq!(body_sent(false, Some(ReasoningSupport::Mandatory)).await.get("reasoning"), None);
}

/// #143: `reasoningEffort` reaches the body of a model that always reasons, as OpenRouter's `effort`.
#[tokio::test]
async fn an_effort_reaches_a_model_that_always_reasons() {
    let server =
        FakeServer::start(|_| Reply::sse(&[json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}), json!("[DONE]")])).await;
    let info = ModelInfo { id: "acme/m".into(), reasoning: Some(ReasoningSupport::Mandatory), ..Default::default() };
    let config = ProviderConfig {
        reasoning_effort: Some(marv_provider::ReasoningEffort::Medium),
        ..openrouter(&format!("{}/v1", server.url()), false)
    };
    create_provider(&config, Some(&info), None).stream(&hi(), StreamOptions::default()).collect::<Vec<_>>().await;
    assert_eq!(server.last().json()["reasoning"], json!({"effort": "medium"}));
}

#[tokio::test]
async fn for_a_model_marv_knows_nothing_about_yet_nothing_is_sent_either_way() {
    assert_eq!(body_sent(true, None).await.get("reasoning"), None);
    assert_eq!(body_sent(false, None).await.get("reasoning"), None);
}

#[tokio::test]
async fn openrouter_caps_the_reply_at_the_models_output_limit_or_a_default() {
    // #96: so the provider ends a runaway reply.
    let server = FakeServer::start(|_| Reply::sse(&[json!("[DONE]")])).await;
    let config = openrouter(&format!("{}/v1", server.url()), false);
    let sent = |info: Option<ModelInfo>| {
        let provider = create_provider(&config, info.as_ref(), None);
        async move {
            provider.stream(&hi(), StreamOptions::default()).collect::<Vec<_>>().await;
        }
    };
    sent(None).await;
    assert_eq!(server.last().json()["max_tokens"], json!(32_000), "unknown model: the default");
    sent(Some(ModelInfo { max_output: Some(8192), ..Default::default() })).await;
    assert_eq!(server.last().json()["max_tokens"], json!(8192), "the model's own limit");
    sent(Some(ModelInfo { max_output: Some(128_000), ..Default::default() })).await;
    assert_eq!(server.last().json()["max_tokens"], json!(32_000), "never more than the default");
}

#[tokio::test]
async fn openrouter_is_named_after_its_model_and_sends_the_attribution_header_and_key() {
    let server = FakeServer::start(|_| Reply::sse(&[json!("[DONE]")])).await;
    let provider = create_provider(&openrouter(&format!("{}/v1", server.url()), false), None, None);
    assert_eq!(provider.name(), "openrouter · acme/m");
    provider.stream(&hi(), StreamOptions::default()).collect::<Vec<_>>().await;
    let request = server.last();
    assert_eq!(request.header("x-title"), Some("Marv"));
    assert_eq!(request.header("authorization"), Some("Bearer k"));
}

#[test]
fn ollama_has_its_context_window() {
    let config = ProviderConfig {
        provider: ProviderKind::Ollama,
        model: "qwen3.5:9b".into(),
        base_url: "http://gpu-box:11434".into(),
        api_key: None,
        context_length: 65536,
        thinking: false,
        reasoning_effort: None,
        auth_file: None,
        endpoint: None,
    };
    let provider = create_provider(&config, None, None);
    assert_eq!(provider.name(), "ollama · qwen3.5:9b");
    assert_eq!(provider.context_length(), Some(65536));
}

/// `/think` (on by default) reaches a local model that can think: the session knows nothing about an Ollama model, so the
/// adapter asks `/api/show`. A model without the capability refuses `think`, so it, and one nothing is known of, get false.
#[tokio::test]
async fn ollama_thinks_when_the_model_can() {
    for (show, thinking, think, cap) in [
        (json!({"capabilities": ["tools", "thinking"], "model_info": {"q.context_length": 262144}}), true, true, 16384),
        (json!({"capabilities": ["tools", "thinking"]}), false, false, 8192),
        (json!({"capabilities": ["tools"]}), true, false, 8192),
        (json!({}), true, false, 8192),
    ] {
        let said = show.clone();
        let server = FakeServer::start(move |r| match r.path.as_str() {
            "/api/show" => Reply::json(200, said.clone()),
            _ => Reply::ndjson(&[json!({"message": {"content": "hi"}, "done": true, "done_reason": "stop"})]),
        })
        .await;
        let config = ProviderConfig { provider: ProviderKind::Ollama, ..openrouter(&server.url(), thinking) };
        create_provider(&config, None, None).stream(&hi(), StreamOptions::default()).collect::<Vec<_>>().await;
        let body = server.last().json();
        assert_eq!((&body["think"], &body["options"]["num_predict"]), (&json!(think), &json!(cap)), "{show}");
    }
}

#[tokio::test]
async fn config_factory_uses_the_maker_and_model_list_it_was_given() {
    let config = ProviderConfig { model: "a/b".into(), ..openrouter("http://unused", true) };
    let made = Arc::new(Mutex::new(Vec::new()));
    let seen = made.clone();
    let factory = ConfigFactory {
        config: config.clone(),
        make: Arc::new(move |c: &ProviderConfig, info| {
            seen.lock().unwrap().push((c.model.clone(), c.thinking, info.and_then(|i: &ModelInfo| i.reasoning)));
            create_provider(c, info, None)
        }),
        load: Arc::new(|_, _| {
            Box::pin(async {
                Ok(vec![
                    ModelInfo { id: "a/b".into(), context: Some(1000), ..Default::default() },
                    ModelInfo { id: "c/d".into(), ..Default::default() },
                ])
            })
        }),
    };
    assert_eq!((factory.id(), factory.model(), factory.local()), ("openrouter", "a/b", false));
    factory.make(None, None);
    factory.make(Some("c/d"), None);
    factory.make(None, Some(&ModelInfo { reasoning: Some(ReasoningSupport::Optional), ..Default::default() }));
    assert_eq!(
        *made.lock().unwrap(),
        [("a/b".into(), true, None), ("c/d".into(), true, None), ("a/b".into(), true, Some(ReasoningSupport::Optional))]
    );
    assert_eq!(factory.lookup().unwrap().await, Some(ModelInfo { id: "a/b".into(), context: Some(1000), ..Default::default() }));

    // Ollama is local, and its list knows nothing worth looking up.
    let ollama = ConfigFactory { config: ProviderConfig { provider: ProviderKind::Ollama, ..config }, ..factory };
    assert!(ollama.local());
    assert!(ollama.lookup().is_none());
}

#[tokio::test]
async fn a_model_list_that_fails_to_load_says_nothing_about_the_model() {
    let factory = ConfigFactory {
        config: openrouter("http://unused", false),
        make: Arc::new(|c: &ProviderConfig, info| create_provider(c, info, None)),
        load: Arc::new(|_, _| Box::pin(async { Err("offline".to_string()) })),
    };
    assert_eq!(factory.lookup().unwrap().await, None);
}

// Error hints name what to change: the TUI's commands, the SDK's options.

async fn error_of(status: u16, config: ProviderConfig, hints: Option<ErrorHints>) -> String {
    let server = FakeServer::start(move |_| Reply::json(status, json!({"error": {"message": "nope"}}))).await;
    let base_url = match config.provider {
        ProviderKind::OpenRouter | ProviderKind::Zai | ProviderKind::Kimi | ProviderKind::DeepSeek | ProviderKind::Qwen => {
            format!("{}/v1", server.url())
        }
        ProviderKind::Ollama => server.url(),
        ProviderKind::ChatGpt => unreachable!("signs in"),
        ProviderKind::Anthropic => unreachable!("always Anthropic's own API"),
        ProviderKind::Custom | ProviderKind::LlamaCpp => unreachable!("its base URL is the endpoint's"),
    };
    let provider = create_provider(&ProviderConfig { base_url, ..config }, None, hints);
    let events: Vec<_> = provider.stream(&hi(), StreamOptions::default()).collect().await;
    events.into_iter().find_map(|e| if let ProviderEvent::Error(m) = e { Some(m) } else { None }).expect("an error")
}

#[tokio::test]
async fn a_rejected_key() {
    let config = || ProviderConfig { model: "x/y".into(), ..openrouter("", false) };
    assert!(error_of(401, config(), None).await.starts_with("OpenRouter rejected the API key. Run /setup to enter a new one."));
    let message = error_of(401, config(), Some(SDK_HINTS)).await;
    assert!(
        message.starts_with("OpenRouter rejected the API key. Pass another provider.apiKey to createSession() or configure().")
    );
    assert!(!message.contains("/setup"));
}

#[tokio::test]
async fn an_unknown_model_on_openrouter_and_on_ollama() {
    let config = || ProviderConfig { model: "x/y".into(), ..openrouter("", false) };
    assert!(
        error_of(404, config(), None).await.starts_with("Model \"x/y\" wasn't found on OpenRouter. Pick another with /model.")
    );
    assert!(
        error_of(404, config(), Some(SDK_HINTS)).await.starts_with(
            "Model \"x/y\" wasn't found on OpenRouter. Pass another provider.model to createSession() or configure()."
        )
    );
    let ollama =
        ProviderConfig { provider: ProviderKind::Ollama, model: "nope:1b".into(), api_key: None, ..openrouter("", false) };
    assert!(
        error_of(404, ollama, Some(SDK_HINTS)).await.starts_with(
            "Model \"nope:1b\" wasn't found on Ollama. Pass another provider.model to createSession() or configure()."
        )
    );
}

/// #159: the GLM Coding Plan goes to its endpoint with the plan's key, asks for streamed tool calls, sends no
/// reasoning switch (its models always reason), and caps the reply from Marv's own table.
#[tokio::test]
async fn the_zai_plan_sends_its_key_and_no_reasoning_switch() {
    let server =
        FakeServer::start(|_| Reply::sse(&[json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}), json!("[DONE]")])).await;
    let config = ProviderConfig {
        provider: ProviderKind::Zai,
        model: "glm-5.3".into(),
        base_url: format!("{}/api/coding/paas/v4", server.url()),
        api_key: Some("zai-key".into()),
        context_length: 32768,
        thinking: true,
        reasoning_effort: Some(marv_provider::ReasoningEffort::Medium),
        auth_file: None,
        endpoint: None,
    };
    let provider = create_provider(&config, None, None);
    assert_eq!(provider.name(), "zai · glm-5.3");
    provider.stream(&hi(), StreamOptions::default()).collect::<Vec<_>>().await;
    let request = server.last();
    assert_eq!(request.path, "/api/coding/paas/v4/chat/completions");
    assert_eq!(request.header("authorization"), Some("Bearer zai-key"));
    assert_eq!(request.header("x-title"), None, "OpenRouter's attribution header stays OpenRouter's");
    let body = request.json();
    assert_eq!(body["tool_stream"], json!(true));
    assert_eq!(body.get("reasoning"), None);
    assert_eq!(body.get("thinking"), None);
    assert_eq!(body["max_tokens"], json!(32_000));
    // The factory's lookup reads the table: no request.
    let factory = ConfigFactory {
        config,
        make: Arc::new(|c: &ProviderConfig, info| create_provider(c, info, None)),
        load: Arc::new(|_, _| Box::pin(async { Err("never asked".to_string()) })),
    };
    assert_eq!(factory.lookup().unwrap().await.map(|m| m.context), Some(Some(1_000_000)));
}

/// Kimi Code, DeepSeek and Qwen's Coding Plan each go to their endpoint with their own key, name Marv in the
/// User-Agent (Kimi asks tools to), send nothing about reasoning, and read Marv's own table for the model.
#[tokio::test]
async fn kimi_deepseek_and_qwen_send_their_key_and_name_marv() {
    for (kind, model, context) in [
        (ProviderKind::Kimi, "kimi-for-coding", 262_144),
        (ProviderKind::DeepSeek, "deepseek-flash", 1_000_000),
        (ProviderKind::Qwen, "qwen3.7-plus", 1_000_000),
    ] {
        let server =
            FakeServer::start(|_| Reply::sse(&[json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}), json!("[DONE]")]))
                .await;
        let config = ProviderConfig {
            provider: kind,
            model: model.into(),
            base_url: format!("{}/v1", server.url()),
            api_key: Some("plan-key".into()),
            context_length: 32768,
            thinking: true,
            reasoning_effort: Some(marv_provider::ReasoningEffort::Medium),
            auth_file: None,
            endpoint: None,
        };
        let provider = create_provider(&config, None, None);
        assert_eq!(provider.name(), format!("{} · {model}", kind.id()));
        provider.stream(&hi(), StreamOptions::default()).collect::<Vec<_>>().await;
        let request = server.last();
        assert_eq!(request.path, "/v1/chat/completions");
        assert_eq!(request.header("authorization"), Some("Bearer plan-key"));
        assert!(request.header("user-agent").is_some_and(|ua| ua.starts_with("Marv/")), "{kind:?}");
        assert_eq!(request.header("x-title"), None);
        let body = request.json();
        assert_eq!((body.get("reasoning"), body.get("thinking")), (None, None), "{kind:?}");
        let factory = ConfigFactory {
            config,
            make: Arc::new(|c: &ProviderConfig, info| create_provider(c, info, None)),
            load: Arc::new(|_, _| Box::pin(async { Err("never asked".to_string()) })),
        };
        assert_eq!(factory.lookup().unwrap().await.map(|m| m.context), Some(Some(context)), "{kind:?}");
    }
}

/// DeepSeek and Kimi refuse an assistant turn without `reasoning_content` in a tool loop, so a turn that has none (from
/// another model, a resumed session, compaction's acknowledgement) goes with a placeholder. Nobody else gets the field.
#[tokio::test]
async fn only_deepseek_and_kimi_get_a_placeholder_for_missing_reasoning() {
    use marv_provider::openai_compat::REASONING_NOT_KEPT;
    let call = marv_core::ToolCall { id: "c1".into(), name: "ls".into(), arguments: "{}".into() };
    let details = marv_core::Reasoning(json!([{"type": "thinking", "thinking": "Claude's", "signature": "s"}]));
    let history = vec![
        ChatTurn::user("hi"),
        ChatTurn::Assistant { text: "".into(), tool_calls: vec![call], reasoning: Some(details) },
        ChatTurn::Tool { call_id: "c1".into(), name: "ls".into(), text: "a".into() },
        ChatTurn::Assistant { text: "done".into(), tool_calls: vec![], reasoning: None },
        ChatTurn::user("again"),
    ];
    for (kind, needed) in [
        (ProviderKind::DeepSeek, true),
        (ProviderKind::Kimi, true),
        (ProviderKind::Qwen, false),
        (ProviderKind::Zai, false),
        (ProviderKind::OpenRouter, false),
    ] {
        let server = FakeServer::start(|_| Reply::sse(&[json!("[DONE]")])).await;
        let config = ProviderConfig { provider: kind, ..openrouter(&format!("{}/v1", server.url()), false) };
        create_provider(&config, None, None).stream(&history, StreamOptions::default()).collect::<Vec<_>>().await;
        let body = server.last().json();
        for i in [1, 3] {
            let sent = body["messages"][i].get("reasoning_content").and_then(Value::as_str);
            assert_eq!(sent, needed.then_some(REASONING_NOT_KEPT), "{kind:?} message {i}");
        }
        assert!(!server.last().text().contains("Claude's"), "{kind:?}");
    }
    assert!(!REASONING_NOT_KEPT.trim().is_empty(), "Kimi reads an empty string as missing");
}

// #275: a custom provider from the config. Requests go to its URL with its key, headers and extra body.

fn endpoint(base_url: String, wire: marv_provider::endpoint::Wire) -> ProviderConfig {
    let mut extra_body = serde_json::Map::new();
    extra_body.insert("service_tier".into(), json!("priority"));
    ProviderConfig {
        provider: ProviderKind::Custom,
        model: "acme-large".into(),
        // A built-in provider's leftovers are never used: the endpoint carries its own.
        base_url: "https://openrouter.ai/api/v1".into(),
        api_key: Some("sk-or-not-this".into()),
        endpoint: Some(Arc::new(marv_provider::endpoint::Endpoint {
            name: "acme-gateway".into(),
            wire,
            base_url,
            api_key: Some("acme-key".into()),
            problem: None,
            headers: vec![("X-Team".into(), "platform".into())],
            extra_body,
            models: Vec::new(),
            context_length: None,
            ready: None,
        })),
        ..openrouter("", false)
    }
}

#[tokio::test]
async fn a_custom_chat_endpoint_gets_its_key_headers_and_extra_body() {
    let server = FakeServer::start(|_| {
        Reply::sse(&[json!({"choices": [{"delta": {"content": "hi"}, "finish_reason": "stop"}]}), json!("[DONE]")])
    })
    .await;
    let config = endpoint(format!("{}/v1", server.url()), marv_provider::endpoint::Wire::OpenAiChat);
    let provider = create_provider(&config, None, None);
    assert_eq!(provider.name(), "acme-gateway · acme-large");
    let events: Vec<_> = provider.stream(&hi(), StreamOptions::default()).collect().await;
    assert!(!events.iter().any(|e| matches!(e, ProviderEvent::Error(_))), "{events:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.path, "/v1/chat/completions");
    assert_eq!(request.header("authorization"), Some("Bearer acme-key"));
    assert_eq!(request.header("x-team"), Some("platform"));
    let body = request.json();
    assert_eq!((body["model"].clone(), body["service_tier"].clone()), (json!("acme-large"), json!("priority")));
}

#[tokio::test]
async fn a_custom_responses_endpoint_gets_its_key_headers_and_extra_body() {
    let server = FakeServer::start(|_| {
        Reply::sse(&[json!({"type": "response.completed", "response": {"usage": {"input_tokens": 1, "output_tokens": 1}}})])
    })
    .await;
    let config = endpoint(format!("{}/v1", server.url()), marv_provider::endpoint::Wire::OpenAiResponses);
    let provider = create_provider(&config, None, None);
    provider.stream(&hi(), StreamOptions::default()).collect::<Vec<_>>().await;
    let request = server.last();
    assert_eq!(request.path, "/v1/responses");
    assert_eq!(request.header("authorization"), Some("Bearer acme-key"));
    assert_eq!(request.header("x-team"), Some("platform"));
    let body = request.json();
    assert_eq!((body["model"].clone(), body["service_tier"].clone()), (json!("acme-large"), json!("priority")));
}

#[tokio::test]
async fn a_custom_endpoints_models_come_from_the_config_or_its_list() {
    let server = FakeServer::start(|_| Reply::json(200, json!({"data": [{"id": "acme-large", "context_length": 128000}]}))).await;
    let config = endpoint(format!("{}/v1", server.url()), marv_provider::endpoint::Wire::OpenAiChat);
    let mut endpoint = (*config.endpoint.unwrap()).clone();
    let client = reqwest::Client::new();
    let listed = marv_provider::endpoint::list_models(&client, &endpoint).await.unwrap();
    assert_eq!((listed[0].id.as_str(), listed[0].context), ("acme-large", Some(128000)));
    let request = server.last();
    assert_eq!((request.path.as_str(), request.header("authorization")), ("/v1/models", Some("Bearer acme-key")));
    assert_eq!(request.header("x-team"), Some("platform"));
    // A list in the config: no request.
    endpoint.models = vec!["a".into(), "b".into()];
    let ids: Vec<_> = marv_provider::endpoint::list_models(&client, &endpoint).await.unwrap().into_iter().map(|m| m.id).collect();
    assert_eq!(ids, ["a", "b"]);
    assert_eq!(server.requests().len(), 1);
}

/// A custom endpoint's window is read from its own list, so the session compacts before it fills. Every server names it
/// its own way; a list that fails, or doesn't have the model, leaves it unknown.
#[tokio::test]
async fn a_custom_endpoints_window_comes_from_its_list() {
    use marv_provider::endpoint::Wire;
    let factory = |config| ConfigFactory {
        config,
        make: Arc::new(|c: &ProviderConfig, info| create_provider(c, info, None)),
        load: Arc::new(|_, _| Box::pin(async { Err("never asked".to_string()) })),
    };
    for (entry, window) in [
        (json!({"max_model_len": 32768}), Some(32768)),
        (json!({"context_length": 128000, "max_model_len": 32768}), Some(32768)),
        (json!({"meta": {"n_ctx": 8192, "n_ctx_train": 262144}}), Some(8192)),
        (json!({"meta": {"n_ctx_train": 262144}}), None),
        (json!({"max_context_length": 262144, "loaded_context_length": 16384}), Some(16384)),
        (json!({"context_length": "n/a"}), None),
        (json!({"context_length": 0}), None),
    ] {
        let mut listed = entry.clone();
        listed["id"] = json!("acme-large");
        let server =
            FakeServer::start(move |_| Reply::json(200, json!({"data": [{"id": "other", "context_length": 5}, listed.clone()]})))
                .await;
        // A `models` list in the config names what /model shows; the window is still the server's to say.
        let mut config = endpoint(format!("{}/v1", server.url()), Wire::OpenAiChat);
        Arc::make_mut(config.endpoint.as_mut().unwrap()).models = vec!["acme-large".into()];
        let found = factory(config).lookup().expect("asked").await;
        assert_eq!(found.and_then(|m| m.context), window, "{entry}");
        let request = server.last();
        assert_eq!((request.path.as_str(), request.header("authorization")), ("/v1/models", Some("Bearer acme-key")));
    }

    let server = FakeServer::start(|_| Reply::text(404, "no list here")).await;
    let config = endpoint(format!("{}/v1", server.url()), Wire::OpenAiChat);
    assert_eq!(factory(config.clone()).lookup().unwrap().await, None);
    // The config's own `contextLength` wins, and nothing is asked. A key that can't be read asks nothing either.
    let asked = server.requests().len();
    let mut set = config.clone();
    Arc::make_mut(set.endpoint.as_mut().unwrap()).context_length = Some(65536);
    assert_eq!(factory(set).lookup().unwrap().await.unwrap().context, Some(65536));
    let mut broken = config;
    Arc::make_mut(broken.endpoint.as_mut().unwrap()).problem = Some("no key".into());
    assert!(factory(broken).lookup().is_none());
    assert_eq!(server.requests().len(), asked);
}

/// A gateway that speaks the Messages API lists Claude models; what Anthropic charges isn't what the gateway does.
#[tokio::test]
async fn a_custom_anthropic_endpoints_window_comes_without_anthropics_prices() {
    let server =
        FakeServer::start(|_| Reply::json(200, json!({"data": [{"id": "claude-opus-5-6", "max_input_tokens": 200000}]}))).await;
    let mut config = endpoint(format!("{}/v1", server.url()), marv_provider::endpoint::Wire::Anthropic);
    config.model = "claude-opus-5-6".into();
    let factory = ConfigFactory {
        config,
        make: Arc::new(|c: &ProviderConfig, info| create_provider(c, info, None)),
        load: Arc::new(|_, _| Box::pin(async { Err("never asked".to_string()) })),
    };
    let info = factory.lookup().unwrap().await.unwrap();
    assert_eq!((info.context, info.max_output, info.price_in), (Some(200_000), Some(128_000), None));
}

#[tokio::test]
async fn a_custom_key_that_cant_be_read_sends_nothing() {
    let server = FakeServer::start(|_| Reply::json(200, json!({}))).await;
    let mut config = endpoint(format!("{}/v1", server.url()), marv_provider::endpoint::Wire::OpenAiChat);
    let mut e = (*config.endpoint.take().unwrap()).clone();
    (e.api_key, e.problem) = (None, Some("acme-gateway: its key is read from $ACME_LLM_KEY, which isn't set.".into()));
    config.endpoint = Some(Arc::new(e));
    let events: Vec<_> = create_provider(&config, None, None).stream(&hi(), StreamOptions::default()).collect().await;
    assert!(matches!(&events[..], [ProviderEvent::Error(m)] if m.contains("$ACME_LLM_KEY")), "{events:?}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn a_custom_provider_missing_from_the_config_says_so() {
    let config = ProviderConfig { endpoint: None, ..endpoint(String::new(), marv_provider::endpoint::Wire::OpenAiChat) };
    let events: Vec<_> = create_provider(&config, None, None).stream(&hi(), StreamOptions::default()).collect().await;
    assert!(matches!(&events[..], [ProviderEvent::Error(m)] if m.contains("\"providers\"")), "{events:?}");
}

// #278: a local server's endpoint: each request waits until the server answers, and a server that never will is the
// request's error, with nothing sent.

struct Gate(Result<(), String>);
impl marv_provider::endpoint::Readiness for Gate {
    fn wait(&self, _cancel: tokio_util::sync::CancellationToken) -> futures::future::BoxFuture<'static, Result<(), String>> {
        let result = self.0.clone();
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            result
        })
    }
}

fn local(base_url: String, ready: Result<(), String>) -> ProviderConfig {
    let mut config = endpoint(base_url, marv_provider::endpoint::Wire::OpenAiChat);
    let mut e = (*config.endpoint.take().unwrap()).clone();
    e.ready = Some(marv_provider::endpoint::Ready(Arc::new(Gate(ready))));
    e.context_length = Some(32768);
    config.provider = ProviderKind::LlamaCpp;
    config.endpoint = Some(Arc::new(e));
    config
}

#[tokio::test]
async fn a_local_servers_request_waits_until_it_is_ready() {
    let server = FakeServer::start(|_| {
        Reply::sse(&[json!({"choices": [{"delta": {"content": "hi"}, "finish_reason": "stop"}]}), json!("[DONE]")])
    })
    .await;
    let config = local(format!("{}/v1", server.url()), Ok(()));
    let factory = ConfigFactory {
        config: config.clone(),
        make: Arc::new(|config, info| create_provider(config, info, None)),
        load: Arc::new(|_, _| Box::pin(async { Err("never asked".to_string()) })),
    };
    let info = factory.lookup().unwrap().await.unwrap();
    assert_eq!(info.context, Some(32768), "the -c Marv started it with");
    let provider = create_provider(&config, Some(&info), None);
    let events: Vec<_> = provider.stream(&hi(), StreamOptions::default()).collect().await;
    assert!(events.iter().any(|e| matches!(e, ProviderEvent::TextDelta(t) if t == "hi")), "{events:?}");
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn a_local_server_that_never_gets_ready_sends_nothing() {
    let server = FakeServer::start(|_| Reply::json(200, json!({}))).await;
    let why = "llama-server exited while loading the model: out of memory".to_string();
    let provider = create_provider(&local(format!("{}/v1", server.url()), Err(why.clone())), None, None);
    let events: Vec<_> = provider.stream(&hi(), StreamOptions::default()).collect().await;
    assert_eq!(events, [ProviderEvent::Error(why)]);
    assert!(server.requests().is_empty());
}

/// The model list and every provider share one connection pool: on OpenRouter the list and the chat are on one host, and
/// opening a connection costs a few round trips. The server keeps connections open and counts them; the body's end comes
/// a moment after `[DONE]`, as over a network.
#[tokio::test]
async fn the_list_and_every_provider_reuse_one_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let opened = Arc::new(Mutex::new(0));
    let count = opened.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            *count.lock().unwrap() += 1;
            tokio::spawn(async move {
                let mut seen = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(n @ 1..) = socket.read(&mut chunk).await {
                    seen.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&seen).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
                    let length = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length: ")?.parse().ok());
                    if body.len() < length.unwrap_or(0) {
                        continue;
                    }
                    seen.clear();
                    if head.starts_with("GET") {
                        let list = r#"{"data":[{"id":"acme/m","supported_parameters":["tools"],"context_length":1000}]}"#;
                        let reply = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{list}", list.len());
                        socket.write_all(reply.as_bytes()).await.unwrap();
                        continue;
                    }
                    let events =
                        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
                    socket.write_all(format!("{head}{:x}\r\n{events}\r\n", events.len()).as_bytes()).await.unwrap();
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    socket.write_all(b"0\r\n\r\n").await.unwrap();
                }
            });
        }
    });
    let config = openrouter(&base, false);
    let list = marv_provider::models::list_models(ProviderKind::OpenRouter, &base, None).await.unwrap();
    for model in ["acme/m", "acme/m", "acme/other"] {
        let provider = create_provider(&ProviderConfig { model: model.into(), ..config.clone() }, list.first(), None);
        for _ in 0..2 {
            let events: Vec<_> = provider.stream(&hi(), StreamOptions::default()).collect().await;
            assert!(events.contains(&ProviderEvent::TextDelta("hi".into())), "{events:?}");
            // The body's end is read in the background, as while a step's tools run.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
    assert_eq!(*opened.lock().unwrap(), 1);
}

/// A pooled connection the server gives up just as it's used again (closed between two steps, without an answer): the
/// request goes out once more on a new one, and nothing of the reply is lost.
#[tokio::test]
async fn a_reused_connection_that_turns_out_dead_costs_a_retry_not_the_reply() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let opened = Arc::new(Mutex::new(0));
    let count = opened.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            *count.lock().unwrap() += 1;
            tokio::spawn(async move {
                let mut chunk = [0u8; 65536];
                // The request is small: one read has it.
                let _ = socket.read(&mut chunk).await;
                let events =
                    "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", events.len());
                socket.write_all(format!("{head}{events}").as_bytes()).await.unwrap();
                let _ = socket.read(&mut chunk).await;
            });
        }
    });
    let provider = create_provider(&openrouter(&base, false), None, None);
    for step in 1..=2 {
        let events: Vec<_> = provider.stream(&hi(), StreamOptions::default()).collect().await;
        let said: Vec<_> = events.iter().filter(|e| matches!(e, ProviderEvent::TextDelta(_))).collect();
        assert_eq!(said, [&ProviderEvent::TextDelta("hi".into())], "step {step}: {events:?}");
        assert!(matches!(events.last(), Some(ProviderEvent::Done { .. })), "step {step}: {events:?}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(*opened.lock().unwrap(), 2);
}
