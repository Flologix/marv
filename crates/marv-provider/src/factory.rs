//! How a session gets its providers. Ports `src/provider/factory.ts`.
//!
//! A session needs more than one [`Provider`] object:
//! - a subagent type can name another model;
//! - on OpenRouter the provider is remade once the model list says whether the model's reasoning
//!   can be turned off (`/think`, see [`crate::reasoning_for`]).
//!
//! A factory makes them, and says what to record in saved sessions and trajectories. Thinking is
//! part of the factory: the TUI makes a new factory when `/think` changes.
//!
//! Port notes:
//! - Marv's `configFactory(config, make, load)` takes a resolved `Config`; here it takes the
//!   [`ProviderConfig`] part, and `make`/`load` stay injectable (tests swap both).
//! - Marv's `providerFactory(option, thinking)` (the SDK's way) needs `resolveConfig` and
//!   `PRESETS`, which live in `marv-session`; it moves there and builds a [`ConfigFactory`].
//!   Environment variables (`OPENROUTER_API_KEY`, `MARV_MODEL`…) are ignored on that path: a
//!   library uses what it's given, and errors name the option to change ([`crate::errors::SDK_HINTS`]).
//! - A typo'd provider kind from plain JS ("OpenRouter") must not quietly become Ollama on
//!   localhost: Rust's [`ProviderOption`] enum makes that unrepresentable.

use std::sync::Arc;

use futures::future::BoxFuture;

use crate::models::ModelInfo;
use crate::{Provider, ProviderConfig, ProviderKind};

pub trait ProviderFactory: Send + Sync {
    /// Recorded with sessions and trajectories: "openrouter", "ollama", or "custom".
    fn id(&self) -> &str;
    fn model(&self) -> &str;
    /// Runs on this machine (Ollama): no cost.
    fn local(&self) -> bool {
        false
    }
    /// The session's provider; `model` for a subagent type that names another one; `info` once
    /// the model list was read (its reasoning support and, #96, its output limit).
    fn make(&self, model: Option<&str>, info: Option<&ModelInfo>) -> Arc<dyn Provider>;
    /// What the provider's model list says about the model (context window, prices, reasoning),
    /// when it has a list. OpenRouter's list has all of that; Ollama's knows none of it (`None`).
    fn lookup(&self) -> Option<BoxFuture<'static, Option<ModelInfo>>> {
        None
    }
    /// marv-rs: what [`Self::lookup`]'s answer may be kept under for the next session, which then starts with it instead
    /// of waiting (and still looks up). `None`: not kept.
    fn cache_key(&self) -> Option<String> {
        None
    }
    /// The model a Claude Code shorthand (`haiku`, `sonnet`, `opus`) stands for here, when it's another than the
    /// session's. `None`: it means nothing on this provider, or the session's model is one of that family already.
    fn shorthand(&self, _family: &str) -> Option<BoxFuture<'static, Option<ModelInfo>>> {
        None
    }
    /// What Marv's own tables say about another of the provider's models: its prices. No request is made.
    fn known(&self, _model: &str) -> Option<ModelInfo> {
        None
    }
}

/// A Claude model's version within `family`, to compare: `claude-haiku-5-5` and `anthropic/claude-haiku-5.5` are
/// `[5, 5]`. A dated id counts as its version. `None`: another family, or a variant (`:beta`, `-fast`).
fn claude_version(id: &str, family: &str) -> Option<Vec<u32>> {
    let name = id.strip_prefix("anthropic/").unwrap_or(id).strip_prefix("claude-")?;
    let (families, numbers): (Vec<&str>, Vec<&str>) =
        name.split(['-', '.']).partition(|part| !part.chars().all(|c| c.is_ascii_digit()));
    // Six digits and more: a date.
    (families == [family]).then(|| numbers.iter().filter(|n| n.len() < 6).filter_map(|n| n.parse().ok()).collect())
}

/// What the SDK takes: a built-in provider by name, or any [`Provider`] of your own. A provider of
/// your own is used for everything, subagents included (a subagent type naming another model
/// gets the same provider), and what's recorded as the model is its `name()`.
#[derive(Clone)]
pub enum ProviderOption {
    OpenRouter {
        api_key: String,
        model: Option<String>,
        base_url: Option<String>,
    },
    Ollama {
        model: String,
        host: Option<String>,
        context_length: Option<u64>,
    },
    /// #159: Z.ai's GLM Coding Plan, with the plan's own key (never another provider's).
    Zai {
        api_key: String,
        model: Option<String>,
        base_url: Option<String>,
    },
    /// Kimi Code, with a Kimi membership's API key.
    Kimi {
        api_key: String,
        model: Option<String>,
        base_url: Option<String>,
    },
    /// DeepSeek's API, with a DeepSeek key.
    DeepSeek {
        api_key: String,
        model: Option<String>,
        base_url: Option<String>,
    },
    /// Alibaba Cloud's Coding Plan (Qwen models), with the plan's own key.
    Qwen {
        api_key: String,
        model: Option<String>,
        base_url: Option<String>,
    },
    /// #276: Anthropic's API with the person's own key. No `base_url`: the key goes only to Anthropic.
    Anthropic {
        api_key: String,
        model: Option<String>,
    },
    /// #159: Sign in with ChatGPT, with the sign-in's token file (`<config dir>/chatgpt.json`).
    ChatGpt {
        model: String,
        auth_file: std::path::PathBuf,
    },
    /// #275: an endpoint from the user's config ([`crate::endpoint::Endpoint`], its key read), and the model.
    Endpoint {
        /// [`ProviderKind::Custom`], or (#278) [`ProviderKind::LlamaCpp`] for a llama-server Marv started.
        kind: ProviderKind,
        endpoint: Arc<crate::endpoint::Endpoint>,
        model: String,
    },
    Custom(Arc<dyn Provider>),
}

/// Makes a provider from a config and what the model list says about it.
pub type MakeProvider = Arc<dyn Fn(&ProviderConfig, Option<&ModelInfo>) -> Arc<dyn Provider> + Send + Sync>;
/// Reads a provider's model list.
pub type LoadModels = Arc<dyn Fn(ProviderKind, String) -> BoxFuture<'static, Result<Vec<ModelInfo>, String>> + Send + Sync>;

/// The TUI's way: from its resolved config, with the provider maker and model list it was given.
pub struct ConfigFactory {
    pub config: ProviderConfig,
    pub make: MakeProvider,
    pub load: LoadModels,
}

impl ProviderFactory for ConfigFactory {
    /// A custom provider (#275) is recorded by its name in the config, like "acme-gateway".
    fn id(&self) -> &str {
        self.config.endpoint.as_deref().map_or(self.config.provider.id(), |e| e.name.as_str())
    }

    fn model(&self) -> &str {
        &self.config.model
    }

    fn local(&self) -> bool {
        matches!(self.config.provider, ProviderKind::Ollama | ProviderKind::LlamaCpp)
    }

    fn make(&self, model: Option<&str>, info: Option<&ModelInfo>) -> Arc<dyn Provider> {
        match model {
            Some(model) => (self.make)(&ProviderConfig { model: model.to_string(), ..self.config.clone() }, info),
            None => (self.make)(&self.config, info),
        }
    }

    /// OpenRouter's only: its list is ~0.8 MB. The other built-in lookups are Marv's own tables, and a custom endpoint is
    /// asked each time: its server may be restarted with another window.
    fn cache_key(&self) -> Option<String> {
        (self.config.provider == ProviderKind::OpenRouter).then(|| format!("{} {}", self.config.base_url, self.config.model))
    }

    /// OpenRouter's list has every model's context window, prices and reasoning; Ollama's knows
    /// none of that. A list that fails to load says nothing about the model (`None`). Z.ai's, Kimi's,
    /// DeepSeek's and Qwen's models come from Marv's own tables ([`crate::models::table_for`]), so no request is made.
    fn lookup(&self) -> Option<BoxFuture<'static, Option<ModelInfo>>> {
        // #278: an endpoint whose window Marv set itself (a llama-server it started with `-c`): that's the window,
        // so the session compacts before it fills.
        if let Some(context) = self.config.endpoint.as_ref().and_then(|e| e.context_length) {
            let found =
                ModelInfo { id: self.config.model.clone(), context: Some(context), tools: Some(true), ..Default::default() };
            return Some(Box::pin(async move { Some(found) }));
        }
        // The user's own endpoint: its list, asked with its key and headers. Without a window the session can't compact
        // early, and a small server refuses the default `max_tokens`. One whose key couldn't be read is never asked.
        if self.config.provider == ProviderKind::Custom {
            let endpoint = self.config.endpoint.clone().filter(|e| e.problem.is_none())?;
            let model = self.config.model.clone();
            return Some(Box::pin(async move { crate::endpoint::look_up(&crate::http::shared(), &endpoint, &model).await }));
        }
        // #276: Marv's price table (the session's cost estimate); the live list needs the key and adds no prices.
        if self.config.provider == ProviderKind::Anthropic || crate::models::table_for(self.config.provider).is_some() {
            let found = self.known(&self.config.model);
            return Some(Box::pin(async move { found }));
        }
        if self.config.provider != ProviderKind::OpenRouter {
            return None;
        }
        let models = (self.load)(self.config.provider, self.config.base_url.clone());
        let model = self.config.model.clone();
        Some(Box::pin(async move { models.await.ok()?.into_iter().find(|m| m.id == model) }))
    }

    /// Only where the session runs on Claude itself. The newest in the model list, so no id is fixed here.
    fn shorthand(&self, family: &str) -> Option<BoxFuture<'static, Option<ModelInfo>>> {
        let claude = match self.config.provider {
            ProviderKind::Anthropic => true,
            ProviderKind::OpenRouter => self.config.model.starts_with("anthropic/"),
            _ => false,
        };
        if !claude || claude_version(&self.config.model, family).is_some() {
            return None;
        }
        let models = (self.load)(self.config.provider, self.config.base_url.clone());
        let family = family.to_string();
        Some(Box::pin(async move {
            let versions = models.await.ok()?.into_iter().filter_map(|m| Some((claude_version(&m.id, &family)?, m)));
            // The same version twice: the shorter id, without a date.
            versions.max_by_key(|(version, m)| (version.clone(), std::cmp::Reverse(m.id.len()))).map(|(_, m)| m)
        }))
    }

    fn known(&self, model: &str) -> Option<ModelInfo> {
        match self.config.provider {
            ProviderKind::Anthropic => crate::anthropic::model_info(model),
            kind => crate::models::table_for(kind)?.into_iter().find(|m| m.id == model),
        }
    }
}

/// A [`Provider`] of your own, wrapped as a factory: id "custom", model = its name, and `make`
/// always returns the same provider.
pub struct CustomFactory {
    provider: Arc<dyn Provider>,
    model: String,
}

impl CustomFactory {
    pub fn new(provider: Arc<dyn Provider>) -> Self {
        let model = provider.name().to_string();
        Self { provider, model }
    }
}

impl ProviderFactory for CustomFactory {
    fn id(&self) -> &str {
        "custom"
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn make(&self, _model: Option<&str>, _info: Option<&ModelInfo>) -> Arc<dyn Provider> {
        self.provider.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EventStream, StreamOptions};
    use marv_core::ChatTurn;

    // `model: haiku` in an agent file ran on the session's Opus, at its price.
    #[tokio::test]
    async fn a_claude_code_shorthand_is_the_newest_of_its_family_on_claude() {
        let factory = |provider, model: &str, ids: &'static [&'static str]| ConfigFactory {
            config: ProviderConfig {
                provider,
                model: model.into(),
                base_url: String::new(),
                api_key: None,
                context_length: 32768,
                thinking: false,
                reasoning_effort: None,
                auth_file: None,
                endpoint: None,
            },
            make: Arc::new(|_, _| Arc::new(Named)),
            load: Arc::new(move |_, _| {
                let list = ids.iter().map(|id| ModelInfo { id: (*id).into(), ..Default::default() }).collect();
                Box::pin(async move { Ok(list) })
            }),
        };
        let ids: &[&str] = &[
            "claude-3-5-haiku-20241022",
            "claude-haiku-4-5-20251001",
            "claude-haiku-10-1-20290101",
            "claude-haiku-10-1",
            "claude-haiku-9-5",
            "claude-haiku-11-fast",
            "claude-sonnet-12",
        ];
        let named = async |f: ConfigFactory, family| match f.shorthand(family) {
            Some(found) => found.await.map(|m| m.id),
            None => None,
        };
        let anthropic = |model| factory(ProviderKind::Anthropic, model, ids);
        assert_eq!(named(anthropic("claude-opus-5-5"), "haiku").await.as_deref(), Some("claude-haiku-10-1"));
        assert_eq!(named(anthropic("claude-opus-5-5"), "sonnet").await.as_deref(), Some("claude-sonnet-12"));
        // The person chose this Haiku; and a family the list doesn't have.
        assert_eq!(named(anthropic("claude-haiku-4-5"), "haiku").await, None);
        assert_eq!(named(anthropic("claude-haiku-4-5"), "opus").await, None);

        let ids: &[&str] =
            &["anthropic/claude-haiku-4.5", "anthropic/claude-haiku-5.5", "anthropic/claude-haiku-5.5:beta", "x/claude-haiku-9"];
        let router = |model| factory(ProviderKind::OpenRouter, model, ids);
        assert_eq!(named(router("anthropic/claude-opus-5.5"), "haiku").await.as_deref(), Some("anthropic/claude-haiku-5.5"));
        assert_eq!(named(router("z-ai/glm-5.3"), "haiku").await, None);
        assert_eq!(named(factory(ProviderKind::Ollama, "qwen3.5:9b", ids), "haiku").await, None);
    }

    struct Named;
    impl Provider for Named {
        fn name(&self) -> &str {
            "mine"
        }
        fn context_length(&self) -> Option<u64> {
            None
        }
        fn stream(&self, _history: &[ChatTurn], _options: StreamOptions) -> EventStream {
            Box::pin(futures::stream::empty())
        }
    }

    // From tests/provider-factory.test.ts: a Provider of your own is used for everything.
    #[test]
    fn a_custom_provider_is_used_for_every_model() {
        let factory = CustomFactory::new(Arc::new(Named));
        assert_eq!(factory.id(), "custom");
        assert_eq!(factory.model(), "mine");
        assert_eq!(factory.make(Some("other/model"), None).name(), "mine");
        assert!(factory.lookup().is_none());
    }
}
