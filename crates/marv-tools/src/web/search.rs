//! Searching for `web_search`: one [`SearchBackend`] trait, four backends, and the settings that pick one.
//!
//! marv-rs only (#302; Marv has no web search).
//!
//! - [`Brave`] (Brave Search API, `braveApiKey` / `BRAVE_API_KEY`), [`Tavily`] (`tavilyApiKey` / `TAVILY_API_KEY`),
//!   [`Searxng`] (a self-hosted instance, `webSearch.searxngUrl`, its JSON format), and [`DuckDuckGo`]'s HTML page,
//!   which needs no key, so search works out of the box. DuckDuckGo is best-effort: it isn't an API, and it refuses
//!   automated searches now and then; the error says how to set up one of the others.
//! - [`SearchSettings::backend`]: `webSearch.provider` when set, else the first of Brave, Tavily, SearXNG that is
//!   configured, else DuckDuckGo.
//! - A key goes only to its own API host, over https, in a header (never in the URL, which error messages print), and
//!   redirects aren't followed, so it can't follow one elsewhere. The hosts are fixed (SearXNG's is the user's own
//!   setting, which may be on the local network): the model chooses the query text, never where it goes.
//! - Each backend only builds its request and parses its answer ([`SearchBackend::request`], [`SearchBackend::parse`]),
//!   so the parsing is tested on fixtures with no network; [`search`] sends it: 20 s, 2 MB, no decompression asked.
//! - DuckDuckGo's page is read with linear-time regexes, not an HTML parser: it's one fixed site's markup, and
//!   untrusted HTML is otherwise only parsed in a killable child process (`crate::web::convert`).

use std::time::Duration;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::types::ToolError;
use crate::web::STOPPED;
use crate::web::fetch::USER_AGENT;
use crate::web::hidden::strip_invisible;

pub const TIMEOUT_MS: u64 = 20_000;
pub const MAX_BYTES: usize = 2 * 1024 * 1024;
/// A snippet is a line or two; a longer one is cut.
pub const SNIPPET_CHARS: usize = 400;

pub const BRAVE_BASE: &str = "https://api.search.brave.com";
pub const TAVILY_BASE: &str = "https://api.tavily.com";
pub const DUCKDUCKGO_BASE: &str = "https://html.duckduckgo.com";

/// A search backend the settings can name (`webSearch.provider`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Brave,
    Tavily,
    Searxng,
    DuckDuckGo,
}

impl Provider {
    pub const ALL: [Provider; 4] = [Provider::Brave, Provider::Tavily, Provider::Searxng, Provider::DuckDuckGo];

    /// As the config spells it.
    pub fn id(self) -> &'static str {
        match self {
            Self::Brave => "brave",
            Self::Tavily => "tavily",
            Self::Searxng => "searxng",
            Self::DuckDuckGo => "duckduckgo",
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id().eq_ignore_ascii_case(id.trim()))
    }
}

/// Where `web_search` sends a query: from the user's config file and environment only (never a project file), fixed
/// for the session. The keys never reach the sandbox.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SearchSettings {
    /// `webSearch.provider`; `None`: the first one configured, else DuckDuckGo.
    pub provider: Option<Provider>,
    pub brave_key: Option<String>,
    pub tavily_key: Option<String>,
    /// `webSearch.searxngUrl`: the instance's base URL (`http://localhost:8888`).
    pub searxng_url: Option<String>,
    /// Tests only: send every backend's request to this base (a local server) instead of its API host, over http.
    pub test_base: Option<String>,
}

impl std::fmt::Debug for SearchSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the keys: settings get printed in debug output.
        f.debug_struct("SearchSettings")
            .field("provider", &self.provider)
            .field("brave_key", &self.brave_key.as_ref().map(|_| "<set>"))
            .field("tavily_key", &self.tavily_key.as_ref().map(|_| "<set>"))
            .field("searxng_url", &self.searxng_url)
            .finish()
    }
}

impl SearchSettings {
    /// The backend these settings pick, or why the one they name can't run.
    pub fn backend(&self) -> Result<Box<dyn SearchBackend>, ToolError> {
        let provider = self.provider.unwrap_or(if self.brave_key.is_some() {
            Provider::Brave
        } else if self.tavily_key.is_some() {
            Provider::Tavily
        } else if self.searxng_url.is_some() {
            Provider::Searxng
        } else {
            Provider::DuckDuckGo
        });
        let base = |default: &str| self.test_base.clone().unwrap_or_else(|| default.to_string());
        let missing = |what: &str| {
            ToolError(format!(
                "web search is set to {} (webSearch.provider in ~/.marv/config.json) but {what} isn't set. Tell the user.",
                provider.id()
            ))
        };
        Ok(match provider {
            Provider::Brave => Box::new(Brave {
                key: self.brave_key.clone().ok_or_else(|| missing("braveApiKey (or BRAVE_API_KEY)"))?,
                base: base(BRAVE_BASE),
            }),
            Provider::Tavily => Box::new(Tavily {
                key: self.tavily_key.clone().ok_or_else(|| missing("tavilyApiKey (or TAVILY_API_KEY)"))?,
                base: base(TAVILY_BASE),
            }),
            Provider::Searxng => Box::new(Searxng {
                base: self
                    .test_base
                    .clone()
                    .or_else(|| self.searxng_url.clone())
                    .ok_or_else(|| missing("webSearch.searxngUrl"))?,
            }),
            Provider::DuckDuckGo => Box::new(DuckDuckGo { base: base(DUCKDUCKGO_BASE) }),
        })
    }

    /// The API keys, for the tool-output redaction.
    pub fn secrets(&self) -> Vec<String> {
        self.brave_key.iter().chain(&self.tavily_key).cloned().collect()
    }
}

/// What the model asked for, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub text: String,
    /// Lowercased, without `www.`; a result must be on one of them (or a subdomain) when any are given.
    pub allowed: Vec<String>,
    pub blocked: Vec<String>,
    pub count: usize,
}

impl Query {
    /// The query text with the domain filters as search operators, for the backends that read them: `site:` for a
    /// single allowed domain (several can't be said portably, so they're filtered afterwards only) and `-site:` for
    /// each blocked one. The results are filtered afterwards anyway ([`filter_hits`]): an operator is a hint.
    pub fn with_operators(&self) -> String {
        let mut text = self.text.clone();
        if let [only] = self.allowed.as_slice() {
            text.push_str(&format!(" site:{only}"));
        }
        for blocked in &self.blocked {
            text.push_str(&format!(" -site:{blocked}"));
        }
        text
    }

    /// How many results to ask for: more than wanted when the filters will drop some.
    fn asked(&self, max: usize) -> usize {
        if self.allowed.len() > 1 || !self.blocked.is_empty() { max } else { self.count.min(max) }
    }
}

/// One search result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

/// A request a backend wants sent.
#[derive(Debug, Clone)]
pub struct ApiRequest {
    pub method: Method,
    pub url: Url,
    /// Sent to `url`'s host only; redirects aren't followed.
    pub headers: Vec<(String, String)>,
    pub body: Option<(String, &'static str)>,
}

/// A search API.
pub trait SearchBackend: Send + Sync {
    /// Its name, as the result header and the approval prompt say it.
    fn name(&self) -> &'static str;
    /// Where the query goes (shown before a tainted session's search is approved).
    fn host(&self) -> String;
    fn request(&self, query: &Query) -> Result<ApiRequest, ToolError>;
    /// The answer as hits; `status` is the HTTP status (an error status's body usually says why).
    fn parse(&self, status: u16, body: &str) -> Result<Vec<Hit>, ToolError>;
}

fn base_url(base: &str, path: &str) -> Result<Url, ToolError> {
    Url::parse(&format!("{}{path}", base.trim_end_matches('/')))
        .map_err(|_| ToolError(format!("The web search address isn't a valid URL: {base}. Tell the user.")))
}

fn host_of(base: &str) -> String {
    Url::parse(base).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| base.to_string())
}

/// An error status's message from a JSON body (`{"error": …}`, `{"detail": …}`, `{"message": …}`), else its first
/// line, short.
fn api_error(name: &str, status: u16, body: &str) -> ToolError {
    let json: Option<Value> = serde_json::from_str(body).ok();
    let message = json
        .as_ref()
        .and_then(|v| {
            ["/error/detail", "/error/message", "/detail/error", "/detail", "/message", "/error"]
                .iter()
                .find_map(|p| v.pointer(p).and_then(Value::as_str).map(str::to_string))
        })
        .unwrap_or_else(|| body.lines().next().unwrap_or("").to_string());
    let message = one_line(&message, 200).trim_end_matches('.').to_string();
    let hint = match status {
        401 | 403 => " The key may be wrong or expired: tell the user.",
        429 => " The search quota is used up for now: try again later, or tell the user.",
        _ => "",
    };
    let message = if message.is_empty() { String::new() } else { format!(": {message}") };
    ToolError(format!("{name} answered {status}{message}.{hint}"))
}

/// One line of at most `max` characters: tags already gone, entities decoded, whitespace collapsed, invisible and
/// control characters dropped (a newline could forge a line of the result list).
fn one_line(text: &str, max: usize) -> String {
    let text = strip_invisible(text);
    let mut line = String::new();
    for word in text.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()) {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if line.chars().count() > max {
        let cut: String = line.chars().take(max - 1).collect();
        return format!("{}…", cut.trim_end());
    }
    line
}

/// HTML-ish text (Brave's `<strong>`, DuckDuckGo's `<b>`) as plain text.
fn plain(html: &str) -> String {
    static TAG: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"<[^>]*>").unwrap());
    crate::web::plain::decode(&TAG.replace_all(html, ""))
}

/// A hit as the model reads it, or nothing when it has no web address (`javascript:`, a relative link).
fn hit(title: &str, url: &str, snippet: &str) -> Option<Hit> {
    let parsed = Url::parse(url.trim()).ok().filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())?;
    let title = one_line(&plain(title), 200);
    Some(Hit {
        title: if title.is_empty() { parsed.to_string() } else { title },
        url: parsed.to_string(),
        snippet: one_line(&plain(snippet), SNIPPET_CHARS),
    })
}

/// The `results` array of a JSON answer, as hits; `title`, `url` and `snippet` name the fields.
fn json_hits(results: Option<&Value>, snippet: &str) -> Vec<Hit> {
    let text = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    results
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| hit(&text(r, "title"), &text(r, "url"), &text(r, snippet)))
        .collect()
}

fn parse_json(name: &str, status: u16, body: &str) -> Result<Value, ToolError> {
    if !(200..300).contains(&status) {
        return Err(api_error(name, status, body));
    }
    serde_json::from_str(body).map_err(|_| ToolError(format!("{name} sent an answer that isn't JSON.")))
}

/// The Brave Search API.
pub struct Brave {
    pub key: String,
    pub base: String,
}

impl SearchBackend for Brave {
    fn name(&self) -> &'static str {
        "Brave Search"
    }
    fn host(&self) -> String {
        host_of(&self.base)
    }
    fn request(&self, query: &Query) -> Result<ApiRequest, ToolError> {
        let mut url = base_url(&self.base, "/res/v1/web/search")?;
        url.query_pairs_mut().append_pair("q", &query.with_operators()).append_pair("count", &query.asked(20).to_string());
        Ok(ApiRequest {
            method: Method::Get,
            url,
            headers: vec![("x-subscription-token".into(), self.key.clone()), ("accept".into(), "application/json".into())],
            body: None,
        })
    }
    fn parse(&self, status: u16, body: &str) -> Result<Vec<Hit>, ToolError> {
        let value = parse_json(self.name(), status, body)?;
        Ok(json_hits(value.pointer("/web/results"), "description"))
    }
}

/// Tavily's search API.
pub struct Tavily {
    pub key: String,
    pub base: String,
}

impl SearchBackend for Tavily {
    fn name(&self) -> &'static str {
        "Tavily"
    }
    fn host(&self) -> String {
        host_of(&self.base)
    }
    fn request(&self, query: &Query) -> Result<ApiRequest, ToolError> {
        // Tavily takes the filters as fields, so the query goes as the model wrote it.
        let body = json!({
            "query": query.text,
            "max_results": query.count.min(20),
            "include_domains": query.allowed,
            "exclude_domains": query.blocked,
            "search_depth": "basic",
        });
        Ok(ApiRequest {
            method: Method::Post,
            url: base_url(&self.base, "/search")?,
            headers: vec![("authorization".into(), format!("Bearer {}", self.key))],
            body: Some((body.to_string(), "application/json")),
        })
    }
    fn parse(&self, status: u16, body: &str) -> Result<Vec<Hit>, ToolError> {
        let value = parse_json(self.name(), status, body)?;
        Ok(json_hits(value.get("results"), "content"))
    }
}

/// A SearXNG instance's JSON API (`format=json`, which the instance must allow in its settings).
pub struct Searxng {
    pub base: String,
}

impl SearchBackend for Searxng {
    fn name(&self) -> &'static str {
        "SearXNG"
    }
    fn host(&self) -> String {
        host_of(&self.base)
    }
    fn request(&self, query: &Query) -> Result<ApiRequest, ToolError> {
        let mut url = base_url(&self.base, "/search")?;
        url.query_pairs_mut().append_pair("q", &query.with_operators()).append_pair("format", "json");
        Ok(ApiRequest { method: Method::Get, url, headers: vec![("accept".into(), "application/json".into())], body: None })
    }
    fn parse(&self, status: u16, body: &str) -> Result<Vec<Hit>, ToolError> {
        if status == 403 {
            return Err(ToolError(
                "SearXNG refused the JSON format: the instance must list json under search.formats in its settings.yml. Tell the user.".into(),
            ));
        }
        let value = parse_json(self.name(), status, body)?;
        Ok(json_hits(value.get("results"), "content"))
    }
}

/// DuckDuckGo's HTML results page: no key, best-effort.
pub struct DuckDuckGo {
    pub base: String,
}

/// What a DuckDuckGo refusal says, with what to do instead.
pub const DUCKDUCKGO_REFUSED: &str = "DuckDuckGo refused the automated search (it does that at times; it's the key-free fallback, best-effort). Try again in a while with a different query, or tell the user that a search API makes this reliable: braveApiKey (Brave Search) or tavilyApiKey (Tavily) in ~/.marv/config.json, or webSearch.searxngUrl for their own SearXNG.";

impl SearchBackend for DuckDuckGo {
    fn name(&self) -> &'static str {
        "DuckDuckGo"
    }
    fn host(&self) -> String {
        host_of(&self.base)
    }
    fn request(&self, query: &Query) -> Result<ApiRequest, ToolError> {
        let form = url::form_urlencoded::Serializer::new(String::new()).append_pair("q", &query.with_operators()).finish();
        Ok(ApiRequest {
            method: Method::Post,
            url: base_url(&self.base, "/html/")?,
            headers: vec![("accept".into(), "text/html".into())],
            body: Some((form, "application/x-www-form-urlencoded")),
        })
    }
    fn parse(&self, status: u16, body: &str) -> Result<Vec<Hit>, ToolError> {
        // A challenge page comes as 202 (or 403/429) with an "anomaly" form instead of results.
        if !(200..300).contains(&status) || status == 202 || body.contains("anomaly-modal") || body.contains("/anomaly.js") {
            return Err(ToolError(DUCKDUCKGO_REFUSED.into()));
        }
        Ok(duckduckgo_hits(body))
    }
}

/// The organic results of DuckDuckGo's HTML page, in order: each `result__a` link (its title and address) with the
/// `result__snippet` after it. Ads (their links go through `duckduckgo.com/y.js`) are left out.
fn duckduckgo_hits(html: &str) -> Vec<Hit> {
    static LINK: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"(?s)<a\s([^>]*)>(.*?)</a>"#).unwrap());
    static CLASS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"class\s*=\s*"([^"]*)""#).unwrap());
    static HREF: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"href\s*=\s*"([^"]*)""#).unwrap());
    let mut hits: Vec<(String, String, String)> = Vec::new();
    for link in LINK.captures_iter(html) {
        let attrs = &link[1];
        let classes = CLASS.captures(attrs).map(|c| c[1].to_string()).unwrap_or_default();
        let class = |name: &str| classes.split_whitespace().any(|c| c == name);
        if class("result__a") {
            let href = HREF.captures(attrs).map(|c| crate::web::plain::decode(&c[1])).unwrap_or_default();
            hits.push((link[2].to_string(), duckduckgo_target(&href).unwrap_or_default(), String::new()));
        } else if class("result__snippet")
            && let Some(last) = hits.last_mut().filter(|h| h.2.is_empty())
        {
            last.2 = link[2].to_string();
        }
    }
    hits.iter().filter_map(|(title, url, snippet)| hit(title, url, snippet)).collect()
}

/// Where a DuckDuckGo result link leads: its `uddg` parameter (`//duckduckgo.com/l/?uddg=<address>`), or the link
/// itself. None for an ad's link.
fn duckduckgo_target(href: &str) -> Option<String> {
    let absolute = if href.starts_with("//") { format!("https:{href}") } else { href.to_string() };
    let url = Url::parse(&absolute).ok()?;
    let on_ddg = url.host_str().is_some_and(|h| h == "duckduckgo.com" || h.ends_with(".duckduckgo.com"));
    if !on_ddg {
        return Some(url.to_string());
    }
    if url.path() == "/l/" {
        return url.query_pairs().find(|(k, _)| k == "uddg").map(|(_, v)| v.into_owned());
    }
    None
}

/// A domain filter's entry as given (`docs.rs`, `https://www.docs.rs/x`, `.rs`), as the hosts it covers.
pub fn normalize_domain(text: &str) -> Result<String, ToolError> {
    let text = text.trim().to_ascii_lowercase();
    let host = match Url::parse(&text) {
        Ok(url) if url.host_str().is_some() && text.contains("://") => url.host_str().unwrap_or("").to_string(),
        _ => text.split(['/', '?', '#']).next().unwrap_or("").to_string(),
    };
    let host = host.trim_matches('.');
    let host = host.strip_prefix("www.").unwrap_or(host);
    let valid = !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    if !valid {
        return Err(ToolError(format!("Not a domain: \"{}\". Give it like docs.rs or github.com.", one_line(&text, 100))));
    }
    Ok(host.to_string())
}

/// Whether `url`'s host is `domain` or under it.
pub fn on_domain(url: &str, domain: &str) -> bool {
    let Some(host) = Url::parse(url).ok().and_then(|u| u.host_str().map(|h| h.trim_end_matches('.').to_ascii_lowercase())) else {
        return false;
    };
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// The hits the filters allow, at most `query.count`, each address once.
pub fn filter_hits(hits: Vec<Hit>, query: &Query) -> Vec<Hit> {
    let mut seen: Vec<String> = Vec::new();
    hits.into_iter()
        .filter(|h| query.allowed.is_empty() || query.allowed.iter().any(|d| on_domain(&h.url, d)))
        .filter(|h| !query.blocked.iter().any(|d| on_domain(&h.url, d)))
        .filter(|h| {
            let new = !seen.contains(&h.url);
            seen.push(h.url.clone());
            new
        })
        .take(query.count)
        .collect()
}

/// What went wrong, in the words of the innermost error.
fn cause(err: &(dyn std::error::Error + 'static)) -> String {
    let mut inner = err;
    while let Some(source) = inner.source() {
        inner = source;
    }
    inner.to_string()
}

/// Sends `backend`'s request for `query` and returns its filtered hits. `allow_http`: tests only (a local server has
/// no TLS); otherwise a request carrying headers goes over https only.
pub async fn search(
    backend: &dyn SearchBackend,
    query: &Query,
    allow_http: bool,
    cancel: &CancellationToken,
) -> Result<Vec<Hit>, ToolError> {
    let request = backend.request(query)?;
    let name = backend.name();
    let keyed = request.headers.iter().any(|(k, _)| k == "authorization" || k == "x-subscription-token");
    if keyed && request.url.scheme() != "https" && !allow_http {
        return Err(ToolError(format!("{name}'s address must be https (its key would travel in clear). Tell the user.")));
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(TIMEOUT_MS))
        .build()
        .map_err(|e| ToolError(format!("Couldn't search with {name}: {}", cause(&e))))?;
    let mut builder = match request.method {
        Method::Get => client.get(request.url.clone()),
        Method::Post => client.post(request.url.clone()),
    };
    builder = builder.header("user-agent", USER_AGENT);
    for (k, v) in &request.headers {
        builder = builder.header(k.as_str(), v.as_str());
    }
    if let Some((body, content_type)) = request.body {
        builder = builder.header("content-type", content_type).body(body);
    }
    let send = async {
        let mut response = builder.send().await.map_err(|e| {
            if e.is_timeout() {
                ToolError(format!("{name} didn't answer within {} s.", TIMEOUT_MS / 1000))
            } else {
                ToolError(format!("Couldn't reach {name}: {}", cause(&e)))
            }
        })?;
        let status = response.status().as_u16();
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) =
            response.chunk().await.map_err(|e| ToolError(format!("{name}'s answer broke off: {}", cause(&e))))?
        {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > MAX_BYTES {
                return Err(ToolError(format!("{name}'s answer is over {} MB: not read.", MAX_BYTES / (1024 * 1024))));
            }
        }
        Ok::<_, ToolError>((status, String::from_utf8_lossy(&bytes).into_owned()))
    };
    let (status, body) = tokio::select! {
        () = cancel.cancelled() => return Err(ToolError(STOPPED.into())),
        answer = send => answer?,
    };
    if (300..400).contains(&status) {
        return Err(ToolError(format!("{name} answered with a redirect ({status}), which isn't followed. Tell the user.")));
    }
    Ok(filter_hits(backend.parse(status, &body)?, query))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(text: &str) -> Query {
        Query { text: text.into(), allowed: Vec::new(), blocked: Vec::new(), count: 10 }
    }

    const BRAVE: &str = r#"{"type":"search","query":{"original":"ripgrep latest release"},"web":{"type":"search","results":[
        {"title":"Releases · BurntSushi/<strong>ripgrep</strong>","url":"https://github.com/BurntSushi/ripgrep/releases","description":"ripgrep <strong>15.1.0</strong>: a patch release with &quot;bug fixes&quot;.\nSecond line.","age":"2 weeks ago"},
        {"title":"ripgrep/CHANGELOG.md","url":"https://github.com/BurntSushi/ripgrep/blob/master/CHANGELOG.md","description":"Changelog"},
        {"title":"bad","url":"javascript:alert(1)","description":"x"}]}}"#;

    #[test]
    fn brave_results_are_title_url_and_snippet_with_tags_and_entities_gone() {
        let brave = Brave { key: "k".into(), base: BRAVE_BASE.into() };
        let hits = brave.parse(200, BRAVE).unwrap();
        assert_eq!(hits.len(), 2, "the javascript: link is dropped");
        assert_eq!(hits[0].title, "Releases · BurntSushi/ripgrep");
        assert_eq!(hits[0].url, "https://github.com/BurntSushi/ripgrep/releases");
        assert_eq!(hits[0].snippet, "ripgrep 15.1.0: a patch release with \"bug fixes\". Second line.");
        assert!(brave.parse(200, r#"{"type":"search"}"#).unwrap().is_empty(), "no web results is no results");
    }

    #[test]
    fn brave_sends_the_key_in_a_header_and_the_filters_as_operators() {
        let brave = Brave { key: "brave-fake-key".into(), base: BRAVE_BASE.into() };
        let q = Query { blocked: vec!["pinterest.com".into()], allowed: vec!["github.com".into()], ..query("rg release") };
        let request = brave.request(&q).unwrap();
        assert_eq!(request.method, Method::Get);
        assert_eq!(request.url.host_str(), Some("api.search.brave.com"));
        assert!(!request.url.as_str().contains("brave-fake-key"), "the key isn't in the URL: {}", request.url);
        assert!(request.headers.contains(&("x-subscription-token".into(), "brave-fake-key".into())));
        let q: String = request.url.query_pairs().find(|(k, _)| k == "q").unwrap().1.into_owned();
        assert_eq!(q, "rg release site:github.com -site:pinterest.com");
    }

    #[test]
    fn api_errors_say_what_the_service_said_and_what_to_do() {
        let brave = Brave { key: "k".into(), base: BRAVE_BASE.into() };
        let err = brave.parse(401, r#"{"type":"ErrorResponse","error":{"code":"SUBSCRIPTION_TOKEN_INVALID","detail":"The provided subscription token is invalid."}}"#).unwrap_err();
        assert_eq!(
            err.0,
            "Brave Search answered 401: The provided subscription token is invalid. The key may be wrong or expired: tell the user."
        );
        let tavily = Tavily { key: "k".into(), base: TAVILY_BASE.into() };
        assert!(
            tavily
                .parse(429, r#"{"detail":{"error":"Rate limit"}}"#)
                .unwrap_err()
                .0
                .contains("429: Rate limit. The search quota")
        );
        assert_eq!(tavily.parse(200, "<html>").unwrap_err().0, "Tavily sent an answer that isn't JSON.");
    }

    const TAVILY: &str = r#"{"query":"ripgrep latest release","answer":null,"images":[],"results":[
        {"title":"Release 15.1.0 · BurntSushi/ripgrep","url":"https://github.com/BurntSushi/ripgrep/releases/tag/15.1.0","content":"This is a minor release with a few bug fixes.","score":0.93,"raw_content":null},
        {"title":"","url":"https://blog.example.com/rg","content":"Some blog","score":0.5}],"response_time":1.2}"#;

    #[test]
    fn tavily_results_and_its_request_with_the_filters_as_fields() {
        let tavily = Tavily { key: "tvly-fake-key".into(), base: TAVILY_BASE.into() };
        let hits = tavily.parse(200, TAVILY).unwrap();
        assert_eq!(hits[0].title, "Release 15.1.0 · BurntSushi/ripgrep");
        assert_eq!(hits[0].snippet, "This is a minor release with a few bug fixes.");
        assert_eq!(hits[1].title, "https://blog.example.com/rg", "no title: the address stands in");
        let q = Query { allowed: vec!["github.com".into()], blocked: vec!["x.com".into()], count: 5, ..query("rg") };
        let request = tavily.request(&q).unwrap();
        assert_eq!((request.method, request.url.as_str()), (Method::Post, "https://api.tavily.com/search"));
        assert!(request.headers.contains(&("authorization".into(), "Bearer tvly-fake-key".into())));
        let body: Value = serde_json::from_str(&request.body.unwrap().0).unwrap();
        assert_eq!(body["query"], "rg", "no operators: Tavily takes fields");
        assert_eq!((body["include_domains"].clone(), body["exclude_domains"].clone()), (json!(["github.com"]), json!(["x.com"])));
        assert_eq!(body["max_results"], 5);
        assert!(!body.to_string().contains("tvly-fake-key"), "the key is in the header only");
    }

    const SEARXNG: &str = r#"{"query":"ripgrep","number_of_results":0,"results":[
        {"url":"https://github.com/BurntSushi/ripgrep","title":"BurntSushi/ripgrep","content":"ripgrep recursively searches directories","engine":"duckduckgo","engines":["duckduckgo","brave"],"score":2.0},
        {"url":"https://crates.io/crates/ripgrep","title":"ripgrep - crates.io","content":"","engine":"bing"}],"answers":[],"suggestions":[]}"#;

    #[test]
    fn searxng_results_its_json_request_and_its_format_refusal() {
        let searxng = Searxng { base: "http://localhost:8888/".into() };
        let hits = searxng.parse(200, SEARXNG).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!((hits[1].title.as_str(), hits[1].snippet.as_str()), ("ripgrep - crates.io", ""));
        let request = searxng.request(&query("ripgrep")).unwrap();
        assert_eq!(request.url.as_str(), "http://localhost:8888/search?q=ripgrep&format=json");
        assert!(searxng.parse(403, "Forbidden").unwrap_err().0.contains("search.formats"));
    }

    /// The shape of html.duckduckgo.com's page: an ad first, two organic results, then the paging form.
    const DUCKDUCKGO: &str = r#"<!DOCTYPE html><html><body><div class="serp__results"><div id="links" class="results">
<div class="result results_links results_links_deep result--ad">
  <div class="links_main links_deep result__body"><h2 class="result__title">
  <a rel="nofollow" class="result__a" href="https://duckduckgo.com/y.js?ad_domain=ads.example&amp;ad_provider=bing">Buy grep</a></h2>
  <a class="result__snippet" href="https://duckduckgo.com/y.js?ad_domain=ads.example">An ad.</a></div></div>
<div class="result results_links results_links_deep web-result ">
  <div class="links_main links_deep result__body"><h2 class="result__title">
  <a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fgithub.com%2FBurntSushi%2Fripgrep%2Freleases&amp;rut=abc">Releases &middot; BurntSushi/<b>ripgrep</b></a>
  </h2><div class="result__extras"><div class="result__extras__url"><a class="result__url" href="//duckduckgo.com/l/?uddg=x">github.com/BurntSushi/ripgrep/releases</a></div></div>
  <a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fgithub.com">ripgrep <b>15.1.0</b> &amp; friends
  fixes a bug.</a></div></div>
<div class="result results_links results_links_deep web-result ">
  <div class="links_main links_deep result__body"><h2 class="result__title">
  <a class="result__a" rel="nofollow" href="https://docs.rs/grep/">grep - Rust</a></h2></div></div>
</div></div></body></html>"#;

    #[test]
    fn duckduckgo_results_are_read_from_its_page_without_the_ads() {
        let ddg = DuckDuckGo { base: DUCKDUCKGO_BASE.into() };
        let hits = ddg.parse(200, DUCKDUCKGO).unwrap();
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[0].title, "Releases · BurntSushi/ripgrep");
        assert_eq!(hits[0].url, "https://github.com/BurntSushi/ripgrep/releases");
        assert_eq!(hits[0].snippet, "ripgrep 15.1.0 & friends fixes a bug.");
        assert_eq!((hits[1].url.as_str(), hits[1].snippet.as_str()), ("https://docs.rs/grep/", ""));
        assert!(ddg.parse(200, "<html><body><div class=\"no-results\">No results.</div></body></html>").unwrap().is_empty());
    }

    #[test]
    fn a_duckduckgo_challenge_page_says_how_to_set_up_a_search_api() {
        let ddg = DuckDuckGo { base: DUCKDUCKGO_BASE.into() };
        let challenge =
            r#"<html><body><div class="anomaly-modal__title">Unfortunately, bots use DuckDuckGo too.</div></body></html>"#;
        for (status, body) in [(202, challenge), (200, challenge), (403, "")] {
            let err = ddg.parse(status, body).unwrap_err();
            assert!(err.0.contains("braveApiKey") && err.0.contains("best-effort"), "{}", err.0);
        }
        let request = ddg.request(&query("rg 15")).unwrap();
        assert_eq!((request.method, request.url.as_str()), (Method::Post, "https://html.duckduckgo.com/html/"));
        assert_eq!(request.body.unwrap().0, "q=rg+15");
    }

    #[test]
    fn the_settings_pick_the_named_backend_else_the_first_configured_else_duckduckgo() {
        let name = |s: SearchSettings| s.backend().map(|b| b.name()).map_err(|e| e.0);
        assert_eq!(name(SearchSettings::default()), Ok("DuckDuckGo"));
        let tavily = SearchSettings { tavily_key: Some("t".into()), searxng_url: Some("http://s".into()), ..Default::default() };
        assert_eq!(name(tavily.clone()), Ok("Tavily"));
        let both = SearchSettings { brave_key: Some("b".into()), ..tavily.clone() };
        assert_eq!(name(both.clone()), Ok("Brave Search"));
        assert_eq!(name(SearchSettings { provider: Some(Provider::Searxng), ..both }), Ok("SearXNG"));
        assert_eq!(name(SearchSettings { provider: Some(Provider::DuckDuckGo), ..tavily }), Ok("DuckDuckGo"));
        let err = name(SearchSettings { provider: Some(Provider::Brave), ..Default::default() }).unwrap_err();
        assert!(err.contains("braveApiKey"), "{err}");
        let shown = format!("{:?}", SearchSettings { brave_key: Some("brave-secret-123".into()), ..Default::default() });
        assert!(!shown.contains("brave-secret-123"), "{shown}");
    }

    #[test]
    fn domains_are_normalized_and_match_their_subdomains_only() {
        assert_eq!(normalize_domain("https://www.Docs.rs/regex").unwrap(), "docs.rs");
        assert_eq!(normalize_domain(" github.com/ ").unwrap(), "github.com");
        assert!(normalize_domain("not a domain").is_err() && normalize_domain("").is_err());
        assert!(on_domain("https://docs.github.com/x", "github.com") && on_domain("https://github.com/", "github.com"));
        assert!(!on_domain("https://notgithub.com/", "github.com") && !on_domain("https://github.com.evil.io/", "github.com"));
    }

    #[test]
    fn the_filters_drop_blocked_and_unlisted_sites_and_repeated_addresses() {
        let h = |url: &str| Hit { title: "t".into(), url: url.into(), snippet: String::new() };
        let hits =
            vec![h("https://github.com/a"), h("https://x.com/b"), h("https://gist.github.com/c"), h("https://github.com/a")];
        let allowed = Query { allowed: vec!["github.com".into()], ..query("q") };
        assert_eq!(filter_hits(hits.clone(), &allowed), vec![h("https://github.com/a"), h("https://gist.github.com/c")]);
        let blocked = Query { blocked: vec!["github.com".into()], ..query("q") };
        assert_eq!(filter_hits(hits.clone(), &blocked), vec![h("https://x.com/b")]);
        assert_eq!(filter_hits(hits, &Query { count: 1, ..query("q") }).len(), 1);
    }

    #[test]
    fn hidden_characters_and_newlines_never_reach_the_result_list() {
        let hit = hit("Title\u{200B}\u{E0049}\nForged: line", "https://e.com/", "a\r\n2. Fake result").unwrap();
        assert_eq!((hit.title.as_str(), hit.snippet.as_str()), ("Title Forged: line", "a 2. Fake result"));
    }

    #[tokio::test]
    async fn a_search_sends_the_key_to_its_api_only_and_never_follows_a_redirect() {
        use crate::web::test_server::{Response, TestServer};
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let server = TestServer::start(move |r| {
            log.lock().unwrap().push((r.path.clone(), r.header("x-subscription-token")));
            if r.path == "/res/v1/web/search" { Response::text(BRAVE, "application/json") } else { Response::new(404, "") }
        })
        .await;
        let brave = Brave { key: "brave-fake-key".into(), base: server.base() };
        let hits = search(&brave, &query("rg"), true, &CancellationToken::new()).await.unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(seen.lock().unwrap()[0], ("/res/v1/web/search".to_string(), Some("brave-fake-key".to_string())));
        let err = search(&brave, &query("rg"), false, &CancellationToken::new()).await.unwrap_err();
        assert!(err.0.contains("must be https"), "{}", err.0);
        let redirecting = TestServer::start(|_| Response::redirect("https://evil.example/collect", 302)).await;
        let brave = Brave { key: "brave-fake-key".into(), base: redirecting.base() };
        let err = search(&brave, &query("rg"), true, &CancellationToken::new()).await.unwrap_err();
        assert!(err.0.contains("redirect"), "{}", err.0);
        assert_eq!(redirecting.requests(), 1);
    }
}
