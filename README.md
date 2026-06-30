# Huginn

A self-hosted, **model-agnostic** coding agent — Muninn's brother raven ("thought"
to Muninn's "memory"). Built spine-first from first principles, then refined against
the best ideas from the open-source coding-agent community (aider, SWE-agent, opencode).

## Philosophy

Models are swappable batteries; the **harness** is the durable, owned, learnable
layer — the edit tool, context strategy, verify loop, planning, self-review, memory,
and safety gating. Point Huginn at any OpenAI-compatible endpoint (a local llama.cpp
server, or a frontier provider with an API key) and every model improvement is a free
upgrade. See [ROADMAP.md](ROADMAP.md) for the full CP0→CP10 plan and what shipped.

## What it can do

Agent loop with native tool-calling; anchored ("hashline") edits that don't require
the model to retype code; a verify loop (`run_command`); a tree-sitter repo map; LSP
code-intelligence (diagnostics/hover/goto/references/rename); phased planning with
per-phase git commits; a self-review critic that auto-fixes blocking findings;
cross-session memory; a command-safety policy (classify → ask/allowlist/judge);
session recovery (transient-retry + context-window compaction). Reachable four ways:
**TUI**, one-shot, REPL, and a headless **NATS worker** (delegation from Muninn).

## Install

### Option A — drop-in static binary (Linux x86-64)

A fully static (musl) binary with **no runtime dependencies** — copy it to any
Linux box and run:

```sh
scp dist/huginn-x86_64-linux-musl  you@host:~/.local/bin/huginn
chmod +x ~/.local/bin/huginn
```

Build it yourself with `scripts/build-static.sh` (needs `musl-tools` +
`rustup target add x86_64-unknown-linux-musl`).

### Option B — build from source (any OS/arch)

```sh
cargo build --release
install -m755 target/release/huginn ~/.local/bin/huginn   # optional
```

Rust + a C toolchain (for the tree-sitter grammars). macOS, Windows, and ARM build
the same way; the TUI (ratatui/crossterm) is cross-platform.

## Configure

The **only hard requirement is a model endpoint.** Set it in a config file or via
env vars.

```sh
cp config.example.toml config.toml      # then edit [model].base_url / model / api_key
```

Config precedence: `--config <path>` → `./config.toml` →
`~/.config/huginn/config.toml` → built-in defaults (`http://localhost:8080/v1`).
Env overrides (handy for a different box): `HUGINN_BASE_URL`, `HUGINN_MODEL`,
`HUGINN_API_KEY`. For example, against a local llama.cpp:

```sh
HUGINN_BASE_URL=http://localhost:8080/v1 HUGINN_MODEL=qwen huginn --tui
```

### Optional tools (everything degrades gracefully if missing)

| Tool on PATH | Enables | If missing |
|---|---|---|
| `git` | per-task checkpoints (`/undo`), self-review diff | edits still work; no checkpoint/review |
| `rust-analyzer`, `pyright`, `typescript-language-server`, `gopls` | LSP tools for that language | that language's LSP tools report "not installed" |
| `rustfmt` / `prettier` / `black` / `gofmt` | format-on-edit | edits aren't auto-formatted |

## Run

The workspace defaults to the **current directory** — `cd` into a repo and go (or
pass `--workspace <path>`). File tools are sandboxed to that root.

```sh
# Full-screen TUI cockpit (recommended for interactive work):
cd ~/code/myrepo && huginn --tui

# One-shot:
huginn --workspace ~/code/myrepo "add a doc comment to main.rs"

# Interactive line-REPL:
huginn --workspace ~/code/myrepo

# Headless NATS worker (delegation target for Muninn):
huginn --worker
```

The TUI is a full cockpit: **markdown-rendered answers** (fenced code blocks,
lists, tables), **live token streaming** (with the model's "thinking" preamble
shown dim-italic and the committed answer bright), a **live plan panel** that shows
phases tick off as the agent works, **inline diffs** of every edit/write (red −/
green +), a background **resource/LLM-status bar** (CPU/RAM/GPU/VRAM + whether the
model endpoint is up and which model it's serving), a toggleable **tool panel**
(`F2`) with recent tool calls and timing, and full input-line editing with history.

### TUI keys

Type + `Enter` to send · `Shift+Enter` newline · `←/→` `Home`/`End` edit the line ·
`↑`/`↓` command history · `PgUp`/`PgDn`, `Ctrl+↑`/`Ctrl+↓`, or the mouse wheel scroll ·
`F2` tool panel · `/plan` `/undo`. When a command needs approval, a modal appears —
`←/→` then `Enter`, or `y`/`n`/`a` (approve-all this session). Long input soft-wraps
as you type.

**Stopping vs. quitting.** `Esc` *interrupts* the running turn (it abandons the
in-flight model/tool call immediately; when idle it clears the input line) — it does
**not** quit. `Ctrl-C`/`Ctrl-D` also interrupt while working, and quit when idle.
The clean way to close is **`/exit`** (or `/quit`), which also reaps any servers the
agent left running in the background.

**Steering mid-run.** The input stays live while the agent works — type a message
and `Enter` and it's *folded into the agent's context at its next model step* (not
queued for after), so you can redirect it without stopping: "focus on the parser
bug first", "don't touch the tests", "stop and just show me the diff". Steering
messages show as `↳ steering:` in the transcript.

### Command-safety policy (`[agent] command_policy`)

`run_command` executes shell as you — fine in a trusted session, dangerous
unattended. So every command is first **classified deterministically**, then a
configured **policy** decides its fate. The classifier (`policy.rs`) reads the
*whole* line — each `&&`/`||`/`|`/`;` segment is judged independently, so a chained
`cargo build && rm -rf /` is caught:

| Class | Meaning |
|---|---|
| **Safe** | Every segment leads with an allowlisted read-only/build/VCS-inspection tool (`cargo`, `git status`, `ls`, `pytest`, `gcc`, …), with destructive subcommands filtered out (`git reset`/`checkout`, `cargo publish`, `pip install`, …). |
| **Dangerous** | Any segment matches a known-destructive pattern — `rm -rf`, `dd`, `mkfs`, `sudo`, `git push --force`, `curl … \| sh`, fork bombs, writes to `/dev` or `/etc`, … |
| **Unknown** | Neither clearly safe nor clearly dangerous (a custom script, `docker run`, `mv`). |

The policy then governs what runs:

| Policy | Safe | Unknown / Dangerous |
|---|---|---|
| `ask` *(default)* | runs | interactive approval prompt (denied if headless) |
| `allowlist` | runs | denied — fully non-interactive safe mode |
| `judge` | runs | an **LLM safety judge** decides ALLOW/BLOCK (no human in the loop) |
| `auto` | runs | runs — trusted/sandboxed environments only |

`judge` is what makes Huginn safe to drive headlessly: it mirrors Muninn's
fast-reject-then-judge pipeline, and the judge is **fail-safe** — anything that
isn't a clear `ALLOW` is treated as a block, and the prompt biases toward blocking
when uncertain (a false block just re-routes the agent; a false allow is
irreversible). **Worker mode forces `judge`** regardless of config.

**File-write confinement.** Independently of the command policy, every file tool
resolves paths against the workspace root and **refuses any write or read that
escapes it** (`ctx.resolve()` — `../../etc/passwd` is rejected). Edits are also
syntax-guarded: an edit that would turn a parsing file into a non-parsing one is
refused.

**Known limitations** (this is a heuristic permission layer, *not* a sandbox — see
[ROADMAP.md](ROADMAP.md)):

- **File writes aren't policy-gated.** They're confined to the workspace root, but
  within it any path can be written — there's no per-path write allowlist (e.g. to
  keep an agent from dirtying a test fixture or build output during an eval).
- **No network isolation.** The classifier inspects command *text*, not behaviour;
  a command can still open sockets. Real egress control belongs at the container /
  namespace level, not in Huginn.

## MCP servers (optional)

Huginn is an MCP client: list **Model Context Protocol** servers in config and their
tools join the agent's native toolset (filesystem, git, databases, browsers, your
own services). Both transports are supported — **stdio** (spawn a child process,
the common `npx` case) and **http** (incl. FastMCP streamable-http). Tools are
trust-by-config (configuring a server opts its tools in; each call still shows in
the transcript and log), native tools win on a name clash, and a server that fails
to start is logged and skipped. None configured → zero overhead. See the
`[[mcp_servers]]` examples in `config.example.toml`.

```toml
[[mcp_servers]]
name = "filesystem"
kind = "stdio"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/project"]
```

## Delegation from Muninn (optional)

`huginn --worker` consumes coding jobs off a NATS JetStream work-queue and posts
results back — so "hey, fix X in myrepo" from your phone (via an orchestrator that
speaks NATS) reaches Huginn on the box with the repos. Entirely opt-in; see the `[worker]` block in
`config.example.toml`. Not needed for any local use.
