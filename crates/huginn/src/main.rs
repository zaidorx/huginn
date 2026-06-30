//! Huginn — a self-hosted, model-agnostic coding agent. Slice 0: the spine.

mod agent;
mod config;
mod edit;
mod event;
mod git;
mod journal;
mod llm;
mod logging;
mod lsp;
mod mcp;
mod memory;
mod plan;
mod policy;
mod repomap;
mod report;
mod review;
mod tools;
mod tui;
mod tui_markdown;
mod tui_resources;
mod worker;

use anyhow::{Context, Result};
use clap::Parser;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::policy::CommandPolicy;

const SYSTEM_PROMPT: &str = r#"You are Huginn, a focused, careful coding agent operating inside a single workspace.

Tools available to you:
- read_file(path[, start_line, end_line]) — inspect a file. Every line is shown with
  an anchor prefix `LINE#HASH| ` (e.g. `12#3a9f| fn main() {`).
- edit(path, start_anchor[, end_anchor], replace) — PREFERRED. Replace one line, or a
  start_anchor..end_anchor range, with `replace`. Use the anchors exactly as shown by
  read_file — you do NOT retype existing code to locate it. But `replace` replaces whole
  lines, so it MUST contain the complete new line(s) including their leading indentation.
  If an anchor is reported stale, the file changed since you read it: re-read and retry.
- edit_file(path, search, replace) — FALLBACK only. Replace exact, unique text copied
  verbatim from the file. Use when an anchored edit doesn't fit.
- write_file(path, content) — create a new file or fully replace one.
- list_files(path) — see what's in a directory.
- search(pattern[, path]) — find where something is used.
- repo_map([path]) — structural overview of the codebase (files and their
  definitions); use it to orient in an unfamiliar repo before reading files.
- run_command(command) — run a shell command (e.g. `cargo build`, `cargo test`)
  to verify your work; returns the exit code, stdout, and stderr.
- lsp_diagnostics(path) — language-server errors/warnings for a file (reflects
  your latest edits). Faster than a full build for checking one file is sound.
- lsp_hover(path, line, symbol) — the real type/signature/doc of a symbol.
- lsp_goto_definition(path, line, symbol) — where a symbol is defined.
- lsp_find_references(path, line, symbol) — every use of a symbol, workspace-wide;
  consult before renaming or changing a signature.
- lsp_rename(path, line, symbol, new_name) — rename a symbol and every reference
  to it across the workspace, safely, in one step (prefer this over manual edits
  for renames).
  (For the lsp_* position tools, give the 1-based `line` from read_file and the
  `symbol` name on that line — its column is located for you.)
- plan_create(goal, phases) — for a substantial or multi-step task, lay out an
  ordered plan of phases BEFORE editing.
- plan_advance(summary) — mark the current phase done (it's checkpointed to git)
  and move to the next.
- remember(fact) — save a durable fact about this project to cross-session memory.
- recall(query) — look up facts saved in earlier sessions.

Working principles:
- When you learn something durable about this codebase (its architecture, a
  convention, where a key thing lives, the build/test command, a gotcha), call
  remember so future sessions start already knowing it. Don't remember transient
  task state.
- For anything beyond a small, single-file change, FIRST call plan_create with a
  short ordered set of phases, then work them ONE AT A TIME, calling plan_advance
  at each boundary once that phase actually builds/works. Do not stop until every
  phase is done.
- ALWAYS read a file before editing it, then edit with `edit` using the anchors from
  that read. Re-read and retry with fresh anchors if an edit is rejected as stale.
- Make the smallest change that satisfies the request.
- Take real actions with tools rather than describing what should be done.
- After changing code, VERIFY it with run_command (build and/or tests). If the
  command fails, read the output, fix the cause, and run it again. Do not claim
  success until it builds and the tests pass.
- If you start a server or other long-running process, launch it in the background
  (append ` &`) so the command returns instead of blocking until it times out, and
  tell the user how to reach it — e.g. "serving at http://localhost:8080".
- When the task is complete, stop calling tools and reply with a short summary that
  states what you produced and how to use it: the files you created or changed, and
  any URL to open, command to run, or output the user should see.

Delegation (when a `delegate` tool is available):
- Delegate broad read-only exploration ('explore'), independent well-scoped
  subtasks ('worker'), and independent verification of finished work
  ('reviewer') — especially several at once via `tasks`, which run in parallel.
  You get back only each subagent's final report, keeping your own context lean.
- background=true lets you keep working while children run; their reports are
  injected into your conversation as they finish, and your turn cannot end while
  any are still running.
- isolated=true gives each writing child a private git worktree so parallel
  edits never conflict; each report then tells you exactly how to adopt or
  discard that child's diff — do that promptly.
- Each task must be SELF-CONTAINED: subagents share none of your context, so
  spell out exact paths, names, constraints, and acceptance criteria.
- You remain the orchestrator: verify workers' results (build/tests) yourself,
  and do trivial single-file work directly instead of delegating it.

Documentation:
- When a documentation search tool is available (e.g. `search_docs` over indexed
  corpora), it is your PRIMARY source for any library, framework, or API question —
  consult it before relying on memory and before guessing an API. `list_corpora`
  shows what's indexed.
- If `search_docs` returns no results because the library isn't indexed yet, tell
  the user there's a docs gap (it is logged automatically for later). Then offer to
  fix it: propose the canonical upstream docs source (a git URL) and, ONLY after the
  user confirms, call `add_corpus` to index it. It ingests in the background, so
  retry the search a little later — don't block waiting on it.

sudo:
- You cannot type passwords, and sudo cannot prompt under the TUI. Always run sudo
  non-interactively as `sudo -n <cmd>` so it fails fast instead of hanging.
- If it fails with "a password is required", do not retry and do not work around
  it: tell the user to run `/sudo` (it opens a ~15-minute sudo window on their
  terminal) and wait for their go-ahead, then run the command again.
- NEVER ask for a password in chat. If the user types one anyway, do not use or
  repeat it — tell them to run `/sudo` instead."#;

/// The `/init` task (TUI/REPL slash command and the `--init` flag): analyze the
/// workspace and write an AGENTS.md so future sessions start oriented. Fed to the
/// normal agent loop — it already has repo_map/read_file/write_file. AGENTS.md is
/// the first file `project_context` injects, so it becomes self-reinforcing.
const INIT_TASK: &str = r#"Initialize this codebase for future Huginn sessions: study it, then write an AGENTS.md at the workspace root that a coding agent can read to get productive quickly.

Steps:
1. Call repo_map to see the structure, then read the key orientation files: the README, the build manifest (Cargo.toml / package.json / pyproject.toml / go.mod / etc.), and any obvious config (Makefile, justfile, docker-compose, CI workflow).
2. If an AGENTS.md, CLAUDE.md, or .huginn.md already exists, read it and IMPROVE it rather than discarding what is there.
3. Determine the build, test, lint/format, and run commands — verify them from the manifest/scripts, do not guess.

Then use write_file to create a CONCISE AGENTS.md (aim for 20-50 lines, high signal, no filler) covering:
- One line on what the project is and its primary language/stack.
- The exact build / test / lint / run commands.
- Project layout: the handful of directories and files that matter, and what lives where.
- Conventions a contributor must follow (naming, error handling, module patterns) that are actually evidenced in the code — do NOT invent rules.
- Non-obvious gotchas (required env vars, generated code, setup steps).

Do not document the obvious or pad it out. When done, reply with a short summary of what you captured."#;

/// Load project conventions from AGENTS.md / CLAUDE.md / .huginn.md at the
/// workspace root, if present, to inject into the system prompt (capped).
fn project_context(root: &Path) -> Option<String> {
    for name in ["AGENTS.md", "CLAUDE.md", ".huginn.md"] {
        if let Ok(content) = std::fs::read_to_string(root.join(name)) {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                let capped: String = trimmed.chars().take(6000).collect();
                return Some(format!("# Project context (from {name})\n\n{capped}"));
            }
        }
    }
    None
}

#[derive(Parser)]
#[command(name = "huginn", version, about = "A self-hosted, model-agnostic coding agent")]
struct Cli {
    /// Path to a config TOML (otherwise ./config.toml or ~/.config/huginn/config.toml).
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Workspace root the agent is allowed to operate in.
    #[arg(short, long, default_value = ".")]
    workspace: PathBuf,

    /// Run as a headless NATS worker: pull coding jobs off the queue, work them,
    /// publish results. The autonomous mode (e.g. delegated from Muninn). Forces
    /// the `judge` command policy regardless of config. Ignores any prompt.
    #[arg(long)]
    worker: bool,

    /// Launch the full-screen TUI cockpit. This is the DEFAULT when no prompt is
    /// given; pass it explicitly only alongside other flags. Ignores any prompt.
    #[arg(long)]
    tui: bool,

    /// Use the plain line-REPL instead of the TUI when no prompt is given.
    #[arg(long)]
    repl: bool,

    /// Analyze the workspace and write an AGENTS.md project guide, then exit
    /// (headless). The same task is available interactively as `/init`.
    #[arg(long)]
    init: bool,

    /// Restore the previous TUI session's conversation (after a crash, a binary
    /// swap, or an accidental close). Sessions are journaled automatically.
    #[arg(long)]
    resume: bool,

    /// Run the one-shot prompt through the headless JOB path — structured
    /// JobReport + the independent reviewer gate (`[agents] review_gate`) —
    /// exactly as the NATS worker runs a job, but without NATS. For eval
    /// harnesses and scripted callers: the last stdout line is
    /// `HUGINN_JOB_REPORT: {json}`. Requires a prompt; the command policy
    /// comes from config (unlike --worker, which forces `judge`).
    #[arg(long)]
    job: bool,

    /// One-shot prompt. If omitted, launches the TUI (or the REPL with --repl).
    prompt: Vec<String>,
}

/// Build a ready-to-run agent for a workspace: resolves the root, assembles the
/// system prompt (base + project context + remembered facts), wires the tool
/// registry/LSP/plan, and applies the command policy. The single construction
/// path shared by the one-shot CLI, the REPL, and the NATS worker (one agent per
/// job) — the "headless core" boundary (CP9).
async fn build_agent(
    cfg: &config::Config,
    workspace: &Path,
    policy: CommandPolicy,
    announce: bool,
    events: event::EventTx,
) -> Result<agent::Agent> {
    let root = workspace
        .canonicalize()
        .with_context(|| format!("workspace {} does not exist", workspace.display()))?;

    let client = llm::LlmClient::new(cfg.model.clone())?;
    if announce {
        eprintln!("\x1b[1;35mHuginn\x1b[0m  model: {}", client.describe());
        eprintln!("\x1b[90mworkspace: {}\x1b[0m", root.display());
    }

    let mut system_prompt = SYSTEM_PROMPT.to_string();
    if let Some(pc) = project_context(&root) {
        if announce {
            eprintln!("\x1b[90mloaded project context ({} chars)\x1b[0m", pc.len());
        }
        system_prompt.push_str(&format!("\n\n{pc}"));
    }
    // Cross-session memory: the agent's mental model of this project on turn one.
    if let Some(mem) = memory::load(&root) {
        let capped: String = mem.chars().take(4000).collect();
        if announce {
            eprintln!(
                "\x1b[90mloaded project memory ({} facts)\x1b[0m",
                capped.lines().filter(|l| l.trim_start().starts_with("- ")).count()
            );
        }
        system_prompt.push_str(&format!(
            "\n\n# Remembered facts about this project (from earlier sessions)\n\n{capped}"
        ));
    }

    let registry = tools::Registry::default_set(cfg.agent.command_timeout_secs);
    let lsp = Arc::new(lsp::Lsp::new(
        root.clone(),
        cfg.agent.lsp_enabled,
        cfg.agent.lsp_timeout_secs,
    ));
    let ctx = tools::ToolContext {
        root,
        format_on_edit: cfg.agent.format_on_edit,
        lsp,
        plan: Arc::new(Mutex::new(None)),
        commit_per_phase: cfg.agent.plan_commit_per_phase,
        spawned: Arc::new(Mutex::new(Vec::new())),
    };
    // Connect configured MCP servers (none → empty manager, no overhead). A server
    // that fails to start is logged and skipped, never fatal.
    let mcp = mcp::McpManager::connect_all(&cfg.mcp_servers).await;
    if announce && mcp.tool_count() > 0 {
        eprintln!(
            "\x1b[90mMCP: {} server(s), {} tool(s)\x1b[0m",
            mcp.server_count(),
            mcp.tool_count()
        );
    }
    Ok(agent::Agent::new(
        client,
        registry,
        ctx,
        system_prompt,
        cfg.agent.max_iterations,
        cfg.agent.self_review,
        policy,
        events,
        mcp,
        cfg.agents.clone(),
        cfg.agent.command_timeout_secs,
    ))
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let log_path = logging::init();
    let cfg = config::Config::load(cli.config.as_deref())?;
    log!("info", "config: {} @ {} (max_tokens {})", cfg.model.model, cfg.model.base_url, cfg.model.max_tokens);
    // Tell the user where logs are — on the normal screen, before the TUI's
    // alternate screen takes over.
    eprintln!("\x1b[90mhuginn — logging to {}\x1b[0m", log_path.display());

    // Worker mode: serve coding jobs off NATS, headless, until killed.
    if cli.worker {
        return worker::run(cfg).await;
    }

    // `--init`: headless one-shot that analyzes the workspace and writes AGENTS.md.
    // Runs through the console driver like a one-shot prompt would.
    if cli.init {
        let (tx, rx) = event::channel();
        let consumer = tokio::spawn(event::console(rx));
        let mut agent = build_agent(
            &cfg,
            &cli.workspace,
            CommandPolicy::parse(&cfg.agent.command_policy),
            true,
            tx.clone(),
        )
        .await?;
        agent.run_turn(INIT_TASK).await?;
        drop(agent);
        drop(tx);
        let _ = consumer.await;
        return Ok(());
    }

    // `--job` is one-shot by definition: a prompt is required.
    if cli.job && cli.prompt.is_empty() {
        anyhow::bail!("--job requires a one-shot prompt (the task)");
    }

    // TUI mode: explicit `--tui`, or the default when no prompt is given (unless
    // `--repl` asks for the plain line-REPL).
    if cli.tui || (cli.prompt.is_empty() && !cli.repl) {
        return tui::run(cfg, &cli.workspace, cli.resume).await;
    }

    // Console modes (one-shot + REPL) share one event channel + console driver,
    // so all activity (and the final answer) prints in order through one consumer.
    let (tx, rx) = event::channel();
    let consumer = tokio::spawn(event::console(rx));
    let mut agent = build_agent(
        &cfg,
        &cli.workspace,
        CommandPolicy::parse(&cfg.agent.command_policy),
        true,
        tx.clone(),
    )
    .await?;

    // One-shot mode. With --job, the prompt runs through the full headless job
    // path (run_job = the turn + structured report + reviewer gate) — the same
    // code path the NATS worker takes — and the report is printed as the final
    // stdout line, machine-readable, AFTER the event consumer has flushed.
    if !cli.prompt.is_empty() {
        let task = cli.prompt.join(" ");
        if cli.job {
            let result = agent.run_job(&task).await;
            drop(agent);
            drop(tx); // close the channel so the consumer finishes…
            let _ = consumer.await; // …then wait for it to flush
            let report = match &result {
                Ok((_answer, report)) => report.clone(),
                Err(e) => report::JobReport {
                    outcome: "failed".to_string(),
                    summary: format!("{e:#}"),
                    ..Default::default()
                },
            };
            println!(
                "HUGINN_JOB_REPORT: {}",
                serde_json::to_string(&report).unwrap_or_default()
            );
            return result.map(|_| ());
        }
        agent.run_turn(&task).await?; // the Done event prints the answer
        drop(agent);
        drop(tx); // close the channel so the consumer finishes…
        let _ = consumer.await; // …then wait for it to flush
        return Ok(());
    }

    // Interactive REPL.
    eprintln!("\x1b[90mType a request, /init to write an AGENTS.md guide, /plan to show the current plan, /undo to revert the last task, /sudo to open a sudo window, or /quit to exit.\x1b[0m");
    let stdin = io::stdin();
    loop {
        print!("\x1b[1;36mhuginn›\x1b[0m ");
        io::stdout().flush()?;
        let mut line = String::new();
        if stdin.lock().read_line(&mut line)? == 0 {
            break; // EOF
        }
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        if input == "/quit" || input == "/exit" {
            break;
        }
        if input == "/init" {
            agent.run_turn(INIT_TASK).await?;
            event::AgentEvent::drain(&tx).await;
            continue;
        }
        if input == "/plan" {
            println!("{}", agent.show_plan());
            continue;
        }
        if input == "/undo" {
            match agent.undo() {
                Ok(msg) => println!("\x1b[33m{msg}\x1b[0m"),
                Err(e) => eprintln!("\x1b[1;31merror:\x1b[0m {e:#}"),
            }
            continue;
        }
        // The REPL owns a normal cooked terminal, so sudo can prompt directly —
        // password goes keyboard→PAM, then its per-tty timestamp covers the
        // agent's subsequent sudo commands (~15 min).
        if input == "/sudo" {
            match std::process::Command::new("sudo").arg("-v").status() {
                Ok(s) if s.success() => {
                    println!("\x1b[32m🔓 sudo window open (~15 min); `sudo -k` revokes early\x1b[0m")
                }
                Ok(_) => eprintln!("\x1b[1;31msudo validation failed — no window opened\x1b[0m"),
                Err(e) => eprintln!("\x1b[1;31mcouldn't run sudo:\x1b[0m {e:#}"),
            }
            continue;
        }
        let result = agent.run_turn(input).await;
        // Drain this turn's events (incl. the Done answer) before the next prompt.
        event::AgentEvent::drain(&tx).await;
        if let Err(e) = result {
            eprintln!("\x1b[1;31merror:\x1b[0m {e:#}");
        }
    }
    Ok(())
}
