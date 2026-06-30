//! Job/session journal — the durability layer for unattended work.
//!
//! Every message is appended to a JSONL file as it enters the conversation
//! (via `Agent::push_msg`), so a Huginn that crashes, is killed, or swaps its
//! binary mid-job can resume the conversation exactly where it stopped instead
//! of losing the work. The journal doubles as the audit trail: when a headless
//! job did something at 3am, the journal is the full record of what and why.
//!
//! Format: line 1 = `JournalMeta` (what the job is), every following line = one
//! `Message`. In-flight journals are `<id>.inflight.jsonl`; on completion they
//! are renamed `.done.jsonl` / `.failed.jsonl` and kept for the record.

use crate::llm::Message;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// First line of a journal: identifies the job and what it needs to resume.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct JournalMeta {
    pub id: String,
    pub workspace: String,
    pub task: String,
    pub reply_subject: String,
    /// Optional NATS subject for progress events (echoed through a resume).
    pub events_subject: String,
    /// Git snapshot taken when the job FIRST started — preserved across resumes
    /// so the reviewer's diff covers the whole job, not just the last attempt.
    pub checkpoint: Option<String>,
}

/// `$XDG_STATE_HOME/huginn` (or `~/.local/state/huginn`, else `/tmp/huginn`).
pub fn state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("huginn")
}

/// Where worker job journals live.
pub fn jobs_dir() -> PathBuf {
    state_dir().join("jobs")
}

/// The TUI/REPL session journal (one rolling session, resumable via --resume).
pub fn session_path() -> PathBuf {
    state_dir().join("session.inflight.jsonl")
}

pub struct Journal {
    path: PathBuf,
    file: File,
}

impl Journal {
    /// Start a fresh journal (truncating any stale file at `path`), writing the
    /// meta line immediately.
    pub fn create(path: PathBuf, meta: &JournalMeta) -> Result<Journal> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating journal dir {}", dir.display()))?;
        }
        let mut file = File::create(&path)
            .with_context(|| format!("creating journal {}", path.display()))?;
        let line = serde_json::to_string(meta).context("serializing journal meta")?;
        writeln!(file, "{line}").context("writing journal meta")?;
        Ok(Journal { path, file })
    }

    /// Reopen an in-flight journal for appending (resume path — the meta line
    /// and prior messages are already on disk).
    pub fn open_append(path: PathBuf) -> Result<Journal> {
        let file = OpenOptions::new()
            .append(true)
            .open(&path)
            .with_context(|| format!("reopening journal {}", path.display()))?;
        Ok(Journal { path, file })
    }

    /// Append one message. Best-effort by design: a full disk must degrade the
    /// journal, never fail the turn (the log records the miss).
    pub fn append(&mut self, m: &Message) {
        match serde_json::to_string(m) {
            Ok(line) => {
                if let Err(e) = writeln!(self.file, "{line}") {
                    crate::log!("warn", "journal append failed ({}): {e}", self.path.display());
                }
            }
            Err(e) => crate::log!("warn", "journal serialize failed: {e}"),
        }
    }

    /// Read a journal back: the meta line plus every recorded message. Damaged
    /// trailing lines (a crash mid-write) are dropped with a warning rather than
    /// failing the resume — losing the final partial line is exactly the
    /// at-most-once behavior the worker already promises.
    pub fn load(path: &Path) -> Result<(JournalMeta, Vec<Message>)> {
        let f = File::open(path).with_context(|| format!("opening journal {}", path.display()))?;
        let mut lines = BufReader::new(f).lines();
        let meta_line = match lines.next() {
            Some(l) => l.context("reading journal meta line")?,
            None => bail!("journal {} is empty", path.display()),
        };
        let meta: JournalMeta =
            serde_json::from_str(&meta_line).context("parsing journal meta line")?;
        let mut messages = Vec::new();
        for line in lines {
            let line = line.context("reading journal line")?;
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Message>(&line) {
                Ok(m) => messages.push(m),
                Err(e) => {
                    crate::log!(
                        "warn",
                        "journal {}: dropping damaged line ({e})",
                        path.display()
                    );
                    break; // damage means a torn write; nothing after it is trustworthy
                }
            }
        }
        Ok((meta, messages))
    }

    /// Mark the journal finished: rename `.inflight.jsonl` → `.done.jsonl` (or
    /// `.failed.jsonl`), keeping it as the job's audit record.
    pub fn finish(self, ok: bool) {
        let suffix = if ok { ".done.jsonl" } else { ".failed.jsonl" };
        let name = self.path.to_string_lossy().replace(".inflight.jsonl", suffix);
        drop(self.file);
        if let Err(e) = std::fs::rename(&self.path, &name) {
            crate::log!("warn", "journal finish rename failed: {e}");
        }
    }

    /// Every in-flight job journal (crash leftovers to resume), oldest first.
    pub fn inflight_jobs() -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(jobs_dir())
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.ends_with(".inflight.jsonl"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_journal_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("huginn-journal-test-{tag}-{}.inflight.jsonl", std::process::id()))
    }

    #[test]
    fn roundtrip_meta_and_messages() {
        let path = tmp_journal_path("rt");
        let meta = JournalMeta {
            id: "job1".into(),
            workspace: "ws".into(),
            task: "do the thing".into(),
            ..Default::default()
        };
        let mut j = Journal::create(path.clone(), &meta).unwrap();
        j.append(&Message::system("sys"));
        j.append(&Message::user("hello"));
        let (m2, msgs) = Journal::load(&path).unwrap();
        assert_eq!(m2.id, "job1");
        assert_eq!(m2.task, "do the thing");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, "system");
        assert_eq!(msgs[1].role, "user");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn damaged_tail_is_dropped_not_fatal() {
        let path = tmp_journal_path("dmg");
        let meta = JournalMeta::default();
        let mut j = Journal::create(path.clone(), &meta).unwrap();
        j.append(&Message::user("ok line"));
        // Simulate a torn write from a crash.
        use std::io::Write as _;
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        write!(f, "{{\"role\":\"user\",\"conte").unwrap();
        let (_, msgs) = Journal::load(&path).unwrap();
        assert_eq!(msgs.len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn finish_renames_to_done() {
        let path = tmp_journal_path("fin");
        let j = Journal::create(path.clone(), &JournalMeta::default()).unwrap();
        j.finish(true);
        assert!(!path.exists());
        let done = PathBuf::from(path.to_string_lossy().replace(".inflight.jsonl", ".done.jsonl"));
        assert!(done.exists());
        let _ = std::fs::remove_file(&done);
    }
}
