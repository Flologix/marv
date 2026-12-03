//! The db tool on a Postgres server: one connection per call, over TLS when the server offers it (rustls with the
//! webpki roots, the stack reqwest already builds; `sslmode` in the URL as libpq reads it).
//!
//! Read-only is the server's doing: every read runs in `BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY` with
//! `SET LOCAL statement_timeout`, and a `SELECT 1` takes the transaction's snapshot first, so nothing the model sends
//! can switch it to read-write afterwards (`SET TRANSACTION READ WRITE` must come before any query). The model's SQL
//! is prepared first (the extended protocol takes one statement only, so `…; COMMIT; DELETE …` fails there) and
//! then run as that one statement over the simple protocol, whose rows come back as text whatever their type. After
//! [`super::MAX_ROWS`] rows the connection is dropped: the server stops sending, and the transaction is gone with it.
//!
//! A role that can only read is still the stronger guarantee (a superuser's `pg_terminate_backend` works in a
//! read-only transaction): the tool's docs say so.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures::StreamExt;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::config::Host;
use tokio_postgres::error::SqlState;
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect};
use tokio_postgres::{Client, Config, SimpleQueryMessage, Socket};
use tokio_util::sync::CancellationToken;

use super::grid::Grid;
use super::{MAX_ROWS, ONE_STATEMENT, Outcome, Request, WRITE_HINT};

/// How long connecting may take (unless the URL says `connect_timeout`).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// `user@host:port/db`, for the approval card and errors: never the password.
pub fn describe(url: &str) -> String {
    let Ok(config) = Config::from_str(url) else { return "(a connection string that doesn't parse)".into() };
    let hosts: Vec<String> = config
        .get_hosts()
        .iter()
        .enumerate()
        .map(|(i, host)| {
            let port = config.get_ports().get(i).or(config.get_ports().first()).map_or(String::new(), |p| format!(":{p}"));
            match host {
                Host::Tcp(name) => format!("{name}{port}"),
                Host::Unix(dir) => format!("{}{port}", dir.display()),
            }
        })
        .collect();
    let user = config.get_user().map_or(String::new(), |u| format!("{u}@"));
    let db = config.get_dbname().map_or(String::new(), |d| format!("/{d}"));
    let hosts = if hosts.is_empty() { "localhost".to_string() } else { hosts.join(",") };
    format!("{user}{hosts}{db}")
}

/// The password written into a connection string, if any: redacted like a configured one.
pub fn url_password(url: &str) -> Option<String> {
    Config::from_str(url).ok()?.get_password().map(|p| String::from_utf8_lossy(p).into_owned())
}

/// Runs `request` on the server at `url` (with `password`, resolved, when the user's entry has one).
pub async fn run(
    url: &str,
    password: Option<&str>,
    request: Request,
    cancel: CancellationToken,
    timeout: Duration,
) -> Result<Outcome, String> {
    let work = async {
        let client = connect(url, password).await?;
        let write = matches!(request, Request::Query { write: true, .. });
        let begin = if write {
            format!("BEGIN; SET LOCAL statement_timeout = {}", timeout.as_millis())
        } else {
            format!(
                "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET LOCAL statement_timeout = {}; SELECT 1",
                timeout.as_millis()
            )
        };
        client.batch_execute(&begin).await.map_err(|e| said(&e))?;
        let outcome = match &request {
            Request::Schema { table: None } => list_tables(&client).await?,
            Request::Schema { table: Some(table) } => describe_table(&client, table).await?,
            Request::Query { sql, .. } => query(&client, sql, write).await?,
        };
        // A read's transaction goes with the connection; a write is committed.
        if write {
            client.batch_execute("COMMIT").await.map_err(|e| said(&e))?;
        }
        Ok(outcome)
    };
    tokio::select! {
        outcome = work => outcome,
        // The server's own statement_timeout stops it there; this covers connecting and a server that doesn't answer.
        _ = tokio::time::sleep(timeout + CONNECT_TIMEOUT) => Err(format!("No answer within {} s: stopped.", (timeout + CONNECT_TIMEOUT).as_secs())),
        _ = cancel.cancelled() => Err("Stopped.".into()),
    }
}

async fn connect(url: &str, password: Option<&str>) -> Result<Client, String> {
    let mut config = Config::from_str(url).map_err(|e| format!("The connection string doesn't parse: {e}"))?;
    if let Some(password) = password {
        config.password(password);
    }
    if config.get_connect_timeout().is_none() {
        config.connect_timeout(CONNECT_TIMEOUT);
    }
    config.application_name("marv");
    let (client, connection) =
        config.connect(Tls::new()).await.map_err(|e| format!("Can't connect to {}: {}", describe(url), said(&e)))?;
    // Ends when the client is dropped (the call's end), closing the connection.
    tokio::spawn(connection);
    Ok(client)
}

/// A server error as psql shows it (message, detail, hint), with what to do about the ones the tool causes.
fn said(e: &tokio_postgres::Error) -> String {
    let Some(db) = e.as_db_error() else {
        let mut text = e.to_string();
        let mut source = std::error::Error::source(e);
        while let Some(s) = source {
            text.push_str(&format!(": {s}"));
            source = s.source();
        }
        return text;
    };
    if *db.code() == SqlState::READ_ONLY_SQL_TRANSACTION {
        return format!("{}: {}. {WRITE_HINT}", db.severity(), db.message());
    }
    if db.message().contains("cannot insert multiple commands into a prepared statement") {
        return ONE_STATEMENT.into();
    }
    let mut text = format!("{}: {}", db.severity(), db.message());
    if let Some(detail) = db.detail() {
        text.push_str(&format!("\nDETAIL: {detail}"));
    }
    if let Some(hint) = db.hint() {
        text.push_str(&format!("\nHINT: {hint}"));
    }
    text
}

async fn query(client: &Client, sql: &str, write: bool) -> Result<Outcome, String> {
    // One statement only (see the module docs), and the columns even when no row comes back.
    let statement = client.prepare(sql).await.map_err(|e| said(&e))?;
    let mut grid = Grid { columns: statement.columns().iter().map(|c| c.name().to_string()).collect(), ..Grid::default() };
    let mut changed = None;
    let stream = client.simple_query_raw(sql).await.map_err(|e| said(&e))?;
    let mut stream = std::pin::pin!(stream);
    while let Some(message) = stream.next().await {
        match message.map_err(|e| said(&e))? {
            SimpleQueryMessage::Row(row) => {
                if grid.rows.len() == MAX_ROWS {
                    grid.more = true;
                    if write {
                        // Unread rows of a write's RETURNING: the statement ran whole; let it finish.
                        continue;
                    }
                    break;
                }
                grid.rows.push((0..row.len()).map(|i| row.get(i).map(str::to_string)).collect());
            }
            SimpleQueryMessage::RowDescription(columns) => {
                grid.columns = columns.iter().map(|c| c.name().to_string()).collect();
            }
            SimpleQueryMessage::CommandComplete(n) => changed = Some(n),
            _ => {}
        }
    }
    Ok(Outcome::Rows { grid, changed: if write { changed } else { None } })
}

/// Rows of a catalog query whose columns are all cast to text.
async fn texts(
    client: &Client,
    sql: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
) -> Result<Vec<Vec<Option<String>>>, String> {
    let rows = client.query(sql, params).await.map_err(|e| said(&e))?;
    Ok(rows.iter().map(|r| (0..r.len()).map(|i| r.get::<_, Option<String>>(i)).collect()).collect())
}

async fn list_tables(client: &Client) -> Result<Outcome, String> {
    let rows = texts(
        client,
        "SELECT n.nspname::text, c.relname::text, \
           CASE c.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view' WHEN 'f' THEN 'foreign table' ELSE 'table' END, \
           CASE WHEN c.reltuples < 0 THEN NULL ELSE c.reltuples::bigint::text END \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND NOT c.relispartition \
           AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%' \
         ORDER BY 1, 2",
        &[],
    )
    .await?;
    if rows.is_empty() {
        return Ok(Outcome::Schema("No tables.".into()));
    }
    let grid = Grid {
        columns: vec!["schema".into(), "name".into(), "kind".into(), "rows (estimate)".into()],
        rows: rows
            .into_iter()
            .map(|mut r| {
                if r[3].is_none() {
                    r[3] = Some("?".into());
                }
                r
            })
            .collect(),
        more: false,
    };
    Ok(Outcome::Schema(grid.table()))
}

async fn describe_table(client: &Client, table: &str) -> Result<Outcome, String> {
    let found = texts(
        client,
        "SELECT CASE c.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view' ELSE 'table' END, \
           CASE WHEN c.reltuples < 0 THEN NULL ELSE c.reltuples::bigint::text END, c.oid::regclass::text \
         FROM pg_class c WHERE c.oid = to_regclass($1::text)",
        &[&table],
    )
    .await?;
    let Some(found) = found.into_iter().next() else {
        return Err(format!(
            "No table or view named \"{table}\". Call schema without table to list them (name it schema.table outside the search path)."
        ));
    };
    let columns = texts(
        client,
        "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod), CASE WHEN a.attnotnull THEN 'no' ELSE 'yes' END, \
           pg_get_expr(d.adbin, d.adrelid) \
         FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
         WHERE a.attrelid = to_regclass($1::text) AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
        &[&table],
    )
    .await?;
    let grid =
        Grid { columns: vec!["column".into(), "type".into(), "null".into(), "default".into()], rows: columns, more: false };
    let kind = found[0].clone().unwrap_or_default();
    let name = found[2].clone().unwrap_or_else(|| table.to_string());
    let mut out = format!("{kind} {name}\n\n{}", grid.table());
    let constraints = texts(
        client,
        "SELECT conname::text, pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = to_regclass($1::text) ORDER BY contype, conname",
        &[&table],
    )
    .await?;
    if !constraints.is_empty() {
        let lines: Vec<String> = constraints
            .iter()
            .map(|r| format!("- {}: {}", r[0].as_deref().unwrap_or(""), r[1].as_deref().unwrap_or("")))
            .collect();
        out.push_str(&format!("\n\nConstraints:\n{}", lines.join("\n")));
    }
    let indexes = texts(
        client,
        "SELECT pg_get_indexdef(indexrelid) FROM pg_index WHERE indrelid = to_regclass($1::text) ORDER BY indexrelid",
        &[&table],
    )
    .await?;
    if !indexes.is_empty() {
        let lines: Vec<String> = indexes.iter().map(|r| format!("- {}", r[0].as_deref().unwrap_or(""))).collect();
        out.push_str(&format!("\n\nIndexes:\n{}", lines.join("\n")));
    }
    if let Some(rows) = &found[1] {
        out.push_str(&format!("\n\nRows (estimate): {rows}"));
    }
    Ok(Outcome::Schema(out))
}

/// tokio-postgres's TLS through tokio-rustls: the crate the workspace already builds, without a second TLS stack.
/// No channel binding (SCRAM works without it unless the URL says `channel_binding=require`).
#[derive(Clone)]
struct Tls(tokio_rustls::TlsConnector);

impl Tls {
    fn new() -> Self {
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("ring supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self(tokio_rustls::TlsConnector::from(Arc::new(config)))
    }
}

impl MakeTlsConnect<Socket> for Tls {
    type Stream = TlsStream;
    type TlsConnect = Connect;
    type Error = io::Error;

    fn make_tls_connect(&mut self, domain: &str) -> io::Result<Connect> {
        let name = rustls::pki_types::ServerName::try_from(domain.to_string())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        Ok(Connect { connector: self.0.clone(), name })
    }
}

struct Connect {
    connector: tokio_rustls::TlsConnector,
    name: rustls::pki_types::ServerName<'static>,
}

impl TlsConnect<Socket> for Connect {
    type Stream = TlsStream;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<TlsStream>> + Send>>;

    fn connect(self, stream: Socket) -> Self::Future {
        Box::pin(async move { Ok(TlsStream(self.connector.connect(self.name, stream).await?)) })
    }
}

struct TlsStream(tokio_rustls::client::TlsStream<Socket>);

impl tokio_postgres::tls::TlsStream for TlsStream {
    fn channel_binding(&self) -> ChannelBinding {
        ChannelBinding::none()
    }
}

impl AsyncRead for TlsStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
    }
}

impl AsyncWrite for TlsStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_is_described_without_its_password() {
        assert_eq!(describe("postgres://app:hunter22@db.example.com:6432/app?sslmode=require"), "app@db.example.com:6432/app");
        assert_eq!(describe("postgresql://localhost/x"), "localhost:5432/x");
        assert!(!describe("host=h user=u password=hunter22 dbname=d").contains("hunter22"));
    }
}
