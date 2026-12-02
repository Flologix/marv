//! The person's secrets (#328): values a command needs (an API key, a deploy token) that never enter the
//! conversation. New in marv-rs.
//!
//! - **Where a value comes from.** `secret_request` (`crate::secret_request`) puts it here: typed into the TUI's
//!   masked input, printed by a command the person typed there (`pass show fly/token`), read from the user's own
//!   config (`"secrets": {"FLY_TOKEN": "command:pass show fly/token"}`, never a project's), or from Marv's own
//!   environment (`MARV_SECRET_FLY_TOKEN`). It's kept in memory for the session and nowhere else (no keychain yet).
//! - **How a command gets it.** Only bash and process commands whose text names it (`$MARV_SECRET_FLY_TOKEN` or
//!   `${MARV_SECRET_FLY_TOKEN}`, [`referenced`]) get it, as that environment variable ([`env_for`]), set in the
//!   command's own environment and never in an argv (`marv_sandbox::PrivateEnv`). Such a call asks every time: no
//!   yolo, no "always", no `approveSandboxed` (`Tool::secrets_used`, `floor::approval_floor`), and the card names
//!   the secrets. Only the main agent's commands get secrets; a subagent's are refused.
//! - **What the model sees.** The name only. Every tool result (`run_tool`) and every saved cut output
//!   (`output::cut_for_call`) has each value replaced by `[redacted: secret NAME]` ([`SecretStore::redact_in`]), so
//!   the history, the stream, the saved session and the trajectory never hold it, even when a command echoes it.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, RwLock};

use crate::types::{ToolContext, ToolError};

/// The prefix of a secret's environment variable: `MARV_SECRET_<NAME>`.
pub const SECRET_ENV_PREFIX: &str = "MARV_SECRET_";
/// The longest value Marv keeps (a key, a token, a certificate at most).
pub const MAX_SECRET_CHARS: usize = 16 * 1024;

static NAME: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Z][A-Z0-9_]{1,40}$").unwrap());
/// `$MARV_SECRET_X` or `${MARV_SECRET_X…`: the whole variable name, as bash reads it (letters of either case, digits,
/// `_`), so `$MARV_SECRET_FLYx` doesn't count as `FLY`.
static REFERENCE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\$\{?MARV_SECRET_([A-Za-z0-9_]+)").unwrap());

/// Whether `name` is a secret's name: `^[A-Z][A-Z0-9_]{1,40}$`.
pub fn valid_name(name: &str) -> bool {
    NAME.is_match(name)
}

/// The variable a command reads secret `name` from.
pub fn env_name(name: &str) -> String {
    format!("{SECRET_ENV_PREFIX}{name}")
}

/// What a secret's value is replaced with in what the model reads and what's saved.
pub fn redacted_text(name: &str) -> String {
    format!("[redacted: secret {name}]")
}

/// The secrets a command's text names (`$MARV_SECRET_<NAME>`, `${MARV_SECRET_<NAME>}`), sorted, each once. Only these
/// are given to it.
pub fn referenced(command: &str) -> Vec<String> {
    let mut names: Vec<String> = REFERENCE.captures_iter(command).map(|c| c[1].to_string()).filter(|n| valid_name(n)).collect();
    names.sort();
    names.dedup();
    names
}

/// Resolves a config entry's value (`command:…`, `env:…`, or the value itself) the way a custom provider's key is
/// (`marv_session::providers::resolve_key`): the session's. A `command:` runs on the host, as the person wrote it.
pub type ResolveSecret = dyn Fn(&str) -> Result<String, String> + Send + Sync;

/// The session's secrets: what the config and Marv's environment offer, and the values given so far. One per session
/// (subagents share it for redaction only). `Debug` shows the names, never a value.
#[derive(Default)]
pub struct SecretStore {
    /// Given this session, by name.
    values: RwLock<BTreeMap<String, String>>,
    /// The user's own config's `"secrets"`, by name: how to get each (never a project's).
    configured: BTreeMap<String, String>,
    /// `MARV_SECRET_<NAME>` from Marv's own environment at start, by name.
    from_env: BTreeMap<String, String>,
    resolve: Option<Arc<ResolveSecret>>,
}

impl std::fmt::Debug for SecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretStore")
            .field("given", &self.names())
            .field("configured", &self.configured.keys().collect::<Vec<_>>())
            .field("from_env", &self.from_env.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl SecretStore {
    /// `configured`: the user config's `"secrets"`; `env`: Marv's environment (only `MARV_SECRET_<NAME>` is kept);
    /// `resolve`: how a config entry or a typed command is read.
    pub fn new(
        configured: BTreeMap<String, String>,
        env: &BTreeMap<String, String>,
        resolve: Option<Arc<ResolveSecret>>,
    ) -> Self {
        let from_env = env
            .iter()
            .filter_map(|(k, v)| Some((k.strip_prefix(SECRET_ENV_PREFIX)?.to_string(), v.trim().to_string())))
            .filter(|(name, value)| valid_name(name) && !value.is_empty())
            .collect();
        let configured = configured.into_iter().filter(|(name, _)| valid_name(name)).collect();
        Self { values: RwLock::default(), configured, from_env, resolve }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, String>> {
        self.values.read().unwrap_or_else(|e| e.into_inner())
    }

    /// The value given for `name` this session.
    pub fn get(&self, name: &str) -> Option<String> {
        self.read().get(name).cloned()
    }

    /// The names given so far.
    pub fn names(&self) -> Vec<String> {
        self.read().keys().cloned().collect()
    }

    /// How the user's config says to get `name` (`command:…`, `env:…` or the value).
    pub fn configured(&self, name: &str) -> Option<&str> {
        self.configured.get(name).map(String::as_str)
    }

    /// `MARV_SECRET_<name>` as it was in Marv's environment at start.
    pub fn from_env(&self, name: &str) -> Option<&str> {
        self.from_env.get(name).map(String::as_str)
    }

    /// Reads a config entry, or (`command:<what the person typed>`) a command's output, on the host, off the async
    /// runtime (a password manager may wait for its unlock).
    pub async fn resolve(&self, spec: &str) -> Result<String, String> {
        let Some(resolve) = self.resolve.clone() else {
            return Err("this session can't run commands for secrets".into());
        };
        let spec = spec.to_string();
        tokio::task::spawn_blocking(move || resolve(&spec)).await.map_err(|e| e.to_string())?
    }

    /// Keeps `value` as secret `name` for the session. Refused (with why, for the model: never the value) when it's
    /// empty, too short to be told apart from ordinary output ([`marv_core::MIN_SECRET_CHARS`]: it couldn't be
    /// redacted without mangling everything), too long, or holds a line break or NUL.
    pub fn insert(&self, name: &str, value: &str) -> Result<(), String> {
        let value = value.trim();
        let chars = value.chars().count();
        if chars == 0 {
            return Err(format!("The value given for {name} is empty."));
        }
        if chars < marv_core::MIN_SECRET_CHARS {
            return Err(format!(
                "The value given for {name} is shorter than {} characters: Marv can't keep a value that short out of the output, so it wasn't kept.",
                marv_core::MIN_SECRET_CHARS
            ));
        }
        if chars > MAX_SECRET_CHARS {
            return Err(format!("The value given for {name} is longer than {MAX_SECRET_CHARS} characters."));
        }
        if value.contains(['\n', '\r', '\0']) {
            return Err(format!("The value given for {name} has more than one line."));
        }
        self.values.write().unwrap_or_else(|e| e.into_inner()).insert(name.to_string(), value.to_string());
        Ok(())
    }

    /// Every value this session knows or may be given without asking (the environment's and the config's literal
    /// ones, from the start), with its name, longest first so one that holds another is replaced whole.
    fn known(&self) -> Vec<(String, String)> {
        let mut known: Vec<(String, String)> = self.read().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        known.extend(self.from_env.iter().map(|(k, v)| (k.clone(), v.clone())));
        known.extend(
            self.configured
                .iter()
                .filter(|(_, spec)| !spec.starts_with("command:") && !spec.starts_with("env:"))
                .map(|(k, v)| (k.clone(), v.trim().to_string())),
        );
        known.retain(|(_, v)| v.chars().count() >= marv_core::MIN_SECRET_CHARS);
        known.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.cmp(b)));
        known.dedup_by(|a, b| a.1 == b.1);
        known
    }

    /// Whether there's anything to redact.
    pub fn is_empty(&self) -> bool {
        self.known().is_empty()
    }

    /// `text` with every secret's value replaced by [`redacted_text`].
    pub fn redact_in(&self, text: &mut String) {
        for (name, value) in self.known() {
            if text.contains(value.as_str()) {
                *text = text.replace(value.as_str(), &redacted_text(&name));
            }
        }
    }
}

/// The variables a command gets for the secrets its text names ([`referenced`]): empty when it names none. Refused
/// for a subagent (secrets are the main agent's, like the question that brought them) and for a name not given yet
/// (the model asks with `secret_request` first).
pub fn env_for(command: &str, ctx: &ToolContext) -> Result<marv_sandbox::PrivateEnv, ToolError> {
    let names = referenced(command);
    if names.is_empty() {
        return Ok(marv_sandbox::PrivateEnv::default());
    }
    if ctx.mode.is_subagent() {
        return Err(ToolError::new(format!(
            "Only the main agent's commands can use secrets (this one names {}). Say in your report what needs it.",
            names.iter().map(|n| env_name(n)).collect::<Vec<_>>().join(", ")
        )));
    }
    let mut env = Vec::new();
    let mut missing = Vec::new();
    for name in names {
        match ctx.user_secrets.get(&name) {
            Some(value) => env.push((env_name(&name), value)),
            None => missing.push(name),
        }
    }
    if !missing.is_empty() {
        return Err(ToolError::new(format!(
            "No secret {} yet: ask for it with secret_request first.",
            missing.iter().map(|n| env_name(n)).collect::<Vec<_>>().join(", ")
        )));
    }
    Ok(marv_sandbox::PrivateEnv(env))
}

/// The line the approval card shows for a command that uses secrets.
pub fn uses_line(names: &[String]) -> String {
    let vars: Vec<String> = names.iter().map(|n| format!("{n} (${})", env_name(n))).collect();
    format!("gets your secret{} {}", if names.len() == 1 { "" } else { "s" }, vars.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLY: &str = "fly-guard-0123456789abcdef";

    #[test]
    fn names_and_references_are_strict() {
        assert!(valid_name("FLY_TOKEN") && valid_name("A1"));
        for bad in ["fly", "F", "_FLY", "1FLY", "FLY-TOKEN", &"A".repeat(42)] {
            assert!(!valid_name(bad), "{bad}");
        }
        let cmd = r#"FLY_API_TOKEN="$MARV_SECRET_FLY_TOKEN" flyctl deploy; echo ${MARV_SECRET_NPM}; echo $MARV_SECRET_FLY_TOKEN"#;
        assert_eq!(referenced(cmd), ["FLY_TOKEN", "NPM"]);
        // A longer variable isn't the shorter secret; a lowercase name isn't a secret's.
        assert!(referenced("echo $MARV_SECRET_FLYx $MARV_SECRET_fly MARV_SECRET_X").is_empty());
        assert_eq!(referenced("echo ${MARV_SECRET_FLY_TOKEN:-none}"), ["FLY_TOKEN"]);
    }

    #[test]
    fn a_value_is_kept_and_redacted_by_name_and_never_shown_by_debug() {
        let env = BTreeMap::from([
            ("MARV_SECRET_NPM".to_string(), "npm-guard-0123456789".to_string()),
            ("OTHER".to_string(), "other-value-0123456789".to_string()),
        ]);
        let store = SecretStore::new(BTreeMap::from([("LIT".into(), "literal-guard-0123456789".into())]), &env, None);
        assert_eq!(store.from_env("NPM"), Some("npm-guard-0123456789"));
        assert!(store.insert("FLY_TOKEN", "short").unwrap_err().contains("shorter than 8"));
        assert!(store.insert("FLY_TOKEN", "a\nb-0123456789").is_err());
        store.insert("FLY_TOKEN", &format!(" {FLY}\n")).unwrap();
        assert_eq!(store.get("FLY_TOKEN").as_deref(), Some(FLY));
        let mut text = format!("token={FLY} npm=npm-guard-0123456789 lit=literal-guard-0123456789 other=other-value-0123456789");
        store.redact_in(&mut text);
        assert_eq!(
            text,
            "token=[redacted: secret FLY_TOKEN] npm=[redacted: secret NPM] lit=[redacted: secret LIT] other=other-value-0123456789"
        );
        let shown = format!("{store:?}");
        assert!(!shown.contains(FLY) && !shown.contains("npm-guard") && shown.contains("FLY_TOKEN"), "{shown}");
    }

    #[test]
    fn only_the_main_agent_gets_the_secrets_its_command_names() {
        let mut ctx = ToolContext::new("/tmp");
        let store = SecretStore::default();
        store.insert("FLY_TOKEN", FLY).unwrap();
        store.insert("OTHER", "other-guard-0123456789").unwrap();
        ctx.user_secrets = Arc::new(store);
        let env = env_for("flyctl deploy --access-token $MARV_SECRET_FLY_TOKEN", &ctx).unwrap();
        assert_eq!(env.0, [("MARV_SECRET_FLY_TOKEN".to_string(), FLY.to_string())]);
        assert!(env_for("env", &ctx).unwrap().0.is_empty());
        assert!(env_for("echo $MARV_SECRET_NOPE", &ctx).unwrap_err().0.contains("secret_request first"));
        ctx.mode = crate::CallMode::Subagent { unattended: false };
        assert!(env_for("echo $MARV_SECRET_FLY_TOKEN", &ctx).unwrap_err().0.contains("Only the main agent"));
    }
}
