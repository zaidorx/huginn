//! A minimal synchronous LSP client — CP4's code-intelligence spine.
//!
//! We speak JSON-RPC 2.0 over a language server's stdio with Content-Length
//! framing. A background reader thread demultiplexes three kinds of inbound
//! message: responses (matched to a pending request by `id`), server-pushed
//! notifications (chiefly `textDocument/publishDiagnostics` and `$/progress`),
//! and server-initiated *requests* (e.g. `workspace/configuration`,
//! `client/registerCapability`) which we must answer or rust-analyzer stalls.
//!
//! The public surface is deliberately blocking: the `Tool` trait is sync, so a
//! tool calls `request(...)` and waits on a condvar until the reader thread
//! fulfils it. One language server is spawned per language, lazily, and reused
//! across calls (rust-analyzer's cold start + first `cargo check` is the only
//! slow call; everything after is warm).

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// State shared between the reader thread and callers, guarded by the mutex of
/// the `(Mutex, Condvar)` pair so waiters can block until it changes.
#[derive(Default)]
struct Shared {
    /// Fulfilled responses, keyed by request id: Ok(result) or Err(message).
    responses: HashMap<i64, std::result::Result<Value, String>>,
    /// Latest diagnostics per document URI.
    diagnostics: HashMap<String, Vec<Value>>,
    /// URIs for which at least one `publishDiagnostics` has arrived.
    diag_seen: HashSet<String>,
    /// Active `$/progress` tokens (workspace load / indexing in flight).
    active_progress: usize,
    /// Whether we've observed at least one progress cycle begin.
    saw_progress: bool,
    /// The server's stdout hit EOF (it exited/crashed).
    closed: bool,
}

/// A single running language server.
pub struct LspClient {
    name: String,
    language_id: String,
    stdin: Arc<Mutex<ChildStdin>>,
    state: Arc<(Mutex<Shared>, Condvar)>,
    next_id: Mutex<i64>,
    _child: Child,
    timeout: Duration,
}

impl LspClient {
    /// Spawn `cmd` rooted at `root`, run the `initialize` handshake, and return a
    /// ready client. Blocks until the server answers `initialize`.
    fn spawn(name: &str, cmd: &[&str], language_id: &str, root: &Path, timeout: Duration) -> Result<Self> {
        let mut child = Command::new(cmd[0])
            .args(&cmd[1..])
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("spawning language server '{}'", cmd[0]))?;

        let stdin = Arc::new(Mutex::new(child.stdin.take().context("server has no stdin")?));
        let stdout = child.stdout.take().context("server has no stdout")?;
        let state = Arc::new((Mutex::new(Shared::default()), Condvar::new()));

        // Reader thread: frame-decode stdout forever, demuxing into `state`.
        {
            let state = Arc::clone(&state);
            let stdin = Arc::clone(&stdin);
            let server = name.to_string();
            thread::Builder::new()
                .name(format!("lsp-reader-{server}"))
                .spawn(move || reader_loop(stdout, state, stdin))
                .context("spawning LSP reader thread")?;
        }

        let client = Self {
            name: name.to_string(),
            language_id: language_id.to_string(),
            stdin,
            state,
            next_id: Mutex::new(1),
            _child: child,
            timeout,
        };
        client.initialize(root)?;
        Ok(client)
    }

    fn initialize(&self, root: &Path) -> Result<()> {
        let params = json!({
            "processId": std::process::id() as i64,
            "rootUri": path_to_uri(root),
            "capabilities": {
                "textDocument": {
                    "synchronization": {"didSave": true, "dynamicRegistration": false},
                    "publishDiagnostics": {"relatedInformation": true},
                    "hover": {"contentFormat": ["markdown", "plaintext"]},
                    "definition": {"linkSupport": true},
                    "references": {},
                    "rename": {"prepareSupport": false}
                },
                "window": {"workDoneProgress": true}
            },
            "initializationOptions": {},
            "clientInfo": {"name": "huginn"}
        });
        self.request("initialize", params)
            .context("LSP initialize handshake failed")?;
        self.notify("initialized", json!({}));
        Ok(())
    }

    fn send(&self, msg: &Value) -> Result<()> {
        let mut stdin = self.stdin.lock().unwrap();
        write_message(&mut stdin, msg)
    }

    /// Fire-and-forget notification.
    pub fn notify(&self, method: &str, params: Value) {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let _ = self.send(&msg);
    }

    /// Send a request and block until the matching response arrives (or timeout).
    pub fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = {
            let mut n = self.next_id.lock().unwrap();
            let id = *n;
            *n += 1;
            id
        };
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(&msg)
            .with_context(|| format!("sending LSP request '{method}'"))?;

        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        let deadline = Instant::now() + self.timeout;
        loop {
            if let Some(resp) = guard.responses.remove(&id) {
                return resp.map_err(|e| anyhow::anyhow!("LSP '{method}' error: {e}"));
            }
            if guard.closed {
                bail!("language server '{}' exited before answering '{method}'", self.name);
            }
            let now = Instant::now();
            if now >= deadline {
                bail!("LSP '{method}' timed out after {:?}", self.timeout);
            }
            let (g, _) = cvar.wait_timeout(guard, deadline - now).unwrap();
            guard = g;
        }
    }

    /// Drop any stored diagnostics for `uri` so the next waiter only observes a
    /// fresh publish (call before any sync that should re-trigger checking).
    fn clear_diagnostics(&self, uri: &str) {
        let (lock, _) = &*self.state;
        let mut g = lock.lock().unwrap();
        g.diagnostics.remove(uri);
        g.diag_seen.remove(uri);
    }

    /// Open a document with the server. Always sends didOpen.
    pub fn did_open(&self, uri: &str, text: &str) {
        self.clear_diagnostics(uri);
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {
                "uri": uri, "languageId": self.language_id, "version": 1, "text": text
            }}),
        );
    }

    /// Replace the server's in-memory copy of an already-open document with the
    /// current text (full-content change), then flag a save so flycheck re-runs.
    pub fn did_change(&self, uri: &str, version: i64, text: &str) {
        self.clear_diagnostics(uri);
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": uri, "version": version},
                "contentChanges": [{"text": text}]
            }),
        );
        self.notify("textDocument/didSave", json!({"textDocument": {"uri": uri}}));
    }

    /// Block until the workspace has finished its initial load/index, so that
    /// cross-file results (definitions, references) are trustworthy. Best-effort:
    /// returns once progress has gone idle, or after `wait` with no progress.
    pub fn wait_for_load(&self, wait: Duration) {
        // A warm server may never emit progress at all; if none has begun within
        // this grace window, assume it's already loaded and stop waiting.
        const WARM_GRACE: Duration = Duration::from_secs(2);
        // rust-analyzer reports load in several phases (scan → build → index →
        // cache-prime) and `active` briefly hits 0 *between* them. Require idle to
        // persist this long before declaring the workspace ready, so cross-file
        // queries (rename/references) don't race a phase that hasn't started.
        const IDLE_DEBOUNCE: Duration = Duration::from_millis(800);
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        let start = Instant::now();
        loop {
            if guard.closed {
                return;
            }
            // Progress has begun and currently shows idle — confirm it stays idle.
            if guard.saw_progress && guard.active_progress == 0 {
                let (g, timed_out) = cvar.wait_timeout(guard, IDLE_DEBOUNCE).unwrap();
                guard = g;
                if timed_out.timed_out() && guard.active_progress == 0 {
                    return; // stayed idle through the debounce → loaded
                }
                continue; // a new phase began (or spurious wake) → keep waiting
            }
            let elapsed = start.elapsed();
            if elapsed >= wait || (!guard.saw_progress && elapsed >= WARM_GRACE) {
                return;
            }
            let (g, _) = cvar.wait_timeout(guard, Duration::from_millis(250)).unwrap();
            guard = g;
        }
    }

    /// Block until diagnostics for `uri` have been published (or timeout), then
    /// return them. An empty vec means "published, no issues".
    pub fn wait_for_diagnostics(&self, uri: &str, wait: Duration) -> Vec<Value> {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        let deadline = Instant::now() + wait;
        loop {
            if guard.diag_seen.contains(uri) {
                return guard.diagnostics.get(uri).cloned().unwrap_or_default();
            }
            if guard.closed {
                return Vec::new();
            }
            let now = Instant::now();
            if now >= deadline {
                return guard.diagnostics.get(uri).cloned().unwrap_or_default();
            }
            let (g, _) = cvar.wait_timeout(guard, deadline - now).unwrap();
            guard = g;
        }
    }
}

/// The reader thread: decode framed messages until stdout closes, routing each
/// to `state` and answering server-initiated requests over `stdin`.
fn reader_loop(stdout: std::process::ChildStdout, state: Arc<(Mutex<Shared>, Condvar)>, stdin: Arc<Mutex<ChildStdin>>) {
    let mut reader = BufReader::new(stdout);
    loop {
        match read_message(&mut reader) {
            Ok(Some(msg)) => handle_message(msg, &state, &stdin),
            Ok(None) => break, // clean EOF
            Err(_) => break,   // framing error → treat as closed
        }
    }
    let (lock, cvar) = &*state;
    lock.lock().unwrap().closed = true;
    cvar.notify_all();
}

fn handle_message(msg: Value, state: &Arc<(Mutex<Shared>, Condvar)>, stdin: &Arc<Mutex<ChildStdin>>) {
    let (lock, cvar) = &**state;

    // Response to one of our requests: has `id` and result/error, no `method`.
    if msg.get("method").is_none() {
        if let Some(id) = msg.get("id").and_then(Value::as_i64) {
            let entry = if let Some(err) = msg.get("error") {
                Err(err.get("message").and_then(Value::as_str).unwrap_or("unknown").to_string())
            } else {
                Ok(msg.get("result").cloned().unwrap_or(Value::Null))
            };
            lock.lock().unwrap().responses.insert(id, entry);
            cvar.notify_all();
        }
        return;
    }

    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let has_id = msg.get("id").is_some();

    if has_id {
        // Server-initiated request — must be answered, even if trivially.
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let result = match method {
            // One config object per requested item; null = "use your defaults".
            "workspace/configuration" => {
                let n = msg
                    .pointer("/params/items")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0);
                Value::Array(vec![Value::Null; n])
            }
            // Accept dynamic (un)registration and progress-token creation.
            _ => Value::Null,
        };
        let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
        if let Ok(mut s) = stdin.lock() {
            let _ = write_message(&mut s, &reply);
        }
        return;
    }

    // Server notification.
    match method {
        "textDocument/publishDiagnostics" => {
            if let Some(uri) = msg.pointer("/params/uri").and_then(Value::as_str) {
                let diags = msg
                    .pointer("/params/diagnostics")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut g = lock.lock().unwrap();
                g.diagnostics.insert(uri.to_string(), diags);
                g.diag_seen.insert(uri.to_string());
                cvar.notify_all();
            }
        }
        "$/progress" => {
            if let Some(kind) = msg.pointer("/params/value/kind").and_then(Value::as_str) {
                let mut g = lock.lock().unwrap();
                match kind {
                    "begin" => {
                        g.active_progress += 1;
                        g.saw_progress = true;
                    }
                    "end" => g.active_progress = g.active_progress.saturating_sub(1),
                    _ => {}
                }
                cvar.notify_all();
            }
        }
        _ => {} // window/logMessage, telemetry, etc. — ignore
    }
}

/// Write a single `Content-Length`-framed JSON-RPC message.
fn write_message(stdin: &mut ChildStdin, msg: &Value) -> Result<()> {
    let body = serde_json::to_vec(msg)?;
    write!(stdin, "Content-Length: {}\r\n\r\n", body.len())?;
    stdin.write_all(&body)?;
    stdin.flush()?;
    Ok(())
}

/// Read one framed message. `Ok(None)` on clean EOF before any header.
fn read_message<R: BufRead>(reader: &mut R) -> Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None); // EOF
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break; // end of headers
        }
        if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
            content_length = Some(rest.trim().parse().context("bad Content-Length")?);
        }
    }
    let len = content_length.context("message had no Content-Length header")?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let value = serde_json::from_slice(&buf).context("parsing LSP message body")?;
    Ok(Some(value))
}

/// Convert an absolute filesystem path to a `file://` URI (minimal escaping).
fn path_to_uri(path: &Path) -> String {
    let s = path.to_string_lossy();
    let escaped = s.replace(' ', "%20");
    if escaped.starts_with('/') {
        format!("file://{escaped}")
    } else {
        format!("file:///{escaped}")
    }
}

/// Convert a `file://` URI back to a path string (best-effort).
pub fn uri_to_path(uri: &str) -> String {
    uri.strip_prefix("file://")
        .map(|p| p.replace("%20", " "))
        .unwrap_or_else(|| uri.to_string())
}

// ---- manager --------------------------------------------------------------

/// Resolve a file extension to (server name, command, LSP languageId).
fn server_for_ext(ext: &str) -> Option<(&'static str, Vec<&'static str>, &'static str)> {
    Some(match ext {
        "rs" => ("rust-analyzer", vec!["rust-analyzer"], "rust"),
        "py" => ("pyright", vec!["pyright-langserver", "--stdio"], "python"),
        "ts" => ("typescript", vec!["typescript-language-server", "--stdio"], "typescript"),
        "tsx" => ("typescript", vec!["typescript-language-server", "--stdio"], "typescriptreact"),
        "js" | "mjs" | "cjs" => ("typescript", vec!["typescript-language-server", "--stdio"], "javascript"),
        "jsx" => ("typescript", vec!["typescript-language-server", "--stdio"], "javascriptreact"),
        "go" => ("gopls", vec!["gopls"], "go"),
        _ => return None,
    })
}

/// Owns the running language servers and the set of opened documents. Shared by
/// all tools via `ToolContext` (interior-mutable, lazily spawning servers).
pub struct Lsp {
    root: PathBuf,
    enabled: bool,
    timeout: Duration,
    load_wait: Duration,
    /// Server-name → client (lazily spawned, reused).
    servers: Mutex<HashMap<String, Arc<LspClient>>>,
    /// URIs already opened → their current document version (bumped per change).
    opened: Mutex<HashMap<String, i64>>,
}

impl Lsp {
    pub fn new(root: PathBuf, enabled: bool, timeout_secs: u64) -> Self {
        Self {
            root,
            enabled,
            timeout: Duration::from_secs(timeout_secs),
            load_wait: Duration::from_secs(timeout_secs),
            servers: Mutex::new(HashMap::new()),
            opened: Mutex::new(HashMap::new()),
        }
    }

    fn ext_of(rel: &str) -> Option<&str> {
        Path::new(rel).extension().and_then(|e| e.to_str())
    }

    /// Get (or lazily spawn) the server for `rel`'s language. Returns a clear
    /// error if LSP is disabled, the language is unsupported, or the server
    /// binary isn't installed.
    pub fn client_for(&self, rel: &str) -> Result<Arc<LspClient>> {
        if !self.enabled {
            bail!("LSP is disabled (set agent.lsp_enabled = true to use code-intelligence tools)");
        }
        let ext = Self::ext_of(rel)
            .with_context(|| format!("'{rel}' has no extension; cannot pick a language server"))?;
        let (name, cmd, language_id) = server_for_ext(ext)
            .with_context(|| format!("no language server configured for .{ext} files"))?;

        let mut servers = self.servers.lock().unwrap();
        if let Some(c) = servers.get(name) {
            return Ok(Arc::clone(c));
        }
        // Probe that the binary exists before paying spawn cost.
        if which(cmd[0]).is_none() {
            bail!(
                "language server '{}' is not installed (needed for .{ext} files); \
                 install it to enable code-intelligence for this language",
                cmd[0]
            );
        }
        let client = Arc::new(LspClient::spawn(name, &cmd, language_id, &self.root, self.timeout)?);
        servers.insert(name.to_string(), Arc::clone(&client));
        Ok(client)
    }

    /// Resolve `rel` to an absolute path under root and sync its current disk
    /// content to the server: didOpen the first time (then wait for workspace
    /// load so cross-file queries are reliable), or didChange+didSave on later
    /// calls so diagnostics reflect Huginn's own edits. Returns (client, uri).
    pub fn open(&self, rel: &str) -> Result<(Arc<LspClient>, String)> {
        let client = self.client_for(rel)?;
        let abs = self.root.join(rel);
        let uri = path_to_uri(&abs);
        let text = std::fs::read_to_string(&abs)
            .with_context(|| format!("reading {} for the language server", abs.display()))?;

        // None → this is the first open; Some(v) → bump to version v for didChange.
        let version = {
            let mut opened = self.opened.lock().unwrap();
            match opened.get(&uri).copied() {
                Some(v) => {
                    opened.insert(uri.clone(), v + 1);
                    Some(v + 1)
                }
                None => {
                    opened.insert(uri.clone(), 1);
                    None
                }
            }
        };
        match version {
            None => {
                client.did_open(&uri, &text);
                client.wait_for_load(self.load_wait);
            }
            Some(v) => client.did_change(&uri, v, &text),
        }
        Ok((client, uri))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// How long to wait for a `publishDiagnostics` (cold rust-analyzer is slow).
    pub fn diag_timeout(&self) -> Duration {
        self.timeout
    }
}

/// Locate an executable on PATH (no external `which` dependency).
fn which(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            Some(candidate)
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_roundtrip_through_a_pipe() {
        // write_message → read_message should reproduce the value.
        let msg = json!({"jsonrpc": "2.0", "id": 7, "method": "x", "params": {"a": 1}});
        let body = serde_json::to_vec(&msg).unwrap();
        let framed = format!("Content-Length: {}\r\n\r\n", body.len());
        let mut bytes = framed.into_bytes();
        bytes.extend_from_slice(&body);
        let mut cursor = std::io::Cursor::new(bytes);
        let got = read_message(&mut cursor).unwrap().unwrap();
        assert_eq!(got, msg);
        // A second read hits clean EOF.
        assert!(read_message(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn uri_path_roundtrip() {
        let p = Path::new("/home/oz/repo/src/main.rs");
        let uri = path_to_uri(p);
        assert_eq!(uri, "file:///home/oz/repo/src/main.rs");
        assert_eq!(uri_to_path(&uri), "/home/oz/repo/src/main.rs");
    }

    #[test]
    fn server_resolution_by_extension() {
        assert_eq!(server_for_ext("rs").unwrap().0, "rust-analyzer");
        assert_eq!(server_for_ext("tsx").unwrap().2, "typescriptreact");
        assert!(server_for_ext("zzz").is_none());
    }

    /// Live end-to-end against a real rust-analyzer, driven on Huginn's own
    /// workspace. Ignored by default (slow cold start, needs the binary):
    ///   cargo test -- --ignored lsp::tests::live
    #[test]
    #[ignore]
    fn live_rust_analyzer_against_self() {
        // Workspace root = apps/huginn (two up from this crate's manifest dir).
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        assert!(root.join("Cargo.toml").exists(), "workspace root not found at {root:?}");

        let lsp = Lsp::new(root, true, 120);
        let rel = "crates/huginn/src/config.rs";

        // open() must spawn + handshake + load without stalling.
        let (client, uri) = lsp.open(rel).expect("open config.rs");

        // A clean file → diagnostics published (empty list = no issues).
        let diags = client.wait_for_diagnostics(&uri, Duration::from_secs(120));
        eprintln!("diagnostics for {rel}: {} item(s)", diags.len());

        // Hover over the `Config` struct name (line found dynamically).
        let text = std::fs::read_to_string("crates/huginn/src/config.rs")
            .or_else(|_| std::fs::read_to_string(uri_to_path(&uri)))
            .unwrap();
        let (line0, _) = text
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains("pub struct Config"))
            .map(|(i, l)| (i as u32, l.find("Config").unwrap() as u32))
            .expect("find Config decl");
        let col = text.lines().nth(line0 as usize).unwrap().find("Config").unwrap() as u32;

        let hover = client
            .request(
                "textDocument/hover",
                serde_json::json!({"textDocument": {"uri": uri}, "position": {"line": line0, "character": col}}),
            )
            .expect("hover request");
        eprintln!("hover result: {hover}");
        assert!(hover.get("contents").is_some(), "hover should return contents for a struct");
    }
}
