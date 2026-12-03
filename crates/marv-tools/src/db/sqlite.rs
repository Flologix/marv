//! The db tool on an SQLite file, in Marv's own process (like `read_file`), on a blocking thread.
//!
//! Read-only is the database's doing, not a reading of the SQL: the file is opened `SQLITE_OPEN_READ_ONLY` (never
//! created, no URI parameters), `query_only` is on, and a statement SQLite itself says writes
//! (`sqlite3_stmt_readonly`) is refused before it runs. `ATTACH` is off (`SQLITE_LIMIT_ATTACHED` 0): it would open any
//! other file on the machine (a browser's history) read-only too, and `VACUUM INTO` (which writes a new file even on
//! a read-only connection) needs it. `trusted_schema` is off, so a planted view or trigger can't call functions with
//! side effects. (`PRAGMA query_only = OFF` counts as a read to SQLite and runs, but changes nothing: the file is still
//! open read-only, and every call gets a fresh connection.) A write (`write: true`, asked every time) opens it read-write and runs in one transaction.
//!
//! The time limit and Esc interrupt the statement (`sqlite3_interrupt`); an interrupted write rolls back.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::limits::Limit;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, Statement};
use tokio_util::sync::CancellationToken;

use super::grid::Grid;
use super::{MAX_ROWS, Outcome, Request, WRITE_HINT};

/// Runs `request` on the file at `path`, stopped after `timeout` or when `cancel` fires.
pub async fn run(path: PathBuf, request: Request, cancel: CancellationToken, timeout: Duration) -> Result<Outcome, String> {
    let handle: Arc<Mutex<Option<rusqlite::InterruptHandle>>> = Arc::default();
    let shared = handle.clone();
    let mut job = tokio::task::spawn_blocking(move || {
        let write = matches!(request, Request::Query { write: true, .. });
        let mut conn = open(&path, write).map_err(|e| format!("Can't open the database: {e}"))?;
        *shared.lock().unwrap_or_else(|e| e.into_inner()) = Some(conn.get_interrupt_handle());
        match request {
            Request::Schema { table: None } => list_tables(&conn),
            Request::Schema { table: Some(table) } => describe_table(&conn, &table),
            Request::Query { sql, write: false } => read(&conn, &sql),
            Request::Query { sql, write: true } => change(&mut conn, &sql),
        }
        .map_err(|e| e.to_string())
    });
    let stopped = tokio::select! {
        done = &mut job => return done.map_err(|e| e.to_string())?,
        _ = tokio::time::sleep(timeout) => format!("The statement took longer than {} s and was stopped.", timeout.as_secs()),
        _ = cancel.cancelled() => "Stopped.".to_string(),
    };
    if let Some(h) = handle.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        h.interrupt();
    }
    // Wait for it to wind down, so an interrupted write has rolled back before the call returns.
    let _ = job.await;
    Err(stopped)
}

/// A failure: SQLite's, or one of the tool's own sentences.
#[derive(Debug)]
enum Fail {
    Db(rusqlite::Error),
    Said(String),
}

impl From<rusqlite::Error> for Fail {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e)
    }
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Db(rusqlite::Error::MultipleStatement) => write!(f, "{}", super::ONE_STATEMENT),
            Self::Db(e) => write!(f, "{e}"),
            Self::Said(s) => write!(f, "{s}"),
        }
    }
}

fn open(path: &std::path::Path, write: bool) -> rusqlite::Result<Connection> {
    let mode = if write { OpenFlags::SQLITE_OPEN_READ_WRITE } else { OpenFlags::SQLITE_OPEN_READ_ONLY };
    let conn = Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
    conn.pragma_update(None, "trusted_schema", false)?;
    if !write {
        conn.pragma_update(None, "query_only", true)?;
    }
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

fn text(value: ValueRef<'_>) -> Option<String> {
    match value {
        ValueRef::Null => None,
        ValueRef::Integer(n) => Some(n.to_string()),
        ValueRef::Real(f) => Some(f.to_string()),
        ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Some(format!("<blob, {} bytes>", b.len())),
    }
}

/// Every row of `stmt` (at most [`MAX_ROWS`]).
fn collect(stmt: &mut Statement<'_>) -> rusqlite::Result<Grid> {
    let columns: Vec<String> = stmt.column_names().into_iter().map(str::to_string).collect();
    let mut grid = Grid { columns, ..Grid::default() };
    let width = grid.columns.len();
    let mut rows = stmt.raw_query();
    while let Some(row) = rows.next()? {
        if grid.rows.len() == MAX_ROWS {
            grid.more = true;
            break;
        }
        grid.rows.push((0..width).map(|i| row.get_ref(i).map(text)).collect::<rusqlite::Result<_>>()?);
    }
    Ok(grid)
}

fn read(conn: &Connection, sql: &str) -> Result<Outcome, Fail> {
    let mut stmt = conn.prepare(sql)?;
    if !stmt.readonly() {
        return Err(Fail::Said(WRITE_HINT.into()));
    }
    Ok(Outcome::Rows { grid: collect(&mut stmt)?, changed: None })
}

fn change(conn: &mut Connection, sql: &str) -> Result<Outcome, Fail> {
    let tx = conn.transaction()?;
    let (grid, changed) = {
        let mut stmt = tx.prepare(sql)?;
        let grid = if stmt.column_count() > 0 { collect(&mut stmt)? } else { Grid::default() };
        if grid.columns.is_empty() {
            stmt.raw_execute()?;
        }
        (grid, tx.changes())
    };
    tx.commit()?;
    Ok(Outcome::Rows { grid, changed: Some(changed) })
}

/// SQL's way to name `name` as an identifier.
fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn list_tables(conn: &Connection) -> Result<Outcome, Fail> {
    let mut stmt = conn.prepare(
        "SELECT name, type, (SELECT count(*) FROM pragma_table_info(m.name)) FROM sqlite_schema m \
         WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )?;
    let tables: Vec<(String, String, i64)> =
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    let started = std::time::Instant::now();
    let mut grid = Grid { columns: vec!["name".into(), "kind".into(), "columns".into(), "rows".into()], ..Grid::default() };
    for (name, kind, columns) in tables {
        // Counting is exact, so on a big file it's slow: past a second, the rest are left unknown.
        let rows = if kind == "table" && started.elapsed() < Duration::from_secs(1) {
            conn.query_row(&format!("SELECT count(*) FROM {}", quoted(&name)), [], |r| r.get::<_, i64>(0))
                .ok()
                .map(|n| n.to_string())
        } else {
            None
        };
        grid.rows.push(vec![Some(name), Some(kind), Some(columns.to_string()), Some(rows.unwrap_or_else(|| "?".into()))]);
    }
    Ok(Outcome::Schema(if grid.rows.is_empty() { "No tables.".into() } else { grid.table() }))
}

fn describe_table(conn: &Connection, table: &str) -> Result<Outcome, Fail> {
    let kind: Option<String> = conn
        .query_row("SELECT type FROM sqlite_schema WHERE name = ?1 AND type IN ('table', 'view')", [table], |r| r.get(0))
        .ok();
    let Some(kind) = kind else {
        return Err(Fail::Said(format!("No table or view named \"{table}\". Call schema without table to list them.")));
    };
    let mut columns = conn.prepare(
        "SELECT name, type, CASE \"notnull\" WHEN 1 THEN 'no' ELSE 'yes' END, dflt_value, \
         CASE WHEN pk > 0 THEN 'primary key' ELSE '' END FROM pragma_table_xinfo(?1) WHERE hidden = 0 ORDER BY cid",
    )?;
    let mut grid =
        Grid { columns: vec!["column".into(), "type".into(), "null".into(), "default".into(), "key".into()], ..Grid::default() };
    let mut rows = columns.query([table])?;
    while let Some(r) = rows.next()? {
        grid.rows.push((0..5).map(|i| r.get_ref(i).map(text)).collect::<rusqlite::Result<_>>()?);
    }
    let mut out = format!("{kind} {table}\n\n{}", grid.table());
    let mut indexes = conn.prepare(
        "SELECT il.name, il.\"unique\", (SELECT group_concat(name, ', ') FROM pragma_index_info(il.name)) \
         FROM pragma_index_list(?1) il ORDER BY il.name",
    )?;
    let indexes: Vec<String> = indexes
        .query_map([table], |r| {
            let unique: bool = r.get(1)?;
            Ok(format!(
                "- {}{} ({})",
                r.get::<_, String>(0)?,
                if unique { " unique" } else { "" },
                r.get::<_, Option<String>>(2)?.unwrap_or_default()
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if !indexes.is_empty() {
        out.push_str(&format!("\n\nIndexes:\n{}", indexes.join("\n")));
    }
    let mut keys = conn.prepare("SELECT \"from\", \"table\", \"to\" FROM pragma_foreign_key_list(?1) ORDER BY id, seq")?;
    let keys: Vec<String> = keys
        .query_map([table], |r| {
            Ok(format!(
                "- {} -> {}({})",
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?.unwrap_or_default()
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if !keys.is_empty() {
        out.push_str(&format!("\n\nForeign keys:\n{}", keys.join("\n")));
    }
    if kind == "table" {
        let rows: i64 = conn.query_row(&format!("SELECT count(*) FROM {}", quoted(table)), [], |r| r.get(0))?;
        out.push_str(&format!("\n\nRows: {rows}"));
    }
    Ok(Outcome::Schema(out))
}
