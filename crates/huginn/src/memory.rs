//! Project-scoped, cross-session memory (CP8).
//!
//! A coding agent that forgets the codebase every run keeps re-learning the same
//! things. This is a deliberately simple, **standalone** fact store — plain
//! markdown at `<root>/.huginn/memory.md`, scoped to the workspace — that
//! survives between sessions. It is loaded into the system prompt at startup (the
//! agent's mental model on turn one) and appended to via the `remember` tool as
//! the agent learns durable facts (architecture, conventions, where things live,
//! gotchas). Human-readable on purpose: Oz can read or edit it, and it can be
//! committed to travel with the repo. (A Muninn-memory bridge stays a possible
//! additive step later; standalone keeps Huginn self-contained for now.)

use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

const MEM_DIR: &str = ".huginn";
const MEM_REL: &str = ".huginn/memory.md";
const HEADER: &str = "# Huginn memory — durable facts about this project\n\n";

/// Path to the memory file for a workspace.
pub fn path(root: &Path) -> PathBuf {
    root.join(MEM_REL)
}

/// The remembered facts (trimmed), or None if there are none yet.
pub fn load(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path(root)).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// The bullet facts only (no header), one per line, for keyword recall.
fn facts(root: &Path) -> Vec<String> {
    std::fs::read_to_string(path(root))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().strip_prefix("- ").map(str::to_string))
        .collect()
}

/// Append a durable fact. Returns false if it's a duplicate (no write made).
pub fn remember(root: &Path, fact: &str) -> Result<bool> {
    let fact = fact.trim();
    if fact.is_empty() {
        bail!("refusing to remember an empty fact");
    }
    if facts(root).iter().any(|f| f == fact) {
        return Ok(false);
    }
    std::fs::create_dir_all(root.join(MEM_DIR))?;
    let mut content = std::fs::read_to_string(path(root)).unwrap_or_default();
    if content.trim().is_empty() {
        content = HEADER.to_string();
    } else if !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(&format!("- {fact}\n"));
    std::fs::write(path(root), content)?;
    Ok(true)
}

/// Recall facts, optionally filtered to those containing every whitespace-split
/// term of `query` (case-insensitive). An empty query returns everything.
pub fn recall(root: &Path, query: Option<&str>) -> Vec<String> {
    let all = facts(root);
    match query.map(str::trim).filter(|q| !q.is_empty()) {
        None => all,
        Some(q) => {
            let terms: Vec<String> = q.split_whitespace().map(|t| t.to_lowercase()).collect();
            all.into_iter()
                .filter(|f| {
                    let lf = f.to_lowercase();
                    terms.iter().all(|t| lf.contains(t))
                })
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        // A unique scratch dir under the system temp, no Date/rand needed. Uses
        // create_dir (atomic, fails if the dir exists) rather than an exists()
        // probe so two tests running in parallel can't claim the same dir — a
        // TOCTOU that surfaced as flaky failures when scheduling shifted.
        let base = std::env::temp_dir();
        let mut n = 0u32;
        loop {
            let p = base.join(format!("huginn-mem-test-{n}"));
            match std::fs::create_dir(&p) {
                Ok(()) => return p,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
                Err(e) => panic!("creating temp dir {}: {e}", p.display()),
            }
        }
    }

    #[test]
    fn remember_load_dedup_and_recall() {
        let root = tmp();
        assert!(load(&root).is_none());

        assert!(remember(&root, "auth lives in src/auth.rs").unwrap());
        assert!(remember(&root, "DB migrations run via `cargo xtask migrate`").unwrap());
        // Duplicate is a no-op.
        assert!(!remember(&root, "auth lives in src/auth.rs").unwrap());

        let loaded = load(&root).unwrap();
        assert!(loaded.contains("# Huginn memory"));
        assert!(loaded.contains("auth lives in src/auth.rs"));

        // Recall: all, then keyword-filtered.
        assert_eq!(recall(&root, None).len(), 2);
        let hits = recall(&root, Some("auth"));
        assert_eq!(hits.len(), 1);
        assert!(hits[0].contains("src/auth.rs"));
        assert!(recall(&root, Some("nonexistent token")).is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_fact_is_rejected() {
        let root = tmp();
        assert!(remember(&root, "   ").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
