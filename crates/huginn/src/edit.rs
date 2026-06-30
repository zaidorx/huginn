//! The edit core — the single most reliability-critical piece of a coding agent.
//!
//! Strategy (borrowed in spirit from aider's search/replace blocks):
//!   1. Exact match — the search text must appear exactly once.
//!   2. If it appears more than once, refuse (ambiguous; needs more context).
//!   3. If it appears zero times, fall back to a whitespace-flexible line match
//!      (handles indentation / trailing-whitespace drift between what the model
//!      "remembers" and what's on disk).
//!   4. Otherwise refuse with an actionable message.

use anyhow::{bail, Context, Result};
use std::path::Path;

/// Apply a search/replace edit to `content`, returning the new content.
pub fn apply(content: &str, search: &str, replace: &str) -> Result<String> {
    if search.is_empty() {
        bail!("the search block is empty");
    }

    // 1 & 2: exact matching.
    let exact = find_all(content, search);
    match exact.len() {
        1 => return Ok(splice(content, exact[0], exact[0] + search.len(), replace)),
        n if n > 1 => bail!(
            "the search block matched {n} times — include more surrounding context so it is unique"
        ),
        _ => {}
    }

    // 3: whitespace-flexible line match.
    if let Some((start, end)) = fuzzy_find(content, search) {
        return Ok(splice(content, start, end, replace));
    }

    bail!("the search block was not found — re-read the file and copy the exact text to replace")
}

fn find_all(haystack: &str, needle: &str) -> Vec<usize> {
    let mut idxs = Vec::new();
    let mut from = 0;
    while let Some(pos) = haystack[from..].find(needle) {
        let abs = from + pos;
        idxs.push(abs);
        from = abs + needle.len();
    }
    idxs
}

fn splice(content: &str, start: usize, end: usize, replace: &str) -> String {
    let mut out = String::with_capacity(content.len() - (end - start) + replace.len());
    out.push_str(&content[..start]);
    out.push_str(replace);
    out.push_str(&content[end..]);
    out
}

/// Byte spans of each line in `content`, excluding the trailing newline.
fn line_spans(content: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let bytes = content.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            spans.push((start, i));
            start = i + 1;
        }
    }
    spans.push((start, content.len()));
    spans
}

/// Find a contiguous run of lines whose trimmed text equals the trimmed search
/// lines, in order. Returns the byte range covering those content lines.
fn fuzzy_find(content: &str, search: &str) -> Option<(usize, usize)> {
    let needle: Vec<&str> = search.lines().collect();
    if needle.is_empty() {
        return None;
    }
    let spans = line_spans(content);
    if spans.len() < needle.len() {
        return None;
    }
    let line = |i: usize| -> &str { &content[spans[i].0..spans[i].1] };

    for i in 0..=(spans.len() - needle.len()) {
        let matched = (0..needle.len()).all(|j| line(i + j).trim() == needle[j].trim());
        if matched {
            let start = spans[i].0;
            let end = spans[i + needle.len() - 1].1;
            return Some((start, end));
        }
    }
    None
}

/// A tiny unified-diff-ish summary for display after an edit.
pub fn brief_diff(before: &str, after: &str, path: &Path) -> String {
    format!(
        "edited {} ({} → {} bytes)",
        path.display(),
        before.len(),
        after.len()
    )
}

// ---- anchored (hashline) edits --------------------------------------------
//
// The reliability win (borrowed from oh-my-pi's Hashline): the model edits by
// referencing `LINE#HASH` anchors it saw in read_file output, instead of
// reproducing the text it wants to change. Weak/local models are bad at exact
// reproduction; pointing at an anchor sidesteps that entirely. A hash mismatch
// means the file changed since the read, so we reject before corrupting anything.

/// A line anchor as emitted by read_file: 1-based line number + content hash,
/// rendered `LINE#HASH` (e.g. `12#3a9f`).
#[derive(Debug, Clone)]
pub struct Anchor {
    pub line: usize,
    pub hash: String,
}

/// Short, stable content fingerprint for one line (FNV-1a, folded to 4 hex).
/// Deterministic, so a read-time anchor re-verifies at edit time. Collisions are
/// harmless: the line number pins the location; the hash only needs to detect
/// that *that* line's content changed since it was read.
pub fn line_hash(content: &str) -> String {
    let mut h: u32 = 0x811c_9dc5;
    for &b in content.as_bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    let folded = ((h >> 16) ^ (h & 0xffff)) as u16;
    format!("{folded:04x}")
}

/// Parse an anchor string. Accepts both the bare `LINE#HASH` form and the full
/// `LINE#HASH| content` form that read_file renders (and the system prompt tells
/// the model to copy verbatim) — only the hash token is kept, so the trailing
/// `| content` no longer leaks into the hash and falsely fails verification.
pub fn parse_anchor(s: &str) -> Result<Anchor> {
    let (line, rest) = s
        .trim()
        .split_once('#')
        .with_context(|| format!("anchor '{s}' must look like '12#3a9f'"))?;
    let line: usize = line
        .trim()
        .parse()
        .with_context(|| format!("anchor '{s}' has an invalid line number"))?;
    // The hash is the first token after `#`; stop at the `| content` suffix or any
    // whitespace so `18#78e8| #include <cmath>` yields just `78e8`.
    let hash = rest
        .trim()
        .split(|c: char| c == '|' || c.is_whitespace())
        .next()
        .unwrap_or("")
        .to_string();
    if hash.is_empty() {
        bail!("anchor '{s}' is missing its hash (expected like '12#3a9f')");
    }
    Ok(Anchor { line, hash })
}

/// Replace the inclusive line range [start..end] (identified by anchors) with
/// `replace`. Rejects stale or out-of-range anchors before producing output.
pub fn apply_anchored(
    content: &str,
    start: &Anchor,
    end: &Anchor,
    replace: &str,
) -> Result<String> {
    let orig: Vec<&str> = content.lines().collect();
    let n = orig.len();
    if start.line < 1 || start.line > n {
        bail!("start anchor line {} is out of range (file has {n} lines) — re-read the file", start.line);
    }
    if end.line < start.line || end.line > n {
        bail!("end anchor line {} is invalid (start is {}, file has {n} lines) — re-read the file", end.line, start.line);
    }
    verify_anchor(&orig, start)?;
    verify_anchor(&orig, end)?;

    let mut out: Vec<&str> = Vec::with_capacity(n);
    out.extend_from_slice(&orig[..start.line - 1]);
    if !replace.is_empty() {
        out.extend(replace.split('\n'));
    }
    out.extend_from_slice(&orig[end.line..]);

    let mut result = out.join("\n");
    if content.ends_with('\n') && !result.ends_with('\n') {
        result.push('\n');
    }
    Ok(result)
}

fn verify_anchor(lines: &[&str], a: &Anchor) -> Result<()> {
    let actual = line_hash(lines[a.line - 1]);
    if actual != a.hash {
        bail!(
            "stale anchor at line {}: read as #{} but the file now has #{} — re-read the file and use fresh anchors",
            a.line, a.hash, actual
        );
    }
    Ok(())
}

// ---- LSP range edits ------------------------------------------------------
//
// Applying a server-produced WorkspaceEdit (e.g. from textDocument/rename): each
// TextEdit replaces a half-open range given as 0-based (line, UTF-16 character)
// positions, per the LSP spec. Edits within one file are non-overlapping; we
// resolve them to byte offsets and apply back-to-front so earlier offsets hold.

/// One LSP `TextEdit`: replace `[start, end)` with `new_text`. Positions are
/// 0-based `(line, utf16_character)`.
#[derive(Debug, Clone)]
pub struct LspEdit {
    pub start: (usize, usize),
    pub end: (usize, usize),
    pub new_text: String,
}

/// Apply a set of LSP range edits to `content`.
pub fn apply_lsp_edits(content: &str, edits: &[LspEdit]) -> Result<String> {
    let spans = line_spans(content);
    let mut resolved: Vec<(usize, usize, &str)> = Vec::with_capacity(edits.len());
    for e in edits {
        let s = pos_to_byte(content, &spans, e.start.0, e.start.1)?;
        let t = pos_to_byte(content, &spans, e.end.0, e.end.1)?;
        if t < s {
            bail!("LSP edit range ends before it starts");
        }
        resolved.push((s, t, e.new_text.as_str()));
    }
    // Apply back-to-front; guard against overlap as we go.
    resolved.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out = content.to_string();
    let mut next_start = usize::MAX;
    for (s, t, txt) in resolved {
        if t > next_start {
            bail!("overlapping LSP edits cannot be applied");
        }
        out = splice(&out, s, t, txt);
        next_start = s;
    }
    Ok(out)
}

/// Byte offset of a 0-based (line, UTF-16 character) position in `content`,
/// clamping a past-the-end character to the line's end.
fn pos_to_byte(
    content: &str,
    spans: &[(usize, usize)],
    line: usize,
    character: usize,
) -> Result<usize> {
    let (ls, le) = *spans
        .get(line)
        .with_context(|| format!("LSP position line {line} is out of range"))?;
    let line_text = &content[ls..le];
    let mut u16s = 0usize;
    for (byte_off, ch) in line_text.char_indices() {
        if u16s >= character {
            return Ok(ls + byte_off);
        }
        u16s += ch.len_utf16();
    }
    Ok(le)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_single_match() {
        let src = "fn main() {\n    println!(\"hi\");\n}\n";
        let out = apply(src, "println!(\"hi\");", "println!(\"hello\");").unwrap();
        assert_eq!(out, "fn main() {\n    println!(\"hello\");\n}\n");
    }

    #[test]
    fn ambiguous_match_is_rejected() {
        let src = "x;\nx;\n";
        let err = apply(src, "x;", "y;").unwrap_err();
        assert!(err.to_string().contains("matched 2 times"));
    }

    #[test]
    fn missing_match_is_rejected() {
        let src = "let a = 1;\n";
        let err = apply(src, "let b = 2;", "let b = 3;").unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn whitespace_flexible_fallback() {
        // On-disk text is indented with a tab; the model's search used 4 spaces.
        let src = "fn f() {\n\treturn 1;\n}\n";
        let out = apply(src, "    return 1;", "    return 2;").unwrap();
        assert_eq!(out, "fn f() {\n    return 2;\n}\n");
    }

    #[test]
    fn multiline_block_replacement() {
        let src = "a\nb\nc\nd\n";
        let out = apply(src, "b\nc", "B\nC\nC2").unwrap();
        assert_eq!(out, "a\nB\nC\nC2\nd\n");
    }

    #[test]
    fn line_hash_is_stable_and_distinct() {
        assert_eq!(line_hash("    return 1;"), line_hash("    return 1;"));
        assert_ne!(line_hash("    return 1;"), line_hash("    return 2;"));
    }

    #[test]
    fn parse_anchor_splits_line_and_hash() {
        let a = parse_anchor("12#3a9f").unwrap();
        assert_eq!(a.line, 12);
        assert_eq!(a.hash, "3a9f");
        assert!(parse_anchor("nonsense").is_err());
    }

    #[test]
    fn parse_anchor_accepts_full_read_file_form() {
        // read_file renders `LINE#HASH| content`; the model copies it verbatim.
        // Only the hash token must survive — the `| content` must not leak in.
        let a = parse_anchor("18#78e8| #include <cmath>").unwrap();
        assert_eq!(a.line, 18);
        assert_eq!(a.hash, "78e8");
        // And it verifies cleanly against a line that actually hashes to it.
        let line = "#include <cmath>";
        let full = format!("18#{}| {line}", line_hash(line));
        let parsed = parse_anchor(&full).unwrap();
        assert_eq!(parsed.hash, line_hash(line));
    }

    #[test]
    fn anchored_edit_with_full_form_anchor_succeeds() {
        // Regression for the log bug: a full-form anchor was falsely flagged stale.
        let src = "a\n#include <cmath>\nc\n";
        let anchor_str = format!("2#{}| #include <cmath>", line_hash("#include <cmath>"));
        let a = parse_anchor(&anchor_str).unwrap();
        let out = apply_anchored(src, &a, &a, "#include <cmath>\n#include <cstdlib>").unwrap();
        assert_eq!(out, "a\n#include <cmath>\n#include <cstdlib>\nc\n");
    }

    #[test]
    fn anchored_single_line_replace() {
        let src = "fn main() {\n    let x = 1;\n}\n";
        let anchor = Anchor { line: 2, hash: line_hash("    let x = 1;") };
        let out = apply_anchored(src, &anchor, &anchor, "    let x = 2;").unwrap();
        assert_eq!(out, "fn main() {\n    let x = 2;\n}\n");
    }

    #[test]
    fn anchored_multiline_replace() {
        let src = "a\nb\nc\nd\n";
        let start = Anchor { line: 2, hash: line_hash("b") };
        let end = Anchor { line: 3, hash: line_hash("c") };
        let out = apply_anchored(src, &start, &end, "B\nC\nC2").unwrap();
        assert_eq!(out, "a\nB\nC\nC2\nd\n");
    }

    #[test]
    fn anchored_deletion() {
        let src = "a\nb\nc\n";
        let anchor = Anchor { line: 2, hash: line_hash("b") };
        let out = apply_anchored(src, &anchor, &anchor, "").unwrap();
        assert_eq!(out, "a\nc\n");
    }

    #[test]
    fn anchored_stale_is_rejected() {
        let src = "a\nb\nc\n";
        let stale = Anchor { line: 2, hash: "zzzz".to_string() };
        let err = apply_anchored(src, &stale, &stale, "B").unwrap_err();
        assert!(err.to_string().contains("stale anchor"));
    }

    #[test]
    fn anchored_out_of_range_is_rejected() {
        let src = "a\nb\n";
        let bad = Anchor { line: 9, hash: line_hash("x") };
        assert!(apply_anchored(src, &bad, &bad, "B").unwrap_err().to_string().contains("out of range"));
    }

    #[test]
    fn lsp_edit_single_rename() {
        // Rename `foo` (cols 3..6 on line 0) to `bar`.
        let src = "fn foo() {}\n";
        let edits = vec![LspEdit { start: (0, 3), end: (0, 6), new_text: "bar".into() }];
        assert_eq!(apply_lsp_edits(src, &edits).unwrap(), "fn bar() {}\n");
    }

    #[test]
    fn lsp_edits_multiple_on_one_line_apply_back_to_front() {
        // Two occurrences of `x` on the same line, renamed to `count`.
        let src = "let x = x + 1;\n";
        let edits = vec![
            LspEdit { start: (0, 4), end: (0, 5), new_text: "count".into() },
            LspEdit { start: (0, 8), end: (0, 9), new_text: "count".into() },
        ];
        assert_eq!(apply_lsp_edits(src, &edits).unwrap(), "let count = count + 1;\n");
    }

    #[test]
    fn lsp_edit_across_lines() {
        let src = "a\nfoo\nc\n";
        let edits = vec![LspEdit { start: (1, 0), end: (1, 3), new_text: "BAR".into() }];
        assert_eq!(apply_lsp_edits(src, &edits).unwrap(), "a\nBAR\nc\n");
    }
}
