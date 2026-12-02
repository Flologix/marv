//! `/context` (#311, new in marv-rs): what fills the context window, by category, and the largest single items.
//!
//! [`breakdown`] is pure: the session hands it what the next request would send ([`crate::MarvSession::context_breakdown`])
//! and it returns numbers, which `/context` renders ([`context_report`]) and `marv -p --output json` puts in its usage
//! block (`usage.context`), for Marv OS to show per chat.
//!
//! - **One estimator.** Every count is `marv_core::estimate_tokens` (about four characters a token), the one compaction
//!   and overflow recovery budget with, so `/context` agrees with when compaction fires. No tokenizer: each provider
//!   counts differently anyway.
//! - **Scaled to the provider's count** when the last request reported one (`reported`): each category is multiplied by
//!   `reported / estimated`, so the total matches what the provider said and the split stays the estimate's. Only
//!   within [`SCALE_RANGE`]: further off, the history has changed since (a compaction, a long tool result), and the
//!   estimate is shown as it is.
//! - A tool spec counts as its JSON (`ToolSpec` serialized), as `fixed_step` counts them for overflow recovery.

use marv_core::{ChatTurn, ToolSpec, estimate_tokens};
use serde::Serialize;

use crate::prompt::PromptParts;

/// How far the provider's count may be from the estimate and still scale it.
pub const SCALE_RANGE: (f64, f64) = (0.5, 2.0);
/// How many single items [`ContextBreakdown::largest`] lists.
pub const LARGEST: usize = 5;
/// The longest label a listed item gets (characters).
const LABEL_CHARS: usize = 60;
/// `marv_mcp`'s deferred tools: counted as MCP tool definitions (they stand in for the servers' own).
const DEFERRED_SERVER: &str = "tool_search + mcp_call";

/// One named count: a category's part, or a single item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContextItem {
    /// Stable, for programs: a part's id (`base`, `instructions`, a server's name…) or an item's kind (`tool`,
    /// `tool_result`, `user`, `assistant`, `instructions`…).
    pub kind: String,
    /// For people: "read_file src/main.rs", "Project instructions". Model or project text: show it through
    /// `printable()`.
    pub label: String,
    pub tokens: u64,
}

/// One category: the system prompt, built-in tools, MCP tools, or messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContextCategory {
    /// `system`, `tools`, `mcp` or `messages`.
    pub kind: String,
    pub label: String,
    /// The sum of `parts` when there are parts.
    pub tokens: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<ContextItem>,
}

/// What [`breakdown`] found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContextBreakdown {
    /// In order: system prompt, built-in tools, MCP tools, messages.
    pub categories: Vec<ContextCategory>,
    /// The [`LARGEST`] largest single items, largest first.
    pub largest: Vec<ContextItem>,
    /// The categories summed (scaled when `scaled`).
    pub total: u64,
    /// The estimate before any scaling.
    pub estimated: u64,
    /// The provider's count of the last request (prompt and reply), when it reported one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported: Option<u64>,
    /// The counts were scaled to `reported`.
    pub scaled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    /// What's left of the window, when it's known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free: Option<u64>,
}

/// What the next request would send.
pub struct ContextInput<'a> {
    pub system: &'a str,
    /// `system`'s named pieces (all empty but `base` for a caller's own prompt).
    pub parts: &'a PromptParts,
    pub specs: &'a [ToolSpec],
    pub history: &'a [ChatTurn],
    pub reported: Option<u64>,
    pub context_length: Option<u64>,
}

fn item(kind: &str, label: impl Into<String>, tokens: u64) -> ContextItem {
    ContextItem { kind: kind.into(), label: label.into(), tokens }
}

/// The server an MCP tool's spec belongs to: `mcp__<server>__<tool>`, or the deferred pair. `None`: a built-in (or the
/// caller's own) tool.
fn mcp_server(name: &str) -> Option<&str> {
    if marv_mcp::deferred::DEFERRED_NAMES.contains(&name) {
        return Some(DEFERRED_SERVER);
    }
    let rest = name.strip_prefix("mcp__")?;
    Some(rest.split_once("__").map_or(rest, |(server, _)| server))
}

/// `text` on one line, cut to [`LABEL_CHARS`].
fn short(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= LABEL_CHARS {
        return line;
    }
    format!("{}…", line.chars().take(LABEL_CHARS - 1).collect::<String>())
}

/// What a call was about, from its arguments: the path, command, URL or query it names, if any.
fn call_subject(arguments: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(arguments).ok()?;
    ["path", "file_path", "command", "url", "pattern", "query", "prompt", "name"]
        .iter()
        .find_map(|key| value.get(key).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()))
        .map(str::to_string)
}

/// The breakdown of what `input` sends.
pub fn breakdown(input: &ContextInput) -> ContextBreakdown {
    let mut largest: Vec<ContextItem> = Vec::new();

    let parts = input.parts;
    let named = [
        ("base", "Base prompt", estimate_tokens(&parts.base)),
        ("instructions", "Project instructions", estimate_tokens(&parts.instructions)),
        ("added", "Added folders", estimate_tokens(&parts.added)),
        ("memory", "Memory", estimate_tokens(&parts.memory)),
        ("skills", "Skills list", estimate_tokens(&parts.skills)),
    ];
    let named_sum: u64 = named.iter().map(|(_, _, t)| t).sum();
    // The rest of the prompt: its fixed sections, agents, MCP, web, an appended prompt. The pieces are estimated apart,
    // so rounding can put them a token or two over the whole: never negative.
    let other = estimate_tokens(input.system).saturating_sub(named_sum);
    let mut system_parts: Vec<ContextItem> = named.iter().map(|(k, l, t)| item(k, *l, *t)).collect();
    system_parts.push(item("other", "Other sections", other));
    for (kind, label, tokens) in &named[1..] {
        largest.push(item(kind, *label, *tokens));
    }

    let mut builtin = 0;
    let mut servers: Vec<ContextItem> = Vec::new();
    for spec in input.specs {
        let tokens = estimate_tokens(&serde_json::to_string(spec).unwrap_or_default());
        match mcp_server(&spec.name) {
            Some(server) => match servers.iter_mut().find(|s| s.kind == server) {
                Some(s) => s.tokens += tokens,
                None => servers.push(item(server, server, tokens)),
            },
            None => builtin += tokens,
        }
        largest.push(item("tool", format!("{} (tool definition)", short(&spec.name)), tokens));
    }

    let (mut user, mut assistant, mut results) = (0, 0, 0);
    let mut calls: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for turn in input.history {
        let tokens = marv_core::estimate_turn_tokens(turn);
        match turn {
            ChatTurn::User { text } => {
                user += tokens;
                largest.push(item("user", format!("Your message: {}", short(text)), tokens));
            }
            ChatTurn::Assistant { text, tool_calls, .. } => {
                assistant += tokens;
                for call in tool_calls {
                    calls.insert(&call.id, &call.arguments);
                }
                let label =
                    if text.trim().is_empty() { "Marv's tool calls".to_string() } else { format!("Marv: {}", short(text)) };
                largest.push(item("assistant", label, tokens));
            }
            ChatTurn::Tool { call_id, name, .. } => {
                results += tokens;
                let subject = calls.get(call_id.as_str()).and_then(|a| call_subject(a));
                let label = match subject {
                    Some(subject) => short(&format!("{name} {subject}")),
                    None => format!("{} result", short(name)),
                };
                largest.push(item("tool_result", label, tokens));
            }
        }
    }

    let mut categories = vec![
        ContextCategory { kind: "system".into(), label: "System prompt".into(), tokens: 0, parts: system_parts },
        ContextCategory { kind: "tools".into(), label: "Built-in tools".into(), tokens: builtin, parts: vec![] },
        ContextCategory { kind: "mcp".into(), label: "MCP tools".into(), tokens: 0, parts: servers },
        ContextCategory {
            kind: "messages".into(),
            label: "Messages".into(),
            tokens: 0,
            parts: vec![
                item("user", "Your messages", user),
                item("assistant", "Marv's replies", assistant),
                item("tool_results", "Tool results", results),
            ],
        },
    ];
    let sum = |categories: &mut [ContextCategory]| {
        for c in categories.iter_mut().filter(|c| !c.parts.is_empty()) {
            c.tokens = c.parts.iter().map(|p| p.tokens).sum();
        }
        categories.iter().map(|c| c.tokens).sum::<u64>()
    };
    let estimated = sum(&mut categories);

    let ratio = match input.reported {
        Some(reported) if estimated > 0 => Some(reported as f64 / estimated as f64),
        _ => None,
    };
    let scaled = ratio.is_some_and(|r| (SCALE_RANGE.0..=SCALE_RANGE.1).contains(&r));
    if let Some(r) = ratio.filter(|_| scaled) {
        let scale = |t: &mut u64| *t = (*t as f64 * r).round() as u64;
        for c in &mut categories {
            if c.parts.is_empty() {
                scale(&mut c.tokens);
            }
            c.parts.iter_mut().for_each(|p| scale(&mut p.tokens));
        }
        largest.iter_mut().for_each(|i| scale(&mut i.tokens));
    }
    let total = sum(&mut categories);

    largest.retain(|i| i.tokens > 0);
    // Stable: equal sizes keep the order they were sent in.
    largest.sort_by_key(|i| std::cmp::Reverse(i.tokens));
    largest.truncate(LARGEST);

    let context_length = input.context_length.filter(|c| *c > 0);
    ContextBreakdown {
        categories,
        largest,
        total,
        estimated,
        reported: input.reported,
        scaled,
        context_length,
        free: context_length.map(|c| c.saturating_sub(total)),
    }
}

/// "12.3k" (the status bar's way, integer rounding).
fn tokens(n: u64) -> String {
    if n < 1000 {
        n.to_string()
    } else if n < 100_000 {
        let t = (n + 50) / 100;
        if t.is_multiple_of(10) { format!("{}k", t / 10) } else { format!("{}.{}k", t / 10, t % 10) }
    } else {
        format!("{}k", (n + 500) / 1000)
    }
}

/// The bar's width in cells.
const BAR_CELLS: usize = 40;

/// A bar of `tokens` out of `of`, at least one cell when it's not nothing.
fn bar(tokens: u64, of: u64) -> String {
    if of == 0 {
        return String::new();
    }
    let cells = ((tokens as f64 / of as f64) * BAR_CELLS as f64).round() as usize;
    let cells = if tokens > 0 { cells.clamp(1, BAR_CELLS) } else { 0 };
    format!("{}{}", "█".repeat(cells), "░".repeat(BAR_CELLS - cells))
}

fn percent(tokens: u64, of: u64) -> String {
    if of == 0 { String::new() } else { format!(" ({:.0}%)", tokens as f64 * 100.0 / of as f64) }
}

/// `/context`'s text (Markdown): one line and bar per category with its parts below, free space, then the largest
/// items. Labels quote the project, servers and the conversation: all of it through `printable()`.
pub fn context_report(b: &ContextBreakdown) -> String {
    use marv_core::printable;
    let of = b.context_length.unwrap_or(b.total).max(b.total);
    let mut lines = Vec::new();
    let heading = match b.context_length {
        Some(c) => format!("**Context:** {} of {} tokens{}", tokens(b.total), tokens(c), percent(b.total, c)),
        None => format!("**Context:** {} tokens (the model's window isn't known)", tokens(b.total)),
    };
    lines.push(heading);
    let source = match (b.reported, b.scaled) {
        (Some(r), true) => format!(
            "Estimated at about 4 characters a token, scaled to the provider's count of the last request ({}).",
            tokens(r)
        ),
        (Some(r), false) => format!(
            "Estimated at about 4 characters a token. The provider counted {} on the last request; the conversation has changed since.",
            tokens(r)
        ),
        (None, _) => "Estimated at about 4 characters a token (no request yet to compare with).".into(),
    };
    lines.push(source);
    lines.push(String::new());
    lines.push("```".into());
    let row = |label: &str, t: u64| format!("{} {:<22} {:>7}{}", bar(t, of), label, tokens(t), percent(t, of));
    for c in &b.categories {
        lines.push(row(&c.label, c.tokens));
        for p in c.parts.iter().filter(|p| p.tokens > 0) {
            lines.push(format!("{:width$}   {:<20} {:>7}", "", printable(&p.label), tokens(p.tokens), width = BAR_CELLS));
        }
    }
    if let Some(free) = b.free {
        lines.push(row("Free space", free));
    }
    lines.push("```".into());
    if !b.largest.is_empty() {
        lines.push(String::new());
        lines.push("**Largest items**".into());
        for i in &b.largest {
            lines.push(format!("- {} · {}", tokens(i.tokens), printable(&i.label).replace('`', "'")));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use marv_core::ToolCall;
    use serde_json::json;

    fn spec(name: &str, description: &str) -> ToolSpec {
        ToolSpec { name: name.into(), description: description.into(), parameters: json!({"type": "object"}) }
    }

    fn sample() -> (String, PromptParts, Vec<ToolSpec>, Vec<ChatTurn>) {
        let parts = PromptParts {
            base: "You are Marv. ".repeat(20),
            instructions: "\n\n# Project instructions\n".to_string() + &"Use tabs. ".repeat(50),
            added: "\n\n# Added folders\nBesides the project, `~/notes`.".into(),
            memory: "\n\n# Memory\n- likes short replies".into(),
            skills: "\n\n# Skills\n- review: reviews".into(),
        };
        let system = format!(
            "{}{}{}{}{}\n\n# Web\nweb_fetch reads pages.",
            parts.base, parts.added, parts.memory, parts.skills, parts.instructions
        );
        let specs = vec![
            spec("read_file", "Read a file"),
            spec("bash", "Run a command"),
            spec("mcp__github__search", &"Search GitHub. ".repeat(30)),
            spec("mcp__github__issue", "Read an issue"),
            spec("mcp__linear__list", "List issues"),
        ];
        let history = vec![
            ChatTurn::User { text: "Fix the bug in main".into() },
            ChatTurn::Assistant {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: r#"{"path":"src/main.rs"}"#.into(),
                }],
                reasoning: None,
            },
            ChatTurn::Tool { call_id: "c1".into(), name: "read_file".into(), text: "fn main() {}\n".repeat(400) },
            ChatTurn::Assistant { text: "Fixed it.".into(), tool_calls: vec![], reasoning: None },
        ];
        (system, parts, specs, history)
    }

    fn run(reported: Option<u64>, context_length: Option<u64>) -> ContextBreakdown {
        let (system, parts, specs, history) = sample();
        breakdown(&ContextInput { system: &system, parts: &parts, specs: &specs, history: &history, reported, context_length })
    }

    fn category<'a>(b: &'a ContextBreakdown, kind: &str) -> &'a ContextCategory {
        b.categories.iter().find(|c| c.kind == kind).unwrap()
    }

    /// The categories add up to exactly what the session's estimator says the request is: the system prompt, each
    /// spec's JSON and the history.
    #[test]
    fn the_categories_add_up_to_the_whole_estimate() {
        let (system, _, specs, history) = sample();
        let b = run(None, Some(32_000));
        let whole = estimate_tokens(&system)
            + specs.iter().map(|s| estimate_tokens(&serde_json::to_string(s).unwrap())).sum::<u64>()
            + marv_core::estimate_history_tokens(&history);
        assert_eq!(b.estimated, whole);
        assert_eq!(b.total, whole);
        assert_eq!(b.categories.iter().map(|c| c.tokens).sum::<u64>(), b.total);
        for c in &b.categories {
            if !c.parts.is_empty() {
                assert_eq!(c.parts.iter().map(|p| p.tokens).sum::<u64>(), c.tokens, "{}", c.kind);
            }
        }
        assert_eq!(b.free, Some(32_000 - whole));
        assert!(!b.scaled);
    }

    #[test]
    fn each_piece_lands_in_its_category() {
        let b = run(None, None);
        let kinds: Vec<&str> = b.categories.iter().map(|c| c.kind.as_str()).collect();
        assert_eq!(kinds, ["system", "tools", "mcp", "messages"]);
        let system = category(&b, "system");
        let part = |kind: &str| system.parts.iter().find(|p| p.kind == kind).unwrap().tokens;
        let (_, parts, _, _) = sample();
        assert_eq!(part("instructions"), estimate_tokens(&parts.instructions));
        assert_eq!(part("memory"), estimate_tokens(&parts.memory));
        assert_eq!(part("skills"), estimate_tokens(&parts.skills));
        assert_eq!(part("added"), estimate_tokens(&parts.added));
        assert!(part("other") > 0, "the web section is in other");
        // Built-ins apart from MCP; MCP per server, in the order they're offered.
        let tools = category(&b, "tools").tokens;
        assert_eq!(
            tools,
            ["read_file", "bash"]
                .iter()
                .map(|n| estimate_tokens(
                    &serde_json::to_string(&spec(n, if *n == "bash" { "Run a command" } else { "Read a file" })).unwrap()
                ))
                .sum::<u64>()
        );
        let servers: Vec<&str> = category(&b, "mcp").parts.iter().map(|p| p.kind.as_str()).collect();
        assert_eq!(servers, ["github", "linear"]);
        let messages = category(&b, "messages");
        let results = messages.parts.iter().find(|p| p.kind == "tool_results").unwrap();
        assert!(results.tokens > 1000);
        assert_eq!(b.free, None);
    }

    #[test]
    fn the_largest_items_are_labelled_and_sorted() {
        let b = run(None, None);
        assert_eq!(b.largest.len(), LARGEST);
        assert_eq!(b.largest[0].kind, "tool_result");
        assert_eq!(b.largest[0].label, "read_file src/main.rs");
        assert!(b.largest.windows(2).all(|w| w[0].tokens >= w[1].tokens));
        assert!(b.largest.iter().any(|i| i.label == "mcp__github__search (tool definition)"), "{:?}", b.largest);
    }

    #[test]
    fn a_provider_count_scales_the_split_and_a_far_one_does_not() {
        let plain = run(None, Some(100_000));
        let reported = plain.estimated * 3 / 2;
        let b = run(Some(reported), Some(100_000));
        assert!(b.scaled);
        assert_eq!(b.estimated, plain.estimated);
        // Rounding each part: within a token a part of the total.
        assert!(b.total.abs_diff(reported) <= 12, "{} vs {reported}", b.total);
        assert_eq!(b.free, Some(100_000 - b.total));
        let far = run(Some(plain.estimated * 5), None);
        assert!(!far.scaled);
        assert_eq!(far.total, plain.estimated);
        assert_eq!(far.reported, Some(plain.estimated * 5));
    }

    #[test]
    fn the_report_shows_every_category_and_free_space() {
        let text = context_report(&run(Some(5000), Some(32_000)));
        for label in [
            "System prompt",
            "Built-in tools",
            "MCP tools",
            "Messages",
            "Free space",
            "Project instructions",
            "github",
            "Largest items",
            "read_file src/main.rs",
        ] {
            assert!(text.contains(label), "{label} missing:\n{text}");
        }
        let json = serde_json::to_value(run(None, None)).unwrap();
        assert_eq!(json["categories"][0]["kind"], "system");
        assert!(json.get("free").is_none());
    }
}
