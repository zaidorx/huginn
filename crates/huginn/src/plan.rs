//! Planning discipline (CP5).
//!
//! For a large task, the agent commits to a phased plan up front and then works
//! through it one phase at a time, checkpointing each completed phase to git.
//! The plan is mirrored to `PLAN.md` at the workspace root — the human-facing
//! record (borrowed from the r/LocalLLaMA PLAN.md workflow) — while the live
//! state lives here so the harness can enforce follow-through: a weak local
//! model tends to do phase 1 and declare victory, so the agent loop nudges it to
//! keep going while phases remain pending, rather than trusting it to remember.

#[derive(Debug, Clone, PartialEq)]
pub enum PhaseStatus {
    Pending,
    Active,
    Done,
}

#[derive(Debug, Clone)]
pub struct Phase {
    pub title: String,
    pub detail: String,
    pub status: PhaseStatus,
    /// What was actually done, filled in when the phase is completed.
    pub summary: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub goal: String,
    pub phases: Vec<Phase>,
}

impl Plan {
    /// Build a plan from a goal and ordered (title, detail) phases. The first
    /// phase is activated immediately.
    pub fn new(goal: impl Into<String>, phases: Vec<(String, String)>) -> Self {
        let mut phases: Vec<Phase> = phases
            .into_iter()
            .map(|(title, detail)| Phase {
                title,
                detail,
                status: PhaseStatus::Pending,
                summary: None,
            })
            .collect();
        if let Some(first) = phases.first_mut() {
            first.status = PhaseStatus::Active;
        }
        Self { goal: goal.into(), phases }
    }

    pub fn active_index(&self) -> Option<usize> {
        self.phases.iter().position(|p| p.status == PhaseStatus::Active)
    }

    pub fn pending_remaining(&self) -> usize {
        self.phases
            .iter()
            .filter(|p| p.status != PhaseStatus::Done)
            .count()
    }

    pub fn all_done(&self) -> bool {
        self.phases.iter().all(|p| p.status == PhaseStatus::Done)
    }

    /// Mark the active phase done (recording `summary`) and activate the next.
    /// Returns the title of the newly-active phase, or None if the plan is now
    /// complete. Errors only if there is no active phase to advance.
    pub fn advance(&mut self, summary: impl Into<String>) -> Result<Option<String>, String> {
        let idx = self
            .active_index()
            .ok_or_else(|| "there is no active phase to advance".to_string())?;
        self.phases[idx].status = PhaseStatus::Done;
        self.phases[idx].summary = Some(summary.into());
        if let Some(next) = self.phases.get_mut(idx + 1) {
            next.status = PhaseStatus::Active;
            Ok(Some(next.title.clone()))
        } else {
            Ok(None)
        }
    }

    /// A one-line status for harness reminders, e.g. "phase 2/4 active: Wire UI".
    pub fn status_line(&self) -> String {
        match self.active_index() {
            Some(i) => format!(
                "phase {}/{} active: {}",
                i + 1,
                self.phases.len(),
                self.phases[i].title
            ),
            None if self.all_done() => "all phases complete".to_string(),
            None => "no active phase".to_string(),
        }
    }

    /// Render the plan as `PLAN.md` content: a checklist with the active phase
    /// marked, completed phases checked with their summary.
    pub fn render_markdown(&self) -> String {
        let mut out = format!("# Plan\n\n**Goal:** {}\n\n", self.goal.trim());
        for (i, p) in self.phases.iter().enumerate() {
            let (box_, marker) = match p.status {
                PhaseStatus::Done => ("[x]", ""),
                PhaseStatus::Active => ("[ ]", " ← active"),
                PhaseStatus::Pending => ("[ ]", ""),
            };
            out.push_str(&format!("{} {}. **{}**{}\n", box_, i + 1, p.title.trim(), marker));
            if !p.detail.trim().is_empty() {
                out.push_str(&format!("   {}\n", p.detail.trim()));
            }
            if let Some(s) = &p.summary {
                out.push_str(&format!("   _done: {}_\n", s.trim()));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Plan {
        Plan::new(
            "Add a widget",
            vec![
                ("Scaffold".into(), "create files".into()),
                ("Wire up".into(), "connect to app".into()),
                ("Test".into(), "verify build".into()),
            ],
        )
    }

    #[test]
    fn first_phase_starts_active() {
        let p = sample();
        assert_eq!(p.active_index(), Some(0));
        assert_eq!(p.pending_remaining(), 3);
        assert!(!p.all_done());
        assert!(p.status_line().contains("phase 1/3 active: Scaffold"));
    }

    #[test]
    fn advancing_walks_phases_then_completes() {
        let mut p = sample();
        assert_eq!(p.advance("made files").unwrap(), Some("Wire up".to_string()));
        assert_eq!(p.active_index(), Some(1));
        assert_eq!(p.pending_remaining(), 2);
        assert_eq!(p.advance("connected").unwrap(), Some("Test".to_string()));
        assert_eq!(p.advance("green").unwrap(), None);
        assert!(p.all_done());
        // Advancing a completed plan is an error (no active phase).
        assert!(p.advance("x").is_err());
    }

    #[test]
    fn markdown_marks_done_active_and_summaries() {
        let mut p = sample();
        p.advance("created src/widget.rs").unwrap();
        let md = p.render_markdown();
        assert!(md.contains("[x] 1. **Scaffold**"));
        assert!(md.contains("_done: created src/widget.rs_"));
        assert!(md.contains("[ ] 2. **Wire up** ← active"));
        assert!(md.contains("[ ] 3. **Test**"));
    }
}
