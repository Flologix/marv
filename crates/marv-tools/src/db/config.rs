//! The db tool's connections (#329): the user's `"databases"` and the project's `.marv/db.json`, and which one a call
//! names.
//!
//! ```json
//! {
//!   "app": "postgres://app@localhost:5432/app",
//!   "dev": "sqlite:./data/dev.db",
//!   "prod": {"url": "postgres://readonly@db.example.com/app", "password": "env:PROD_DB_PASSWORD"}
//! }
//! ```
//!
//! - **The user's entries** (`"databases"` in `~/.marv/config.json`) may carry a `password`: `env:NAME`, `command:…`
//!   or the value, read exactly as a custom provider's key is (`marv_session::providers::resolve_key`, through
//!   [`crate::secrets::SecretStore::resolve`]). The value goes only into the connection: never into the conversation,
//!   a tool result or an approval card ([`redact`]).
//! - **The project's** `.marv/db.json` may not: a repository must not run a `command:` on the host or send one of the
//!   user's variables to a server it chose. Its Postgres URLs are shown on the approval card like any network target.
//!   A user entry of the same name wins.
//! - A project entry's SQLite file must be inside the project (or an added folder), checked like any file path; a
//!   user entry's may be anywhere the user put it. A call may also name a file directly, `sqlite:<path>` (inside the
//!   project only). A Postgres server can't be named in a call: only configured ones, so the model can't pick a host.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::Value;

use crate::types::{ToolContext, ToolError};

/// The project's file of connections.
pub const PROJECT_FILE: &str = ".marv/db.json";

/// One connection as written: its URL and, in the user's file only, how to get its password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub url: String,
    pub password: Option<String>,
}

/// The user's own connections (`"databases"`), by name. `Debug` never shows a password.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Databases(pub BTreeMap<String, Entry>);

impl std::fmt::Debug for Databases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

impl Databases {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Where a connection leads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// An SQLite file, absolute and existing.
    Sqlite(PathBuf),
    /// A Postgres server: its connection string as written (it may hold a password: never shown), and the user's
    /// password spec.
    Postgres { url: String, password: Option<String> },
}

/// The connection a call runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connection {
    pub name: String,
    pub target: Target,
}

impl Connection {
    pub fn is_network(&self) -> bool {
        matches!(self.target, Target::Postgres { .. })
    }

    /// How the approval card and errors name it, without a password: `postgres app@db.example.com:5432/app`.
    pub fn shown(&self, ctx: &ToolContext) -> String {
        match &self.target {
            Target::Sqlite(path) => {
                let shown = path.strip_prefix(&ctx.root).map_or_else(|_| path.display().to_string(), |p| p.display().to_string());
                format!("sqlite {shown}")
            }
            Target::Postgres { url, .. } => format!("postgres {}", super::postgres::describe(url)),
        }
    }
}

/// Parses a `"databases"` object (the user's file: `project` false) or `.marv/db.json` (`project` true). Every problem
/// is named by its entry, as the config's other checks are.
pub fn parse(value: &Value, project: bool) -> Result<BTreeMap<String, Entry>, Vec<String>> {
    let Some(map) = value.as_object() else {
        return Err(vec!["expected an object of connections by name, like {\"app\": \"postgres://app@localhost/app\"}".into()]);
    };
    let mut out = BTreeMap::new();
    let mut problems = Vec::new();
    for (name, entry) in map {
        if !valid_name(name) {
            problems.push(format!("{name}: a connection's name is letters, digits, - and _"));
            continue;
        }
        let entry = match entry {
            Value::String(url) => Entry { url: url.trim().to_string(), password: None },
            Value::Object(fields) => {
                if let Some(other) = fields.keys().find(|k| !["url", "password"].contains(&k.as_str())) {
                    problems.push(format!("{name}.{other}: unknown field (a connection has url and password)"));
                    continue;
                }
                let Some(url) = fields.get("url").and_then(Value::as_str) else {
                    problems.push(format!("{name}.url: expected a string"));
                    continue;
                };
                let password = match fields.get("password") {
                    None => None,
                    Some(_) if project => {
                        problems.push(format!(
                            "{name}.password: a project's db.json can't hold passwords; put the connection in your own config's \"databases\""
                        ));
                        continue;
                    }
                    Some(Value::String(p)) if !p.trim().is_empty() && p != "env:" && p != "command:" => Some(p.clone()),
                    Some(_) => {
                        problems.push(format!(
                            "{name}.password: expected \"env:<VARIABLE>\", \"command:<a command that prints it>\" or the value"
                        ));
                        continue;
                    }
                };
                Entry { url: url.trim().to_string(), password }
            }
            _ => {
                problems.push(format!("{name}: expected a URL (\"sqlite:./data.db\", \"postgres://…\") or {{\"url\": …}}"));
                continue;
            }
        };
        if sqlite_path(&entry.url).is_none() && !is_postgres(&entry.url) {
            problems.push(format!("{name}: only sqlite:<path> and postgres:// connections are supported"));
            continue;
        }
        out.insert(name.clone(), entry);
    }
    if problems.is_empty() { Ok(out) } else { Err(problems) }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The path of a `sqlite:` URL (`sqlite:./x.db`, `sqlite:///abs/x.db`).
pub fn sqlite_path(url: &str) -> Option<&str> {
    let path = url.strip_prefix("sqlite:")?;
    let path = path.strip_prefix("//").unwrap_or(path);
    (!path.is_empty()).then_some(path)
}

fn is_postgres(url: &str) -> bool {
    url.starts_with("postgres://") || url.starts_with("postgresql://")
}

/// The project's connections (`.marv/db.json`); none when there's no file.
fn project_entries(ctx: &ToolContext) -> Result<BTreeMap<String, Entry>, ToolError> {
    let path = ctx.root.join(PROJECT_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(ToolError(format!("Can't read {PROJECT_FILE}: {e}"))),
    };
    let value: Value = serde_json::from_str(&text).map_err(|e| ToolError(format!("{PROJECT_FILE} isn't valid JSON: {e}")))?;
    parse(&value, true).map_err(|problems| ToolError(format!("{PROJECT_FILE}: {}", problems.join("; "))))
}

/// Every connection name this call could use, sorted (for errors and the default).
pub fn names(ctx: &ToolContext) -> Vec<String> {
    let mut names: Vec<String> = ctx.databases.0.keys().cloned().collect();
    names.extend(project_entries(ctx).unwrap_or_default().into_keys());
    names.sort();
    names.dedup();
    names
}

/// The connection a call names: a configured name (the user's beats the project's), `sqlite:<path>` inside the
/// project, or (no name) the only one there is.
pub fn find(ctx: &ToolContext, name: Option<&str>) -> Result<Connection, ToolError> {
    let project = project_entries(ctx)?;
    let name = match name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(name) => name.to_string(),
        None => {
            let all = names(ctx);
            match all.as_slice() {
                [only] => only.clone(),
                [] => return Err(ToolError::new(no_connections())),
                _ => return Err(ToolError(format!("Several connections: pass connection, one of {}.", all.join(", ")))),
            }
        }
    };
    if let Some(path) = sqlite_path(&name) {
        return Ok(Connection { name: name.clone(), target: Target::Sqlite(sqlite_file(ctx, path, true)?) });
    }
    let (entry, from_project) = match (ctx.databases.0.get(&name), project.get(&name)) {
        (Some(entry), _) => (entry.clone(), false),
        (None, Some(entry)) => (entry.clone(), true),
        (None, None) => {
            let all = names(ctx);
            return Err(ToolError(if all.is_empty() {
                no_connections()
            } else {
                format!("No connection named \"{name}\". Configured: {}.", all.join(", "))
            }));
        }
    };
    let target = match sqlite_path(&entry.url) {
        Some(path) => Target::Sqlite(sqlite_file(ctx, path, from_project)?),
        None => Target::Postgres { url: entry.url, password: entry.password },
    };
    Ok(Connection { name, target })
}

fn no_connections() -> String {
    format!(
        "No database connections are configured. Add one to {PROJECT_FILE} (e.g. {{\"dev\": \"sqlite:./data.db\"}}) or to \"databases\" in your config, or pass connection \"sqlite:<path>\" for a file in the project."
    )
}

/// An SQLite file's absolute path: inside the project (or an added folder) for the project's entries and a call's own
/// `sqlite:` path, as the file tools check it; anywhere for the user's own entries (relative to the project). It must
/// exist: the tool never creates a database.
fn sqlite_file(ctx: &ToolContext, path: &str, confined: bool) -> Result<PathBuf, ToolError> {
    let absolute = if confined {
        crate::files::resolve_in_project(ctx, path)?
    } else {
        let expanded = marv_sandbox::paths::expand_home(path, &ctx.home);
        if expanded.is_absolute() { expanded } else { ctx.root.join(expanded) }
    };
    if !crate::files::is_regular_file(&absolute) {
        return Err(ToolError(format!("\"{path}\" isn't an SQLite file (it doesn't exist, or isn't a file).")));
    }
    Ok(absolute)
}

/// `text` with every occurrence of `secret` (a password, at least 4 characters) replaced: a driver's error or a
/// column can echo it.
pub fn redact(text: &mut String, secret: Option<&str>) {
    if let Some(secret) = secret.filter(|s| s.chars().count() >= 4)
        && text.contains(secret)
    {
        *text = text.replace(secret, "[redacted: database password]");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_projects_file_cant_hold_passwords_and_only_two_kinds_are_known() {
        let raw = json!({"a": "sqlite:./a.db", "b": {"url": "postgres://u@h/d", "password": "env:PW"}});
        let user = parse(&raw, false).unwrap();
        assert_eq!(user["b"].password.as_deref(), Some("env:PW"));
        let problems = parse(&raw, true).unwrap_err();
        assert!(problems[0].starts_with("b.password: a project's db.json can't hold passwords"), "{problems:?}");
        let problems =
            parse(&json!({"m": "mysql://h/d", "x y": "sqlite:a", "e": {"url": "sqlite:a", "password": "env:"}}), false)
                .unwrap_err();
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(format!("{:?}", Databases(user)).contains("\"b\"") && !format!("{:?}", problems).contains("PW"));
    }

    #[test]
    fn a_call_finds_the_users_entry_first_and_a_project_sqlite_file_only_inside_the_project() {
        let root = crate::test_support::TempDir::new("db-config");
        root.write("data.db", "");
        root.write(".marv/db.json", r#"{"dev": "sqlite:./data.db", "out": "sqlite:/etc/passwd", "app": "postgres://p@h/d"}"#);
        let mut ctx = ToolContext::new(root.path());
        let dev = find(&ctx, Some("dev")).unwrap();
        assert_eq!(dev.target, Target::Sqlite(root.path().join("data.db")));
        assert!(find(&ctx, Some("out")).unwrap_err().0.contains("outside the project"));
        assert!(find(&ctx, Some("sqlite:/etc/passwd")).unwrap_err().0.contains("outside the project"));
        assert!(find(&ctx, Some("nope")).unwrap_err().0.contains("Configured: app, dev, out"));
        assert!(find(&ctx, None).unwrap_err().0.contains("Several connections"));
        ctx.databases = std::sync::Arc::new(Databases(BTreeMap::from([(
            "app".into(),
            Entry { url: "postgres://mine@h/d".into(), password: None },
        )])));
        assert!(matches!(find(&ctx, Some("app")).unwrap().target, Target::Postgres { url, .. } if url == "postgres://mine@h/d"));
    }

    #[test]
    fn a_password_is_redacted_wherever_it_shows() {
        let mut text = "connect to h failed: password hunter22 rejected".to_string();
        redact(&mut text, Some("hunter22"));
        assert_eq!(text, "connect to h failed: password [redacted: database password] rejected");
    }
}
