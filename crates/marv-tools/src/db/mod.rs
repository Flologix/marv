//! `db` (#329): look at a database's schema and query it, read-only unless a write is asked for. New in marv-rs.
//!
//! - **Connections** come from the user's `"databases"` and the project's `.marv/db.json` ([`config`]): SQLite files
//!   and Postgres servers. Passwords only from the user's own file, as a custom provider's key (`env:`, `command:`),
//!   and never shown: not on the card, not in a result ([`config::redact`]). The session offers the tool only where
//!   at least one connection is configured when it starts (the tool list is fixed for the session: the cache).
//! - **`schema`**: the tables and views with row counts (SQLite, exact while quick) or estimates (Postgres), or one
//!   table's columns, keys, constraints and indexes. **`query`**: one SQL statement; the first [`grid::MAX_SHOWN_ROWS`]
//!   rows as a table, and every row fetched (at most [`MAX_ROWS`]) saved as CSV in the session's tool-output folder
//!   (`<call id>.database.csv`), which `read_file` and `grep` read.
//! - **Read-only by the database, not by reading the SQL**: SQLite opens the file read-only with `query_only`
//!   ([`sqlite`]); Postgres runs a read-only transaction with a statement timeout ([`postgres`]). Each call has
//!   [`TIMEOUT`].
//! - **Writes** (`write: true`, `query` only) ask every time (no "always", no yolo), the card shows the statement, and
//!   it runs in one transaction. Never in plan mode.
//! - **Asking.** An SQLite read runs unasked, like `read_file` (a local file, nothing leaves the machine). A Postgres
//!   call reaches the network (`uses_network`): it asks, once per connection with "don't ask again" (scope
//!   `db:<name>`), and every time once the conversation is tainted, as web_fetch does: the SQL the model writes can
//!   carry data to that server.
//! - **What comes back is the database's, not the project's** (`Provenance::Database`, outside): an app's rows hold
//!   whatever its users typed, so they're fenced as data and taint the conversation, SQLite or Postgres, schema or
//!   rows (table and column names can be planted too). docs/SECURITY.md.
//! - Kind `Read`: plan mode keeps it (a write is refused there), and it may run beside other reads. It's the main
//!   agent's only (`MAIN_AGENT_ONLY`): a write needs the person, and a subagent's own approvals don't carry the
//!   connection's.

pub mod config;
pub mod grid;
mod postgres;
mod sqlite;

use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::types::{Preview, Scope, Tool, ToolContext, ToolError, ToolOutput};
use config::{Connection, Target};
use grid::Grid;

pub const DB: &str = "db";
/// Rows fetched (and saved to the CSV); past it the result says there were more.
pub const MAX_ROWS: usize = 10_000;
/// How long one call's statement may run.
pub const TIMEOUT: Duration = Duration::from_secs(30);
/// What a read that tried to write is told.
pub const WRITE_HINT: &str = "This statement changes the database, and queries are read-only. If the change is really wanted, run it again with write: true (the user is asked first).";
/// What SQL with several statements is told.
pub const ONE_STATEMENT: &str = "Send one SQL statement per call.";

pub const DB_DESCRIPTION: &str = "Look at a configured database (SQLite or Postgres) without changing it. schema lists the tables and views with row counts; with table, that table's columns, keys and indexes. query runs one SQL statement in a read-only transaction and returns the first rows as a table; every row fetched is saved as CSV and the result names the file. Prefer this to psql or sqlite3 in bash. Start with schema, then write a query that answers the question (aggregate in SQL rather than fetching many rows). A change (INSERT, UPDATE, DDL) needs write: true and the user's approval each time.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DbAction {
    Schema,
    Query,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DbInput {
    pub action: DbAction,
    pub connection: Option<String>,
    pub table: Option<String>,
    pub sql: Option<String>,
    #[serde(default)]
    pub write: bool,
}

/// What a backend is asked to do.
#[derive(Debug, Clone)]
pub enum Request {
    Schema { table: Option<String> },
    Query { sql: String, write: bool },
}

/// What a backend answers.
#[derive(Debug)]
pub enum Outcome {
    /// A statement's rows; `changed`: a write's rows changed.
    Rows { grid: Grid, changed: Option<u64> },
    /// Schema text, already formatted.
    Schema(String),
}

pub struct Db;

impl Db {
    /// The call's connection, or None when it can't be found (the run then says why).
    fn connection(input: &DbInput, ctx: &ToolContext) -> Option<Connection> {
        config::find(ctx, input.connection.as_deref()).ok()
    }

    fn network(input: &DbInput, ctx: &ToolContext) -> bool {
        Self::connection(input, ctx).is_some_and(|c| c.is_network())
    }
}

fn request(input: &DbInput) -> Request {
    match input.action {
        DbAction::Schema => Request::Schema { table: input.table.clone().filter(|t| !t.trim().is_empty()) },
        DbAction::Query => Request::Query { sql: input.sql.clone().unwrap_or_default(), write: input.write },
    }
}

#[async_trait]
impl Tool for Db {
    type Input = DbInput;

    fn name(&self) -> &str {
        DB
    }
    fn description(&self) -> &str {
        DB_DESCRIPTION
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["schema", "query"], "description": "schema: list the tables, or describe one. query: run one SQL statement."},
                "connection": {"type": "string", "description": "Which configured connection (default: the only one), or sqlite:<path> for an SQLite file in the project."},
                "table": {"type": "string", "description": "schema: the table or view to describe (schema.table for Postgres outside the search path)."},
                "sql": {"type": "string", "minLength": 1, "description": "query: one SQL statement."},
                "write": {"type": "boolean", "description": "query: the statement changes the database. The user approves each one; it runs in a transaction. Default false (read-only)."}
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Read
    }
    /// A database's contents: whoever can write to it wrote them.
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::Database
    }
    fn check(&self, input: &DbInput) -> Result<(), String> {
        match input.action {
            DbAction::Query if input.sql.as_deref().is_none_or(|s| s.trim().is_empty()) => {
                Err("sql: query needs one SQL statement".into())
            }
            DbAction::Query if input.table.is_some() => Err("table: only for schema".into()),
            DbAction::Schema if input.sql.is_some() || input.write => Err("sql, write: only for query".into()),
            _ => Ok(()),
        }
    }
    fn label(&self, input: &DbInput) -> String {
        let on = input.connection.as_deref().map_or(String::new(), |c| format!("{c}: "));
        match input.action {
            DbAction::Schema => format!("{on}schema {}", input.table.as_deref().unwrap_or("")).trim_end().to_string(),
            DbAction::Query => {
                let sql: String = input.sql.as_deref().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
                let sql = if sql.chars().count() > 80 { sql.chars().take(79).collect::<String>() + "…" } else { sql };
                format!("{on}{}{sql}", if input.write { "write " } else { "" })
            }
        }
    }
    /// A write always asks; a network database asks (once per connection); a local SQLite read doesn't.
    fn needs_approval_in(&self, input: &DbInput, ctx: &ToolContext) -> Option<bool> {
        Some(input.write || Self::network(input, ctx))
    }
    fn uses_network_in(&self, input: &DbInput, ctx: &ToolContext) -> bool {
        Self::network(input, ctx)
    }
    /// A write is asked every time: what it changes isn't in /undo's snapshot (a server) or not reliably (a file
    /// open elsewhere).
    fn once(&self, input: &DbInput, _ctx: &ToolContext) -> bool {
        input.write
    }
    fn scope_in(&self, input: &DbInput, ctx: &ToolContext) -> Option<Scope> {
        let name = Self::connection(input, ctx).map_or_else(|| input.connection.clone().unwrap_or_default(), |c| c.name);
        Some(if input.write {
            Scope { key: format!("db-write:{name}"), description: format!("changing database {name}") }
        } else {
            Scope { key: format!("db:{name}"), description: format!("reading database {name}") }
        })
    }
    async fn preview(&self, input: &DbInput, ctx: &ToolContext) -> Result<Preview, ToolError> {
        let conn = config::find(ctx, input.connection.as_deref())?;
        if input.write && ctx.plan_mode.is_some() {
            return Err(ToolError::new("Plan mode is on: the database can't be changed until the user approves a plan."));
        }
        let shown = conn.shown(ctx);
        Ok(match (input.action, input.write) {
            (DbAction::Schema, _) => Preview {
                title: format!("Read the schema of database {}", conn.name),
                text: input.table.clone(),
                note: Some(format!("{shown} · read-only")),
                ..Preview::default()
            },
            (DbAction::Query, false) => Preview {
                title: format!("Query database {}", conn.name),
                text: input.sql.clone(),
                note: Some(format!("{shown} · read-only transaction")),
                ..Preview::default()
            },
            (DbAction::Query, true) => Preview {
                title: format!("Change database {}", conn.name),
                text: input.sql.clone(),
                note: Some(format!("{shown} · one transaction")),
                warning: Some("changes the database".into()),
                ..Preview::default()
            },
        })
    }
    async fn run(&self, input: &DbInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let conn = config::find(ctx, input.connection.as_deref())?;
        if input.write && ctx.plan_mode.is_some() {
            return Err(ToolError::new("Plan mode is on: the database can't be changed until the user approves a plan."));
        }
        let (outcome, password) = match &conn.target {
            Target::Sqlite(path) => (sqlite::run(path.clone(), request(input), ctx.cancel.clone(), TIMEOUT).await, None),
            Target::Postgres { url, password } => {
                let password =
                    match password {
                        Some(spec) => Some(ctx.user_secrets.resolve(spec).await.map_err(|why| {
                            ToolError(format!("The password of connection {} couldn't be read: {why}", conn.name))
                        })?),
                        None => None,
                    };
                let outcome = postgres::run(url, password.as_deref(), request(input), ctx.cancel.clone(), TIMEOUT).await;
                // A password written into the URL is one too.
                let in_url = postgres::url_password(url);
                (outcome, password.or(in_url))
            }
        };
        let mut out = match outcome {
            Ok(outcome) => answer(outcome, &conn, ctx, password.as_deref()),
            Err(why) => ToolOutput::error(why),
        };
        config::redact(&mut out.output, password.as_deref());
        Ok(out)
    }
}

/// The result the model reads: the table (or schema), what was left out, and the CSV's path.
fn answer(outcome: Outcome, conn: &Connection, ctx: &ToolContext, password: Option<&str>) -> ToolOutput {
    let (grid, changed) = match outcome {
        Outcome::Schema(text) => {
            let lines = text.lines().count();
            return ToolOutput::ok(crate::output::cut_for_model(&text), format!("{lines} lines"));
        }
        Outcome::Rows { grid, changed } => (grid, changed),
    };
    let n = grid.rows.len();
    let rows = |n: usize| if n == 1 { "1 row".to_string() } else { format!("{n} rows") };
    let mut head = match changed {
        Some(c) => format!("Done in one transaction on {}: {} changed.", conn.name, rows(c as usize)),
        None if grid.more => format!("The first {} (there are more).", rows(n)),
        None => format!("{}.", rows(n)),
    };
    if grid.columns.is_empty() {
        return ToolOutput::ok(head, rows(changed.unwrap_or(0) as usize));
    }
    if n > grid::MAX_SHOWN_ROWS {
        head.push_str(&format!(" Showing the first {}.", grid::MAX_SHOWN_ROWS));
    }
    if n > 0
        && let Some(dir) = &ctx.tool_output
    {
        let mut csv = grid.csv();
        config::redact(&mut csv, password);
        ctx.secrets.redact_in(&mut csv);
        ctx.user_secrets.redact_in(&mut csv);
        let call = ctx.call_id.as_deref().unwrap_or("call");
        if let Ok(path) = crate::output::save_as(&csv, dir, call, marv_core::Provenance::Database, "csv") {
            head.push_str(&format!(" All {} fetched are in {} (CSV).", rows(n), path.display()));
        }
    }
    let text = format!("{head}\n\n{}", grid.table());
    let summary = if grid.more { format!("{}+", rows(n)) } else { rows(n) };
    ToolOutput::ok(crate::output::cut_for_model(&text), summary)
}

#[cfg(test)]
mod tests;
