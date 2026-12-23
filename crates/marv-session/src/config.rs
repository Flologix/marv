//! Configuration: presets, the file on disk, env overrides, and the provider factory. Ports Marv's
//! `src/config/config.ts` (and `providerFactory` from `src/provider/factory.ts`, which needs `resolve_config`).
//!
//! Two layers, later wins: `~/.marv/config.json` (validated, written 0600 because it can hold the API keys), then env
//! vars (`OPENROUTER_API_KEY`, `ZAI_API_KEY`, `KIMI_API_KEY`, `DEEPSEEK_API_KEY`, `QWEN_API_KEY`, `ANTHROPIC_API_KEY`, `MARV_MODEL`, `OLLAMA_HOST`, `MARV_MAX_STEPS`; web_search's `BRAVE_API_KEY`, `TAVILY_API_KEY`). [`FileConfig`] is what's on disk;
//! [`resolve_config`] produces the [`Config`] the app runs on.
//!
//! **Security (docs/SECURITY.md):** the config folder comes only from `~/.marv` or `MARV_CONFIG_DIR` *in the real
//! process environment* ([`default_config_dir`] is handed `std::env::vars()` by the CLI). It is never read from a
//! project file (a repository's `.env`, `bunfig.toml`…), which could otherwise point Marv at a planted config with
//! its own MCP servers and memory.
//!
//! Port notes:
//! - zod's schema is a hand check in [`FileConfig::from_value`]: an unknown provider (the old "echo") is dropped, not
//!   rejected, so setup opens instead of Marv refusing to start; error wording differs from `z.prettifyError`.
//! - `providerFactory` can't fail on an unknown kind here: [`ProviderOption`] is an enum.

use std::collections::BTreeMap;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use marv_mcp::deferred::McpToolsSetting;
use marv_provider::factory::{ConfigFactory, CustomFactory};
use marv_provider::{ProviderConfig, ProviderFactory, ProviderKind, ProviderOption};
use marv_tools::formatter::FormatterSetting;
use serde_json::{Map, Value};

/// Marv's own environment, as a map (the CLI passes the real one).
pub type Env = BTreeMap<String, String>;

/// The agent loop's default step limit.
pub const DEFAULT_MAX_STEPS: u32 = marv_agent::agent::DEFAULT_MAX_STEPS;
/// 32k fits fully on a 12 GB GPU for 9-12B models and holds a fair amount of code.
pub const DEFAULT_CONTEXT_LENGTH: u64 = 32_768;
/// `reasoningEffort` when the file doesn't say: medium (0.20.0), fitted per model to the nearest level it takes
/// (`marv_provider::effort_for_model`: high on DeepSeek V4.1 Flash, which has no medium). It was max from 0.15.0 (on
/// Terminal-Bench 2.1, DeepSeek V4.1 Flash went from 49% with reasoning off to 76% at max), but on everyday tasks max
/// cost far more for the same result: three graded tasks on Claude Haiku 5.5 all passed at both levels, at medium in
/// 40–159 s for about $0.01 each and at max in 249–577 s for $0.05–0.11, with twice the steps. Claude Code ran Haiku 5.5
/// at medium in the same comparison. `reasoningEffort` or `/think` raises it.
pub const DEFAULT_REASONING_EFFORT: Option<marv_provider::ReasoningEffort> = Some(marv_provider::ReasoningEffort::Medium);
/// `compactTokens` (#140): compact once the context passes this many tokens, even when the window is far larger. Off
/// by default since 0.20.0 (it was 100k): only the window rule (85%) applies, so a 1M-token model keeps its
/// conversation whole instead of trading it for a summary at a tenth of its window.
pub const DEFAULT_COMPACT_TOKENS: Option<u64> = None;
/// The smallest `compactTokens`. After a compaction the context is the system prompt, tools and MCP list (7k–13k
/// seen), the summary and the next tool outputs: a threshold close to that would compact again every step or two.
pub const MIN_COMPACT_TOKENS: u64 = 40_000;

/// #63, eval only: `MARV_EVAL_COMPACT_TOKENS` sets the trigger below [`MIN_COMPACT_TOKENS`] (at least
/// [`MIN_EVAL_COMPACT_TOKENS`]), so the bench's short tasks compact more than once. Not a config key on purpose: a
/// trigger that low would compact every step or two in real use.
pub fn eval_compact_tokens(env: &Env) -> Option<u64> {
    env.get("MARV_EVAL_COMPACT_TOKENS").and_then(|v| v.parse::<u64>().ok()).filter(|n| *n >= MIN_EVAL_COMPACT_TOKENS)
}
/// The lowest trigger `MARV_EVAL_COMPACT_TOKENS` takes.
pub const MIN_EVAL_COMPACT_TOKENS: u64 = 4_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub label: &'static str,
    /// Where the API lives.
    pub base_url: &'static str,
    /// Env var that overrides the saved key; `None` when no key is needed.
    pub key_env: Option<&'static str>,
    pub key_url: Option<&'static str>,
    /// Used until a model is picked; empty means "must pick one in setup".
    pub default_model: &'static str,
}

/// `PRESETS`: OpenRouter through the OpenAI-compatible adapter, Ollama through its native API, and (#159) Z.ai's GLM
/// Coding Plan through the OpenAI-compatible adapter on the plan's own endpoint: a Coding Plan key gets 401 on Z.ai's
/// general `/api/paas/v4`.
pub fn preset(kind: ProviderKind) -> Preset {
    match kind {
        ProviderKind::OpenRouter => Preset {
            label: "OpenRouter",
            base_url: "https://openrouter.ai/api/v1",
            key_env: Some("OPENROUTER_API_KEY"),
            key_url: Some("openrouter.ai/settings/keys"),
            default_model: "anthropic/claude-sonnet-5.5",
        },
        ProviderKind::Ollama => {
            Preset { label: "Ollama", base_url: "http://localhost:11434", key_env: None, key_url: None, default_model: "" }
        }
        ProviderKind::Zai => Preset {
            label: "Z.ai Coding Plan",
            base_url: marv_provider::models::ZAI_CODING_BASE_URL,
            key_env: Some("ZAI_API_KEY"),
            key_url: Some("z.ai/manage-apikey/apikey-list"),
            default_model: marv_provider::models::ZAI_DEFAULT_MODEL,
        },
        // #159: no key; the person signs in (`marv_provider::chatgpt`). The models are the account's, picked in setup.
        ProviderKind::ChatGpt => Preset {
            label: "ChatGPT",
            base_url: marv_provider::chatgpt::API_BASE_URL,
            key_env: None,
            key_url: None,
            default_model: "",
        },
        ProviderKind::Kimi => Preset {
            label: "Kimi Code",
            base_url: marv_provider::models::KIMI_CODING_BASE_URL,
            key_env: Some("KIMI_API_KEY"),
            key_url: Some("kimi.com/code"),
            default_model: marv_provider::models::KIMI_MODELS[0].0,
        },
        ProviderKind::DeepSeek => Preset {
            label: "DeepSeek",
            base_url: marv_provider::models::DEEPSEEK_BASE_URL,
            key_env: Some("DEEPSEEK_API_KEY"),
            key_url: Some("platform.deepseek.com/api_keys"),
            default_model: marv_provider::models::DEEPSEEK_MODELS[0].0,
        },
        ProviderKind::Qwen => Preset {
            label: "Qwen Coding Plan",
            base_url: marv_provider::models::QWEN_CODING_BASE_URL,
            key_env: Some("QWEN_API_KEY"),
            key_url: Some("modelstudio.console.alibabacloud.com"),
            default_model: marv_provider::models::QWEN_CODING_MODELS[0].0,
        },
        // #276: Anthropic's Messages API with the person's own key; always Anthropic's own host (`baseUrl` is ignored).
        ProviderKind::Anthropic => Preset {
            label: "Anthropic",
            base_url: marv_provider::anthropic::API_BASE_URL,
            key_env: Some("ANTHROPIC_API_KEY"),
            key_url: Some("console.anthropic.com/settings/keys"),
            default_model: marv_provider::anthropic::DEFAULT_MODEL,
        },
        // #278: a GGUF file on this machine, through a llama-server Marv starts; the model is the file's path.
        ProviderKind::LlamaCpp => {
            Preset { label: "llama.cpp (local)", base_url: "", key_env: None, key_url: None, default_model: "" }
        }
        // #275: everything comes from the config's entry (`providers`); the model is its first listed, or picked.
        ProviderKind::Custom => {
            Preset { label: "Custom provider", base_url: "", key_env: None, key_url: None, default_model: "" }
        }
    }
}

/// The saved step setting: a whole number (0 never asks, 1 is refused) or "off".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaxStepsSetting {
    Every(u32),
    Off,
}

/// Exactly what is stored on disk (`~/.marv/config.json`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileConfig {
    pub provider: Option<ProviderKind>,
    /// #275: with `provider` [`ProviderKind::Custom`], which of `providers` (`"provider": "acme-gateway"`).
    pub custom_provider: Option<String>,
    /// #275: the user's own endpoints (`"providers"`), by name ([`crate::providers`]).
    pub providers: Option<BTreeMap<String, crate::providers::CustomProvider>>,
    /// #278: `"llamaCpp"`, where `llama-server` is and what's added to its arguments ([`crate::local_model`]).
    pub llama_cpp: Option<crate::local_model::LlamaCppSetting>,
    pub model: Option<String>,
    /// The OpenRouter key.
    pub api_key: Option<String>,
    /// `zaiApiKey` (#159): the Z.ai Coding Plan key. Its own field, so switching providers never sends one vendor's key
    /// to another.
    pub zai_api_key: Option<String>,
    /// `kimiApiKey`: the Kimi Code key.
    pub kimi_api_key: Option<String>,
    /// `deepseekApiKey`: the DeepSeek key.
    pub deepseek_api_key: Option<String>,
    /// `qwenApiKey`: the Qwen Coding Plan key (`sk-sp-…`).
    pub qwen_api_key: Option<String>,
    /// `anthropicApiKey` (#276): the Anthropic API key (`sk-ant-…`).
    pub anthropic_api_key: Option<String>,
    /// Overrides the preset endpoint, e.g. Ollama on another machine.
    pub base_url: Option<String>,
    pub thinking: Option<bool>,
    /// `reasoningEffort` (#143): `minimal`, `low`, `medium`, `high`, `xhigh` or `max` (the last two only where the model takes them), sent to OpenRouter models that reason;
    /// `Some(None)` is `"default"` (the model picks). Unset: [`DEFAULT_REASONING_EFFORT`].
    pub reasoning_effort: Option<Option<marv_provider::ReasoningEffort>>,
    /// Ollama's context window (num_ctx), at least 2048.
    pub context_length: Option<u64>,
    /// `compactTokens` (#140): compact at this many tokens of context, or at 85% of the window if that comes first.
    /// `Some(0)` (written `0` or `false`) turns it off: only the window rule is left.
    pub compact_tokens: Option<u64>,
    /// `compaction` (#63): `"v1"` or `"v2"`. Temporary, for the A/B; removed one release after v2 becomes the default.
    pub compaction: Option<marv_agent::compact::Version>,
    /// `compactTailTokens` (#63): tokens of the newest history v2 keeps verbatim after the summary; `0`: none.
    pub compact_tail_tokens: Option<u64>,
    pub sandbox: Option<bool>,
    pub yolo: Option<bool>,
    /// `approveSandboxed`: `"auto"` (default, unless `yolo` is `false`) runs a sandboxed command without network without asking; `"ask"` asks
    /// for every command unless yolo vouches for it.
    pub approve_sandboxed: Option<bool>,
    pub trajectories: Option<bool>,
    /// `diagnostics` (#187): a bool for every language, or one per language.
    pub diagnostics: Option<DiagnosticsSetting>,
    pub checks: Option<bool>,
    /// Snapshot the project before each turn's changes, so /undo can put them back (default on). #16.
    pub checkpoints: Option<bool>,
    /// Session-start hooks (#108). Read only from this file, the user's own: no project file ever fills it.
    pub hooks: Option<crate::hooks::Hooks>,
    /// `statusLine` (#312): the command whose output fills the TUI's status bar. Like `hooks`, read only from this
    /// file, the user's own.
    pub status_line: Option<crate::statusline::StatusLine>,
    /// After a turn, suggest the next message in the empty prompt (default on; Tab takes it).
    pub suggestions: Option<bool>,
    /// `updateCheck`: the TUI checks once a day for a newer Marv and says so (default on; marv-cli's `update`).
    pub update_check: Option<bool>,
    pub mcp_tools: Option<McpToolsSetting>,
    pub max_steps: Option<MaxStepsSetting>,
    /// The formatter the edit tools run after a change (#67): `false` (off), `true` (detect), or extension → command.
    pub formatter: Option<FormatterSetting>,
    /// Pre-approved approval scopes (#98), the names `--approve` takes ("web", "network", "github", …). "Always"
    /// for the session, in the TUI and in `-p`; never covers protected paths, lifecycle scripts, mesh wires or
    /// tainted egress.
    pub approve: Option<Vec<String>>,
    /// Extra writable sandbox folders (#98), e.g. `~/Projects/marv/.beads`: bind-mounted read-write so a tool
    /// keeping its state outside the project runs inside the sandbox. Refused at startup for the home, `/`,
    /// `~/.ssh`, `~/.marv`, anything holding credentials (marv_sandbox::writable).
    pub writable: Option<Vec<String>>,
    /// `mesh.wake` (marv-rs #78): a message on a wired inbox starts a turn while the TUI is idle (default off).
    pub mesh_wake: Option<bool>,
    /// `mesh.radio` (marv-rs #124): this Marv is on the mesh radio (default off). Read only from this file, the user's
    /// own: never a project's, an environment variable or a flag.
    pub mesh_radio: Option<RadioSetting>,
    /// `herdr.peers` (#74): how many panes the Herdr door may open (commands and spawned workers) per session
    /// (default [`DEFAULT_HERDR_PEERS`], at most [`MAX_HERDR_PEERS`]; 0: none). The user's own file only.
    pub herdr_peers: Option<u32>,
    /// `braveApiKey` (#302): the Brave Search API key, for web_search. Sent to Brave's API only.
    pub brave_api_key: Option<String>,
    /// `tavilyApiKey` (#302): the Tavily key, for web_search. Sent to Tavily's API only.
    pub tavily_api_key: Option<String>,
    /// `webSearch` (#302): which backend web_search uses and where a SearXNG instance is.
    pub web_search: Option<WebSearchSetting>,
    /// `notify` (#324): where Marv's notifications go (desktop, bell, webhook, ntfy) and when. Read only from this
    /// file, the user's own: a project's never sets a sink (`hooks::project_hooks_refusal` notes and ignores it).
    pub notify: Option<crate::notify::NotifySettings>,
    /// `style` (#310): the output style sessions start with (`crate::styles`); unset: `default`.
    pub style: Option<String>,
    /// `imageModel` (#175): the model, on the same provider, that describes attached images when the session's model
    /// can't read them (or always, with `images: "describe"`).
    pub image_model: Option<String>,
    /// `images` (#175): `"auto"` (default: the session's model sees an image itself when it can) or `"describe"`
    /// (always the quarantined reader).
    pub images: Option<crate::images::ImagesSetting>,
    /// `answerCheckpoint` (#289): tool calls with no text to the user, in a turn that changed no files, before Marv
    /// tells the model to answer if it can (once a turn); `0`: never. Unset: the TUI's 12, `marv -p`'s off.
    pub answer_checkpoint: Option<u32>,
    /// `secrets` (#328): secrets `secret_request` reads without asking, by name: `command:…` (run on the host, like a
    /// custom provider's key), `env:NAME`, or the value. Read only from this file, the user's own: no project file ever
    /// fills it.
    pub secrets: Option<BTreeMap<String, String>>,
    /// `databases` (#329): the db tool's connections, by name (`marv_tools::db::config`), as written (checked on
    /// load). Only here may one carry a `password` (`env:…`, `command:…`); a project's `.marv/db.json` can't.
    pub databases: Option<Value>,
}

/// `"webSearch": {"provider": "brave", "searxngUrl": "http://localhost:8888"}` (#302). Both optional: without a
/// provider, web_search uses the first backend configured (Brave, Tavily, SearXNG), else DuckDuckGo's page.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WebSearchSetting {
    pub provider: Option<marv_tools::web::search::Provider>,
    pub searxng_url: Option<String>,
}

impl WebSearchSetting {
    fn from_value(value: &Value) -> Result<Option<Self>, Vec<String>> {
        use marv_tools::web::search::Provider;
        let Value::Object(map) = value else {
            return match value {
                Value::Null => Ok(None),
                _ => Err(vec!["webSearch: expected an object, like {\"provider\": \"brave\"}".into()]),
            };
        };
        let mut problems = Vec::new();
        if let Some(key) = map.keys().find(|k| !["provider", "searxngUrl"].contains(&k.as_str())) {
            problems.push(format!("webSearch: unknown key \"{key}\" (only \"provider\" and \"searxngUrl\")"));
        }
        let ids = || Provider::ALL.iter().map(|p| format!("\"{}\"", p.id())).collect::<Vec<_>>().join(", ");
        let provider = match map.get("provider") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) => match Provider::parse(id) {
                Some(p) => Some(p),
                None => {
                    problems.push(format!("webSearch.provider: unknown \"{id}\" (one of {})", ids()));
                    None
                }
            },
            Some(_) => {
                problems.push(format!("webSearch.provider: expected one of {}", ids()));
                None
            }
        };
        let searxng_url = match map.get("searxngUrl") {
            None | Some(Value::Null) => None,
            Some(Value::String(url)) if url.starts_with("http://") || url.starts_with("https://") => {
                Some(url.trim_end_matches('/').to_string())
            }
            Some(_) => {
                problems.push("webSearch.searxngUrl: expected an http(s) address, like \"http://localhost:8888\"".into());
                None
            }
        };
        if problems.is_empty() { Ok(Some(Self { provider, searxng_url })) } else { Err(problems) }
    }

    fn to_value(&self) -> Value {
        let mut map = Map::new();
        if let Some(p) = self.provider {
            map.insert("provider".into(), Value::from(p.id()));
        }
        if let Some(url) = &self.searxng_url {
            map.insert("searxngUrl".into(), Value::from(url.clone()));
        }
        Value::Object(map)
    }
}

/// The web_search settings (#302) from the user's file and the environment: `BRAVE_API_KEY` and `TAVILY_API_KEY`
/// beat the file's keys, like the provider keys. Never a project file.
pub fn web_search_settings(file: Option<&FileConfig>, env: &Env) -> marv_tools::web::search::SearchSettings {
    let key = |var: &str, saved: Option<&String>| {
        env.get(var).map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).or_else(|| saved.cloned())
    };
    let setting = file.and_then(|f| f.web_search.as_ref());
    marv_tools::web::search::SearchSettings {
        provider: setting.and_then(|s| s.provider),
        brave_key: key("BRAVE_API_KEY", file.and_then(|f| f.brave_api_key.as_ref())),
        tavily_key: key("TAVILY_API_KEY", file.and_then(|f| f.tavily_api_key.as_ref())),
        searxng_url: setting.and_then(|s| s.searxng_url.clone()),
        test_base: None,
    }
}

/// A language a diagnostics checker covers (#187): the keys of `"diagnostics": {…}` and `/diagnostics <language>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Language {
    TypeScript,
    Rust,
    Python,
    Go,
}

impl Language {
    pub const ALL: [Language; 4] = [Language::TypeScript, Language::Rust, Language::Python, Language::Go];

    /// As the config and `/diagnostics` spell it.
    pub fn name(self) -> &'static str {
        match self {
            Language::TypeScript => "typescript",
            Language::Rust => "rust",
            Language::Python => "python",
            Language::Go => "go",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|l| l.name().eq_ignore_ascii_case(name))
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Which languages' checkers run after the model's edits (#187). Every one is on by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Diagnostics([bool; 4]);

impl Diagnostics {
    pub const ON: Self = Self([true; 4]);
    pub const OFF: Self = Self([false; 4]);

    pub fn get(self, language: Language) -> bool {
        self.0[language.index()]
    }

    pub fn with(mut self, language: Language, on: bool) -> Self {
        self.0[language.index()] = on;
        self
    }

    /// Any language on.
    pub fn any(self) -> bool {
        self.0.contains(&true)
    }

    /// "on", "off", or "on for typescript, go (off for rust, python)".
    pub fn summary(self) -> String {
        let names = |on: bool| Language::ALL.into_iter().filter(|l| self.get(*l) == on).map(Language::name).collect::<Vec<_>>();
        match (names(true), names(false)) {
            (_, off) if off.is_empty() => "on".into(),
            (on, _) if on.is_empty() => "off".into(),
            (on, off) => format!("on for {} (off for {})", on.join(", "), off.join(", ")),
        }
    }
}

impl Default for Diagnostics {
    fn default() -> Self {
        Self::ON
    }
}

impl From<bool> for Diagnostics {
    fn from(on: bool) -> Self {
        if on { Self::ON } else { Self::OFF }
    }
}

/// `"diagnostics"` as saved (#187): `true`/`false` for every language, or `{"typescript": true, "rust": false, …}`,
/// where a missing key takes its default (on).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticsSetting {
    All(bool),
    Each([Option<bool>; 4]),
}

impl DiagnosticsSetting {
    pub fn resolve(self) -> Diagnostics {
        match self {
            DiagnosticsSetting::All(on) => on.into(),
            DiagnosticsSetting::Each(each) => {
                Language::ALL.into_iter().fold(Diagnostics::ON, |d, l| d.with(l, each[l.index()].unwrap_or(true)))
            }
        }
    }

    fn from_value(value: &Value) -> Result<Option<Self>, String> {
        match value {
            Value::Null => Ok(None),
            Value::Bool(on) => Ok(Some(Self::All(*on))),
            Value::Object(entries) => {
                let mut each = [None; 4];
                let mut problems = Vec::new();
                for (key, v) in entries {
                    match (Language::ALL.into_iter().find(|l| l.name() == key), v) {
                        (None, _) => problems.push(format!(
                            "diagnostics: unknown key \"{key}\" (only \"typescript\", \"rust\", \"python\" and \"go\")"
                        )),
                        (Some(_), Value::Null) => {}
                        (Some(l), Value::Bool(on)) => each[l.index()] = Some(*on),
                        (Some(_), _) => problems.push(format!("diagnostics.{key}: expected a boolean")),
                    }
                }
                if problems.is_empty() { Ok(Some(Self::Each(each))) } else { Err(problems.join("\n")) }
            }
            _ => Err("diagnostics: expected true, false or an object like {\"rust\": false}".into()),
        }
    }

    fn to_value(self) -> Value {
        match self {
            DiagnosticsSetting::All(on) => Value::from(on),
            DiagnosticsSetting::Each(each) => Value::Object(
                Language::ALL
                    .into_iter()
                    .filter_map(|l| each[l.index()].map(|on| (l.name().to_string(), Value::from(on))))
                    .collect(),
            ),
        }
    }

    /// What `/diagnostics on|off` (`language` `None`) or `/diagnostics <language> on|off` saves over `saved`: a plain
    /// bool when every language ends up the same, otherwise every language spelled out.
    pub fn switched(saved: Option<Self>, language: Option<Language>, on: bool) -> Self {
        let Some(language) = language else { return Self::All(on) };
        let next = saved.map_or(Diagnostics::ON, Self::resolve).with(language, on);
        match Language::ALL.map(|l| next.get(l)) {
            all if all.iter().all(|v| *v == all[0]) => Self::All(all[0]),
            each => Self::Each(each.map(Some)),
        }
    }
}

/// `MARV_YOLO=off` (or 0, false, no): yolo stays off for this process (#74).
pub fn yolo_held_off(value: Option<&str>) -> bool {
    matches!(value.map(|v| v.trim().to_lowercase()).as_deref(), Some("0" | "off" | "false" | "no"))
}

/// `MARV_TAINTED=1` (or true, yes, on): this Marv starts tainted (#74: the Herdr door spawns a worker so when the
/// spawning conversation is). It can only add taint, never take it away.
pub fn tainted_at_start(env: &Env) -> bool {
    matches!(env.get("MARV_TAINTED").map(|v| v.trim().to_lowercase()).as_deref(), Some("1" | "true" | "yes" | "on"))
}

/// The Herdr door's default limit on panes it opens per session (#74).
pub const DEFAULT_HERDR_PEERS: u32 = 4;
/// The most `herdr.peers` may allow.
pub const MAX_HERDR_PEERS: u32 = 16;

/// `"mesh": {"radio": true}`, or the object form `{"radio": {"titles": false}}` (on, without sharing the
/// conversation's title in presence). `false` is off. `/radio off` with titles off saves `{"on": false, "titles":
/// false}`, so the choice survives an off and on (`"on"` defaults to true in the object form).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RadioSetting {
    pub on: bool,
    /// Whether presence carries the conversation's title (default on).
    pub titles: bool,
}

impl RadioSetting {
    fn from_value(value: &Value) -> Result<Option<Self>, String> {
        match value {
            Value::Null => Ok(None),
            Value::Bool(on) => Ok(Some(Self { on: *on, titles: true })),
            Value::Object(options) => {
                if let Some(key) = options.keys().find(|k| !matches!(k.as_str(), "titles" | "on")) {
                    return Err(format!("mesh.radio: unknown key \"{key}\" (only \"titles\" and \"on\")"));
                }
                let flag = |key: &str| match options.get(key) {
                    None | Some(Value::Null) => Ok(true),
                    Some(Value::Bool(b)) => Ok(*b),
                    Some(_) => Err(format!("mesh.radio.{key}: expected a boolean")),
                };
                Ok(Some(Self { on: flag("on")?, titles: flag("titles")? }))
            }
            _ => Err("mesh.radio: expected true, false or {\"titles\": false}".into()),
        }
    }

    /// As saved: `true`/`false`, or `{"titles": false}` when on without titles, and `{"on": false, "titles": false}`
    /// when off without them (so `/radio on` doesn't share titles again).
    fn to_value(self) -> Value {
        match (self.on, self.titles) {
            (on, true) => Value::from(on),
            (true, false) => serde_json::json!({ "titles": false }),
            (false, false) => serde_json::json!({ "on": false, "titles": false }),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ConfigError(pub String);

impl FileConfig {
    /// The saved key of `kind` (#159: each provider has its own field). `None` for a provider that needs none.
    pub fn key_for(&self, kind: ProviderKind) -> Option<&str> {
        match kind {
            ProviderKind::OpenRouter => self.api_key.as_deref(),
            ProviderKind::Zai => self.zai_api_key.as_deref(),
            ProviderKind::Kimi => self.kimi_api_key.as_deref(),
            ProviderKind::DeepSeek => self.deepseek_api_key.as_deref(),
            ProviderKind::Qwen => self.qwen_api_key.as_deref(),
            ProviderKind::Anthropic => self.anthropic_api_key.as_deref(),
            // #275: a custom provider's key is in its own entry.
            ProviderKind::Ollama | ProviderKind::ChatGpt | ProviderKind::Custom | ProviderKind::LlamaCpp => None,
        }
    }

    /// Saves `key` as `kind`'s key (nothing for a provider that needs none).
    pub fn set_key(&mut self, kind: ProviderKind, key: String) {
        match kind {
            ProviderKind::OpenRouter => self.api_key = Some(key),
            ProviderKind::Zai => self.zai_api_key = Some(key),
            ProviderKind::Kimi => self.kimi_api_key = Some(key),
            ProviderKind::DeepSeek => self.deepseek_api_key = Some(key),
            ProviderKind::Qwen => self.qwen_api_key = Some(key),
            ProviderKind::Anthropic => self.anthropic_api_key = Some(key),
            ProviderKind::Ollama | ProviderKind::ChatGpt | ProviderKind::Custom | ProviderKind::LlamaCpp => {}
        }
    }

    /// Validates a parsed config file (zod's `FileConfigSchema`). Unknown keys are ignored, like zod's object.
    pub fn from_value(raw: &Value) -> Result<Self, String> {
        let Value::Object(map) = raw else {
            return Err("expected an object".into());
        };
        let mut problems = Vec::new();
        let string = |key: &str, problems: &mut Vec<String>| match map.get(key) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(_) => {
                problems.push(format!("{key}: expected a non-empty string"));
                None
            }
        };
        let boolean = |key: &str, problems: &mut Vec<String>| match map.get(key) {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => {
                problems.push(format!("{key}: expected a boolean"));
                None
            }
        };
        let string_list = |key: &str, problems: &mut Vec<String>| match map.get(key) {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => {
                let mut out = Vec::new();
                let mut ok = true;
                for item in items {
                    match item.as_str().filter(|s| !s.is_empty()) {
                        Some(s) => out.push(s.to_string()),
                        None => ok = false,
                    }
                }
                if !ok {
                    problems.push(format!("{key}: expected a list of non-empty strings"));
                }
                (!out.is_empty()).then_some(out)
            }
            Some(_) => {
                problems.push(format!("{key}: expected a list of strings"));
                None
            }
        };
        let providers = match map.get("providers") {
            None | Some(Value::Null) => None,
            Some(v) => crate::providers::parse(v).map_err(|e| problems.extend(e)).ok(),
        };
        let llama_cpp = match map.get("llamaCpp") {
            None | Some(Value::Null) => None,
            Some(v) => crate::local_model::LlamaCppSetting::from_value(v).map_err(|e| problems.extend(e)).ok(),
        };
        let mut custom_provider = None;
        let provider = match map.get("provider").and_then(Value::as_str) {
            Some("openrouter") => Some(ProviderKind::OpenRouter),
            Some("ollama") => Some(ProviderKind::Ollama),
            Some("zai") => Some(ProviderKind::Zai),
            Some("chatgpt") => Some(ProviderKind::ChatGpt),
            Some("kimi") => Some(ProviderKind::Kimi),
            Some("deepseek") => Some(ProviderKind::DeepSeek),
            Some("qwen") => Some(ProviderKind::Qwen),
            Some("llamacpp") => Some(ProviderKind::LlamaCpp),
            // #275: one of the user's own endpoints.
            Some(name) if providers.as_ref().is_some_and(|p| p.contains_key(name)) => {
                custom_provider = Some(name.to_string());
                Some(ProviderKind::Custom)
            }
            // #276: after the user's own endpoints, so one they named "anthropic" before this provider existed keeps
            // working.
            Some("anthropic") => Some(ProviderKind::Anthropic),
            _ => None, // a provider Marv no longer has (or an endpoint taken out of "providers") is dropped, so setup opens
        };
        let base_url = string("baseUrl", &mut problems);
        if let Some(url) = &base_url
            && !(url.contains("://") && url.split("://").next().is_some_and(|s| !s.is_empty()))
        {
            problems.push("baseUrl: expected a URL".into());
        }
        let context_length = match map.get("contextLength") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64() {
                Some(n) if n >= 2048 => Some(n),
                _ => {
                    problems.push("contextLength: expected a whole number of at least 2048".into());
                    None
                }
            },
        };
        let reasoning_effort = match map.get("reasoningEffort") {
            None | Some(Value::Null) => None,
            Some(v) if v.as_str() == Some("default") => Some(None),
            Some(v) => match v.as_str().and_then(marv_provider::ReasoningEffort::parse) {
                Some(effort) => Some(Some(effort)),
                None => {
                    problems.push(format!(
                        "reasoningEffort: expected one of {}, or default",
                        marv_provider::ReasoningEffort::NAMES.join(", ")
                    ));
                    None
                }
            },
        };
        let compact_tokens = match map.get("compactTokens") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(false)) => Some(0),
            Some(v) => match v.as_u64() {
                Some(n) if n == 0 || n >= MIN_COMPACT_TOKENS => Some(n),
                _ => {
                    problems.push(format!(
                        "compactTokens: expected a whole number of at least {MIN_COMPACT_TOKENS}, or 0 or false (off)"
                    ));
                    None
                }
            },
        };
        let compaction = match map.get("compaction") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_str().and_then(marv_agent::compact::Version::parse) {
                Some(version) => Some(version),
                None => {
                    problems.push("compaction: expected v1 or v2".into());
                    None
                }
            },
        };
        let approve_sandboxed = match map.get("approveSandboxed") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_str() {
                Some("auto") => Some(true),
                Some("ask") => Some(false),
                _ => {
                    problems.push("approveSandboxed: expected auto or ask".into());
                    None
                }
            },
        };
        let compact_tail_tokens = match map.get("compactTailTokens") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64() {
                Some(n) => Some(n),
                None => {
                    problems.push("compactTailTokens: expected a whole number of tokens (0: no tail)".into());
                    None
                }
            },
        };
        let answer_checkpoint = match map.get("answerCheckpoint") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64().filter(|n| *n <= u64::from(u32::MAX)) {
                Some(n) => Some(n as u32),
                None => {
                    problems.push("answerCheckpoint: expected a whole number of tool calls (0: never)".into());
                    None
                }
            },
        };
        let secrets = match map.get("secrets") {
            None | Some(Value::Null) => None,
            Some(Value::Object(entries)) => {
                let mut out = BTreeMap::new();
                for (name, value) in entries {
                    match value.as_str().map(str::trim) {
                        _ if !marv_tools::secrets::valid_name(name) => problems.push(format!(
                            "secrets.{name}: a secret's name is upper-case letters, digits and _, starting with a letter (e.g. FLY_TOKEN)"
                        )),
                        Some(v) if !v.is_empty() && v != "command:" && v != "env:" => {
                            out.insert(name.clone(), v.to_string());
                        }
                        _ => problems.push(format!(
                            "secrets.{name}: expected \"command:<a command that prints it>\", \"env:<VARIABLE>\" or the value"
                        )),
                    }
                }
                Some(out)
            }
            Some(_) => {
                problems.push("secrets: expected an object, like {\"FLY_TOKEN\": \"command:pass show fly/token\"}".into());
                None
            }
        };
        let databases = match map.get("databases") {
            None | Some(Value::Null) => None,
            Some(v) => match marv_tools::db::config::parse(v, false) {
                Ok(_) => Some(v.clone()),
                Err(found) => {
                    problems.extend(found.into_iter().map(|p| format!("databases.{p}")));
                    None
                }
            },
        };
        let mcp_tools = match map.get("mcpTools") {
            None | Some(Value::Null) => None,
            Some(v) => match serde_json::from_value::<McpToolsSetting>(v.clone()) {
                Ok(s) => Some(s),
                Err(_) => {
                    problems.push("mcpTools: expected auto, deferred or eager".into());
                    None
                }
            },
        };
        let max_steps = match map.get("maxSteps") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s == "off" => Some(MaxStepsSetting::Off),
            // 1 is useless (it would ask after every step), so the floor is 2.
            Some(v) => match v.as_u64() {
                Some(1) => {
                    problems.push("maxSteps: too small: the smallest interval is 2".into());
                    None
                }
                Some(n) if n <= u32::MAX as u64 => Some(MaxStepsSetting::Every(n as u32)),
                _ => {
                    problems.push("maxSteps: expected a whole number of at least 0, or \"off\"".into());
                    None
                }
            },
        };
        let formatter = match map.get("formatter") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(false)) => Some(FormatterSetting::Off),
            Some(Value::Bool(true)) => Some(FormatterSetting::Auto),
            Some(Value::Object(entries)) => {
                let mut commands = BTreeMap::new();
                for (ext, command) in entries {
                    match command.as_str().filter(|c| !c.is_empty()) {
                        Some(command) => {
                            commands.insert(ext.to_lowercase(), command.to_string());
                        }
                        None => problems.push(format!("formatter.{ext}: expected a non-empty command string")),
                    }
                }
                Some(FormatterSetting::Custom(commands))
            }
            Some(_) => {
                problems.push("formatter: expected false, true, or an object of extension to command".into());
                None
            }
        };
        // `"mesh": {"wake": true, "radio": true}`: the mesh's settings, one object.
        let (mesh_wake, mesh_radio) = match map.get("mesh") {
            None | Some(Value::Null) => (None, None),
            Some(Value::Object(mesh)) => {
                let wake = match mesh.get("wake") {
                    None | Some(Value::Null) => None,
                    Some(Value::Bool(b)) => Some(*b),
                    Some(_) => {
                        problems.push("mesh.wake: expected a boolean".into());
                        None
                    }
                };
                let radio = RadioSetting::from_value(mesh.get("radio").unwrap_or(&Value::Null))
                    .map_err(|e| problems.push(e))
                    .ok()
                    .flatten();
                (wake, radio)
            }
            Some(_) => {
                problems.push("mesh: expected an object, like {\"wake\": true}".into());
                (None, None)
            }
        };
        // `"herdr": {"peers": 4}`: the Herdr door's settings (#74).
        let herdr_peers = match map.get("herdr") {
            None | Some(Value::Null) => None,
            Some(Value::Object(herdr)) => {
                if let Some(key) = herdr.keys().find(|k| k.as_str() != "peers") {
                    problems.push(format!("herdr: unknown key \"{key}\" (only \"peers\")"));
                }
                match herdr.get("peers") {
                    None | Some(Value::Null) => None,
                    Some(v) => match v.as_u64().filter(|n| *n <= u64::from(MAX_HERDR_PEERS)) {
                        Some(n) => Some(n as u32),
                        None => {
                            problems.push(format!("herdr.peers: expected a whole number from 0 to {MAX_HERDR_PEERS}"));
                            None
                        }
                    },
                }
            }
            Some(_) => {
                problems.push("herdr: expected an object, like {\"peers\": 4}".into());
                None
            }
        };
        let diagnostics = DiagnosticsSetting::from_value(map.get("diagnostics").unwrap_or(&Value::Null))
            .map_err(|e| problems.push(e))
            .ok()
            .flatten();
        let web_search = WebSearchSetting::from_value(map.get("webSearch").unwrap_or(&Value::Null))
            .map_err(|e| problems.extend(e))
            .ok()
            .flatten();
        let notify = crate::notify::NotifySettings::from_value(map.get("notify").unwrap_or(&Value::Null))
            .map_err(|e| problems.extend(e))
            .ok()
            .flatten();
        let images = match map.get("images") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_str().and_then(crate::images::ImagesSetting::parse) {
                Some(setting) => Some(setting),
                None => {
                    problems.push("images: expected \"auto\" or \"describe\"".into());
                    None
                }
            },
        };
        let hooks = match map.get("hooks") {
            None | Some(Value::Null) => None,
            Some(v) => crate::hooks::Hooks::from_value(v).map_err(|e| problems.push(e)).ok(),
        };
        let status_line = match map.get("statusLine") {
            None | Some(Value::Null) => None,
            Some(v) => crate::statusline::StatusLine::from_value(v).map_err(|e| problems.push(e)).ok(),
        };
        let config = Self {
            provider,
            custom_provider,
            providers,
            llama_cpp,
            model: string("model", &mut problems),
            api_key: string("apiKey", &mut problems),
            zai_api_key: string("zaiApiKey", &mut problems),
            kimi_api_key: string("kimiApiKey", &mut problems),
            deepseek_api_key: string("deepseekApiKey", &mut problems),
            qwen_api_key: string("qwenApiKey", &mut problems),
            anthropic_api_key: string("anthropicApiKey", &mut problems),
            base_url,
            thinking: boolean("thinking", &mut problems),
            reasoning_effort,
            context_length,
            compact_tokens,
            compaction,
            compact_tail_tokens,
            sandbox: boolean("sandbox", &mut problems),
            yolo: boolean("yolo", &mut problems),
            approve_sandboxed,
            trajectories: boolean("trajectories", &mut problems),
            diagnostics,
            checks: boolean("checks", &mut problems),
            checkpoints: boolean("checkpoints", &mut problems),
            hooks,
            status_line,
            suggestions: boolean("suggestions", &mut problems),
            update_check: boolean("updateCheck", &mut problems),
            mcp_tools,
            max_steps,
            formatter,
            approve: string_list("approve", &mut problems),
            writable: string_list("writable", &mut problems),
            mesh_wake,
            mesh_radio,
            herdr_peers,
            brave_api_key: string("braveApiKey", &mut problems),
            tavily_api_key: string("tavilyApiKey", &mut problems),
            web_search,
            notify,
            style: string("style", &mut problems),
            image_model: string("imageModel", &mut problems),
            images,
            answer_checkpoint,
            secrets,
            databases,
        };
        if problems.is_empty() { Ok(config) } else { Err(problems.join("\n")) }
    }

    /// As saved: Marv's key names, absent fields left out.
    /// Every key [`FileConfig::to_value`] writes (a test compares them): any other is left as it is in the file.
    const KEYS: &[&str] = &[
        "provider",
        "model",
        "apiKey",
        "zaiApiKey",
        "kimiApiKey",
        "deepseekApiKey",
        "qwenApiKey",
        "anthropicApiKey",
        "baseUrl",
        "thinking",
        "reasoningEffort",
        "contextLength",
        "compactTokens",
        "compaction",
        "compactTailTokens",
        "sandbox",
        "yolo",
        "approveSandboxed",
        "trajectories",
        "diagnostics",
        "checks",
        "checkpoints",
        "hooks",
        "statusLine",
        "suggestions",
        "updateCheck",
        "mcpTools",
        "approve",
        "writable",
        "maxSteps",
        "formatter",
        "mesh",
        "herdr",
        "style",
        "imageModel",
        "images",
        "answerCheckpoint",
        "secrets",
        "databases",
        "providers",
        "llamaCpp",
        "braveApiKey",
        "tavilyApiKey",
        "webSearch",
        "notify",
    ];

    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        let mut put = |k: &str, v: Option<Value>| {
            if let Some(v) = v {
                map.insert(k.into(), v);
            }
        };
        put(
            "provider",
            match self.provider {
                Some(ProviderKind::Custom) => self.custom_provider.clone().map(Value::from),
                other => other.map(|p| Value::from(p.id())),
            },
        );
        put("model", self.model.clone().map(Value::from));
        put("apiKey", self.api_key.clone().map(Value::from));
        put("zaiApiKey", self.zai_api_key.clone().map(Value::from));
        put("kimiApiKey", self.kimi_api_key.clone().map(Value::from));
        put("deepseekApiKey", self.deepseek_api_key.clone().map(Value::from));
        put("qwenApiKey", self.qwen_api_key.clone().map(Value::from));
        put("anthropicApiKey", self.anthropic_api_key.clone().map(Value::from));
        put("baseUrl", self.base_url.clone().map(Value::from));
        put("thinking", self.thinking.map(Value::from));
        put("reasoningEffort", self.reasoning_effort.map(|e| Value::from(e.map_or("default", |e| e.as_str()))));
        put("contextLength", self.context_length.map(Value::from));
        put("compactTokens", self.compact_tokens.map(Value::from));
        put("compaction", self.compaction.map(|v| Value::from(v.as_str())));
        put("compactTailTokens", self.compact_tail_tokens.map(Value::from));
        put("sandbox", self.sandbox.map(Value::from));
        put("yolo", self.yolo.map(Value::from));
        put("approveSandboxed", self.approve_sandboxed.map(|auto| Value::from(if auto { "auto" } else { "ask" })));
        put("trajectories", self.trajectories.map(Value::from));
        put("diagnostics", self.diagnostics.map(DiagnosticsSetting::to_value));
        put("checks", self.checks.map(Value::from));
        put("checkpoints", self.checkpoints.map(Value::from));
        put("hooks", self.hooks.as_ref().map(crate::hooks::Hooks::to_value));
        put("statusLine", self.status_line.as_ref().map(crate::statusline::StatusLine::to_value));
        put("suggestions", self.suggestions.map(Value::from));
        put("updateCheck", self.update_check.map(Value::from));
        put("mcpTools", self.mcp_tools.and_then(|m| serde_json::to_value(m).ok()));
        put("approve", self.approve.clone().map(Value::from));
        put("writable", self.writable.clone().map(Value::from));
        put(
            "maxSteps",
            self.max_steps.map(|m| match m {
                MaxStepsSetting::Off => Value::from("off"),
                MaxStepsSetting::Every(n) => Value::from(n),
            }),
        );
        put(
            "formatter",
            self.formatter.as_ref().map(|f| match f {
                FormatterSetting::Off => Value::from(false),
                FormatterSetting::Auto => Value::from(true),
                FormatterSetting::Custom(commands) => serde_json::to_value(commands).unwrap_or(Value::Null),
            }),
        );
        let mut mesh = Map::new();
        if let Some(wake) = self.mesh_wake {
            mesh.insert("wake".into(), Value::from(wake));
        }
        if let Some(radio) = self.mesh_radio {
            mesh.insert("radio".into(), radio.to_value());
        }
        put("mesh", (!mesh.is_empty()).then_some(Value::Object(mesh)));
        put("herdr", self.herdr_peers.map(|n| serde_json::json!({"peers": n})));
        put("style", self.style.clone().map(Value::from));
        put("imageModel", self.image_model.clone().map(Value::from));
        put("images", self.images.map(|i| Value::from(i.as_str())));
        put("answerCheckpoint", self.answer_checkpoint.map(Value::from));
        put(
            "secrets",
            self.secrets.as_ref().map(|s| Value::Object(s.iter().map(|(k, v)| (k.clone(), Value::from(v.clone()))).collect())),
        );
        put("databases", self.databases.clone());
        put("providers", self.providers.as_ref().map(crate::providers::to_value));
        put("llamaCpp", self.llama_cpp.as_ref().map(crate::local_model::LlamaCppSetting::to_value));
        put("braveApiKey", self.brave_api_key.clone().map(Value::from));
        put("tavilyApiKey", self.tavily_api_key.clone().map(Value::from));
        put("webSearch", self.web_search.as_ref().map(WebSearchSetting::to_value));
        put("notify", self.notify.as_ref().map(crate::notify::NotifySettings::to_value));
        Value::Object(map)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    Env,
    File,
}

/// What the app actually runs with, after env overrides are applied.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub provider: ProviderKind,
    pub model: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub api_key_source: Option<KeySource>,
    pub thinking: bool,
    /// `reasoningEffort` (#143); `None`: the model's own default.
    pub reasoning_effort: Option<marv_provider::ReasoningEffort>,
    pub context_length: u64,
    /// `compactTokens` (#140): compact at this many tokens of context (or at 85% of the window if sooner); `None`: off.
    pub compact_tokens: Option<u64>,
    /// `compaction` (#63): v1 (default) or v2.
    pub compaction: marv_agent::compact::Version,
    /// `compactTailTokens` (#63); `None`: the default, `min(15k, 15% of the threshold)`.
    pub compact_tail_tokens: Option<u64>,
    pub sandbox: bool,
    pub yolo: bool,
    /// `approveSandboxed`: a sandboxed command without network runs without asking (default, unless the file sets `yolo`
    /// to `false`, or `MARV_YOLO=off`); `false`: it asks.
    pub approve_sandboxed: bool,
    pub trajectories: bool,
    /// Which languages' checkers run after the model's edits (#187).
    pub diagnostics: Diagnostics,
    pub checks: bool,
    pub checkpoints: bool,
    pub suggestions: bool,
    /// `updateCheck`: on unless the file turns it off (the environment's opt-outs are marv-cli's `update::enabled`).
    pub update_check: bool,
    pub mcp_tools: McpToolsSetting,
    /// 0 never asks; 1 can't happen. Subagents' own hard limit (50) is not touched by 0.
    pub max_steps: u32,
    /// The formatter the edit tools run after a change (#67). On (detect) unless the file turned it off or
    /// configured it.
    pub formatter: FormatterSetting,
    /// Pre-approved scopes (#98), the `--approve` names the config listed. Empty: nothing pre-approved.
    pub approve: Vec<String>,
    /// Extra writable sandbox folders (#98), as the config wrote them (`~` still to expand).
    pub writable: Vec<String>,
    /// `mesh.wake` (#78): off unless the file turns it on.
    pub mesh_wake: bool,
    /// `mesh.radio` (#124): off unless the user's own file turns it on. No environment variable or flag reaches it.
    pub mesh_radio: bool,
    /// `herdr.peers` (#74): the panes the Herdr door may open per session.
    pub herdr_peers: u32,
    /// `style` (#310): the output style sessions start with; `None`: `default`.
    pub style: Option<String>,
    /// `imageModel` (#175); `None`: no reader model.
    pub image_model: Option<String>,
    /// `images` (#175): who sees an attached image.
    pub images: crate::images::ImagesSetting,
    /// `answerCheckpoint` (#289) when the file sets it; 0: off. Unset, each front end picks its own: the TUI
    /// `marv_agent::agent::DEFAULT_ANSWER_CHECKPOINT` (a person is waiting for the answer), `marv -p` off (unattended
    /// runs such as Terminal-Bench are often all bash, where an "answer now" nudge would mislead).
    pub answer_checkpoint: Option<u32>,
    /// #159: the ChatGPT sign-in's token file, `chatgpt.json` in the config folder (`MARV_CONFIG_DIR`, else
    /// `$HOME/.marv`); `None` when the environment names neither.
    pub auth_file: Option<PathBuf>,
    /// Whether the radio's presence carries the conversation's title (`{"radio": {"titles": false}}` turns it off).
    pub radio_titles: bool,
    /// #275: the custom provider, resolved (its key read); `None` for a built-in one.
    pub endpoint: Option<Arc<marv_provider::endpoint::Endpoint>>,
    /// #302: where web_search sends a query ([`web_search_settings`]).
    pub web_search: marv_tools::web::search::SearchSettings,
    /// #324: the user's notification sinks, from their own file only; `None`: no notifications (and no `notify` tool).
    pub notify: Option<crate::notify::NotifySettings>,
}

impl Config {
    /// The provider part, for `marv_provider::create_provider` and `ConfigFactory`.
    pub fn provider_config(&self) -> ProviderConfig {
        ProviderConfig {
            provider: self.provider,
            model: self.model.clone(),
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            context_length: self.context_length,
            thinking: self.thinking,
            reasoning_effort: self.reasoning_effort,
            auth_file: (self.provider == ProviderKind::ChatGpt).then(|| self.auth_file.clone()).flatten(),
            endpoint: self.endpoint.clone(),
        }
    }
}

/// `~/.marv`, or `MARV_CONFIG_DIR` from the **real** environment (never a project file).
pub fn default_config_dir(env: &Env, home: &Path) -> PathBuf {
    env.get("MARV_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| home.join(".marv"))
}

/// `MARV_MAX_STEPS`, like `MARV_MODEL`: an env var beats the saved file, so an orchestrator can start workers that
/// never stop without editing anyone's config. "off" (any case) and "0" are 0; anything unparsable, negative or 1 is
/// ignored (the file value, or the default, stands).
pub fn max_steps_from_env(value: Option<&str>, fallback: u32) -> u32 {
    let Some(text) = value.map(str::trim).filter(|t| !t.is_empty()) else {
        return fallback;
    };
    if text.eq_ignore_ascii_case("off") {
        return 0;
    }
    match text.parse::<u32>() {
        Ok(1) | Err(_) => fallback,
        Ok(n) => n,
    }
}

/// `MARV_DEBUG_RAW` (#90): debug recording for a turn. On, the providers collect the raw
/// response payloads (the trajectory's `request` records carry them as `rawResponse`) — for
/// diagnosing a turn that ended on something the loop may have misparsed. Off by default;
/// "off" (any case) and "0" turn it back off.
pub fn debug_raw() -> bool {
    debug_raw_from(std::env::var("MARV_DEBUG_RAW").ok().as_deref())
}

/// The `MARV_DEBUG_RAW` value's meaning (testable).
pub fn debug_raw_from(value: Option<&str>) -> bool {
    let Some(text) = value.map(str::trim).filter(|t| !t.is_empty()) else {
        return false;
    };
    !text.eq_ignore_ascii_case("off") && text != "0"
}

/// `OLLAMA_HOST` is Ollama's own setting ("127.0.0.1:11434" or a full URL); honor it.
pub fn ollama_url(host: Option<&str>) -> String {
    let Some(host) = host.filter(|h| !h.trim().is_empty()) else {
        return preset(ProviderKind::Ollama).base_url.into();
    };
    let url =
        if host.starts_with("http://") || host.starts_with("https://") { host.to_string() } else { format!("http://{host}") };
    url.trim_end_matches('/').to_string()
}

pub fn resolve_config(file: Option<&FileConfig>, env: &Env) -> Config {
    // #278: `marv --local-model <gguf>` (or `MARV_LOCAL_MODEL`): llama.cpp with that file, for this run only.
    let local_model = env.get("MARV_LOCAL_MODEL").map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
    let provider = if local_model.is_some() {
        ProviderKind::LlamaCpp
    } else {
        file.and_then(|f| f.provider).unwrap_or(ProviderKind::OpenRouter)
    };
    let preset = preset(provider);
    // #275: the chosen endpoint, from the user's own file only (there is no project layer).
    let custom = (provider == ProviderKind::Custom)
        .then(|| {
            let file = file?;
            let name = file.custom_provider.as_deref()?;
            Some((name, file.providers.as_ref()?.get(name)?))
        })
        .flatten();
    let endpoint = custom.map(|(name, entry)| Arc::new(crate::providers::endpoint(name, entry, env)));
    let model = local_model
        .or_else(|| env.get("MARV_MODEL").map(|m| m.trim().to_string()).filter(|m| !m.is_empty()))
        .or_else(|| file.and_then(|f| f.model.clone()))
        .or_else(|| custom.and_then(|(_, entry)| entry.models.first().cloned()))
        .unwrap_or_else(|| preset.default_model.into());
    let context_length = file.and_then(|f| f.context_length).unwrap_or(DEFAULT_CONTEXT_LENGTH);
    // #278: its server is started here the first time (once per model and settings, per process); it loads while
    // the session starts, and each request waits for it.
    let endpoint = endpoint.or_else(|| {
        (provider == ProviderKind::LlamaCpp && !model.is_empty())
            .then(|| Arc::new(crate::local_model::endpoint(&model, file.and_then(|f| f.llama_cpp.as_ref()), context_length, env)))
    });
    let env_key = preset.key_env.and_then(|k| env.get(k)).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    // #159: only this provider's own key, from its own variable or field: never another vendor's.
    let api_key = if preset.key_env.is_some() {
        env_key.clone().or_else(|| file.and_then(|f| f.key_for(provider)).map(str::to_string))
    } else {
        None
    };
    let file_steps = match file.and_then(|f| f.max_steps) {
        Some(MaxStepsSetting::Off) => 0,
        Some(MaxStepsSetting::Every(n)) => n,
        None => DEFAULT_MAX_STEPS,
    };
    Config {
        provider,
        model,
        // A custom provider's URL is its entry's: a saved `baseUrl` was for a built-in one.
        base_url: file
            .and_then(|f| f.base_url.clone())
            .filter(|_| custom.is_none() && provider != ProviderKind::LlamaCpp)
            .unwrap_or_else(|| match provider {
                ProviderKind::Ollama => ollama_url(env.get("OLLAMA_HOST").map(String::as_str)),
                ProviderKind::OpenRouter
                | ProviderKind::Zai
                | ProviderKind::ChatGpt
                | ProviderKind::Kimi
                | ProviderKind::DeepSeek
                | ProviderKind::Qwen
                | ProviderKind::Anthropic => preset.base_url.into(),
                ProviderKind::Custom => custom.map(|(_, entry)| entry.base_url.clone()).unwrap_or_default(),
                ProviderKind::LlamaCpp => endpoint.as_ref().map(|e| e.base_url.clone()).unwrap_or_default(),
            }),
        api_key_source: if env_key.is_some() {
            Some(KeySource::Env)
        } else if api_key.is_some() {
            Some(KeySource::File)
        } else {
            None
        },
        api_key,
        // On by default (0.15.0): a model whose reasoning is optional reasons unless `/think off` or `"thinking": false`.
        thinking: file.and_then(|f| f.thinking).unwrap_or(true),
        reasoning_effort: file.and_then(|f| f.reasoning_effort).unwrap_or(DEFAULT_REASONING_EFFORT),
        context_length,
        compact_tokens: match (eval_compact_tokens(env), file.and_then(|f| f.compact_tokens)) {
            (Some(n), _) => Some(n),
            (None, Some(0)) => None,
            (None, Some(n)) => Some(n),
            (None, None) => DEFAULT_COMPACT_TOKENS,
        },
        compaction: file.and_then(|f| f.compaction).unwrap_or_default(),
        compact_tail_tokens: file.and_then(|f| f.compact_tail_tokens),
        sandbox: file.and_then(|f| f.sandbox).unwrap_or(true),
        // `MARV_YOLO=off` holds yolo off for this process whatever the file says (#74: how the Herdr door starts a Marv
        // that may have no more than the session that spawned it). It can only turn yolo off, never on.
        yolo: file.and_then(|f| f.yolo).unwrap_or(true) && !yolo_held_off(env.get("MARV_YOLO").map(String::as_str)),
        // Auto unless the file says otherwise: `approveSandboxed` itself wins; else an explicit `yolo: false` (a person who
        // turned yolo off wants to be asked, and mustn't be upgraded silently) keeps asking. `MARV_YOLO=off` holds it
        // off like yolo: a Marv a parent spawned never runs more unasked than its parent.
        approve_sandboxed: file.and_then(|f| f.approve_sandboxed).unwrap_or(file.is_none_or(|f| f.yolo != Some(false)))
            && !yolo_held_off(env.get("MARV_YOLO").map(String::as_str)),
        trajectories: file.and_then(|f| f.trajectories).unwrap_or(true),
        diagnostics: file.and_then(|f| f.diagnostics).map_or(Diagnostics::ON, DiagnosticsSetting::resolve),
        checks: file.and_then(|f| f.checks).unwrap_or(true),
        checkpoints: file.and_then(|f| f.checkpoints).unwrap_or(true),
        suggestions: file.and_then(|f| f.suggestions).unwrap_or(true),
        update_check: file.and_then(|f| f.update_check).unwrap_or(true),
        mcp_tools: file.and_then(|f| f.mcp_tools).unwrap_or_default(),
        max_steps: max_steps_from_env(env.get("MARV_MAX_STEPS").map(String::as_str), file_steps),
        formatter: file.and_then(|f| f.formatter.clone()).unwrap_or(FormatterSetting::Auto),
        approve: file.and_then(|f| f.approve.clone()).unwrap_or_default(),
        writable: file.and_then(|f| f.writable.clone()).unwrap_or_default(),
        mesh_wake: file.and_then(|f| f.mesh_wake).unwrap_or(false),
        mesh_radio: file.and_then(|f| f.mesh_radio).is_some_and(|r| r.on),
        radio_titles: file.and_then(|f| f.mesh_radio).is_none_or(|r| r.titles),
        herdr_peers: file.and_then(|f| f.herdr_peers).unwrap_or(DEFAULT_HERDR_PEERS),
        style: file.and_then(|f| f.style.clone()).filter(|s| !s.trim().is_empty()),
        image_model: file.and_then(|f| f.image_model.clone()).filter(|m| !m.trim().is_empty()),
        images: file.and_then(|f| f.images).unwrap_or_default(),
        answer_checkpoint: file.and_then(|f| f.answer_checkpoint),
        auth_file: env
            .get("MARV_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| env.get("HOME").map(|home| Path::new(home).join(".marv")))
            .map(|dir| dir.join(marv_provider::chatgpt::AUTH_FILE)),
        endpoint,
        web_search: web_search_settings(file, env),
        notify: file.and_then(|f| f.notify.clone()).filter(crate::notify::NotifySettings::has_sinks),
    }
}

/// First run, no provider chosen, a provider that needs a key we don't have, or no model picked yet.
pub fn needs_setup(file: Option<&FileConfig>, config: &Config) -> bool {
    if file.and_then(|f| f.provider).is_none() || config.model.is_empty() {
        return true;
    }
    // #159: ChatGPT needs a saved sign-in that allows plan usage.
    if config.provider == ProviderKind::ChatGpt {
        return !config
            .auth_file
            .as_ref()
            .is_some_and(|path| marv_provider::chatgpt::AuthStore { path: path.clone() }.signed_in());
    }
    preset(config.provider).key_env.is_some() && config.api_key.is_none()
}

/// Marv's own configured secrets, for the tool-result redaction (docs/SECURITY.md, "Marv's own secrets never come back
/// in a tool result"): every built-in provider's saved key and its environment variable, each custom provider's key
/// (written in the entry, or the `env:` variable it names), and what `config` resolved (the current provider's key,
/// a custom provider's key read by its `command:`, its headers' values), and web_search's keys (#302). Values too
/// short to be keys are dropped by [`marv_core::Secrets`].
pub fn configured_secrets(file: Option<&FileConfig>, env: &Env, config: Option<&Config>) -> Vec<String> {
    const KINDS: [ProviderKind; 6] = [
        ProviderKind::OpenRouter,
        ProviderKind::Zai,
        ProviderKind::Kimi,
        ProviderKind::DeepSeek,
        ProviderKind::Qwen,
        ProviderKind::Anthropic,
    ];
    let mut out: Vec<String> = Vec::new();
    for kind in KINDS {
        out.extend(file.and_then(|f| f.key_for(kind)).map(str::to_string));
        out.extend(preset(kind).key_env.and_then(|name| env.get(name)).cloned());
    }
    for custom in file.and_then(|f| f.providers.as_ref()).into_iter().flat_map(|p| p.values()) {
        match custom.key.as_deref() {
            Some(key) if key.starts_with("command:") => {}
            Some(key) => out.extend(key.strip_prefix("env:").map_or(Some(key.to_string()), |var| env.get(var).cloned())),
            None => {}
        }
        out.extend(custom.headers.iter().map(|(_, value)| value.clone()));
    }
    // The db tool's passwords (#329), written in the entry or the `env:` variable it names.
    for entry in file
        .and_then(|f| f.databases.as_ref())
        .and_then(|v| marv_tools::db::config::parse(v, false).ok())
        .into_iter()
        .flat_map(|d| d.into_values())
    {
        match entry.password.as_deref() {
            Some(p) if p.starts_with("command:") => {}
            Some(p) => out.extend(p.strip_prefix("env:").map_or(Some(p.to_string()), |var| env.get(var.trim()).cloned())),
            None => {}
        }
    }
    // web_search's keys (#302), the file's and the environment's both.
    out.extend(file.and_then(|f| f.brave_api_key.clone()));
    out.extend(file.and_then(|f| f.tavily_api_key.clone()));
    out.extend(["BRAVE_API_KEY", "TAVILY_API_KEY"].iter().filter_map(|var| env.get(*var).cloned()));
    if let Some(config) = config {
        out.extend(config.api_key.clone());
        if let Some(endpoint) = &config.endpoint {
            out.extend(endpoint.api_key.clone());
            out.extend(endpoint.headers.iter().map(|(_, value)| value.clone()));
        }
    }
    out
}

/// The session's store of the person's secrets (#328, `marv_tools::secrets`): the `"secrets"` of `file` (the user's
/// own config, never a project's: there's no project layer), the `MARV_SECRET_<NAME>` variables of `env` (Marv's
/// own environment), and how a config entry or a command the person typed is read: as a custom provider's key is
/// (`env:` from `env`; `command:` on the host with the host door's environment, uncached, 30 s at most).
pub fn user_secrets(file: Option<&FileConfig>, env: &Env) -> Arc<marv_tools::secrets::SecretStore> {
    let configured = file.and_then(|f| f.secrets.clone()).unwrap_or_default();
    let lookup = env.clone();
    let resolve: Arc<marv_tools::secrets::ResolveSecret> = Arc::new(move |spec: &str| {
        crate::providers::resolve_key("the secret", spec, &lookup, &crate::providers::run_key_command)
    });
    Arc::new(marv_tools::secrets::SecretStore::new(configured, env, Some(resolve)))
}

/// The db tool's connections from the user's own file (#329): none without one.
pub fn databases(file: Option<&FileConfig>) -> Arc<marv_tools::db::config::Databases> {
    let entries = file.and_then(|f| f.databases.as_ref()).and_then(|v| marv_tools::db::config::parse(v, false).ok());
    Arc::new(marv_tools::db::config::Databases(entries.unwrap_or_default()))
}

/// The key a provider option carries (an SDK caller's, or `marv -p`'s resolved one), for the same redaction.
pub fn provider_option_secrets(option: &ProviderOption) -> Vec<String> {
    match option {
        ProviderOption::OpenRouter { api_key, .. }
        | ProviderOption::Zai { api_key, .. }
        | ProviderOption::Kimi { api_key, .. }
        | ProviderOption::DeepSeek { api_key, .. }
        | ProviderOption::Qwen { api_key, .. }
        | ProviderOption::Anthropic { api_key, .. } => vec![api_key.clone()],
        ProviderOption::Endpoint { endpoint, .. } => {
            endpoint.api_key.iter().cloned().chain(endpoint.headers.iter().map(|(_, v)| v.clone())).collect()
        }
        ProviderOption::Ollama { .. } | ProviderOption::ChatGpt { .. } | ProviderOption::Custom(_) => Vec::new(),
    }
}

/// The tokens in MCP servers' configs, for the same redaction: a stdio server's environment values whose names look
/// secret (`marv_sandbox::host_env::secret_variable`: `GITHUB_TOKEN`, `API_KEY`…), and an HTTP server's header values whose
/// names do, or `Authorization` (its credential too, without the scheme: `Bearer <token>`), and its OAuth client
/// secret.
pub fn mcp_secrets(servers: &[marv_mcp::config::McpServerConfig]) -> Vec<String> {
    use marv_mcp::config::McpTransport;
    let mut out = Vec::new();
    for server in servers {
        match &server.transport {
            McpTransport::Stdio { env, .. } => {
                out.extend(env.iter().filter(|(k, v)| marv_sandbox::host_env::secret_variable(k, v)).map(|(_, v)| v.clone()));
            }
            McpTransport::Http { headers, oauth, .. } => {
                out.extend(oauth.as_ref().and_then(|o| o.client_secret.clone()));
                for (name, value) in headers {
                    let variable = name.to_ascii_uppercase().replace('-', "_");
                    if variable == "AUTHORIZATION" || marv_sandbox::host_env::secret_variable(&variable, value) {
                        out.push(value.clone());
                        out.extend(value.split_once(' ').map(|(_, credential)| credential.to_string()));
                    }
                }
            }
        }
    }
    out
}

/// `sk-or-v1-abc…wxyz`: enough to recognise a key without revealing it.
pub fn mask_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() > 16 {
        format!("{}…{}", chars[..10].iter().collect::<String>(), chars[chars.len() - 4..].iter().collect::<String>())
    } else {
        "****".into()
    }
}

/// `~/.marv/config.json`.
pub struct ConfigStore {
    pub path: PathBuf,
}

impl ConfigStore {
    pub fn new(dir: &Path) -> Self {
        Self { path: dir.join("config.json") }
    }

    /// `None` on first run (no file yet). A broken file is a [`ConfigError`] naming it.
    pub fn load(&self) -> Result<Option<FileConfig>, ConfigError> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(ConfigError(format!("{} can't be read ({e}).", self.path.display())));
            }
        };
        let raw: Value =
            serde_json::from_str(&text).map_err(|_| ConfigError(format!("{} is not valid JSON.", self.path.display())))?;
        FileConfig::from_value(&raw)
            .map(Some)
            .map_err(|why| ConfigError(format!("Invalid config in {}:\n{why}", self.path.display())))
    }

    /// The file can hold an API key, so only the current user may read it (0600 in a 0700 folder).
    pub fn save(&self, config: &FileConfig) -> std::io::Result<()> {
        let mut value = config.to_value();
        // Keys this Marv doesn't know stay (a newer Marv's setting, a typo the person will look for): changing the
        // model in /setup removed them.
        if let (Value::Object(new), Some(old)) = (&mut value, self.unknown_keys()) {
            new.extend(old);
        }
        let text = serde_json::to_string_pretty(&value).map_err(std::io::Error::other)? + "\n";
        // Whole or not at all: a crash mid-write left a cut-off file, and Marv didn't start. Where a link leads (a
        // dotfiles repository's file), so the link stays.
        let path = std::fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
        marv_fs::write_private_now(&path, &text)
    }

    /// The saved file's top-level keys that [`FileConfig`] doesn't read. None when there's no readable file.
    fn unknown_keys(&self) -> Option<Map<String, Value>> {
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&self.path).ok()?).ok()?;
        let Value::Object(raw) = raw else { return None };
        Some(raw.into_iter().filter(|(key, _)| !FileConfig::KEYS.contains(&key.as_str())).collect())
    }
}

/// Marv used to be called Ekko and kept its config in `~/.ekko`: copied once to `~/.marv`, privately. Only for the
/// default location. Returns whether it copied.
pub fn migrate_legacy_config(home: &Path) -> std::io::Result<bool> {
    let from = home.join(".ekko").join("config.json");
    let to = home.join(".marv").join("config.json");
    if to.exists() || !from.exists() {
        return Ok(false);
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(home.join(".marv"))?;
    std::fs::copy(&from, &to)?;
    std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o600))?;
    Ok(true)
}

/// The SDK's way to a provider factory (Marv's `providerFactory`). Environment variables are ignored on this path: a
/// library uses what it's given, and errors name the option to change (`SDK_HINTS`).
pub fn provider_factory(
    option: ProviderOption,
    thinking: bool,
    reasoning_effort: Option<marv_provider::ReasoningEffort>,
) -> Arc<dyn ProviderFactory> {
    let (file, env) = match option {
        ProviderOption::Custom(provider) => return Arc::new(CustomFactory::new(provider)),
        ProviderOption::Endpoint { kind, endpoint, model } => {
            let base = resolve_config(None, &Env::new());
            let base_url = endpoint.base_url.clone();
            return config_factory(Config {
                provider: kind,
                model,
                base_url,
                endpoint: Some(endpoint),
                thinking,
                reasoning_effort,
                ..base
            });
        }
        ProviderOption::OpenRouter { api_key, model, base_url } => (
            FileConfig {
                provider: Some(ProviderKind::OpenRouter),
                api_key: Some(api_key),
                model,
                base_url,
                ..FileConfig::default()
            },
            Env::new(),
        ),
        ProviderOption::Ollama { model, host, context_length } => (
            FileConfig { provider: Some(ProviderKind::Ollama), model: Some(model), context_length, ..FileConfig::default() },
            host.map(|h| Env::from([("OLLAMA_HOST".to_string(), h)])).unwrap_or_default(),
        ),
        ProviderOption::ChatGpt { model, auth_file } => {
            let file = FileConfig { provider: Some(ProviderKind::ChatGpt), model: Some(model), ..FileConfig::default() };
            let config =
                Config { thinking, reasoning_effort, auth_file: Some(auth_file), ..resolve_config(Some(&file), &Env::new()) };
            return config_factory(config);
        }
        ProviderOption::Zai { api_key, model, base_url } => (
            FileConfig {
                provider: Some(ProviderKind::Zai),
                zai_api_key: Some(api_key),
                model,
                base_url,
                ..FileConfig::default()
            },
            Env::new(),
        ),
        ProviderOption::Kimi { api_key, model, base_url } => (
            FileConfig {
                provider: Some(ProviderKind::Kimi),
                kimi_api_key: Some(api_key),
                model,
                base_url,
                ..FileConfig::default()
            },
            Env::new(),
        ),
        ProviderOption::DeepSeek { api_key, model, base_url } => (
            FileConfig {
                provider: Some(ProviderKind::DeepSeek),
                deepseek_api_key: Some(api_key),
                model,
                base_url,
                ..FileConfig::default()
            },
            Env::new(),
        ),
        ProviderOption::Qwen { api_key, model, base_url } => (
            FileConfig {
                provider: Some(ProviderKind::Qwen),
                qwen_api_key: Some(api_key),
                model,
                base_url,
                ..FileConfig::default()
            },
            Env::new(),
        ),
        ProviderOption::Anthropic { api_key, model } => (
            FileConfig {
                provider: Some(ProviderKind::Anthropic),
                anthropic_api_key: Some(api_key),
                model,
                ..FileConfig::default()
            },
            Env::new(),
        ),
    };
    config_factory(Config { thinking, reasoning_effort, ..resolve_config(Some(&file), &env) })
}

/// The SDK's factory for a resolved config.
fn config_factory(config: Config) -> Arc<dyn ProviderFactory> {
    Arc::new(ConfigFactory {
        config: config.provider_config(),
        make: Arc::new(|config, info| marv_provider::create_provider(config, info, Some(marv_provider::errors::SDK_HINTS))),
        // Marv's model lists need no key (OpenRouter's is public, Ollama's local, the plans' Marv's own tables).
        load: Arc::new(|kind, base_url| Box::pin(async move { marv_provider::models::list_models(kind, &base_url, None).await })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file() -> FileConfig {
        FileConfig {
            provider: Some(ProviderKind::OpenRouter),
            model: Some("z-ai/glm-5.3".into()),
            api_key: Some("sk-from-file".into()),
            ..FileConfig::default()
        }
    }
    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// Every configured key is a secret to redact: each built-in provider's saved key and variable, a custom provider's
    /// key (literal or `env:`), and what the config resolved. Fake keys only.
    #[test]
    fn configured_secrets_are_every_key_marv_was_given() {
        let file = FileConfig::from_value(&json!({
            "provider": "openrouter",
            "apiKey": "sk-or-v1-fake-file-key",
            "zaiApiKey": "zai-fake-file-key",
            "providers": {
                "lit": {"baseUrl": "https://x.example", "key": "lit-fake-key-123"},
                "var": {"baseUrl": "https://y.example", "key": "env:ACME_FAKE_KEY"},
                "cmd": {"baseUrl": "https://z.example", "key": "command:pass show x"}
            }
        }))
        .unwrap();
        let env = env(&[
            ("KIMI_API_KEY", "kimi-fake-env-key"),
            ("ANTHROPIC_API_KEY", "sk-ant-fake-env-key"),
            ("ACME_FAKE_KEY", "acme-fake-env-key"),
            ("PATH", "/usr/bin"),
        ]);
        let config = resolve_config(Some(&file), &env);
        let got = configured_secrets(Some(&file), &env, Some(&config));
        for key in [
            "sk-or-v1-fake-file-key",
            "zai-fake-file-key",
            "lit-fake-key-123",
            "acme-fake-env-key",
            "kimi-fake-env-key",
            "sk-ant-fake-env-key",
        ] {
            assert!(got.iter().any(|g| g == key), "{key} missing");
        }
        assert!(!got.iter().any(|g| g == "/usr/bin" || g.starts_with("command:")));
        assert!(configured_secrets(None, &Env::new(), None).is_empty());
    }

    /// #302: web_search's keys are secrets too, the file's and the environment's.
    #[test]
    fn web_search_keys_are_redacted_and_the_environment_beats_the_file() {
        let file = FileConfig::from_value(&json!({
            "braveApiKey": "brave-fake-file-key",
            "tavilyApiKey": "tvly-fake-file-key",
            "webSearch": {"provider": "searxng", "searxngUrl": "http://localhost:8888/"}
        }))
        .unwrap();
        assert_eq!(file.to_value()["webSearch"], json!({"provider": "searxng", "searxngUrl": "http://localhost:8888"}));
        assert_eq!(FileConfig::from_value(&file.to_value()).unwrap(), file, "saved as read");
        let env = env(&[("BRAVE_API_KEY", "brave-fake-env-key")]);
        let got = configured_secrets(Some(&file), &env, None);
        for key in ["brave-fake-file-key", "tvly-fake-file-key", "brave-fake-env-key"] {
            assert!(got.iter().any(|g| g == key), "{key} missing");
        }
        let settings = resolve_config(Some(&file), &env).web_search;
        assert_eq!(settings.brave_key.as_deref(), Some("brave-fake-env-key"));
        assert_eq!(settings.tavily_key.as_deref(), Some("tvly-fake-file-key"));
        assert_eq!(settings.provider, Some(marv_tools::web::search::Provider::Searxng));
        assert_eq!(settings.searxng_url.as_deref(), Some("http://localhost:8888"));
        let bad = FileConfig::from_value(&json!({"webSearch": {"provider": "google", "url": "x"}})).unwrap_err();
        assert!(bad.contains("webSearch.provider: unknown \"google\"") && bad.contains("unknown key \"url\""), "{bad}");
        assert!(FileConfig::from_value(&json!({"webSearch": {"searxngUrl": "localhost"}})).is_err());
    }

    /// MCP servers' tokens: secret-looking environment values and auth headers (with and without the scheme).
    #[test]
    fn mcp_secrets_are_the_servers_tokens() {
        let loaded = marv_mcp::config::parse_mcp_servers(
            &[
                ("s".into(), json!({"command": "srv", "env": {"GITHUB_TOKEN": "ghp-fake-token-1", "LOG_LEVEL": "debug"}})),
                (
                    "h".into(),
                    json!({"type": "http", "url": "https://mcp.example", "oauth": {"clientSecret": "fake-client-secret-4"}, "headers": {"Authorization": "Bearer fake-bearer-2", "X-Api-Key": "fake-api-key-3", "Accept": "json"}}),
                ),
            ],
            &Env::new(),
        );
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        let got = mcp_secrets(&loaded.servers);
        for key in ["ghp-fake-token-1", "Bearer fake-bearer-2", "fake-bearer-2", "fake-api-key-3", "fake-client-secret-4"] {
            assert!(got.iter().any(|g| g == key), "{key} missing: {got:?}");
        }
        assert!(!got.iter().any(|g| g == "debug" || g == "json"), "{got:?}");
    }

    #[test]
    fn uses_the_file_and_the_preset_endpoint_without_env_vars() {
        let c = resolve_config(Some(&file()), &Env::new());
        assert_eq!(c.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(c.api_key_source, Some(KeySource::File));
        assert_eq!(
            (c.thinking, c.context_length, c.sandbox, c.yolo, c.trajectories, c.diagnostics, c.checks),
            (true, 32768, true, true, true, Diagnostics::ON, true)
        );
        assert!(c.checkpoints && c.suggestions);
        assert_eq!((c.max_steps, c.mcp_tools), (0, McpToolsSetting::Auto));
    }

    /// `updateCheck`: on by default, `false` turns it off and is saved back as written; a non-bool is a problem.
    #[test]
    fn update_check_is_on_unless_the_file_turns_it_off() {
        assert!(resolve_config(None, &Env::new()).update_check);
        let off = FileConfig::from_value(&serde_json::json!({ "updateCheck": false })).unwrap();
        assert!(!resolve_config(Some(&off), &Env::new()).update_check);
        assert_eq!(off.to_value()["updateCheck"], Value::Bool(false));
        assert!(FileConfig::from_value(&serde_json::json!({ "updateCheck": "no" })).unwrap_err().contains("updateCheck"));
    }

    /// #187: `diagnostics` is a bool for every language or an object per language (missing keys on); unknown keys and
    /// non-bools are problems; `false` (the oracle's) turns every kind off.
    #[test]
    fn diagnostics_is_a_bool_or_an_object_per_language() {
        let read = |v: Value| FileConfig::from_value(&serde_json::json!({ "diagnostics": v }));
        let resolved = |v: Value| resolve_config(Some(&read(v).unwrap()), &Env::new()).diagnostics;
        assert_eq!(resolved(Value::Bool(false)), Diagnostics::OFF);
        assert!(!resolved(Value::Bool(false)).any());
        assert_eq!(resolved(Value::Bool(true)), Diagnostics::ON);
        assert_eq!(resolve_config(None, &Env::new()).diagnostics, Diagnostics::ON);
        let some = resolved(serde_json::json!({"rust": false, "go": false}));
        assert!(some.get(Language::TypeScript) && some.get(Language::Python));
        assert!(!some.get(Language::Rust) && !some.get(Language::Go));
        assert_eq!(some.summary(), "on for typescript, python (off for rust, go)");
        assert!(read(serde_json::json!({"ruby": true})).unwrap_err().contains("unknown key \"ruby\""));
        assert!(read(serde_json::json!({"rust": "yes"})).unwrap_err().contains("diagnostics.rust: expected a boolean"));
        assert!(read(serde_json::json!("on")).is_err());
        // Saved as read.
        for v in [Value::Bool(false), serde_json::json!({"rust": false})] {
            assert_eq!(read(v.clone()).unwrap().to_value()["diagnostics"], v);
        }
    }

    #[test]
    fn diagnostics_switched_by_language_saves_a_bool_when_they_agree() {
        use DiagnosticsSetting::{All, Each};
        assert_eq!(DiagnosticsSetting::switched(None, None, false), All(false));
        let rust_off = DiagnosticsSetting::switched(None, Some(Language::Rust), false);
        assert_eq!(rust_off, Each([Some(true), Some(false), Some(true), Some(true)]));
        assert_eq!(DiagnosticsSetting::switched(Some(rust_off), Some(Language::Rust), true), All(true));
        assert_eq!(
            DiagnosticsSetting::switched(Some(All(false)), Some(Language::Go), true).resolve().summary(),
            "on for go (off for typescript, rust, python)"
        );
        assert_eq!(Language::parse("Rust"), Some(Language::Rust));
        assert_eq!(Language::parse("ruby"), None);
    }

    /// #275: `"provider": "<name>"` picks one of the user's own endpoints; its key is read from its own field, its
    /// model defaults to its first listed, and the file saves back as written.
    #[test]
    fn a_custom_provider_is_chosen_by_name_from_providers() {
        let raw = json!({
            "provider": "acme-gateway",
            "baseUrl": "https://openrouter.ai/api/v1",
            "apiKey": "sk-or-not-this",
            "providers": {"acme-gateway": {"baseUrl": "https://llm.acme.internal/v1", "key": "env:ACME_LLM_KEY",
                "headers": {"X-Team": "platform"}, "models": ["acme-large", "acme-small"]}}
        });
        let file = FileConfig::from_value(&raw).unwrap();
        assert_eq!((file.provider, file.custom_provider.as_deref()), (Some(ProviderKind::Custom), Some("acme-gateway")));
        let config = resolve_config(Some(&file), &env(&[("ACME_LLM_KEY", "sk-acme"), ("OPENROUTER_API_KEY", "sk-or-env")]));
        assert_eq!((config.model.as_str(), config.base_url.as_str()), ("acme-large", "https://llm.acme.internal/v1"));
        assert_eq!(config.api_key, None, "never another provider's key");
        let endpoint = config.provider_config().endpoint.unwrap();
        assert_eq!((endpoint.name.as_str(), endpoint.api_key.as_deref()), ("acme-gateway", Some("sk-acme")));
        assert!(!needs_setup(Some(&file), &config));
        assert_eq!(FileConfig::from_value(&file.to_value()).unwrap(), file);
        // Another provider chosen: the endpoints are kept.
        let other = FileConfig { provider: Some(ProviderKind::OpenRouter), custom_provider: None, ..file.clone() };
        assert_eq!(other.to_value()["providers"], file.to_value()["providers"]);
        assert_eq!(resolve_config(Some(&other), &Env::new()).endpoint, None);
    }

    /// #278: `"provider": "llamacpp"` with a GGUF path as the model, and `"llamaCpp"`, saved back as written;
    /// `MARV_LOCAL_MODEL` (`--local-model`) picks llama.cpp for the run without touching the file. Nothing is started
    /// here: there's no llama-server on this test's PATH, which is the endpoint's problem.
    #[test]
    fn llama_cpp_is_a_provider_and_local_model_is_for_one_run() {
        let raw = json!({"provider": "llamacpp", "model": "/models/m.gguf", "llamaCpp": {"args": ["-ngl", "99"]}});
        let file = FileConfig::from_value(&raw).unwrap();
        assert_eq!(file.provider, Some(ProviderKind::LlamaCpp));
        assert_eq!(file.to_value()["llamaCpp"], json!({"args": ["-ngl", "99"]}));
        assert_eq!(file.to_value()["provider"], "llamacpp");
        let config = resolve_config(Some(&file), &Env::new());
        assert!(config.endpoint.as_ref().unwrap().problem.as_deref().is_some_and(|p| p.contains("llama-server")));
        assert!(!needs_setup(Some(&file), &config));
        assert!(needs_setup(
            Some(&FileConfig { model: None, ..file.clone() }),
            &resolve_config(Some(&FileConfig { model: None, ..file }), &Env::new())
        ));
        let openrouter = FileConfig::from_value(&json!({"provider": "openrouter", "model": "z-ai/glm-5.3"})).unwrap();
        let config = resolve_config(Some(&openrouter), &env(&[("MARV_LOCAL_MODEL", "/models/x.gguf")]));
        assert_eq!((config.provider, config.model.as_str()), (ProviderKind::LlamaCpp, "/models/x.gguf"));
        assert_eq!(openrouter.to_value()["provider"], "openrouter", "the file is unchanged");
    }

    /// #275: a name that isn't in `providers` is dropped like a removed provider (setup opens); a bad entry is a
    /// problem in the file.
    #[test]
    fn an_unknown_custom_provider_opens_setup() {
        let file = FileConfig::from_value(&json!({"provider": "gone", "model": "m"})).unwrap();
        assert_eq!(file.provider, None);
        assert!(needs_setup(Some(&file), &resolve_config(Some(&file), &Env::new())));
        let err = FileConfig::from_value(&json!({"providers": {"g": {"baseUrl": "nope"}}})).unwrap_err();
        assert!(err.contains("providers.g.baseUrl"), "{err}");
    }

    #[test]
    fn env_vars_override_the_file() {
        let c =
            resolve_config(Some(&file()), &env(&[("OPENROUTER_API_KEY", "sk-from-env"), ("MARV_MODEL", "openai/gpt-5.6-luna")]));
        assert_eq!(
            (c.api_key.as_deref(), c.api_key_source, c.model.as_str()),
            (Some("sk-from-env"), Some(KeySource::Env), "openai/gpt-5.6-luna")
        );
    }

    #[test]
    fn debug_raw_only_from_its_env_var() {
        // #90: the flag is off unless MARV_DEBUG_RAW names it on; "off" and "0" turn it off.
        assert!(!debug_raw_from(None));
        assert!(!debug_raw_from(Some("")));
        assert!(!debug_raw_from(Some("0")));
        assert!(!debug_raw_from(Some("off")));
        assert!(debug_raw_from(Some("1")));
        assert!(debug_raw_from(Some("on")));
        assert!(debug_raw_from(Some(" any ")));
    }

    #[test]
    fn the_formatter_setting_is_off_auto_or_a_command_per_extension() {
        let parsed = |value: Value| FileConfig::from_value(&json!({"formatter": value}));
        assert_eq!(parsed(json!(false)).unwrap().formatter, Some(FormatterSetting::Off));
        assert_eq!(parsed(json!(true)).unwrap().formatter, Some(FormatterSetting::Auto));
        let custom = parsed(json!({"rs": "rustfmt --edition 2024", "py": "ruff format"})).unwrap().formatter;
        match custom {
            Some(FormatterSetting::Custom(commands)) => {
                assert_eq!(commands.get("rs").map(String::as_str), Some("rustfmt --edition 2024"));
                assert_eq!(commands.get("py").map(String::as_str), Some("ruff format"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(parsed(json!("off")).unwrap_err(), "formatter: expected false, true, or an object of extension to command");
        assert_eq!(parsed(json!({"py": ""})).unwrap_err(), "formatter.py: expected a non-empty command string");
        // Absent: on (detect). Saved: round-trips, `Off` as false and `Auto` as true.
        let c = resolve_config(Some(&file()), &Env::new());
        assert_eq!(c.formatter, FormatterSetting::Auto);
        let mut off = file();
        off.formatter = Some(FormatterSetting::Off);
        let mut custom = file();
        custom.formatter = Some(FormatterSetting::Custom([("rs".to_string(), "rustfmt".to_string())].into_iter().collect()));
        let custom_setting = custom.formatter.clone();
        let round = |f: FileConfig| FileConfig::from_value(&f.to_value()).unwrap().formatter;
        assert_eq!(round(off), Some(FormatterSetting::Off));
        assert_eq!(round(custom), custom_setting);
        assert_eq!(round(file()), None);
    }

    #[test]
    fn max_steps_file_env_and_off() {
        let with = |m| FileConfig { max_steps: Some(m), ..file() };
        assert_eq!(resolve_config(Some(&with(MaxStepsSetting::Every(40))), &Env::new()).max_steps, 40);
        assert_eq!(resolve_config(Some(&with(MaxStepsSetting::Every(0))), &Env::new()).max_steps, 0);
        assert_eq!(resolve_config(Some(&with(MaxStepsSetting::Off)), &Env::new()).max_steps, 0);
        assert_eq!(resolve_config(Some(&file()), &env(&[("MARV_MAX_STEPS", "50")])).max_steps, 50);
        assert_eq!(resolve_config(Some(&with(MaxStepsSetting::Every(40))), &env(&[("MARV_MAX_STEPS", "0")])).max_steps, 0);
        assert_eq!(resolve_config(Some(&file()), &env(&[("MARV_MAX_STEPS", "OFF")])).max_steps, 0);
        for junk in ["junk", "-5", "2.5", "1", ""] {
            assert_eq!(
                resolve_config(Some(&with(MaxStepsSetting::Every(40))), &env(&[("MARV_MAX_STEPS", junk)])).max_steps,
                40,
                "{junk}"
            );
        }
    }

    #[test]
    fn a_bad_max_steps_in_the_file_is_rejected() {
        for bad in [json!(-1), json!(2.5), json!("sometimes"), json!(1)] {
            assert!(FileConfig::from_value(&json!({"provider": "openrouter", "maxSteps": bad})).is_err());
        }
        assert!(FileConfig::from_value(&json!({"mcpTools": "sometimes"})).is_err());
    }

    // #98: the config's pre-approved scopes and extra writable folders.
    #[test]
    fn approve_and_writable_lists_are_read_and_saved() {
        let f = FileConfig::from_value(&json!({
            "provider": "openrouter",
            "approve": ["web", "network"],
            "writable": ["~/Projects/marv/.beads"],
        }))
        .unwrap();
        assert_eq!(f.approve.clone().unwrap(), ["web", "network"]);
        let c = resolve_config(Some(&f), &Env::new());
        assert_eq!(c.approve, ["web", "network"]);
        assert_eq!(c.writable, ["~/Projects/marv/.beads"]);
        // Round-trips as saved (the setup screen writes the file back).
        let saved = FileConfig::from_value(&f.to_value()).unwrap();
        assert_eq!(saved, f);
        // Nothing set: empty, not an error.
        let none = resolve_config(Some(&file()), &Env::new());
        assert!(none.approve.is_empty() && none.writable.is_empty());
    }

    #[test]
    fn bad_approve_and_writable_lists_are_rejected() {
        for bad in [json!("web"), json!(3), json!([""]), json!(["web", 7])] {
            for key in ["approve", "writable"] {
                let mut raw = json!({"provider": "openrouter"});
                raw[key] = bad.clone();
                assert!(FileConfig::from_value(&raw).is_err(), "{bad}");
            }
        }
    }

    #[test]
    fn reasoning_effort_comes_from_the_file_and_reaches_the_provider_config() {
        assert_eq!(resolve_config(None, &Env::new()).reasoning_effort, Some(marv_provider::ReasoningEffort::Medium));
        let file = FileConfig::from_value(&json!({"reasoningEffort": "high"})).unwrap();
        assert_eq!(file.to_value()["reasoningEffort"], json!("high"));
        let config = resolve_config(Some(&file), &Env::new());
        assert_eq!(config.provider_config().reasoning_effort, Some(marv_provider::ReasoningEffort::High));
        // "default": the model picks, as before #143.
        let own = FileConfig::from_value(&json!({"reasoningEffort": "default"})).unwrap();
        assert_eq!(own.to_value()["reasoningEffort"], json!("default"));
        assert_eq!(resolve_config(Some(&own), &Env::new()).reasoning_effort, None);
        // xhigh and max: the levels above high some models take (DeepSeek V4.1 Flash: max).
        let max = FileConfig::from_value(&json!({"reasoningEffort": "max"})).unwrap();
        assert_eq!(resolve_config(Some(&max), &Env::new()).reasoning_effort, Some(marv_provider::ReasoningEffort::Max));
        for bad in [json!("ultra"), json!(2), json!(true)] {
            assert!(FileConfig::from_value(&json!({ "reasoningEffort": bad })).unwrap_err().contains("reasoningEffort"), "{bad}");
        }
    }

    #[test]
    fn approve_sandboxed_is_auto_or_ask_and_auto_is_the_default() {
        assert!(resolve_config(None, &Env::new()).approve_sandboxed);
        let ask = FileConfig::from_value(&json!({ "approveSandboxed": "ask" })).unwrap();
        assert_eq!(ask.to_value()["approveSandboxed"], json!("ask"));
        assert!(!resolve_config(Some(&ask), &Env::new()).approve_sandboxed);
        let auto = FileConfig::from_value(&json!({ "approveSandboxed": "auto" })).unwrap();
        assert!(resolve_config(Some(&auto), &Env::new()).approve_sandboxed);
        assert!(FileConfig::from_value(&json!({ "approveSandboxed": true })).unwrap_err().contains("approveSandboxed"));
    }

    #[test]
    fn approve_sandboxed_is_held_off_by_marv_yolo_off_and_by_an_explicit_yolo_false_unless_set_itself() {
        let off: Env = [("MARV_YOLO".to_string(), "off".to_string())].into();
        let on: Env = [("MARV_YOLO".to_string(), "on".to_string())].into();
        let auto = FileConfig { approve_sandboxed: Some(true), ..FileConfig::default() };
        assert!(!resolve_config(None, &off).approve_sandboxed, "a spawned worker never exceeds its parent");
        assert!(!resolve_config(Some(&auto), &off).approve_sandboxed, "not even with auto in the file");
        assert!(resolve_config(None, &on).approve_sandboxed);
        // `yolo: false` in the file: no silent upgrade; an explicit approveSandboxed always wins.
        let no_yolo = FileConfig { yolo: Some(false), ..FileConfig::default() };
        assert!(!resolve_config(Some(&no_yolo), &Env::new()).approve_sandboxed);
        let both = FileConfig { yolo: Some(false), approve_sandboxed: Some(true), ..FileConfig::default() };
        assert!(resolve_config(Some(&both), &Env::new()).approve_sandboxed);
        let yolo_on = FileConfig { yolo: Some(true), ..FileConfig::default() };
        assert!(resolve_config(Some(&yolo_on), &Env::new()).approve_sandboxed);
        assert!(resolve_config(Some(&FileConfig::default()), &Env::new()).approve_sandboxed, "a file without yolo");
    }

    #[test]
    fn compaction_and_the_tail_are_read_and_written_and_v1_is_the_default() {
        assert_eq!(resolve_config(None, &Env::new()).compaction, marv_agent::compact::Version::V1);
        let file = FileConfig::from_value(&json!({ "compaction": "v2", "compactTailTokens": 0 })).unwrap();
        assert_eq!(file.to_value()["compaction"], json!("v2"));
        assert_eq!(file.to_value()["compactTailTokens"], json!(0));
        let config = resolve_config(Some(&file), &Env::new());
        assert_eq!((config.compaction, config.compact_tail_tokens), (marv_agent::compact::Version::V2, Some(0)));
        assert!(FileConfig::from_value(&json!({ "compaction": "v3" })).unwrap_err().contains("compaction"));
        assert!(FileConfig::from_value(&json!({ "compactTailTokens": -1 })).unwrap_err().contains("compactTailTokens"));
    }

    /// #289: `answerCheckpoint` is unset unless the file sets it (the front ends pick the default), 0 turns it off,
    /// anything but a whole number is a problem.
    #[test]
    fn answer_checkpoint_is_read_and_written() {
        assert_eq!(resolve_config(None, &Env::new()).answer_checkpoint, None);
        let file = FileConfig::from_value(&json!({ "answerCheckpoint": 0 })).unwrap();
        assert_eq!(file.to_value()["answerCheckpoint"], json!(0));
        assert_eq!(resolve_config(Some(&file), &Env::new()).answer_checkpoint, Some(0));
        for bad in [json!(-1), json!("lots"), json!(2.5)] {
            assert!(FileConfig::from_value(&json!({ "answerCheckpoint": bad })).unwrap_err().contains("answerCheckpoint"));
        }
    }

    #[test]
    fn compact_tokens_is_off_by_default_and_0_or_false_turns_it_off() {
        assert_eq!(resolve_config(None, &Env::new()).compact_tokens, None);
        let file = |v: Value| FileConfig::from_value(&json!({ "compactTokens": v }));
        let set = file(json!(150_000)).unwrap();
        assert_eq!(set.compact_tokens, Some(150_000));
        assert_eq!(set.to_value()["compactTokens"], json!(150_000));
        assert_eq!(resolve_config(Some(&set), &Env::new()).compact_tokens, Some(150_000));
        for off in [json!(0), json!(false)] {
            let off = file(off).unwrap();
            assert_eq!(resolve_config(Some(&off), &Env::new()).compact_tokens, None);
            assert_eq!(off.to_value()["compactTokens"], json!(0));
        }
        assert_eq!(file(json!(MIN_COMPACT_TOKENS)).unwrap().compact_tokens, Some(MIN_COMPACT_TOKENS));
        // #63: the bench's bypass, below the minimum, from the environment only.
        let env = Env::from([("MARV_EVAL_COMPACT_TOKENS".into(), "8000".into())]);
        assert_eq!(resolve_config(Some(&set), &env).compact_tokens, Some(8_000));
        let too_low = Env::from([("MARV_EVAL_COMPACT_TOKENS".into(), "10".into())]);
        assert_eq!(resolve_config(Some(&set), &too_low).compact_tokens, Some(150_000));
        for bad in [json!(MIN_COMPACT_TOKENS - 1), json!(-5), json!("100k"), json!(true), json!(1.5)] {
            assert!(file(bad.clone()).unwrap_err().contains("compactTokens"), "{bad}");
        }
    }

    /// #74: the Herdr door's pane limit is the user's file's (default 4, at most 16), and `MARV_YOLO=off` only ever
    /// turns yolo off.
    #[test]
    fn herdr_peers_comes_from_the_file_and_marv_yolo_only_turns_yolo_off() {
        assert_eq!(resolve_config(None, &Env::new()).herdr_peers, DEFAULT_HERDR_PEERS);
        let two = FileConfig::from_value(&json!({"herdr": {"peers": 2}})).unwrap();
        assert_eq!(resolve_config(Some(&two), &Env::new()).herdr_peers, 2);
        assert_eq!(two.to_value()["herdr"], json!({"peers": 2}));
        for bad in [json!({"peers": 17}), json!({"peers": -1}), json!({"peers": "4"}), json!({"max": 1}), json!(4)] {
            assert!(FileConfig::from_value(&json!({ "herdr": bad })).is_err(), "{bad}");
        }
        let off: Env = [("MARV_YOLO".to_string(), "off".to_string())].into();
        let on: Env = [("MARV_YOLO".to_string(), "on".to_string())].into();
        let no_yolo = FileConfig { yolo: Some(false), ..FileConfig::default() };
        assert!(!resolve_config(None, &off).yolo);
        assert!(resolve_config(None, &on).yolo);
        assert!(!resolve_config(Some(&no_yolo), &on).yolo, "never turns it on");
    }

    #[test]
    fn the_radio_is_off_unless_the_file_turns_it_on_and_keeps_its_titles_choice() {
        let env: Env = [("MARV_RADIO", "1"), ("MARV_MESH_RADIO", "true")].map(|(k, v)| (k.to_string(), v.to_string())).into();
        assert!(!resolve_config(None, &env).mesh_radio, "no environment variable turns it on");
        assert!(!resolve_config(Some(&file()), &env).mesh_radio);
        let on = FileConfig::from_value(&json!({"provider": "openrouter", "mesh": {"wake": true, "radio": true}})).unwrap();
        let config = resolve_config(Some(&on), &Env::new());
        assert!(config.mesh_radio && config.radio_titles && config.mesh_wake);
        assert_eq!(on.to_value()["mesh"], json!({"wake": true, "radio": true}));
        let quiet = FileConfig::from_value(&json!({"mesh": {"radio": {"titles": false}}})).unwrap();
        let config = resolve_config(Some(&quiet), &Env::new());
        assert!(config.mesh_radio && !config.radio_titles);
        assert_eq!(quiet.to_value()["mesh"], json!({"radio": {"titles": false}}));
        let off = FileConfig { mesh_radio: Some(RadioSetting { on: false, titles: true }), ..quiet.clone() };
        assert!(!resolve_config(Some(&off), &Env::new()).mesh_radio);
        assert_eq!(off.to_value()["mesh"], json!({"radio": false}));
        // Off with titles off keeps that choice: turned on again, it still leaves the title out.
        let quiet_off = FileConfig { mesh_radio: Some(RadioSetting { on: false, titles: false }), ..quiet.clone() };
        assert_eq!(quiet_off.to_value()["mesh"], json!({"radio": {"on": false, "titles": false}}));
        let saved = FileConfig::from_value(&quiet_off.to_value()).unwrap();
        let config = resolve_config(Some(&saved), &Env::new());
        assert!(!config.mesh_radio && !config.radio_titles);
        assert_eq!(saved.mesh_radio, Some(RadioSetting { on: false, titles: false }));
        assert!(FileConfig::from_value(&json!({"mesh": {"radio": {"on": "yes"}}})).is_err());
        assert!(FileConfig::from_value(&json!({"mesh": {"radio": "yes"}})).is_err());
        assert!(FileConfig::from_value(&json!({"mesh": {"radio": {"titles": "no"}}})).is_err());
        assert!(FileConfig::from_value(&json!({"mesh": {"radio": {"everyone": true}}})).is_err());
    }

    #[test]
    fn mesh_wake_is_off_unless_the_file_turns_it_on() {
        assert!(!resolve_config(None, &Env::new()).mesh_wake);
        assert!(!resolve_config(Some(&file()), &Env::new()).mesh_wake);
        let f = FileConfig::from_value(&json!({"provider": "openrouter", "mesh": {"wake": true}})).unwrap();
        assert_eq!(f.mesh_wake, Some(true));
        assert!(resolve_config(Some(&f), &Env::new()).mesh_wake);
        assert_eq!(f.to_value()["mesh"], json!({"wake": true}));
        assert!(file().to_value().get("mesh").is_none(), "unset stays out of the file");
        assert!(FileConfig::from_value(&json!({"mesh": {"wake": "yes"}})).is_err());
        assert!(FileConfig::from_value(&json!({"mesh": true})).is_err());
    }

    #[test]
    fn a_provider_marv_no_longer_has_is_dropped_so_setup_opens() {
        let f = FileConfig::from_value(&json!({"provider": "echo", "apiKey": "sk-or-keep"})).unwrap();
        assert_eq!(f, FileConfig { api_key: Some("sk-or-keep".into()), ..FileConfig::default() });
        assert!(needs_setup(Some(&f), &resolve_config(Some(&f), &Env::new())));
    }

    #[test]
    fn defaults_with_no_file_and_ollama_rules() {
        let c = resolve_config(None, &Env::new());
        assert_eq!((c.provider, c.model.as_str()), (ProviderKind::OpenRouter, "anthropic/claude-sonnet-5.5"));
        let ollama = FileConfig {
            provider: Some(ProviderKind::Ollama),
            model: Some("qwen3.5:9b".into()),
            api_key: Some("sk-or".into()),
            ..FileConfig::default()
        };
        let c = resolve_config(Some(&ollama), &env(&[("OPENROUTER_API_KEY", "k")]));
        assert_eq!((c.base_url.as_str(), c.api_key, c.api_key_source), ("http://localhost:11434", None, None));
        let m = FileConfig { provider: Some(ProviderKind::Ollama), model: Some("m".into()), ..FileConfig::default() };
        assert_eq!(resolve_config(Some(&m), &env(&[("OLLAMA_HOST", "10.0.0.5:11434")])).base_url, "http://10.0.0.5:11434");
        assert_eq!(resolve_config(Some(&m), &env(&[("OLLAMA_HOST", "https://box.lan/")])).base_url, "https://box.lan");
        let gpu = FileConfig { base_url: Some("http://gpu:11434".into()), ..m };
        assert_eq!(resolve_config(Some(&gpu), &Env::new()).base_url, "http://gpu:11434");
    }

    /// Kimi, DeepSeek and Qwen: each key has its own field and variable; each provider its endpoint and default model.
    #[test]
    fn kimi_deepseek_and_qwen_have_their_own_keys_endpoints_and_models() {
        for (kind, id, field, var, url, model) in [
            (ProviderKind::Kimi, "kimi", "kimiApiKey", "KIMI_API_KEY", "https://api.kimi.com/coding/v1", "kimi-for-coding"),
            (
                ProviderKind::DeepSeek,
                "deepseek",
                "deepseekApiKey",
                "DEEPSEEK_API_KEY",
                "https://api.deepseek.com",
                "deepseek-flash",
            ),
            (
                ProviderKind::Qwen,
                "qwen",
                "qwenApiKey",
                "QWEN_API_KEY",
                "https://coding-intl.dashscope.aliyuncs.com/v1",
                "qwen3.7-plus",
            ),
            (
                ProviderKind::Anthropic,
                "anthropic",
                "anthropicApiKey",
                "ANTHROPIC_API_KEY",
                "https://api.anthropic.com/v1",
                "claude-opus-5-5",
            ),
        ] {
            let f = FileConfig::from_value(&json!({"provider": id, field: "file-key", "apiKey": "sk-or"})).unwrap();
            assert_eq!((f.provider, f.key_for(kind)), (Some(kind), Some("file-key")));
            assert_eq!(f.to_value()[field], json!("file-key"));
            let c = resolve_config(Some(&f), &Env::new());
            assert_eq!((c.api_key.as_deref(), c.base_url.as_str(), c.model.as_str()), (Some("file-key"), url, model));
            let c = resolve_config(Some(&f), &env(&[(var, "env-key"), ("ZAI_API_KEY", "zai")]));
            assert_eq!((c.api_key.as_deref(), c.api_key_source), (Some("env-key"), Some(KeySource::Env)));
            let mut g = FileConfig::default();
            g.set_key(kind, "k".into());
            assert_eq!((g.api_key.as_deref(), g.key_for(kind)), (None, Some("k")));
        }
    }

    /// #159: the Coding Plan's key has its own field and variable, and is saved under `zaiApiKey`.
    #[test]
    fn the_zai_plan_has_its_own_key_endpoint_and_default_model() {
        let f = FileConfig::from_value(&json!({"provider": "zai", "zaiApiKey": "zai-file", "apiKey": "sk-or"})).unwrap();
        assert_eq!((f.provider, f.key_for(ProviderKind::Zai)), (Some(ProviderKind::Zai), Some("zai-file")));
        assert_eq!(f.to_value()["zaiApiKey"], json!("zai-file"));
        let c = resolve_config(Some(&f), &env(&[]));
        assert_eq!(
            (c.api_key.as_deref(), c.base_url.as_str(), c.model.as_str()),
            (Some("zai-file"), "https://api.z.ai/api/coding/paas/v4", "glm-5.3")
        );
        let c = resolve_config(Some(&f), &env(&[("ZAI_API_KEY", "zai-env")]));
        assert_eq!((c.api_key.as_deref(), c.api_key_source), (Some("zai-env"), Some(KeySource::Env)));
        let mut g = FileConfig::default();
        g.set_key(ProviderKind::Zai, "z".into());
        g.set_key(ProviderKind::Ollama, "nothing".into());
        assert_eq!((g.api_key, g.zai_api_key.as_deref()), (None, Some("z")));
    }

    /// #159: ChatGPT needs no key but a saved sign-in with plan usage; its token file is in the config folder.
    #[tokio::test]
    async fn chatgpt_needs_a_sign_in_in_the_config_folder() {
        let dir = std::env::temp_dir().join(format!("marv-chatgpt-{}-{}", std::process::id(), marv_fs::random_hex()));
        struct Gone(PathBuf);
        impl Drop for Gone {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _gone = Gone(dir.clone());
        let env = env(&[("MARV_CONFIG_DIR", dir.to_str().unwrap()), ("OPENROUTER_API_KEY", "sk-or")]);
        let f = FileConfig::from_value(&json!({"provider": "chatgpt", "model": "gpt-6.1-sol", "apiKey": "sk-or"})).unwrap();
        let c = resolve_config(Some(&f), &env);
        assert_eq!(
            (c.provider, c.api_key.as_deref(), c.base_url.as_str()),
            (ProviderKind::ChatGpt, None, "https://api.openai.com/v1")
        );
        assert_eq!(c.provider_config().auth_file, Some(dir.join("chatgpt.json")));
        assert!(needs_setup(Some(&f), &c), "not signed in yet");
        let store = marv_provider::chatgpt::AuthStore::new(&dir);
        let signed_in = marv_provider::chatgpt::StoredAuth {
            client_id: Some("oaiapp_1".into()),
            access_token: Some("at".into()),
            refresh_token: Some("rt".into()),
            scopes: vec![marv_provider::chatgpt::PLAN_SCOPE.into()],
            ..Default::default()
        };
        store.save(&signed_in).await.unwrap();
        assert!(!needs_setup(Some(&f), &c));
        // Another provider's config never carries the token file.
        let o = resolve_config(Some(&FileConfig { provider: Some(ProviderKind::OpenRouter), ..f }), &env);
        assert_eq!(o.provider_config().auth_file, None);
    }

    #[test]
    fn needs_setup_cases() {
        assert!(needs_setup(None, &resolve_config(None, &env(&[("OPENROUTER_API_KEY", "k")]))));
        let f = FileConfig { provider: Some(ProviderKind::OpenRouter), model: Some("z".into()), ..FileConfig::default() };
        assert!(needs_setup(Some(&f), &resolve_config(Some(&f), &Env::new())));
        assert!(!needs_setup(Some(&f), &resolve_config(Some(&f), &env(&[("OPENROUTER_API_KEY", "k")]))));
        let o = FileConfig { provider: Some(ProviderKind::Ollama), ..FileConfig::default() };
        assert!(needs_setup(Some(&o), &resolve_config(Some(&o), &Env::new())));
    }

    #[test]
    fn mask_key_hides_the_middle() {
        assert_eq!(mask_key("sk-or-v1-abcdefghijklmnop-wxyz"), "sk-or-v1-a…wxyz");
        assert_eq!(mask_key("short"), "****");
    }

    #[test]
    fn the_config_dir_comes_from_the_given_environment_only() {
        let home = Path::new("/home/me");
        assert_eq!(default_config_dir(&Env::new(), home), Path::new("/home/me/.marv"));
        assert_eq!(default_config_dir(&env(&[("MARV_CONFIG_DIR", "/tmp/x")]), home), Path::new("/tmp/x"));
    }

    #[test]
    fn store_round_trips_privately() {
        let dir = std::env::temp_dir().join(format!("marv-config-{}-{}", std::process::id(), marv_fs::random_hex()));
        let store = ConfigStore::new(&dir.join("nested"));
        assert!(store.load().unwrap().is_none());
        let f = FileConfig {
            model: Some("openai/gpt-5.6-sol".into()),
            max_steps: Some(MaxStepsSetting::Off),
            mesh_wake: Some(true),
            ..file()
        };
        store.save(&f).unwrap();
        assert_eq!(store.load().unwrap(), Some(f));
        assert_eq!(std::fs::metadata(&store.path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::write(&store.path, "{not json").unwrap();
        assert!(store.load().is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    // #108: saving the config (/yolo, /setup…) keeps the user's hooks; a bad one names itself.
    #[test]
    fn hooks_survive_a_save_and_a_bad_one_is_rejected() {
        let raw = json!({"provider": "ollama", "hooks": {"sessionStart": ["bd ready", {"command": "x", "timeout": 3}]}});
        let f = FileConfig::from_value(&raw).unwrap();
        assert_eq!(f.hooks.as_ref().unwrap().session_start.len(), 2);
        assert_eq!(f.to_value()["hooks"], raw["hooks"]);
        let bad = FileConfig::from_value(&json!({"hooks": {"sessionStart": [""]}})).unwrap_err();
        assert!(bad.contains("hooks.sessionStart[0]"), "{bad}");
    }

    // #328: the user's secrets survive a save; a bad name or an empty helper names itself; the store reads `env:` from
    // Marv's environment and keeps only its `MARV_SECRET_*` variables.
    #[tokio::test]
    async fn secrets_survive_a_save_and_resolve_from_the_users_file_and_environment() {
        let raw = json!({"secrets": {"FLY_TOKEN": "command:pass show fly/token", "NPM": "env:NPM_TOKEN"}});
        let f = FileConfig::from_value(&raw).unwrap();
        assert_eq!(f.to_value()["secrets"], raw["secrets"]);
        let bad = FileConfig::from_value(&json!({"secrets": {"fly": "x-0123456789", "OK": "command:"}})).unwrap_err();
        assert!(bad.contains("secrets.fly") && bad.contains("secrets.OK"), "{bad}");
        assert!(FileConfig::from_value(&json!({"secrets": ["FLY"]})).unwrap_err().contains("secrets: expected an object"));
        let env = Env::from([
            ("NPM_TOKEN".to_string(), "npm-guard-0123456789".to_string()),
            ("MARV_SECRET_GH".to_string(), "gh-guard-0123456789".to_string()),
        ]);
        let store = user_secrets(Some(&f), &env);
        assert_eq!(store.configured("NPM"), Some("env:NPM_TOKEN"));
        assert_eq!(store.resolve("env:NPM_TOKEN").await.as_deref(), Ok("npm-guard-0123456789"));
        assert_eq!(store.resolve("command:printf 'abc-0123456789\\nmore'").await.as_deref(), Ok("abc-0123456789"));
        assert!(store.resolve("command:exit 3").await.is_err());
        assert_eq!(store.from_env("GH"), Some("gh-guard-0123456789"));
        assert_eq!(store.from_env("NPM_TOKEN"), None);
    }

    // #312: the status line survives a save the same way; a bad one names itself.
    #[test]
    fn the_status_line_survives_a_save_and_a_bad_one_is_rejected() {
        let raw = json!({"provider": "ollama", "statusLine": {"command": "~/.marv/statusline.sh", "refreshMs": 1000}});
        let f = FileConfig::from_value(&raw).unwrap();
        assert_eq!(f.status_line.as_ref().unwrap().command, "~/.marv/statusline.sh");
        assert_eq!(f.to_value()["statusLine"], raw["statusLine"]);
        let bad = FileConfig::from_value(&json!({"statusLine": {"command": "x", "refreshMs": 1}})).unwrap_err();
        assert!(bad.contains("statusLine.refreshMs"), "{bad}");
    }

    /// A key missing from the list would come back after the person turned it off.
    #[test]
    fn keys_names_every_key_to_value_writes() {
        let source = include_str!("config.rs");
        let start = source.find("let mut put = |k: &str").unwrap();
        let body = &source[start..start + source[start..].find("Value::Object(map)").unwrap()];
        let put: Vec<&str> =
            regex::Regex::new(r#"put\(\s*"(\w+)""#).unwrap().captures_iter(body).map(|c| c.get(1).unwrap().as_str()).collect();
        assert!(put.len() > 30);
        assert_eq!(put, FileConfig::KEYS);
    }

    #[test]
    fn saving_keeps_unknown_keys_and_the_link_and_clears_what_was_unset() {
        let dir = std::env::temp_dir().join(format!("marv-config-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("dotfiles.json");
        std::fs::write(&real, r#"{"model": "old", "style": "terse", "fromTheFuture": {"a": 1}}"#).unwrap();
        let store = ConfigStore::new(&dir);
        std::os::unix::fs::symlink(&real, &store.path).unwrap();
        let config = store.load().unwrap().unwrap();
        store.save(&FileConfig { model: Some("new".into()), style: None, ..config }).unwrap();
        assert!(std::fs::symlink_metadata(&store.path).unwrap().is_symlink());
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
        assert_eq!(saved, serde_json::json!({"model": "new", "fromTheFuture": {"a": 1}}));
        assert_eq!(std::fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
