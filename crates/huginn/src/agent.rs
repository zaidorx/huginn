//! The agent loop: chat → tool calls → execute → feed results back → repeat,
//! until the model answers without calling a tool (or we hit the iteration cap).

use crate::config::AgentsConfig;
use crate::event::{AgentEvent, Decision, EventTx};
use crate::llm::{ContextOverflow, LlmClient, Message, StreamSink, ToolCall};
use crate::mcp::McpManager;
use crate::policy::{self, Classification, CommandPolicy};
use crate::review;
use crate::tools::{Registry, ToolContext};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

/// How many times, per turn, the harness will push a model that stopped early
/// back to an unfinished plan before giving up and returning its answer.
const MAX_PLAN_NUDGES: usize = 3;
/// How many self-review→auto-fix cycles to run before surfacing remaining issues.
const MAX_REVIEW_ROUNDS: usize = 2;
/// Abort a turn if the *same* tool call fails this many times in a row — a wedged
/// model repeating a broken approach. The real safety net once iterations are high
/// or unlimited (a blunt iteration cap can't tell progress from a loop).
const MAX_IDENTICAL_FAILURES: usize = 5;
/// Cap on the diff size (bytes) handed to the critic.
const REVIEW_DIFF_CAP: usize = 16_000;

/// Outcome of the self-review gate when the model thinks it's finished.
enum ReviewOutcome {
    /// Feed this message back and keep working (blocking findings to fix).
    Continue(String),
    /// Finish; append this verdict suffix to the answer.
    Done(String),
}

/// Bridges the LLM client's streaming callbacks to [`AgentEvent`]s: `start` maps to
/// [`AgentEvent::StreamStart`] (the TUI begins/resets a live message), `delta` to
/// [`AgentEvent::StreamDelta`]. Best-effort — a dropped receiver is fine.
struct EventStreamSink {
    tx: EventTx,
}

impl StreamSink for EventStreamSink {
    fn start(&mut self) {
        let _ = self.tx.send(AgentEvent::StreamStart);
    }
    fn delta(&mut self, text: &str) {
        let _ = self.tx.send(AgentEvent::StreamDelta(text.to_string()));
    }
}

pub struct Agent {
    client: Arc<LlmClient>,
    registry: Registry,
    ctx: ToolContext,
    max_iterations: usize,
    messages: Vec<Message>,
    /// Snapshot taken at the start of the most recent task, for `/undo`.
    last_checkpoint: Option<String>,
    /// Plan-completion nudges issued this turn (reset each turn).
    plan_nudges: usize,
    /// Whether to run the self-review critic gate at end of turn.
    self_review: bool,
    /// Self-review auto-fix cycles spent this turn (reset each turn).
    review_rounds: usize,
    /// Safety policy gating run_command (deterministic classify + ask/judge/…).
    command_policy: CommandPolicy,
    /// The current turn's user request — context for the command judge.
    current_task: String,
    /// Sink for activity events (consumed by the console driver or the TUI).
    events: EventTx,
    /// External MCP servers whose tools augment the native registry (may be empty).
    mcp: Arc<McpManager>,
    /// Exact commands the user approved with "all session" — checked before
    /// prompting so an identical command isn't asked about twice (Ask policy).
    session_allow: Mutex<HashSet<String>>,
    /// Mid-task steering: the TUI sends user messages here while a turn runs; the
    /// loop folds them into the conversation at the next model step. `None` outside
    /// the TUI (one-shot/REPL/worker don't steer).
    steer_rx: Option<mpsc::UnboundedReceiver<String>>,
    /// Multi-agent delegation settings (docs/DESIGN-multiagent.md).
    agents_cfg: AgentsConfig,
    /// Optional cheaper client for `explore` children (config `agents.explore_model`).
    explore_client: Option<Arc<LlmClient>>,
    /// run_command timeout, kept so child registries can be rebuilt per kind.
    command_timeout_secs: u64,
    /// 0 = top-level agent (may delegate); 1 = a child (never delegates).
    depth: u8,
    /// Message journal (worker jobs, TUI sessions): every message is appended as
    /// it enters history, so a killed Huginn resumes instead of losing the work.
    journal: Option<crate::journal::Journal>,
    /// Concurrency gate shared by ALL delegate paths (sync + background) — the
    /// llama-server slot budget is global, not per-call.
    delegate_sem: Arc<tokio::sync::Semaphore>,
    /// Background-delegate state: finished children park their reports here and
    /// the run loop folds them in / refuses to finish while any are in flight.
    bg: BgDelegates,
}

/// Shared state between a parent agent and its background delegate tasks.
#[derive(Clone)]
struct BgDelegates {
    results: Arc<Mutex<Vec<String>>>,
    inflight: Arc<std::sync::atomic::AtomicUsize>,
    notify: Arc<tokio::sync::Notify>,
}

impl Default for BgDelegates {
    fn default() -> Self {
        Self {
            results: Arc::new(Mutex::new(Vec::new())),
            inflight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

/// Distinguishes concurrent isolated worktrees across delegate calls.
static WORKTREE_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

impl Agent {
    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        client: LlmClient,
        registry: Registry,
        ctx: ToolContext,
        system_prompt: impl Into<String>,
        max_iterations: usize,
        self_review: bool,
        command_policy: CommandPolicy,
        events: EventTx,
        mcp: McpManager,
        agents_cfg: AgentsConfig,
        command_timeout_secs: u64,
    ) -> Self {
        // A misconfigured explore_model shouldn't kill startup — children just
        // inherit the parent's client instead.
        let explore_client = agents_cfg
            .explore_model
            .clone()
            .and_then(|m| LlmClient::new(m).ok())
            .map(Arc::new);
        Self {
            client: Arc::new(client),
            registry,
            ctx,
            max_iterations,
            messages: vec![Message::system(system_prompt)],
            last_checkpoint: None,
            plan_nudges: 0,
            self_review,
            review_rounds: 0,
            command_policy,
            current_task: String::new(),
            events,
            mcp: Arc::new(mcp),
            session_allow: Mutex::new(HashSet::new()),
            steer_rx: None,
            delegate_sem: Arc::new(tokio::sync::Semaphore::new(
                agents_cfg.max_concurrent.max(1),
            )),
            agents_cfg,
            explore_client,
            command_timeout_secs,
            depth: 0,
            journal: None,
            bg: BgDelegates::default(),
        }
    }

    /// Attach a journal. `write_existing` backfills messages already in the
    /// conversation (a fresh journal needs the system prompt etc.); a resumed
    /// journal already holds them on disk.
    pub fn attach_journal(&mut self, mut j: crate::journal::Journal, write_existing: bool) {
        if write_existing {
            for m in &self.messages {
                j.append(m);
            }
        }
        self.journal = Some(j);
    }

    /// Detach and return the journal (so the caller can `finish()` it).
    pub fn take_journal(&mut self) -> Option<crate::journal::Journal> {
        self.journal.take()
    }

    /// Replace the conversation with one reloaded from a journal (resume path).
    /// No-op on an empty load so a fresh agent keeps its system prompt.
    pub fn restore_messages(&mut self, messages: Vec<Message>) {
        if !messages.is_empty() {
            self.messages = messages;
        }
    }


    /// Wire up a steering channel and return the sender for the frontend to keep.
    /// Messages sent while a turn is running are folded into the conversation at
    /// the next model step (see [`drain_steering`]). Called once, by the TUI.
    pub fn attach_steering(&mut self) -> mpsc::UnboundedSender<String> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.steer_rx = Some(rx);
        tx
    }

    /// Drain any pending mid-task steering messages into the conversation as user
    /// turns. Returns true if at least one was injected. No-op when no steering
    /// channel is attached (every non-TUI mode).
    fn drain_steering(&mut self) -> bool {
        let mut msgs = Vec::new();
        if let Some(rx) = &mut self.steer_rx {
            while let Ok(m) = rx.try_recv() {
                let m = m.trim().to_string();
                if !m.is_empty() {
                    msgs.push(m);
                }
            }
        }
        let injected = !msgs.is_empty();
        for m in msgs {
            crate::log!("info", "steering injected: {}", truncate(&m, 200));
            self.emit(AgentEvent::Notice(format!(
                "↺ steering folded in: {}",
                truncate(&m, 120)
            )));
            self.push_msg(Message::user(format!(
                "[steering — the user sent this mid-task; adjust course accordingly]: {m}"
            )));
        }
        injected
    }

    /// Emit an activity event to the frontend (best-effort; a dropped receiver
    /// just means no one is listening).
    fn emit(&self, ev: AgentEvent) {
        let _ = self.events.send(ev);
    }

    /// Append a message to the conversation — the single funnel through which
    /// every message enters history, so the journal (when attached) sees all of
    /// them and a resumed session reconstructs the exact same conversation.
    fn push_msg(&mut self, m: Message) {
        if let Some(j) = &mut self.journal {
            j.append(&m);
        }
        self.messages.push(m);
    }

    /// Iteration budget exhausted: force a final no-tools summary instead of
    /// erroring out. A headless caller (worker job, delegate parent) gets an
    /// honest "here's where things stand" answer it can act on; an error would
    /// throw away everything the agent learned.
    async fn forced_converge(&mut self) -> Result<String> {
        self.emit(AgentEvent::Notice(format!(
            "⏳ iteration budget ({}) exhausted — forcing a final summary",
            self.max_iterations
        )));
        crate::log!("warn", "iteration budget {} exhausted; forcing summary", self.max_iterations);
        self.push_msg(Message::user(
            "[budget] The iteration budget for this task is exhausted. STOP using tools. \
             Reply now with a final report of the current state: what was completed and \
             verified, what remains unfinished, the exact files touched, and what a \
             follow-up should do. If the work is incomplete, say so plainly — do not \
             claim success.",
        ));
        let resp = self
            .client
            .chat(&self.messages, Vec::new())
            .await
            .context("final summary call after budget exhaustion")?;
        let answer = format!(
            "⚠ stopped at the iteration budget ({}) — work may be incomplete.\n\n{}",
            self.max_iterations,
            resp.content.clone().unwrap_or_default()
        );
        self.push_msg(resp);
        self.emit(AgentEvent::Done(answer.clone()));
        Ok(answer)
    }

    /// The process groups of commands that backgrounded a long-lived process,
    /// shared so the frontend can reap them on exit (see [`ToolContext::spawned`]).
    pub fn spawned_groups(&self) -> std::sync::Arc<std::sync::Mutex<Vec<u32>>> {
        self.ctx.spawned.clone()
    }

    /// Repair the conversation if a previous turn was interrupted mid-flight: an
    /// assistant message that issued tool calls MUST be followed by a tool result
    /// for each call, or the server 500s when it re-templates the history. A
    /// cancelled turn can leave some (or all) of those results missing, so we
    /// backfill synthetic "interrupted" results for any unanswered call.
    fn sanitize_history(&mut self) {
        let Some(idx) = self.messages.iter().rposition(|m| {
            m.role == "assistant" && m.tool_calls.as_ref().is_some_and(|t| !t.is_empty())
        }) else {
            return;
        };
        let calls: Vec<ToolCall> = self.messages[idx].tool_calls.clone().unwrap_or_default();
        let answered: HashSet<String> = self.messages[idx + 1..]
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| m.tool_call_id.clone())
            .collect();
        let missing: Vec<ToolCall> = calls
            .into_iter()
            .filter(|c| !answered.contains(&c.id))
            .collect();
        if missing.is_empty() {
            return;
        }
        crate::log!("info", "sanitizing {} unanswered tool call(s) from an interrupted turn", missing.len());
        for c in missing {
            self.push_msg(Message::tool_result(
                c.id,
                c.function.name,
                "[interrupted by the user before this tool produced a result]".to_string(),
            ));
        }
    }

    /// Run one user turn to completion. Conversation state persists across turns.
    pub async fn run_turn(&mut self, user_input: &str) -> Result<String> {
        // Repair any dangling tool calls left by a previous interrupted turn.
        self.sanitize_history();
        // Snapshot the workspace before this task so it can be undone.
        self.last_checkpoint = crate::git::snapshot(&self.ctx.root);
        self.plan_nudges = 0;
        self.review_rounds = 0;
        self.current_task = user_input.to_string();
        self.push_msg(Message::user(user_input));
        crate::log!("info", "turn start: {}", truncate(user_input, 200));
        self.run_loop().await
    }

    /// Continue an interrupted turn reloaded from a journal: the conversation is
    /// already restored (see [`restore_messages`]) — repair dangling tool calls,
    /// tell the model what happened, and re-enter the loop. `checkpoint` is the
    /// snapshot from the ORIGINAL start of the job, so undo/review diffs cover
    /// the whole job rather than just this attempt.
    pub async fn resume_turn(&mut self, task: &str, checkpoint: Option<String>) -> Result<String> {
        self.sanitize_history();
        self.last_checkpoint = checkpoint.or_else(|| crate::git::snapshot(&self.ctx.root));
        self.plan_nudges = 0;
        self.review_rounds = 0;
        self.current_task = task.to_string();
        self.push_msg(Message::user(
            "[resume] Huginn was restarted mid-task (the previous process ended); the \
             conversation above is the full prior state. Re-check anything that was in \
             flight (a command may or may not have completed), then continue the task \
             from where it stopped.",
        ));
        crate::log!("info", "turn RESUME: {}", truncate(task, 200));
        self.run_loop().await
    }

    /// Type-erased [`run_turn`], for awaiting a CHILD's turn from inside the
    /// parent's own turn: boxing here cuts the otherwise-infinite recursive
    /// future type (run_turn ⊃ run_delegate ⊃ child.run_turn ⊃ …), which the
    /// Send-auto-trait solver cannot resolve when the child is tokio::spawn-ed.
    fn run_turn_dyn<'a>(
        &'a mut self,
        input: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(self.run_turn(input))
    }

    /// The chat → tools → results loop shared by fresh and resumed turns.
    async fn run_loop(&mut self) -> Result<String> {
        // `max_iterations == 0` → unlimited; otherwise it's a soft budget: a
        // countdown warning lands at ~70% so the model converges instead of
        // exploring, and exhaustion forces a final no-tools summary rather than
        // an error — headless callers get an honest partial report, not a crash.
        // The stuck-loop breaker below still stops genuinely wedged runs.
        let mut iter = 0usize;
        let warn_at = if self.max_iterations == 0 {
            usize::MAX
        } else {
            (self.max_iterations * 7 / 10).max(1)
        };
        let mut last_fail: Option<String> = None;
        let mut fail_streak = 0usize;
        loop {
            iter += 1;
            if self.max_iterations != 0 && iter > self.max_iterations {
                return self.forced_converge().await;
            }
            if iter == warn_at && self.max_iterations != 0 {
                let left = self.max_iterations - iter + 1;
                self.emit(AgentEvent::Notice(format!(
                    "⏳ budget: {left} of {} iterations left — steering to converge",
                    self.max_iterations
                )));
                self.push_msg(Message::user(format!(
                    "[budget] You have used {} of {} tool iterations; only {left} remain. \
                     Converge NOW: finish and verify the core ask, skip nice-to-haves, and \
                     if the task cannot be completed in the remaining budget, stop early \
                     and report honestly what is done and what remains.",
                    iter - 1,
                    self.max_iterations
                )));
            }
            // Fold in any mid-task steering the user sent during the previous step,
            // and any background-delegate reports that finished, before asking the
            // model what to do next.
            self.drain_steering();
            self.drain_bg();
            let assistant = self.chat_recovering().await?;
            crate::log!(
                "debug",
                "assistant: {} chars content, {} tool call(s)",
                assistant.content.as_deref().map(str::len).unwrap_or(0),
                assistant.tool_calls.as_ref().map(Vec::len).unwrap_or(0)
            );
            // If the model streamed any text (a preamble before tool calls, or the
            // final answer), close out the live message in the frontend.
            if assistant.content.as_deref().is_some_and(|c| !c.is_empty()) {
                self.emit(AgentEvent::StreamEnd);
            }
            let tool_calls = assistant.tool_calls.clone();
            // Store a history copy with any unparseable tool-call arguments repaired
            // to "{}". A truncated tool call (the output hit the token cap mid-value)
            // otherwise poisons the conversation: the server re-templates the history
            // each turn and 500s when a tool call's arguments aren't valid JSON.
            let mut for_history = assistant.clone();
            repair_truncated_tool_args(&mut for_history);
            self.push_msg(for_history);

            let calls = match tool_calls {
                Some(c) if !c.is_empty() => c,
                _ => {
                    // A steering message that landed during the model's final call
                    // should pre-empt finishing — fold it in and keep working.
                    if self.drain_steering() {
                        continue;
                    }
                    // Same for a finished background delegate's report.
                    if self.drain_bg() {
                        continue;
                    }
                    // The turn cannot end while background delegates are still
                    // running — their results would be lost. Park until one
                    // lands (the timeout re-checks; a notify can race the check).
                    if self.bg_inflight() > 0 {
                        self.emit(AgentEvent::Notice(format!(
                            "⧗ waiting for {} background delegate(s) to finish…",
                            self.bg_inflight()
                        )));
                        loop {
                            if self.drain_bg() {
                                break;
                            }
                            if self.bg_inflight() == 0 {
                                break;
                            }
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_millis(500),
                                self.bg.notify.notified(),
                            )
                            .await;
                        }
                        continue;
                    }
                    // The model thinks it's done — but if a plan is still in
                    // flight, push it to finish the remaining phases.
                    if let Some(nudge) = self.pending_plan_nudge() {
                        self.emit(AgentEvent::Notice("↺ plan incomplete — continuing".into()));
                        self.push_msg(Message::user(nudge));
                        continue;
                    }
                    // Self-review gate: critique the diff, auto-fix blockers.
                    match self.review_gate().await? {
                        ReviewOutcome::Continue(feedback) => {
                            self.push_msg(Message::user(feedback));
                            continue;
                        }
                        ReviewOutcome::Done(verdict) => {
                            let mut answer = assistant.content.unwrap_or_default();
                            answer.push_str(&verdict);
                            self.emit(AgentEvent::Done(answer.clone()));
                            return Ok(answer);
                        }
                    }
                }
            };

            for call in calls {
                // Empty args = a no-arg call ("{}"); a non-empty body that won't
                // parse means the model's output was cut off at the token limit.
                let raw = call.function.arguments.trim();
                let parse = if raw.is_empty() {
                    Ok(Value::Object(Default::default()))
                } else {
                    serde_json::from_str::<Value>(raw)
                };
                let args = parse.as_ref().ok().cloned().unwrap_or(Value::Null);
                self.emit(AgentEvent::ToolStart {
                    name: call.function.name.clone(),
                    args: summarize_args(&args),
                });
                // run_command passes through the safety policy first.
                crate::log!("info", "tool: {}({})", call.function.name, summarize_args(&args));
                let result = if let Err(e) = &parse {
                    crate::log!(
                        "warn",
                        "tool `{}` args not valid JSON ({} bytes): {e}",
                        call.function.name,
                        raw.len()
                    );
                    format!(
                        "ERROR: the arguments to `{}` were not valid JSON — the model's \
                         output was almost certainly truncated at the token limit while \
                         emitting a large value. Retry with smaller content: write the \
                         file in smaller pieces, or use the `edit` tool for incremental \
                         changes.",
                        call.function.name
                    )
                } else if call.function.name == "run_command" {
                    let command = args.get("command").and_then(Value::as_str).unwrap_or("").to_string();
                    match self.authorize_command(&command).await {
                        Ok(()) => match self.registry.dispatch(&call.function.name, &args, &self.ctx) {
                            Ok(r) => r,
                            Err(e) => format!("ERROR: {e:#}"),
                        },
                        Err(reason) => format!("BLOCKED: {reason}"),
                    }
                } else if call.function.name == "delegate" {
                    // Subagent dispatch — handled here (not the registry) because it
                    // needs the Agent's client/MCP/policy. Children never get the
                    // delegate def, but a model could still hallucinate the call.
                    if self.depth == 0 && self.agents_cfg.enabled {
                        self.run_delegate(&args).await
                    } else {
                        "ERROR: delegation is not available here (subagents cannot \
                         delegate — finish the task yourself)"
                            .to_string()
                    }
                } else if self.registry.has(&call.function.name) {
                    match self.registry.dispatch(&call.function.name, &args, &self.ctx) {
                        Ok(r) => r,
                        Err(e) => format!("ERROR: {e:#}"),
                    }
                } else if self.mcp.has_tool(&call.function.name) {
                    // MCP tool — async, trust-by-config. The raw JSON args go straight
                    // to the server (which validates against its own input schema).
                    match self.mcp.execute(&call.function.name, raw).await {
                        Ok(r) => r,
                        Err(e) => format!("ERROR: {e:#}"),
                    }
                } else {
                    format!("ERROR: unknown tool '{}'", call.function.name)
                };
                let ok = !(result.starts_with("ERROR:") || result.starts_with("BLOCKED:"));
                crate::log!(
                    if ok { "info" } else { "warn" },
                    "  ↳ {}: {}",
                    if ok { "ok" } else { "fail" },
                    truncate(result.lines().next().unwrap_or(""), 200)
                );
                // Stuck-loop breaker: the same call failing over and over (a model
                // insisting on a broken approach) is a wedge, not progress — stop
                // even when iterations are unlimited. Any success resets the streak.
                if ok {
                    fail_streak = 0;
                    last_fail = None;
                } else {
                    let sig = format!("{}|{}", call.function.name, truncate(raw, 500));
                    if last_fail.as_deref() == Some(sig.as_str()) {
                        fail_streak += 1;
                    } else {
                        fail_streak = 1;
                        last_fail = Some(sig);
                    }
                    if fail_streak >= MAX_IDENTICAL_FAILURES {
                        bail!(
                            "stopping: `{}` failed {fail_streak}× in a row with identical \
                             arguments — the agent is stuck (last error: {})",
                            call.function.name,
                            truncate(result.lines().next().unwrap_or(""), 160)
                        );
                    }
                }
                // Rich visualizations: show the plan ticking off, and the actual
                // code a write/edit changed — before the result line.
                if ok {
                    if call.function.name.starts_with("plan_") {
                        let rendered = self
                            .ctx
                            .plan
                            .lock()
                            .unwrap()
                            .as_ref()
                            .map(|p| p.render_markdown());
                        if let Some(md) = rendered {
                            self.emit(AgentEvent::Plan(md));
                        }
                    } else if let Some((path, removed, added)) =
                        edit_fragment(&call.function.name, &args)
                    {
                        self.emit(AgentEvent::Diff { path, removed, added });
                    }
                    // Shout about things the user likely needs to act on — a served
                    // URL to open, a process now running detached — so a backgrounded
                    // server isn't silently invisible behind a "(no output)" line.
                    for h in action_highlights(&call.function.name, &args, &result) {
                        self.emit(AgentEvent::Highlight(h));
                    }
                    // Docs-MCP gap: search_docs found nothing → the library isn't
                    // indexed. Log it (a wishlist of docs to add) and surface it, so
                    // the model can offer to ingest the source (add_corpus).
                    if call.function.name == "search_docs" && result.contains("(no results)") {
                        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                        log_doc_gap(query);
                        self.emit(AgentEvent::Highlight(format!(
                            "📭 no indexed docs for: {} — logged as a gap (offer to index its source via add_corpus)",
                            truncate(query, 80)
                        )));
                    }
                }
                self.emit(AgentEvent::ToolEnd {
                    ok,
                    output: preview_output(&result),
                });
                self.push_msg(Message::tool_result(
                    call.id,
                    call.function.name,
                    result,
                ));
            }
        }
    }

    /// Call the model for the main loop, recovering from a blown context window:
    /// on a [`ContextOverflow`] error we compact the conversation (dropping the
    /// oldest tool exchange) and retry, repeating until it fits or there is nothing
    /// left to safely drop. Transient API failures are already retried inside the
    /// client; this layer adds the one thing only the agent can do — shed history.
    async fn chat_recovering(&mut self) -> Result<Message> {
        let mut defs = self.registry.defs();
        defs.extend(self.mcp.tool_definitions()); // MCP tools alongside native ones
        if self.depth == 0 && self.agents_cfg.enabled {
            defs.push(self.delegate_def()); // top level only — children can't delegate
        }
        let mut sink = EventStreamSink { tx: self.events.clone() };
        loop {
            match self
                .client
                .chat_streaming(&self.messages, defs.clone(), &mut sink)
                .await
            {
                Ok(msg) => return Ok(msg),
                Err(e) => {
                    if e.downcast_ref::<ContextOverflow>().is_none() {
                        return Err(e);
                    }
                    let dropped = self.compact_history();
                    if dropped == 0 {
                        return Err(e.context(
                            "context window exceeded and history cannot be compacted further",
                        ));
                    }
                    self.emit(AgentEvent::Notice(format!(
                        "⚠ context full — compacted {dropped} old message(s), retrying"
                    )));
                }
            }
        }
    }

    /// Drop the oldest droppable block of conversation to reclaim context.
    /// See [`compact_messages`]. Returns the number of messages removed.
    fn compact_history(&mut self) -> usize {
        compact_messages(&mut self.messages)
    }

    /// Restore the workspace to the checkpoint taken before the last task.
    pub fn undo(&self) -> Result<String> {
        match &self.last_checkpoint {
            Some(sha) => {
                crate::git::restore(&self.ctx.root, sha)?;
                let short = &sha[..sha.len().min(12)];
                Ok(format!(
                    "reverted tracked files to checkpoint {short} (any newly-created files are left in place)"
                ))
            }
            None => Ok(
                "no checkpoint to undo (workspace isn't a git repo, or no task has run yet)"
                    .to_string(),
            ),
        }
    }

    /// Elicit the end-of-job structured report (report.rs): a strict-JSON
    /// instruction, one retry on a parse failure. `None` when the model simply
    /// cannot produce JSON — callers fall back to wrapping the prose answer.
    pub async fn final_report(&mut self) -> Option<crate::report::JobReport> {
        for attempt in 0..2u8 {
            let prompt = if attempt == 0 {
                crate::report::report_prompt().to_string()
            } else {
                format!(
                    "That reply was not parseable JSON. Try again. {}",
                    crate::report::report_prompt()
                )
            };
            self.push_msg(Message::user(prompt));
            let resp = match self.client.chat(&self.messages, Vec::new()).await {
                Ok(r) => r,
                Err(e) => {
                    crate::log!("warn", "report elicitation failed: {e:#}");
                    return None;
                }
            };
            let text = resp.content.clone().unwrap_or_default();
            self.push_msg(resp);
            if let Some(r) = crate::report::extract_json::<crate::report::JobReport>(&text) {
                return Some(r.normalize());
            }
        }
        crate::log!("warn", "model could not produce a parseable job report");
        None
    }

    /// Run a complete HEADLESS job: the task, then a structured report, then —
    /// when the report claims success and files actually changed — an
    /// independent fresh-context reviewer verifies the diff and runs the checks
    /// itself. A rejection buys one repair round; a second rejection downgrades
    /// the outcome to "partial" with the unresolved issues attached. This is the
    /// trust boundary for work nobody watched happen.
    pub async fn run_job(&mut self, task: &str) -> Result<(String, crate::report::JobReport)> {
        let answer = self.run_turn(task).await?;
        self.job_epilogue(task, answer).await
    }

    /// [`run_job`] for a journal-resumed job (see [`resume_turn`]).
    pub async fn resume_job(
        &mut self,
        task: &str,
        checkpoint: Option<String>,
    ) -> Result<(String, crate::report::JobReport)> {
        let answer = self.resume_turn(task, checkpoint).await?;
        self.job_epilogue(task, answer).await
    }

    /// Shared job tail: elicit the report, then run the reviewer gate.
    async fn job_epilogue(
        &mut self,
        task: &str,
        mut answer: String,
    ) -> Result<(String, crate::report::JobReport)> {
        let mut report = match self.final_report().await {
            Some(r) => r,
            None => crate::report::JobReport::fallback(&answer, true),
        };
        if !self.agents_cfg.review_gate || !report.is_done() {
            return Ok((answer, report));
        }
        // Keep the ORIGINAL pre-job checkpoint across repair rounds so every
        // re-review diff covers the whole job, not just the last fix.
        let base = self.last_checkpoint.clone();
        for round in 0..2u8 {
            let diff = base
                .as_ref()
                .and_then(|b| crate::git::diff_since(&self.ctx.root, b, REVIEW_DIFF_CAP));
            let diff = match diff {
                Some(d) if !d.trim().is_empty() => d,
                // No file changes (or not a git workspace) → nothing reviewable.
                _ => break,
            };
            self.emit(AgentEvent::Review(format!(
                "⊖ independent review (round {})…",
                round + 1
            )));
            let verdict = match self.run_reviewer(task, &diff, &report).await {
                Some(v) => v,
                None => {
                    report
                        .verification
                        .push_str("\n[independent review attempted but its verdict was unparseable]");
                    break;
                }
            };
            if verdict.approved {
                let note = if verdict.notes.trim().is_empty() {
                    String::new()
                } else {
                    format!(" — {}", verdict.notes.trim())
                };
                report
                    .verification
                    .push_str(&format!("\n[independent reviewer: APPROVED{note}]"));
                self.emit(AgentEvent::Review("⊖ reviewer: approved".to_string()));
                break;
            }
            let issues = verdict.must_fix.join("\n- ");
            self.emit(AgentEvent::Review(format!(
                "⊖ reviewer: REJECTED — {} blocking issue(s)",
                verdict.must_fix.len()
            )));
            if round == 1 {
                report.outcome = "partial".to_string();
                report.needs_from_user = format!(
                    "{}\nIndependent review found unresolved blocking issues:\n- {issues}",
                    report.needs_from_user
                )
                .trim()
                .to_string();
                break;
            }
            // One repair round: same agent (full context), fix what the reviewer found.
            let fix = format!(
                "An independent reviewer (fresh context; it ran the verification itself) \
                 REJECTED the work with these blocking issues:\n- {issues}\n\nFix each \
                 one, then re-verify with build/tests. Address the review — do not argue \
                 with it."
            );
            answer = self.run_turn(&fix).await?;
            self.last_checkpoint = base.clone();
            report = match self.final_report().await {
                Some(r) => r,
                None => crate::report::JobReport::fallback(&answer, true),
            };
            if !report.is_done() {
                break; // the repair itself reports incomplete — surface that honestly
            }
        }
        Ok((answer, report))
    }

    /// Spawn a fresh-context reviewer child over the diff. It reads what it
    /// needs and runs the build/tests itself; we parse its JSON verdict (with
    /// one "JSON only, please" retry for a model that wrapped it in prose).
    async fn run_reviewer(
        &self,
        task: &str,
        diff: &str,
        report: &crate::report::JobReport,
    ) -> Option<crate::report::Verdict> {
        let mut child = self.build_child(ChildKind::Reviewer, "reviewer");
        let req = format!(
            "You are reviewing a coding agent's completed work.\n\nORIGINAL TASK:\n{task}\n\n\
             THE WORKER'S REPORT (claims, unverified):\n{}\n\nTHE DIFF (may be truncated):\n\
             {diff}\n\nVerify INDEPENDENTLY: read the changed files as needed and RUN the \
             project's build/tests yourself with run_command — do not trust the report's \
             claims. Then {}",
            serde_json::to_string_pretty(report).unwrap_or_default(),
            crate::report::verdict_prompt()
        );
        let mut answer = match child.run_turn_dyn(&req).await {
            Ok(a) => a,
            Err(e) => {
                crate::log!("warn", "reviewer child failed: {e:#}");
                return None;
            }
        };
        if crate::report::extract_json::<crate::report::Verdict>(&answer).is_none() {
            answer = match child
                .run_turn_dyn("Reply with ONLY the verdict JSON object now — no prose.")
                .await
            {
                Ok(a) => a,
                Err(_) => return None,
            };
        }
        crate::report::extract_json(&answer)
    }

    /// If a plan is in flight with phases remaining (and we're under the per-turn
    /// nudge cap), return a message pushing the model to keep going. Increments
    /// the nudge counter as a side effect.
    fn pending_plan_nudge(&mut self) -> Option<String> {
        if self.plan_nudges >= MAX_PLAN_NUDGES {
            return None;
        }
        let guard = self.ctx.plan.lock().unwrap();
        let plan = guard.as_ref()?;
        if plan.all_done() {
            return None;
        }
        let status = plan.status_line();
        let remaining = plan.pending_remaining();
        drop(guard);
        self.plan_nudges += 1;
        Some(format!(
            "Hold on — the plan still has {remaining} unfinished phase(s) ({status}). \
             Do not stop yet. Keep working the active phase, and call plan_advance once \
             it genuinely builds/works. If the whole task is truly finished, call \
             plan_advance for this final phase before you wrap up."
        ))
    }

    // ---- delegation (docs/DESIGN-multiagent.md, Phase 1) ----------------------

    /// Execute a `delegate` call: spawn one child per task (capped fan-out),
    /// run them concurrently up to `agents.max_concurrent`, and return the
    /// aggregated final answers. Children's intermediate tool churn never enters
    /// this agent's context — only what they conclude.
    async fn run_delegate(&self, args: &Value) -> String {
        let kind_name = args.get("agent").and_then(Value::as_str).unwrap_or("");
        let Some(kind) = self.resolve_kind(kind_name) else {
            return format!(
                "ERROR: unknown agent kind {kind_name:?} — available: {}",
                self.kind_names().join(", ")
            );
        };
        let mut tasks: Vec<String> = Vec::new();
        if let Some(t) = args.get("task").and_then(Value::as_str) {
            tasks.push(t.to_string());
        }
        if let Some(arr) = args.get("tasks").and_then(Value::as_array) {
            tasks.extend(arr.iter().filter_map(Value::as_str).map(String::from));
        }
        tasks.retain(|t| !t.trim().is_empty());
        if tasks.is_empty() {
            return "ERROR: provide 'task' (string) or 'tasks' (array of strings)".to_string();
        }
        const MAX_FAN_OUT: usize = 8;
        if tasks.len() > MAX_FAN_OUT {
            return format!(
                "ERROR: {} tasks is too many — batch at most {MAX_FAN_OUT} per delegate call",
                tasks.len()
            );
        }
        let background = args.get("background").and_then(Value::as_bool).unwrap_or(false);
        let isolated = args.get("isolated").and_then(Value::as_bool).unwrap_or(false);
        if isolated && !kind.writes() {
            return format!(
                "ERROR: 'isolated' is for kinds that modify files; '{}' is read-only",
                kind.name()
            );
        }

        // Build the work units up front: label, child agent, optional worktree.
        let mut units: Vec<(String, String, Agent, Option<std::path::PathBuf>)> = Vec::new();
        for (i, task) in tasks.iter().enumerate() {
            let label = format!("{}#{}", kind.name(), i + 1);
            let worktree = if isolated {
                match self.make_worktree(&label) {
                    Ok(p) => Some(p),
                    Err(e) => return format!("ERROR: worktree isolation failed: {e:#}"),
                }
            } else {
                None
            };
            let mut child = self.build_child(kind.clone(), &label);
            if let Some(wt) = &worktree {
                child.ctx.root = wt.clone();
            }
            units.push((label, task.clone(), child, worktree));
        }
        let want_report = kind.reports();

        if background {
            // Fire-and-continue: each child runs detached (still gated by the
            // shared semaphore); its report is injected into the parent's
            // conversation by drain_bg() at a later model step. The parent
            // cannot finish the turn while any are in flight (see run_loop).
            let n = units.len();
            for (label, task, mut child, worktree) in units {
                let bg = self.bg.clone();
                let sem = self.delegate_sem.clone();
                let events = self.events.clone();
                self.emit(AgentEvent::Highlight(format!(
                    "⤷ background {label}: {}",
                    truncate(&task, 90)
                )));
                bg.inflight.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let _permit = sem.acquire_owned().await;
                    let outcome = child.run_turn_dyn(&task).await;
                    let section =
                        finish_child_section(&label, &task, outcome, want_report, &mut child, worktree)
                            .await;
                    let _ = events.send(AgentEvent::Highlight(format!(
                        "⤶ background {label} finished"
                    )));
                    bg.results.lock().unwrap().push(section);
                    bg.inflight.fetch_sub(1, Ordering::SeqCst);
                    bg.notify.notify_waiters();
                });
            }
            return format!(
                "▶ {n} task(s) now running in the background as '{}' agents. Each one's \
                 full report will be injected into this conversation when it finishes — \
                 continue with other work in the meantime; the turn cannot end while \
                 they are still running.",
                kind.name()
            );
        }

        // Synchronous fan-out, bounded by the shared semaphore (the local
        // llama-server has few slots; a wider fan-out would only queue).
        let futures: Vec<_> = units
            .into_iter()
            .map(|(label, task, mut child, worktree)| {
                let sem = self.delegate_sem.clone();
                async move {
                    let _permit = sem.acquire_owned().await;
                    self.emit(AgentEvent::Highlight(format!(
                        "⤷ delegating to {label}: {}",
                        truncate(&task, 90)
                    )));
                    let outcome = child.run_turn_dyn(&task).await;
                    let ok = outcome.is_ok();
                    let section =
                        finish_child_section(&label, &task, outcome, want_report, &mut child, worktree)
                            .await;
                    self.emit(AgentEvent::Highlight(format!(
                        "⤷ {label} {}",
                        if ok { "done" } else { "FAILED" }
                    )));
                    section
                }
            })
            .collect();
        futures::future::join_all(futures).await.join("\n\n")
    }

    /// The `delegate` ToolDef, offered only to the top-level agent. The kind
    /// enum is dynamic: built-ins plus whatever `[agents.kinds.*]` defines.
    fn delegate_def(&self) -> crate::llm::ToolDef {
        let kinds = self.kind_names();
        crate::llm::ToolDef {
            kind: "function".to_string(),
            function: crate::llm::FunctionDef {
                name: "delegate".to_string(),
                description: format!(
                    "Delegate work to one or more subagents and get back only their final \
                     reports — their intermediate work stays out of your context. Kinds: \
                     'explore' (read-only research), 'worker' (edits + commands for an \
                     independent, well-scoped subtask), 'reviewer' (independent verification \
                     of finished work — it runs the tests itself){}. Pass 'tasks' (array) to \
                     fan out in parallel. Set background=true to keep working while they \
                     run (their reports are injected when ready). Set isolated=true to give \
                     each writing child its own git worktree so parallel edits never \
                     conflict (you adopt or discard each worktree's diff afterwards). Each \
                     task must be SELF-CONTAINED: subagents share none of your context, so \
                     spell out paths, names, and acceptance criteria. Verify workers' \
                     results yourself. Don't delegate trivial single-file work you can do \
                     directly.",
                    if kinds.len() > 3 {
                        format!(", plus custom kinds: {}", kinds[3..].join(", "))
                    } else {
                        String::new()
                    }
                ),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "agent": {
                            "type": "string",
                            "enum": kinds,
                            "description": "Subagent kind."
                        },
                        "task": { "type": "string", "description": "One self-contained task." },
                        "tasks": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Multiple independent self-contained tasks, run in parallel."
                        },
                        "background": {
                            "type": "boolean",
                            "description": "Run detached: you keep working; each report is injected when its child finishes."
                        },
                        "isolated": {
                            "type": "boolean",
                            "description": "Give each writing child a private git worktree (parallel edits can't conflict)."
                        }
                    },
                    "required": ["agent"]
                }),
            },
        }
    }

    /// Resolve a delegate kind by name. Config-defined kinds win (so config can
    /// override a built-in's prompt/model); then the built-ins.
    fn resolve_kind(&self, name: &str) -> Option<ChildKind> {
        if let Some(cfg) = self.agents_cfg.kinds.get(name) {
            let client = cfg
                .model
                .clone()
                .and_then(|m| LlmClient::new(m).ok())
                .map(Arc::new);
            return Some(ChildKind::Custom(Arc::new(CustomKindSpec {
                name: name.to_string(),
                cfg: cfg.clone(),
                client,
            })));
        }
        match name {
            "explore" => Some(ChildKind::Explore),
            "worker" => Some(ChildKind::Worker),
            "reviewer" => Some(ChildKind::Reviewer),
            _ => None,
        }
    }

    /// All delegable kind names: built-ins plus config-defined.
    fn kind_names(&self) -> Vec<String> {
        let mut names: Vec<String> =
            vec!["explore".to_string(), "worker".to_string(), "reviewer".to_string()];
        for k in self.agents_cfg.kinds.keys() {
            if !names.contains(k) {
                names.push(k.clone());
            }
        }
        names
    }

    /// Create a detached worktree for an isolated child, outside the workspace
    /// (so the copy never shows up as untracked noise inside the repo itself).
    fn make_worktree(&self, label: &str) -> Result<std::path::PathBuf> {
        let seq = WORKTREE_SEQ.fetch_add(1, Ordering::SeqCst);
        let dest = crate::journal::state_dir()
            .join("worktrees")
            .join(format!("{label}-{seq}"));
        crate::git::worktree_add(&self.ctx.root, &dest)?;
        Ok(dest)
    }

    /// Inject any finished background-delegate reports as user messages.
    /// Returns true if at least one landed.
    fn drain_bg(&mut self) -> bool {
        let drained: Vec<String> = {
            let mut g = self.bg.results.lock().unwrap();
            std::mem::take(&mut *g)
        };
        let any = !drained.is_empty();
        for s in drained {
            self.push_msg(Message::user(format!(
                "[a background delegate finished — its report follows; fold it into your work]\n\n{s}"
            )));
        }
        any
    }

    fn bg_inflight(&self) -> usize {
        self.bg.inflight.load(Ordering::SeqCst)
    }

    /// Construct a child agent: shared client/MCP/LSP, fresh conversation +
    /// filtered tool surface, no self-review (the parent/reviewer verifies), no
    /// plan (PLAN.md belongs to the parent), depth 1 (cannot delegate further).
    fn build_child(&self, kind: ChildKind, label: &str) -> Agent {
        // Per-kind model tiering: explore rides the cheap model when configured;
        // a custom kind may pin its own; everything else uses the parent's.
        let client = match &kind {
            ChildKind::Explore => {
                self.explore_client.clone().unwrap_or_else(|| self.client.clone())
            }
            ChildKind::Worker | ChildKind::Reviewer => self.client.clone(),
            ChildKind::Custom(spec) => {
                spec.client.clone().unwrap_or_else(|| self.client.clone())
            }
        };
        let registry =
            Registry::default_set(self.command_timeout_secs).retain(|n| kind.allows(n));
        let mut ctx = self.ctx.clone();
        ctx.plan = Arc::new(Mutex::new(None));
        let max_iterations = kind
            .max_iterations()
            .unwrap_or(self.agents_cfg.child_max_iterations);
        Agent {
            client,
            registry,
            ctx,
            max_iterations,
            messages: vec![Message::system(kind.system_prompt())],
            last_checkpoint: None,
            plan_nudges: 0,
            self_review: false,
            review_rounds: 0,
            command_policy: self.command_policy,
            current_task: String::new(),
            events: spawn_labeled_forwarder(self.events.clone(), label.to_string()),
            mcp: self.mcp.clone(),
            session_allow: Mutex::new(HashSet::new()),
            steer_rx: None,
            agents_cfg: self.agents_cfg.clone(),
            explore_client: None,
            command_timeout_secs: self.command_timeout_secs,
            depth: 1,
            journal: None,
            delegate_sem: self.delegate_sem.clone(),
            bg: BgDelegates::default(),
        }
    }

    /// Native + MCP tool names (for the TUI's tool panel).
    pub fn tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .registry
            .defs()
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        names.extend(self.mcp.tool_names());
        names
    }

    /// Human-readable current plan (for the REPL `/plan` command).
    pub fn show_plan(&self) -> String {
        match self.ctx.plan.lock().unwrap().as_ref() {
            Some(p) => p.render_markdown(),
            None => "(no plan in flight — the agent will create one for multi-step tasks)".to_string(),
        }
    }

    /// Run the critic over this turn's diff. Returns `Continue` with feedback if
    /// there are blocking findings to auto-fix (and we're under the round cap),
    /// else `Done` with a verdict suffix. Skipped (Done with empty suffix) when
    /// disabled, not a git repo, or nothing changed.
    async fn review_gate(&mut self) -> Result<ReviewOutcome> {
        if !self.self_review {
            return Ok(ReviewOutcome::Done(String::new()));
        }
        let base = match &self.last_checkpoint {
            Some(b) => b.clone(),
            None => return Ok(ReviewOutcome::Done(String::new())),
        };
        let diff = match crate::git::diff_since(&self.ctx.root, &base, REVIEW_DIFF_CAP) {
            Some(d) if !d.trim().is_empty() => d,
            _ => return Ok(ReviewOutcome::Done(String::new())),
        };

        self.emit(AgentEvent::Review(format!(
            "⊙ self-review (round {})…",
            self.review_rounds + 1
        )));
        let review = self.run_critic(&diff).await?;
        let blocking = review.blocking().len();

        if review.ships() {
            return Ok(ReviewOutcome::Done(render_verdict(&review, true)));
        }
        if self.review_rounds >= MAX_REVIEW_ROUNDS {
            self.emit(AgentEvent::Review(format!(
                "↳ {blocking} blocking issue(s) remain after {MAX_REVIEW_ROUNDS} round(s)"
            )));
            return Ok(ReviewOutcome::Done(render_verdict(&review, false)));
        }
        self.review_rounds += 1;
        let list = review
            .blocking()
            .iter()
            .map(|f| format!("- [{}] {}", f.severity.label(), f.detail))
            .collect::<Vec<_>>()
            .join("\n");
        self.emit(AgentEvent::Review(format!("↳ {blocking} blocking issue(s) — fixing")));
        let feedback = format!(
            "A self-review of your changes found {blocking} blocking issue(s). Fix each \
             one, then re-verify with build/tests before finishing:\n{list}"
        );
        Ok(ReviewOutcome::Continue(feedback))
    }

    /// One critic LLM call (no tools): review-hatted system prompt + the
    /// language-scoped rubric + the diff. Returns the parsed findings.
    async fn run_critic(&self, diff: &str) -> Result<review::Review> {
        let exts = review::languages_in_diff(diff);
        let system = format!(
            "{}\n\nLanguage-specific checks to apply:{}",
            review::critic_system_prompt(),
            review::rubric_for(&exts)
        );
        let user = format!("Review this diff:\n\n{diff}");
        let msgs = vec![Message::system(system), Message::user(user)];
        let resp = self.client.chat(&msgs, Vec::new()).await?;
        Ok(review::parse(&resp.content.unwrap_or_default()))
    }

    /// Gate a `run_command` through the configured safety policy. The pipeline
    /// (mirroring Muninn's): deterministic classify → fast-accept Safe → then per
    /// policy: Auto runs all; Allowlist blocks non-safe; Ask prompts the human;
    /// Judge asks the LLM. Returns Ok(()) to run or Err(reason) to block.
    async fn authorize_command(&self, command: &str) -> Result<(), String> {
        let class = policy::classify(command);
        // Audit trail: log EVERY generated command, full and untruncated, tagged
        // with its danger classification, BEFORE the safety gate decides. This is
        // the authoritative record — `grep "policy: Dangerous"` over the log lists
        // every dangerous command the model ever emitted, whether or not it ran.
        crate::log!("audit", "policy: {class:?} :: {command}");
        // Fast-accept: read-only/build/test commands always run.
        if class == Classification::Safe {
            return Ok(());
        }
        match self.command_policy {
            CommandPolicy::Auto => Ok(()),
            CommandPolicy::Allowlist => Err(format!(
                "command policy is 'allowlist' (only safe read-only/build commands run \
                 automatically); `{command}` is {class:?}. Use a safe command or ask the \
                 user to allow it."
            )),
            CommandPolicy::Ask => {
                // Already blessed for the session? Don't ask again.
                if self.session_allow.lock().unwrap().contains(command) {
                    return Ok(());
                }
                match self.request_approval(command, class).await {
                    Decision::Once => Ok(()),
                    Decision::Session => {
                        // "All session" only sticks for non-dangerous commands.
                        if class != Classification::Dangerous {
                            self.session_allow
                                .lock()
                                .unwrap()
                                .insert(command.to_string());
                        }
                        Ok(())
                    }
                    Decision::Deny if class == Classification::Dangerous => Err(format!(
                        "`{command}` looks DESTRUCTIVE and was not approved — do not retry it; find a safer approach."
                    )),
                    Decision::Deny => Err(format!(
                        "`{command}` was not approved by the user — try a safer command or explain why it's needed."
                    )),
                }
            }
            CommandPolicy::Judge => self.judge_command(command, class).await,
        }
    }

    /// Ask the frontend to approve a command (Ask policy): emit an Approval event
    /// carrying a oneshot, and await the consumer's decision. A dropped reply
    /// channel (no frontend, or it closed) counts as a deny.
    async fn request_approval(&self, command: &str, class: Classification) -> Decision {
        let (tx, rx) = oneshot::channel();
        self.emit(AgentEvent::Approval {
            command: command.to_string(),
            dangerous: class == Classification::Dangerous,
            reply: tx,
        });
        rx.await.unwrap_or(Decision::Deny)
    }

    /// LLM safety judge for a non-safe command (Judge mode). Sees the task and the
    /// deterministic classification; fail-safe to block on any error.
    async fn judge_command(&self, command: &str, class: Classification) -> Result<(), String> {
        let user = format!(
            "User's task: {}\n\nDeterministic classification: {:?}\n\nProposed command:\n{}\n\nVerdict?",
            self.current_task, class, command
        );
        let msgs = vec![
            Message::system(policy::judge_system_prompt()),
            Message::user(user),
        ];
        let reply = match self.client.chat(&msgs, Vec::new()).await {
            Ok(m) => m.content.unwrap_or_default(),
            Err(e) => return Err(format!("safety judge unavailable ({e:#}); blocking by default")),
        };
        let (allowed, reason) = policy::parse_judge(&reply);
        self.emit(AgentEvent::Judge {
            command: command.to_string(),
            allowed,
        });
        if allowed {
            Ok(())
        } else {
            Err(format!("safety judge blocked `{command}`: {reason}"))
        }
    }
}

/// Drop the oldest droppable block of conversation to reclaim context. Protects
/// the system prompt (index 0), the current task's user message, and the last few
/// messages (recent continuity). A block is one message, except an assistant
/// message with tool_calls extends to include all its following `tool` results — so
/// we never orphan a tool result (which the API rejects). Returns the number of
/// messages removed (0 if nothing is safely droppable).
fn compact_messages(messages: &mut Vec<Message>) -> usize {
    let len = messages.len();
    // Need system + current task + at least one droppable block + tail to bother.
    if len < 6 {
        return 0;
    }
    let last_user = messages
        .iter()
        .rposition(|m| m.role == "user")
        .unwrap_or(0);
    let protect_tail = len.saturating_sub(4); // keep the last 4 messages

    let mut i = 1; // never the system prompt
    while i < protect_tail {
        // Skip the current task message and any orphan tool message (a tool only
        // appears inside an assistant-led block, handled when we hit that block).
        if i == last_user || messages[i].role == "tool" {
            i += 1;
            continue;
        }
        let mut span = 1;
        let has_tools = messages[i]
            .tool_calls
            .as_ref()
            .is_some_and(|t| !t.is_empty());
        if has_tools {
            while i + span < len && messages[i + span].role == "tool" {
                span += 1;
            }
        }
        let before = messages.len();
        messages.drain(i..i + span);
        return before - messages.len();
    }
    0
}

/// Build the user-facing verdict suffix appended to the final answer.
fn render_verdict(review: &review::Review, shipped: bool) -> String {
    let mut s = String::from("\n\n");
    if shipped {
        s.push_str("── self-review: SHIP ✓");
    } else {
        s.push_str("── self-review: NO-SHIP ✗ — blocking issues remain after auto-fix attempts:");
        for f in review.blocking() {
            s.push_str(&format!("\n  [{}] {}", f.severity.label(), f.detail));
        }
    }
    for f in review.non_blocking() {
        s.push_str(&format!("\n  [{}] {}", f.severity.label(), f.detail));
    }
    s
}

/// Replace any tool-call arguments that aren't valid JSON with `"{}"`. A truncated
/// tool call (the output hit the token cap mid-value) otherwise poisons the
/// conversation: servers that re-template the history each turn (llama.cpp `--jinja`)
/// 500 when a stored tool call's `arguments` won't parse as JSON.
fn repair_truncated_tool_args(msg: &mut Message) {
    if let Some(tcs) = msg.tool_calls.as_mut() {
        for tc in tcs.iter_mut() {
            if serde_json::from_str::<Value>(&tc.function.arguments).is_err() {
                tc.function.arguments = "{}".to_string();
            }
        }
    }
}

/// A bounded red/green fragment of what a write/edit tool changed, pulled from the
/// call's arguments (we have the new text directly; the anchored `edit` doesn't
/// carry the old lines, so it shows additions only). `None` for non-editing tools.
fn edit_fragment(name: &str, args: &Value) -> Option<(String, Vec<String>, Vec<String>)> {
    const MAX: usize = 14;
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("(file)")
        .to_string();
    // Bounded line list with a "+N more" marker (prefixed `…` so the UI can dim it).
    let cap = |s: &str, n: usize| -> Vec<String> {
        let total = s.lines().count();
        let mut v: Vec<String> = s.lines().take(n).map(|l| truncate(l, 160)).collect();
        if total > n {
            v.push(format!("… (+{} more line{})", total - n, if total - n == 1 { "" } else { "s" }));
        }
        v
    };
    match name {
        "write_file" => Some((path, vec![], cap(args.get("content").and_then(Value::as_str)?, MAX))),
        "edit" => Some((path, vec![], cap(args.get("replace").and_then(Value::as_str)?, MAX))),
        "edit_file" => {
            let search = args.get("search").and_then(Value::as_str).unwrap_or("");
            let replace = args.get("replace").and_then(Value::as_str).unwrap_or("");
            Some((path, cap(search, 8), cap(replace, MAX)))
        }
        _ => None,
    }
}

/// First few lines of a tool result, each capped — a preview for the frontend
/// (the full result still goes to the model).
fn preview_output(result: &str) -> String {
    let mut out = String::new();
    for (i, line) in result.lines().take(6).enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&truncate(line, 200));
    }
    out
}

// ---- delegation support -----------------------------------------------------

/// The built-in subagent kinds (Phase 1). A kind = tool subset + system prompt +
/// (optionally) a cheaper model. User-defined kinds are a later phase.
#[derive(Clone)]
enum ChildKind {
    /// Read-only scout: searches/reads code and docs, changes nothing.
    Explore,
    /// Full executor: edits files and runs commands, but owns no plan and
    /// cannot delegate further.
    Worker,
    /// Independent verifier: reads anything and RUNS build/tests itself, but
    /// cannot edit — the fresh-context quality gate for finished work.
    Reviewer,
    /// Config-defined kind (`[agents.kinds.<name>]`): custom prompt, tool
    /// allowlist, and optionally its own model.
    Custom(Arc<CustomKindSpec>),
}

/// A resolved config-defined kind, including its prebuilt client when the
/// config pins a model.
struct CustomKindSpec {
    name: String,
    cfg: crate::config::CustomKindConfig,
    client: Option<Arc<LlmClient>>,
}

/// The read-only research/verification tool surface.
fn explore_allows(tool: &str) -> bool {
    matches!(
        tool,
        "read_file"
            | "list_files"
            | "search"
            | "repo_map"
            | "lsp_diagnostics"
            | "lsp_hover"
            | "lsp_goto_definition"
            | "lsp_find_references"
            | "recall"
    )
}

/// The writer surface: everything except planning (PLAN.md belongs to the
/// parent) and memory writes (children's transient context shouldn't persist).
fn worker_allows(tool: &str) -> bool {
    !matches!(tool, "plan_create" | "plan_advance" | "remember")
}

impl ChildKind {
    fn name(&self) -> &str {
        match self {
            ChildKind::Explore => "explore",
            ChildKind::Worker => "worker",
            ChildKind::Reviewer => "reviewer",
            ChildKind::Custom(s) => &s.name,
        }
    }

    /// May this kind modify the workspace? Gates worktree isolation and decides
    /// whether a structured end-report is elicited (writers report; a read-only
    /// kind's prose answer IS its report).
    fn writes(&self) -> bool {
        match self {
            ChildKind::Explore | ChildKind::Reviewer => false,
            ChildKind::Worker => true,
            ChildKind::Custom(s) => {
                s.cfg.tools.is_empty()
                    || s.cfg.tools.iter().any(|t| {
                        matches!(t.as_str(), "edit" | "edit_file" | "write_file" | "run_command")
                    })
            }
        }
    }

    fn reports(&self) -> bool {
        self.writes()
    }

    fn max_iterations(&self) -> Option<usize> {
        match self {
            ChildKind::Custom(s) => s.cfg.max_iterations,
            _ => None,
        }
    }

    /// Tool-surface filter (the registry side; MCP tools are shared as-is).
    fn allows(&self, tool: &str) -> bool {
        match self {
            ChildKind::Explore => explore_allows(tool),
            ChildKind::Worker => worker_allows(tool),
            // Reviewer = read everything + run the verification itself.
            ChildKind::Reviewer => explore_allows(tool) || tool == "run_command",
            ChildKind::Custom(s) => {
                if s.cfg.tools.is_empty() {
                    worker_allows(tool)
                } else {
                    s.cfg.tools.iter().any(|t| t == tool)
                }
            }
        }
    }

    fn system_prompt(&self) -> String {
        const FOOTER: &str = " Your reply is consumed by another agent, not a human — make it \
             complete and self-contained; no questions, no offers of further help.";
        match self {
            ChildKind::Explore => format!(
                "You are a focused read-only research subagent inside a coding workspace. \
                 You were delegated ONE task by an orchestrating agent that cannot see your \
                 tool calls — only your final reply. Investigate using your tools (you cannot \
                 edit files or run commands), then reply with a complete, self-contained \
                 report of what you found: concrete paths, line references, signatures, and \
                 facts.{FOOTER}"
            ),
            ChildKind::Worker => format!(
                "You are a focused executor subagent inside a coding workspace. You were \
                 delegated ONE self-contained task by an orchestrating agent that cannot see \
                 your tool calls — only your final reply. Do the work with your tools: read \
                 before editing, make the smallest change that satisfies the task, and verify \
                 with run_command (build/tests) when applicable. Do not expand scope. When \
                 done, reply with a precise summary: files changed, commands run and their \
                 results, and anything the orchestrator must know (failures, surprises, \
                 follow-ups).{FOOTER}"
            ),
            ChildKind::Reviewer => format!(
                "You are an independent code-review subagent with a fresh context. Your job \
                 is to verify another agent's finished work against its task — skeptically; \
                 your default posture is to find what is wrong. Read whatever files you need \
                 and RUN the project's build/tests yourself with run_command; never accept a \
                 claim you did not verify. You cannot edit files. Approve only work that \
                 satisfies the task AND passes your own verification run.{FOOTER}"
            ),
            ChildKind::Custom(s) => {
                let base = if s.cfg.prompt.trim().is_empty() {
                    ChildKind::Worker.system_prompt()
                } else {
                    format!(
                        "{} You were delegated ONE task by an orchestrating agent that \
                         cannot see your tool calls — only your final reply.{FOOTER}",
                        s.cfg.prompt.trim()
                    )
                };
                base
            }
        }
    }
}

/// Format one child's completion into the section the orchestrator reads.
/// Writers get a structured report elicited (machine-checkable outcome); an
/// isolated child's section carries the worktree adoption instructions.
async fn finish_child_section(
    label: &str,
    task: &str,
    outcome: Result<String>,
    want_report: bool,
    child: &mut Agent,
    worktree: Option<std::path::PathBuf>,
) -> String {
    match outcome {
        Ok(answer) => {
            let mut body = if want_report {
                match child.final_report().await {
                    Some(r) => {
                        let mut b = format!("Outcome: {}\nSummary: {}", r.outcome, r.summary);
                        if !r.files_touched.is_empty() {
                            b.push_str(&format!("\nFiles: {}", r.files_touched.join(", ")));
                        }
                        if !r.verification.trim().is_empty() {
                            b.push_str(&format!("\nVerification: {}", r.verification));
                        }
                        if !r.needs_from_user.trim().is_empty() {
                            b.push_str(&format!("\nNeeds from user: {}", r.needs_from_user));
                        }
                        b
                    }
                    None => answer,
                }
            } else {
                answer
            };
            if let Some(wt) = worktree {
                let wt = wt.display();
                body.push_str(&format!(
                    "\n\n[isolated worktree] This child's changes live in {wt} — NOT in your \
                     workspace. Adopt them with run_command:\n  git -C {wt} diff > \
                     /tmp/{label}.patch && git apply /tmp/{label}.patch && git worktree \
                     remove --force {wt}\nor discard them with just the `git worktree \
                     remove --force {wt}`."
                ));
            }
            format!("### {label} — completed\nTask: {task}\n\n{body}")
        }
        Err(e) => format!(
            "### {label} — FAILED\nTask: {task}\n\nError: {e:#}\n\
             (Decide whether to retry with a refined task or do it yourself.)"
        ),
    }
}

/// Forward a child's events onto the parent's channel, labeled so the frontend
/// shows whose activity it is. Streaming is suppressed (a child's token stream
/// would interleave with the parent's); its `Done` is dropped here because
/// `run_delegate` reports completion itself. The task ends when the child drops
/// its sender.
fn spawn_labeled_forwarder(parent: EventTx, label: String) -> EventTx {
    let (tx, mut rx) = mpsc::unbounded_channel::<AgentEvent>();
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            let forwarded = match ev {
                AgentEvent::ToolStart { name, args } => {
                    Some(AgentEvent::ToolStart { name: format!("{label}·{name}"), args })
                }
                AgentEvent::StreamStart | AgentEvent::StreamDelta(_) | AgentEvent::StreamEnd => {
                    None
                }
                AgentEvent::Done(_) => None,
                AgentEvent::Notice(m) => Some(AgentEvent::Notice(format!("[{label}] {m}"))),
                AgentEvent::Review(m) => Some(AgentEvent::Review(format!("[{label}] {m}"))),
                // ToolEnd/Diff/Highlight/Judge/Approval/Plan/Flush pass through:
                // approvals carry a oneshot the frontend must answer regardless of
                // which agent asked.
                other => Some(other),
            };
            if let Some(ev) = forwarded {
                if parent.send(ev).is_err() {
                    break;
                }
            }
        }
    });
    tx
}

/// Path to the docs-gap wishlist: `$XDG_STATE_HOME/huginn/doc-gaps.jsonl` (or
/// `~/.local/state/...`, else `/tmp`). One JSON line per missing-docs search.
fn doc_gaps_path() -> std::path::PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
        .join("huginn")
        .join("doc-gaps.jsonl")
}

/// Append a docs gap (a search that found no indexed corpus) to the wishlist, so
/// the missing library can be indexed later. Best-effort — never fails the turn.
fn log_doc_gap(query: &str) {
    let query = query.trim();
    if query.is_empty() {
        return;
    }
    let path = doc_gaps_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!("{{\"ts\":{ts},\"query\":{}}}\n", Value::String(query.to_string()));
    use std::io::Write as _;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Deterministic, user-facing callouts for an action the user likely needs to act
/// on. Empty unless something is genuinely noteworthy. Fires regardless of whether
/// the model remembered to mention it — a small model often doesn't.
fn action_highlights(name: &str, args: &Value, result: &str) -> Vec<String> {
    match name {
        "run_command" => {
            let cmd = args.get("command").and_then(Value::as_str).unwrap_or("");
            command_highlights(cmd, result)
        }
        _ => Vec::new(),
    }
}

/// Spot a locally-served URL and/or a backgrounded process in a run_command call.
fn command_highlights(command: &str, output: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bg = is_backgrounded(command);
    match (served_url(command, output), bg) {
        (Some(u), true) => out.push(format!("🌐 serving in background — open {u}")),
        (Some(u), false) => out.push(format!("🌐 serving — open {u}")),
        (None, true) => out.push(format!("▸ running in background: {}", truncate(command.trim(), 80))),
        (None, false) => {}
    }
    if sudo_needs_password(output) {
        out.push(
            "🔒 sudo needs a password — run /sudo to open a 15-min sudo window, then ask me to retry"
                .to_string(),
        );
    }
    out
}

/// sudo failed for lack of credentials (it can't prompt under the TUI — the
/// password must come through /sudo, never through chat).
fn sudo_needs_password(output: &str) -> bool {
    output.lines().any(|l| {
        let l = l.trim_start();
        l.starts_with("sudo:")
            && (l.contains("a password is required")
                || l.contains("a terminal is required")
                || l.contains("no askpass program specified")
                || l.contains("incorrect password attempt"))
    })
}

/// A shell command put into the background (job-control `&`, or a detach wrapper),
/// so it keeps running after the command returns.
fn is_backgrounded(command: &str) -> bool {
    if ["nohup", "setsid", "disown"].iter().any(|w| command.contains(w)) {
        return true;
    }
    // A line ending in a single `&` (background) — but not `&&` (logical and).
    command
        .lines()
        .any(|l| {
            let t = l.trim_end();
            t.ends_with('&') && !t.ends_with("&&")
        })
}

/// The local URL a command exposes, if any: an explicit `http://localhost…` it
/// prints or contains, else one inferred from a server launcher plus its port.
/// Scoped to local hosts so a plain `curl https://example.com` doesn't masquerade
/// as "serving".
fn served_url(command: &str, output: &str) -> Option<String> {
    for hay in [output, command] {
        if let Some(u) = find_local_http_url(hay) {
            return Some(u);
        }
    }
    if looks_like_server(command) {
        if let Some(p) = find_port(command) {
            return Some(format!("http://localhost:{p}"));
        }
    }
    None
}

/// First `http(s)://` URL pointing at this machine, normalized to a clickable
/// `http://localhost[:port]` form (wildcard/`0.0.0.0` hosts become `localhost`).
fn find_local_http_url(hay: &str) -> Option<String> {
    for scheme in ["http://", "https://"] {
        let mut from = 0;
        while let Some(rel) = hay[from..].find(scheme) {
            let start = from + rel;
            let rest = &hay[start..];
            // The URL token runs until whitespace or a wrapping quote/paren/bracket.
            let end = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>'))
                .unwrap_or(rest.len());
            let url = &rest[..end];
            let authority = &url[scheme.len()..];
            let host = authority.split(['/', ':']).next().unwrap_or("");
            if is_local_host(host) {
                // Rebuild as localhost, preserving any :port.
                let port = authority
                    .split('/')
                    .next()
                    .and_then(|a| a.rsplit_once(':').map(|(_, p)| p))
                    .filter(|p| p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty());
                return Some(match port {
                    Some(p) => format!("http://localhost:{p}"),
                    None => "http://localhost".to_string(),
                });
            }
            from = start + scheme.len();
        }
    }
    None
}

fn is_local_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "0.0.0.0" | "*" | "" | "[::]" | "[::1]" | "::1")
}

/// Does the command launch a local web/dev server?
fn looks_like_server(command: &str) -> bool {
    const SIGNALS: &[&str] = &[
        "http.server", "http-server", "live-server", "vite", "next dev", "npm run dev",
        "pnpm dev", "yarn dev", "php -S", "flask run", "uvicorn", "gunicorn", "rails s",
        "webpack serve", "ruby -run", "serve ",
    ];
    SIGNALS.iter().any(|s| command.contains(s))
}

/// A plausible port from a server command: an explicit flag, a `host:port`, or the
/// `python -m http.server [PORT]` form (default 8000).
fn find_port(command: &str) -> Option<u16> {
    let toks: Vec<&str> = command.split_whitespace().collect();
    for (i, t) in toks.iter().enumerate() {
        if let Some(p) = t.strip_prefix("--port=").and_then(|n| n.parse().ok()) {
            return Some(p);
        }
        if matches!(*t, "--port" | "-p" | "-port") {
            if let Some(p) = toks.get(i + 1).and_then(|n| n.trim_end_matches('&').parse().ok()) {
                return Some(p);
            }
        }
        if *t == "http.server" {
            return toks
                .get(i + 1)
                .and_then(|n| n.trim_end_matches('&').parse().ok())
                .or(Some(8000));
        }
        // host:port (php -S 0.0.0.0:8000, or a bare 0.0.0.0:8080 argument).
        if let Some((_, port)) = t.trim_end_matches('&').rsplit_once(':') {
            if let Ok(p) = port.parse::<u16>() {
                return Some(p);
            }
        }
    }
    None
}

fn summarize_args(args: &Value) -> String {
    match args {
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| {
                let rendered = match v {
                    Value::String(s) => format!("\"{}\"", truncate(&s.replace('\n', "⏎"), 48)),
                    other => other.to_string(),
                };
                format!("{k}={rendered}")
            })
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        let head: String = s.chars().take(max).collect();
        format!("{head}…")
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{FunctionCall, ToolCall};

    fn assistant_with_tools(id: &str) -> Message {
        Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "read_file".into(),
                    arguments: "{}".into(),
                },
            }]),
            tool_call_id: None,
            name: None,
        }
    }

    /// Build a typical single-turn history: system, task, then N assistant+tool pairs.
    fn single_turn(pairs: usize) -> Vec<Message> {
        let mut m = vec![Message::system("sys"), Message::user("the current task")];
        for i in 0..pairs {
            m.push(assistant_with_tools(&format!("c{i}")));
            m.push(Message::tool_result(format!("c{i}"), "read_file".into(), "out".into()));
        }
        m
    }

    /// Every `tool` message must be immediately preceded by an assistant carrying a
    /// matching tool_call id — the API invariant compaction must never break.
    fn tool_pairing_intact(msgs: &[Message]) -> bool {
        for (i, m) in msgs.iter().enumerate() {
            if m.role == "tool" {
                let id = m.tool_call_id.as_deref().unwrap_or("");
                let prev_ok = i > 0
                    && msgs[i - 1].role == "assistant"
                    && msgs[i - 1]
                        .tool_calls
                        .as_ref()
                        .is_some_and(|tc| tc.iter().any(|c| c.id == id))
                    // …or the preceding message is another tool of the same block
                    || (i > 0 && msgs[i - 1].role == "tool");
                if !prev_ok {
                    return false;
                }
            }
        }
        true
    }

    #[test]
    fn drops_oldest_block_and_keeps_pairing() {
        let mut msgs = single_turn(6); // sys, task, + 12 msgs = 14
        let dropped = compact_messages(&mut msgs);
        // Drops the oldest assistant+tool block (2 messages).
        assert_eq!(dropped, 2);
        // System prompt and the task survive.
        assert_eq!(msgs[0].role, "system");
        assert!(msgs.iter().any(|m| m.content.as_deref() == Some("the current task")));
        assert!(tool_pairing_intact(&msgs), "compaction orphaned a tool result");
        // The very first dropped block was c0; c0's tool result is gone.
        assert!(!msgs
            .iter()
            .any(|m| m.tool_call_id.as_deref() == Some("c0")));
    }

    #[test]
    fn repeated_compaction_converges_then_stops() {
        let mut msgs = single_turn(6);
        let mut rounds = 0;
        while compact_messages(&mut msgs) > 0 {
            assert!(tool_pairing_intact(&msgs));
            rounds += 1;
            assert!(rounds < 20, "compaction did not terminate");
        }
        // Once it stops, the protected core (system + task + tail) remains.
        assert!(msgs.len() >= 2);
        assert_eq!(msgs[0].role, "system");
        assert!(msgs.iter().any(|m| m.content.as_deref() == Some("the current task")));
    }

    #[test]
    fn repairs_truncated_tool_args_but_keeps_valid() {
        let mut msg = Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![
                ToolCall {
                    id: "a".into(),
                    kind: "function".into(),
                    // Truncated mid-string (output hit the token cap) — invalid JSON.
                    function: FunctionCall {
                        name: "write_file".into(),
                        arguments: r#"{"path":"x.html","content":"<!DOCTYPE html>\n<htm"#.into(),
                    },
                },
                ToolCall {
                    id: "b".into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "read_file".into(),
                        arguments: r#"{"path":"x.html"}"#.into(),
                    },
                },
            ]),
            tool_call_id: None,
            name: None,
        };
        repair_truncated_tool_args(&mut msg);
        let tcs = msg.tool_calls.unwrap();
        // The truncated one is neutralized to a valid empty object…
        assert_eq!(tcs[0].function.arguments, "{}");
        // …the valid one is left untouched.
        assert_eq!(tcs[1].function.arguments, r#"{"path":"x.html"}"#);
        // Every stored tool call now parses as JSON (won't 500 a re-templating server).
        for tc in &tcs {
            assert!(serde_json::from_str::<Value>(&tc.function.arguments).is_ok());
        }
    }

    #[test]
    fn tiny_history_is_untouched() {
        // Below the floor: nothing to safely drop.
        let mut msgs = vec![
            Message::system("sys"),
            Message::user("task"),
            assistant_with_tools("c0"),
        ];
        assert_eq!(compact_messages(&mut msgs), 0);
        assert_eq!(msgs.len(), 3);
    }

    #[test]
    fn http_server_background_is_surfaced_as_a_url() {
        // The exact shape from the solar-system session: backgrounded http.server.
        let h = command_highlights("python3 -m http.server 8080 -d . &\nsleep 1", "");
        assert_eq!(h, vec!["🌐 serving in background — open http://localhost:8080"]);
    }

    #[test]
    fn http_server_defaults_to_8000() {
        assert_eq!(find_port("python3 -m http.server"), Some(8000));
        assert_eq!(find_port("python3 -m http.server 9000"), Some(9000));
    }

    #[test]
    fn port_flags_and_host_port_are_found() {
        assert_eq!(find_port("vite --port 5173"), Some(5173));
        assert_eq!(find_port("foo --port=4321"), Some(4321));
        assert_eq!(find_port("php -S 0.0.0.0:8000"), Some(8000));
    }

    #[test]
    fn explicit_local_url_beats_inference_and_is_normalized() {
        // The python banner prints a 0.0.0.0 URL → clickable localhost form.
        let h = command_highlights(
            "python3 -m http.server 8080",
            "Serving HTTP on 0.0.0.0 port 8080 (http://0.0.0.0:8080/) ...",
        );
        assert_eq!(h, vec!["🌐 serving — open http://localhost:8080"]);
    }

    #[test]
    fn external_url_does_not_masquerade_as_serving() {
        // A plain fetch of a remote site is not "serving" something to open.
        assert!(command_highlights("curl https://example.com/data.json", "").is_empty());
        assert!(find_local_http_url("curl https://example.com").is_none());
    }

    #[test]
    fn backgrounded_non_server_is_still_announced() {
        let h = command_highlights("./long_job.sh &", "");
        assert_eq!(h, vec!["▸ running in background: ./long_job.sh &"]);
        // `&&` is logical-and, not backgrounding.
        assert!(!is_backgrounded("make build && make test"));
    }

    #[test]
    fn ordinary_command_is_quiet() {
        assert!(command_highlights("cargo test", "ok").is_empty());
    }

    #[test]
    fn sudo_password_failure_points_at_slash_sudo() {
        let h = command_highlights("sudo -n arp-scan --localnet", "sudo: a password is required");
        assert_eq!(h.len(), 1);
        assert!(h[0].contains("/sudo"), "{h:?}");
        assert!(sudo_needs_password("sudo: a terminal is required to read the password"));
        // A program merely talking ABOUT sudo isn't a credential failure.
        assert!(!sudo_needs_password("hint: run with sudo, a password is required for root"));
        assert!(command_highlights("sudo -n true", "").is_empty());
    }

    #[test]
    fn explore_kind_is_read_only() {
        for allowed in ["read_file", "search", "repo_map", "lsp_hover", "recall"] {
            assert!(ChildKind::Explore.allows(allowed), "{allowed} should be allowed");
        }
        for denied in ["edit", "edit_file", "write_file", "run_command", "lsp_rename", "plan_create", "remember", "delegate"] {
            assert!(!ChildKind::Explore.allows(denied), "{denied} must be denied");
        }
    }

    #[test]
    fn worker_kind_excludes_plan_and_memory_writes() {
        for allowed in ["edit", "write_file", "run_command", "lsp_rename", "recall"] {
            assert!(ChildKind::Worker.allows(allowed), "{allowed} should be allowed");
        }
        for denied in ["plan_create", "plan_advance", "remember"] {
            assert!(!ChildKind::Worker.allows(denied), "{denied} must be denied");
        }
    }

    #[test]
    fn reviewer_kind_reads_and_runs_but_never_edits() {
        for allowed in ["read_file", "search", "repo_map", "run_command"] {
            assert!(ChildKind::Reviewer.allows(allowed), "{allowed} should be allowed");
        }
        for denied in ["edit", "edit_file", "write_file", "plan_create", "remember"] {
            assert!(!ChildKind::Reviewer.allows(denied), "{denied} must be denied");
        }
        assert!(!ChildKind::Reviewer.writes());
        assert!(!ChildKind::Reviewer.reports()); // its prose verdict IS the report
    }

    #[test]
    fn custom_kind_allowlist_and_write_detection() {
        let spec = |tools: &[&str]| {
            ChildKind::Custom(Arc::new(CustomKindSpec {
                name: "docs-hunter".into(),
                cfg: crate::config::CustomKindConfig {
                    tools: tools.iter().map(|s| s.to_string()).collect(),
                    ..Default::default()
                },
                client: None,
            }))
        };
        let read_only = spec(&["read_file", "search"]);
        assert!(read_only.allows("read_file"));
        assert!(!read_only.allows("write_file"));
        assert!(!read_only.writes());
        let writer = spec(&["read_file", "edit", "run_command"]);
        assert!(writer.writes());
        // Empty allowlist = the worker surface.
        let default = spec(&[]);
        assert!(default.allows("write_file"));
        assert!(!default.allows("plan_create"));
        assert!(default.writes());
    }

    /// The forwarder labels tool starts, suppresses streaming + Done, and passes
    /// everything else through — the parent's transcript stays coherent.
    #[tokio::test]
    async fn forwarder_labels_and_suppresses() {
        let (parent_tx, mut parent_rx) = crate::event::channel();
        let child_tx = spawn_labeled_forwarder(parent_tx, "explore#1".into());
        child_tx
            .send(AgentEvent::ToolStart { name: "read_file".into(), args: "p".into() })
            .unwrap();
        child_tx.send(AgentEvent::StreamStart).unwrap();
        child_tx.send(AgentEvent::StreamDelta("hidden".into())).unwrap();
        child_tx.send(AgentEvent::Done("hidden".into())).unwrap();
        child_tx.send(AgentEvent::ToolEnd { ok: true, output: "out".into() }).unwrap();
        drop(child_tx);
        let mut seen = Vec::new();
        while let Some(ev) = parent_rx.recv().await {
            seen.push(ev);
        }
        assert_eq!(seen.len(), 2, "stream + Done suppressed");
        assert!(
            matches!(&seen[0], AgentEvent::ToolStart { name, .. } if name == "explore#1·read_file")
        );
        assert!(matches!(&seen[1], AgentEvent::ToolEnd { ok: true, .. }));
    }
}
