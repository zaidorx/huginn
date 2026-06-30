//! Structural repo map — a tree-sitter outline of the workspace.
//!
//! CP3's first context primitive: walk the workspace (respecting .gitignore via
//! the `ignore` crate, the same engine ripgrep uses) and, for each source file,
//! extract top-level definitions with their line numbers. The agent consults
//! this to orient in a codebase instead of blindly reading whole files.
//!
//! Rust first (we dogfood it); the symbol extractor is structured so more
//! languages slot in by adding a (extension -> grammar, node-kind map) entry.

use ignore::WalkBuilder;
use std::path::Path;
use tree_sitter::{Node, Parser};

#[derive(Debug, Clone, PartialEq)]
pub struct Symbol {
    /// Short kind label: "fn", "struct", "enum", "trait", "mod", …
    pub kind: String,
    pub name: String,
    /// 1-based line where the definition starts.
    pub line: usize,
}

/// A function mapping a tree-sitter node kind to a short definition label.
type KindFn = fn(&str) -> Option<&'static str>;

/// The definition-kind mapper for a file extension, if supported.
fn kind_mapper(ext: &str) -> Option<KindFn> {
    Some(match ext {
        "rs" => rust_kind,
        "py" => python_kind,
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => ts_kind,
        _ => return None,
    })
}

fn rust_kind(node_kind: &str) -> Option<&'static str> {
    Some(match node_kind {
        "function_item" => "fn",
        "struct_item" => "struct",
        "enum_item" => "enum",
        "trait_item" => "trait",
        "mod_item" => "mod",
        "const_item" => "const",
        "static_item" => "static",
        "type_item" => "type",
        "macro_definition" => "macro",
        "union_item" => "union",
        _ => return None,
    })
}

fn python_kind(node_kind: &str) -> Option<&'static str> {
    Some(match node_kind {
        "function_definition" => "def",
        "class_definition" => "class",
        _ => return None,
    })
}

fn ts_kind(node_kind: &str) -> Option<&'static str> {
    Some(match node_kind {
        "function_declaration" => "fn",
        "method_definition" => "method",
        "class_declaration" | "abstract_class_declaration" => "class",
        "interface_declaration" => "interface",
        "enum_declaration" => "enum",
        "type_alias_declaration" => "type",
        _ => return None,
    })
}

/// tree-sitter grammar for a file extension, if we support it.
pub fn grammar_for(ext: &str) -> Option<tree_sitter::Language> {
    Some(match ext {
        "rs" => tree_sitter_rust::LANGUAGE.into(),
        "py" => tree_sitter_python::LANGUAGE.into(),
        "ts" | "js" | "mjs" | "cjs" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" | "jsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        _ => return None,
    })
}

/// `Some(true)` if `source` has syntax errors under `ext`'s grammar, `Some(false)`
/// if it parses clean, `None` if the language is unsupported.
pub fn has_syntax_error(source: &str, ext: &str) -> Option<bool> {
    let lang = grammar_for(ext)?;
    let mut parser = Parser::new();
    parser.set_language(&lang).ok()?;
    let tree = parser.parse(source, None)?;
    Some(tree.root_node().has_error())
}

/// Extract definitions from `source` for the given file extension. Returns None
/// if the language is unsupported.
pub fn outline(source: &str, ext: &str) -> Option<Vec<Symbol>> {
    let lang = grammar_for(ext)?;
    let kind_fn = kind_mapper(ext)?;
    let mut parser = Parser::new();
    parser.set_language(&lang).ok()?;
    let tree = parser.parse(source, None)?;
    let mut symbols = Vec::new();
    collect(tree.root_node(), source, kind_fn, &mut symbols);
    Some(symbols)
}

fn collect(node: Node, source: &str, kind_fn: KindFn, out: &mut Vec<Symbol>) {
    if let Some(kind) = kind_fn(node.kind()) {
        if let Some(name_node) = node.child_by_field_name("name") {
            if let Ok(name) = name_node.utf8_text(source.as_bytes()) {
                out.push(Symbol {
                    kind: kind.to_string(),
                    name: name.to_string(),
                    line: node.start_position().row + 1,
                });
            }
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect(child, source, kind_fn, out);
    }
}

/// Outline a single file by extension, if we support its language.
fn outline_file(path: &Path) -> Option<Vec<Symbol>> {
    let ext = path.extension()?.to_str()?;
    let source = std::fs::read_to_string(path).ok()?;
    outline(&source, ext)
}

/// Walk `target` (within `root`), returning (relative-path, symbols) per file,
/// sorted by path. Respects .gitignore.
pub fn build_map(root: &Path, target: &Path) -> Vec<(String, Vec<Symbol>)> {
    let mut files: Vec<(String, Vec<Symbol>)> = Vec::new();
    for entry in WalkBuilder::new(target).build().flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if let Some(symbols) = outline_file(path) {
            if symbols.is_empty() {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .unwrap_or(path)
                .display()
                .to_string();
            files.push((rel, symbols));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outlines_rust_definitions() {
        let src = r#"
use std::fmt;

pub struct Point { x: i32, y: i32 }

enum Dir { N, S }

pub fn main() {
    let _ = 1;
}

trait Greet {
    fn hello(&self);
}
"#;
        let syms = outline(src, "rs").unwrap();
        let names: Vec<(&str, &str)> =
            syms.iter().map(|s| (s.kind.as_str(), s.name.as_str())).collect();
        assert!(names.contains(&("struct", "Point")));
        assert!(names.contains(&("enum", "Dir")));
        assert!(names.contains(&("fn", "main")));
        assert!(names.contains(&("trait", "Greet")));
        // a trait method *signature* (no body) is a declaration, not a
        // definition, so it is intentionally not captured.
        assert!(!names.contains(&("fn", "hello")));
    }

    #[test]
    fn outlines_other_languages() {
        let py = outline("def foo():\n    pass\n\nclass Bar:\n    pass\n", "py").unwrap();
        assert!(py.iter().any(|s| s.kind == "def" && s.name == "foo"));
        assert!(py.iter().any(|s| s.kind == "class" && s.name == "Bar"));

        let ts = outline("export function f() {}\nclass C {}\ninterface I {}\n", "ts").unwrap();
        assert!(ts.iter().any(|s| s.kind == "fn" && s.name == "f"));
        assert!(ts.iter().any(|s| s.kind == "class" && s.name == "C"));
        assert!(ts.iter().any(|s| s.kind == "interface" && s.name == "I"));
    }

    #[test]
    fn detects_syntax_errors() {
        assert_eq!(has_syntax_error("fn main() {}\n", "rs"), Some(false));
        assert_eq!(has_syntax_error("fn main( { let x = ;\n", "rs"), Some(true));
        assert_eq!(has_syntax_error("anything", "unknownext"), None);
    }
}
