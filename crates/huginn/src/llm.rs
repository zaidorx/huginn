//! OpenAI-compatible chat client with native tool-calling. Deliberately thin:
//! the model is a swappable battery, so this knows only the wire protocol.
//!
//! Session recovery (CP10): a single turn can span dozens of round-trips against a
//! local llama-server that may briefly stall, restart, or 503. So `chat` retries
//! transient failures with exponential backoff, and surfaces a context-window
//! overflow as a distinct, downcastable [`ContextOverflow`] error the agent can
//! recover from by compacting history — rather than letting either kill the turn.

use crate::config::ModelConfig;
use anyhow::{Context, Result};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// Max attempts for a single chat round-trip before giving up on a transient error.
const MAX_ATTEMPTS: u32 = 4;
/// Base backoff; doubled each retry (400ms, 800ms, 1600ms…).
const BASE_BACKOFF_MS: u64 = 400;
/// Streaming stall guard: a live stream that produces NO bytes for this long is
/// abandoned and retried. A wedged llama-server slot can hold a connection open
/// silently forever (observed 2026-06-12: a job froze 40+ min on its final call
/// with the client's total timeout never firing); prompt processing on a big
/// cache-miss legitimately streams nothing for a couple of minutes, so keep this
/// comfortably above that but far below "hung forever".
const STREAM_IDLE_SECS: u64 = 300;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self::simple("system", content)
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self::simple("user", content)
    }
    fn simple(role: &str, content: impl Into<String>) -> Self {
        Self {
            role: role.to_string(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }
    pub fn tool_result(id: String, name: String, content: String) -> Self {
        Self {
            role: "tool".to_string(),
            content: Some(content),
            tool_calls: None,
            tool_call_id: Some(id),
            name: Some(name),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    pub function: FunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    /// JSON-encoded argument object (per the OpenAI tool-calling wire format).
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolDef {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionDef,
}

#[derive(Debug, Clone, Serialize)]
pub struct FunctionDef {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [Message],
    #[serde(skip_serializing_if = "slice_is_empty")]
    tools: &'a [ToolDef],
    temperature: f32,
    max_tokens: u32,
    stream: bool,
}

fn slice_is_empty<T>(s: &&[T]) -> bool {
    s.is_empty()
}

/// Consumer of a streamed assistant reply. The client calls [`StreamSink::start`]
/// once content begins (and again if an attempt is retried — discard any partial
/// output on `start`), then [`StreamSink::delta`] for each text chunk. Tool-call
/// fragments are assembled by the client and don't surface here.
pub trait StreamSink: Send {
    /// A fresh streamed reply is starting; reset any partial buffer.
    fn start(&mut self);
    /// A chunk of assistant text content arrived.
    fn delta(&mut self, text: &str);
}


/// Marker error carried in the anyhow chain when the model's context window is
/// exceeded. The agent downcasts to this to compact history and retry, instead of
/// failing the turn. (See `Agent::chat_recovering`.)
#[derive(Debug)]
pub struct ContextOverflow;

impl std::fmt::Display for ContextOverflow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("model context window exceeded")
    }
}
impl std::error::Error for ContextOverflow {}

/// Internal, classified failure of one round-trip — drives the retry decision.
enum ChatError {
    /// Network/transport (timeout, connection reset, body read) — retry.
    Transport(reqwest::Error),
    /// Non-success HTTP status. 429 + 5xx retry; other 4xx are terminal.
    Status { status: reqwest::StatusCode, body: String },
    /// The model's context window was exceeded — terminal here, recovered upstream.
    ContextLength(String),
    /// Success body that didn't parse — terminal (a real protocol mismatch).
    Parse { body: String, source: serde_json::Error },
    /// Success with zero choices — odd; one retry is cheap.
    Empty,
    /// The response stream went silent past the stall guard — the connection is
    /// presumed wedged (e.g. a stuck llama-server slot). Retry.
    Stalled,
}

impl ChatError {
    fn retryable(&self) -> bool {
        match self {
            ChatError::Transport(_) => true,
            ChatError::Status { status, .. } => {
                status.as_u16() == 429 || status.is_server_error()
            }
            ChatError::ContextLength(_) => false,
            ChatError::Parse { .. } => false,
            ChatError::Empty => true,
            ChatError::Stalled => true,
        }
    }

    /// Verbose detail for the log file (includes the server's error body, which is
    /// where the useful diagnostics live — e.g. a 500 from a truncated tool call).
    fn detail(&self) -> String {
        match self {
            ChatError::Transport(e) => format!("transport: {e}"),
            ChatError::Status { status, body } => {
                format!("HTTP {}: {}", status.as_u16(), truncate_body(body))
            }
            ChatError::ContextLength(body) => format!("context length: {}", truncate_body(body)),
            ChatError::Parse { body, source } => {
                format!("parse error ({source}); body: {}", truncate_body(body))
            }
            ChatError::Empty => "empty response (no content, no tool calls)".into(),
            ChatError::Stalled => format!(
                "stream produced no bytes for {STREAM_IDLE_SECS}s — connection presumed wedged"
            ),
        }
    }

    fn brief(&self) -> String {
        match self {
            ChatError::Transport(e) => {
                if e.is_timeout() {
                    "request timed out".into()
                } else if e.is_connect() {
                    "connection failed".into()
                } else {
                    "transport error".into()
                }
            }
            ChatError::Status { status, .. } => format!("HTTP {}", status.as_u16()),
            ChatError::ContextLength(_) => "context length exceeded".into(),
            ChatError::Parse { .. } => "unparseable response".into(),
            ChatError::Empty => "empty response".into(),
            ChatError::Stalled => "stream stalled".into(),
        }
    }

    fn into_anyhow(self) -> anyhow::Error {
        match self {
            ChatError::Transport(e) => anyhow::Error::new(e).context("sending chat request"),
            ChatError::Status { status, body } => {
                anyhow::anyhow!("LLM API error {status}: {}", truncate_body(&body))
            }
            ChatError::ContextLength(body) => anyhow::Error::new(ContextOverflow)
                .context(format!("LLM context length exceeded: {}", truncate_body(&body))),
            ChatError::Parse { body, source } => anyhow::Error::new(source)
                .context(format!("parsing chat response: {}", truncate_body(&body))),
            ChatError::Empty => anyhow::anyhow!("response contained no choices"),
            ChatError::Stalled => anyhow::anyhow!(
                "LLM stream stalled ({STREAM_IDLE_SECS}s without bytes) on every retry"
            ),
        }
    }
}

/// Heuristic: does this error body indicate the prompt exceeded the context window?
/// Covers OpenAI (`context_length_exceeded`) and llama.cpp ("exceeds the available
/// context size", "n_ctx", "kv cache") phrasings, regardless of the HTTP status.
fn is_context_length_error(body: &str) -> bool {
    let b = body.to_ascii_lowercase();
    b.contains("context_length_exceeded")
        || b.contains("context length")
        || b.contains("context window")
        || b.contains("maximum context")
        || b.contains("available context")
        || b.contains("too many tokens")
        || b.contains("n_ctx")
        || b.contains("kv cache")
        || (b.contains("context") && b.contains("exceed"))
}

fn truncate_body(body: &str) -> String {
    let t = body.trim();
    if t.chars().count() > 400 {
        let head: String = t.chars().take(400).collect();
        format!("{head}…")
    } else {
        t.to_string()
    }
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: Message,
}

// --- Streaming (SSE) wire types ---------------------------------------------

#[derive(Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
}

#[derive(Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: Delta,
}

#[derive(Deserialize, Default)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCallDelta>>,
}

#[derive(Deserialize)]
struct ToolCallDelta {
    #[serde(default)]
    index: usize,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<FunctionDelta>,
}

#[derive(Deserialize, Default)]
struct FunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

/// Accumulates streamed tool-call fragments (by `index`) into finished calls.
#[derive(Default)]
struct ToolCallAccumulator {
    id: String,
    name: String,
    arguments: String,
}

/// Fold the OpenAI SSE delta stream into a single assistant [`Message`], pushing
/// text chunks to `sink` as they arrive. Handles both fragmented and whole-in-one
/// tool-call deltas (arguments are concatenated either way).
fn assemble_streamed(
    chunks_text: &str,
    sink: &mut dyn StreamSink,
    started: &mut bool,
    content: &mut String,
    tool_calls: &mut Vec<ToolCallAccumulator>,
) {
    // SSE frames are newline-delimited `data: <payload>` lines.
    for line in chunks_text.split('\n') {
        let line = line.trim();
        let Some(payload) = line.strip_prefix("data:") else { continue };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let Ok(chunk) = serde_json::from_str::<StreamChunk>(payload) else { continue };
        let Some(choice) = chunk.choices.into_iter().next() else { continue };

        if let Some(text) = choice.delta.content {
            if !text.is_empty() {
                if !*started {
                    sink.start();
                    *started = true;
                }
                content.push_str(&text);
                sink.delta(&text);
            }
        }
        if let Some(deltas) = choice.delta.tool_calls {
            for d in deltas {
                if tool_calls.len() <= d.index {
                    tool_calls.resize_with(d.index + 1, ToolCallAccumulator::default);
                }
                let acc = &mut tool_calls[d.index];
                if let Some(id) = d.id {
                    if !id.is_empty() {
                        acc.id = id;
                    }
                }
                if let Some(f) = d.function {
                    if let Some(name) = f.name {
                        if !name.is_empty() {
                            acc.name = name;
                        }
                    }
                    if let Some(args) = f.arguments {
                        acc.arguments.push_str(&args);
                    }
                }
            }
        }
    }
}

pub struct LlmClient {
    http: reqwest::Client,
    cfg: ModelConfig,
}

impl LlmClient {
    pub fn new(cfg: ModelConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(600))
            .build()
            .context("building HTTP client")?;
        Ok(Self { http, cfg })
    }

    pub fn describe(&self) -> String {
        let auth = if self.cfg.api_key.is_some() { " (keyed)" } else { "" };
        format!("{} @ {}{auth}", self.cfg.model, self.cfg.base_url)
    }

    /// One round-trip, with transient-failure recovery. Returns the assistant
    /// message (which may contain tool calls). Retries network errors / 429 / 5xx
    /// with exponential backoff; a context-window overflow comes back as a
    /// [`ContextOverflow`]-rooted error for the agent to recover from.
    pub async fn chat(&self, messages: &[Message], tools: Vec<ToolDef>) -> Result<Message> {
        let url = format!("{}/chat/completions", self.cfg.base_url.trim_end_matches('/'));
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            match self.try_once(&url, messages, &tools).await {
                Ok(msg) => return Ok(msg),
                Err(err) => {
                    if !err.retryable() || attempt >= MAX_ATTEMPTS {
                        crate::log!("error", "LLM call failed terminally: {}", err.detail());
                        return Err(err.into_anyhow());
                    }
                    let backoff = BASE_BACKOFF_MS.saturating_mul(1u64 << (attempt - 1));
                    crate::log!(
                        "warn",
                        "LLM call failed ({}); retry {}/{} in {}ms",
                        err.brief(),
                        attempt,
                        MAX_ATTEMPTS,
                        backoff
                    );
                    tokio::time::sleep(Duration::from_millis(backoff)).await;
                }
            }
        }
    }

    /// A single attempt, classifying any failure into [`ChatError`].
    async fn try_once(
        &self,
        url: &str,
        messages: &[Message],
        tools: &[ToolDef],
    ) -> Result<Message, ChatError> {
        let body = ChatRequest {
            model: &self.cfg.model,
            messages,
            tools,
            temperature: self.cfg.temperature,
            max_tokens: self.cfg.max_tokens,
            stream: false,
        };
        let mut req = self.http.post(url).json(&body);
        if let Some(key) = &self.cfg.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await.map_err(ChatError::Transport)?;
        let status = resp.status();
        let text = resp.text().await.map_err(ChatError::Transport)?;
        if !status.is_success() {
            // A context overflow can arrive as 400 or (on llama.cpp) 500 — detect by
            // body, not status, so it routes to recovery either way.
            if is_context_length_error(&text) {
                return Err(ChatError::ContextLength(text));
            }
            return Err(ChatError::Status { status, body: text });
        }
        let parsed: ChatResponse = serde_json::from_str(&text)
            .map_err(|source| ChatError::Parse { body: text.clone(), source })?;
        parsed
            .choices
            .into_iter()
            .next()
            .map(|c| c.message)
            .ok_or(ChatError::Empty)
    }

    /// Like [`chat`], but streams the reply: text chunks are pushed to `sink` as
    /// they arrive (for a live TUI), and the fully-assembled assistant message —
    /// content + any tool calls — is returned. Same retry/backoff and
    /// context-overflow recovery as [`chat`]; on a retry the sink's `start` fires
    /// again so the consumer can discard a partial reply.
    pub async fn chat_streaming(
        &self,
        messages: &[Message],
        tools: Vec<ToolDef>,
        sink: &mut dyn StreamSink,
    ) -> Result<Message> {
        let url = format!("{}/chat/completions", self.cfg.base_url.trim_end_matches('/'));
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            match self.try_once_streaming(&url, messages, &tools, sink).await {
                Ok(msg) => return Ok(msg),
                Err(err) => {
                    if !err.retryable() || attempt >= MAX_ATTEMPTS {
                        crate::log!("error", "LLM stream failed terminally: {}", err.detail());
                        return Err(err.into_anyhow());
                    }
                    let backoff = BASE_BACKOFF_MS.saturating_mul(1u64 << (attempt - 1));
                    crate::log!(
                        "warn",
                        "LLM stream failed ({}); retry {}/{} in {}ms",
                        err.brief(),
                        attempt,
                        MAX_ATTEMPTS,
                        backoff
                    );
                    tokio::time::sleep(Duration::from_millis(backoff)).await;
                }
            }
        }
    }

    /// A single streaming attempt: send `stream: true`, parse the SSE frames, and
    /// assemble the assistant message. Errors classify exactly like [`try_once`].
    async fn try_once_streaming(
        &self,
        url: &str,
        messages: &[Message],
        tools: &[ToolDef],
        sink: &mut dyn StreamSink,
    ) -> Result<Message, ChatError> {
        let body = ChatRequest {
            model: &self.cfg.model,
            messages,
            tools,
            temperature: self.cfg.temperature,
            max_tokens: self.cfg.max_tokens,
            stream: true,
        };
        let mut req = self.http.post(url).json(&body);
        if let Some(key) = &self.cfg.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await.map_err(ChatError::Transport)?;
        let status = resp.status();
        if !status.is_success() {
            // Error responses aren't streamed — read the body and classify, so a
            // context overflow routes to recovery regardless of status code.
            let text = resp.text().await.map_err(ChatError::Transport)?;
            if is_context_length_error(&text) {
                return Err(ChatError::ContextLength(text));
            }
            return Err(ChatError::Status { status, body: text });
        }

        let mut started = false;
        let mut content = String::new();
        let mut tool_calls: Vec<ToolCallAccumulator> = Vec::new();
        let mut buf: Vec<u8> = Vec::new();
        let mut stream = resp.bytes_stream();
        // Stall guard: each chunk must arrive within STREAM_IDLE_SECS or the
        // attempt is abandoned as retryable — a wedged server slot otherwise
        // holds the agent hostage forever (the client's total timeout has been
        // observed not to fire on a silent streaming body).
        let idle = Duration::from_secs(STREAM_IDLE_SECS);
        loop {
            let item = match tokio::time::timeout(idle, stream.next()).await {
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(_elapsed) => return Err(ChatError::Stalled),
            };
            let bytes = item.map_err(ChatError::Transport)?;
            buf.extend_from_slice(&bytes);
            // Process only complete frames (up to the last newline); `\n` never
            // splits a UTF-8 char, so the prefix decodes cleanly.
            if let Some(pos) = buf.iter().rposition(|&b| b == b'\n') {
                let ready = String::from_utf8_lossy(&buf[..=pos]).into_owned();
                buf.drain(..=pos);
                assemble_streamed(&ready, sink, &mut started, &mut content, &mut tool_calls);
            }
        }
        if !buf.is_empty() {
            let tail = String::from_utf8_lossy(&buf).into_owned();
            assemble_streamed(&tail, sink, &mut started, &mut content, &mut tool_calls);
        }

        let tcs: Vec<ToolCall> = tool_calls
            .into_iter()
            .filter(|a| !a.name.is_empty())
            .map(|a| ToolCall {
                id: a.id,
                kind: "function".to_string(),
                function: FunctionCall {
                    name: a.name,
                    arguments: a.arguments,
                },
            })
            .collect();

        if content.is_empty() && tcs.is_empty() {
            return Err(ChatError::Empty);
        }
        Ok(Message {
            role: "assistant".to_string(),
            content: if content.is_empty() { None } else { Some(content) },
            tool_calls: if tcs.is_empty() { None } else { Some(tcs) },
            tool_call_id: None,
            name: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_context_length_errors() {
        for b in [
            r#"{"error":{"code":"context_length_exceeded","message":"..."}}"#,
            "This model's maximum context length is 32768 tokens",
            "the request exceeds the available context size. try increasing n_ctx",
            "the request exceeds the available context size",
            "kv cache is full",
        ] {
            assert!(is_context_length_error(b), "should detect overflow: {b}");
        }
        for b in ["rate limit exceeded", "invalid api key", "model not found"] {
            assert!(!is_context_length_error(b), "should NOT be overflow: {b}");
        }
    }

    #[test]
    fn retryability_classification() {
        assert!(ChatError::Empty.retryable());
        assert!(ChatError::Status {
            status: reqwest::StatusCode::from_u16(503).unwrap(),
            body: String::new(),
        }
        .retryable());
        assert!(ChatError::Status {
            status: reqwest::StatusCode::from_u16(429).unwrap(),
            body: String::new(),
        }
        .retryable());
        // Plain 4xx (bad request / auth) is terminal.
        assert!(!ChatError::Status {
            status: reqwest::StatusCode::from_u16(400).unwrap(),
            body: String::new(),
        }
        .retryable());
        assert!(!ChatError::ContextLength(String::new()).retryable());
    }

    #[test]
    fn context_overflow_is_downcastable() {
        let e = ChatError::ContextLength("maximum context length".into()).into_anyhow();
        assert!(e.downcast_ref::<ContextOverflow>().is_some());
    }

    #[derive(Default)]
    struct CollectSink {
        starts: usize,
        text: String,
    }
    impl StreamSink for CollectSink {
        fn start(&mut self) {
            self.starts += 1;
            self.text.clear();
        }
        fn delta(&mut self, t: &str) {
            self.text.push_str(t);
        }
    }

    #[test]
    fn assembles_streamed_content_and_tool_calls() {
        // Content arrives in two chunks, then a fragmented tool call.
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.rs\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        );
        let mut sink = CollectSink::default();
        let mut started = false;
        let mut content = String::new();
        let mut tcs = Vec::new();
        assemble_streamed(sse, &mut sink, &mut started, &mut content, &mut tcs);

        assert_eq!(content, "Hello");
        assert_eq!(sink.text, "Hello");
        assert_eq!(sink.starts, 1, "start fires once, lazily on first content");
        assert_eq!(tcs.len(), 1);
        assert_eq!(tcs[0].id, "call_1");
        assert_eq!(tcs[0].name, "read_file");
        assert_eq!(tcs[0].arguments, r#"{"path":"a.rs"}"#);
    }

    #[test]
    fn streamed_frames_split_across_buffer_dont_double_start() {
        // Two separate assemble calls (simulating chunk boundaries) share state.
        let mut sink = CollectSink::default();
        let mut started = false;
        let mut content = String::new();
        let mut tcs = Vec::new();
        assemble_streamed(
            "data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n",
            &mut sink,
            &mut started,
            &mut content,
            &mut tcs,
        );
        assemble_streamed(
            "data: {\"choices\":[{\"delta\":{\"content\":\"b\"}}]}\n",
            &mut sink,
            &mut started,
            &mut content,
            &mut tcs,
        );
        assert_eq!(content, "ab");
        assert_eq!(sink.starts, 1);
    }
}
