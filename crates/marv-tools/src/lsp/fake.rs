//! A stand-in language server for tests (#187, #322): speaks the protocol over an in-memory pipe, and knows just
//! enough about the project's files to answer like a real one.
//!
//! - Words: an identifier at a position; its references are every whole-word occurrence in the project's `.rs`
//!   files (read from disk, or from what was opened); its definition is the one after `struct `, `fn ` or `enum `.
//! - Diagnostics: a line holding `ERROR:<message>` is an error with that message, `WARN:<message>` a warning; each
//!   open or change publishes them with the document's version.
//! - `Behavior` turns on the odd servers: one that is slow to start, one still indexing, one without versions.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};

use super::rpc::{read_message, write_message};
use super::{Spawn, Transport, file_uri, uri_path};

#[derive(Debug, Clone, Default)]
pub struct Behavior {
    /// Before answering `initialize`.
    pub start_delay: Duration,
    /// Opens a work-done progress at `initialized` and never ends it.
    pub indexing: bool,
    /// Publishes without a version.
    pub unversioned: bool,
    /// Never publishes diagnostics.
    pub silent: bool,
    /// Offers pull diagnostics (`diagnosticProvider`).
    pub pull: bool,
    /// The name it gives in `initialize`.
    pub name: Option<String>,
    /// Exits at once, saying this on stderr.
    pub exit_with: Option<String>,
    /// A rename answer to return instead of the computed one.
    pub rename: Option<Value>,
    /// A definition answer to return instead of the computed one.
    pub definition: Option<Value>,
}

/// What the fake received, in order: (method, params).
pub type Log = Arc<Mutex<Vec<(String, Value)>>>;

/// A [`Spawn`] that starts a fake server per call, and its log. Counts spawns.
pub fn spawn(root: &Path, behavior: Behavior) -> (Spawn, Log, Arc<Mutex<usize>>) {
    let log: Log = Arc::default();
    let count = Arc::new(Mutex::new(0));
    let (root, kept, counted) = (root.to_path_buf(), log.clone(), count.clone());
    let spawn: Spawn = Arc::new(move |_request| {
        *counted.lock().unwrap() += 1;
        let (client, server) = tokio::io::duplex(1 << 20);
        let (client_read, client_write) = tokio::io::split(client);
        let (stderr_client, stderr_server) = tokio::io::duplex(4096);
        let (behavior, root, log) = (behavior.clone(), root.clone(), kept.clone());
        let task = tokio::spawn(serve(server, stderr_server, root, behavior, log));
        Ok(Transport {
            reader: Box::new(BufReader::new(client_read)),
            writer: Box::new(client_write),
            stderr: Some(Box::new(BufReader::new(stderr_client))),
            guard: Box::new(AbortOnDrop(task)),
        })
    });
    (spawn, log, count)
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The identifier at (line, character) of `text`.
fn word_at(text: &str, line: u64, character: u64) -> Option<String> {
    let l = text.split('\n').nth(line as usize)?;
    let at = (character as usize).min(l.len());
    let start = l[..at].rfind(|c: char| !is_word(c)).map_or(0, |i| i + 1);
    let end = l[at..].find(|c: char| !is_word(c)).map_or(l.len(), |i| at + i);
    (start < end).then(|| l[start..end].to_string())
}

/// Every whole-word occurrence of `word` in `text`: (line, character).
fn occurrences(text: &str, word: &str) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    for (n, l) in text.split('\n').enumerate() {
        for (at, _) in l.match_indices(word) {
            let before = l[..at].chars().next_back();
            let after = l[at + word.len()..].chars().next();
            if !before.is_some_and(is_word) && !after.is_some_and(is_word) {
                found.push((n, at));
            }
        }
    }
    found
}

fn source_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && !path.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn diagnostics_of(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for (n, l) in text.split('\n').enumerate() {
        for (marker, severity) in [("ERROR:", 1), ("WARN:", 2)] {
            if let Some(at) = l.find(marker) {
                let message = l[at + marker.len()..].trim();
                out.push(json!({"range": {"start": {"line": n, "character": at}, "end": {"line": n, "character": l.len()}}, "severity": severity, "code": "E1", "message": message}));
            }
        }
    }
    out
}

struct Docs(HashMap<String, (i64, String)>);

impl Docs {
    fn text(&self, uri: &str) -> Option<String> {
        self.0.get(uri).map(|(_, t)| t.clone()).or_else(|| uri_path(uri).and_then(|p| std::fs::read_to_string(p).ok()))
    }
}

async fn serve(
    stream: tokio::io::DuplexStream,
    mut stderr: tokio::io::DuplexStream,
    root: PathBuf,
    behavior: Behavior,
    log: Log,
) {
    if let Some(say) = &behavior.exit_with {
        let _ = stderr.write_all(format!("{say}\n").as_bytes()).await;
        return;
    }
    let (read, mut write) = tokio::io::split(stream);
    let mut read = BufReader::new(read);
    let mut docs = Docs(HashMap::new());
    while let Ok(Some(message)) = read_message(&mut read).await {
        let method = message.get("method").and_then(Value::as_str).unwrap_or("").to_string();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        log.lock().unwrap().push((method.clone(), params.clone()));
        let id = message.get("id").cloned();
        let mut out: Vec<Value> = Vec::new();
        let result = match method.as_str() {
            "initialize" => {
                tokio::time::sleep(behavior.start_delay).await;
                let mut caps = json!({"textDocumentSync": 1, "definitionProvider": true, "referencesProvider": true, "renameProvider": true, "hoverProvider": true});
                if behavior.pull {
                    caps["diagnosticProvider"] = json!({"interFileDependencies": false, "workspaceDiagnostics": false});
                }
                Some(
                    json!({"capabilities": caps, "serverInfo": {"name": behavior.name.clone().unwrap_or_else(|| "fake-ls".into())}}),
                )
            }
            "initialized" => {
                if behavior.indexing {
                    out.push(json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "index", "value": {"kind": "begin", "title": "Indexing"}}}));
                }
                None
            }
            "textDocument/didOpen" | "textDocument/didChange" => {
                let uri = params.pointer("/textDocument/uri").and_then(Value::as_str).unwrap_or("").to_string();
                let version = params.pointer("/textDocument/version").and_then(Value::as_i64).unwrap_or(0);
                let text = params
                    .pointer("/textDocument/text")
                    .or_else(|| params.pointer("/contentChanges/0/text"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let diagnostics = diagnostics_of(&text);
                docs.0.insert(uri.clone(), (version, text));
                if !behavior.silent && !behavior.pull {
                    let mut p = json!({"uri": uri, "diagnostics": diagnostics});
                    if !behavior.unversioned {
                        p["version"] = json!(version);
                    }
                    out.push(json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": p}));
                }
                None
            }
            "textDocument/diagnostic" => {
                let uri = params.pointer("/textDocument/uri").and_then(Value::as_str).unwrap_or("");
                Some(json!({"kind": "full", "items": diagnostics_of(&docs.text(uri).unwrap_or_default())}))
            }
            "textDocument/definition" | "textDocument/references" | "textDocument/rename" | "textDocument/hover" => {
                let uri = params.pointer("/textDocument/uri").and_then(Value::as_str).unwrap_or("");
                let line = params.pointer("/position/line").and_then(Value::as_u64).unwrap_or(0);
                let character = params.pointer("/position/character").and_then(Value::as_u64).unwrap_or(0);
                let word = docs.text(uri).and_then(|t| word_at(&t, line, character));
                match word {
                    None => Some(Value::Null),
                    Some(word) => {
                        let mut refs = Vec::new();
                        for file in source_files(&root) {
                            let u = file_uri(&file);
                            let text = docs.text(&u).unwrap_or_default();
                            for (l, c) in occurrences(&text, &word) {
                                let defines = ["struct ", "fn ", "enum "]
                                    .iter()
                                    .any(|k| text.split('\n').nth(l).is_some_and(|line| line[..c].ends_with(k)));
                                refs.push((u.clone(), l, c, defines));
                            }
                        }
                        let range = |l: usize, c: usize| json!({"start": {"line": l, "character": c}, "end": {"line": l, "character": c + word.len()}});
                        match method.as_str() {
                            "textDocument/definition" => Some(behavior.definition.clone().unwrap_or_else(|| {
                                refs.iter()
                                    .find(|r| r.3)
                                    .map_or(Value::Null, |(u, l, c, _)| json!({"uri": u, "range": range(*l, *c)}))
                            })),
                            "textDocument/references" => Some(Value::Array(
                                refs.iter().map(|(u, l, c, _)| json!({"uri": u, "range": range(*l, *c)})).collect(),
                            )),
                            "textDocument/hover" => Some(
                                json!({"contents": {"kind": "markdown", "value": format!("```rust\nstruct {word}\n```\nA thing.")}}),
                            ),
                            _ => Some(behavior.rename.clone().unwrap_or_else(|| {
                                let new_name = params.get("newName").and_then(Value::as_str).unwrap_or("");
                                let mut changes = serde_json::Map::new();
                                for (u, l, c, _) in &refs {
                                    changes
                                        .entry(u.clone())
                                        .or_insert_with(|| json!([]))
                                        .as_array_mut()
                                        .unwrap()
                                        .push(json!({"range": range(*l, *c), "newText": new_name}));
                                }
                                json!({"changes": changes})
                            })),
                        }
                    }
                }
            }
            "workspace/symbol" => {
                let query = params.get("query").and_then(Value::as_str).unwrap_or("").to_string();
                let mut found = Vec::new();
                for file in source_files(&root) {
                    let text = std::fs::read_to_string(&file).unwrap_or_default();
                    for (n, l) in text.split('\n').enumerate() {
                        if let Some(rest) = l.find("struct ").map(|i| &l[i + "struct ".len()..])
                            && rest.contains(query.as_str())
                        {
                            let name: String = rest.chars().take_while(|c| is_word(*c)).collect();
                            found.push(json!({"name": name, "kind": 23, "location": {"uri": file_uri(&file), "range": {"start": {"line": n, "character": 0}, "end": {"line": n, "character": 1}}}}));
                        }
                    }
                }
                Some(Value::Array(found))
            }
            "shutdown" => Some(Value::Null),
            "exit" => return,
            _ => id.as_ref().map(|_| Value::Null),
        };
        if let (Some(id), Some(result)) = (id, result) {
            out.insert(0, json!({"jsonrpc": "2.0", "id": id, "result": result}));
        }
        for m in out {
            if write_message(&mut write, &m).await.is_err() {
                return;
            }
        }
    }
}
