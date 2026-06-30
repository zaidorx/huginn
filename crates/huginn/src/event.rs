//! Agent activity as a stream of events, so the agent loop is decoupled from how
//! its activity is shown. The agent emits [`AgentEvent`]s over a channel; a
//! frontend consumes them — the [`console`] driver for one-shot/REPL/worker
//! (preserving the dim inline-log look), or the ratatui TUI (`crate::tui`).
//!
//! Approval is the one event that needs an answer back: it carries a oneshot the
//! consumer replies on (the console reads stdin; the TUI shows a picker).

use std::borrow::Cow;
use std::io::{IsTerminal, Write as _};
use tokio::sync::{mpsc, oneshot};

const DIM: &str = "\x1b[90m";
const GREEN: &str = "\x1b[1;32m";
const RED: &str = "\x1b[31m";
const RESET: &str = "\x1b[0m";

/// The consumer's answer to an [`AgentEvent::Approval`] request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Run this command once.
    Once,
    /// Run it, and remember this exact command for the rest of the session so the
    /// same command isn't asked about again (never offered for DANGEROUS commands).
    Session,
    /// Don't run it.
    Deny,
}

/// One thing the agent did (or needs) during a turn.
pub enum AgentEvent {
    /// A tool call is starting. `args` is a pre-summarized one-line string.
    ToolStart { name: String, args: String },
    /// A tool call finished. `output` is a bounded preview of its result (a few
    /// lines); `ok` is false when the result was an error or a blocked command.
    ToolEnd { ok: bool, output: String },
    /// The plan was created or advanced — `0` is its rendered markdown checklist,
    /// for the frontend to show the phases ticking off.
    Plan(String),
    /// A file was changed by an edit/write tool: a bounded red/green fragment of
    /// what changed, so the diff is visible inline.
    Diff {
        path: String,
        removed: Vec<String>,
        added: Vec<String>,
    },
    /// A harness notice (plan nudge, context compaction, …).
    Notice(String),
    /// A prominent, user-facing callout for something the user likely needs to act
    /// on — a served URL to open, a process now running in the background. Rendered
    /// boldly (not dim) because it's deterministic: it fires even when a small model
    /// forgets to mention the URL in its summary.
    Highlight(String),
    /// Self-review progress / verdict line.
    Review(String),
    /// A safety-judge decision on a command (Judge policy).
    Judge { command: String, allowed: bool },
    /// Ask-policy approval request. The consumer MUST reply on `reply` with a
    /// [`Decision`]. Dropping the sender counts as a deny.
    Approval {
        command: String,
        dangerous: bool,
        reply: oneshot::Sender<Decision>,
    },
    /// An assistant reply is about to stream. The consumer should begin a fresh
    /// live message (and discard any partial one — this also fires on a retry).
    StreamStart,
    /// A chunk of streamed assistant text to append to the live message.
    StreamDelta(String),
    /// The streamed assistant message is complete; finalize the live message.
    /// (The final-answer `Done` may still follow to add the self-review suffix.)
    StreamEnd,
    /// The turn's final answer (carries the self-review verdict suffix).
    Done(String),
    /// Ordering barrier: the consumer replies once it has processed every event
    /// emitted before this one. Lets an interactive frontend drain a turn's output
    /// before redrawing its prompt.
    Flush(oneshot::Sender<()>),
}

impl AgentEvent {
    /// Send a flush and await the consumer draining up to it.
    pub async fn drain(tx: &EventTx) {
        let (ack, wait) = oneshot::channel();
        if tx.send(AgentEvent::Flush(ack)).is_ok() {
            let _ = wait.await;
        }
    }
}

pub type EventTx = mpsc::UnboundedSender<AgentEvent>;
pub type EventRx = mpsc::UnboundedReceiver<AgentEvent>;

/// Create an event channel.
pub fn channel() -> (EventTx, EventRx) {
    mpsc::unbounded_channel()
}

/// Console frontend: drain events and print them in the original dim-log style,
/// answering Ask-policy approvals from stdin. Runs as a task for the lifetime of
/// one-shot/REPL/worker sessions. Routing all output (including the final answer)
/// through this one consumer keeps it correctly ordered with the tool lines.
pub async fn console(mut rx: EventRx) {
    let color = std::io::stdout().is_terminal();
    while let Some(ev) = rx.recv().await {
        match ev {
            AgentEvent::ToolStart { name, args } => {
                cprintln(color, DIM, &format!("  ⚙ {name}({args})"));
            }
            AgentEvent::ToolEnd { output, .. } => {
                if let Some(first) = output.lines().next() {
                    if !first.is_empty() {
                        cprintln(color, DIM, &format!("    ↳ {}", truncate(first, 100)));
                    }
                }
            }
            AgentEvent::Plan(md) => {
                for line in md.lines() {
                    cprintln(color, DIM, &format!("  {line}"));
                }
            }
            AgentEvent::Diff { path, removed, added } => {
                cprintln(color, DIM, &format!("  ± {path}"));
                for l in removed.iter().take(8) {
                    cprintln(color, RED, &format!("    - {}", truncate(l, 120)));
                }
                for l in added.iter().take(12) {
                    cprintln(color, GREEN, &format!("    + {}", truncate(l, 120)));
                }
            }
            AgentEvent::Notice(m) => cprintln(color, DIM, &format!("  {m}")),
            AgentEvent::Highlight(m) => cprintln(color, GREEN, &format!("  {m}")),
            AgentEvent::Review(m) => cprintln(color, DIM, &format!("  {m}")),
            AgentEvent::Judge { command, allowed } => {
                cprintln(
                    color,
                    DIM,
                    &format!("  ⚖ judging: {}", truncate(&command, 80)),
                );
                cprintln(
                    color,
                    DIM,
                    &format!("    ↳ judge: {}", if allowed { "ALLOW" } else { "BLOCK" }),
                );
            }
            AgentEvent::Approval {
                command,
                dangerous,
                reply,
            } => {
                let decision = console_approve(&command, dangerous).await;
                let _ = reply.send(decision);
            }
            // The console driver doesn't render live streaming — it prints the
            // authoritative answer once on `Done`. (Streaming is a TUI feature.)
            AgentEvent::StreamStart | AgentEvent::StreamDelta(_) | AgentEvent::StreamEnd => {}
            AgentEvent::Done(answer) => {
                if color {
                    println!("{GREEN}{answer}{RESET}");
                } else {
                    println!("{answer}");
                }
            }
            AgentEvent::Flush(ack) => {
                let _ = ack.send(());
            }
        }
    }
}

/// Interactive approval prompt for the console (Ask policy). Denies when there's
/// no TTY. 'a' (approve-all) is honored only for non-dangerous commands. The
/// blocking stdin read runs on a blocking thread so it doesn't stall the runtime.
async fn console_approve(command: &str, dangerous: bool) -> Decision {
    if !std::io::stdin().is_terminal() {
        eprintln!("{DIM}    ↳ non-interactive: cannot ask — denying{RESET}");
        return Decision::Deny;
    }
    let tag = if dangerous {
        "\x1b[1;31m⚠ DANGEROUS command\x1b[0m"
    } else {
        "\x1b[1;33mcommand needs approval\x1b[0m"
    };
    eprintln!("\n{tag}: \x1b[1m{command}\x1b[0m");
    if dangerous {
        eprint!("Run it? [y]es / [N]o: ");
    } else {
        eprint!("Run it? [y]es / [N]o / [a]ll this session: ");
    }
    let _ = std::io::stderr().flush();
    let line = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).ok().map(|_| line)
    })
    .await
    .ok()
    .flatten();
    match line.as_deref().map(|l| l.trim().to_ascii_lowercase()) {
        Some(ref s) if s == "y" || s == "yes" => Decision::Once,
        // 'all' remembers THIS exact command for the session (never for dangerous).
        Some(ref s) if (s == "a" || s == "all") && !dangerous => Decision::Session,
        _ => Decision::Deny,
    }
}

fn cprintln(color: bool, code: &str, text: &str) {
    if color {
        println!("{code}{text}{RESET}");
    } else {
        println!("{text}");
    }
}

fn truncate(s: &str, max: usize) -> Cow<'_, str> {
    if s.chars().count() > max {
        let head: String = s.chars().take(max).collect();
        Cow::Owned(format!("{head}…"))
    } else {
        Cow::Borrowed(s)
    }
}
