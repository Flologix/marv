//! Token and cost accounting for a session. Ports Marv's `src/usage.ts`.
//!
//! OpenRouter reports what each request actually cost (`usage.cost`, which accounts for cache discounts and which
//! provider served it). When a cost isn't reported, it's estimated from the model's prices (`~$`); local models
//! (Ollama) are free. Totals survive `/clear`; subagents' and summaries' requests count too.
//!
//! Port notes:
//! - [`tokens`] rounds in integer arithmetic, half up, as JavaScript's `toFixed`/`Math.round` did for these inputs
//!   (Rust's float formatting rounds ties to even: 1250 would print "1.2k" instead of Marv's "1.3k").
//! - [`cost_text`] still uses float formatting; a cost exactly on a half-cent tie may round differently.
//! - Character counts (`estimate_tokens`) count `char`s, Marv counted UTF-16 units.

use marv_core::Usage;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The whole session's requests. Saved with sessions in Marv's field names.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Totals {
    pub requests: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    /// #276: prompt tokens written to the provider's cache (Anthropic reports them; 0 elsewhere).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_tokens: u64,
    pub completion_tokens: u64,
    /// USD; `None` when neither reported nor estimable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    /// Some of the cost was estimated from prices rather than reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated: Option<bool>,
    /// A local model (Ollama): no cost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<bool>,
    /// The same counts per model that served the requests (the session's model changes with `/model`, and a
    /// subagent can name its own), by model id. Absent in sessions saved before this was kept: their totals above
    /// still load, and the breakdown starts from the next request.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, ModelTotals>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// One model's share of [`Totals`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelTotals {
    pub requests: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    /// USD; `None` when neither reported nor estimable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    /// Some of the cost was estimated from prices rather than reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated: Option<bool>,
}

/// $ per million tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Prices {
    pub price_in: Option<f64>,
    pub price_out: Option<f64>,
    pub price_cache_read: Option<f64>,
    /// #276: for input written to the cache; the input price when unknown.
    pub price_cache_write: Option<f64>,
}

impl From<&marv_provider::ModelInfo> for Prices {
    fn from(info: &marv_provider::ModelInfo) -> Self {
        Self {
            price_in: info.price_in,
            price_out: info.price_out,
            price_cache_read: info.price_cache_read,
            price_cache_write: info.price_cache_write,
        }
    }
}

pub fn estimate_cost(usage: &Usage, prices: &Prices) -> Option<f64> {
    let (price_in, price_out) = (prices.price_in?, prices.price_out?);
    let cache_rate = prices.price_cache_read.unwrap_or(price_in);
    let write_rate = prices.price_cache_write.unwrap_or(price_in);
    let cached = usage.cached_tokens.unwrap_or(0) as f64;
    let written = usage.cache_write_tokens.unwrap_or(0) as f64;
    Some(
        ((usage.prompt_tokens as f64 - cached - written) * price_in
            + cached * cache_rate
            + written * write_rate
            + usage.completion_tokens as f64 * price_out)
            / 1_000_000.0,
    )
}

pub fn add_usage(totals: &Totals, usage: &Usage, prices: &Prices) -> Totals {
    let reported = usage.cost;
    let cost = reported.or_else(|| estimate_cost(usage, prices));
    Totals {
        requests: totals.requests + 1,
        prompt_tokens: totals.prompt_tokens + usage.prompt_tokens,
        cached_tokens: totals.cached_tokens + usage.cached_tokens.unwrap_or(0),
        cache_write_tokens: totals.cache_write_tokens + usage.cache_write_tokens.unwrap_or(0),
        completion_tokens: totals.completion_tokens + usage.completion_tokens,
        cost: match cost {
            None => totals.cost,
            Some(c) => Some(totals.cost.unwrap_or(0.0) + c),
        },
        estimated: Some(totals.estimated.unwrap_or(false) || (reported.is_none() && cost.is_some())),
        local: totals.local,
        models: totals.models.clone(),
    }
}

/// [`add_usage`], and the request is also counted under `model`, the one that served it.
pub fn add_model_usage(totals: &Totals, model: &str, usage: &Usage, prices: &Prices) -> Totals {
    let mut next = add_usage(totals, usage, prices);
    let reported = usage.cost;
    let cost = reported.or_else(|| estimate_cost(usage, prices));
    let share = next.models.entry(model.to_string()).or_default();
    share.requests += 1;
    share.prompt_tokens += usage.prompt_tokens;
    share.cached_tokens += usage.cached_tokens.unwrap_or(0);
    share.completion_tokens += usage.completion_tokens;
    if let Some(c) = cost {
        share.cost = Some(share.cost.unwrap_or(0.0) + c);
    }
    share.estimated = Some(share.estimated.unwrap_or(false) || (reported.is_none() && cost.is_some()));
    next
}

/// Tokens in text that's still streaming, before the provider counts them: about four characters a token. One
/// estimate for every crate (Marv #63): `marv_core::estimate_tokens`.
pub use marv_core::estimate_tokens;

/// `950`, `12.3k`, `240k`, `1.5M`.
pub fn tokens(n: u64) -> String {
    let tenths = |unit: u64| {
        let t = (n * 10 + unit / 2) / unit;
        if t.is_multiple_of(10) { format!("{}", t / 10) } else { format!("{}.{}", t / 10, t % 10) }
    };
    if n < 1000 {
        n.to_string()
    } else if n < 100_000 {
        format!("{}k", tenths(1000))
    } else if n < 1_000_000 {
        format!("{}k", (n + 500) / 1000)
    } else {
        format!("{}M", tenths(1_000_000))
    }
}

/// "$0.042", "~$0.042" (estimated), "<$0.001", "local", or "" before any request.
pub fn cost_text(totals: &Totals) -> String {
    if totals.requests == 0 {
        return String::new();
    }
    if totals.local == Some(true) {
        return "local".into();
    }
    let Some(cost) = totals.cost else {
        return String::new();
    };
    let amount = if cost == 0.0 {
        "$0.00".to_string()
    } else if cost < 0.001 {
        "<$0.001".to_string()
    } else if cost < 1.0 {
        format!("${cost:.3}")
    } else {
        format!("${cost:.2}")
    };
    if totals.estimated == Some(true) && cost >= 0.001 { format!("~{amount}") } else { amount }
}

/// `Math.round(100 * part / whole)`, half up.
fn percent(part: u64, whole: u64) -> u64 {
    if whole == 0 { 0 } else { (200 * part + whole) / (2 * whole) }
}

/// `/cost`: the session so far, and how full the context is.
pub fn usage_report(totals: &Totals, last: Option<&Usage>, context_length: Option<u64>) -> String {
    if totals.requests == 0 {
        return "No requests yet this session.".into();
    }
    let cost = if totals.local == Some(true) {
        "Cost: none (a local model)".to_string()
    } else if totals.cost.is_none() {
        "Cost: unknown (the provider didn't report one and the model's prices aren't known)".to_string()
    } else {
        format!(
            "Cost: {}{}",
            cost_text(totals),
            if totals.estimated == Some(true) { " (partly estimated from the model's prices)" } else { "" }
        )
    };
    let mut lines = vec![
        format!("This session: {} request{}", totals.requests, if totals.requests == 1 { "" } else { "s" }),
        format!(
            "  {} input tokens ({} from the cache, {}%{})",
            tokens(totals.prompt_tokens),
            tokens(totals.cached_tokens),
            percent(totals.cached_tokens, totals.prompt_tokens),
            // #276: Anthropic bills cache writes above the input price, so they're worth seeing.
            if totals.cache_write_tokens > 0 {
                format!("; {} written to the cache", tokens(totals.cache_write_tokens))
            } else {
                String::new()
            }
        ),
        format!("  {} output tokens", tokens(totals.completion_tokens)),
        cost,
    ];
    if let Some(last) = last {
        let used = last.prompt_tokens + last.completion_tokens;
        let of = match context_length {
            Some(c) if c > 0 => format!(" of {} tokens ({}%)", tokens(c), percent(used, c)),
            _ => " tokens".into(),
        };
        lines.push(format!("Context: {}{of}", tokens(used)));
    }
    // More than one model served the session (a /model switch, a subagent's own): where the requests went. A session
    // saved before the breakdown was kept has requests no model row holds: they are the "earlier" row, so the rows add
    // up to the totals.
    let sum = totals.models.values().fold(ModelTotals::default(), |acc, m| ModelTotals {
        requests: acc.requests + m.requests,
        prompt_tokens: acc.prompt_tokens + m.prompt_tokens,
        cached_tokens: acc.cached_tokens + m.cached_tokens,
        completion_tokens: acc.completion_tokens + m.completion_tokens,
        cost: match (acc.cost, m.cost) {
            (Some(a), Some(b)) => Some(a + b),
            (None, b) => b,
            (a, None) => a,
        },
        estimated: None,
    });
    let earlier = (totals.requests > sum.requests).then(|| ModelTotals {
        requests: totals.requests - sum.requests,
        prompt_tokens: totals.prompt_tokens.saturating_sub(sum.prompt_tokens),
        cached_tokens: totals.cached_tokens.saturating_sub(sum.cached_tokens),
        completion_tokens: totals.completion_tokens.saturating_sub(sum.completion_tokens),
        cost: match (totals.cost, sum.cost) {
            (Some(t), Some(s)) => Some((t - s).max(0.0)),
            (Some(t), None) => Some(t),
            _ => None,
        },
        estimated: totals.estimated,
    });
    if totals.models.len() > 1 || (!totals.models.is_empty() && earlier.is_some()) {
        lines.push("By model:".into());
        let mut models: Vec<_> = totals.models.iter().map(|(k, v)| (k.as_str(), v)).collect();
        models.sort_by(|a, b| b.1.requests.cmp(&a.1.requests).then(a.0.cmp(b.0)));
        let earlier = earlier.as_ref().map(|e| ("earlier (before the per-model breakdown)", e));
        for (model, m) in models.into_iter().chain(earlier) {
            let as_totals = Totals { requests: m.requests, cost: m.cost, estimated: m.estimated, ..Totals::default() };
            let cost = cost_text(&as_totals);
            lines.push(format!(
                "  {model}: {} request{}, {} in ({} cached), {} out{}",
                m.requests,
                if m.requests == 1 { "" } else { "s" },
                tokens(m.prompt_tokens),
                tokens(m.cached_tokens),
                tokens(m.completion_tokens),
                if cost.is_empty() { String::new() } else { format!(", {cost}") }
            ));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(p: u64, c: u64, cached: Option<u64>, cost: Option<f64>) -> Usage {
        Usage { prompt_tokens: p, completion_tokens: c, cached_tokens: cached, cost, cache_write_tokens: None }
    }

    #[test]
    fn totals_add_up_preferring_the_reported_cost() {
        let mut t = Totals::default();
        t = add_usage(&t, &usage(1000, 100, Some(800), Some(0.002)), &Prices::default());
        t = add_usage(&t, &usage(1200, 50, Some(1000), Some(0.001)), &Prices::default());
        assert_eq!((t.requests, t.prompt_tokens, t.completion_tokens, t.cached_tokens), (2, 2200, 150, 1800));
        assert!((t.cost.unwrap() - 0.003).abs() < 1e-12);
        assert_eq!(t.estimated, Some(false));
    }

    #[test]
    fn estimates_from_prices_when_no_cost_is_reported() {
        let prices = Prices { price_in: Some(2.0), price_out: Some(10.0), price_cache_read: Some(0.2), ..Prices::default() };
        let est = estimate_cost(&usage(1000, 100, Some(800), None), &prices).unwrap();
        assert!((est - (0.0004 + 0.00016 + 0.001)).abs() < 1e-12);
        assert_eq!(add_usage(&Totals::default(), &usage(1000, 100, Some(800), None), &prices).estimated, Some(true));
        assert_eq!(add_usage(&Totals::default(), &usage(1000, 100, None, None), &Prices::default()).cost, None);
    }

    /// #276: Anthropic's cache writes cost their own price (1.25x the input), and /cost shows them.
    #[test]
    fn cache_writes_are_priced_and_reported() {
        let prices =
            Prices { price_in: Some(4.0), price_out: Some(20.0), price_cache_read: Some(0.2), price_cache_write: Some(5.0) };
        let u = Usage { cache_write_tokens: Some(1000), ..usage(3000, 100, Some(1500), None) };
        let est = estimate_cost(&u, &prices).unwrap();
        assert!((est - (500.0 * 4.0 + 1500.0 * 0.2 + 1000.0 * 5.0 + 100.0 * 20.0) / 1e6).abs() < 1e-12, "{est}");
        let t = add_usage(&Totals::default(), &u, &prices);
        assert_eq!((t.cache_write_tokens, t.estimated), (1000, Some(true)));
        let report = usage_report(&t, None, None);
        assert!(report.contains("3k input tokens (1.5k from the cache, 50%; 1k written to the cache)"), "{report}");
        assert!(report.contains("~$"), "an estimate: {report}");
        // A session without writes saves and reads as before.
        let plain = add_usage(&Totals::default(), &usage(10, 1, None, None), &Prices::default());
        assert!(!serde_json::to_string(&plain).unwrap().contains("cacheWrite"));
    }

    #[test]
    fn token_counts_read_like_marvs() {
        assert_eq!(tokens(950), "950");
        assert_eq!(tokens(1000), "1k");
        assert_eq!(tokens(1250), "1.3k");
        assert_eq!(tokens(24_000), "24k");
        assert_eq!(tokens(240_400), "240k");
        assert_eq!(tokens(1_000_000), "1M");
        assert_eq!(tokens(1_550_000), "1.6M");
    }

    #[test]
    fn cost_text_labels_local_and_estimates() {
        let one = |cost: f64| Totals { requests: 1, cost: Some(cost), ..Totals::default() };
        assert_eq!(cost_text(&one(0.0423)), "$0.042");
        assert_eq!(cost_text(&one(1.5)), "$1.50");
        assert_eq!(cost_text(&one(0.0004)), "<$0.001");
        assert_eq!(cost_text(&one(0.0)), "$0.00");
        assert_eq!(cost_text(&Totals { local: Some(true), ..one(0.0) }), "local");
        assert_eq!(cost_text(&Totals { estimated: Some(true), ..one(0.0423) }), "~$0.042");
        assert_eq!(cost_text(&Totals::default()), "");
    }

    #[test]
    fn usage_report_breaks_the_session_down() {
        let totals = Totals {
            requests: 3,
            prompt_tokens: 24_000,
            cached_tokens: 18_000,
            completion_tokens: 1200,
            cost: Some(0.0312),
            ..Totals::default()
        };
        let report = usage_report(&totals, Some(&usage(9000, 400, None, None)), Some(1_000_000));
        assert!(report.contains("3 requests"));
        assert!(report.contains("24k input tokens (18k from the cache, 75%)"));
        assert!(report.contains("1.2k output tokens"));
        assert!(report.contains("$0.031"));
        assert!(report.contains("9.4k of 1M tokens"), "{report}");
    }

    #[test]
    fn per_model_totals_split_the_requests_save_back_compatibly_and_show_in_the_report() {
        let mut t = Totals::default();
        for _ in 0..2 {
            t = add_model_usage(&t, "nemotron:free", &usage(1000, 100, Some(500), Some(0.0)), &Prices::default());
        }
        t = add_model_usage(&t, "deepseek-v4", &usage(2000, 50, None, Some(0.004)), &Prices::default());
        assert_eq!((t.requests, t.prompt_tokens), (3, 4000));
        assert_eq!(t.models["nemotron:free"].requests, 2);
        assert_eq!(t.models["deepseek-v4"].cost, Some(0.004));
        assert_eq!(t.models["deepseek-v4"].estimated, Some(false));
        let report = usage_report(&t, None, None);
        assert!(report.contains("By model:"), "{report}");
        assert!(report.contains("nemotron:free: 2 requests, 2k in (1k cached), 200 out"), "{report}");
        assert!(report.contains("deepseek-v4: 1 request, 2k in (0 cached), 50 out, $0.004"), "{report}");
        // One model: no breakdown. An old file (no `models`) loads; the key is written only when there is one.
        let one = add_model_usage(&Totals::default(), "m", &usage(10, 1, None, None), &Prices::default());
        assert!(!usage_report(&one, None, None).contains("By model"));
        let old: Totals =
            serde_json::from_str(r#"{"requests":4,"promptTokens":9,"cachedTokens":0,"completionTokens":1}"#).unwrap();
        assert!(old.models.is_empty() && old.requests == 4);
        assert!(!serde_json::to_string(&old).unwrap().contains("models"));
        assert_eq!(serde_json::from_str::<Totals>(&serde_json::to_string(&t).unwrap()).unwrap(), t);
    }

    #[test]
    fn a_model_switch_on_an_old_session_shows_the_requests_before_it_as_earlier() {
        let mut t: Totals =
            serde_json::from_str(r#"{"requests":4,"promptTokens":9000,"cachedTokens":1000,"completionTokens":400,"cost":0.02}"#)
                .unwrap();
        t = add_model_usage(&t, "new-model", &usage(1000, 100, Some(0), Some(0.005)), &Prices::default());
        assert_eq!((t.requests, t.prompt_tokens), (5, 10_000));
        let report = usage_report(&t, None, None);
        assert!(report.contains("By model:"), "{report}");
        assert!(report.contains("new-model: 1 request, 1k in (0 cached), 100 out, $0.005"), "{report}");
        assert!(report.contains("earlier (before the per-model breakdown): 4 requests, 9k in (1k cached), 400 out"), "{report}");
        // Rows that add up (a new session) have no such row.
        let fresh = add_model_usage(
            &add_model_usage(&Totals::default(), "a", &usage(1, 1, None, None), &Prices::default()),
            "b",
            &usage(1, 1, None, None),
            &Prices::default(),
        );
        assert!(!usage_report(&fresh, None, None).contains("earlier"));
    }

    #[test]
    fn totals_save_in_marvs_field_names() {
        let json = serde_json::to_string(&Totals { requests: 1, prompt_tokens: 2, ..Totals::default() }).unwrap();
        assert_eq!(json, r#"{"requests":1,"promptTokens":2,"cachedTokens":0,"completionTokens":0}"#);
    }
}
