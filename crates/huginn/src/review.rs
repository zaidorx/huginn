//! Self-review / critic (CP6).
//!
//! Green tests prove a change *runs*; they don't prove it's *good*. After the
//! agent finishes, the harness diffs the work and asks a critic (a review-hatted
//! LLM call, no tools) to find what compiles-but-is-wrong: correctness edge
//! cases, security holes, performance traps, sloppy maintainability. Findings are
//! severity-ranked (P0–P3); the orchestrator auto-fixes the blocking ones (P0/P1)
//! by feeding them back to the agent, and surfaces the rest with a ship verdict.
//!
//! The per-language rubric is loaded progressively — only the languages present
//! in the diff contribute their checklist (borrowed from the code-review-skill
//! progressive-disclosure idea), keeping the critic's context lean and focused.

use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    P0,
    P1,
    P2,
    P3,
}

impl Severity {
    fn parse(tok: &str) -> Option<Self> {
        match tok.to_ascii_uppercase().as_str() {
            "P0" => Some(Severity::P0),
            "P1" => Some(Severity::P1),
            "P2" => Some(Severity::P2),
            "P3" => Some(Severity::P3),
            _ => None,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Severity::P0 => "P0 blocking",
            Severity::P1 => "P1 important",
            Severity::P2 => "P2 minor",
            Severity::P3 => "P3 nit",
        }
    }
    /// P0/P1 are blocking — the orchestrator auto-fixes these.
    pub fn is_blocking(self) -> bool {
        matches!(self, Severity::P0 | Severity::P1)
    }
}

#[derive(Debug, Clone)]
pub struct Finding {
    pub severity: Severity,
    /// Everything after the severity tag: location + issue + suggested fix.
    pub detail: String,
}

#[derive(Debug, Clone, Default)]
pub struct Review {
    pub findings: Vec<Finding>,
    /// The critic's own verdict line, if it emitted one.
    pub said_ship: Option<bool>,
}

impl Review {
    pub fn blocking(&self) -> Vec<&Finding> {
        self.findings.iter().filter(|f| f.severity.is_blocking()).collect()
    }
    pub fn non_blocking(&self) -> Vec<&Finding> {
        self.findings.iter().filter(|f| !f.severity.is_blocking()).collect()
    }
    /// Ship unless there are blocking findings. The explicit critic verdict is
    /// advisory; blocking findings always win (no-ship).
    pub fn ships(&self) -> bool {
        self.blocking().is_empty()
    }
}

/// Parse the critic's output. Lenient: any line beginning with a P0–P3 tag is a
/// finding; a `VERDICT:` line sets the advisory verdict.
pub fn parse(text: &str) -> Review {
    let mut review = Review::default();
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("VERDICT:").or_else(|| line.strip_prefix("Verdict:")) {
            let up = rest.to_ascii_uppercase();
            // Check NO-SHIP / NO SHIP before SHIP (SHIP is a substring).
            if up.contains("NO-SHIP") || up.contains("NO SHIP") || up.contains("NOSHIP") {
                review.said_ship = Some(false);
            } else if up.contains("SHIP") {
                review.said_ship = Some(true);
            }
            continue;
        }
        // A finding: optional leading bullet/`**`, then P0..P3, then the detail.
        let stripped = line.trim_start_matches(['-', '*', '•', ' ']);
        let mut parts = stripped.splitn(2, |c: char| c.is_whitespace());
        if let Some(tag) = parts.next() {
            let tag = tag.trim_matches([':', '*', ')', '(', '.']);
            if let Some(sev) = Severity::parse(tag) {
                let detail = parts.next().unwrap_or("").trim().trim_start_matches([':', '-', ' ']).to_string();
                if !detail.is_empty() {
                    review.findings.push(Finding { severity: sev, detail });
                }
            }
        }
    }
    review
}

/// Extensions of files touched in a unified diff (plus our `NEW FILE:` markers).
pub fn languages_in_diff(diff: &str) -> BTreeSet<String> {
    let mut exts = BTreeSet::new();
    for line in diff.lines() {
        let path = if let Some(p) = line.strip_prefix("+++ b/") {
            Some(p.trim())
        } else if let Some(p) = line.strip_prefix("+++ ") {
            // sometimes just `+++ path`
            Some(p.trim().trim_start_matches("b/"))
        } else {
            line.strip_prefix("--- NEW FILE: ").map(|p| p.trim_end_matches(" ---").trim())
        };
        if let Some(p) = path {
            if let Some(ext) = std::path::Path::new(p).extension().and_then(|e| e.to_str()) {
                exts.insert(ext.to_string());
            }
        }
    }
    exts
}

/// The critic's base instructions: role, lenses, severity definitions, and the
/// strict output format the parser expects.
pub fn critic_system_prompt() -> &'static str {
    r#"You are a senior code reviewer. You are given a unified diff of changes that already build and pass tests. Find what is wrong that tests would NOT catch.

Review through four lenses:
- Correctness: edge cases, off-by-one, error handling, wrong logic, data loss, concurrency races.
- Security: unvalidated input, injection, path traversal, leaked secrets, unsafe deserialization.
- Performance: N+1 queries/calls, allocation or work inside hot loops, blocking calls on an async path, accidental O(n^2).
- Maintainability: dead code, misleading names, missing error context, copy-paste, unsafe code without a SAFETY note.

Severity:
- P0: a real bug, data-loss, or security hole shipped by this diff. Blocking.
- P1: important problem that will bite soon. Blocking.
- P2: minor issue worth fixing.
- P3: nit / style.

Rules:
- Only report genuine problems INTRODUCED or LEFT in this diff. Do not invent issues, do not restate what the code does, do not nitpick formatting (a formatter already ran).
- Be specific and actionable: name the file:line and state the fix.
- If the diff is clean, report no findings.

Output format — nothing else:
  One line per finding: `P<n> <file>:<line> — <the problem and how to fix it>`
  Then exactly one final line: `VERDICT: SHIP` (no P0/P1) or `VERDICT: NO-SHIP`."#
}

/// Build the language-specific portion of the rubric for the languages present.
pub fn rubric_for(exts: &BTreeSet<String>) -> String {
    let mut out = String::new();
    let mut add = |label: &str, body: &str| {
        out.push_str(&format!("\n{label}:\n{body}"));
    };
    let mut seen_ts = false;
    for ext in exts {
        match ext.as_str() {
            "rs" => add(
                "Rust",
                "- unwrap()/expect()/panic! on a path that can fail at runtime\n\
                 - swallowing a Result/Option instead of propagating with `?`\n\
                 - needless .clone()/.to_string()/collect() inside loops\n\
                 - `unsafe` without a // SAFETY: justification\n\
                 - blocking I/O or .await-able work done synchronously in an async fn\n\
                 - integer overflow on user-controlled arithmetic",
            ),
            "py" => add(
                "Python",
                "- bare `except:` or except Exception that hides errors\n\
                 - mutable default arguments (def f(x=[]))\n\
                 - string-built SQL / shell commands (injection)\n\
                 - files/sockets opened without a context manager\n\
                 - == vs is for identity; missing None checks",
            ),
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" if !seen_ts => {
                seen_ts = true;
                add(
                    "TypeScript/JavaScript",
                    "- `any` where a real type is known; non-null `!` hiding a real null\n\
                     - missing await on a Promise; unhandled rejection\n\
                     - == instead of ===; floating timers/listeners not cleaned up\n\
                     - unvalidated user input reaching the DOM/SQL",
                );
            }
            "go" => add(
                "Go",
                "- ignored error returns (`_ = f()` or no check)\n\
                 - goroutine leaks; missing context cancellation\n\
                 - defer inside a loop accumulating resources\n\
                 - data races on shared state without a mutex",
            ),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_findings_and_verdict() {
        let text = "Looks mostly fine.\n\
                    P0 src/main.rs:42 — unwrap() on user input will panic; use ? \n\
                    - P2 src/lib.rs:10 — needless clone in loop\n\
                    VERDICT: NO-SHIP\n";
        let r = parse(text);
        assert_eq!(r.findings.len(), 2);
        assert_eq!(r.findings[0].severity, Severity::P0);
        assert!(r.findings[0].detail.contains("unwrap()"));
        assert_eq!(r.findings[1].severity, Severity::P2);
        assert_eq!(r.said_ship, Some(false));
        assert!(!r.ships()); // P0 present
        assert_eq!(r.blocking().len(), 1);
        assert_eq!(r.non_blocking().len(), 1);
    }

    #[test]
    fn clean_review_ships() {
        let r = parse("VERDICT: SHIP\n");
        assert!(r.findings.is_empty());
        assert!(r.ships());
        assert_eq!(r.said_ship, Some(true));
    }

    #[test]
    fn blocking_overrides_a_ship_verdict() {
        // Critic contradicts itself (says SHIP but flagged a P1) — blocking wins.
        let r = parse("P1 a.rs:1 — race condition\nVERDICT: SHIP\n");
        assert_eq!(r.said_ship, Some(true));
        assert!(!r.ships());
    }

    #[test]
    fn rubric_is_language_scoped() {
        let mut exts = BTreeSet::new();
        exts.insert("rs".to_string());
        let r = rubric_for(&exts);
        assert!(r.contains("Rust"));
        assert!(!r.contains("Python"));
    }

    #[test]
    fn detects_languages_from_diff() {
        let diff = "+++ b/src/main.rs\n@@\n+code\n--- NEW FILE: app/util.py ---\n";
        let langs = languages_in_diff(diff);
        assert!(langs.contains("rs"));
        assert!(langs.contains("py"));
    }
}
