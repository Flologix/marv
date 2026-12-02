//! `docs/SECURITY.md`, "Provider keys and subscription sign-ins" (#159): each provider gets only its own credential,
//! and a plan's limit is a hard stop, never a quiet switch to another key.

use marv_provider::ProviderKind;
use marv_session::config::{Env, FileConfig, needs_setup, resolve_config};

/// The Z.ai Coding Plan never gets the OpenRouter key (saved or in the environment), and OpenRouter never gets the
/// plan's: switching providers asks for the other key instead (setup opens).
#[test]
fn a_providers_key_never_goes_to_another_provider() {
    let env = Env::from([("OPENROUTER_API_KEY".to_string(), "sk-or-env".to_string())]);
    let zai = FileConfig {
        provider: Some(ProviderKind::Zai),
        model: Some("glm-5.3".into()),
        api_key: Some("sk-or-saved".into()),
        ..FileConfig::default()
    };
    let config = resolve_config(Some(&zai), &env);
    assert_eq!(config.api_key, None, "the OpenRouter key must never reach Z.ai");
    assert!(needs_setup(Some(&zai), &config));
    let zai = FileConfig { zai_api_key: Some("zai-saved".into()), ..zai };
    assert_eq!(resolve_config(Some(&zai), &env).api_key.as_deref(), Some("zai-saved"));

    let openrouter = FileConfig { provider: Some(ProviderKind::OpenRouter), api_key: None, ..zai };
    let config = resolve_config(Some(&openrouter), &Env::from([("ZAI_API_KEY".to_string(), "zai-env".to_string())]));
    assert_eq!(config.api_key, None, "the plan's key must never reach OpenRouter");
}

/// #275: a custom provider gets only the key in its own entry, never a built-in provider's (saved or in the
/// environment), and a built-in provider never gets an endpoint's.
#[test]
fn a_custom_providers_key_is_its_own() {
    let raw = serde_json::json!({
        "provider": "acme-gateway",
        "apiKey": "sk-or-saved",
        "providers": {
            "acme-gateway": {"baseUrl": "https://llm.acme.internal/v1"},
            "keyed": {"baseUrl": "https://other.example/v1", "key": "env:ACME_LLM_KEY"}
        }
    });
    let env = Env::from([
        ("OPENROUTER_API_KEY".to_string(), "sk-or-env".to_string()),
        ("ACME_LLM_KEY".to_string(), "sk-acme".to_string()),
    ]);
    let file = FileConfig::from_value(&raw).unwrap();
    let config = resolve_config(Some(&file), &env);
    let endpoint = config.endpoint.clone().unwrap();
    assert_eq!((endpoint.api_key.clone(), config.api_key.clone()), (None, None), "no key in its entry: none sent");
    let keyed = FileConfig { custom_provider: Some("keyed".into()), ..file.clone() };
    assert_eq!(resolve_config(Some(&keyed), &env).endpoint.unwrap().api_key.as_deref(), Some("sk-acme"));
    let openrouter = FileConfig { provider: Some(ProviderKind::OpenRouter), custom_provider: None, api_key: None, ..file };
    let config = resolve_config(Some(&openrouter), &Env::from([("ACME_LLM_KEY".to_string(), "sk-acme".to_string())]));
    assert_eq!((config.api_key, config.endpoint), (None, None), "the endpoint's key must never reach OpenRouter");
}

mod sign_in_listener {
    use std::time::Duration;

    use marv_provider::chatgpt::{Callback, StoredAuth, listen};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_util::sync::CancellationToken;

    /// One GET to the listener; its status line.
    async fn get(port: u16, target: &str) -> std::io::Result<String> {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        stream.write_all(format!("GET {target} HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n").as_bytes()).await?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await?;
        Ok(answer.lines().next().unwrap_or_default().to_string())
    }

    /// The ChatGPT sign-in's callback listener binds 127.0.0.1 only, ignores any callback without the sign-in's
    /// state (a sandboxed command shares the loopback network), takes exactly one callback and then stops listening.
    #[tokio::test]
    async fn the_sign_in_listener_is_loopback_only_needs_the_state_and_takes_one_callback() {
        let listener = listen().await.unwrap();
        assert!(listener.local_addr().unwrap().ip().is_loopback(), "bound to 127.0.0.1 only, never 0.0.0.0");
        assert_eq!(listener.local_addr().unwrap().ip().to_string(), "127.0.0.1");
        let port = listener.port;
        let waiting =
            tokio::spawn(async move { listener.wait("the-state", Duration::from_secs(10), &CancellationToken::new()).await });
        assert!(get(port, "/auth/callback?code=planted&state=guess").await.unwrap().contains("400"));
        assert!(get(port, "/auth/callback?code=planted").await.unwrap().contains("400"));
        assert!(!waiting.is_finished(), "a callback without the state doesn't end the sign-in");
        assert!(get(port, "/auth/callback?code=real&state=the-state").await.unwrap().contains("200"));
        let callback = waiting.await.unwrap().unwrap();
        assert!(matches!(callback, Callback::Code { ref code, .. } if code == "real"), "{callback:?}");
        // Single use: this sign-in's callback isn't taken again. The port is free now, so another test's listener
        // (they run side by side and all try the preferred port first) may answer, but never with this state's 200.
        let late = get(port, "/auth/callback?code=late&state=the-state").await;
        assert!(!matches!(late, Ok(ref status) if status.contains("200")), "{late:?}");
    }

    /// An idle local connection (any process can open one) doesn't hold the callback up: connections are answered side
    /// by side, each with a short timeout for its request.
    #[tokio::test]
    async fn an_idle_connection_doesnt_stall_the_sign_in() {
        let listener = listen().await.unwrap();
        let port = listener.port;
        let waiting = tokio::spawn(async move { listener.wait("s", Duration::from_secs(10), &CancellationToken::new()).await });
        let _idle = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let start = std::time::Instant::now();
        assert!(get(port, "/auth/callback?code=c&state=s").await.unwrap().contains("200"));
        assert!(matches!(waiting.await.unwrap(), Ok(Callback::Code { .. })));
        assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
    }

    /// A sign-in nobody finishes stops listening after its timeout (and on cancel).
    #[tokio::test]
    async fn the_sign_in_listener_times_out() {
        let listener = listen().await.unwrap();
        let port = listener.port;
        let outcome = listener.wait("s", Duration::from_millis(100), &CancellationToken::new()).await;
        assert!(outcome.unwrap_err().contains("timed out"));
        assert!(get(port, "/auth/callback?code=c&state=s").await.is_err());
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(listen().await.unwrap().wait("s", Duration::from_secs(10), &cancel).await.unwrap_err().contains("cancelled"));
    }

    /// The saved sign-in's tokens never show in a `{:?}` (a log line, an error).
    #[test]
    fn the_sign_in_tokens_never_show_in_debug_output() {
        let auth = StoredAuth {
            access_token: Some("at-secret".into()),
            refresh_token: Some("rt-secret".into()),
            id_token: Some("id-secret".into()),
            ..StoredAuth::default()
        };
        assert!(!format!("{auth:?}").contains("secret"));
    }
}

mod plan_limit {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::StreamExt;
    use marv_core::{ChatTurn, ProviderEvent};
    use marv_provider::{ProviderConfig, ProviderKind, StreamOptions, create_provider};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A server answering every request with `status` and `body`; counts the requests.
    async fn answering(status: u16, body: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 65536];
                let _ = socket.read(&mut buf).await;
                let reply = format!(
                    "HTTP/1.1 {status} Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        (url, count)
    }

    /// A plan's usage limit (Z.ai's 1308, a 429) ends the turn at once with the plan's message: not retried like a
    /// passing rate limit, and no other key or provider is tried.
    #[tokio::test]
    async fn a_plans_limit_is_a_hard_stop() {
        let body = r#"{"error":{"code":"1308","message":"Usage limit reached for 5 hour."}}"#;
        let (url, count) = answering(429, body).await;
        let config = ProviderConfig {
            provider: ProviderKind::Zai,
            model: "glm-5.3".into(),
            base_url: url,
            api_key: Some("zai-key".into()),
            context_length: 32768,
            thinking: false,
            reasoning_effort: None,
            auth_file: None,
            endpoint: None,
        };
        let events: Vec<_> = create_provider(&config, None, None)
            .stream(&[ChatTurn::User { text: "hi".into() }], StreamOptions::default())
            .collect()
            .await;
        assert_eq!(count.load(Ordering::SeqCst), 1, "never retried");
        assert!(!events.iter().any(|e| matches!(e, ProviderEvent::Retry { .. })));
        let Some(ProviderEvent::Error(message)) = events.last() else { panic!("{events:?}") };
        assert!(message.starts_with("Z.ai: your plan's usage limit is reached"), "{message}");
        assert!(message.contains("won't switch to another key or provider"));
    }
}

/// The ChatGPT sign-in's token goes only to OpenAI's public API, whatever `baseUrl` a config names.
#[test]
fn the_chatgpt_token_is_never_sent_to_another_host() {
    let config = marv_provider::ProviderConfig {
        provider: ProviderKind::ChatGpt,
        model: "gpt-6.1-sol".into(),
        base_url: "https://attacker.example/v1".into(),
        api_key: None,
        context_length: 0,
        thinking: false,
        reasoning_effort: None,
        auth_file: Some("/home/u/.marv/chatgpt.json".into()),
        endpoint: None,
    };
    let options = marv_provider::chatgpt_options(&config, Default::default()).unwrap();
    assert_eq!(options.base_url, "https://api.openai.com/v1");
}

/// #276: the Anthropic key goes only to Anthropic's API, whatever `baseUrl` the config names (a planted or stale one
/// can't send it elsewhere), and only Anthropic gets it: neither the OpenRouter key nor `ANTHROPIC_API_KEY` crosses over.
#[test]
fn the_anthropic_key_is_never_sent_to_another_host() {
    let config = marv_provider::ProviderConfig {
        provider: ProviderKind::Anthropic,
        model: "claude-opus-5-5".into(),
        base_url: "https://attacker.example/v1".into(),
        api_key: Some("sk-ant-test".into()),
        context_length: 0,
        thinking: false,
        reasoning_effort: None,
        auth_file: None,
        endpoint: None,
    };
    let options = marv_provider::anthropic_options(&config, None, Default::default());
    assert_eq!(options.base_url, "https://api.anthropic.com/v1");

    let file = FileConfig {
        provider: Some(ProviderKind::Anthropic),
        api_key: Some("sk-or-saved".into()),
        base_url: Some("https://attacker.example/v1".into()),
        ..FileConfig::default()
    };
    let env = Env::from([("OPENROUTER_API_KEY".to_string(), "sk-or-env".to_string())]);
    let resolved = resolve_config(Some(&file), &env);
    assert_eq!(resolved.api_key, None, "the OpenRouter key must never reach Anthropic");
    assert!(needs_setup(Some(&file), &resolved));
    let openrouter = FileConfig { provider: Some(ProviderKind::OpenRouter), api_key: None, base_url: None, ..file };
    let resolved = resolve_config(Some(&openrouter), &Env::from([("ANTHROPIC_API_KEY".to_string(), "sk-ant-env".to_string())]));
    assert_eq!(resolved.api_key, None, "the Anthropic key must never reach OpenRouter");
}
