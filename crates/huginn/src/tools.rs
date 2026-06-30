//! The agent's hands: file and shell tools, a `Tool` trait, and a registry that
//! exposes them to the model as OpenAI function definitions.

use crate::edit;
use crate::llm::{FunctionDef, ToolDef};
use crate::lsp::{self, Lsp};
use crate::memory;
use crate::plan::Plan;
use crate::repomap;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// Shared execution context — chiefly the workspace root, which sandboxes paths.
/// Clone is cheap (PathBuf + Arcs) — subagents clone it, swapping in their own
/// plan slot.
#[derive(Clone)]
pub struct ToolContext {
    pub root: PathBuf,
    /// Run a language formatter on files after they're edited/written.
    pub format_on_edit: bool,
    /// Code-intelligence backend (language servers), shared across tools.
    pub lsp: Arc<Lsp>,
    /// The current multi-phase plan, if one is in flight (CP5).
    pub plan: Arc<Mutex<Option<Plan>>>,
    /// Commit the workspace at each completed plan phase.
    pub commit_per_phase: bool,
    /// Process-group ids of commands that backgrounded a long-lived process (a dev
    /// server, etc.). Each `run_command` runs in its own group; backgrounded ones
    /// are recorded here so the frontend can reap them on exit. Shared so the TUI
    /// can read it after the agent task is gone.
    pub spawned: Arc<Mutex<Vec<u32>>>,
}

impl ToolContext {
    /// Resolve a workspace-relative path, refusing anything that escapes root.
    pub fn resolve(&self, rel: &str) -> Result<PathBuf> {
        let joined = normalize(&self.root.join(rel));
        if !joined.starts_with(&self.root) {
            bail!("path '{rel}' escapes the workspace root");
        }
        Ok(joined)
    }

    /// Best-effort: run a language formatter on a just-edited file, in place.
    /// Returns a short note if it ran. Never fails the edit — a missing formatter,
    /// or one that refuses (e.g. invalid syntax), is silently skipped.
    pub fn format_file(&self, rel: &str) -> Option<String> {
        if !self.format_on_edit {
            return None;
        }
        let ext = Path::new(rel).extension()?.to_str()?;
        let cmd = formatter_for(ext)?;
        let bin = cmd[0];
        // Probe that the binary exists (output() errors only on spawn failure).
        if Command::new(bin).arg("--version").output().is_err() {
            return None;
        }
        let ran = Command::new(bin)
            .args(&cmd[1..])
            .arg(rel)
            .current_dir(&self.root)
            .output();
        match ran {
            Ok(o) if o.status.success() => Some(format!("formatted with {bin}")),
            _ => None,
        }
    }
}

/// Lexically normalize a path (resolve `.` and `..`) without touching the disk.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Map a file extension to a formatter command (binary + leading args; the file
/// path is appended). Returns None for extensions we don't auto-format.
fn formatter_for(ext: &str) -> Option<Vec<&'static str>> {
    Some(match ext {
        "rs" => vec!["rustfmt", "--edition", "2021"],
        "ts" | "tsx" | "js" | "jsx" | "json" | "css" | "scss" | "html" | "md" => {
            vec!["prettier", "--write"]
        }
        "py" => vec!["black", "-q"],
        "go" => vec!["gofmt", "-w"],
        _ => return None,
    })
}

/// Reject an edit that would turn a previously-parsing file into one with
/// syntax errors. Languages without a tree-sitter grammar are not gated, and a
/// file that already failed to parse is not gated (only regressions are caught).
fn syntax_guard(rel: &str, before: &str, after: &str) -> Result<()> {
    if let Some(ext) = Path::new(rel).extension().and_then(|e| e.to_str()) {
        if repomap::has_syntax_error(before, ext) == Some(false)
            && repomap::has_syntax_error(after, ext) == Some(true)
        {
            bail!(
                "this edit would introduce a syntax error in {rel} (the file no longer parses) — review and correct the change, then try again"
            );
        }
    }
    Ok(())
}

/// Append a formatter note to a tool result if formatting ran.
fn with_format(mut note: String, ctx: &ToolContext, rel: &str) -> String {
    if let Some(f) = ctx.format_file(rel) {
        note.push_str(&format!(" · {f}"));
    }
    note
}

pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn parameters(&self) -> Value;
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String>;
}

fn arg_str(args: &Value, key: &str) -> Result<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .with_context(|| format!("missing required string argument '{key}'"))
}

fn arg_usize(args: &Value, key: &str) -> Option<usize> {
    args.get(key).and_then(Value::as_u64).map(|n| n as usize)
}

// ---- read_file ------------------------------------------------------------

pub struct ReadFile;
impl Tool for ReadFile {
    fn name(&self) -> &'static str {
        "read_file"
    }
    fn description(&self) -> &'static str {
        "Read a UTF-8 text file from the workspace. Optionally restrict to a line range. \
         Each line is prefixed with a `LINE#HASH| ` anchor (e.g. `12#3a9f| code`) for \
         use with the `edit` tool. Large files are summarized to their structure unless \
         you pass a line range."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative file path"},
                "start_line": {"type": "integer", "description": "1-based first line (optional)"},
                "end_line": {"type": "integer", "description": "1-based last line, inclusive (optional)"}
            },
            "required": ["path"]
        })
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let path = arg_str(args, "path")?;
        let full = ctx.resolve(&path)?;
        let content = std::fs::read_to_string(&full)
            .with_context(|| format!("reading {}", full.display()))?;
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let has_range = args.get("start_line").is_some() || args.get("end_line").is_some();

        // Summarize-don't-dump: for a large file read without a range, return its
        // structural outline instead of the full contents, to keep context lean.
        const SUMMARY_THRESHOLD: usize = 600;
        if !has_range && total > SUMMARY_THRESHOLD {
            if let Some(ext) = Path::new(&path).extension().and_then(|e| e.to_str()) {
                if let Some(syms) = repomap::outline(&content, ext) {
                    if !syms.is_empty() {
                        let mut out = format!(
                            "{path} is large ({total} lines) — showing structure instead of \
                             full contents. Read a specific line range (start_line/end_line) \
                             to see code with anchors.\n\n"
                        );
                        for s in &syms {
                            out.push_str(&format!("  {} {} (L{})\n", s.kind, s.name, s.line));
                        }
                        return Ok(out);
                    }
                }
            }
        }

        let start = arg_usize(args, "start_line").unwrap_or(1).max(1);
        let mut end = arg_usize(args, "end_line").unwrap_or(total).min(total);
        // Cap an unbounded read of a very large file with no usable outline.
        let truncated = !has_range && total > SUMMARY_THRESHOLD && {
            end = end.min(SUMMARY_THRESHOLD);
            true
        };
        if start > end || start > total {
            return Ok(format!("(file has {total} lines; requested range is empty)"));
        }
        let width = end.to_string().len();
        let mut body: String = (start..=end)
            .map(|n| {
                format!(
                    "{:>width$}#{}| {}\n",
                    n,
                    edit::line_hash(lines[n - 1]),
                    lines[n - 1],
                    width = width
                )
            })
            .collect();
        if truncated {
            body.push_str(&format!(
                "… ({} more lines; pass start_line/end_line to read further)\n",
                total - end
            ));
        }
        Ok(body)
    }
}

// ---- write_file -----------------------------------------------------------

pub struct WriteFile;
impl Tool for WriteFile {
    fn name(&self) -> &'static str {
        "write_file"
    }
    fn description(&self) -> &'static str {
        "Create a new file or completely overwrite an existing one. For modifying part \
         of an existing file, prefer edit_file."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative file path"},
                "content": {"type": "string", "description": "Full file contents to write"}
            },
            "required": ["path", "content"]
        })
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let path = arg_str(args, "path")?;
        let content = arg_str(args, "content")?;
        let full = ctx.resolve(&path)?;
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(&full, &content).with_context(|| format!("writing {}", full.display()))?;
        Ok(with_format(
            format!("wrote {} bytes to {}", content.len(), path),
            ctx,
            &path,
        ))
    }
}

// ---- list_files -----------------------------------------------------------

pub struct ListFiles;
impl Tool for ListFiles {
    fn name(&self) -> &'static str {
        "list_files"
    }
    fn description(&self) -> &'static str {
        "List the entries (files and directories) directly under a workspace path."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative directory (default '.')"}
            }
        })
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let full = ctx.resolve(path)?;
        let mut entries: Vec<String> = std::fs::read_dir(&full)
            .with_context(|| format!("listing {}", full.display()))?
            .filter_map(|e| e.ok())
            .map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                if e.path().is_dir() {
                    format!("{name}/")
                } else {
                    name
                }
            })
            .collect();
        entries.sort();
        if entries.is_empty() {
            Ok("(empty directory)".to_string())
        } else {
            Ok(entries.join("\n"))
        }
    }
}

// ---- search ---------------------------------------------------------------

pub struct SearchText;
impl Tool for SearchText {
    fn name(&self) -> &'static str {
        "search"
    }
    fn description(&self) -> &'static str {
        "Search file contents across the workspace for a pattern (uses ripgrep if \
         available, else grep). Returns matching lines with file:line prefixes."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Text or regex to search for"},
                "path": {"type": "string", "description": "Workspace-relative subdir to limit search (optional)"}
            },
            "required": ["pattern"]
        })
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let pattern = arg_str(args, "pattern")?;
        let sub = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let target = ctx.resolve(sub)?;

        let has_rg = Command::new("rg").arg("--version").output().is_ok();
        let output = if has_rg {
            Command::new("rg")
                .args(["--line-number", "--no-heading", "--color", "never", &pattern])
                .arg(&target)
                .current_dir(&ctx.root)
                .output()
        } else {
            Command::new("grep")
                .args(["-rnI", &pattern])
                .arg(&target)
                .current_dir(&ctx.root)
                .output()
        }
        .context("running search command")?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        if stdout.trim().is_empty() {
            return Ok("(no matches)".to_string());
        }
        // Make paths workspace-relative and cap the volume returned.
        let root_str = format!("{}/", ctx.root.display());
        let cleaned: String = stdout
            .lines()
            .take(200)
            .map(|l| l.replacen(&root_str, "", 1))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(cleaned)
    }
}

// ---- edit_file ------------------------------------------------------------

pub struct EditFile;
impl Tool for EditFile {
    fn name(&self) -> &'static str {
        "edit_file"
    }
    fn description(&self) -> &'static str {
        "FALLBACK edit tool — prefer `edit` with anchors. Edit a file by replacing an \
         exact block of text. 'search' must match the current file content exactly and \
         uniquely — include enough surrounding lines to be unambiguous. 'replace' is the \
         new text for that block."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative file path"},
                "search": {"type": "string", "description": "Exact existing text to find (unique in the file)"},
                "replace": {"type": "string", "description": "Replacement text"}
            },
            "required": ["path", "search", "replace"]
        })
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let path = arg_str(args, "path")?;
        let search = arg_str(args, "search")?;
        let replace = arg_str(args, "replace")?;
        let full = ctx.resolve(&path)?;
        let before = std::fs::read_to_string(&full)
            .with_context(|| format!("reading {}", full.display()))?;
        let after = edit::apply(&before, &search, &replace)?;
        syntax_guard(&path, &before, &after)?;
        std::fs::write(&full, &after).with_context(|| format!("writing {}", full.display()))?;
        Ok(with_format(edit::brief_diff(&before, &after, Path::new(&path)), ctx, &path))
    }
}

// ---- repo_map -------------------------------------------------------------

/// Structural overview of the workspace via tree-sitter — files and their
/// top-level definitions. Lets the agent orient before reading whole files.
pub struct RepoMap;
impl Tool for RepoMap {
    fn name(&self) -> &'static str {
        "repo_map"
    }
    fn description(&self) -> &'static str {
        "Show a structural map of the workspace (or a subdirectory): each source \
         file with its top-level definitions (functions, structs, enums, traits, …) \
         and line numbers. Use this to orient in an unfamiliar codebase before \
         reading files. (Indexes Rust, Python, and TypeScript/JS.)"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative subdirectory to map (default '.')"}
            }
        })
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let sub = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let target = ctx.resolve(sub)?;
        let map = repomap::build_map(&ctx.root, &target);
        if map.is_empty() {
            return Ok("(no indexable source files found)".to_string());
        }
        let mut out = String::new();
        let mut lines = 0usize;
        const MAX_LINES: usize = 400;
        'outer: for (file, syms) in &map {
            out.push_str(file);
            out.push('\n');
            lines += 1;
            for s in syms {
                out.push_str(&format!("  {} {} (L{})\n", s.kind, s.name, s.line));
                lines += 1;
                if lines >= MAX_LINES {
                    out.push_str("… (map truncated; pass a narrower path)\n");
                    break 'outer;
                }
            }
        }
        Ok(out)
    }
}

// ---- edit (hashline / anchored) -------------------------------------------

/// The preferred edit tool. The model references `LINE#HASH` anchors emitted by
/// read_file rather than reproducing text; stale anchors are rejected before any
/// write, so edits can't silently corrupt the file. See edit::apply_anchored.
pub struct EditAnchored;
impl Tool for EditAnchored {
    fn name(&self) -> &'static str {
        "edit"
    }
    fn description(&self) -> &'static str {
        "PREFERRED edit tool. Replace a range of lines identified by anchors from \
         read_file output (each read line is prefixed `LINE#HASH| `). Set start_anchor \
         (and optionally end_anchor for a multi-line range) to the anchors you want to \
         replace; set replace to the new text for that range. `replace` substitutes \
         WHOLE lines, so it must contain the complete replacement line(s) INCLUDING \
         their leading indentation (omit any trailing newline; an empty string deletes \
         the range). Copy anchors exactly as shown — do not retype existing code. If an \
         anchor is reported stale, the file changed since you read it: re-read and retry \
         with fresh anchors."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative file path"},
                "start_anchor": {"type": "string", "description": "Anchor of the first line to replace, e.g. '12#3a9f' (copy from read_file output)"},
                "end_anchor": {"type": "string", "description": "Anchor of the last line to replace, inclusive (optional; defaults to start_anchor for a single line)"},
                "replace": {"type": "string", "description": "Complete replacement line(s) for the range, INCLUDING leading indentation (it replaces whole lines); omit a trailing newline. Empty string deletes the range."}
            },
            "required": ["path", "start_anchor", "replace"]
        })
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let path = arg_str(args, "path")?;
        let start_s = arg_str(args, "start_anchor")?;
        let replace = args.get("replace").and_then(Value::as_str).unwrap_or("");
        let full = ctx.resolve(&path)?;
        let before = std::fs::read_to_string(&full)
            .with_context(|| format!("reading {}", full.display()))?;
        let start = edit::parse_anchor(&start_s)?;
        let end = match args.get("end_anchor").and_then(Value::as_str) {
            Some(e) if !e.trim().is_empty() => edit::parse_anchor(e)?,
            _ => start.clone(),
        };
        let after = edit::apply_anchored(&before, &start, &end, replace)?;
        syntax_guard(&path, &before, &after)?;
        std::fs::write(&full, &after).with_context(|| format!("writing {}", full.display()))?;
        Ok(with_format(edit::brief_diff(&before, &after, Path::new(&path)), ctx, &path))
    }
}

// ---- run_command ----------------------------------------------------------

/// Runs a shell command from the workspace root. This is the verify loop's
/// engine — the agent edits, then runs the build/tests and reads the result.
///
/// NOTE: this executes arbitrary shell as the current user; the workspace root
/// only scopes the working directory, not what a command can touch. Sandboxing
/// / an approval gate is a deliberate later-slice hardening item.
/// Executes a shell command from the workspace root. Authorization (the safety
/// policy / LLM judge / approval prompt) happens upstream in the agent, which has
/// the model client and task context; by the time a call reaches here it is
/// already cleared to run.
pub struct RunCommand {
    timeout_secs: u64,
}

impl Tool for RunCommand {
    fn name(&self) -> &'static str {
        "run_command"
    }
    fn description(&self) -> &'static str {
        "Run a shell command from the workspace root and capture its exit code, \
         stdout, and stderr. Use this to verify your work — e.g. 'cargo build', \
         'cargo test', 'cargo clippy'. A non-zero exit code means failure: read \
         the output, fix the cause, and run it again."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Shell command to run, e.g. 'cargo test'"}
            },
            "required": ["command"]
        })
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let command = arg_str(args, "command")?;
        let mut cmd = Command::new("timeout");
        cmd.arg(self.timeout_secs.to_string())
            .arg("sh")
            .arg("-c")
            .arg(&command)
            .current_dir(&ctx.root)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Put each command in its own process group so anything it backgrounds can
        // be killed as a unit on exit without touching Huginn itself.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let child = cmd
            .spawn()
            .context("spawning command (is the `timeout` utility available?)")?;
        // A backgrounded process (a dev server, …) outlives this call; record its
        // group (== the leader pid) so the TUI reaps it on exit. Foreground commands
        // finish below and need no tracking.
        if looks_backgrounded(&command) {
            if let Ok(mut g) = ctx.spawned.lock() {
                g.push(child.id());
            }
        }
        let output = child
            .wait_with_output()
            .context("waiting for command to finish")?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut report = match output.status.code() {
            Some(124) => format!("exit: TIMED OUT after {}s\n", self.timeout_secs),
            Some(c) => format!("exit code: {c}\n"),
            None => "exit: terminated by signal\n".to_string(),
        };
        if !stdout.trim().is_empty() {
            report.push_str(&format!("\n--- stdout ---\n{}\n", clip_or_spill(&stdout, "stdout")));
        }
        if !stderr.trim().is_empty() {
            report.push_str(&format!("\n--- stderr ---\n{}\n", clip_or_spill(&stderr, "stderr")));
        }
        if stdout.trim().is_empty() && stderr.trim().is_empty() {
            report.push_str("(no output)\n");
        }
        Ok(report)
    }
}

/// Output small enough for context goes through verbatim; anything bigger is
/// spilled IN FULL to a file and represented as head + tail + the path — so the
/// model loses nothing (it greps the spill file for the middle) and a long
/// autonomous session doesn't bloat its context to death on one chatty command.
fn clip_or_spill(s: &str, stream: &str) -> String {
    const INLINE_MAX: usize = 8000;
    const HEAD: usize = 1200;
    const TAIL: usize = 4800;
    if s.len() <= INLINE_MAX {
        return s.to_string();
    }
    match spill(s, stream) {
        Some(path) => format!(
            "{}\n… [{} bytes omitted — FULL {stream} saved to {} ; grep/tail that file \
             with run_command to see the rest] …\n{}",
            head(s, HEAD),
            s.len() - HEAD - TAIL,
            path.display(),
            tail(s, TAIL)
        ),
        // Spill failed (disk?) — degrade to the old tail-only behavior.
        None => tail(s, INLINE_MAX),
    }
}

/// Write the full stream to a timestamped file under the huginn state dir
/// (outside the workspace, so it never shows up as untracked repo noise),
/// opportunistically pruning spills older than ~7 days.
fn spill(s: &str, stream: &str) -> Option<std::path::PathBuf> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let dir = crate::journal::state_dir().join("cmd-output");
    std::fs::create_dir_all(&dir).ok()?;
    // Prune old spills (best-effort).
    if let Ok(rd) = std::fs::read_dir(&dir) {
        let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(7 * 24 * 3600);
        for e in rd.flatten() {
            if e.metadata().and_then(|m| m.modified()).map(|t| t < cutoff).unwrap_or(false) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("{ts}-{}-{stream}.log", SEQ.fetch_add(1, Ordering::Relaxed)));
    std::fs::write(&path, s).ok()?;
    Some(path)
}

/// First `max` bytes of `s`, snapped to a char boundary.
fn head(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut idx = max;
    while !s.is_char_boundary(idx) {
        idx -= 1;
    }
    &s[..idx]
}

/// Does this command leave a long-lived process running after it returns? A
/// trailing `&` (but not `&&`), an interior `… & …`, or an explicit detach
/// (`nohup`/`setsid`/`disown`) all background work whose process we should reap
/// when Huginn exits. Conservative — a false positive only means a redundant kill
/// of an already-dead group (a harmless no-op).
fn looks_backgrounded(command: &str) -> bool {
    let t = command.trim_end();
    (t.ends_with('&') && !t.ends_with("&&"))
        || command.contains("& ")
        || command.contains("nohup ")
        || command.contains("setsid ")
        || command.contains("disown")
}

/// Keep the last `max` bytes of `s` (compiler errors cluster at the end),
/// snapped to a char boundary, with a truncation notice.
fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut idx = s.len() - max;
    while !s.is_char_boundary(idx) {
        idx += 1;
    }
    format!("…(truncated {} earlier bytes)…\n{}", idx, &s[idx..])
}

// ---- LSP code intelligence ------------------------------------------------

/// Resolve a model-friendly location into a 0-based LSP (line, character).
/// The model passes a 1-based `line` plus either the `symbol` text on that line
/// (we locate its column — far more reliable for a small model than counting
/// columns) or an explicit 1-based `column`.
fn lsp_position(ctx: &ToolContext, rel: &str, args: &Value) -> Result<(u32, u32)> {
    let line = arg_usize(args, "line").context("missing required integer argument 'line' (1-based)")?;
    if line == 0 {
        bail!("'line' is 1-based; the first line is 1");
    }
    let line0 = (line - 1) as u32;

    if let Some(col) = arg_usize(args, "column") {
        let col0 = col.saturating_sub(1) as u32;
        return Ok((line0, col0));
    }

    let symbol = arg_str(args, "symbol").context(
        "provide 'symbol' (the identifier on that line) or an explicit 1-based 'column'",
    )?;
    let full = ctx.resolve(rel)?;
    let content =
        std::fs::read_to_string(&full).with_context(|| format!("reading {}", full.display()))?;
    let target = content.lines().nth(line - 1).with_context(|| {
        format!("line {line} is past the end of {rel} ({} lines)", content.lines().count())
    })?;
    let byte_col = target.find(&symbol).with_context(|| {
        format!("symbol '{symbol}' not found on line {line} of {rel}; pass the exact identifier as it appears, or use 'column'")
    })?;
    // Char offset (UTF-16 for ASCII identifiers; non-BMP names are a known edge).
    let char0 = target[..byte_col].chars().count() as u32;
    Ok((line0, char0))
}

/// Common params for position-based LSP tools.
fn position_params() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {"type": "string", "description": "Workspace-relative file path"},
            "line": {"type": "integer", "description": "1-based line number (as shown by read_file)"},
            "symbol": {"type": "string", "description": "The identifier on that line to target (preferred — its column is found for you)"},
            "column": {"type": "integer", "description": "1-based column, as an alternative to 'symbol'"}
        },
        "required": ["path", "line"]
    })
}

/// Format an LSP Position {line,character} (0-based) as 1-based `L:C`.
fn fmt_pos(pos: &Value) -> String {
    let line = pos.get("line").and_then(Value::as_u64).unwrap_or(0) + 1;
    let col = pos.get("character").and_then(Value::as_u64).unwrap_or(0) + 1;
    format!("{line}:{col}")
}

/// Render a `Location` / `LocationLink` as `path:line:col`, made workspace-relative.
fn fmt_location(loc: &Value, root: &Path) -> Option<String> {
    // LocationLink uses targetUri/targetRange; Location uses uri/range.
    let uri = loc
        .get("uri")
        .or_else(|| loc.get("targetUri"))
        .and_then(Value::as_str)?;
    let range = loc.get("range").or_else(|| loc.get("targetSelectionRange")).or_else(|| loc.get("targetRange"))?;
    let start = range.get("start")?;
    let path = lsp::uri_to_path(uri);
    let rel = Path::new(&path)
        .strip_prefix(root)
        .map(|p| p.display().to_string())
        .unwrap_or(path);
    Some(format!("{rel}:{}", fmt_pos(start)))
}

/// Collect a definition/reference result (Location | Location[] | LocationLink[])
/// into workspace-relative `path:line:col` strings.
fn collect_locations(result: &Value, root: &Path) -> Vec<String> {
    match result {
        Value::Array(items) => items.iter().filter_map(|l| fmt_location(l, root)).collect(),
        Value::Object(_) => fmt_location(result, root).into_iter().collect(),
        _ => Vec::new(),
    }
}

const SEVERITY: [&str; 5] = ["", "error", "warning", "info", "hint"];

pub struct LspDiagnostics;
impl Tool for LspDiagnostics {
    fn name(&self) -> &'static str {
        "lsp_diagnostics"
    }
    fn description(&self) -> &'static str {
        "Get compiler/linter diagnostics for a file from its language server \
         (errors, warnings, type problems) — richer and faster than a full build, \
         and reflects your latest edits. Use after editing to check a file is sound. \
         (Rust uses rust-analyzer; other languages require their server installed.)"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative file path"}
            },
            "required": ["path"]
        })
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let path = arg_str(args, "path")?;
        let (client, uri) = ctx.lsp.open(&path)?;
        let diags = client.wait_for_diagnostics(&uri, ctx.lsp.diag_timeout());
        if diags.is_empty() {
            return Ok(format!("{path}: no diagnostics (clean)"));
        }
        let mut out = String::new();
        for d in &diags {
            let sev = d
                .get("severity")
                .and_then(Value::as_u64)
                .and_then(|s| SEVERITY.get(s as usize).copied())
                .unwrap_or("note");
            let pos = d
                .get("range")
                .and_then(|r| r.get("start"))
                .map(fmt_pos)
                .unwrap_or_default();
            let msg = d.get("message").and_then(Value::as_str).unwrap_or("");
            let src = d.get("source").and_then(Value::as_str).unwrap_or("");
            let tag = if src.is_empty() { String::new() } else { format!(" ({src})") };
            out.push_str(&format!("{path}:{pos} [{sev}]{tag} {}\n", msg.replace('\n', " ")));
        }
        Ok(out)
    }
}

pub struct LspHover;
impl Tool for LspHover {
    fn name(&self) -> &'static str {
        "lsp_hover"
    }
    fn description(&self) -> &'static str {
        "Show the type signature and doc for the symbol at a location, as the \
         language server sees it — the ground truth a text read can't give you."
    }
    fn parameters(&self) -> Value {
        position_params()
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let path = arg_str(args, "path")?;
        let (line, character) = lsp_position(ctx, &path, args)?;
        let (client, uri) = ctx.lsp.open(&path)?;
        let result = client.request(
            "textDocument/hover",
            json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": character}}),
        )?;
        let contents = result.get("contents");
        let text = match contents {
            // MarkupContent {kind, value}
            Some(Value::Object(o)) => o.get("value").and_then(Value::as_str).map(str::to_string),
            // Plain string, or MarkedString[]
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Array(a)) => Some(
                a.iter()
                    .filter_map(|v| match v {
                        Value::String(s) => Some(s.clone()),
                        Value::Object(o) => o.get("value").and_then(Value::as_str).map(str::to_string),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        };
        match text.filter(|t| !t.trim().is_empty()) {
            Some(t) => Ok(t),
            None => Ok("(no hover information at that position)".to_string()),
        }
    }
}

pub struct LspGotoDefinition;
impl Tool for LspGotoDefinition {
    fn name(&self) -> &'static str {
        "lsp_goto_definition"
    }
    fn description(&self) -> &'static str {
        "Find where the symbol at a location is defined. Returns file:line:col \
         site(s), resolved across the whole workspace by the language server."
    }
    fn parameters(&self) -> Value {
        position_params()
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let path = arg_str(args, "path")?;
        let (line, character) = lsp_position(ctx, &path, args)?;
        let (client, uri) = ctx.lsp.open(&path)?;
        let result = client.request(
            "textDocument/definition",
            json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": character}}),
        )?;
        let locs = collect_locations(&result, ctx.lsp.root());
        if locs.is_empty() {
            Ok("(no definition found at that position)".to_string())
        } else {
            Ok(locs.join("\n"))
        }
    }
}

pub struct LspFindReferences;
impl Tool for LspFindReferences {
    fn name(&self) -> &'static str {
        "lsp_find_references"
    }
    fn description(&self) -> &'static str {
        "Find all references to the symbol at a location across the workspace \
         (the declaration included). Returns file:line:col sites. Use this before \
         renaming or changing a signature to see everything affected."
    }
    fn parameters(&self) -> Value {
        position_params()
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let path = arg_str(args, "path")?;
        let (line, character) = lsp_position(ctx, &path, args)?;
        let (client, uri) = ctx.lsp.open(&path)?;
        let result = client.request(
            "textDocument/references",
            json!({
                "textDocument": {"uri": uri},
                "position": {"line": line, "character": character},
                "context": {"includeDeclaration": true}
            }),
        )?;
        let mut locs = collect_locations(&result, ctx.lsp.root());
        if locs.is_empty() {
            return Ok("(no references found at that position)".to_string());
        }
        let total = locs.len();
        locs.truncate(200);
        let mut out = locs.join("\n");
        if total > 200 {
            out.push_str(&format!("\n… ({} more)", total - 200));
        }
        Ok(out)
    }
}

/// Parse a list of LSP `TextEdit`s (JSON array) into our edit primitive.
fn parse_text_edits(arr: &Value) -> Vec<edit::LspEdit> {
    let pt = |p: &Value| -> Option<(usize, usize)> {
        Some((
            p.get("line")?.as_u64()? as usize,
            p.get("character")?.as_u64()? as usize,
        ))
    };
    arr.as_array()
        .into_iter()
        .flatten()
        .filter_map(|te| {
            let range = te.get("range")?;
            Some(edit::LspEdit {
                start: pt(range.get("start")?)?,
                end: pt(range.get("end")?)?,
                new_text: te.get("newText").and_then(Value::as_str).unwrap_or("").to_string(),
            })
        })
        .collect()
}

/// Extract per-document edits from a `WorkspaceEdit`, preferring `documentChanges`
/// (ordered, versioned) over the legacy `changes` map. Returns (uri, edits) pairs.
/// File create/rename/delete resource operations are ignored (no symbol rename
/// produces them); a count of any skipped ops is returned for honest reporting.
fn parse_workspace_edit(we: &Value) -> (Vec<(String, Vec<edit::LspEdit>)>, usize) {
    let mut out = Vec::new();
    let mut skipped = 0usize;
    if let Some(changes) = we.get("documentChanges").and_then(Value::as_array) {
        for dc in changes {
            match dc.get("edits") {
                // TextDocumentEdit { textDocument: { uri }, edits: [...] }
                Some(edits) => {
                    if let Some(uri) = dc.pointer("/textDocument/uri").and_then(Value::as_str) {
                        out.push((uri.to_string(), parse_text_edits(edits)));
                    }
                }
                // CreateFile / RenameFile / DeleteFile resource operation.
                None => skipped += 1,
            }
        }
    } else if let Some(map) = we.get("changes").and_then(Value::as_object) {
        for (uri, edits) in map {
            out.push((uri.clone(), parse_text_edits(edits)));
        }
    }
    (out, skipped)
}

pub struct LspRename;
impl Tool for LspRename {
    fn name(&self) -> &'static str {
        "lsp_rename"
    }
    fn description(&self) -> &'static str {
        "Rename a symbol everywhere it is used in the workspace via the language \
         server — the declaration and every reference, across files, updated \
         consistently. Safer and more complete than search-and-replace. Give the \
         symbol's location and the new_name."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative file path"},
                "line": {"type": "integer", "description": "1-based line number (as shown by read_file)"},
                "symbol": {"type": "string", "description": "The identifier on that line to rename (its column is found for you)"},
                "column": {"type": "integer", "description": "1-based column, as an alternative to 'symbol'"},
                "new_name": {"type": "string", "description": "The new identifier"}
            },
            "required": ["path", "line", "new_name"]
        })
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let path = arg_str(args, "path")?;
        let new_name = arg_str(args, "new_name")?;
        let (line, character) = lsp_position(ctx, &path, args)?;
        let (client, uri) = ctx.lsp.open(&path)?;
        let result = client.request(
            "textDocument/rename",
            json!({
                "textDocument": {"uri": uri},
                "position": {"line": line, "character": character},
                "newName": new_name
            }),
        )?;
        if result.is_null() {
            bail!("the language server returned no rename at that position (is it a renameable symbol?)");
        }
        let (per_file, skipped) = parse_workspace_edit(&result);
        if per_file.is_empty() {
            return Ok("(rename produced no edits)".to_string());
        }

        let root = ctx.lsp.root();
        let mut changed: Vec<(String, usize)> = Vec::new();
        for (file_uri, edits) in &per_file {
            if edits.is_empty() {
                continue;
            }
            let abs = PathBuf::from(lsp::uri_to_path(file_uri));
            // Sandbox: every edited file must live under the workspace root.
            if !abs.starts_with(root) {
                bail!("rename would edit '{}' outside the workspace — aborted", abs.display());
            }
            let before = std::fs::read_to_string(&abs)
                .with_context(|| format!("reading {} for rename", abs.display()))?;
            let after = edit::apply_lsp_edits(&before, edits)?;
            std::fs::write(&abs, &after)
                .with_context(|| format!("writing {} for rename", abs.display()))?;
            let rel = abs.strip_prefix(root).unwrap_or(&abs).display().to_string();
            ctx.format_file(&rel);
            changed.push((rel, edits.len()));
        }

        let total: usize = changed.iter().map(|(_, n)| n).sum();
        let mut report = format!(
            "renamed to '{new_name}': {total} edit(s) across {} file(s)\n",
            changed.len()
        );
        for (rel, n) in &changed {
            report.push_str(&format!("  {rel} ({n})\n"));
        }
        if skipped > 0 {
            report.push_str(&format!("(note: {skipped} file-resource operation(s) were not applied)\n"));
        }
        Ok(report)
    }
}

// ---- planning (CP5) -------------------------------------------------------

/// Write the plan's markdown to `PLAN.md` at the workspace root (best-effort).
fn write_plan_md(ctx: &ToolContext, plan: &Plan) {
    if let Ok(path) = ctx.resolve("PLAN.md") {
        let _ = std::fs::write(path, plan.render_markdown());
    }
}

pub struct PlanCreate;
impl Tool for PlanCreate {
    fn name(&self) -> &'static str {
        "plan_create"
    }
    fn description(&self) -> &'static str {
        "Lay out an ordered plan of phases for a substantial or multi-step task, \
         BEFORE editing. Write it to PLAN.md and begin phase 1. Each phase is a \
         short title plus a one-line detail of what it accomplishes. Then work the \
         phases one at a time, calling plan_advance at each boundary."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "goal": {"type": "string", "description": "One-line statement of the overall task"},
                "phases": {
                    "type": "array",
                    "description": "Ordered phases, each a self-contained step",
                    "items": {
                        "type": "object",
                        "properties": {
                            "title": {"type": "string", "description": "Short phase name"},
                            "detail": {"type": "string", "description": "One line: what this phase does / done-when"}
                        },
                        "required": ["title"]
                    }
                }
            },
            "required": ["goal", "phases"]
        })
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let goal = arg_str(args, "goal")?;
        let phases_val = args
            .get("phases")
            .and_then(Value::as_array)
            .context("'phases' must be an array of {title, detail}")?;
        let phases: Vec<(String, String)> = phases_val
            .iter()
            .filter_map(|p| {
                let title = p.get("title").and_then(Value::as_str)?.trim().to_string();
                if title.is_empty() {
                    return None;
                }
                let detail = p
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                Some((title, detail))
            })
            .collect();
        if phases.is_empty() {
            bail!("provide at least one phase with a non-empty title");
        }

        let plan = Plan::new(goal, phases);
        write_plan_md(ctx, &plan);
        let md = plan.render_markdown();
        let status = plan.status_line();
        *ctx.plan.lock().unwrap() = Some(plan);
        Ok(format!(
            "Plan written to PLAN.md ({status}). Work the active phase now; call \
             plan_advance when it is complete.\n\n{md}"
        ))
    }
}

pub struct PlanAdvance;
impl Tool for PlanAdvance {
    fn name(&self) -> &'static str {
        "plan_advance"
    }
    fn description(&self) -> &'static str {
        "Mark the current plan phase complete and move to the next. Pass a one-line \
         summary of what you actually did. The completed phase is checkpointed to \
         git. Call this only once the active phase genuinely works (built/tested)."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "summary": {"type": "string", "description": "One line: what was done in this phase"}
            },
            "required": ["summary"]
        })
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let summary = arg_str(args, "summary")?;
        // Mutate the plan under lock, then release before any git work.
        let (completed, next, status, all_done) = {
            let mut guard = ctx.plan.lock().unwrap();
            let plan = guard
                .as_mut()
                .context("no plan exists — call plan_create first")?;
            let completed = match plan.active_index() {
                Some(i) => plan.phases[i].title.clone(),
                None => bail!("the plan has no active phase (it may already be complete)"),
            };
            let next = plan.advance(summary.as_str()).map_err(|e| anyhow::anyhow!(e))?;
            write_plan_md(ctx, plan);
            (completed, next, plan.status_line(), plan.all_done())
        };

        let mut report = String::new();
        if ctx.commit_per_phase {
            let message = format!("huginn: {completed}\n\n{summary}");
            match crate::git::commit_all(&ctx.root, &message) {
                Ok(Some(sha)) => report.push_str(&format!("✓ phase \"{completed}\" — committed {sha}\n")),
                Ok(None) => report.push_str(&format!("✓ phase \"{completed}\" (no file changes to commit)\n")),
                Err(e) => report.push_str(&format!("✓ phase \"{completed}\" (commit failed: {e:#})\n")),
            }
        } else {
            report.push_str(&format!("✓ phase \"{completed}\" complete\n"));
        }
        match next {
            Some(t) => report.push_str(&format!("→ next phase: {t} ({status})")),
            None => {
                let _ = all_done;
                report.push_str("All phases complete. Do a final verification (build/tests) and summarize the whole task.");
            }
        }
        Ok(report)
    }
}

// ---- memory (CP8) ---------------------------------------------------------

pub struct Remember;
impl Tool for Remember {
    fn name(&self) -> &'static str {
        "remember"
    }
    fn description(&self) -> &'static str {
        "Save a durable fact about THIS project to cross-session memory (persisted \
         in .huginn/memory.md and loaded automatically at the start of future \
         sessions). Use for things worth keeping: architecture, conventions, where \
         key things live, build/test commands, gotchas. Not for transient task \
         state. Keep each fact one concise, self-contained sentence."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "fact": {"type": "string", "description": "One concise, self-contained fact about this codebase"}
            },
            "required": ["fact"]
        })
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let fact = arg_str(args, "fact")?;
        if memory::remember(&ctx.root, &fact)? {
            Ok("remembered".to_string())
        } else {
            Ok("already remembered (no change)".to_string())
        }
    }
}

pub struct Recall;
impl Tool for Recall {
    fn name(&self) -> &'static str {
        "recall"
    }
    fn description(&self) -> &'static str {
        "Look up durable facts saved about this project in earlier sessions. \
         Optionally filter by keywords (returns facts containing all terms). \
         Remembered facts are also loaded into your context at startup, so use \
         this mainly to search a larger store or re-check a specific detail."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Optional keywords to filter facts (omit for all)"}
            }
        })
    }
    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let query = args.get("query").and_then(Value::as_str);
        let facts = memory::recall(&ctx.root, query);
        if facts.is_empty() {
            Ok("(no matching facts in project memory)".to_string())
        } else {
            Ok(facts.iter().map(|f| format!("- {f}")).collect::<Vec<_>>().join("\n"))
        }
    }
}

// ---- registry -------------------------------------------------------------

pub struct Registry {
    tools: Vec<Box<dyn Tool>>,
}

impl Registry {
    pub fn default_set(command_timeout_secs: u64) -> Self {
        Self {
            tools: vec![
                Box::new(ReadFile),
                Box::new(ListFiles),
                Box::new(SearchText),
                Box::new(RepoMap),
                Box::new(EditAnchored),
                Box::new(EditFile),
                Box::new(WriteFile),
                Box::new(RunCommand {
                    timeout_secs: command_timeout_secs,
                }),
                Box::new(LspDiagnostics),
                Box::new(LspHover),
                Box::new(LspGotoDefinition),
                Box::new(LspFindReferences),
                Box::new(LspRename),
                Box::new(PlanCreate),
                Box::new(PlanAdvance),
                Box::new(Remember),
                Box::new(Recall),
            ],
        }
    }

    /// Keep only the tools `keep` admits — how a subagent kind narrows its tool
    /// surface (read-only for `explore`; no plan/memory/delegation for `worker`).
    pub fn retain(mut self, keep: impl Fn(&str) -> bool) -> Self {
        self.tools.retain(|t| keep(t.name()));
        self
    }

    pub fn defs(&self) -> Vec<ToolDef> {
        self.tools
            .iter()
            .map(|t| ToolDef {
                kind: "function".to_string(),
                function: FunctionDef {
                    name: t.name().to_string(),
                    description: t.description().to_string(),
                    parameters: t.parameters(),
                },
            })
            .collect()
    }

    /// Whether a native tool with this name exists (native takes precedence over
    /// an MCP tool of the same name).
    pub fn has(&self, name: &str) -> bool {
        self.tools.iter().any(|t| t.name() == name)
    }

    pub fn dispatch(&self, name: &str, args: &Value, ctx: &ToolContext) -> Result<String> {
        let tool = self
            .tools
            .iter()
            .find(|t| t.name() == name)
            .with_context(|| format!("unknown tool '{name}'"))?;
        tool.execute(args, ctx)
    }
}
