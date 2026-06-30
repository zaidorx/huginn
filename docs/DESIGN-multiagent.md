# Huginn Multi-Agent Design

*2026-06-11 — synthesized from five reference implementations + the Claude Agent SDK
patterns, sized for a self-hosted agent on a local LLM (Odin, 4×3090).*

## Why

Delegation is the bread and butter of working with agents: an orchestrator that can
fan work out to specialized children keeps its own context lean (children's verbose
tool churn never lands in the parent), parallelizes independent work, and routes
cheap work to cheap models. First concrete consumer: the docs-MCP populate flow
(resolve + ingest documentation without polluting the coding turn).

## What the references taught us

| Source | Load-bearing lessons |
|---|---|
| **oh-my-pi** (`~/code/agent-refs/oh-my-pi`) | In-process subagents (no child processes); `task` tool with flat + batch forms; soft request budget per agent kind (explore=40, default=90) with a steering notice at 1× and graceful abort at 1.5×; recursion depth cap (2) enforced by *filtering the task tool out* of children; yield-reminders; per-agent model with auth-aware fallback to parent's; salvage text on abort ("last activity: …"); agent kinds as markdown + frontmatter. |
| **opencode** (`sst/opencode`) | Agent = schema object {name, description, mode: subagent\|primary, permission ruleset, model, prompt}; child sessions are first-class rows with `parent_id`; child permissions = parent denies ∩ defaults + child overrides — children are denied `task` (no nesting); foreground default, background experimental. |
| **pi** (`earendil-works/pi`) | Two-loop core (steering mid-turn, follow-ups after stop) — Huginn already has this; branch summarization: structured {Goal, Constraints, Progress, Key Decisions, Next Steps} + read/modified file lists survive; hook layering keeps agent-core decoupled from UI. |
| **oh-my-opencode** (Sisyphus) | Specialized roster on **tiered models** (expensive orchestrator / medium executor / cheap searcher); delegation by *category*, not model — harness resolves; BackgroundManager with per-provider FIFO concurrency (default 5) + parent-wake notification; todo-continuation enforcer ("the boulder never stops"); error classification → different recovery per class. |
| **Muninn** (`apps/coabai-muninn`) | Single `agent` router tool keeps the main context lean; `role_allows` tool filter applied at *both* prompt-build and execute time; loop guards: same-tool-3× nudge, failed-round cap, hard round cap; DIRECT_RETURN_TOOLS (don't re-summarize a finished self-contained result); QUALITY/FAST tier clients picked per dispatch. |
| **Claude Agent SDK** | Fresh context per subagent, **summary-only return**; tool allowlist per type; depth 1 hard block; maxTurns; "start simple — add complexity only when simpler solutions demonstrably underperform." |

## Design (Phase 1 — this implementation)

### The one new primitive: `delegate`

```jsonc
delegate({
  "agent": "explore" | "worker",
  "task":  "self-contained instructions…",   // single
  // or
  "tasks": ["…", "…", "…"]                    // parallel fan-out
})
```

- **Not a Registry tool.** It's intercepted in the agent loop (like `run_command`
  authorization) because it needs the Agent's client/MCP/policy. Its ToolDef is
  appended to the defs list only at depth 0.
- Returns one aggregated tool result: per-task status header + each child's **final
  answer only** (the SDK's summary-only rule). Children's intermediate tool output
  never enters the parent context.

### Agent kinds (built-in, Phase 1)

| Kind | Tool surface | Model | Iter cap |
|---|---|---|---|
| `explore` | read-only: read_file, list_files, search, repo_map, lsp_* + MCP (search_docs/list_corpora/read_more) | `agents.explore_model` if set, else parent's | 40 |
| `worker` | everything except: delegate (depth 1), plan_* (PLAN.md belongs to the parent), remember (memory hygiene) | parent's | 40 |

Kind = tool subset + prompt + budget (opencode's agent-as-schema, minus the
ruleset machinery we don't need yet). User-defined kinds in config are Phase 2.

### Isolation & sharing (verified against the code)

Shared via `Arc` (all hot methods take `&self`): **LlmClient**, **McpManager**,
**Lsp** (already Arc inside ToolContext). Cloned: **ToolContext** — except children
get a **fresh empty plan slot** (the parent's PLAN.md is not theirs to advance) while
keeping the shared `spawned` list (so the TUI can still reap servers children
background). Fresh: messages (subagent system prompt + task), Registry (filtered
per kind), fail-streak state. Children get **no steering** and **self_review off**
(the parent is the verifier — oh-my-pi's "subagents don't verify" rule).

### Guardrails

- **Depth 1**: children's tool defs exclude `delegate` (the oh-my-pi/opencode trick —
  absence beats a runtime error).
- **Iteration cap** 40 per child (config `agents.child_max_iterations`).
- **Concurrency cap** default **2** (config `agents.max_concurrent`) — Odin's
  llama-server is one box; a fan-out of 30 would just queue and starve the parent.
  Excess tasks queue FIFO (oh-my-opencode's per-provider semaphore, simplified).
- **Command policy inherited**; approval requests from children flow through the
  existing Approval event. The TUI queues approvals (previously a second concurrent
  request clobbered the first — fixed as part of this work).
- **Failure isolation**: a child error/cap-out becomes a `[failed: …]` entry in the
  aggregated result with whatever partial answer exists (oh-my-pi's salvage rule);
  the parent decides whether to respawn — it never crashes the turn.

### Events / UX

Children emit through a **relabeling forwarder** onto the parent's event channel:
- `ToolStart{name}` → `ToolStart{name: "explore#1·name"}` — child activity shows in
  the transcript and the F2 activity panel with zero TUI schema changes.
- Child streaming (`StreamStart/Delta/End`) is **suppressed** — only tools + result.
- Child `Done` → `Highlight("⤷ explore#1 done: <first line>")`.
- Spawn announced with `Highlight("⤷ delegating to explore#1: <task…>")`.

### Prompt guidance (parent)

A short "Delegation" section in the system prompt: delegate broad read-only
exploration and independent parallelizable subtasks; write **self-contained** task
descriptions (children share no context — spell out paths, APIs, acceptance
criteria); verify children's work yourself; don't delegate trivial single-file edits.

### Config

```toml
[agents]
enabled = true               # delegate tool offered at all
max_concurrent = 2           # parallel children (Odin slots are finite)
child_max_iterations = 40
# explore_model = { base_url = "http://odin:30124/v1", model = "...", max_tokens = 8192 }
```

## Phase 2 — SHIPPED 2026-06-11 (headless autonomy platform)

Reframed around the real goal: Huginn is Muninn's headless coding hands, steered
from Matrix with zero-to-minimal interactivity. The scarce resource isn't
capability, it's **trust** — an autonomous agent that's wrong about "done" is
worse than none. Built in four tracks (commit `1297d0c`, Muninn side `121ffff`):

### A — Trust

- **Structured reports** (`report.rs`): every headless job (and every *writing*
  delegate child) ends by emitting a strict-JSON `JobReport` — `outcome`
  (done/partial/blocked/failed), `summary`, `files_touched`, `verification`,
  `needs_from_user`. Parse is fence/prose-tolerant (brace-scanner, string-aware);
  one retry; honest fallback that never claims verified. `final_report()`.
- **Independent reviewer gate** (`run_job` → `job_epilogue`): when a job reports
  `done` with real file changes, a fresh-context `Reviewer` child (reads + runs
  the build/tests **itself**, cannot edit) verifies the whole-job diff. Reject →
  one repair round (same agent, full context) → re-review → still bad = downgrade
  to `partial` with the unresolved issues in `needs_from_user`. The quality bar
  when no human reviews. Toggle `[agents] review_gate`.
- **Soft budget steering**: converge warning injected at 70% of `max_iterations`;
  exhaustion calls `forced_converge()` (final no-tools summary) instead of erroring
  — a headless caller gets an honest partial, not a crash.

### B — Durability

- **Journal + resume** (`journal.rs`): every message funnels through `push_msg`,
  appended JSONL. Worker jobs journal from message one (`<id>.inflight.jsonl`);
  a crashed worker's `resume_inflight()` scan resumes them on restart (acked-on-
  receipt jobs no longer die with the process). Torn trailing line dropped, not
  fatal. Finished → renamed `.done`/`.failed` as the audit record. TUI sessions
  auto-journal; `huginn --resume` restores the last conversation.
- **Output spill** (`tools.rs::clip_or_spill`): command output over 8 KB is written
  IN FULL to `state/cmd-output/`, represented inline as head+tail+path so the model
  greps the rest — no truncation loss, no context bloat in long autonomous runs.

### C — Scale

- **Background delegation**: `delegate(background=true)` — children run detached
  (shared semaphore), each report injected via `drain_bg()` at a later parent
  step; the turn can't end while any are in flight.
- **Worktree isolation**: `delegate(isolated=true)` — each writing child gets a
  detached `git worktree` (`git.rs::worktree_add`), so parallel writers never
  collide; each report carries adopt/discard commands for its diff.
- **Built-in `reviewer` kind** + **config-defined kinds** (`[agents.kinds.<name>]`:
  prompt/tools/model/max_iterations — overrides built-ins, enables per-kind model
  tiering). Shared `delegate_sem` across all delegate paths.

### D — Remote control

- Jobs accept `events_subject` (Huginn publishes started/highlight/notice/review/
  done/result JSON) and `steer_subject` (token-gated NATS → the agent's existing
  steering channel). Worker `job_events_channel()` / `spawn_steer_bridge()`.
- **Muninn side**: `code_task` relays progress into the room live (capped 25) and
  renders the final reply outcome-first from the report; new `code_task_steer(
  job_id, message)` redirects a running job from Matrix.

Verified end-to-end on the live worker (.29 Muninn ↔ NATS .25 ↔ Zeus worker):
a job wrote+ran a file, streamed 4 progress events, returned a structured report,
and the reviewer child independently re-ran verification before "done" stood.

## Phase 3+ (deferred)

- **Branch summarization** for the parent's own long-context (pi's compaction) —
  Huginn has naive oldest-pair compaction + the output-spill hygiene now; structured
  summaries later.
- **Session adoption/revival** of finished children (oh-my-pi) — resume a child
  with its context intact instead of respawning cold (the journal machinery now
  makes this cheap to add).
- **Matrix-driven interactivity** (Oz's "for later"): a job reporting `blocked`
  could ping for the `needs_from_user` answer and resume on reply — the
  events/steer subjects already carry everything required.

## Reference repos (cloned, shallow)

`~/code/agent-refs/{opencode, hermes-agent, pi, oh-my-pi, oh-my-opencode}` — see the
four study briefs in the 2026-06-11 session for file:line maps of each.
