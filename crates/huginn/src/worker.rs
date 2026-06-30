//! Headless NATS worker (CP9) — Huginn's autonomous frontend.
//!
//! Muninn (or anything) publishes a coding job onto a JetStream work-queue; this
//! worker pulls it, builds an agent for the named workspace, works the task with
//! the `judge` command policy (so shell access is gated without a human present),
//! and publishes the result back to the job's reply subject. That's the "fix X in
//! your-repo from my phone → Huginn works → ready ping" path: the publisher stays
//! decoupled (it only speaks NATS, never SSHes here or learns where Huginn runs).
//!
//! Safety posture: the LAN NATS endpoint is currently auth-less, so a job may
//! carry a shared `token` the worker checks; and a job's `workspace` is resolved
//! *under* a configured base dir and refused if it escapes — a publisher can never
//! point the agent at an arbitrary absolute path. Jobs are acked on receipt and
//! run one-at-a-time: a coding task has side effects (commits), so at-most-once
//! delivery (lose-on-crash) is safer than at-least-once (double-run).

use crate::config::Config;
use crate::journal::{Journal, JournalMeta};
use crate::policy::CommandPolicy;
use crate::report::JobReport;
use anyhow::{bail, Context, Result};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A coding job as published onto the work-queue.
#[derive(Debug, Deserialize)]
struct Job {
    /// Opaque id (echoed back); helps the publisher correlate.
    #[serde(default)]
    id: String,
    /// Workspace name, resolved under `worker.workspaces_root`.
    workspace: String,
    /// The coding task, in natural language.
    task: String,
    /// Subject to publish the result to. Empty = fire-and-forget.
    #[serde(default)]
    reply_subject: String,
    /// Optional subject progress events are published to as the job runs
    /// (started / highlights / review verdicts / done) — the Matrix-relay hook.
    #[serde(default)]
    events_subject: String,
    /// Optional subject the job LISTENS on for mid-task steering messages
    /// (plain text, or `{"token": "...", "message": "..."}` when token auth is
    /// on). Lets a publisher redirect work already in flight.
    #[serde(default)]
    steer_subject: String,
    /// Shared secret, required iff the worker has a token configured.
    #[serde(default)]
    token: Option<String>,
}

/// The result published back to the job's reply subject.
#[derive(Debug, Serialize)]
struct JobResult {
    id: String,
    workspace: String,
    /// The run finished without crashing. NOT the same as success — read
    /// `outcome` for that.
    ok: bool,
    /// Structured outcome: "done" | "partial" | "blocked" | "failed".
    outcome: String,
    /// The agent's final answer on success.
    #[serde(skip_serializing_if = "String::is_empty")]
    summary: String,
    /// The full structured report (verification, files touched, needs).
    #[serde(skip_serializing_if = "Option::is_none")]
    report: Option<JobReport>,
    /// Failure reason on `ok = false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl JobResult {
    fn from_run(id: &str, workspace: &str, result: &Result<(String, JobReport)>) -> Self {
        match result {
            Ok((summary, report)) => JobResult {
                id: id.to_string(),
                workspace: workspace.to_string(),
                ok: true,
                outcome: report.outcome.clone(),
                summary: summary.clone(),
                report: Some(report.clone()),
                error: None,
            },
            Err(e) => JobResult {
                id: id.to_string(),
                workspace: workspace.to_string(),
                ok: false,
                outcome: "failed".to_string(),
                summary: String::new(),
                report: None,
                error: Some(format!("{e:#}")),
            },
        }
    }
}

/// Run the worker loop until killed.
pub async fn run(cfg: Config) -> Result<()> {
    let w = cfg.worker.clone();
    eprintln!("\x1b[1;35mHuginn worker\x1b[0m  connecting to {}", w.nats_url);
    let client = async_nats::connect(&w.nats_url)
        .await
        .with_context(|| format!("connecting to NATS at {}", w.nats_url))?;
    let js = async_nats::jetstream::new(client.clone());

    // Ensure the work-queue stream and a durable pull consumer exist (idempotent),
    // so a restarted worker resumes the same queue position.
    let stream = js
        .get_or_create_stream(async_nats::jetstream::stream::Config {
            name: w.stream.clone(),
            subjects: vec![w.subject.clone()],
            retention: async_nats::jetstream::stream::RetentionPolicy::WorkQueue,
            ..Default::default()
        })
        .await
        .context("ensuring JetStream stream")?;
    let consumer = stream
        .get_or_create_consumer(
            &w.consumer,
            async_nats::jetstream::consumer::pull::Config {
                durable_name: Some(w.consumer.clone()),
                ack_policy: async_nats::jetstream::consumer::AckPolicy::Explicit,
                ..Default::default()
            },
        )
        .await
        .context("ensuring JetStream consumer")?;

    eprintln!(
        "\x1b[90mlistening on '{}' (stream {}); workspaces under {}; token auth {}\x1b[0m",
        w.subject,
        w.stream,
        w.workspaces_root,
        if w.token.is_some() { "ON" } else { "OFF" }
    );

    // One console driver for the worker's lifetime; each job's agent gets a clone
    // of the sender, so tool activity shows up in the journal as before.
    let (events_tx, events_rx) = crate::event::channel();
    tokio::spawn(crate::event::console(events_rx));

    // Crash recovery FIRST: any journal still marked in-flight is a job a
    // previous worker died holding (jobs are acked on receipt, so the queue
    // forgot it — the journal is the only copy). Resume each before taking new
    // work.
    resume_inflight(&cfg, &client, &events_tx).await;

    let mut messages = consumer.messages().await.context("subscribing to work-queue")?;
    while let Some(next) = messages.next().await {
        let msg = match next {
            Ok(m) => m,
            Err(e) => {
                eprintln!("\x1b[33mworker: receive error: {e}\x1b[0m");
                continue;
            }
        };
        let payload = msg.payload.clone();
        // Ack on receipt (at-most-once): a coding job mutates a repo, so we never
        // want a redelivery to double-run it.
        if let Err(e) = msg.ack().await {
            eprintln!("\x1b[33mworker: ack error: {e}\x1b[0m");
        }

        let job: Job = match serde_json::from_slice(&payload) {
            Ok(j) => j,
            Err(e) => {
                eprintln!("\x1b[33mworker: dropping unparseable job: {e}\x1b[0m");
                continue;
            }
        };
        let reply = job.reply_subject.clone();
        eprintln!(
            "\x1b[1;36mworker ▶ job {} — {} :: {}\x1b[0m",
            short(&job.id),
            job.workspace,
            truncate(&job.task, 80)
        );

        publish_event(&client, &job.events_subject, &job.id, "started", &job.task).await;
        let result = handle_job(&cfg, &client, &job, events_tx.clone()).await;
        let outcome = JobResult::from_run(&job.id, &job.workspace, &result);
        eprintln!(
            "\x1b[1;{}mworker ✔ job {} — {}\x1b[0m",
            if outcome.ok { 32 } else { 31 },
            short(&job.id),
            outcome.outcome
        );
        publish_event(
            &client,
            &job.events_subject,
            &job.id,
            "result",
            &serde_json::to_string(&outcome).unwrap_or_default(),
        )
        .await;

        if !reply.is_empty() {
            match serde_json::to_vec(&outcome) {
                Ok(body) => {
                    if let Err(e) = client.publish(reply, body.into()).await {
                        eprintln!("\x1b[33mworker: publish result failed: {e}\x1b[0m");
                    }
                    let _ = client.flush().await;
                }
                Err(e) => eprintln!("\x1b[33mworker: serialize result failed: {e}\x1b[0m"),
            }
        }
    }
    Ok(())
}

/// Validate a job and run it to a verified, structured result: journaled (crash
/// → resume), progress-published, steerable over NATS, and gated by the
/// independent reviewer before it may claim "done".
async fn handle_job(
    cfg: &Config,
    nats: &async_nats::Client,
    job: &Job,
    console: crate::event::EventTx,
) -> Result<(String, JobReport)> {
    // Token gate (only when configured).
    if let Some(expected) = &cfg.worker.token {
        if job.token.as_deref() != Some(expected.as_str()) {
            bail!("rejected: missing or invalid token");
        }
    }
    if job.task.trim().is_empty() {
        bail!("rejected: empty task");
    }
    let root = resolve_workspace(&cfg.worker.workspaces_root, &job.workspace)?;
    let events = job_events_channel(nats.clone(), job.events_subject.clone(), job.id.clone(), console);
    // Judge policy: autonomous shell gating, no human in the loop.
    let mut agent = crate::build_agent(cfg, &root, CommandPolicy::Judge, false, events).await?;

    // Remote steering: a NATS subject this job listens on for course corrections.
    let steer_guard = if job.steer_subject.is_empty() {
        None
    } else {
        let tx = agent.attach_steering();
        match spawn_steer_bridge(nats.clone(), job.steer_subject.clone(), cfg.worker.token.clone(), tx)
            .await
        {
            Ok(h) => Some(h),
            Err(e) => {
                eprintln!("\x1b[33mworker: steer subscribe failed ({e:#}) — job runs unsteered\x1b[0m");
                None
            }
        }
    };

    // Journal from message one: if this process dies, the next worker resumes.
    let meta = JournalMeta {
        id: job.id.clone(),
        workspace: job.workspace.clone(),
        task: job.task.clone(),
        reply_subject: job.reply_subject.clone(),
        events_subject: job.events_subject.clone(),
        checkpoint: crate::git::snapshot(&root),
    };
    let jpath = crate::journal::jobs_dir().join(format!("{}.inflight.jsonl", journal_stem(&job.id)));
    match Journal::create(jpath, &meta) {
        Ok(j) => agent.attach_journal(j, true),
        Err(e) => eprintln!("\x1b[33mworker: journal create failed ({e:#}) — job runs unjournaled\x1b[0m"),
    }

    let result = agent.run_job(&job.task).await;
    if let Some(j) = agent.take_journal() {
        j.finish(result.is_ok());
    }
    if let Some(h) = steer_guard {
        h.abort();
    }
    result
}

/// Resume every journal left in-flight by a dead worker, then publish each
/// job's (late) result as if nothing happened.
async fn resume_inflight(cfg: &Config, client: &async_nats::Client, console: &crate::event::EventTx) {
    for path in Journal::inflight_jobs() {
        let (meta, msgs) = match Journal::load(&path) {
            Ok(x) => x,
            Err(e) => {
                eprintln!("\x1b[33mworker: unreadable journal {} ({e:#}) — parking as failed\x1b[0m", path.display());
                if let Ok(j) = Journal::open_append(path.clone()) {
                    j.finish(false);
                }
                continue;
            }
        };
        eprintln!(
            "\x1b[1;36mworker ↻ resuming job {} — {} :: {}\x1b[0m",
            short(&meta.id),
            meta.workspace,
            truncate(&meta.task, 80)
        );
        publish_event(client, &meta.events_subject, &meta.id, "resumed", &meta.task).await;
        let result = resume_one(cfg, client, &meta, msgs, &path, console.clone()).await;
        let outcome = JobResult::from_run(&meta.id, &meta.workspace, &result);
        eprintln!(
            "\x1b[1;{}mworker ✔ resumed job {} — {}\x1b[0m",
            if outcome.ok { 32 } else { 31 },
            short(&meta.id),
            outcome.outcome
        );
        publish_event(
            client,
            &meta.events_subject,
            &meta.id,
            "result",
            &serde_json::to_string(&outcome).unwrap_or_default(),
        )
        .await;
        if !meta.reply_subject.is_empty() {
            if let Ok(body) = serde_json::to_vec(&outcome) {
                let _ = client.publish(meta.reply_subject.clone(), body.into()).await;
                let _ = client.flush().await;
            }
        }
    }
}

async fn resume_one(
    cfg: &Config,
    nats: &async_nats::Client,
    meta: &JournalMeta,
    msgs: Vec<crate::llm::Message>,
    path: &Path,
    console: crate::event::EventTx,
) -> Result<(String, JobReport)> {
    let root = resolve_workspace(&cfg.worker.workspaces_root, &meta.workspace)?;
    let events = job_events_channel(nats.clone(), meta.events_subject.clone(), meta.id.clone(), console);
    let mut agent = crate::build_agent(cfg, &root, CommandPolicy::Judge, false, events).await?;
    agent.restore_messages(msgs);
    match Journal::open_append(path.to_path_buf()) {
        Ok(j) => agent.attach_journal(j, false),
        Err(e) => eprintln!("\x1b[33mworker: journal reopen failed ({e:#})\x1b[0m"),
    }
    let result = agent.resume_job(&meta.task, meta.checkpoint.clone()).await;
    if let Some(j) = agent.take_journal() {
        j.finish(result.is_ok());
    }
    result
}

/// Tee agent events to the console AND (when the job asked for it) publish the
/// human-meaningful ones to its NATS events subject as JSON lines — the feed a
/// Matrix relay turns into "🛠 huginn: tests failing, repairing".
fn job_events_channel(
    nats: async_nats::Client,
    subject: String,
    job_id: String,
    console: crate::event::EventTx,
) -> crate::event::EventTx {
    if subject.is_empty() {
        return console;
    }
    let (tx, mut rx) = crate::event::channel();
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            use crate::event::AgentEvent;
            let publish = match &ev {
                AgentEvent::Highlight(t) => Some(("highlight", t.clone())),
                AgentEvent::Notice(t) => Some(("notice", t.clone())),
                AgentEvent::Review(t) => Some(("review", t.clone())),
                AgentEvent::Done(t) => Some(("done", t.clone())),
                _ => None,
            };
            if let Some((kind, text)) = publish {
                let body = serde_json::json!({
                    "id": job_id, "ts": unix_ts(), "kind": kind, "text": text,
                });
                let _ = nats
                    .publish(subject.clone(), serde_json::to_vec(&body).unwrap_or_default().into())
                    .await;
            }
            if console.send(ev).is_err() {
                break;
            }
        }
    });
    tx
}

/// One lifecycle event (started/resumed/result) on the job's events subject.
async fn publish_event(client: &async_nats::Client, subject: &str, id: &str, kind: &str, text: &str) {
    if subject.is_empty() {
        return;
    }
    let body = serde_json::json!({ "id": id, "ts": unix_ts(), "kind": kind, "text": text });
    let _ = client
        .publish(subject.to_string(), serde_json::to_vec(&body).unwrap_or_default().into())
        .await;
    let _ = client.flush().await;
}

/// Forward NATS messages on `subject` into the agent's steering channel.
/// Token-gated when the worker has a token: accepts `{"token": "...",
/// "message": "..."}`; plain-text payloads only when auth is off.
async fn spawn_steer_bridge(
    nats: async_nats::Client,
    subject: String,
    expected_token: Option<String>,
    steer_tx: tokio::sync::mpsc::UnboundedSender<String>,
) -> Result<tokio::task::JoinHandle<()>> {
    let mut sub = nats.subscribe(subject).await.context("subscribing to steer subject")?;
    Ok(tokio::spawn(async move {
        while let Some(msg) = sub.next().await {
            let payload = String::from_utf8_lossy(&msg.payload).to_string();
            let text = match serde_json::from_str::<serde_json::Value>(&payload) {
                Ok(v) if v.is_object() => {
                    if let Some(exp) = &expected_token {
                        if v.get("token").and_then(|t| t.as_str()) != Some(exp.as_str()) {
                            crate::log!("warn", "steer message rejected: bad/missing token");
                            continue;
                        }
                    }
                    v.get("message").and_then(|m| m.as_str()).unwrap_or_default().to_string()
                }
                _ => {
                    if expected_token.is_some() {
                        crate::log!("warn", "steer message rejected: token required");
                        continue;
                    }
                    payload
                }
            };
            if !text.trim().is_empty() && steer_tx.send(text).is_err() {
                break; // job finished; agent dropped the receiver
            }
        }
    }))
}

fn unix_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A filesystem-safe, unique journal stem for a job id (ids may repeat or be
/// empty — the timestamp disambiguates).
fn journal_stem(id: &str) -> String {
    let safe: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(48)
        .collect();
    let safe = if safe.is_empty() { "job".to_string() } else { safe };
    format!("{safe}-{}", unix_ts())
}

/// Resolve a job's `workspace` strictly under `base`, refusing any path that
/// escapes it (absolute names, `..`, symlinks out).
fn resolve_workspace(base: &str, workspace: &str) -> Result<PathBuf> {
    let base = Path::new(base)
        .canonicalize()
        .with_context(|| format!("workspaces_root '{base}' does not exist"))?;
    if workspace.trim().is_empty() {
        bail!("job has no workspace");
    }
    let resolved = base
        .join(workspace)
        .canonicalize()
        .with_context(|| format!("workspace '{workspace}' not found under {}", base.display()))?;
    if !resolved.starts_with(&base) {
        bail!(
            "workspace '{workspace}' resolves outside {} — refused",
            base.display()
        );
    }
    Ok(resolved)
}

fn short(id: &str) -> String {
    if id.is_empty() {
        "—".to_string()
    } else {
        id.chars().take(8).collect()
    }
}

fn truncate(s: &str, max: usize) -> String {
    let one_line = s.replace('\n', " ");
    if one_line.chars().count() > max {
        let head: String = one_line.chars().take(max).collect();
        format!("{head}…")
    } else {
        one_line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_escape_is_refused() {
        // base = a real temp dir; an escaping workspace must be refused.
        let base = std::env::temp_dir();
        let base_str = base.to_str().unwrap();
        // ".." climbs out of base → refused (resolves outside, or not found).
        assert!(resolve_workspace(base_str, "../etc").is_err());
        // An absolute path replaces the join → resolves outside base → refused.
        assert!(resolve_workspace(base_str, "/etc").is_err());
        // Empty → refused.
        assert!(resolve_workspace(base_str, "  ").is_err());
    }

    #[test]
    fn workspace_within_base_resolves() {
        let base = std::env::temp_dir().canonicalize().unwrap();
        // Create a child dir under base to resolve to.
        let child = base.join("huginn_ws_test_dir");
        let _ = std::fs::create_dir_all(&child);
        let got = resolve_workspace(base.to_str().unwrap(), "huginn_ws_test_dir");
        assert!(got.is_ok(), "valid child should resolve: {got:?}");
        assert_eq!(got.unwrap(), child.canonicalize().unwrap());
        let _ = std::fs::remove_dir(&child);
    }
}
