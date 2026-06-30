//! Append-only file logger with per-day rotation. The TUI runs on the alternate
//! screen, so anything on stderr is invisible — errors, LLM round-trips, tool
//! calls, and the command-policy audit trail go here instead, so a session can be
//! reconstructed after the fact (`tail -f` the path printed at startup).
//!
//! Deliberately tiny: one file behind a mutex, local-time stamps, a level tag, no
//! log crate, no async. Logs are split per calendar day — `huginn-YYYY-MM-DD.log`
//! in the state dir — and files older than `HUGINN_LOG_MAX_DAYS` (default 14) are
//! pruned. Setting `HUGINN_LOG` to an explicit path opts out: that exact file is
//! used with no dating or pruning (e.g. a harness that wants one shared log).

use chrono::Local;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Dated log files kept before the oldest are deleted. Override: `HUGINN_LOG_MAX_DAYS`.
const DEFAULT_MAX_DAYS: usize = 14;

struct Sink {
    file: File,
    /// `YYYY-MM-DD` of the open file; once the wall-clock day passes this, roll over.
    day: String,
    /// Template (`…/huginn.log`) used to derive dated names. `None` = explicit
    /// `HUGINN_LOG` override: never roll over, never prune.
    template: Option<PathBuf>,
}

static SINK: OnceLock<Option<Mutex<Sink>>> = OnceLock::new();

/// Resolve the default log template: `$XDG_STATE_HOME/huginn/huginn.log`, else
/// `~/.local/state/huginn/huginn.log`, else `/tmp/huginn/huginn.log`. The date is
/// inserted into the stem at open time (see [`dated_path`]).
fn default_template() -> PathBuf {
    let base = std::env::var("XDG_STATE_HOME")
        .map(PathBuf::from)
        .ok()
        .or_else(|| std::env::var("HOME").ok().map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("huginn").join("huginn.log")
}

/// Insert a `-YYYY-MM-DD` date into a template's stem:
/// `…/huginn.log` + `2026-06-11` → `…/huginn-2026-06-11.log`.
fn dated_path(template: &Path, day: &str) -> PathBuf {
    let dir = template.parent().unwrap_or_else(|| Path::new("."));
    let stem = template.file_stem().and_then(|s| s.to_str()).unwrap_or("huginn");
    let ext = template.extension().and_then(|s| s.to_str()).unwrap_or("log");
    dir.join(format!("{stem}-{day}.{ext}"))
}

/// Retention window in days, from `HUGINN_LOG_MAX_DAYS` (clamped to ≥1), else default.
fn max_days() -> usize {
    std::env::var("HUGINN_LOG_MAX_DAYS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&d| d >= 1)
        .unwrap_or(DEFAULT_MAX_DAYS)
}

/// Open (create + append) a file, creating parent dirs. `None` on any failure so
/// logging never takes down the agent.
fn open(p: &Path) -> Option<File> {
    p.parent()
        .map(fs::create_dir_all)
        .transpose()
        .ok()
        .and_then(|_| OpenOptions::new().create(true).append(true).open(p).ok())
}

/// Delete dated log files older than the retention window. Only files matching the
/// exact `{stem}-YYYY-MM-DD.{ext}` shape are considered, so unrelated files (and an
/// explicit-override log) are never touched. ISO dates sort lexically, so a plain
/// sort puts the oldest first. Best-effort: any IO error just skips pruning.
fn prune(template: &Path) {
    let keep = max_days();
    let dir = match template.parent() {
        Some(d) => d,
        None => return,
    };
    let stem = template.file_stem().and_then(|s| s.to_str()).unwrap_or("huginn");
    let ext = template.extension().and_then(|s| s.to_str()).unwrap_or("log");
    let prefix = format!("{stem}-");
    let suffix = format!(".{ext}");
    let exact_len = prefix.len() + 10 + suffix.len(); // 10 = len("YYYY-MM-DD")
    let mut dated: Vec<PathBuf> = match fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with(&prefix) && n.ends_with(&suffix) && n.len() == exact_len)
                    .unwrap_or(false)
            })
            .collect(),
        Err(_) => return,
    };
    if dated.len() <= keep {
        return;
    }
    let remove = dated.len() - keep;
    dated.sort();
    for p in dated.into_iter().take(remove) {
        let _ = fs::remove_file(p);
    }
}

/// Open today's log (create + append) and prune the backlog. Idempotent; failure is
/// swallowed so logging never takes down the agent. Returns the resolved path.
pub fn init() -> PathBuf {
    let day = Local::now().format("%Y-%m-%d").to_string();
    let (file_path, template) = match std::env::var("HUGINN_LOG") {
        Ok(p) => (PathBuf::from(p), None), // explicit override: verbatim, no rotation
        Err(_) => {
            let t = default_template();
            (dated_path(&t, &day), Some(t))
        }
    };
    let file = open(&file_path);
    if let Some(t) = &template {
        prune(t);
    }
    let sink = file.map(|f| Mutex::new(Sink { file: f, day, template }));
    let _ = SINK.set(sink);
    line("info", &format!("──── session start (pid {}) ────", std::process::id()));
    file_path
}

/// Append one timestamped line, tagged with this process's pid so concurrent
/// huginn instances (e.g. parallel SWE-bench inference) sharing the day's file can
/// be told apart. Rolls over to a new file at midnight (dated mode). No-op if the
/// sink failed to open.
pub fn line(level: &str, msg: &str) {
    if let Some(Some(m)) = SINK.get() {
        if let Ok(mut sink) = m.lock() {
            let now = Local::now();
            // Per-day rollover: if the day advanced and we're using dated files,
            // switch to today's file and prune. Best-effort — on failure we keep
            // writing to the current (previous-day) file rather than lose the line.
            if let Some(template) = sink.template.clone() {
                let today = now.format("%Y-%m-%d").to_string();
                if today != sink.day {
                    if let Some(f) = open(&dated_path(&template, &today)) {
                        sink.file = f;
                        sink.day = today;
                        prune(&template);
                    }
                }
            }
            let ts = now.format("%Y-%m-%d %H:%M:%S%.3f");
            let _ = writeln!(sink.file, "{ts} [{}] [{level}] {msg}", std::process::id());
        }
    }
}

/// `log!("info", "msg {}", x)` — format then append.
#[macro_export]
macro_rules! log {
    ($level:expr, $($arg:tt)*) => {
        $crate::logging::line($level, &format!($($arg)*))
    };
}
