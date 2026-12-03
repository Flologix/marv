//! One running language server (#187, #322): its JSON-RPC connection, the documents Marv opened in it, what it last
//! published for each, and whether it is still indexing.
//!
//! - **Requests** carry ids; a reader task matches replies to them. A request that outlives its timeout is cancelled
//!   (`$/cancelRequest`) and fails as [`LspError::Timeout`]: nothing here waits without a bound.
//! - **The server's own requests** are answered at once: `workspace/configuration` from the server's settings
//!   ([`super::ServerSpec::settings`]), progress tokens and registrations with `null`, `workspace/applyEdit` refused
//!   (a server never changes files behind the approval: a rename's edits come back to Marv and go through it), anything
//!   else with "method not found".
//! - **Indexing** is any work-done progress still open (`$/progress` begin without end), or rust-analyzer's
//!   `experimental/serverStatus` saying it isn't quiescent. A cold server answers "indexing, try again", and a
//!   diagnostics result taken while it indexes is never trusted (an empty list then means "not looked yet").
//! - **Documents** are sent whole (`didOpen`, then `didChange` with the full text and a new version); their
//!   diagnostics are matched to the version Marv sent, so a stale publish is never taken for the edit's result.
//! - The reader task holds only the shared state, never the [`Server`]: dropping the server aborts it and drops the
//!   process guard, which kills the sandbox and everything in it.

use std::any::Any;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncReadExt as _, AsyncWrite};
use tokio::sync::{oneshot, watch};

use super::rpc::{read_message, write_message};
use super::{Language, file_uri};

/// How long a server's own stderr is remembered (its last lines): why it stopped.
const STDERR_LINES: usize = 20;
/// How long a publish without a version is given to be followed by a fresher one before it's taken.
const QUIET: Duration = Duration::from_millis(300);

/// Where positions count from: UTF-16 code units (the protocol's default) or bytes (UTF-8, rust-analyzer offers it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspError {
    /// No answer in time.
    Timeout,
    /// The server is gone; why, in plain words.
    Exited(String),
    /// The server answered with an error.
    Rpc { code: i64, message: String },
}

impl std::fmt::Display for LspError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LspError::Timeout => write!(f, "no answer in time"),
            LspError::Exited(why) => write!(f, "{why}"),
            LspError::Rpc { message, .. } => write!(f, "{message}"),
        }
    }
}

/// A problem a server published for a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspDiagnostic {
    /// 1 error, 2 warning, 3 information, 4 hint (absent: the server didn't say; read as an error).
    pub severity: u8,
    /// 0-based, in the server's encoding.
    pub line: u32,
    pub character: u32,
    pub code: Option<String>,
    pub message: String,
}

impl LspDiagnostic {
    pub fn from_value(v: &Value) -> Option<Self> {
        let start = v.pointer("/range/start")?;
        let code = match v.get("code") {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        };
        Some(Self {
            severity: v.get("severity").and_then(Value::as_u64).map_or(1, |s| s.clamp(1, 4) as u8),
            line: start.get("line")?.as_u64()? as u32,
            character: start.get("character")?.as_u64()? as u32,
            code,
            message: v.get("message")?.as_str()?.to_string(),
        })
    }
}

#[derive(Debug, Clone)]
struct Published {
    version: Option<i64>,
    /// Which publish this was, counting every document's.
    seq: u64,
    at: Instant,
    items: Vec<LspDiagnostic>,
}

#[derive(Debug, Clone)]
enum Phase {
    Starting,
    Ready,
    Exited(String),
}

struct State {
    phase: Phase,
    name: String,
    encoding: Encoding,
    capabilities: Value,
    /// Open documents: uri → (version, text as sent).
    docs: HashMap<String, (i64, String)>,
    diagnostics: HashMap<String, Published>,
    seq: u64,
    progress: HashSet<String>,
    quiescent: Option<bool>,
    stderr: VecDeque<String>,
}

struct Shared {
    state: Mutex<State>,
    /// Bumped on every change a waiter may care about (a publish, progress, the phase).
    changed: watch::Sender<u64>,
    pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, LspError>>>>,
    writer: tokio::sync::Mutex<Box<dyn AsyncWrite + Send + Unpin>>,
    settings: Value,
}

impl Shared {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn bump(&self) {
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }
    async fn send(&self, message: Value) -> Result<(), LspError> {
        let mut writer = self.writer.lock().await;
        write_message(&mut **writer, &message).await.map_err(|e| LspError::Exited(format!("couldn't write to it: {e}")))
    }
    fn exited(&self, why: String) {
        {
            let mut s = self.state();
            if !matches!(s.phase, Phase::Exited(_)) {
                s.phase = Phase::Exited(why.clone());
            }
        }
        for (_, reply) in self.pending.lock().unwrap_or_else(|e| e.into_inner()).drain() {
            let _ = reply.send(Err(LspError::Exited(why.clone())));
        }
        self.bump();
    }
}

/// How a server's process came up: its stdout and stdin, its stderr (read for why it stopped), and what keeps it
/// alive (dropped: killed with its sandbox).
pub struct Transport {
    pub reader: Box<dyn AsyncBufRead + Send + Unpin>,
    pub writer: Box<dyn AsyncWrite + Send + Unpin>,
    pub stderr: Option<Box<dyn AsyncBufRead + Send + Unpin>>,
    pub guard: Box<dyn Any + Send>,
}

pub struct Server {
    pub language: Language,
    root: PathBuf,
    shared: Arc<Shared>,
    next_id: AtomicI64,
    started: Instant,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    guard: Mutex<Option<Box<dyn Any + Send>>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        drop(self.guard.lock().unwrap_or_else(|e| e.into_inner()).take());
    }
}

impl Server {
    /// Starts the protocol on a running process: `initialize` is sent at once, and the server is ready when it
    /// answers ([`Server::ready`]).
    pub fn start(
        language: Language,
        default_name: &str,
        root: &Path,
        init_options: Value,
        settings: Value,
        transport: Transport,
    ) -> Arc<Self> {
        let (changed, _) = watch::channel(0);
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                phase: Phase::Starting,
                name: default_name.to_string(),
                encoding: Encoding::Utf16,
                capabilities: Value::Null,
                docs: HashMap::new(),
                diagnostics: HashMap::new(),
                seq: 0,
                progress: HashSet::new(),
                quiescent: None,
                stderr: VecDeque::new(),
            }),
            changed,
            pending: Mutex::new(HashMap::new()),
            writer: tokio::sync::Mutex::new(transport.writer),
            settings,
        });
        let mut tasks = vec![tokio::spawn(read_loop(shared.clone(), transport.reader))];
        if let Some(stderr) = transport.stderr {
            tasks.push(tokio::spawn(read_stderr(shared.clone(), stderr)));
        }
        let server = Arc::new(Self {
            language,
            root: root.to_path_buf(),
            shared,
            next_id: AtomicI64::new(1),
            started: Instant::now(),
            tasks,
            guard: Mutex::new(Some(transport.guard)),
        });
        let init = server.clone();
        let root_uri = file_uri(root);
        let folder = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "project".into());
        tokio::spawn(async move {
            let params = json!({
                // Null, not Marv's pid: the server runs in its own PID namespace, where that pid is nobody (pyright
                // exits when it can't see its parent's).
                "processId": Value::Null,
                "clientInfo": {"name": "marv", "version": env!("CARGO_PKG_VERSION")},
                "rootUri": root_uri,
                "rootPath": init.root.to_string_lossy(),
                "workspaceFolders": [{"uri": root_uri, "name": folder}],
                "initializationOptions": init_options,
                "capabilities": client_capabilities(),
            });
            match init.request_raw("initialize", params, super::INITIALIZE_TIMEOUT).await {
                Ok(result) => {
                    {
                        let mut s = init.shared.state();
                        if let Some(name) = result.pointer("/serverInfo/name").and_then(Value::as_str) {
                            s.name = name.chars().filter(|c| !c.is_control()).take(60).collect();
                        }
                        s.encoding = match result.pointer("/capabilities/positionEncoding").and_then(Value::as_str) {
                            Some("utf-8") => Encoding::Utf8,
                            _ => Encoding::Utf16,
                        };
                        s.capabilities = result.get("capabilities").cloned().unwrap_or(Value::Null);
                    }
                    let _ = init.notify("initialized", json!({})).await;
                    if !init.shared.settings.is_null() {
                        let _ = init
                            .notify("workspace/didChangeConfiguration", json!({"settings": init.shared.settings.clone()}))
                            .await;
                    }
                    let mut s = init.shared.state();
                    if matches!(s.phase, Phase::Starting) {
                        s.phase = Phase::Ready;
                    }
                    drop(s);
                    init.shared.bump();
                }
                Err(LspError::Exited(_)) => {}
                Err(e) => init.shared.exited(format!("it didn't start: {e}")),
            }
        });
        server
    }

    /// The server's name ("rust-analyzer"), as it said in `initialize`, else the command's.
    pub fn name(&self) -> String {
        self.shared.state().name.clone()
    }

    pub fn encoding(&self) -> Encoding {
        self.shared.state().encoding
    }

    pub fn capabilities(&self) -> Value {
        self.shared.state().capabilities.clone()
    }

    /// Seconds since it started.
    pub fn age(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    /// Why it's gone, if it is.
    pub fn exited(&self) -> Option<String> {
        match &self.shared.state().phase {
            Phase::Exited(why) => Some(why.clone()),
            _ => None,
        }
    }

    /// Its last stderr lines, oldest first.
    pub fn stderr(&self) -> Vec<String> {
        self.shared.state().stderr.iter().cloned().collect()
    }

    /// Still starting, or busy loading or indexing the project.
    pub fn indexing(&self) -> bool {
        let s = self.shared.state();
        matches!(s.phase, Phase::Starting) || !s.progress.is_empty() || s.quiescent == Some(false)
    }

    /// Waits until it has answered `initialize` (true), it's gone, or `timeout` passes (false).
    pub async fn ready(&self, timeout: Duration) -> Result<bool, LspError> {
        let ok = self
            .wait_for(timeout, |s| match &s.phase {
                Phase::Starting => None,
                Phase::Ready => Some(Ok(())),
                Phase::Exited(why) => Some(Err(LspError::Exited(why.clone()))),
            })
            .await;
        match ok {
            Some(Ok(())) => Ok(true),
            Some(Err(e)) => Err(e),
            None => Ok(false),
        }
    }

    /// Waits up to `timeout` for `check` to give an answer, re-asking on every change.
    async fn wait_for<T>(&self, timeout: Duration, mut check: impl FnMut(&State) -> Option<T>) -> Option<T> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut changes = self.shared.changed.subscribe();
        loop {
            changes.borrow_and_update();
            if let Some(answer) = check(&self.shared.state()) {
                return Some(answer);
            }
            match tokio::time::timeout_at(deadline, changes.changed()).await {
                Ok(Ok(())) => {}
                _ => return check(&self.shared.state()),
            }
        }
    }

    /// A request, once the server is ready (the wait counts toward `timeout`).
    pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, LspError> {
        let started = Instant::now();
        if !self.ready(timeout).await? {
            return Err(LspError::Timeout);
        }
        self.request_raw(method, params, timeout.saturating_sub(started.elapsed())).await
    }

    async fn request_raw(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, LspError> {
        if let Some(why) = self.exited() {
            return Err(LspError::Exited(why));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id, tx);
        if let Err(e) = self.shared.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await {
            self.shared.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            return Err(e);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err(LspError::Exited("it stopped".into())),
            Err(_) => {
                self.shared.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                let _ = self.notify("$/cancelRequest", json!({"id": id})).await;
                Err(LspError::Timeout)
            }
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), LspError> {
        self.shared.send(json!({"jsonrpc": "2.0", "method": method, "params": params})).await
    }

    /// Makes the server see `text` as `path`'s content: opens it, or sends the whole new text when it differs from
    /// what it has. Returns the document's version and whether anything was sent.
    pub async fn sync(&self, path: &Path, text: &str) -> Result<(i64, bool), LspError> {
        let uri = file_uri(path);
        let (version, open) = {
            let mut s = self.shared.state();
            match s.docs.get_mut(&uri) {
                Some((version, sent)) if sent == text => return Ok((*version, false)),
                Some((version, sent)) => {
                    *version += 1;
                    *sent = text.to_string();
                    (*version, false)
                }
                None => {
                    s.docs.insert(uri.clone(), (1, text.to_string()));
                    (1, true)
                }
            }
        };
        if open {
            self.notify(
                "textDocument/didOpen",
                json!({"textDocument": {"uri": uri, "languageId": super::language_id(path), "version": version, "text": text}}),
            )
            .await?;
        } else {
            self.notify(
                "textDocument/didChange",
                json!({"textDocument": {"uri": uri, "version": version}, "contentChanges": [{"text": text}]}),
            )
            .await?;
        }
        Ok((version, true))
    }

    /// Whether Marv has `path` open in this server.
    pub fn is_open(&self, path: &Path) -> bool {
        self.shared.state().docs.contains_key(&file_uri(path))
    }

    /// The publish counter now: [`Server::diagnostics`] for an unversioned publish takes only one after it.
    pub fn publishes(&self) -> u64 {
        self.shared.state().seq
    }

    /// What the server published for `path`'s `version` (or, from a server that doesn't send versions, its first
    /// publish after `after`, given [`QUIET`] for a fresher one), within `timeout`. None: nothing in time.
    pub async fn diagnostics(&self, path: &Path, version: i64, after: u64, timeout: Duration) -> Option<Vec<LspDiagnostic>> {
        let uri = file_uri(path);
        self.wait_for(timeout, |s| {
            let p = s.diagnostics.get(&uri)?;
            match p.version {
                Some(v) if v == version => Some(p.items.clone()),
                Some(_) => None,
                None if p.seq > after && p.at.elapsed() >= QUIET => Some(p.items.clone()),
                None => None,
            }
        })
        .await
        .or_else(|| {
            // An unversioned publish still inside its quiet time when the wait ended: taken as it is.
            let s = self.shared.state();
            s.diagnostics.get(&uri).filter(|p| p.version.is_none() && p.seq > after).map(|p| p.items.clone())
        })
    }

    /// `shutdown`, then `exit`, each bounded; the process is killed when the server is dropped.
    pub async fn shutdown(&self) {
        if self.exited().is_none() {
            let _ = self.request_raw("shutdown", Value::Null, Duration::from_millis(1500)).await;
            let _ = self.notify("exit", Value::Null).await;
        }
    }
}

/// What Marv can do with the answers, for `initialize`.
fn client_capabilities() -> Value {
    json!({
        "general": {"positionEncodings": ["utf-8", "utf-16"]},
        "window": {"workDoneProgress": true},
        "workspace": {
            "configuration": true,
            "workspaceFolders": true,
            "symbol": {"dynamicRegistration": false},
            "workspaceEdit": {"documentChanges": true, "resourceOperations": []},
            "didChangeWatchedFiles": {"dynamicRegistration": false},
        },
        "textDocument": {
            "synchronization": {"dynamicRegistration": false, "didSave": false},
            "publishDiagnostics": {"versionSupport": true, "relatedInformation": false},
            "definition": {"linkSupport": true},
            "references": {},
            "hover": {"contentFormat": ["plaintext", "markdown"]},
            "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
            "rename": {"prepareSupport": false},
            "callHierarchy": {},
        },
        "experimental": {"serverStatusNotification": true},
    })
}

async fn read_loop(shared: Arc<Shared>, mut reader: Box<dyn AsyncBufRead + Send + Unpin>) {
    loop {
        match read_message(&mut reader).await {
            Ok(Some(message)) => handle(&shared, message).await,
            Ok(None) => {
                // Its stderr may still be arriving: a moment for it, so the reason names what it said.
                tokio::time::sleep(Duration::from_millis(100)).await;
                let why = shared.state().stderr.back().cloned();
                shared.exited(match why {
                    Some(line) => format!("it stopped: {line}"),
                    None => "it stopped".into(),
                });
                return;
            }
            Err(e) => {
                shared.exited(format!("it sent something Marv couldn't read ({e})"));
                return;
            }
        }
    }
}

async fn read_stderr(shared: Arc<Shared>, mut stderr: Box<dyn AsyncBufRead + Send + Unpin>) {
    use tokio::io::AsyncBufReadExt;
    let mut line = Vec::new();
    loop {
        line.clear();
        match (&mut stderr).take(4096).read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                let text: String = String::from_utf8_lossy(&line).trim().chars().filter(|c| !c.is_control()).take(300).collect();
                if text.is_empty() {
                    continue;
                }
                let mut s = shared.state();
                s.stderr.push_back(text);
                while s.stderr.len() > STDERR_LINES {
                    s.stderr.pop_front();
                }
            }
        }
    }
}

async fn handle(shared: &Arc<Shared>, message: Value) {
    let method = message.get("method").and_then(Value::as_str);
    let id = message.get("id").filter(|id| !id.is_null()).cloned();
    match (method, id) {
        // A reply to one of Marv's requests.
        (None, Some(id)) => {
            let Some(id) = id.as_i64() else { return };
            let Some(reply) = shared.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) else { return };
            let result = match message.get("error") {
                Some(error) => Err(LspError::Rpc {
                    code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                    message: error.get("message").and_then(Value::as_str).unwrap_or("error").to_string(),
                }),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = reply.send(result);
        }
        // The server's own request: answered at once.
        (Some(method), Some(id)) => {
            let reply = match method {
                "workspace/configuration" => {
                    let items = message.pointer("/params/items").and_then(Value::as_array).cloned().unwrap_or_default();
                    let answers: Vec<Value> = items
                        .iter()
                        .map(|item| match item.get("section").and_then(Value::as_str) {
                            Some(section) => section_of(&shared.settings, section),
                            None => shared.settings.clone(),
                        })
                        .collect();
                    json!({"jsonrpc": "2.0", "id": id, "result": answers})
                }
                "window/workDoneProgress/create"
                | "client/registerCapability"
                | "client/unregisterCapability"
                | "window/showMessageRequest"
                | "window/showDocument"
                | "workspace/semanticTokens/refresh"
                | "workspace/inlayHint/refresh"
                | "workspace/codeLens/refresh"
                | "workspace/diagnostic/refresh" => json!({"jsonrpc": "2.0", "id": id, "result": Value::Null}),
                // Never behind the approval: a server's edit would change files no one approved.
                "workspace/applyEdit" => {
                    json!({"jsonrpc": "2.0", "id": id, "result": {"applied": false, "failureReason": "Marv applies edits itself."}})
                }
                "workspace/workspaceFolders" => {
                    json!({"jsonrpc": "2.0", "id": id, "result": Value::Null})
                }
                _ => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not found"}}),
            };
            // Not from the reader itself: a write that waits on a full pipe (Marv's own big `didOpen` going out
            // while the server waits for Marv to read) would stop the reading that frees it.
            let shared = shared.clone();
            tokio::spawn(async move {
                let _ = shared.send(reply).await;
            });
        }
        (Some(method), None) => notification(shared, method, message.get("params").unwrap_or(&Value::Null)),
        (None, None) => {}
    }
}

fn notification(shared: &Shared, method: &str, params: &Value) {
    match method {
        "textDocument/publishDiagnostics" => {
            let Some(uri) = params.get("uri").and_then(Value::as_str) else { return };
            let items = params
                .get("diagnostics")
                .and_then(Value::as_array)
                .map(|d| d.iter().filter_map(LspDiagnostic::from_value).collect())
                .unwrap_or_default();
            let mut s = shared.state();
            s.seq += 1;
            let seq = s.seq;
            let version = params.get("version").and_then(Value::as_i64);
            s.diagnostics.insert(super::normalize_uri(uri), Published { version, seq, at: Instant::now(), items });
        }
        "$/progress" => {
            let token = match params.get("token") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => return,
            };
            let mut s = shared.state();
            match params.pointer("/value/kind").and_then(Value::as_str) {
                Some("begin") => {
                    s.progress.insert(token);
                }
                Some("end") => {
                    s.progress.remove(&token);
                }
                _ => return,
            }
        }
        "experimental/serverStatus" => {
            shared.state().quiescent = params.get("quiescent").and_then(Value::as_bool);
        }
        _ => return,
    }
    shared.bump();
}

/// `section` ("python.analysis") of the settings, or null.
fn section_of(settings: &Value, section: &str) -> Value {
    section.split('.').try_fold(settings, |v, key| v.get(key)).cloned().unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_section_is_found_by_its_dotted_path() {
        let settings = json!({"python": {"analysis": {"diagnosticMode": "openFilesOnly"}}, "rust-analyzer": {"a": 1}});
        assert_eq!(section_of(&settings, "python.analysis")["diagnosticMode"], "openFilesOnly");
        assert_eq!(section_of(&settings, "rust-analyzer")["a"], 1);
        assert_eq!(section_of(&settings, "gopls"), Value::Null);
    }

    #[test]
    fn a_diagnostic_without_severity_counts_as_an_error() {
        let d = LspDiagnostic::from_value(&json!({"range": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 5}}, "message": "m", "code": 308})).unwrap();
        assert_eq!((d.severity, d.line, d.character, d.code.as_deref()), (1, 3, 4, Some("308")));
    }
}
