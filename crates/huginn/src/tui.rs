//! Full-screen ratatui frontend (CP9, brought to Muninn-TUI parity) — Huginn's
//! cockpit when Oz is at the PC. The agent runs in its own task; the UI is just
//! another consumer of the same [`AgentEvent`] stream the console/worker use.
//!
//! Parity features ported from Muninn's TUI: markdown-rendered answers (with
//! fenced code blocks), live token streaming, full input-line editing + command
//! history, multi-line compose (Shift+Enter), mouse-wheel scroll + a scrollbar, a
//! background resource/LLM-status bar, and a toggleable tool panel (F2). Huginn
//! keeps its own command-approval modal and `/plan` `/undo`. Drag-to-select over
//! the transcript copies to the clipboard on release (OSC 52), opencode-style.

use crate::config::Config;
use crate::event::{self, AgentEvent, Decision, EventRx};
use crate::policy::CommandPolicy;
use crate::tui_markdown::render_markdown;
use crate::tui_resources::{self, ResourceSnapshot, SharedResources};
use anyhow::{Context, Result};
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event as CtEvent, EventStream, KeyCode, KeyEventKind,
    KeyModifiers, MouseButton, MouseEventKind,
};
use futures::StreamExt;
use ratatui::prelude::*;
use ratatui::widgets::{
    Block, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap,
};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, Mutex};

/// A request from the UI to the agent task.
enum Cmd {
    Turn(String),
    Plan,
    Undo,
}

/// Signalled by the agent task when a turn finishes (Err carries the message).
struct TurnEnd(Option<String>);

/// A drag selection over the transcript, in absolute screen (col,row) cells.
/// `active` is true while the button is held; on release the highlighted text is
/// read back from the rendered buffer and copied (then the selection is cleared).
#[derive(Clone, Copy)]
struct Selection {
    anchor: (u16, u16),
    cursor: (u16, u16),
    active: bool,
}

/// An approval awaiting the user's pick in the modal.
struct Pending {
    command: String,
    dangerous: bool,
    reply: oneshot::Sender<Decision>,
    choice: usize,
}

/// One block of transcript. `Pre` is pre-styled lines (user echo, tool cards,
/// diffs, notices); `Md` is the final markdown answer (rendered fresh each frame);
/// `Reasoning` is the live streaming block, shown dim-italic while it arrives.
/// Once it's settled (a tool call, a new message, or the final answer follows) it's
/// committed to bright `Md` — a preamble the model writes before its tool calls is
/// real, informative narration, not throwaway thinking, so it shouldn't stay gray.
enum Entry {
    Pre(Line<'static>),
    Md(String),
    Reasoning(String),
}

#[derive(PartialEq)]
enum ToolStatus {
    Running,
    Done,
}

/// A tool invocation tracked for the F2 panel (timing comes from the TUI clock —
/// the event stream doesn't carry durations).
struct ToolExec {
    name: String,
    args: String,
    started_at: Instant,
    status: ToolStatus,
    duration_ms: Option<u64>,
}

struct App {
    blocks: Vec<Entry>,
    streaming: bool,
    input: String,
    cursor_pos: usize, // byte offset into `input`
    scroll: u16,
    follow: bool,
    running: bool,
    spinner: usize,
    model: String,
    workspace: String,
    tools: Vec<String>,
    tool_panel: bool,
    tool_execs: Vec<ToolExec>,
    history: Vec<String>,
    history_index: Option<usize>,
    history_draft: String,
    approval: Option<Pending>,
    /// Approvals that arrived while the modal was already busy (parallel
    /// subagents can ask concurrently) — shown one at a time, FIFO.
    approval_queue: std::collections::VecDeque<Pending>,
    resources: ResourceSnapshot,
    /// False until the first request is sent — drives the welcome splash.
    started: bool,
    quit: bool,
    /// Drag-to-select-and-copy over the transcript (opencode-style).
    selection: Option<Selection>,
    /// Snapshotted from `selection` at mouse-up, so extraction is decoupled from
    /// the live drag state — a new Down/Drag between Up and the next draw can't
    /// corrupt the region to copy.
    release_anchor: (u16, u16),
    release_cursor: (u16, u16),
    /// The transcript pane's last-drawn rect, so the mouse handler knows whether a
    /// click landed in it (and can clamp a drag to its content area).
    transcript_area: Rect,
    /// Set on mouse-up; the next draw reads the selected cells out of the buffer.
    copy_pending: bool,
    /// Text extracted during draw, copied to the clipboard after the frame.
    pending_copy: Option<String>,
    /// A transient status-bar confirmation ("copied N lines"), with its birth time.
    flash: Option<(String, Instant)>,
    /// `/sudo` was entered: the UI loop suspends the TUI, runs `sudo -v` on the
    /// real terminal (password goes keyboard→PAM, never through Huginn), restores.
    sudo_request: bool,
}

/// Welcome-screen raven, shown centered until the first interaction.
const RAVEN: &[&str] = &[
    "         ▄█████▄▄",
    "  ▄▄▄█████████████▄",
    "▄██████████████████▄",
    "▀▀▀▀▀▀▀▀█████████████",
    "         █████████████▄",
    "         ███████████████▄▄",
    "        ███████████████████▄",
    "        █████████████████████▄",
    "         █████▄████████████████",
    "         ▀█████▄▀█████▀▀████████▄",
    "          ▀██████▄███████▀████████▄",
    "           ▀████████████████████████▄",
    "             ▀████████████████████████▄",
    "               ▀█████████████████████▄",
    "                  ▀████████████████████▄",
    "                    ██████████████████████▄",
    "                   ▄███▀      ▀█████████▀███▄▄",
    "              ▄  ▄███▀          ▀████████▄ ▀▀▀",
    "            ▄███████████          ▀████████▄▄",
    "                                    ▀████▀██▀",
];

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

impl App {
    fn new(model: String, workspace: String, tools: Vec<String>) -> Self {
        App {
            blocks: Vec::new(),
            streaming: false,
            input: String::new(),
            cursor_pos: 0,
            scroll: 0,
            follow: true,
            running: false,
            spinner: 0,
            model,
            workspace,
            tools,
            tool_panel: false,
            tool_execs: Vec::new(),
            history: Vec::new(),
            history_index: None,
            history_draft: String::new(),
            approval: None,
            approval_queue: std::collections::VecDeque::new(),
            resources: ResourceSnapshot::default(),
            started: false,
            quit: false,
            selection: None,
            release_anchor: (0, 0),
            release_cursor: (0, 0),
            transcript_area: Rect::default(),
            copy_pending: false,
            pending_copy: None,
            flash: None,
            sudo_request: false,
        }
    }

    /// Append text (possibly multi-line) as styled pre-rendered transcript lines.
    fn push_text(&mut self, text: &str, style: Style) {
        for raw in text.split('\n') {
            self.blocks
                .push(Entry::Pre(Line::from(Span::styled(raw.to_string(), style))));
        }
        self.follow = true;
    }

    /// Commit a settled streamed block: convert a non-empty trailing `Reasoning`
    /// (a finished preamble) into bright `Md` so it reads clearly. Called when the
    /// next thing starts after a stream (a tool call), so only the block currently
    /// streaming stays dim. No-op otherwise.
    fn commit_streamed(&mut self) {
        if let Some(Entry::Reasoning(s)) = self.blocks.last_mut() {
            if s.is_empty() {
                return;
            }
            let text = std::mem::take(s);
            *self.blocks.last_mut().unwrap() = Entry::Md(text);
        }
    }

    /// Flatten blocks into rendered lines (markdown blocks rendered fresh).
    fn transcript(&self) -> Vec<Line<'static>> {
        let mut out: Vec<Line<'static>> = Vec::new();
        for b in &self.blocks {
            match b {
                Entry::Pre(l) => out.push(l.clone()),
                Entry::Md(s) => out.extend(render_markdown(s)),
                Entry::Reasoning(s) => out.extend(dim_italic(render_markdown(s))),
            }
        }
        out
    }

    fn on_agent_event(&mut self, ev: AgentEvent) {
        let dim = Style::default().fg(Color::DarkGray);
        match ev {
            AgentEvent::ToolStart { name, args } => {
                // The preamble the model streamed before this tool call is settled
                // narration → commit it to bright markdown instead of leaving it dim.
                self.commit_streamed();
                self.push_text(
                    &format!("  ⚙ {name}({})", truncate(&args, 100)),
                    Style::default().fg(Color::Cyan),
                );
                self.tool_execs.push(ToolExec {
                    name,
                    args: truncate(&args, 40),
                    started_at: Instant::now(),
                    status: ToolStatus::Running,
                    duration_ms: None,
                });
                if self.tool_execs.len() > 12 {
                    self.tool_execs.remove(0);
                }
            }
            AgentEvent::ToolEnd { ok, output } => {
                let mut lines = output.lines();
                if let Some(first) = lines.next() {
                    if !first.is_empty() {
                        let style = if ok { dim } else { Style::default().fg(Color::Red) };
                        self.push_text(&format!("    ↳ {}", truncate(first, 200)), style);
                    }
                    // A few more lines of context (stdout/preview), always dim.
                    for extra in lines.take(3) {
                        self.push_text(&format!("      {}", truncate(extra, 200)), dim);
                    }
                }
                if let Some(e) = self
                    .tool_execs
                    .iter_mut()
                    .rev()
                    .find(|e| e.status == ToolStatus::Running)
                {
                    e.duration_ms = Some(e.started_at.elapsed().as_millis() as u64);
                    e.status = ToolStatus::Done;
                }
            }
            AgentEvent::Plan(md) => {
                self.push_text("  ─── plan ───", Style::default().fg(Color::Magenta));
                for line in md.lines() {
                    let style = if line.contains("[x]") {
                        Style::default().fg(Color::Green)
                    } else if line.contains("[ ]") {
                        Style::default().fg(Color::Yellow)
                    } else if line.starts_with('#') || line.contains("Goal") {
                        Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
                    } else {
                        dim
                    };
                    self.push_text(&format!("  {line}"), style);
                }
            }
            AgentEvent::Diff { path, removed, added } => {
                self.push_text(&format!("  ± {path}"), Style::default().fg(Color::Cyan));
                for l in &removed {
                    if let Some(marker) = l.strip_prefix('…') {
                        self.push_text(&format!("      …{marker}"), dim);
                    } else {
                        self.push_text(&format!("    - {}", truncate(l, 160)), Style::default().fg(Color::Red));
                    }
                }
                for l in &added {
                    if let Some(marker) = l.strip_prefix('…') {
                        self.push_text(&format!("      …{marker}"), dim);
                    } else {
                        self.push_text(&format!("    + {}", truncate(l, 160)), Style::default().fg(Color::Green));
                    }
                }
            }
            AgentEvent::Notice(m) => self.push_text(&format!("  {m}"), dim),
            AgentEvent::Highlight(m) => self.push_text(
                &format!("  {m}"),
                Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
            ),
            AgentEvent::Review(m) => {
                self.push_text(&format!("  {m}"), Style::default().fg(Color::Yellow))
            }
            AgentEvent::Judge { command, allowed } => {
                self.push_text(&format!("  ⚖ judging: {}", truncate(&command, 80)), dim);
                self.push_text(
                    &format!("    ↳ judge: {}", if allowed { "ALLOW" } else { "BLOCK" }),
                    if allowed {
                        Style::default().fg(Color::Green)
                    } else {
                        Style::default().fg(Color::Red)
                    },
                );
            }
            AgentEvent::Approval { command, dangerous, reply } => {
                let pending = Pending { command, dangerous, reply, choice: 0 };
                if self.approval.is_some() {
                    // Another request is on screen (parallel subagents) — queue it;
                    // overwriting would drop the first reply sender (= silent deny).
                    self.approval_queue.push_back(pending);
                } else {
                    self.approval = Some(pending);
                }
            }
            AgentEvent::StreamStart => {
                if self.streaming {
                    // A retry — discard the partial reply.
                    if let Some(Entry::Reasoning(s)) = self.blocks.last_mut() {
                        s.clear();
                    }
                } else {
                    self.blocks.push(Entry::Pre(Line::from("")));
                    self.blocks.push(Entry::Reasoning(String::new()));
                    self.streaming = true;
                }
                self.follow = true;
            }
            AgentEvent::StreamDelta(text) => {
                if self.streaming {
                    if let Some(Entry::Reasoning(s)) = self.blocks.last_mut() {
                        s.push_str(&text);
                    }
                    self.follow = true;
                }
            }
            AgentEvent::StreamEnd => {
                self.streaming = false;
            }
            AgentEvent::Done(answer) => {
                self.streaming = false;
                // The final answer is the trailing streamed (dim) block — promote it
                // in place to the committed bright markdown, now carrying the
                // self-review verdict suffix. (Preambles were already committed when
                // their tool calls started, so a trailing Reasoning here is the answer.)
                // If it wasn't streamed at all, append it fresh.
                if matches!(self.blocks.last(), Some(Entry::Reasoning(s)) if !s.is_empty()) {
                    *self.blocks.last_mut().unwrap() = Entry::Md(answer);
                } else {
                    self.blocks.push(Entry::Pre(Line::from("")));
                    self.blocks.push(Entry::Md(answer));
                }
                self.follow = true;
            }
            AgentEvent::Flush(ack) => {
                let _ = ack.send(());
            }
        }
    }

    fn approval_options(&self) -> Vec<&'static str> {
        match &self.approval {
            Some(p) if p.dangerous => vec!["No", "Yes"],
            Some(_) => vec!["No", "Yes", "All session"],
            None => vec![],
        }
    }

    fn resolve_approval(&mut self, approved: bool, all: bool) {
        if let Some(p) = self.approval.take() {
            let decision = match (approved, all) {
                (true, true) => Decision::Session,
                (true, false) => Decision::Once,
                (false, _) => Decision::Deny,
            };
            let _ = p.reply.send(decision);
            let verdict = if approved { "approved" } else { "denied" };
            self.push_text(
                &format!("  ▸ {verdict}{}: {}", if all { " (all session)" } else { "" }, truncate(&p.command, 80)),
                Style::default().fg(if approved { Color::Green } else { Color::Red }),
            );
            // Surface the next queued request (parallel subagents), if any.
            self.approval = self.approval_queue.pop_front();
        }
    }

    // --- Input editing -----------------------------------------------------

    fn insert_char(&mut self, c: char) {
        if self.history_index.is_some() {
            self.history_index = None;
            self.history_draft.clear();
        }
        self.input.insert(self.cursor_pos, c);
        self.cursor_pos += c.len_utf8();
    }

    fn backspace(&mut self) {
        if self.cursor_pos > 0 {
            let prev = self.input[..self.cursor_pos]
                .char_indices()
                .last()
                .map(|(i, _)| i)
                .unwrap_or(0);
            self.input.remove(prev);
            self.cursor_pos = prev;
        }
    }

    fn delete(&mut self) {
        if self.cursor_pos < self.input.len() {
            self.input.remove(self.cursor_pos);
        }
    }

    fn cursor_left(&mut self) {
        if self.cursor_pos > 0 {
            self.cursor_pos = self.input[..self.cursor_pos]
                .char_indices()
                .last()
                .map(|(i, _)| i)
                .unwrap_or(0);
        }
    }

    fn cursor_right(&mut self) {
        if self.cursor_pos < self.input.len() {
            self.cursor_pos = self.input[self.cursor_pos..]
                .char_indices()
                .nth(1)
                .map(|(i, _)| self.cursor_pos + i)
                .unwrap_or(self.input.len());
        }
    }

    fn history_back(&mut self) {
        if self.history.is_empty() {
            return;
        }
        match self.history_index {
            None => {
                self.history_draft = self.input.clone();
                let idx = self.history.len() - 1;
                self.history_index = Some(idx);
                self.input = self.history[idx].clone();
            }
            Some(idx) if idx > 0 => {
                self.history_index = Some(idx - 1);
                self.input = self.history[idx - 1].clone();
            }
            _ => return,
        }
        self.cursor_pos = self.input.len();
    }

    fn history_forward(&mut self) {
        match self.history_index {
            Some(idx) if idx + 1 < self.history.len() => {
                self.history_index = Some(idx + 1);
                self.input = self.history[idx + 1].clone();
                self.cursor_pos = self.input.len();
            }
            Some(_) => {
                self.history_index = None;
                self.input = self.history_draft.clone();
                self.cursor_pos = self.input.len();
            }
            None => {}
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    let one = s.replace('\n', " ");
    if one.chars().count() > max {
        let head: String = one.chars().take(max).collect();
        format!("{head}…")
    } else {
        one
    }
}

/// Restyle rendered markdown as dim-italic "thinking" with a left gutter, so
/// streamed reasoning reads as secondary to the committed answer.
fn dim_italic(lines: Vec<Line<'static>>) -> Vec<Line<'static>> {
    let gutter = Style::default().fg(Color::DarkGray);
    let style = Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC);
    lines
        .into_iter()
        .map(|l| {
            let mut spans: Vec<Span<'static>> = vec![Span::styled("▏", gutter)];
            for s in l.spans {
                spans.push(Span::styled(s.content, style));
            }
            Line::from(spans)
        })
        .collect()
}

/// Entry point: set up the terminal, spawn the agent + resource monitor, run the UI.
pub async fn run(cfg: Config, workspace: &Path, resume: bool) -> Result<()> {
    let model = format!("{} @ {}", cfg.model.model, cfg.model.base_url);
    let ws_display = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf())
        .display()
        .to_string();

    // Build the agent with an event sink the UI consumes.
    let (ev_tx, ev_rx) = event::channel();
    let mut agent = crate::build_agent(
        &cfg,
        workspace,
        CommandPolicy::parse(&cfg.agent.command_policy),
        false,
        ev_tx.clone(),
    )
    .await?;
    let tool_names = agent.tool_names();

    // Session durability: every message is journaled; `--resume` reloads the
    // previous session's conversation so a binary swap / crash / accidental
    // close costs nothing. Without --resume the previous session is rolled to
    // `session.prev.jsonl` (one level of "oops").
    let session_path = crate::journal::session_path();
    let mut resumed = 0usize;
    if resume && session_path.exists() {
        match crate::journal::Journal::load(&session_path) {
            Ok((_, msgs)) => {
                resumed = msgs.len();
                agent.restore_messages(msgs);
            }
            Err(e) => crate::log!("warn", "session resume failed: {e:#}"),
        }
    } else if session_path.exists() {
        let prev = crate::journal::state_dir().join("session.prev.jsonl");
        let _ = std::fs::rename(&session_path, prev);
    }
    if resume && resumed > 0 {
        // Resumed: append to the same file (history already on disk).
        match crate::journal::Journal::open_append(session_path.clone()) {
            Ok(j) => agent.attach_journal(j, false),
            Err(e) => crate::log!("warn", "session journal reopen failed: {e:#}"),
        }
    } else {
        let meta = crate::journal::JournalMeta {
            id: "tui-session".to_string(),
            workspace: ws_display.clone(),
            ..Default::default()
        };
        match crate::journal::Journal::create(session_path, &meta) {
            Ok(j) => agent.attach_journal(j, true),
            Err(e) => crate::log!("warn", "session journal create failed: {e:#}"),
        }
    }
    if resumed > 0 {
        let _ = ev_tx.send(AgentEvent::Notice(format!(
            "↻ resumed previous session ({resumed} messages of context restored)"
        )));
    }

    // Mid-run steering: the UI sends messages here while a turn is in flight; the
    // agent loop folds them into the conversation at its next model step.
    let steer_tx = agent.attach_steering();
    // Process groups of any servers the agent backgrounds — reaped on exit so a
    // dev server doesn't outlive the TUI.
    let spawned = agent.spawned_groups();

    // Background resource + LLM-status monitor.
    let resources: SharedResources = Arc::new(Mutex::new(ResourceSnapshot::default()));
    tui_resources::spawn_monitor(
        resources.clone(),
        Duration::from_secs(2),
        Some(tui_resources::models_url(&cfg.model.base_url)),
        cfg.model.api_key.clone(),
    );

    // Agent task: pull commands, run them, signal turn-end.
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Cmd>();
    let (end_tx, end_rx) = mpsc::unbounded_channel::<TurnEnd>();
    // Esc/Ctrl-C while a turn runs signals here; the task races it against the
    // turn, so dropping the in-flight future aborts the live LLM stream at once.
    let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel::<()>();
    let ev_for_agent = ev_tx.clone();
    let agent_task = tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                Cmd::Turn(input) => {
                    // Discard any cancel that arrived between turns so it can't
                    // immediately kill the one we're about to start.
                    while cancel_rx.try_recv().is_ok() {}
                    tokio::select! {
                        res = agent.run_turn(&input) => {
                            let _ = end_tx.send(TurnEnd(res.err().map(|e| format!("{e:#}"))));
                        }
                        _ = cancel_rx.recv() => {
                            // Future dropped → in-flight LLM/tool call abandoned. Any
                            // dangling tool calls are repaired at the next turn's start.
                            let _ = end_tx.send(TurnEnd(None));
                        }
                    }
                }
                Cmd::Plan => {
                    let _ = ev_for_agent.send(AgentEvent::Notice(agent.show_plan()));
                    let _ = end_tx.send(TurnEnd(None));
                }
                Cmd::Undo => {
                    let msg = match agent.undo() {
                        Ok(m) => m,
                        Err(e) => format!("undo failed: {e:#}"),
                    };
                    let _ = ev_for_agent.send(AgentEvent::Notice(msg));
                    let _ = end_tx.send(TurnEnd(None));
                }
            }
        }
    });

    let mut terminal = ratatui::init();
    let _ = crossterm::execute!(std::io::stdout(), EnableMouseCapture);
    let app = App::new(model, ws_display, tool_names);
    let result = ui_loop(
        &mut terminal, app, ev_rx, cmd_tx, steer_tx, cancel_tx, end_rx, resources,
    )
    .await;
    let _ = crossterm::execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();

    agent_task.abort();
    // Reap any servers the agent backgrounded so they don't outlive the TUI.
    reap_spawned(&spawned);
    result
}

/// SIGTERM the process groups of anything the agent backgrounded (dev servers,
/// etc.) so closing the TUI doesn't leave orphans. Each command ran in its own
/// group, so targeting `-<pgid>` hits the command and its children but never
/// Huginn. Best-effort: a group that already exited just yields ESRCH.
fn reap_spawned(spawned: &std::sync::Arc<std::sync::Mutex<Vec<u32>>>) {
    #[cfg(unix)]
    {
        let pgids = spawned.lock().map(|g| g.clone()).unwrap_or_default();
        for pgid in pgids {
            let _ = std::process::Command::new("kill")
                .arg("-TERM")
                .arg(format!("-{pgid}"))
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn ui_loop(
    terminal: &mut ratatui::DefaultTerminal,
    mut app: App,
    mut ev_rx: EventRx,
    cmd_tx: mpsc::UnboundedSender<Cmd>,
    steer_tx: mpsc::UnboundedSender<String>,
    cancel_tx: mpsc::UnboundedSender<()>,
    mut end_rx: mpsc::UnboundedReceiver<TurnEnd>,
    resources: SharedResources,
) -> Result<()> {
    let mut keys = EventStream::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(120));

    loop {
        if let Ok(snap) = resources.try_lock() {
            app.resources = snap.clone();
        }
        terminal.draw(|f| draw(f, &mut app)).context("drawing TUI")?;
        if app.quit {
            return Ok(());
        }
        // A selection was released: its text was lifted out of the buffer during
        // the draw above. Copy it (OSC 52 → terminal owns the clipboard) and flash.
        if let Some(text) = app.pending_copy.take() {
            if !text.is_empty() {
                copy_to_clipboard(&text);
                let n = text.lines().count();
                app.flash = Some((
                    format!("copied {n} line{} to clipboard", if n == 1 { "" } else { "s" }),
                    Instant::now(),
                ));
            }
        }

        // /sudo: hand the real terminal back to sudo so the password goes
        // keyboard→PAM directly — it never enters Huginn, the conversation, or a
        // log. On success sudo caches a ~15-min timestamp for this tty, which the
        // agent's child commands share.
        if app.sudo_request {
            app.sudo_request = false;
            run_sudo_validate(terminal, &mut app);
        }

        tokio::select! {
            maybe_key = keys.next() => {
                match maybe_key {
                    Some(Ok(CtEvent::Key(key))) if key.kind != KeyEventKind::Release => {
                        handle_key(&mut app, key, &cmd_tx, &steer_tx, &cancel_tx);
                    }
                    Some(Ok(CtEvent::Mouse(m))) => handle_mouse(&mut app, m),
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => return Ok(()),
                }
            }
            Some(ev) = ev_rx.recv() => app.on_agent_event(ev),
            Some(TurnEnd(err)) = end_rx.recv() => {
                app.running = false;
                if let Some(e) = err {
                    app.push_text(&format!("error: {e}"), Style::default().fg(Color::Red));
                }
            }
            _ = ticker.tick() => {
                if app.running { app.spinner = (app.spinner + 1) % SPINNER.len(); }
                if let Some((_, born)) = &app.flash {
                    if born.elapsed() > Duration::from_millis(2500) { app.flash = None; }
                }
            }
        }
    }
}

/// Mouse: wheel scrolls; left-drag selects transcript text and copies it on
/// release (a plain click just stops auto-follow and clears any selection).
fn handle_mouse(app: &mut App, m: crossterm::event::MouseEvent) {
    match m.kind {
        MouseEventKind::ScrollUp => {
            app.follow = false;
            app.scroll = app.scroll.saturating_sub(3);
        }
        MouseEventKind::ScrollDown => app.scroll = app.scroll.saturating_add(3),
        MouseEventKind::Down(MouseButton::Left) => {
            app.follow = false;
            app.copy_pending = false; // cancel any pending extraction — user started fresh
            app.selection = if point_in_transcript(app, m.column, m.row) {
                Some(Selection {
                    anchor: (m.column, m.row),
                    cursor: (m.column, m.row),
                    active: true,
                })
            } else {
                None
            };
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if let Some(sel) = &mut app.selection {
                if sel.active {
                    sel.cursor = (m.column, m.row);
                }
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if let Some(sel) = &mut app.selection {
                if sel.active {
                    sel.active = false;
                    if sel.anchor == sel.cursor {
                        app.selection = None; // a click, not a drag → deselect
                    } else {
                        // Snapshot the final coordinates so extraction is decoupled
                        // from `selection` — a new Down/Drag between now and the
                        // next draw can't corrupt the region to copy.
                        app.release_anchor = sel.anchor;
                        app.release_cursor = sel.cursor;
                        app.copy_pending = true;
                    }
                }
            }
        }
        _ => {}
    }
}

/// Is (x,y) inside the transcript pane's content area (inside its border)?
fn point_in_transcript(app: &App, x: u16, y: u16) -> bool {
    let a = app.transcript_area;
    a.width > 2
        && a.height > 2
        && x > a.x
        && x < a.x + a.width - 1
        && y > a.y
        && y < a.y + a.height - 1
}

fn handle_key(
    app: &mut App,
    key: crossterm::event::KeyEvent,
    cmd_tx: &mpsc::UnboundedSender<Cmd>,
    steer_tx: &mpsc::UnboundedSender<String>,
    cancel_tx: &mpsc::UnboundedSender<()>,
) {
    // Modal approval grabs all input.
    if app.approval.is_some() {
        let n = app.approval_options().len();
        match key.code {
            KeyCode::Left | KeyCode::Char('h') => {
                if let Some(p) = &mut app.approval {
                    p.choice = (p.choice + n - 1) % n;
                }
            }
            KeyCode::Right | KeyCode::Char('l') => {
                if let Some(p) = &mut app.approval {
                    p.choice = (p.choice + 1) % n;
                }
            }
            KeyCode::Char('y') => app.resolve_approval(true, false),
            KeyCode::Char('n') | KeyCode::Esc => app.resolve_approval(false, false),
            KeyCode::Char('a') => {
                let all_ok = !app.approval.as_ref().map(|p| p.dangerous).unwrap_or(true);
                if all_ok {
                    app.resolve_approval(true, true);
                }
            }
            KeyCode::Enter => {
                let choice = app.approval.as_ref().map(|p| p.choice).unwrap_or(0);
                match choice {
                    1 => app.resolve_approval(true, false),
                    2 => app.resolve_approval(true, true),
                    _ => app.resolve_approval(false, false),
                }
            }
            _ => {}
        }
        return;
    }

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    match key.code {
        // Esc interrupts a running turn; when idle it clears the input line. It
        // never quits — the clean closer is `/exit` (or `/quit`).
        KeyCode::Esc => {
            if app.running {
                interrupt(app, cancel_tx);
            } else {
                app.input.clear();
                app.cursor_pos = 0;
            }
        }
        // Ctrl-C / Ctrl-D interrupt a running turn; when idle they quit (a keyboard
        // escape hatch so you're never trapped).
        KeyCode::Char('c' | 'd') if ctrl => {
            if app.running {
                interrupt(app, cancel_tx);
            } else {
                app.quit = true;
            }
        }
        KeyCode::F(2) => app.tool_panel = !app.tool_panel,
        KeyCode::Char('u') if ctrl => {
            app.input.clear();
            app.cursor_pos = 0;
        }
        // Scroll (Ctrl+arrows + PgUp/PgDn); plain arrows are history/cursor.
        KeyCode::Up if ctrl => {
            app.follow = false;
            app.scroll = app.scroll.saturating_sub(3);
        }
        KeyCode::Down if ctrl => app.scroll = app.scroll.saturating_add(3),
        KeyCode::PageUp => {
            app.follow = false;
            app.scroll = app.scroll.saturating_sub(10);
        }
        KeyCode::PageDown => app.scroll = app.scroll.saturating_add(10),
        KeyCode::Char(c) => app.insert_char(c),
        KeyCode::Backspace => app.backspace(),
        KeyCode::Delete => app.delete(),
        KeyCode::Left => app.cursor_left(),
        KeyCode::Right => app.cursor_right(),
        KeyCode::Home => app.cursor_pos = 0,
        KeyCode::End => app.cursor_pos = app.input.len(),
        KeyCode::Up => {
            if app.input.contains('\n') {
                app.cursor_pos = 0;
            } else {
                app.history_back();
            }
        }
        KeyCode::Down => {
            if app.input.contains('\n') {
                app.cursor_pos = app.input.len();
            } else {
                app.history_forward();
            }
        }
        KeyCode::Enter if shift => {
            app.input.insert(app.cursor_pos, '\n');
            app.cursor_pos += 1;
        }
        KeyCode::Enter => submit(app, cmd_tx, steer_tx),
        _ => {}
    }
}

/// Interrupt the running turn: echo a marker and signal the agent task, which
/// abandons the in-flight LLM/tool call. `app.running` clears when the resulting
/// `TurnEnd` arrives.
fn interrupt(app: &mut App, cancel_tx: &mpsc::UnboundedSender<()>) {
    app.push_text(
        "  ⛔ interrupted",
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
    );
    let _ = cancel_tx.send(());
}

/// Handle a submitted line. Three paths: quit (any time), steer the in-flight
/// turn (while running — the message is folded into the agent's context at its
/// next model step), or start a new turn / command (when idle).
fn submit(app: &mut App, cmd_tx: &mpsc::UnboundedSender<Cmd>, steer_tx: &mpsc::UnboundedSender<String>) {
    let input = app.input.trim().to_string();
    if input.is_empty() {
        return;
    }
    app.started = true; // dismiss the welcome splash
    app.input.clear();
    app.cursor_pos = 0;
    if app.history.last().map(String::as_str) != Some(input.as_str()) {
        app.history.push(input.clone());
    }
    app.history_index = None;
    app.history_draft.clear();

    // Quit works whether or not a turn is running.
    if matches!(input.as_str(), "/quit" | "/exit") {
        app.quit = true;
        return;
    }

    // /sudo also works mid-turn — its whole point is unblocking a running turn
    // whose command just failed for lack of sudo credentials. The UI loop picks
    // the flag up and does the suspend/validate/restore dance.
    if input == "/sudo" {
        app.push_text(
            "you> /sudo",
            Style::default().fg(Color::Blue).add_modifier(Modifier::BOLD),
        );
        app.sudo_request = true;
        return;
    }

    // A turn is in flight → steer it instead of blocking. The agent picks the
    // message up at its next step; we echo it immediately so it's visible.
    if app.running {
        app.push_text(
            &format!("↳ steering: {input}"),
            Style::default().fg(Color::Magenta).add_modifier(Modifier::BOLD),
        );
        let _ = steer_tx.send(input);
        return;
    }

    match input.as_str() {
        "/init" => {
            app.push_text(
                "you> /init",
                Style::default().fg(Color::Blue).add_modifier(Modifier::BOLD),
            );
            let _ = cmd_tx.send(Cmd::Turn(crate::INIT_TASK.to_string()));
            app.running = true;
        }
        "/plan" => {
            let _ = cmd_tx.send(Cmd::Plan);
            app.running = true;
        }
        "/undo" => {
            app.push_text("you> /undo", Style::default().fg(Color::Blue));
            let _ = cmd_tx.send(Cmd::Undo);
            app.running = true;
        }
        _ => {
            app.push_text(
                &format!("you> {input}"),
                Style::default().fg(Color::Blue).add_modifier(Modifier::BOLD),
            );
            let _ = cmd_tx.send(Cmd::Turn(input));
            app.running = true;
        }
    }
}

fn draw(f: &mut Frame, app: &mut App) {
    // Height accounts for soft-wrapping: usable text width = full width minus the
    // box borders (2) and the 2-col prompt gutter. The input box spans the full
    // terminal width, so f.area().width matches the box's eventual width.
    let usable = (f.area().width as usize).saturating_sub(4).max(1);
    let (input_rows, _, _) = wrap_input(&app.input, app.cursor_pos, usable);
    let input_h = (input_rows.len() as u16 + 2).min(12);

    let tool_h = if app.tool_panel {
        2 + 1 + 1 + app.tool_execs.len().min(6) as u16 // borders + header + sep + rows
    } else {
        0
    };

    let mut constraints = vec![Constraint::Min(3)]; // transcript
    if tool_h > 0 {
        constraints.push(Constraint::Length(tool_h));
    }
    constraints.push(Constraint::Length(input_h));
    constraints.push(Constraint::Length(1)); // resources
    constraints.push(Constraint::Length(1)); // status

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(f.area());

    let mut idx = 0;
    draw_transcript(f, chunks[idx], app);
    idx += 1;
    if tool_h > 0 {
        draw_tool_panel(f, chunks[idx], app);
        idx += 1;
    }
    draw_input(f, chunks[idx], app);
    idx += 1;
    draw_resources(f, chunks[idx], &app.resources);
    idx += 1;
    draw_status(f, chunks[idx], app);

    if app.approval.is_some() {
        draw_approval(f, app);
    }
}

/// The welcome screen: the raven centered in the transcript pane, with the
/// wordmark and a hint, shown until the first request is sent.
fn draw_splash(f: &mut Frame, area: Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            format!(" Huginn · {} ", truncate(&app.workspace, 60)),
            Style::default().fg(Color::Magenta).add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let w = inner.width as usize;
    // Pad the art uniformly (preserve its shape); center text lines individually.
    let art_w = RAVEN.iter().map(|r| r.chars().count()).max().unwrap_or(0);
    let art_pad = " ".repeat(w.saturating_sub(art_w) / 2);
    let center = |s: &str| " ".repeat(w.saturating_sub(s.chars().count()) / 2);

    let raven = Style::default().fg(Color::Gray);
    let mut lines: Vec<Line> = Vec::new();
    for &row in RAVEN {
        lines.push(Line::from(Span::styled(format!("{art_pad}{row}"), raven)));
    }
    lines.push(Line::from(""));
    let wm = "H U G I N N";
    lines.push(Line::from(Span::styled(
        format!("{}{wm}", center(wm)),
        Style::default().fg(Color::Magenta).add_modifier(Modifier::BOLD),
    )));
    let tag = "the coding raven — thought to Muninn's memory";
    lines.push(Line::from(Span::styled(
        format!("{}{tag}", center(tag)),
        Style::default().fg(Color::DarkGray),
    )));
    lines.push(Line::from(""));
    let hint = "type a request and press Enter to begin";
    lines.push(Line::from(Span::styled(
        format!("{}{hint}", center(hint)),
        Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
    )));

    // Vertical centering.
    let top = (inner.height as usize).saturating_sub(lines.len()) / 2;
    let mut padded: Vec<Line> = (0..top).map(|_| Line::from("")).collect();
    padded.extend(lines);
    f.render_widget(Paragraph::new(padded), inner);
}

fn draw_transcript(f: &mut Frame, area: Rect, app: &mut App) {
    app.transcript_area = area;
    if !app.started {
        draw_splash(f, area, app);
        return;
    }
    let mut lines = app.transcript();
    if app.running && !app.streaming {
        let spin = SPINNER[app.spinner];
        lines.push(Line::from(vec![
            Span::styled(format!("  {spin} "), Style::default().fg(Color::Green)),
            Span::styled("working…", Style::default().fg(Color::Green).add_modifier(Modifier::ITALIC)),
        ]));
    }

    let inner_w = area.width.saturating_sub(2).max(1);
    let inner_h = area.height.saturating_sub(2);
    // Exact rendered height (ratatui's own word-wrap), not an estimate: a hard
    // char-count division undercounts word wrap, which clamps max_scroll short
    // and strands the last rows below an unreachable fold.
    let para = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total = para.line_count(inner_w).min(u16::MAX as usize) as u16;
    let max_scroll = total.saturating_sub(inner_h);
    let scroll = if app.follow { max_scroll } else { app.scroll.min(max_scroll) };
    app.scroll = scroll;
    if scroll >= max_scroll {
        app.follow = true;
    }

    let title = format!(" Huginn · {} ", truncate(&app.workspace, 60));
    let para = para
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    title,
                    Style::default().fg(Color::Magenta).add_modifier(Modifier::BOLD),
                )),
        )
        .scroll((scroll, 0));
    f.render_widget(para, area);

    if total > inner_h {
        let mut sb = ScrollbarState::new(max_scroll as usize).position(scroll as usize);
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None),
            area.inner(Margin { vertical: 1, horizontal: 0 }),
            &mut sb,
        );
    }

    // Selection overlay: highlight the dragged region, and on release lift its
    // text straight out of the just-rendered cell buffer (so it matches exactly
    // what's on screen — no need to re-derive ratatui's word wrapping).
    apply_selection(f, area, app);
}

/// Highlight the selected cells in the transcript and, when a copy is pending,
/// collect their text (row by row, trailing spaces trimmed) into `pending_copy`.
fn apply_selection(f: &mut Frame, area: Rect, app: &mut App) {
    if area.width <= 2 || area.height <= 2 {
        return;
    }

    // When copy_pending is set, use the snapshotted release coordinates so that
    // a new Down/Drag between Up and this draw can't corrupt the extracted region.
    // Otherwise, render the live-drag highlight (only when the selection is active).
    let (anchor, cursor) = if app.copy_pending {
        (app.release_anchor, app.release_cursor)
    } else {
        let Some(sel) = app.selection else { return };
        if !sel.active {
            return; // stale/inactive — no highlight, no extraction
        }
        (sel.anchor, sel.cursor)
    };

    // Content area inside the border.
    let (x0, y0) = (area.x + 1, area.y + 1);
    let (x1, y1) = (area.x + area.width - 2, area.y + area.height - 2);
    let clamp = |(x, y): (u16, u16)| (x.clamp(x0, x1), y.clamp(y0, y1));
    let a = clamp(anchor);
    let b = clamp(cursor);
    // Reading order: top-to-bottom, then left-to-right.
    let (start, end) = if (a.1, a.0) <= (b.1, b.0) { (a, b) } else { (b, a) };

    let extracting = app.copy_pending;
    let mut rows: Vec<String> = Vec::new();
    let buf = f.buffer_mut();
    for y in start.1..=end.1 {
        let left = if y == start.1 { start.0 } else { x0 };
        let right = if y == end.1 { end.0 } else { x1 };
        if left > right {
            continue;
        }
        let mut row = String::new();
        for x in left..=right {
            if let Some(cell) = buf.cell_mut((x, y)) {
                if extracting {
                    row.push_str(cell.symbol());
                }
                cell.set_style(Style::default().bg(Color::Blue).fg(Color::White));
            }
        }
        if extracting {
            rows.push(row.trim_end().to_string());
        }
    }

    if extracting {
        app.pending_copy = Some(rows.join("\n"));
        app.copy_pending = false;
        // Don't touch app.selection here — it may already be a fresh drag.
        // The copy_pending guard + release_*/release_cursor prevent re-extraction.
    }
}

fn draw_tool_panel(f: &mut Frame, area: Rect, app: &App) {
    let dim = Style::default().fg(Color::DarkGray);
    let mut lines: Vec<Line> = Vec::new();
    let available = if app.tools.is_empty() {
        "—".to_string()
    } else {
        app.tools.join("  ")
    };
    lines.push(Line::from(vec![
        Span::styled(" Available: ", dim),
        Span::styled(truncate(&available, 200), Style::default().fg(Color::Gray)),
    ]));
    lines.push(Line::from(Span::styled(
        " ────────────────────────────────────────────",
        dim,
    )));

    for e in app.tool_execs.iter().rev().take(6) {
        let emoji = emoji_for(&e.name);
        let (txt, st) = match e.status {
            ToolStatus::Running => (
                format!("running  {:.1}s", e.started_at.elapsed().as_secs_f32()),
                Style::default().fg(Color::Yellow),
            ),
            ToolStatus::Done => {
                let ms = e.duration_ms.unwrap_or(0);
                let t = if ms >= 1000 {
                    format!("{:.1}s", ms as f64 / 1000.0)
                } else {
                    format!("{ms}ms")
                };
                (format!("done     {t}"), Style::default().fg(Color::Green))
            }
        };
        lines.push(Line::from(vec![
            Span::styled(format!(" {emoji} "), dim),
            Span::styled(format!("{}({})", e.name, e.args), Style::default().fg(Color::White)),
            Span::styled("  ", dim),
            Span::styled(txt, st),
        ]));
    }
    if app.tool_execs.is_empty() {
        lines.push(Line::from(Span::styled(" No tool activity yet", dim)));
    }

    let panel = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(dim)
            .title(Span::styled(" Tools (F2) ", Style::default().fg(Color::Blue))),
    );
    f.render_widget(panel, area);
}

fn emoji_for(name: &str) -> &'static str {
    match name {
        "read_file" => "📄",
        "write_file" => "✍",
        "edit" => "✏",
        "run_command" => "💻",
        "list_files" => "📁",
        "repo_map" => "🗺",
        "plan_create" | "plan_advance" => "📋",
        n if n.starts_with("lsp_") => "🔎",
        n if n.starts_with("memory") => "🧠",
        _ => "⚙",
    }
}

fn draw_input(f: &mut Frame, area: Rect, app: &App) {
    let prompt = Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD);
    // Soft-wrap the input ourselves (char-based) so the cursor stays exact — we
    // can't lean on ratatui's word-wrap without the cursor desyncing.
    let usable = (area.width as usize).saturating_sub(4).max(1);
    let (rows, cur_row, cur_col) = wrap_input(&app.input, app.cursor_pos, usable);
    let lines: Vec<Line> = rows
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let lead = if i == 0 { "> " } else { "  " };
            Line::from(vec![Span::styled(lead, prompt), Span::raw(l.clone())])
        })
        .collect();

    // Input stays live while a turn runs — that's how you steer it.
    let title = if app.running {
        " message (working… ⏎ steers) "
    } else if rows.len() > 1 {
        " message (Shift+Enter: newline) "
    } else {
        " message "
    };
    let input = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    f.render_widget(input, area);

    // Always show the cursor (you can type/steer at any time). Clamp to the box.
    let x = area.x + 1 + 2 + cur_col;
    let y = area.y + 1 + cur_row;
    let max_x = area.x + area.width.saturating_sub(2);
    let max_y = area.y + area.height.saturating_sub(2);
    f.set_cursor_position((x.min(max_x), y.min(max_y)));
}

/// Soft-wrap `input` into visual rows of at most `width` chars (a hard char-based
/// wrap, not word-based, so cursor math is exact), and return the cursor's visual
/// `(row, col)`. `width` is the usable text width inside the box (excluding the
/// 2-col prompt gutter). Each logical line yields at least one row.
fn wrap_input(input: &str, cursor_pos: usize, width: usize) -> (Vec<String>, u16, u16) {
    let w = width.max(1);
    // Cursor in logical (line index, char column) terms.
    let cut = cursor_pos.min(input.len());
    let before = &input[..cut];
    let cur_logical = before.matches('\n').count();
    let cur_char_col = before.rsplit('\n').next().unwrap_or("").chars().count();

    let mut rows: Vec<String> = Vec::new();
    let mut cursor_row = 0u16;
    let mut cursor_col = 0u16;

    for (li, logical) in input.split('\n').enumerate() {
        let line_start_row = rows.len();
        let chars: Vec<char> = logical.chars().collect();
        if chars.is_empty() {
            rows.push(String::new());
        } else {
            let mut s = 0;
            while s < chars.len() {
                let e = (s + w).min(chars.len());
                rows.push(chars[s..e].iter().collect());
                s = e;
            }
        }
        if li == cur_logical {
            let nrows = rows.len() - line_start_row; // visual rows for this line
            let mut sub = cur_char_col / w;
            let mut col = cur_char_col % w;
            // Cursor sitting exactly at a wrap boundary / end of a full row: keep
            // it on that row's trailing edge rather than spilling onto the next.
            if sub >= nrows {
                sub = nrows - 1;
                col = w;
            }
            cursor_row = (line_start_row + sub) as u16;
            cursor_col = col as u16;
        }
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    (rows, cursor_row, cursor_col)
}

fn draw_resources(f: &mut Frame, area: Rect, res: &ResourceSnapshot) {
    let dim = Style::default().fg(Color::DarkGray);
    let label = Style::default().fg(Color::Blue);
    let val = |pct: f32| -> Style {
        if pct > 90.0 {
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
        } else if pct > 70.0 {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default().fg(Color::Green)
        }
    };
    let ram_pct = if res.ram_total_gb > 0.0 {
        res.ram_used_gb / res.ram_total_gb * 100.0
    } else {
        0.0
    };
    let mut spans = vec![
        Span::styled(" sys", label),
        Span::styled(" cpu ", dim),
        Span::styled(format!("{:.0}%", res.cpu_percent), val(res.cpu_percent)),
        Span::styled(" ram ", dim),
        Span::styled(
            format!("{:.1}/{:.0}G", res.ram_used_gb, res.ram_total_gb),
            val(ram_pct),
        ),
    ];
    if let Some(gpu) = &res.gpu {
        let vram_pct = if gpu.mem_total_mb > 0 {
            gpu.mem_used_mb as f32 / gpu.mem_total_mb as f32 * 100.0
        } else {
            0.0
        };
        spans.push(Span::styled(" gpu ", dim));
        spans.push(Span::styled(format!("{}%", gpu.util_percent), val(gpu.util_percent as f32)));
        spans.push(Span::styled(" vram ", dim));
        spans.push(Span::styled(
            format!("{}/{}M", gpu.mem_used_mb, gpu.mem_total_mb),
            val(vram_pct),
        ));
    }
    spans.push(Span::styled(" │ ", dim));
    spans.push(Span::styled("llm ", dim));
    if res.llm_connected {
        let m = res.llm_model.as_deref().unwrap_or("connected");
        spans.push(Span::styled(format!("● {m}"), Style::default().fg(Color::Green)));
    } else {
        spans.push(Span::styled(
            "● disconnected",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }
    f.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(Color::Black)),
        area,
    );
}

fn draw_status(f: &mut Frame, area: Rect, app: &App) {
    let state = if app.running {
        Span::styled(
            format!("{} working", SPINNER[app.spinner]),
            Style::default().fg(Color::Yellow),
        )
    } else {
        Span::styled("ready", Style::default().fg(Color::Green))
    };
    // A fresh copy confirmation pre-empts the static hint for a couple of seconds.
    let tail = match &app.flash {
        Some((msg, _)) => Span::styled(
            format!("  ⎘ {msg}"),
            Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
        ),
        None => Span::styled(
            "  · drag to select+copy · Shift+Enter newline · F2 tools · /init /plan /undo /sudo · PgUp/PgDn scroll · Esc interrupt · /exit quit",
            Style::default().fg(Color::DarkGray),
        ),
    };
    let status = Line::from(vec![
        Span::styled(" Huginn ", Style::default().bg(Color::Magenta).fg(Color::Black).add_modifier(Modifier::BOLD)),
        Span::styled(format!(" {} ", truncate(&app.model, 48)), Style::default().fg(Color::Gray)),
        Span::styled("· ", Style::default().fg(Color::DarkGray)),
        state,
        tail,
    ]);
    f.render_widget(
        Paragraph::new(status).style(Style::default().bg(Color::Black)),
        area,
    );
}

fn draw_approval(f: &mut Frame, app: &App) {
    let Some(p) = &app.approval else { return };
    let area = centered_rect(60, 30, f.area());
    f.render_widget(Clear, area);
    let opts = app.approval_options();
    let mut spans: Vec<Span> = Vec::new();
    for (i, label) in opts.iter().enumerate() {
        let sel = i == p.choice;
        let st = if sel {
            Style::default().bg(Color::White).fg(Color::Black).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        spans.push(Span::styled(format!(" {label} "), st));
        spans.push(Span::raw("  "));
    }
    let title = if p.dangerous {
        " ⚠ DANGEROUS command "
    } else {
        " command needs approval "
    };
    let body = vec![
        Line::from(Span::styled(
            truncate(&p.command, 200),
            Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(spans),
        Line::from(Span::styled("←/→ or y/n", Style::default().fg(Color::DarkGray))),
    ];
    let modal = Paragraph::new(body)
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(Style::default().fg(if p.dangerous { Color::Red } else { Color::Yellow })),
        );
    f.render_widget(modal, area);
}

/// Suspend the TUI (leave alternate screen, raw mode off, mouse off), run
/// `sudo -v` with the terminal handed straight to sudo, then restore and force a
/// full redraw. The password is typed into sudo's own PAM prompt — Huginn never
/// sees, stores, or logs it. A success caches sudo's per-tty timestamp
/// (~15 min default), so the agent's subsequent `sudo …` commands on this tty
/// run without prompting.
fn run_sudo_validate(terminal: &mut ratatui::DefaultTerminal, app: &mut App) {
    let _ = crossterm::execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    println!("— sudo password (goes to sudo directly, not to Huginn) —");
    let status = std::process::Command::new("sudo").arg("-v").status();
    let _ = crossterm::terminal::enable_raw_mode();
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::terminal::EnterAlternateScreen,
        EnableMouseCapture
    );
    let _ = terminal.clear();
    match status {
        Ok(s) if s.success() => app.push_text(
            "🔓 sudo window open (~15 min on this terminal) — sudo commands now run without a prompt; `sudo -k` revokes early",
            Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
        ),
        Ok(_) => app.push_text(
            "sudo validation failed (wrong password or cancelled) — no window opened",
            Style::default().fg(Color::Red),
        ),
        Err(e) => app.push_text(
            &format!("couldn't run sudo: {e}"),
            Style::default().fg(Color::Red),
        ),
    }
}

/// Copy text to the system clipboard via OSC 52 — the terminal itself takes
/// ownership, so it needs no helper binary, survives Huginn exiting, and works
/// over SSH. (tmux needs the sequence wrapped in its passthrough.) Terminals that
/// don't support OSC 52 silently ignore it; the on-screen "copied" flash still
/// shows, which is an acceptable degrade given there's no reliable way to detect.
fn copy_to_clipboard(text: &str) {
    use std::io::Write;
    let b64 = base64_encode(text.as_bytes());
    let seq = format!("\x1b]52;c;{b64}\x07");
    let payload = if std::env::var_os("TMUX").is_some() {
        // tmux DCS passthrough: ESC P tmux; <doubled-ESC seq> ESC \
        format!("\x1bPtmux;\x1b{}\x1b\\", seq.replace('\x1b', "\x1b\x1b"))
    } else {
        seq
    };
    let mut out = std::io::stdout();
    let _ = out.write_all(payload.as_bytes());
    let _ = out.flush();
}

/// Minimal standard-alphabet base64 (no padding tricks, no deps) for OSC 52.
fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn centered_rect(pct_x: u16, pct_y: u16, area: Rect) -> Rect {
    let v = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - pct_y) / 2),
            Constraint::Percentage(pct_y),
            Constraint::Percentage((100 - pct_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - pct_x) / 2),
            Constraint::Percentage(pct_x),
            Constraint::Percentage((100 - pct_x) / 2),
        ])
        .split(v[1])[1]
}

#[cfg(test)]
mod tests {
    use super::{base64_encode, wrap_input, App, Entry};
    use crate::event::AgentEvent;

    fn rows(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn app() -> App {
        App::new("model".into(), "ws".into(), vec![])
    }

    /// A preamble the model streams before a tool call must commit to bright `Md`
    /// when the tool starts — not stay dim `Reasoning` (the grayed-out-narration bug).
    #[test]
    fn streamed_preamble_commits_to_bright_on_tool_call() {
        let mut a = app();
        a.on_agent_event(AgentEvent::StreamStart);
        a.on_agent_event(AgentEvent::StreamDelta("Let me check the docs.".into()));
        a.on_agent_event(AgentEvent::StreamEnd);
        // Still the live dim block until something follows it.
        assert!(matches!(a.blocks.last(), Some(Entry::Reasoning(s)) if s == "Let me check the docs."));
        a.on_agent_event(AgentEvent::ToolStart { name: "read_file".into(), args: "x".into() });
        // Now committed to bright Md, and no dim copy lingers.
        assert!(a.blocks.iter().any(|b| matches!(b, Entry::Md(s) if s == "Let me check the docs.")));
        assert!(!a.blocks.iter().any(|b| matches!(b, Entry::Reasoning(s) if s == "Let me check the docs.")));
    }

    /// The final answer promotes to bright even when the Done payload differs from the
    /// streamed text (the self-review suffix is appended) — no leftover dim orphan.
    #[test]
    fn final_answer_promotes_with_suffix_no_dim_orphan() {
        let mut a = app();
        a.on_agent_event(AgentEvent::StreamStart);
        a.on_agent_event(AgentEvent::StreamDelta("Fixed the build.".into()));
        a.on_agent_event(AgentEvent::StreamEnd);
        a.on_agent_event(AgentEvent::Done("Fixed the build.\n\n_self-review: clean_".into()));
        assert!(matches!(a.blocks.last(), Some(Entry::Md(s)) if s.contains("self-review")));
        assert!(!a.blocks.iter().any(|b| matches!(b, Entry::Reasoning(_))));
    }

    #[test]
    fn wrap_short_line_no_wrap() {
        let (r, row, col) = wrap_input("hello", 5, 20);
        assert_eq!(r, rows(&["hello"]));
        assert_eq!((row, col), (0, 5));
    }

    #[test]
    fn wrap_hard_breaks_at_width() {
        let (r, _, _) = wrap_input("abcdefghij", 0, 4);
        assert_eq!(r, rows(&["abcd", "efgh", "ij"]));
    }

    #[test]
    fn wrap_cursor_lands_on_wrapped_row() {
        // 'g' is char 6: second visual row (efgh), column 2.
        let (_, row, col) = wrap_input("abcdefghij", 6, 4);
        assert_eq!((row, col), (1, 2));
    }

    #[test]
    fn wrap_cursor_at_full_row_boundary_when_more_follows() {
        // cursor after "abcd" with "ef" still to come → start of the next row.
        let (_, row, col) = wrap_input("abcdef", 4, 4);
        assert_eq!((row, col), (1, 0));
    }

    #[test]
    fn wrap_cursor_at_end_of_exactly_full_line_stays_put() {
        // "abcd" exactly fills the width; cursor at end clamps to that row's edge.
        let (_, row, col) = wrap_input("abcd", 4, 4);
        assert_eq!((row, col), (0, 4));
    }

    #[test]
    fn wrap_handles_explicit_newlines() {
        let (r, row, col) = wrap_input("ab\ncd", 4, 10);
        assert_eq!(r, rows(&["ab", "cd"]));
        assert_eq!((row, col), (1, 1)); // after 'c' on the second logical line
    }

    #[test]
    fn wrap_empty_input_has_one_row() {
        let (r, row, col) = wrap_input("", 0, 10);
        assert_eq!(r, rows(&[""]));
        assert_eq!((row, col), (0, 0));
    }

    #[test]
    fn base64_known_vectors() {
        // RFC 4648 test vectors — these are what the terminal will decode for OSC 52.
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn base64_multibyte_roundtrip_shape() {
        // A multi-line UTF-8 selection encodes without panicking and pads to /4.
        let s = "fn main() {\n    println!(\"héllo\");\n}";
        let enc = base64_encode(s.as_bytes());
        assert_eq!(enc.len() % 4, 0);
        assert!(!enc.contains('\n'));
    }
}
