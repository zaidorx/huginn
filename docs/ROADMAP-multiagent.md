# Huginn Roadmap

*2026-06-11. Written after the Phase 2 headless-autonomy platform shipped
(DESIGN-multiagent.md). Goal restated: Huginn is Muninn's headless coding hands,
steered from Matrix with ~zero interactivity, working autonomously against Oz's
real repos. The platform exists; this roadmap is about making it **trustworthy
on real code**, **measurably good**, and **operable from a phone**.*

The sequencing principle is dependency, not novelty: measure what's built →
make it safe to point at real repos → make "done" mean something → make it
operable → let it compound. Each phase has a natural ship-and-stop boundary.

---

## Phase E — Measure what's already shipped  ·  immediate, small plumbing + runs

The reviewer gate + structured reports (Phase A) are exactly the kind of change
that either moves quality or doesn't — and right now we don't know. This is pure
measurement and it gives the *before* number for all the quality work below.

*Correction (2026-06-11): E1 as originally written ("~0 new code") isn't
runnable. The SWE-bench harness drives Huginn through the **one-shot CLI**,
which never touches `run_job` — so the reviewer gate (and the rest of the
Phase A–D job machinery) is simply not in the measured path. Plumbing comes
first.*

- **E0 · Eval mode that exercises the job path.** Make the eval harness run
  through `run_job` so the reviewer gate is actually in the loop being measured.
  Either a `--review` flag on the one-shot CLI path that pulls in the gate, or
  an eval entry point that invokes the worker path directly. Without this, E1
  and E2 measure nothing.
- **E1 · SWE-bench re-run (current build).** Re-run the frozen 39-instance
  subset (handout_huginn_swebench_eval) with the new build, reviewer gate ON,
  vs the 15/39 (38.5%) baseline. Same config/seed. One data point: did A–D help,
  hurt, or wash? Also a smoke test of the whole platform under load.
- **E2 · A/B the gate.** Same subset, reviewer gate OFF, to isolate the gate's
  contribution from everything else that changed.

**Exit:** a number, and a decision on whether the gate earns its slot cost.

---

## Phase F — Safe to point at real repos  ·  the gate before `your-repo`

Today a job edits the workspace in place. For repos Oz cares about, that's the
scariest part of the design: an autonomous 27B writing to real code with no
review surface and no blast-radius limit. Fix that before aiming it at anything
that matters.

- **F1 · Branch + MR workflow.** Every job runs on a fresh `huginn/job-<id>`
  branch; the result Muninn posts is a **GitLab MR link**, not "done." Oz reviews
  the diff on his phone and merges it himself. Turns "trust it landed right" into
  "it drafts, you approve" — the honest trust model for unattended work. Makes the
  reviewer's verdict advisory rather than load-bearing. *(Uses the worktree +
  git machinery already built.)*
- **F2 · Blast-radius circuit breaker.** When a job's diff exceeds N files / M
  lines, it stops and reports `blocked` asking Oz to confirm scope (over the
  events/steer channel that already exists). Catches the "decided to refactor and
  rewrote 40 files" runaway. Cheap insurance.
- **F3 · Close the two field gaps.** (a) Force a `background=true` + `isolated=true`
  delegate through the live worker once — those paths pass tests and compile but
  have never run against real Odin. (b) Orphan-worktree reaper: a startup sweep
  that removes `state/worktrees/*` a crashed job left behind (the adopt/discard
  step is currently manual and a forgetful model leaks them).

**Exit:** Huginn can be aimed at a real repo and the worst case is a stale branch,
not corrupted main.

---

## Phase G — Make "done" mean something  ·  quality

Phase A made the *report* trustworthy; this makes the *work* trustworthy. The
deep issue: a weak local model reviewing weak local work is noisy — one reviewer
vote can rubber-stamp a bad patch or reject a good one, and that gets worse on a
27B, not better.

- **G1 · Repro-test-first discipline.** For a bug fix, the agent writes a *failing
  test that reproduces the bug first*, then fixes until it's green. Converts "the
  LLM thinks it's fixed" into a machine-checked binary, and replaces fuzzy reviewer
  judgment with a fact. The single change most likely to move SWE-bench. Prompt
  discipline + possibly a `repro` kind.
- **G2 · Multi-vote / adversarial reviewer for high-stakes jobs.** When the gate
  matters, run 3 independent reviewer passes (or distinct lenses: correctness /
  does-it-build / does-it-regress) and take majority — the references all do this
  precisely because a single judgment is unreliable. Gated by job importance so it
  doesn't burn slots on trivial work.
- **G3 · SWE-bench re-run #2.** Measure the delta from G1–G2 against the Phase E
  number. This is the payoff check for the whole quality arc.

**Exit:** a "done" from Huginn is backed by a test or a vote, with a number to
prove it.

---

## Phase H — Operable from Matrix  ·  day-two operations

Right now you can't ask "what is Huginn doing?", can't kill a wedged job, and a
stuck job dies silently after 30 min. The journal already holds the state; expose
it.

- **H1 · `code_task_status`.** List in-flight jobs + each one's last progress line
  (read from the journals). "What's Huginn doing right now?" from Element.
- **H2 · Cancel + timeout→escalate.** A cancel path for a wedged job, and a job
  that stalls or runs long *pings Oz* over the events channel instead of timing
  out in silence.
- **H3 · Blocked-job interactivity loop** *(Oz's "for later")*. A job that reports
  `blocked` with `needs_from_user` pings the room and **resumes on Oz's reply** —
  the events/steer subjects + the journal-resume machinery already carry
  everything required; this is the wiring. The minimal-interactivity story done
  right: async, phone-friendly, no terminal.

**Exit:** the headless agent is a thing you supervise, not a thing you launch and
hope.

---

## Phase I — Compounding intelligence  ·  later

- **I1 · Per-repo learned memory.** After a few jobs in `your-repo`, Huginn should
  *know* your-repo — its build/test commands, conventions, the gotcha that always
  bites. AGENTS.md is the static version; a learned-facts layer per workspace
  (built on the existing `remember`/memory.rs) makes every job better than the
  last. The difference between a tool and an assistant that knows your codebase.
- **I2 · Slot priority / Odin sharing.** Huginn and the interactive Muninn persona
  share Odin's two slots; a background fan-out + reviewer can starve the
  conversation Oz is having. At minimum make Huginn aware it's sharing; ideally
  interactive requests preempt batch coding work. Not urgent until it's hit.

---

## Explicitly NOT now

- Proactive job proposal (Huginn suggesting work) — premature.
- Full cross-job project continuity ("keep going on yesterday's thing") — real,
  but let journal-resume settle first.
- Deeper orchestrator hierarchies (depth > 1) — depth-1 with good kinds wins on a
  27B.

---

## One-look ordering

| Phase | Theme | Headline items | When |
|---|---|---|---|
| **E** | Measure | eval-via-run_job plumbing, then SWE-bench re-run + A/B the gate | now |
| **F** | Safe for real repos | branch/MR, blast-radius guard, close field gaps | before `your-repo` |
| **G** | "Done" means something | repro-test-first, multi-vote reviewer, re-measure | quality arc |
| **H** | Operable from Matrix | status, cancel, blocked→ping→resume | day-two ops |
| **I** | Compounding | per-repo memory, slot priority | later |

If forced to three: **F1 (branch/MR)** makes it safe to point at real code,
**G1 (repro-test-first)** makes "done" mean something, **E1 (measure)** tells us
if any of it works. Those bracket the whole effort.
