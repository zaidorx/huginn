//! Configuration. The model backend is any OpenAI-compatible API; the key
//! design goal here is flexibility — point Huginn at a local llama.cpp server
//! or a frontier provider with an API key, with no code changes.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub model: ModelConfig,
    pub agent: AgentConfig,
    pub worker: WorkerConfig,
    /// Multi-agent delegation (the `delegate` tool / subagents).
    pub agents: AgentsConfig,
    /// External MCP servers whose tools are exposed to the agent (trust-by-config).
    /// Empty by default → no MCP, no overhead.
    pub mcp_servers: Vec<McpServerConfig>,
}

/// Multi-agent delegation settings. See docs/DESIGN-multiagent.md.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AgentsConfig {
    /// Offer the `delegate` tool to the top-level agent at all.
    pub enabled: bool,
    /// Parallel children per delegate call — the local llama-server has few
    /// slots, so a wide fan-out would only queue and starve the parent.
    pub max_concurrent: usize,
    /// Tool-call iteration cap per child (the parent's own cap doesn't apply).
    pub child_max_iterations: usize,
    /// Optional cheaper/faster model for `explore` children (e.g. a smaller model).
    /// None → children use the parent's model.
    pub explore_model: Option<ModelConfig>,
    /// Headless jobs only (`run_job`): after a job reports success with file
    /// changes, an independent fresh-context reviewer verifies the diff and runs
    /// the checks itself; a rejection buys one repair round, then downgrades the
    /// outcome to "partial". The quality bar when no human is watching.
    pub review_gate: bool,
    /// Config-defined agent kinds, by name: `[agents.kinds.<name>]`. A name that
    /// matches a built-in kind (explore/worker/reviewer) OVERRIDES it (e.g. to
    /// retune the reviewer's prompt or pin a kind to a cheaper model).
    pub kinds: HashMap<String, CustomKindConfig>,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_concurrent: 2,
            child_max_iterations: 40,
            explore_model: None,
            review_gate: true,
            kinds: HashMap::new(),
        }
    }
}

/// A config-defined delegate kind: its system prompt, tool surface, and
/// (optionally) its own model — the per-kind tiering lever (explore/review on a
/// small fast model, workers on the big one).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct CustomKindConfig {
    /// System prompt for children of this kind. Empty = the worker prompt.
    pub prompt: String,
    /// Explicit tool allowlist. Empty = the worker surface (everything except
    /// planning and memory writes).
    pub tools: Vec<String>,
    /// Model override for this kind. None = the parent agent's model.
    pub model: Option<ModelConfig>,
    /// Iteration budget override. None = `agents.child_max_iterations`.
    pub max_iterations: Option<usize>,
}

/// Transport for an MCP server.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum McpServerKind {
    /// Spawn a child process; JSON-RPC over stdin/stdout (e.g. an `npx` server).
    #[default]
    Stdio,
    /// POST JSON-RPC to a URL (incl. FastMCP streamable-http).
    Http,
}

/// One configured MCP server. `command`/`args`/`env` apply to `stdio`; `url`/
/// `headers` apply to `http`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    pub name: String,
    pub kind: McpServerKind,
    pub command: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub url: String,
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WorkerConfig {
    /// NATS server URL (the JetStream work-queue transport).
    pub nats_url: String,
    /// Subject the work-queue consumes coding jobs from.
    pub subject: String,
    /// Durable JetStream stream name backing the work-queue.
    pub stream: String,
    /// Durable pull-consumer name (so a restarted worker resumes the queue).
    pub consumer: String,
    /// Base directory job workspaces are resolved under. A job's `workspace`
    /// field is joined to this and must stay within it — the worker never
    /// operates on an arbitrary absolute path a publisher asks for.
    pub workspaces_root: String,
    /// Optional shared secret; if set, a job must carry a matching `token` or
    /// it is rejected. Guards the (currently auth-less) LAN NATS endpoint.
    pub token: Option<String>,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            nats_url: "nats://localhost:4222".to_string(),
            subject: "huginn.tasks".to_string(),
            stream: "HUGINN_TASKS".to_string(),
            consumer: "huginn-worker".to_string(),
            workspaces_root: default_workspaces_root(),
            token: None,
        }
    }
}

fn default_workspaces_root() -> String {
    std::env::var("HOME")
        .map(|h| format!("{h}/code"))
        .unwrap_or_else(|_| "/home/user/code".to_string())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ModelConfig {
    /// Base URL of an OpenAI-compatible API, commonly ending in `/v1`.
    pub base_url: String,
    /// Model id to request.
    pub model: String,
    /// Optional Bearer API key. Supports `${ENV_VAR}` expansion.
    pub api_key: Option<String>,
    pub temperature: f32,
    pub max_tokens: u32,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            base_url: "http://localhost:8080/v1".to_string(),
            model: "local-model".to_string(),
            api_key: None,
            temperature: 0.2,
            // A coding agent writes whole files in one tool call; 2048 truncated
            // mid-write, producing invalid tool-call JSON. 8192 covers most files.
            max_tokens: 8192,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// Max tool-call rounds per turn — a backstop against a runaway model, not a
    /// budget for normal work. `0` means unlimited (a stuck-loop breaker still
    /// stops genuinely wedged runs). Real multi-file tasks can need many rounds.
    pub max_iterations: usize,
    /// Wall-clock cap for a single run_command invocation.
    pub command_timeout_secs: u64,
    /// Run a language formatter (rustfmt/prettier/black/gofmt) after each edit.
    pub format_on_edit: bool,
    /// Enable LSP code-intelligence tools (spawns language servers on demand).
    pub lsp_enabled: bool,
    /// Per-request / workspace-load wait cap for a language server. The first
    /// call to a cold rust-analyzer (cargo check) can be slow, so keep generous.
    pub lsp_timeout_secs: u64,
    /// When working a multi-phase plan, commit the workspace at each completed
    /// phase (a `huginn: <phase>` commit). Set false to leave history untouched.
    pub plan_commit_per_phase: bool,
    /// After a turn that changed files, run a critic over the diff and auto-fix
    /// blocking (P0/P1) findings before finishing. Needs a git workspace.
    pub self_review: bool,
    /// run_command safety policy: "ask" (default — safe commands run, others need
    /// approval), "allowlist" (only safe read-only/build commands), or "auto"
    /// (run everything, for trusted/sandboxed use).
    pub command_policy: String,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_iterations: 200,
            command_timeout_secs: 180,
            format_on_edit: true,
            lsp_enabled: true,
            lsp_timeout_secs: 120,
            plan_commit_per_phase: true,
            self_review: true,
            command_policy: "ask".to_string(),
        }
    }
}

impl Config {
    /// Load config with precedence: explicit path → ./config.toml →
    /// ~/.config/huginn/config.toml → built-in defaults. Then apply env
    /// overrides and expand `${VAR}` references in secrets.
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        let mut cfg = match explicit {
            Some(p) => {
                let text = std::fs::read_to_string(p)
                    .with_context(|| format!("reading config {}", p.display()))?;
                toml::from_str(&text).context("parsing config TOML")?
            }
            None => {
                let mut found = Config::default();
                for candidate in default_config_paths() {
                    if candidate.exists() {
                        let text = std::fs::read_to_string(&candidate)?;
                        found = toml::from_str(&text)
                            .with_context(|| format!("parsing {}", candidate.display()))?;
                        break;
                    }
                }
                found
            }
        };
        cfg.apply_env_overrides();
        cfg.resolve_secrets()?;
        Ok(cfg)
    }

    fn apply_env_overrides(&mut self) {
        if let Ok(v) = std::env::var("HUGINN_BASE_URL") {
            self.model.base_url = v;
        }
        if let Ok(v) = std::env::var("HUGINN_MODEL") {
            self.model.model = v;
        }
        if let Ok(v) = std::env::var("HUGINN_API_KEY") {
            self.model.api_key = Some(v);
        }
        if let Ok(v) = std::env::var("HUGINN_NATS_URL") {
            self.worker.nats_url = v;
        }
        if let Ok(v) = std::env::var("HUGINN_WORKER_TOKEN") {
            self.worker.token = Some(v);
        }
        if let Ok(v) = std::env::var("HUGINN_WORKSPACES_ROOT") {
            self.worker.workspaces_root = v;
        }
    }

    fn resolve_secrets(&mut self) -> Result<()> {
        if let Some(key) = self.model.api_key.take() {
            self.model.api_key = Some(expand_env(&key)?);
        }
        if let Some(tok) = self.worker.token.take() {
            self.worker.token = Some(expand_env(&tok)?);
        }
        Ok(())
    }
}

/// Expand `${VAR}` references against the environment.
fn expand_env(s: &str) -> Result<String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after.find('}').context("unterminated ${...} in api_key")?;
        let var = &after[..end];
        let val = std::env::var(var)
            .with_context(|| format!("env var {var} referenced in api_key is not set"))?;
        out.push_str(&val);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn default_config_paths() -> Vec<PathBuf> {
    let mut v = vec![PathBuf::from("config.toml")];
    if let Ok(home) = std::env::var("HOME") {
        v.push(PathBuf::from(home).join(".config/huginn/config.toml"));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_mcp_servers_by_default() {
        let cfg = Config::default();
        assert!(cfg.mcp_servers.is_empty());
    }

    #[test]
    fn parses_stdio_and_http_mcp_servers() {
        let toml_src = r#"
            [[mcp_servers]]
            name = "filesystem"
            kind = "stdio"
            command = "npx"
            args = ["-y", "@modelcontextprotocol/server-filesystem", "/code"]

            [[mcp_servers]]
            name = "docs"
            kind = "http"
            url = "http://localhost:7780/rpc"
            headers = { "X-Client" = "huginn" }
        "#;
        let cfg: Config = toml::from_str(toml_src).expect("parse mcp config");
        assert_eq!(cfg.mcp_servers.len(), 2);

        let fs = &cfg.mcp_servers[0];
        assert_eq!(fs.kind, McpServerKind::Stdio);
        assert_eq!(fs.command, "npx");
        assert_eq!(fs.args.len(), 3);

        let docs = &cfg.mcp_servers[1];
        assert_eq!(docs.kind, McpServerKind::Http);
        assert_eq!(docs.url, "http://localhost:7780/rpc");
        assert_eq!(docs.headers.get("X-Client").map(String::as_str), Some("huginn"));
    }
}
