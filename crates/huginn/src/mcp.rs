//! MCP (Model Context Protocol) client — lets Huginn use tools from external MCP
//! servers (filesystem, git, databases, browsers, your own services) alongside its
//! native tools. Two transports:
//!   * **stdio** — spawn the server as a child process; newline-delimited JSON-RPC
//!     2.0 over stdin/stdout (the common case: `npx`-launched servers).
//!   * **http**  — POST JSON-RPC 2.0 to an endpoint, including FastMCP-style
//!     streamable-http (dual `Accept`, SSE responses, `Mcp-Session-Id`).
//!
//! Both do the same `initialize` handshake + `tools/list` discovery at startup and
//! `tools/call` routing at runtime. Tools are trust-by-config: configuring a server
//! opts its tools in; each call still shows in the transcript and the log. Ported
//! from Muninn's client.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::config::{McpServerConfig, McpServerKind};
use crate::llm::{FunctionDef, ToolDef};

// ── JSON-RPC types ─────────────────────────────────────────────

#[derive(Serialize)]
struct JsonRpcRequest {
    jsonrpc: &'static str,
    id: u64,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
}

#[derive(Deserialize, Debug)]
struct JsonRpcResponse {
    #[allow(dead_code)]
    id: Option<u64>,
    result: Option<Value>,
    error: Option<JsonRpcError>,
}

#[derive(Deserialize, Debug)]
struct JsonRpcError {
    #[allow(dead_code)]
    code: i64,
    message: String,
}

// ── MCP tool/content types ─────────────────────────────────────

#[derive(Deserialize, Debug, Clone)]
pub struct McpTool {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, rename = "inputSchema")]
    pub input_schema: Option<Value>,
}

#[derive(Deserialize, Debug)]
struct McpToolResult {
    content: Vec<McpContent>,
}

#[derive(Deserialize, Debug)]
struct McpContent {
    #[serde(rename = "type")]
    content_type: String,
    #[serde(default)]
    text: Option<String>,
}

// ── Transport ─────────────────────────────────────────────────

enum Transport {
    Stdio {
        stdin: Mutex<tokio::process::ChildStdin>,
        stdout: Mutex<BufReader<tokio::process::ChildStdout>>,
        #[allow(dead_code)]
        child: Child,
    },
    Http {
        client: reqwest::Client,
        url: String,
        headers: HeaderMap,
        /// streamable-http session id, captured from the `initialize` response's
        /// `Mcp-Session-Id` header and resent on later calls. `None` for plain
        /// JSON-RPC servers that don't issue one.
        session_id: Mutex<Option<String>>,
    },
}

// ── Single MCP server connection ───────────────────────────────

struct McpConnection {
    transport: Transport,
    next_id: AtomicU64,
}

impl McpConnection {
    /// Send a JSON-RPC request and wait for the matching response.
    async fn call(&self, method: &str, params: Option<Value>) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request = JsonRpcRequest {
            jsonrpc: "2.0",
            id,
            method: method.to_string(),
            params,
        };

        match &self.transport {
            Transport::Stdio { stdin, stdout, .. } => {
                let mut line = serde_json::to_string(&request)?;
                line.push('\n');
                {
                    let mut s = stdin.lock().await;
                    s.write_all(line.as_bytes()).await?;
                    s.flush().await?;
                }

                let mut out = stdout.lock().await;
                let mut buf = String::new();
                loop {
                    buf.clear();
                    let n = tokio::time::timeout(
                        std::time::Duration::from_secs(60),
                        out.read_line(&mut buf),
                    )
                    .await
                    .map_err(|_| anyhow!("MCP server response timeout"))?
                    .context("reading from MCP server")?;
                    if n == 0 {
                        anyhow::bail!("MCP server closed stdout");
                    }
                    let trimmed = buf.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(resp) = serde_json::from_str::<JsonRpcResponse>(trimmed) {
                        if resp.id == Some(id) {
                            if let Some(err) = resp.error {
                                anyhow::bail!("MCP error: {}", err.message);
                            }
                            return Ok(resp.result.unwrap_or(Value::Null));
                        }
                        continue; // a response to a different id / a notification
                    }
                    // Non-JSON line (some servers log to stdout) — skip.
                }
            }
            Transport::Http { client, url, headers, session_id } => {
                let mut req = client.post(url).headers(headers.clone()).json(&request);
                let sid_opt = session_id.lock().await.clone();
                if let Some(sid) = &sid_opt {
                    req = req.header("Mcp-Session-Id", sid.as_str());
                }
                let resp = req
                    .send()
                    .await
                    .with_context(|| format!("POST {url}"))?
                    .error_for_status()?;

                if sid_opt.is_none() {
                    if let Some(new_sid) = resp
                        .headers()
                        .get("mcp-session-id")
                        .and_then(|v| v.to_str().ok())
                    {
                        *session_id.lock().await = Some(new_sid.to_string());
                    }
                }

                let ct = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let body = resp.text().await.context("decoding MCP HTTP body")?;

                let parsed: JsonRpcResponse = if ct.contains("text/event-stream") {
                    let data_line = body
                        .lines()
                        .find_map(|l| l.strip_prefix("data: "))
                        .ok_or_else(|| anyhow!("SSE response had no data: line: {body:?}"))?;
                    serde_json::from_str(data_line).context("parsing SSE data as JSON-RPC")?
                } else {
                    serde_json::from_str(&body).context("parsing MCP JSON response")?
                };

                if let Some(err) = parsed.error {
                    anyhow::bail!("MCP error: {}", err.message);
                }
                Ok(parsed.result.unwrap_or(Value::Null))
            }
        }
    }

    /// Send a JSON-RPC notification (no id, no response).
    async fn notify(&self, method: &str, params: Option<Value>) -> Result<()> {
        let payload = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        match &self.transport {
            Transport::Stdio { stdin, .. } => {
                let mut line = serde_json::to_string(&payload)?;
                line.push('\n');
                let mut s = stdin.lock().await;
                s.write_all(line.as_bytes()).await?;
                s.flush().await?;
                Ok(())
            }
            Transport::Http { client, url, headers, session_id } => {
                let mut req = client.post(url).headers(headers.clone()).json(&payload);
                let sid_opt = session_id.lock().await.clone();
                if let Some(sid) = &sid_opt {
                    req = req.header("Mcp-Session-Id", sid.as_str());
                }
                let _ = req.send().await.with_context(|| format!("POST notify {url}"))?;
                Ok(())
            }
        }
    }
}

// ── MCP server wrapper ─────────────────────────────────────────

pub struct McpServer {
    conn: Mutex<McpConnection>,
    pub tools: Vec<McpTool>,
}

impl McpServer {
    /// Start a server from config: connect, `initialize` handshake, discover tools.
    pub async fn start(cfg: &McpServerConfig) -> Result<Self> {
        let conn = match cfg.kind {
            McpServerKind::Stdio => spawn_stdio(cfg).await?,
            McpServerKind::Http => build_http(cfg)?,
        };
        let mut server = Self {
            conn: Mutex::new(conn),
            tools: Vec::new(),
        };
        server.initialize().await?;
        server.discover_tools().await?;
        Ok(server)
    }

    async fn initialize(&self) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.call(
            "initialize",
            Some(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "huginn", "version": env!("CARGO_PKG_VERSION") }
            })),
        )
        .await?;
        conn.notify("notifications/initialized", None).await?;
        Ok(())
    }

    async fn discover_tools(&mut self) -> Result<()> {
        let conn = self.conn.lock().await;
        let result = conn.call("tools/list", Some(json!({}))).await?;
        let tools: Vec<McpTool> = serde_json::from_value(
            result.get("tools").cloned().unwrap_or(Value::Array(vec![])),
        )
        .unwrap_or_default();
        drop(conn);
        self.tools = tools;
        Ok(())
    }

    /// Call a tool and flatten its text content into a string.
    pub async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<String> {
        let conn = self.conn.lock().await;
        let result = conn
            .call(
                "tools/call",
                Some(json!({ "name": tool_name, "arguments": arguments })),
            )
            .await?;

        let tool_result: McpToolResult =
            serde_json::from_value(result).context("parsing MCP tool result")?;

        let mut output = String::new();
        for content in &tool_result.content {
            if content.content_type == "text" {
                if let Some(text) = &content.text {
                    if !output.is_empty() {
                        output.push('\n');
                    }
                    output.push_str(text);
                }
            }
        }

        if output.is_empty() {
            Ok("(no text output)".to_string())
        } else if output.len() > 8000 {
            let truncated: String = output.chars().take(8000).collect();
            Ok(format!("{truncated}\n\n[truncated — 8000 of {} chars]", output.len()))
        } else {
            Ok(output)
        }
    }
}

// ── Transport constructors ─────────────────────────────────────

async fn spawn_stdio(cfg: &McpServerConfig) -> Result<McpConnection> {
    if cfg.command.is_empty() {
        anyhow::bail!("stdio MCP server '{}' is missing 'command'", cfg.name);
    }
    crate::log!("info", "MCP: starting stdio server '{}': {} {}", cfg.name, cfg.command, cfg.args.join(" "));

    let mut cmd = Command::new(&cfg.command);
    cmd.args(&cfg.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in &cfg.env {
        cmd.env(k, v);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning MCP server '{}' ({})", cfg.name, cfg.command))?;
    let stdin = child.stdin.take().context("no stdin on MCP child")?;
    let stdout = child.stdout.take().context("no stdout on MCP child")?;

    // Drain stderr into the log so a chatty server doesn't block on its pipe.
    if let Some(stderr) = child.stderr.take() {
        let name = cfg.name.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => crate::log!("debug", "MCP '{name}' stderr: {}", line.trim()),
                }
            }
        });
    }

    Ok(McpConnection {
        transport: Transport::Stdio {
            stdin: Mutex::new(stdin),
            stdout: Mutex::new(BufReader::new(stdout)),
            child,
        },
        next_id: AtomicU64::new(1),
    })
}

fn build_http(cfg: &McpServerConfig) -> Result<McpConnection> {
    if cfg.url.is_empty() {
        anyhow::bail!("http MCP server '{}' is missing 'url'", cfg.name);
    }
    crate::log!("info", "MCP: wiring http server '{}': {}", cfg.name, cfg.url);

    let mut headers = HeaderMap::new();
    // The dual Accept FastMCP streamable-http requires (406 otherwise); plain
    // JSON-RPC servers ignore it and still return application/json.
    headers.insert(
        HeaderName::from_static("accept"),
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    for (k, v) in &cfg.headers {
        let hname = HeaderName::from_bytes(k.as_bytes())
            .with_context(|| format!("bad MCP header name '{k}' on server '{}'", cfg.name))?;
        let hval = HeaderValue::from_str(v)
            .with_context(|| format!("bad MCP header value for '{k}' on server '{}'", cfg.name))?;
        headers.insert(hname, hval);
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .context("building reqwest client for MCP HTTP")?;

    Ok(McpConnection {
        transport: Transport::Http {
            client,
            url: cfg.url.clone(),
            headers,
            session_id: Mutex::new(None),
        },
        next_id: AtomicU64::new(1),
    })
}

// ── MCP Manager ────────────────────────────────────────────────

/// Manages multiple MCP server connections behind one tool interface.
#[derive(Default)]
pub struct McpManager {
    servers: Vec<Arc<McpServer>>,
    /// tool name → server index. Both the raw name and a `server_name`-qualified
    /// alias are registered, so collisions can still be disambiguated.
    tool_map: HashMap<String, usize>,
}

impl McpManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Connect each configured server, skipping (with a log) any that fail — one
    /// bad server must never take the agent down. Returns the connected manager.
    pub async fn connect_all(configs: &[McpServerConfig]) -> Self {
        let mut mgr = Self::new();
        for cfg in configs {
            if let Err(e) = mgr.add_server(cfg).await {
                crate::log!("error", "MCP: server '{}' failed to start: {e:#}", cfg.name);
            }
        }
        if mgr.tool_count() > 0 {
            crate::log!(
                "info",
                "MCP: {} server(s), {} tool(s) available",
                mgr.server_count(),
                mgr.tool_count()
            );
        }
        mgr
    }

    /// Start and register one server.
    pub async fn add_server(&mut self, cfg: &McpServerConfig) -> Result<()> {
        let server = McpServer::start(cfg).await?;
        let idx = self.servers.len();
        for tool in &server.tools {
            self.tool_map.insert(format!("{}_{}", cfg.name, tool.name), idx);
            self.tool_map.entry(tool.name.clone()).or_insert(idx);
        }
        self.servers.push(Arc::new(server));
        Ok(())
    }

    /// Tool defs for the LLM (raw tool names), to merge with the native registry.
    pub fn tool_definitions(&self) -> Vec<ToolDef> {
        let mut defs = Vec::new();
        for server in &self.servers {
            for tool in &server.tools {
                defs.push(ToolDef {
                    kind: "function".to_string(),
                    function: FunctionDef {
                        name: tool.name.clone(),
                        description: tool.description.clone().unwrap_or_default(),
                        parameters: tool
                            .input_schema
                            .clone()
                            .unwrap_or(json!({ "type": "object", "properties": {} })),
                    },
                });
            }
        }
        defs
    }

    /// All MCP tool names (raw), for the TUI tool panel.
    pub fn tool_names(&self) -> Vec<String> {
        self.servers
            .iter()
            .flat_map(|s| s.tools.iter().map(|t| t.name.clone()))
            .collect()
    }

    /// Run a tool call, routing to the owning server. `arguments` is the raw
    /// JSON-encoded argument object from the model.
    pub async fn execute(&self, tool_name: &str, arguments: &str) -> Result<String> {
        let idx = *self
            .tool_map
            .get(tool_name)
            .with_context(|| format!("unknown MCP tool '{tool_name}'"))?;
        let server = self.servers[idx].clone();
        let args: Value =
            serde_json::from_str(arguments).unwrap_or(Value::Object(serde_json::Map::new()));
        server.call_tool(tool_name, args).await
    }

    pub fn has_tool(&self, name: &str) -> bool {
        self.tool_map.contains_key(name)
    }

    pub fn server_count(&self) -> usize {
        self.servers.len()
    }

    pub fn tool_count(&self) -> usize {
        self.servers.iter().map(|s| s.tools.len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn empty_config_yields_empty_manager() {
        // No servers configured → no tools, nothing claimed, no overhead.
        let mgr = McpManager::connect_all(&[]).await;
        assert_eq!(mgr.server_count(), 0);
        assert_eq!(mgr.tool_count(), 0);
        assert!(mgr.tool_definitions().is_empty());
        assert!(mgr.tool_names().is_empty());
        assert!(!mgr.has_tool("anything"));
    }
}
