//! Structured job reports — the trust layer for headless work.
//!
//! A headless caller (the NATS worker, a delegate orchestrator, Muninn relaying
//! to Matrix) can't interpret prose reliably; a small model's "I think that
//! completes the task!" is not a result. So every job/child ends by emitting a
//! machine-checkable `JobReport` as pure JSON: outcome, what was verified and
//! how, files touched, and what (if anything) is needed from the user. The
//! reviewer gate likewise returns a parseable `Verdict`.
//!
//! Parsing is deliberately forgiving (fences stripped, JSON located inside
//! surrounding prose) because a 27B model decorates output no matter how firmly
//! it is told not to — the schema is enforced by serde, not by hoping.

use serde::{Deserialize, Serialize};

/// The structured result of a job or delegated subtask.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct JobReport {
    /// "done" | "partial" | "blocked" | "failed".
    pub outcome: String,
    /// What was accomplished, concisely, for a reader who didn't watch the work.
    pub summary: String,
    /// Workspace-relative paths created or modified.
    pub files_touched: Vec<String>,
    /// What was run to verify (commands + their results), or empty if nothing was.
    pub verification: String,
    /// What the user must provide/decide for the work to proceed (only when
    /// outcome is "blocked" or "partial").
    pub needs_from_user: String,
}

impl JobReport {
    /// A fallback report wrapping a plain prose answer, used when the model
    /// could not produce parseable JSON: honest about being unverified.
    pub fn fallback(answer: &str, ok: bool) -> Self {
        JobReport {
            outcome: if ok { "done" } else { "failed" }.to_string(),
            summary: answer.chars().take(2000).collect(),
            verification: String::new(),
            ..Default::default()
        }
    }

    pub fn is_done(&self) -> bool {
        self.outcome == "done"
    }

    /// Clamp a model-produced report into the contract: outcome lowercased and
    /// restricted to the four valid states (anything else = "partial" — the
    /// honest reading of an outcome we can't interpret).
    pub fn normalize(mut self) -> Self {
        self.outcome = self.outcome.trim().to_ascii_lowercase();
        if !matches!(self.outcome.as_str(), "done" | "partial" | "blocked" | "failed") {
            self.outcome = "partial".to_string();
        }
        self
    }
}

/// An independent reviewer's verdict over a finished job.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Verdict {
    pub approved: bool,
    /// Blocking problems the worker must fix (empty when approved).
    pub must_fix: Vec<String>,
    /// Non-blocking observations.
    pub notes: String,
}

/// The end-of-job instruction that elicits a `JobReport`.
pub fn report_prompt() -> &'static str {
    r#"The task is over. Reply with ONLY a JSON object (no prose, no markdown fences) matching exactly this schema:
{
  "outcome": "done" | "partial" | "blocked" | "failed",
  "summary": "<what was accomplished, 1-4 sentences, concrete>",
  "files_touched": ["<workspace-relative path>", ...],
  "verification": "<commands you ran to verify and their results, or empty string if none>",
  "needs_from_user": "<what the user must provide/decide, or empty string>"
}
Rules: "done" ONLY if the work is complete AND verification ran clean; incomplete-but-progressing = "partial"; waiting on something only the user can give = "blocked". Never claim "done" with empty verification unless the task needed no verification."#
}

/// The end-of-review instruction that elicits a `Verdict`.
pub fn verdict_prompt() -> &'static str {
    r#"Reply with ONLY a JSON object (no prose, no markdown fences) matching exactly this schema:
{
  "approved": true | false,
  "must_fix": ["<blocking problem>", ...],
  "notes": "<non-blocking observations or empty string>"
}
Approve ONLY if the diff satisfies the task and your own verification run passed. List every blocking problem in must_fix when rejecting."#
}

/// Locate and parse the first JSON object in `text` (fences and prose around it
/// are tolerated). Returns None when nothing parseable is found.
pub fn extract_json<T: for<'de> Deserialize<'de>>(text: &str) -> Option<T> {
    let start = text.find('{')?;
    // Walk to the matching close brace (string-aware), so trailing prose after
    // the object doesn't break the parse.
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escape = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if escape {
            escape = false;
            continue;
        }
        match b {
            b'\\' if in_str => escape = true,
            b'"' => in_str = !in_str,
            b'{' if !in_str => depth += 1,
            b'}' if !in_str => {
                depth -= 1;
                if depth == 0 {
                    return serde_json::from_str(&text[start..=i]).ok();
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_clean_report() {
        let r: JobReport = extract_json(
            r#"{"outcome":"done","summary":"fixed","files_touched":["src/a.rs"],"verification":"cargo test: 12 passed","needs_from_user":""}"#,
        )
        .unwrap();
        assert!(r.is_done());
        assert_eq!(r.files_touched, vec!["src/a.rs"]);
    }

    #[test]
    fn parses_report_wrapped_in_fences_and_prose() {
        let text = "Sure! Here is the report:\n```json\n{\"outcome\": \"partial\", \"summary\": \"half done\"}\n```\nLet me know!";
        let r: JobReport = extract_json(text).unwrap();
        assert_eq!(r.outcome, "partial");
        assert!(r.files_touched.is_empty()); // defaults fill missing fields
    }

    #[test]
    fn braces_inside_strings_do_not_confuse_the_scanner() {
        let text = r#"{"outcome":"done","summary":"added fn main() { ... } stub","verification":""}"#;
        let r: JobReport = extract_json(text).unwrap();
        assert!(r.summary.contains("{ ... }"));
    }

    #[test]
    fn garbage_yields_none() {
        assert!(extract_json::<JobReport>("no json here at all").is_none());
        assert!(extract_json::<JobReport>("{ broken json ").is_none());
    }

    #[test]
    fn verdict_roundtrip() {
        let v: Verdict =
            extract_json(r#"{"approved":false,"must_fix":["tests not run"],"notes":""}"#).unwrap();
        assert!(!v.approved);
        assert_eq!(v.must_fix.len(), 1);
    }

    #[test]
    fn fallback_is_honest_about_verification() {
        let r = JobReport::fallback("did some stuff", true);
        assert_eq!(r.outcome, "done");
        assert!(r.verification.is_empty());
    }
}
