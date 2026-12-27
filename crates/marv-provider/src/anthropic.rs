//! The adapter for Anthropic's Messages API: `POST {baseUrl}/messages` with streaming (#276, not in Marv). The
//! person's own Anthropic key, straight to Anthropic, instead of Claude through OpenRouter; it is also the `anthropic`
//! wire for a custom endpoint (a company gateway that speaks the Messages API).
//!
//! Like [`crate::openai_compat`] and [`crate::responses`] it turns the vendor's stream into [`ProviderEvent`]s, so
//! nothing above this module knows which wire format is on the other end.
//!
//! - **Stateless:** the whole conversation on every request. [`to_messages`] is deterministic (typed blocks, fixed
//!   field order), so repeated requests share a cacheable prefix. A `tool_use` block's `input` is the model's raw JSON
//!   text ([`serde_json::value::RawValue`]), never re-serialized.
//! - Marv's turns become Anthropic's alternating roles: an assistant turn is one `assistant` message (its thinking,
//!   text and `tool_use` blocks); tool results and the user's text that follows them merge into one `user` message,
//!   `tool_result` blocks first, as the API asks.
//! - **Thinking round-trip:** `thinking` blocks (with their `signature`) and `redacted_thinking` blocks must go back
//!   unchanged, in their place among the reply's blocks, or the API refuses the turn (or, with preserved thinking,
//!   drops what the model reasoned). The reply's whole block order is kept on the assistant turn
//!   ([`ProviderEvent::Reasoning`]: the thinking blocks as they came, text blocks, and `tool_use` markers by id) and
//!   replayed in that order. If the turn no longer matches it (its text or calls changed: a continued drop), the
//!   thinking blocks go first, then the text, then the calls. Another provider's reasoning (OpenRouter's, the
//!   Responses API's) holds none of these blocks and is left out.
//! - **Prompt caching** with explicit `cache_control` breakpoints (#56 did the same through OpenRouter), at most
//!   [`MAX_BREAKPOINTS`]: the last tool, the system prompt, and the last block of the last two user messages (the tail
//!   of this request, and the tail of the request before it, so the read point holds even when a step appends many
//!   blocks). A marker isn't part of the cached bytes, so moving the tail marker forward keeps the prefix.
//! - **Usage:** `input_tokens` is only the uncached remainder; Marv's prompt count is `input + cache_creation +
//!   cache_read`, `cached_tokens` the reads and `cache_write_tokens` the writes. The response carries no charge: the
//!   session estimates it from the model's prices ([`CLAUDE_MODELS`]), shown as an estimate (`~$`).
//! - **Thinking:** `reasoningEffort` becomes `output_config.effort` with adaptive thinking on the 4.6 and later models
//!   (summaries shown, `display: "summarized"`, except on 4.6, which summarizes by default), and a `budget_tokens`
//!   budget on the older ones ([`budget_for`]). See [`thinking_for`].
//! - **Retries** as in [`crate::openai_compat`] (the loop helpers are shared): network errors, drops, stalls, 429,
//!   502/503/504 and **529 (overloaded)** up to [`MAX_ATTEMPTS`], honouring `retry-after`; an `overloaded_error` or
//!   `api_error` event mid-stream is retried like a drop; a drop after text continues (#64); one retry after a
//!   degenerate reply (#96). A stream that ends without `message_stop` is a drop.
//! - **Errors** say what to do ([`anthropic_error`]): a spent credit balance (a 400 on Anthropic's side) is said as
//!   such, with where to add credits; a refused key names `/setup`; a refusal (`stop_reason: "refusal"`) ends the turn
//!   with a plain message.
//! - The key goes in `x-api-key`, to [`API_BASE_URL`] only for the built-in provider (`crate::anthropic_options`
//!   ignores a config's `baseUrl`); a custom endpoint's key goes to its own `baseUrl`.
//! - **#175 images**: a user turn's images become `image` blocks (`source: {type: "base64", media_type, data}`) ahead
//!   of its text block, as Anthropic advises. The tail breakpoints still go on each user message's last block.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::time::Duration;

use futures::StreamExt;
use marv_core::{ChatTurn, ProviderEvent, ReplyEnd, RetryCause, ToolCall, ToolChoice, ToolSpec, Usage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;
use tokio_util::sync::CancellationToken;

use crate::degenerate::DegenerateGuard;
use crate::errors::{ErrorHints, http_error, unreachable};
use crate::models::{ModelInfo, ReasoningSupport};
use crate::openai_compat::{
    DropCause, Emit, Flow, Incomplete, Read, after_degenerate, backoff, channel_stream, is_network_failure, keep_or_restart,
    read_error_body, root_cause, status_wait, until_cancelled, with_continuation,
};
use crate::retry::{BodyError, MAX_ATTEMPTS, RetryTiming, idle_guard, retriable_http_status, sleep_abortable};
use crate::sse::parse_sse;
use crate::{EventStream, Provider, ReasoningEffort, StreamOptions};

/// Anthropic's API. The built-in provider's key goes here and nowhere else.
pub const API_BASE_URL: &str = "https://api.anthropic.com/v1";

/// The `anthropic-version` header: the stable version every model and gateway takes. Marv sends no sampling fields,
/// so the later version's removals don't touch it.
pub const API_VERSION: &str = "2023-06-01";

/// The most `cache_control` breakpoints one request may carry (the API refuses a fifth).
pub const MAX_BREAKPOINTS: usize = 4;

/// What one Claude model costs and can do: (id, context window, most output tokens, USD per million tokens in, out,
/// cache read, cache write (5-minute)).
pub type ClaudeModel = (&'static str, u64, u64, f64, f64, f64, f64);

/// Anthropic's published prices for the models Marv knows (platform.claude.com pricing, 2026-12). Used for the cost
/// estimate (the response carries no charge) and, without a key, as the model list. Cache writes are 1.25x the input
/// price (5-minute entries, the only kind Marv asks for). Haiku 5.5 costs more past 100K prompt tokens ($0.50 / $2.50):
/// the table has the lower price, so a long Haiku session's estimate is low. The first entry is the default.
pub const CLAUDE_MODELS: &[ClaudeModel] = &[
    ("claude-opus-5-6", 1_000_000, 128_000, 4.0, 20.0, 0.20, 5.0),
    ("claude-sonnet-5-6", 1_000_000, 128_000, 2.0, 10.0, 0.10, 2.5),
    ("claude-fable-5-2", 1_000_000, 128_000, 8.0, 40.0, 0.20, 10.0),
    ("claude-opus-5-5", 1_000_000, 128_000, 4.0, 20.0, 0.20, 5.0),
    ("claude-sonnet-5-5", 1_000_000, 128_000, 2.0, 10.0, 0.10, 2.5),
    ("claude-haiku-5-5", 1_000_000, 128_000, 0.10, 0.50, 0.01, 0.125),
    ("claude-fable-5-1", 1_000_000, 128_000, 10.0, 50.0, 0.25, 12.5),
    ("claude-fable-5", 1_000_000, 128_000, 10.0, 50.0, 1.0, 12.5),
    ("claude-opus-5", 1_000_000, 128_000, 5.0, 25.0, 0.50, 6.25),
    ("claude-sonnet-5", 1_000_000, 128_000, 2.0, 10.0, 0.20, 2.5),
    ("claude-opus-4-8", 1_000_000, 128_000, 5.0, 25.0, 0.50, 6.25),
    ("claude-opus-4-7", 1_000_000, 128_000, 5.0, 25.0, 0.50, 6.25),
    ("claude-opus-4-6", 1_000_000, 128_000, 5.0, 25.0, 0.50, 6.25),
    ("claude-sonnet-4-6", 1_000_000, 128_000, 3.0, 15.0, 0.30, 3.75),
    ("claude-opus-4-5", 200_000, 64_000, 5.0, 25.0, 0.50, 6.25),
    ("claude-sonnet-4-5", 200_000, 64_000, 3.0, 15.0, 0.30, 3.75),
    ("claude-haiku-4-5", 200_000, 64_000, 1.0, 5.0, 0.10, 1.25),
];

/// The model setup suggests.
pub const DEFAULT_MODEL: &str = CLAUDE_MODELS[0].0;

/// Models before 4.6 think only with a fixed `budget_tokens` (no adaptive thinking, no `effort`). A dated id
/// (`claude-haiku-4-5-20251001`) counts as its model.
fn budget_thinking(model: &str) -> bool {
    [
        "claude-haiku-4-5",
        "claude-sonnet-4-5",
        "claude-opus-4-5",
        "claude-opus-4-1",
        "claude-opus-4-",
        "claude-sonnet-4-",
        "claude-3",
    ]
    .iter()
    .any(|p| model.starts_with(p))
        && !["claude-opus-4-6", "claude-opus-4-7", "claude-opus-4-8", "claude-sonnet-4-6"].iter().any(|p| model.starts_with(p))
}

/// The 4.6 models: adaptive thinking, but no `xhigh` effort, and summaries by default (no `display` field).
fn is_4_6(model: &str) -> bool {
    model.starts_with("claude-opus-4-6") || model.starts_with("claude-sonnet-4-6")
}

/// Models that always reason: `thinking: {type: "disabled"}` is refused, effort is the only control. Every Opus and
/// Sonnet since 5.5, told by its number, so a release Marv doesn't know yet counts too.
fn always_thinks(model: &str) -> bool {
    let since_5_5 = |family: &str| {
        let Some(rest) = model.strip_prefix(family) else { return false };
        let mut parts = rest.split('-').map(|p| p.parse::<u32>().unwrap_or(0));
        // A date in the minor version's place (`claude-opus-5-20260301`) is no minor version.
        let (major, minor) = (parts.next().unwrap_or(0), parts.next().filter(|m| *m < 1000).unwrap_or(0));
        (major, minor) >= (5, 5)
    };
    since_5_5("claude-opus-")
        || since_5_5("claude-sonnet-")
        || ["claude-fable-", "claude-mythos-"].iter().any(|p| model.starts_with(p))
}

/// Whether `id` is `model`, or that model with its date (`claude-haiku-4-5-20251001`). Not a later one whose name starts
/// the same: `claude-opus-5-6` isn't `claude-opus-5` (it was priced as it).
fn is_model(id: &str, model: &str) -> bool {
    id.strip_prefix(model).is_some_and(|rest| {
        rest.is_empty() || rest.strip_prefix('-').is_some_and(|date| date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// The effort levels a model takes, lowest first.
fn efforts_of(model: &str) -> Vec<ReasoningEffort> {
    use ReasoningEffort::{High, Low, Max, Medium, Xhigh};
    if is_4_6(model) { vec![Low, Medium, High, Max] } else { vec![Low, Medium, High, Xhigh, Max] }
}

/// What Marv knows about a Claude model from [`CLAUDE_MODELS`] (a dated id matches its model). A later release of a
/// model in the table (`claude-opus-5-9`) has that model's window and output limit, so the session still compacts in
/// time, but no price: an older model's would be wrong. `None`: nothing in the table is like it (the request still goes).
pub fn model_info(id: &str) -> Option<ModelInfo> {
    let exact = CLAUDE_MODELS.iter().find(|m| is_model(id, m.0));
    let like = || CLAUDE_MODELS.iter().filter(|m| id.starts_with(&format!("{}-", m.0))).max_by_key(|m| m.0.len());
    let &(_, context, max_output, price_in, price_out, read, write) = exact.or_else(like)?;
    let price = |usd: f64| exact.map(|_| usd);
    Some(ModelInfo {
        id: id.to_string(),
        tools: Some(true),
        price_in: price(price_in),
        price_out: price(price_out),
        price_cache_read: price(read),
        price_cache_write: price(write),
        context: Some(context),
        reasoning: Some(if always_thinks(id) { ReasoningSupport::Mandatory } else { ReasoningSupport::Optional }),
        efforts: Some(efforts_of(id)),
        max_output: Some(max_output),
        // #175: every Claude model in the table takes images.
        vision: Some(true),
        ..Default::default()
    })
}

/// [`CLAUDE_MODELS`] as model infos: the list without a key.
pub fn known_models() -> Vec<ModelInfo> {
    CLAUDE_MODELS.iter().filter_map(|m| model_info(m.0)).collect()
}

/// How a request asks the model to think.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Thinking {
    /// Nothing sent: the model's own default (a model that always reasons still does).
    Off,
    /// `thinking: {type: "adaptive"}`, with `output_config.effort` when set; `display: "summarized"` when `display`.
    Adaptive { effort: Option<ReasoningEffort>, display: bool },
    /// `thinking: {type: "enabled", budget_tokens}` (models before 4.6).
    Budget(u64),
}

/// The thinking budget for an effort on a model before 4.6 (at least 1024, the API's minimum).
pub fn budget_for(effort: ReasoningEffort) -> u64 {
    match effort {
        ReasoningEffort::Minimal => 1_024,
        ReasoningEffort::Low => 4_096,
        ReasoningEffort::Medium => 10_000,
        ReasoningEffort::High => 16_000,
        ReasoningEffort::Xhigh => 32_000,
        ReasoningEffort::Max => 48_000,
    }
}

/// `/think` and `reasoningEffort` for `model`. With an effort (the default is `max`, fitted per model by
/// `crate::effort_for_model`): adaptive thinking at that effort on 4.6 and later (`minimal` is sent as `low`, the
/// lowest the API takes), a budget on older models. `/think` on without an effort: adaptive at the model's own effort,
/// or a `high` budget. Neither: nothing (a model that always reasons does so at its default effort).
pub fn thinking_for(model: &str, thinking: bool, effort: Option<ReasoningEffort>) -> Thinking {
    if budget_thinking(model) {
        return match effort {
            Some(effort) => Thinking::Budget(budget_for(effort)),
            None if thinking => Thinking::Budget(budget_for(ReasoningEffort::High)),
            None => Thinking::Off,
        };
    }
    if effort.is_none() && !thinking {
        return Thinking::Off;
    }
    let effort = effort.map(|e| {
        let e = e.max(ReasoningEffort::Low);
        if is_4_6(model) && e == ReasoningEffort::Xhigh { ReasoningEffort::High } else { e }
    });
    Thinking::Adaptive { effort, display: !is_4_6(model) }
}

#[derive(Clone)]
pub struct AnthropicOptions {
    /// Shown in the status bar.
    pub name: String,
    /// Used in error messages, e.g. "Anthropic".
    pub label: String,
    /// `https://api.anthropic.com/v1`; a custom endpoint's own.
    pub base_url: String,
    pub model: String,
    /// Sent as `x-api-key`. `None`: no header (a gateway that takes its credential in `headers`).
    pub api_key: Option<String>,
    /// Extra request headers, in order (a custom endpoint's).
    pub headers: Vec<(String, String)>,
    pub thinking: Thinking,
    /// `max_tokens` (required by the API).
    pub max_tokens: u64,
    /// The model's context window, when known (the session compacts before it fills).
    pub context_length: Option<u64>,
    pub hints: ErrorHints,
    pub timing: RetryTiming,
    /// A stream silent for this long is retried (#88). Anthropic sends `ping` events while the model works.
    pub idle_timeout: Option<Duration>,
    /// #275: extra request body fields (a custom provider's `extraBody`), after Marv's own.
    pub body: serde_json::Map<String, Value>,
}

// ---- Request (wire) types. Field order here is the byte order on the wire: don't reorder. ----

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub kind: &'static str,
}

const EPHEMERAL: CacheControl = CacheControl { kind: "ephemeral" };

/// A content block Marv builds.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolUse {
        id: String,
        name: String,
        /// The model's raw JSON text (prompt cache: never re-serialized).
        input: Box<RawValue>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// #175: an image the person attached.
    Image {
        source: ImageSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolResult {
        tool_use_id: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
}

/// An `image` block's `source`: always base64 (Marv never hands the API a URL to fetch).
#[derive(Debug, Clone, Serialize)]
pub struct ImageSource {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub media_type: String,
    pub data: String,
}

/// One entry of a message's `content`: a block Marv builds, or a thinking block from an earlier reply, as it came.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Content {
    Block(Block),
    Kept(Value),
}

impl Content {
    fn mark(&mut self) {
        if let Content::Block(
            Block::Text { cache_control, .. }
            | Block::ToolUse { cache_control, .. }
            | Block::Image { cache_control, .. }
            | Block::ToolResult { cache_control, .. },
        ) = self
        {
            *cache_control = Some(EPHEMERAL);
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub role: &'static str,
    pub content: Vec<Content>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WireTool<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub input_schema: Cow<'a, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ToolChoiceParam {
    #[serde(rename = "type")]
    pub kind: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ThinkingParam {
    #[serde(rename = "type")]
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct OutputConfig {
    pub effort: ReasoningEffort,
}

/// The whole request body.
#[derive(Debug, Clone, Serialize)]
pub struct MessagesRequest<'a> {
    pub model: &'a str,
    pub max_tokens: u64,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Vec<Block>>,
    pub messages: Vec<Message>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<WireTool<'a>>,
    /// Only ever `none` (#59, the wrap-up reply); `Auto` sends nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoiceParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<OutputConfig>,
    /// #275: [`AnthropicOptions::body`], after Marv's own fields.
    #[serde(flatten)]
    pub extra: &'a serde_json::Map<String, Value>,
}

fn text_block(text: &str) -> Content {
    Content::Block(Block::Text { text: text.to_string(), cache_control: None })
}

/// An attached image (#175), or the note that it can't be read any more.
fn image_block(image: &marv_core::ImagePart) -> Content {
    if !image.present() {
        return text_block(&image.missing_note());
    }
    let source = ImageSource { kind: "base64", media_type: image.media_type.clone(), data: image.data.to_string() };
    Content::Block(Block::Image { source, cache_control: None })
}

/// The `input` of a call: the model's text when it is a JSON object (always, for a call Anthropic streamed), else
/// `{}` (a call the loop already answered as broken; the API takes only an object).
fn raw_input(arguments: &str) -> Box<RawValue> {
    let trimmed = arguments.trim();
    match serde_json::from_str::<Box<RawValue>>(trimmed) {
        Ok(raw) if trimmed.starts_with('{') => raw,
        _ => RawValue::from_string("{}".into()).expect("{} is JSON"),
    }
}

fn tool_use(call: &ToolCall) -> Content {
    Content::Block(Block::ToolUse {
        id: call.id.clone(),
        name: call.name.clone(),
        input: raw_input(&call.arguments),
        cache_control: None,
    })
}

/// The Anthropic blocks kept on a turn's reasoning, in the reply's order; `None` when it holds no thinking block (no
/// reasoning, or another provider's).
fn kept_order(reasoning: Option<&marv_core::Reasoning>) -> Option<&Vec<Value>> {
    let blocks = reasoning?.0.as_array()?;
    blocks.iter().any(is_thinking).then_some(blocks)
}

fn kind(block: &Value) -> Option<&str> {
    block.get("type").and_then(Value::as_str)
}

fn is_thinking(block: &Value) -> bool {
    matches!(kind(block), Some("thinking" | "redacted_thinking"))
}

/// An assistant turn's blocks: in the kept order when the turn still matches it, else thinking, text, calls.
fn assistant_blocks(text: &str, tool_calls: &[ToolCall], reasoning: Option<&marv_core::Reasoning>) -> Vec<Content> {
    let order = kept_order(reasoning);
    if let Some(order) = order {
        let kept_text: String = order.iter().filter(|b| kind(b) == Some("text")).filter_map(|b| b["text"].as_str()).collect();
        let kept_ids: Vec<&str> = order.iter().filter(|b| kind(b) == Some("tool_use")).filter_map(|b| b["id"].as_str()).collect();
        if kept_text == text && kept_ids.iter().copied().eq(tool_calls.iter().map(|c| c.id.as_str())) {
            let mut calls = tool_calls.iter();
            return order
                .iter()
                .filter_map(|b| match kind(b) {
                    Some("thinking" | "redacted_thinking") => Some(Content::Kept(b.clone())),
                    Some("text") => b["text"].as_str().filter(|t| !t.trim().is_empty()).map(text_block),
                    Some("tool_use") => calls.next().map(tool_use),
                    _ => None,
                })
                .collect();
        }
    }
    let mut blocks: Vec<Content> = order.into_iter().flatten().filter(|b| is_thinking(b)).cloned().map(Content::Kept).collect();
    if !text.trim().is_empty() {
        blocks.push(text_block(text));
    }
    blocks.extend(tool_calls.iter().map(tool_use));
    blocks
}

/// Marv's conversation as Messages API messages, with the tail breakpoints. Deterministic, so repeated requests
/// share a cacheable prefix.
pub fn to_messages(history: &[ChatTurn]) -> Vec<Message> {
    let mut messages: Vec<Message> = Vec::new();
    let user = |messages: &mut Vec<Message>, block: Content| match messages.last_mut() {
        Some(last) if last.role == "user" => last.content.push(block),
        _ => messages.push(Message { role: "user", content: vec![block] }),
    };
    for turn in history {
        match turn {
            ChatTurn::User { text, images } => {
                for image in images {
                    user(&mut messages, image_block(image));
                }
                // The API refuses an empty text block; a message of images alone needs none.
                if !text.trim().is_empty() {
                    user(&mut messages, text_block(text));
                } else if images.is_empty() {
                    user(&mut messages, text_block("(empty message)"));
                }
            }
            ChatTurn::Tool { call_id, text, .. } => user(
                &mut messages,
                Content::Block(Block::ToolResult { tool_use_id: call_id.clone(), content: text.clone(), cache_control: None }),
            ),
            ChatTurn::Assistant { text, tool_calls, reasoning } => {
                let content = assistant_blocks(text, tool_calls, reasoning.as_ref());
                // An assistant message with no content is refused; a turn that said nothing is left out.
                if !content.is_empty() {
                    messages.push(Message { role: "assistant", content });
                }
            }
        }
    }
    // The tail of this request and of the one before it (the user message before the latest reply).
    for message in messages.iter_mut().rev().filter(|m| m.role == "user").take(2) {
        if let Some(last) = message.content.last_mut() {
            last.mark();
        }
    }
    messages
}

/// The tools as sent, the last one marked (it caches the tool list). A schema that isn't an object schema is sent as
/// an empty object schema: the API takes only `type: "object"`.
fn wire_tools(tools: &[ToolSpec]) -> Vec<WireTool<'_>> {
    let mut wire: Vec<WireTool<'_>> = tools
        .iter()
        .map(|t| WireTool {
            name: &t.name,
            description: &t.description,
            input_schema: match t.parameters.get("type") {
                Some(_) => Cow::Borrowed(&t.parameters),
                None => Cow::Owned(serde_json::json!({"type": "object", "properties": {}})),
            },
            cache_control: None,
        })
        .collect();
    if let Some(last) = wire.last_mut() {
        last.cache_control = Some(EPHEMERAL);
    }
    wire
}

/// Builds the request body for one stream.
pub fn request_body<'a>(
    options: &'a AnthropicOptions,
    history: &[ChatTurn],
    system: Option<&str>,
    tools: &'a [ToolSpec],
    tool_choice: ToolChoice,
) -> MessagesRequest<'a> {
    let (thinking, output_config) = match options.thinking {
        Thinking::Off => (None, None),
        Thinking::Adaptive { effort, display } => (
            Some(ThinkingParam { kind: "adaptive", budget_tokens: None, display: display.then_some("summarized") }),
            effort.map(|effort| OutputConfig { effort }),
        ),
        Thinking::Budget(tokens) => (Some(ThinkingParam { kind: "enabled", budget_tokens: Some(tokens), display: None }), None),
    };
    // A budget must leave room for the answer: max_tokens is raised past it.
    let max_tokens = match options.thinking {
        Thinking::Budget(tokens) => options.max_tokens.max(tokens + 4_096),
        _ => options.max_tokens,
    };
    MessagesRequest {
        model: &options.model,
        max_tokens,
        stream: true,
        system: system
            .filter(|s| !s.trim().is_empty())
            .map(|s| vec![Block::Text { text: s.to_string(), cache_control: Some(EPHEMERAL) }]),
        messages: to_messages(history),
        tools: wire_tools(tools),
        tool_choice: (tool_choice == ToolChoice::None).then_some(ToolChoiceParam { kind: "none" }),
        thinking,
        output_config,
        extra: &options.body,
    }
}

// ---- Response (stream) types: only the fields Marv reads. ----

#[derive(Debug, Default, Deserialize)]
pub struct StreamEvent {
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub index: Option<usize>,
    #[serde(default)]
    pub content_block: Option<Value>,
    #[serde(default)]
    pub delta: Option<Value>,
    #[serde(default)]
    pub message: Option<MessageStart>,
    #[serde(default)]
    pub usage: Option<WireUsage>,
    #[serde(default)]
    pub error: Option<WireError>,
}

#[derive(Debug, Default, Deserialize)]
pub struct MessageStart {
    #[serde(default)]
    pub usage: Option<WireUsage>,
}

#[derive(Debug, Default, Deserialize)]
pub struct WireUsage {
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    pub cache_read_input_tokens: Option<u64>,
}

/// An error as Anthropic sends it: `{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct WireError {
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

/// Error types a fresh attempt may get past: retried like a drop.
fn transient(kind: Option<&str>) -> bool {
    matches!(kind, Some("overloaded_error" | "api_error" | "rate_limit_error" | "timeout_error"))
}

/// What a spent credit balance looks like: Anthropic answers it with a 400 `invalid_request_error`.
fn out_of_credits(text: &str) -> bool {
    text.to_ascii_lowercase().contains("credit balance")
}

fn credits_message(label: &str) -> String {
    format!(
        "{label}: your Anthropic account is out of credits (its credit balance is too low). Add credits at \
         console.anthropic.com/settings/billing, then try again, or choose another provider with /setup."
    )
}

/// An HTTP error as a message the user can act on: a spent balance and Anthropic's own statuses (403, 529) said
/// plainly, the rest as every adapter says them ([`http_error`]).
pub fn anthropic_error(status: u16, detail: &str, label: &str, model: &str, hints: ErrorHints) -> String {
    if out_of_credits(detail) {
        return credits_message(label);
    }
    let with = |reason: String| if detail.is_empty() { reason } else { format!("{reason}\n{detail}") };
    match status {
        403 => with(format!(
            "{label} refused the request: this API key isn't allowed to use it. Check the key's workspace and model access \
             at console.anthropic.com."
        )),
        529 => with(format!("{label} is overloaded right now (529). Try again in a minute, or pick another model with /model.")),
        _ => http_error(status, detail, label, model, hints),
    }
}

/// A block of the reply being streamed.
#[derive(Debug)]
enum Part {
    Text(String),
    /// A `tool_use` block: the index of its call in [`ReplyAssembler::calls`].
    Tool(usize),
    Thinking {
        thinking: String,
        signature: String,
    },
    /// A `redacted_thinking` block, kept as it came.
    Redacted(Value),
    Other,
}

/// Turns one response's SSE `data` payloads into [`ProviderEvent`]s. Pure (no I/O), so the stream's edge cases are
/// tested without a server.
#[derive(Debug)]
pub struct ReplyAssembler {
    label: String,
    /// The reply's blocks by index.
    parts: BTreeMap<usize, Part>,
    calls: Vec<ToolCall>,
    /// The index of a `tool_use` block that started and hasn't stopped.
    open_tool: Option<usize>,
    input: u64,
    output: u64,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    reported: bool,
    reason: Option<String>,
    refusal: Option<Value>,
    complete: bool,
    raw: Option<Vec<String>>,
    /// #64: what a dropped stream had already delivered.
    pub text_received: bool,
    /// An error a fresh attempt may get past: retried like a drop.
    pub upstream: Option<String>,
}

impl ReplyAssembler {
    pub fn new(label: impl Into<String>) -> Self {
        Self::with_debug(label, false)
    }

    /// `debug_raw` (#90): also collect the raw response payloads (sent in the Usage event).
    pub fn with_debug(label: impl Into<String>, debug_raw: bool) -> Self {
        Self {
            label: label.into(),
            parts: BTreeMap::new(),
            calls: Vec::new(),
            open_tool: None,
            input: 0,
            output: 0,
            cache_read: None,
            cache_write: None,
            reported: false,
            reason: None,
            refusal: None,
            complete: false,
            raw: debug_raw.then(Vec::new),
            text_received: false,
            upstream: None,
        }
    }

    /// #64: the reply has a tool call, mid-stream or whole (a drop now can't be continued: the calls go out only with a
    /// finished reply, so continuing from the text would lose one).
    pub fn tool_call_in_progress(&self) -> bool {
        self.open_tool.is_some() || !self.calls.is_empty()
    }

    fn usage(&mut self, usage: Option<WireUsage>) {
        let Some(u) = usage else { return };
        self.reported = true;
        self.input = u.input_tokens.unwrap_or(self.input);
        self.output = u.output_tokens.unwrap_or(self.output);
        self.cache_read = u.cache_read_input_tokens.or(self.cache_read);
        self.cache_write = u.cache_creation_input_tokens.or(self.cache_write);
    }

    fn error(&mut self, error: WireError, out: &mut Vec<ProviderEvent>) -> Flow {
        let text = error.message.clone().unwrap_or_else(|| "unknown error".into());
        if out_of_credits(&text) {
            out.push(ProviderEvent::Error(credits_message(&self.label)));
            return Flow::Stop;
        }
        let message = format!("{}: {text}", self.label);
        if transient(error.kind.as_deref()) {
            self.upstream = Some(message);
            return Flow::Broken;
        }
        out.push(ProviderEvent::Error(message));
        Flow::Stop
    }

    /// Handles one SSE event's data, pushing what it yields onto `out`.
    pub fn on_data(&mut self, data: &str, out: &mut Vec<ProviderEvent>) -> Flow {
        if let Some(raw) = &mut self.raw {
            raw.push(data.to_string());
        }
        let Ok(event) = serde_json::from_str::<StreamEvent>(data) else { return Flow::Broken };
        let str_of = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        match event.kind.as_str() {
            "message_start" => self.usage(event.message.and_then(|m| m.usage)),
            "content_block_start" => {
                let (Some(at), Some(block)) = (event.index, event.content_block) else { return Flow::Continue };
                let part = match kind(&block) {
                    Some("text") => {
                        let text = str_of(&block, "text");
                        if !text.is_empty() {
                            self.text_received = true;
                            out.push(ProviderEvent::TextDelta(text.clone()));
                        }
                        Part::Text(text)
                    }
                    Some("tool_use") => {
                        let call = ToolCall { id: str_of(&block, "id"), name: str_of(&block, "name"), arguments: String::new() };
                        // The name alone is worth showing before any arguments.
                        out.push(ProviderEvent::ToolCallDelta {
                            index: self.calls.len(),
                            name: call.name.clone(),
                            text: String::new(),
                        });
                        self.calls.push(call);
                        self.open_tool = Some(at);
                        Part::Tool(self.calls.len() - 1)
                    }
                    Some("thinking") => {
                        let thinking = str_of(&block, "thinking");
                        if !thinking.is_empty() {
                            out.push(ProviderEvent::ThinkingDelta(thinking.clone()));
                        }
                        Part::Thinking { thinking, signature: str_of(&block, "signature") }
                    }
                    Some("redacted_thinking") => Part::Redacted(block),
                    _ => Part::Other,
                };
                self.parts.insert(at, part);
            }
            "content_block_delta" => {
                let (Some(at), Some(delta)) = (event.index, event.delta) else { return Flow::Continue };
                let Some(part) = self.parts.get_mut(&at) else { return Flow::Continue };
                match (kind(&delta), part) {
                    (Some("text_delta"), Part::Text(text)) => {
                        let piece = str_of(&delta, "text");
                        if !piece.is_empty() {
                            text.push_str(&piece);
                            self.text_received = true;
                            out.push(ProviderEvent::TextDelta(piece));
                        }
                    }
                    (Some("input_json_delta"), Part::Tool(i)) => {
                        let piece = str_of(&delta, "partial_json");
                        let call = &mut self.calls[*i];
                        call.arguments.push_str(&piece);
                        out.push(ProviderEvent::ToolCallDelta { index: *i, name: call.name.clone(), text: piece });
                    }
                    (Some("thinking_delta"), Part::Thinking { thinking, .. }) => {
                        let piece = str_of(&delta, "thinking");
                        if !piece.is_empty() {
                            thinking.push_str(&piece);
                            out.push(ProviderEvent::ThinkingDelta(piece));
                        }
                    }
                    (Some("signature_delta"), Part::Thinking { signature, .. }) => {
                        signature.push_str(&str_of(&delta, "signature"))
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                if event.index.is_some() && event.index == self.open_tool {
                    self.open_tool = None;
                }
            }
            "message_delta" => {
                if let Some(delta) = &event.delta {
                    if let Some(reason) = delta.get("stop_reason").and_then(Value::as_str) {
                        self.reason = Some(reason.to_string());
                    }
                    if let Some(details) = delta.get("stop_details").filter(|d| !d.is_null()) {
                        self.refusal = Some(details.clone());
                    }
                }
                self.usage(event.usage);
            }
            "message_stop" => {
                self.complete = true;
                return Flow::Done;
            }
            "error" => return self.error(event.error.unwrap_or_default(), out),
            // `ping`, and event types Marv doesn't read.
            _ => {}
        }
        Flow::Continue
    }

    /// The reply's block order, for the assistant turn (only when it has a thinking block: nothing to send back
    /// otherwise).
    fn order(&self) -> Option<Value> {
        if !self.parts.values().any(|p| matches!(p, Part::Thinking { .. } | Part::Redacted(_))) {
            return None;
        }
        let blocks = self
            .parts
            .values()
            .filter_map(|part| match part {
                Part::Thinking { thinking, signature } => {
                    Some(serde_json::json!({"type": "thinking", "thinking": thinking, "signature": signature}))
                }
                Part::Redacted(block) => Some(block.clone()),
                Part::Text(text) => Some(serde_json::json!({"type": "text", "text": text})),
                Part::Tool(i) => Some(serde_json::json!({"type": "tool_use", "id": self.calls[*i].id})),
                Part::Other => None,
            })
            .collect();
        Some(Value::Array(blocks))
    }

    /// The body ended. Complete: the calls, the reasoning (the block order), the usage with how the reply ended (#90),
    /// and `Done` (a refusal: an error instead). Not complete: [`Incomplete`], retry.
    pub fn finish(mut self, out: &mut Vec<ProviderEvent>) -> Result<(), Incomplete> {
        if !self.complete {
            return Err(Incomplete);
        }
        let reason = self.reason.take().map(|r| {
            match r.as_str() {
                "end_turn" | "stop_sequence" => "stop",
                "tool_use" => "tool_calls",
                // The prompt and the reply filled the window: cut off, as at the output limit.
                "max_tokens" | "model_context_window_exceeded" => "length",
                other => other,
            }
            .to_string()
        });
        let order = self.order();
        for (i, mut call) in std::mem::take(&mut self.calls).into_iter().enumerate() {
            if call.id.is_empty() {
                call.id = format!("call_{i}");
            }
            // A call without arguments streams no `input_json_delta`: its input is the empty object.
            if call.arguments.trim().is_empty() {
                call.arguments = "{}".into();
            }
            out.push(ProviderEvent::ToolCall(call));
        }
        if let Some(order) = order {
            out.push(ProviderEvent::Reasoning(marv_core::Reasoning(order)));
        }
        if self.reported {
            let (read, write) = (self.cache_read.unwrap_or(0), self.cache_write.unwrap_or(0));
            out.push(ProviderEvent::Usage(
                Usage {
                    prompt_tokens: self.input + read + write,
                    completion_tokens: self.output,
                    cached_tokens: self.cache_read,
                    cache_write_tokens: self.cache_write,
                    cost: None,
                },
                ReplyEnd { finish_reason: reason.clone(), raw_response: self.raw.as_ref().map(|raw| raw.join("\n")) },
            ));
        }
        if reason.as_deref() == Some("refusal") {
            let category = self.refusal.as_ref().and_then(|d| d.get("category")).and_then(Value::as_str);
            let why = category.map(|c| format!(" (category: {c})")).unwrap_or_default();
            out.push(ProviderEvent::Error(format!(
                "{}: Claude declined to continue this request{why}. Rephrase it, or pick another model with /model.",
                self.label
            )));
            return Ok(());
        }
        out.push(ProviderEvent::Done { reason });
        Ok(())
    }
}

/// The Messages API adapter.
pub struct AnthropicProvider {
    pub options: AnthropicOptions,
    pub client: reqwest::Client,
}

impl AnthropicProvider {
    pub fn new(options: AnthropicOptions) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            // Per read, not for the whole reply.
            .read_timeout(Duration::from_secs(300))
            .build()
            .unwrap_or_default();
        Self { options, client }
    }
}

impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        &self.options.name
    }

    fn context_length(&self) -> Option<u64> {
        self.options.context_length
    }

    fn stream(&self, history: &[ChatTurn], options: StreamOptions) -> EventStream {
        let outgoing = Outgoing {
            history: history.to_vec(),
            system: options.system,
            tools: options.tools,
            tool_choice: options.tool_choice,
            note: None,
        };
        let (client, mut adapter, cancel, debug_raw) =
            (self.client.clone(), self.options.clone(), options.cancel, options.debug_raw);
        // marv-rs: a lower effort for this one request (`StreamOptions::effort_cap`); never raised or added. Changing
        // the effort costs this request its cached conversation (the system prompt and tools still hit).
        if let Some(cap) = options.effort_cap {
            adapter.thinking = match adapter.thinking {
                Thinking::Adaptive { effort: Some(e), display } => Thinking::Adaptive { effort: Some(e.min(cap)), display },
                Thinking::Budget(tokens) => Thinking::Budget(tokens.min(budget_for(cap))),
                other => other,
            };
        }
        channel_stream(move |emit| run(client, adapter, outgoing, cancel, debug_raw, emit))
    }
}

/// What one stream sends, owned so the returned stream is `'static`.
struct Outgoing {
    history: Vec<ChatTurn>,
    system: Option<String>,
    tools: Vec<ToolSpec>,
    tool_choice: ToolChoice,
    /// #96: sent after the history once a reply degenerated.
    note: Option<&'static str>,
}

impl Outgoing {
    fn body(&mut self, options: &AnthropicOptions, kept: &str) -> Vec<u8> {
        let Self { history, system, tools, tool_choice, note } = self;
        with_continuation(history, *note, kept, |history| {
            let request = request_body(options, history, system.as_deref(), tools, *tool_choice);
            serde_json::to_vec(&request).expect("a request body is plain JSON")
        })
    }
}

/// Whether an HTTP status is retried: the usual ones, and Anthropic's 529 (overloaded).
pub fn retriable(status: u16) -> bool {
    retriable_http_status(status) || status == 529
}

/// The retry loop: [`MAX_ATTEMPTS`] for network errors, drops, stalls and 429/502/503/504/529; once more after a
/// degenerate reply.
async fn run(
    client: reqwest::Client,
    o: AnthropicOptions,
    mut outgoing: Outgoing,
    cancel: CancellationToken,
    debug_raw: bool,
    emit: Emit,
) {
    let label = o.label.as_str();
    let url = format!("{}/messages", o.base_url);
    let mut kept = String::new();
    let mut cause = RetryCause::Dropped;
    let (mut attempt, mut announce, mut degenerate_retries) = (0, false, 0);
    loop {
        if cancel.is_cancelled() {
            return;
        }
        attempt += 1;
        if announce {
            emit.retry(label, attempt - 1, !kept.is_empty(), std::mem::take(&mut cause));
        }
        announce = true;

        let mut request =
            client.post(&url).header(reqwest::header::CONTENT_TYPE, "application/json").header("anthropic-version", API_VERSION);
        if let Some(key) = &o.api_key {
            request = request.header("x-api-key", key);
        }
        for (name, value) in &o.headers {
            request = request.header(name, value);
        }
        let body = outgoing.body(&o, &kept);
        let Some(sent) = until_cancelled(&cancel, request.body(body).send()).await else { return };
        let response = match sent {
            Ok(response) => response,
            Err(err) => {
                if attempt < MAX_ATTEMPTS && is_network_failure(&err) {
                    if sleep_abortable(backoff(o.timing, attempt), &cancel).await {
                        return;
                    }
                    continue;
                }
                emit.send(ProviderEvent::Error(unreachable(label, &o.base_url, &root_cause(&err), None)));
                return;
            }
        };

        let status = response.status().as_u16();
        if response.status().is_success() {
            match read_reply(response, label, o.idle_timeout, &cancel, debug_raw, &emit).await {
                Read::Finished => return,
                Read::Degenerate { discarded } => {
                    if !after_degenerate(label, discarded, &mut degenerate_retries, &mut kept, &mut outgoing.note, &emit) {
                        return;
                    }
                    (attempt, announce) = (attempt - 1, false);
                    continue;
                }
                Read::Dropped { text, tool_call_in_progress, cause: dropped } => {
                    keep_or_restart(&mut kept, &text, tool_call_in_progress);
                    if matches!(dropped, DropCause::Stalled(_)) {
                        cause = RetryCause::Stalled;
                    }
                    if attempt < MAX_ATTEMPTS {
                        if sleep_abortable(backoff(o.timing, attempt), &cancel).await {
                            return;
                        }
                        continue;
                    }
                    emit.send(ProviderEvent::Error(dropped.final_message(label)));
                    return;
                }
            }
        }

        // `retry-after` (whole seconds) is honoured, else the backoff.
        let wait = status_wait(&response, o.timing, attempt);
        let Some((detail, _)) = read_error_body(response, &cancel).await else { return };
        if retriable(status) && attempt < MAX_ATTEMPTS {
            cause = RetryCause::of_status(status);
            if sleep_abortable(wait, &cancel).await {
                return;
            }
            continue;
        }
        emit.send(ProviderEvent::Error(anthropic_error(status, &detail, label, &o.model, o.hints)));
        return;
    }
}

/// Parses the SSE body, sending events as they come.
async fn read_reply(
    response: reqwest::Response,
    label: &str,
    idle: Option<Duration>,
    cancel: &CancellationToken,
    debug_raw: bool,
    emit: &Emit,
) -> Read {
    let mut assembler = ReplyAssembler::with_debug(label, debug_raw);
    let mut guard = DegenerateGuard::default();
    let mut text = String::new();
    let mut out = Vec::new();
    let mut data = Box::pin(parse_sse(idle_guard(response.bytes_stream(), idle)));
    loop {
        let Some(next) = until_cancelled(cancel, data.next()).await else { return Read::Finished };
        let flow = match next {
            None => break,
            Some(Err(BodyError::Stalled(idle))) => {
                return Read::Dropped {
                    text,
                    tool_call_in_progress: assembler.tool_call_in_progress(),
                    cause: DropCause::Stalled(idle),
                };
            }
            Some(Err(BodyError::Transport(_))) => Flow::Broken,
            Some(Ok(data)) => assembler.on_data(&data, &mut out),
        };
        if out.iter().any(|event| guard.check(event)) {
            return Read::Degenerate { discarded: guard.streamed() };
        }
        emit.forward(&mut out, &mut text);
        match flow {
            Flow::Continue => {}
            Flow::Done => break,
            Flow::Stop => return Read::Finished,
            Flow::Broken => {
                let cause = assembler.upstream.take().map_or(DropCause::Dropped, DropCause::Upstream);
                return Read::Dropped { text, tool_call_in_progress: assembler.tool_call_in_progress(), cause };
            }
        }
    }
    let tool_call_in_progress = assembler.tool_call_in_progress();
    let finished = assembler.finish(&mut out);
    emit.forward(&mut out, &mut text);
    match finished {
        Ok(()) => Read::Finished,
        Err(Incomplete) => Read::Dropped { text, tool_call_in_progress, cause: DropCause::Dropped },
    }
}

// ---- The model list. ----

#[derive(Deserialize)]
struct ModelPage {
    #[serde(default)]
    data: Vec<ListedModel>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    last_id: Option<String>,
}

#[derive(Deserialize)]
struct ListedModel {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    max_input_tokens: Option<u64>,
    #[serde(default)]
    max_tokens: Option<u64>,
}

/// The models a key can use: `GET {base_url}/models` (every page), with Marv's prices and thinking details for the
/// models in [`CLAUDE_MODELS`], and the window and output limit the list gives. Errors are plain messages.
pub async fn list_models(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    headers: &[(String, String)],
) -> Result<Vec<ModelInfo>, String> {
    let url = format!("{base_url}/models");
    let mut models = Vec::new();
    let mut after: Option<String> = None;
    // A page cap, so a list that never ends can't hang setup.
    for _ in 0..20 {
        let mut request = client.get(&url).query(&[("limit", "1000")]).header("anthropic-version", API_VERSION);
        if let Some(after) = &after {
            request = request.query(&[("after_id", after.as_str())]);
        }
        if let Some(key) = api_key {
            request = request.header("x-api-key", key);
        }
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let response = request.send().await.map_err(|e| format!("{url}: {e}"))?;
        let status = response.status().as_u16();
        if status == 401 || status == 403 {
            return Err(format!("Anthropic rejected the API key ({url} returned {status})."));
        }
        if !response.status().is_success() {
            return Err(format!("{url} returned {status}"));
        }
        let page: ModelPage = response.json().await.map_err(|e| format!("{url}: {e}"))?;
        models.extend(page.data.into_iter().map(|m| {
            let mut info = model_info(&m.id).unwrap_or_else(|| ModelInfo {
                id: m.id.clone(),
                tools: Some(true),
                reasoning: Some(if always_thinks(&m.id) { ReasoningSupport::Mandatory } else { ReasoningSupport::Optional }),
                vision: Some(true),
                ..Default::default()
            });
            info.context = m.max_input_tokens.or(info.context);
            info.max_output = m.max_tokens.or(info.max_output);
            info.name = m.display_name;
            info
        }));
        match page.last_id {
            Some(last) if page.has_more => after = Some(last),
            _ => break,
        }
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> AnthropicOptions {
        AnthropicOptions {
            name: "t".into(),
            label: "Anthropic".into(),
            base_url: "http://unused".into(),
            model: "claude-x".into(),
            api_key: Some("k".into()),
            headers: Vec::new(),
            thinking: Thinking::Off,
            max_tokens: 32_000,
            context_length: None,
            hints: ErrorHints::default(),
            timing: RetryTiming::default(),
            idle_timeout: None,
            body: Default::default(),
        }
    }

    fn call(id: &str, args: &str) -> ToolCall {
        ToolCall { id: id.into(), name: "read_file".into(), arguments: args.into() }
    }

    fn tools() -> Vec<ToolSpec> {
        ["a", "b"]
            .iter()
            .map(|n| ToolSpec { name: n.to_string(), description: "d".into(), parameters: serde_json::json!({"type": "object"}) })
            .collect()
    }

    fn body(history: &[ChatTurn], system: Option<&str>, o: &AnthropicOptions) -> Value {
        let tools = tools();
        serde_json::to_value(request_body(o, history, system, &tools, ToolChoice::Auto)).unwrap()
    }

    fn breakpoints(body: &Value) -> usize {
        body.to_string().matches("\"cache_control\"").count()
    }

    #[test]
    fn the_body_has_system_blocks_tools_and_no_unset_fields() {
        let o = options();
        let tools = tools();
        let history = vec![ChatTurn::user("hi")];
        let body = serde_json::to_string(&request_body(&o, &history, Some("SYS"), &tools, ToolChoice::Auto)).unwrap();
        assert_eq!(
            body,
            concat!(
                r#"{"model":"claude-x","max_tokens":32000,"stream":true,"#,
                r#""system":[{"type":"text","text":"SYS","cache_control":{"type":"ephemeral"}}],"#,
                r#""messages":[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]}],"#,
                r#""tools":[{"name":"a","description":"d","input_schema":{"type":"object"}},"#,
                r#"{"name":"b","description":"d","input_schema":{"type":"object"},"cache_control":{"type":"ephemeral"}}]}"#
            )
        );
        let body = serde_json::to_value(request_body(&o, &history, None, &tools, ToolChoice::None)).unwrap();
        assert_eq!(body["tool_choice"], serde_json::json!({"type": "none"}));
        assert_eq!(body.get("system"), None);
        assert!(!body.to_string().contains("temperature") && body.get("thinking").is_none());
    }

    /// Breakpoints: the last tool, the system prompt, and the tails of this request and the one before; never more
    /// than four, and the earlier messages keep their bytes.
    #[test]
    fn cache_breakpoints_go_on_tools_system_and_the_last_two_user_tails() {
        let o = options();
        let history = vec![
            ChatTurn::user("first"),
            ChatTurn::Assistant { text: "".into(), tool_calls: vec![call("t1", r#"{"path":"a"}"#)], reasoning: None },
            ChatTurn::Tool { call_id: "t1".into(), name: "read_file".into(), text: "A".into() },
            ChatTurn::Assistant { text: "".into(), tool_calls: vec![call("t2", r#"{"path":"b"}"#)], reasoning: None },
            ChatTurn::Tool { call_id: "t2".into(), name: "read_file".into(), text: "B".into() },
        ];
        let b = body(&history, Some("SYS"), &o);
        assert_eq!(breakpoints(&b), MAX_BREAKPOINTS);
        let messages = b["messages"].as_array().unwrap();
        assert!(messages[0]["content"][0].get("cache_control").is_none(), "only the last two user messages");
        assert_eq!(messages[2]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(messages[4]["content"][0]["cache_control"]["type"], "ephemeral");
        assert!(messages[1]["content"][0].get("cache_control").is_none(), "assistant blocks aren't marked");
        // Without a system prompt, three.
        assert_eq!(breakpoints(&body(&history, None, &o)), 3);
        // The next request: the messages so far keep their content; only the markers move (they aren't cached bytes).
        let mut longer = history.clone();
        longer.push(ChatTurn::Assistant { text: "done".into(), tool_calls: vec![], reasoning: None });
        longer.push(ChatTurn::user("next"));
        let next = body(&longer, Some("SYS"), &o);
        let unmarked = |v: &Value| v.to_string().replace(r#""cache_control":{"type":"ephemeral"},"#, "");
        let first_five = |v: &Value| v["messages"].as_array().unwrap()[..5].iter().map(unmarked).collect::<Vec<_>>();
        assert_eq!(first_five(&next), first_five(&b));
        assert_eq!(breakpoints(&next), MAX_BREAKPOINTS);
    }

    #[test]
    fn tool_results_merge_into_one_user_message_with_the_text_after_them() {
        let history = vec![
            ChatTurn::user("go"),
            ChatTurn::Assistant {
                text: "Reading both.".into(),
                tool_calls: vec![call("t1", r#"{"path": "a"}"#), call("t2", "{}")],
                reasoning: None,
            },
            ChatTurn::Tool { call_id: "t1".into(), name: "read_file".into(), text: "A".into() },
            ChatTurn::Tool { call_id: "t2".into(), name: "read_file".into(), text: "".into() },
            ChatTurn::user("note"),
        ];
        let messages = serde_json::to_value(to_messages(&history)).unwrap();
        assert_eq!(messages.as_array().unwrap().len(), 3);
        assert_eq!(
            messages[1],
            serde_json::json!({"role": "assistant", "content": [
                {"type": "text", "text": "Reading both."},
                {"type": "tool_use", "id": "t1", "name": "read_file", "input": {"path": "a"}},
                {"type": "tool_use", "id": "t2", "name": "read_file", "input": {}}
            ]})
        );
        let kinds: Vec<&str> = messages[2]["content"].as_array().unwrap().iter().map(|b| b["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["tool_result", "tool_result", "text"]);
        assert!(messages[2]["content"][1].get("content").is_none(), "an empty result sends no content");
        // The model's argument text goes out as it came (spaces and all).
        assert!(serde_json::to_string(&to_messages(&history)).unwrap().contains(r#""input":{"path": "a"}"#));
    }

    #[test]
    fn thinking_maps_effort_to_adaptive_or_a_budget_per_model() {
        use ReasoningEffort::*;
        assert_eq!(thinking_for("claude-opus-5-5", false, Some(Max)), Thinking::Adaptive { effort: Some(Max), display: true });
        assert_eq!(
            thinking_for("claude-sonnet-4-6", false, Some(Xhigh)),
            Thinking::Adaptive { effort: Some(High), display: false },
            "4.6 has no xhigh and summarizes by default"
        );
        assert_eq!(
            thinking_for("claude-sonnet-5-5", false, Some(Minimal)),
            Thinking::Adaptive { effort: Some(Low), display: true }
        );
        assert_eq!(thinking_for("claude-sonnet-5-5", false, None), Thinking::Off);
        assert_eq!(thinking_for("claude-sonnet-5-5", true, None), Thinking::Adaptive { effort: None, display: true });
        assert_eq!(thinking_for("claude-haiku-4-5-20251001", false, Some(Medium)), Thinking::Budget(10_000));
        assert_eq!(thinking_for("claude-haiku-4-5", true, None), Thinking::Budget(16_000));
        assert_eq!(thinking_for("claude-opus-4-5", false, None), Thinking::Off);

        let o = AnthropicOptions { thinking: Thinking::Adaptive { effort: Some(High), display: true }, ..options() };
        let b = body(&[], None, &o);
        assert_eq!(b["thinking"], serde_json::json!({"type": "adaptive", "display": "summarized"}));
        assert_eq!(b["output_config"], serde_json::json!({"effort": "high"}));
        let o = AnthropicOptions { thinking: Thinking::Budget(48_000), max_tokens: 32_000, ..options() };
        let b = body(&[], None, &o);
        assert_eq!(b["thinking"], serde_json::json!({"type": "enabled", "budget_tokens": 48000}));
        assert_eq!(b["max_tokens"], 52_096, "room for the answer past the budget");
    }

    fn run(chunks: &[&str]) -> (Vec<ProviderEvent>, Result<(), Incomplete>) {
        let mut assembler = ReplyAssembler::new("Anthropic");
        let mut out = Vec::new();
        for data in chunks {
            match assembler.on_data(data, &mut out) {
                Flow::Continue => {}
                Flow::Done => break,
                Flow::Stop => return (out, Ok(())),
                Flow::Broken => return (out, Err(Incomplete)),
            }
        }
        let result = assembler.finish(&mut out);
        (out, result)
    }

    const START: &str = r#"{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":10,"cache_creation_input_tokens":200,"cache_read_input_tokens":3000,"output_tokens":1}}}"#;
    const STOP: &str = r#"{"type":"message_stop"}"#;

    #[test]
    fn streams_text_and_reports_cache_reads_and_writes() {
        let (events, result) = run(&[
            START,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"ping"}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}"#,
            STOP,
        ]);
        assert_eq!(result, Ok(()));
        assert_eq!(
            events,
            vec![
                ProviderEvent::TextDelta("Hel".into()),
                ProviderEvent::TextDelta("lo".into()),
                ProviderEvent::Usage(
                    Usage {
                        prompt_tokens: 3210,
                        completion_tokens: 7,
                        cached_tokens: Some(3000),
                        cache_write_tokens: Some(200),
                        cost: None
                    },
                    ReplyEnd { finish_reason: Some("stop".into()), raw_response: None }
                ),
                ProviderEvent::Done { reason: Some("stop".into()) },
            ]
        );
    }

    #[test]
    fn assembles_tool_calls_from_json_deltas_keeping_the_raw_text() {
        let (events, result) = run(&[
            START,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"read_file","input":{}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\": "}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"a.ts\"}"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_2","name":"glob","input":{}}}"#,
            r#"{"type":"content_block_stop","index":1}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":20}}"#,
            STOP,
        ]);
        assert_eq!(result, Ok(()));
        assert_eq!(events[0], ProviderEvent::ToolCallDelta { index: 0, name: "read_file".into(), text: "".into() });
        let calls: Vec<_> =
            events.iter().filter_map(|e| if let ProviderEvent::ToolCall(c) = e { Some(c.clone()) } else { None }).collect();
        assert_eq!(
            calls,
            vec![
                ToolCall { id: "toolu_1".into(), name: "read_file".into(), arguments: r#"{"path": "a.ts"}"#.into() },
                ToolCall { id: "toolu_2".into(), name: "glob".into(), arguments: "{}".into() },
            ]
        );
        assert!(!events.iter().any(|e| matches!(e, ProviderEvent::Reasoning(_))), "no thinking, nothing to keep");
        assert_eq!(events.last(), Some(&ProviderEvent::Done { reason: Some("tool_calls".into()) }));
    }

    /// Thinking blocks come back with their signatures, in the reply's order (interleaved with the calls), and
    /// `redacted_thinking` as it came.
    #[test]
    fn thinking_signatures_round_trip_in_the_replys_order() {
        let (events, _) = run(&[
            START,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Look at a."}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-1"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"read_file","input":{}}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#,
            r#"{"type":"content_block_stop","index":1}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"redacted_thinking","data":"enc"}}"#,
            r#"{"type":"content_block_stop","index":2}"#,
            r#"{"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"toolu_2","name":"read_file","input":{}}}"#,
            r#"{"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"p\":1}"}}"#,
            r#"{"type":"content_block_stop","index":3}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":20}}"#,
            STOP,
        ]);
        assert!(events.contains(&ProviderEvent::ThinkingDelta("Look at a.".into())));
        let reasoning = events.iter().find_map(|e| if let ProviderEvent::Reasoning(r) = e { Some(r.clone()) } else { None });
        let calls: Vec<ToolCall> =
            events.iter().filter_map(|e| if let ProviderEvent::ToolCall(c) = e { Some(c.clone()) } else { None }).collect();
        let history = vec![
            ChatTurn::user("go"),
            ChatTurn::Assistant { text: String::new(), tool_calls: calls.clone(), reasoning: reasoning.clone() },
            ChatTurn::Tool { call_id: "toolu_1".into(), name: "read_file".into(), text: "x".into() },
            ChatTurn::Tool { call_id: "toolu_2".into(), name: "read_file".into(), text: "y".into() },
        ];
        let messages = serde_json::to_value(to_messages(&history)).unwrap();
        assert_eq!(
            messages[1]["content"],
            serde_json::json!([
                {"type": "thinking", "thinking": "Look at a.", "signature": "sig-1"},
                {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {}},
                {"type": "redacted_thinking", "data": "enc"},
                {"type": "tool_use", "id": "toolu_2", "name": "read_file", "input": {"p": 1}}
            ])
        );
        // A turn that no longer matches the order (another call): thinking first, then the calls.
        let changed =
            vec![ChatTurn::user("go"), ChatTurn::Assistant { text: "x".into(), tool_calls: vec![calls[0].clone()], reasoning }];
        let kinds: Vec<String> = serde_json::to_value(to_messages(&changed)).unwrap()[1]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(kinds, ["thinking", "redacted_thinking", "text", "tool_use"]);
        // Another provider's reasoning has no thinking block: left out.
        let other = marv_core::Reasoning(serde_json::json!([{"type": "reasoning.text", "text": "hm"}]));
        let turn = [ChatTurn::Assistant { text: "ok".into(), tool_calls: vec![], reasoning: Some(other) }];
        assert_eq!(
            serde_json::to_value(to_messages(&turn)).unwrap()[0]["content"],
            serde_json::json!([{"type": "text", "text": "ok"}])
        );
    }

    #[test]
    fn errors_mid_stream_are_retried_when_temporary_and_said_plainly_otherwise() {
        let (events, result) = run(&[START, r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#]);
        assert_eq!(result, Err(Incomplete));
        assert!(!events.iter().any(|e| matches!(e, ProviderEvent::Error(_))));
        let (events, _) = run(&[r#"{"type":"error","error":{"type":"invalid_request_error","message":"Bad input"}}"#]);
        assert_eq!(events.last(), Some(&ProviderEvent::Error("Anthropic: Bad input".into())));
        let (_, result) =
            run(&[START, r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"hal"}}"#]);
        assert_eq!(result, Err(Incomplete), "no message_stop: a drop");
        let (events, _) = run(&[
            START,
            r#"{"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"type":"refusal","category":"cyber"}}}"#,
            STOP,
        ]);
        assert!(
            matches!(events.last(), Some(ProviderEvent::Error(m)) if m.contains("declined") && m.contains("cyber")),
            "{events:?}"
        );
    }

    #[test]
    fn http_errors_say_what_to_do() {
        let hints = ErrorHints::default();
        let credit = "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits.";
        let m = anthropic_error(400, credit, "Anthropic", "claude-x", hints);
        assert!(m.contains("out of credits") && m.contains("console.anthropic.com/settings/billing"), "{m}");
        let m = anthropic_error(401, "invalid x-api-key", "Anthropic", "claude-x", hints);
        assert!(m.starts_with("Anthropic rejected the API key. Run /setup"), "{m}");
        assert!(anthropic_error(529, "Overloaded", "Anthropic", "m", hints).contains("overloaded"));
        assert!(anthropic_error(403, "", "Anthropic", "m", hints).contains("isn't allowed"));
        assert!(anthropic_error(404, "", "Anthropic", "claude-x", hints).contains("wasn't found"));
        assert!(retriable(529) && retriable(429) && !retriable(400) && !retriable(500));
    }

    #[test]
    fn the_price_table_knows_dated_ids_and_marks_models_that_always_think() {
        let opus = model_info("claude-opus-5-5").unwrap();
        assert_eq!((opus.price_in, opus.price_out, opus.price_cache_read), (Some(4.0), Some(20.0), Some(0.20)));
        assert_eq!(opus.reasoning, Some(ReasoningSupport::Mandatory));
        let haiku = model_info("claude-haiku-4-5-20251001").unwrap();
        assert_eq!((haiku.context, haiku.max_output, haiku.price_cache_write), (Some(200_000), Some(64_000), Some(1.25)));
        assert_eq!(model_info("claude-opus-5").unwrap().price_in, Some(5.0), "not claude-opus-5-5's");
        for (id, price) in [
            ("claude-opus-5-6", (4.0, 20.0, 0.20)),
            ("claude-sonnet-5-6", (2.0, 10.0, 0.10)),
            ("claude-fable-5-2", (8.0, 40.0, 0.20)),
            ("claude-sonnet-5-5", (2.0, 10.0, 0.10)),
        ] {
            let m = model_info(id).unwrap();
            assert_eq!((m.price_in, m.price_out, m.price_cache_read), (Some(price.0), Some(price.1), Some(price.2)), "{id}");
        }
        for id in ["claude-opus-5-6", "claude-sonnet-5-6", "claude-opus-5-99", "claude-sonnet-6", "claude-fable-5-2"] {
            assert!(always_thinks(id), "{id} refuses `disabled`");
        }
        for id in ["claude-opus-5", "claude-opus-5-20260301", "claude-haiku-5-5", "claude-sonnet-4-6"] {
            assert!(!always_thinks(id), "{id}");
        }
        // A release Marv doesn't know yet: no price rather than an older model's, but a window to compact by.
        let later = model_info("claude-opus-5-99").unwrap();
        assert_eq!((later.price_in, later.price_out, later.price_cache_read, later.price_cache_write), (None, None, None, None));
        assert_eq!((later.context, later.max_output), (Some(1_000_000), Some(128_000)));
        assert!(model_info("claude-future-9").is_none() && model_info("gpt-x").is_none());
        assert_eq!(known_models()[0].id, DEFAULT_MODEL);
    }
}
