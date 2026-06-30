//! Lightweight, non-destructive per-task checkpoints.
//!
//! Before each task we snapshot the workspace's tracked state with
//! `git stash create` — which produces a commit object WITHOUT touching the
//! branch, index, or working tree. `/undo` restores tracked files from that
//! snapshot. This never auto-commits to the user's branch.
//!
//! Limitation (documented to the user): untracked files the agent newly created
//! are not removed by an undo. Full isolation is the CP10 diff-sandbox's job.

use anyhow::{anyhow, bail, Result};
use std::path::Path;
use std::process::{Command, Output};

fn git(root: &Path, args: &[&str]) -> Option<Output> {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()
}

pub fn is_repo(root: &Path) -> bool {
    git(root, &["rev-parse", "--is-inside-work-tree"])
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Create a detached worktree of `root` at `dest` (for an isolated delegate
/// child: it edits a private copy, so parallel workers never trample each other
/// or the orchestrator). Detached HEAD — no branch litter; the child's changes
/// stay as a dirty tree the orchestrator diffs/applies/discards.
pub fn worktree_add(root: &Path, dest: &Path) -> Result<()> {
    if !is_repo(root) {
        bail!("workspace is not a git repository — isolation needs git worktrees");
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let dest_s = dest.to_string_lossy().to_string();
    let out = git(root, &["worktree", "add", "--detach", &dest_s])
        .ok_or_else(|| anyhow!("failed to run git worktree add"))?;
    if !out.status.success() {
        bail!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Snapshot tracked state non-destructively. Returns a commit SHA to restore to,
/// or None if the workspace isn't a git repo.
pub fn snapshot(root: &Path) -> Option<String> {
    if !is_repo(root) {
        return None;
    }
    // `git stash create` snapshots tracked changes without modifying anything.
    if let Some(out) = git(root, &["stash", "create"]) {
        if out.status.success() {
            let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !sha.is_empty() {
                return Some(sha);
            }
        }
    }
    // Clean working tree → the snapshot is just current HEAD.
    let head = git(root, &["rev-parse", "HEAD"])?;
    if head.status.success() {
        let sha = String::from_utf8_lossy(&head.stdout).trim().to_string();
        if !sha.is_empty() {
            return Some(sha);
        }
    }
    None
}

/// Stage everything and commit, returning the new short SHA. Returns `Ok(None)`
/// if there was nothing to commit (or the workspace isn't a git repo). Used to
/// checkpoint each completed plan phase to history.
pub fn commit_all(root: &Path, message: &str) -> Result<Option<String>> {
    if !is_repo(root) {
        return Ok(None);
    }
    let add = git(root, &["add", "-A"]).ok_or_else(|| anyhow!("failed to run git add"))?;
    if !add.status.success() {
        bail!("git add failed: {}", String::from_utf8_lossy(&add.stderr).trim());
    }
    // Nothing staged → nothing to commit (exit 0 from --quiet means no diff).
    if let Some(diff) = git(root, &["diff", "--cached", "--quiet"]) {
        if diff.status.success() {
            return Ok(None);
        }
    }
    let out = git(root, &["commit", "-m", message]).ok_or_else(|| anyhow!("failed to run git commit"))?;
    if !out.status.success() {
        bail!("git commit failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let sha = git(root, &["rev-parse", "--short", "HEAD"])
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    Ok(sha)
}

/// The diff of everything that changed since `base` (a snapshot/HEAD SHA): the
/// unified diff of tracked changes plus the full contents of any new untracked
/// files. Excludes PLAN.md and lockfiles (review noise). Returns None if not a
/// repo; an empty string means nothing changed. The result is capped to `cap`
/// bytes so a huge diff can't blow up the critic's context.
pub fn diff_since(root: &Path, base: &str, cap: usize) -> Option<String> {
    if !is_repo(root) {
        return None;
    }
    let mut out = String::new();
    let excludes = [
        ":(exclude)PLAN.md",
        ":(exclude).huginn/",
        ":(exclude)Cargo.lock",
        ":(exclude)*.lock",
    ];
    let mut args = vec!["diff", base, "--", "."];
    args.extend(excludes.iter().copied());
    if let Some(o) = git(root, &args) {
        if o.status.success() {
            out.push_str(&String::from_utf8_lossy(&o.stdout));
        }
    }
    // Untracked new files (not yet committed this turn) shown in full. We can't
    // rely on .gitignore existing, so explicitly skip build-artifact dirs and
    // anything binary/oversized — otherwise e.g. cargo's target/ floods review.
    if let Some(o) = git(root, &["ls-files", "--others", "--exclude-standard"]) {
        if o.status.success() {
            for f in String::from_utf8_lossy(&o.stdout).lines() {
                let f = f.trim();
                if f.is_empty() || !reviewable_untracked(f) {
                    continue;
                }
                match std::fs::read_to_string(root.join(f)) {
                    // Skip binary (read_to_string fails) and very large files.
                    Ok(content) if content.len() <= 40_000 => {
                        out.push_str(&format!("\n--- NEW FILE: {f} ---\n{content}\n"));
                    }
                    _ => {}
                }
            }
        }
    }
    if out.len() > cap {
        let mut idx = cap;
        while !out.is_char_boundary(idx) {
            idx -= 1;
        }
        out.truncate(idx);
        out.push_str("\n…(diff truncated for review)\n");
    }
    Some(out)
}

/// Whether an untracked path is worth showing the critic — excludes common
/// build-artifact / dependency directories and lockfiles even when no
/// .gitignore is present to filter them.
fn reviewable_untracked(path: &str) -> bool {
    const SKIP_DIRS: [&str; 8] = [
        "target/",
        "node_modules/",
        "dist/",
        "build/",
        ".git/",
        ".huginn/",
        "vendor/",
        ".venv/",
    ];
    if path == "PLAN.md" || path.ends_with(".lock") {
        return false;
    }
    if path.contains("__pycache__/") {
        return false;
    }
    !SKIP_DIRS.iter().any(|d| path.starts_with(d) || path.contains(&format!("/{d}")))
}

/// Restore tracked files to the snapshot state.
pub fn restore(root: &Path, snapshot: &str) -> Result<()> {
    let out = git(root, &["checkout", snapshot, "--", "."])
        .ok_or_else(|| anyhow!("failed to run git"))?;
    if !out.status.success() {
        bail!("git restore failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untracked_filter_skips_artifacts_keeps_source() {
        assert!(reviewable_untracked("src/main.rs"));
        assert!(reviewable_untracked("app/components/Button.tsx"));
        assert!(!reviewable_untracked("target/debug/deps/foo.rlib"));
        assert!(!reviewable_untracked("node_modules/left-pad/index.js"));
        assert!(!reviewable_untracked("crate/target/x")); // nested build dir
        assert!(!reviewable_untracked("Cargo.lock"));
        assert!(!reviewable_untracked("PLAN.md"));
        assert!(!reviewable_untracked("pkg/__pycache__/m.cpython-311.pyc"));
    }
}
