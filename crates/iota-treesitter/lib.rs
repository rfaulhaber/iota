//! Tree-sitter integration: one syntax tree per buffer, updated
//! incrementally from the buffer's syntax-edit log (docs/treesitter.md).
//!
//! This crate owns parsing and tree state; it depends on `iota-core` for
//! text access and the [`SyntaxEdit`] stream and is consumed only by
//! `iota-lua`, which stores one [`Syntax`] per attached buffer. Grammars are
//! compiled in (§2): adding a language is a [`language`] registry arm plus a
//! Cargo dependency.

use iota_core::buffer::Buffer;
use iota_core::syntax::{EditPoint, SyntaxDrain, SyntaxEdit};
use thiserror::Error;
use tree_sitter::{InputEdit, Language, Parser, Point, Tree};

#[derive(Debug, Error)]
pub enum Error {
    #[error("unknown language: {0}")]
    UnknownLanguage(String),
    #[error("grammar rejected by tree-sitter: {0}")]
    Grammar(#[from] tree_sitter::LanguageError),
    /// `Parser::parse` returned nothing. Without a cancellation flag or
    /// timeout configured this indicates a bug, not an environmental state.
    #[error("parse produced no tree")]
    ParseFailed,
}

/// The compiled-in grammar registry (docs/treesitter.md §2).
pub fn language(name: &str) -> Option<Language> {
    match name {
        "rust" => Some(tree_sitter_rust::LANGUAGE.into()),
        "lua" => Some(tree_sitter_lua::LANGUAGE.into()),
        _ => None,
    }
}

/// A lightweight, non-retained description of one tree node. Computed fresh
/// per query so there is no handle to go stale when the tree is replaced
/// (retained node userdata arrives with TS-4's version-check discipline).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeInfo {
    /// The grammar's node kind, e.g. `function_item`.
    pub kind: &'static str,
    /// Byte range `[start, end)` the node spans.
    pub start: usize,
    pub end: usize,
    pub named: bool,
}

/// Per-buffer syntax state: parser, current tree, and the buffer version the
/// tree reflects. Consumers reach a current tree only through
/// [`sync`](Syntax::sync), so a tree never answers questions about text that
/// no longer exists (docs/treesitter.md §4).
pub struct Syntax {
    name: String,
    parser: Parser,
    tree: Tree,
    version: u64,
}

impl std::fmt::Debug for Syntax {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Syntax")
            .field("name", &self.name)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl Syntax {
    /// Attach `language` to `buffer`: full parse of the current text. Drains
    /// and discards the buffer's accumulated edit log — it describes history
    /// from before this tree existed.
    pub fn new(name: &str, buffer: &mut Buffer) -> Result<Self, Error> {
        let lang = language(name).ok_or_else(|| Error::UnknownLanguage(name.to_owned()))?;
        let mut parser = Parser::new();
        parser.set_language(&lang)?;
        let _ = buffer.take_syntax_edits();
        let tree = parse(&mut parser, buffer, None)?;
        Ok(Self {
            name: name.to_owned(),
            parser,
            tree,
            version: buffer.version(),
        })
    }

    /// Bring the tree up to the buffer's current version: drain the edit log,
    /// splice the edits into the old tree, and reparse incrementally (or from
    /// scratch when the log overflowed). No-op when already current.
    pub fn sync(&mut self, buffer: &mut Buffer) -> Result<(), Error> {
        if self.version == buffer.version() {
            return Ok(());
        }
        let old = match buffer.take_syntax_edits() {
            SyntaxDrain::Edits(edits) => {
                for edit in &edits {
                    self.tree.edit(&input_edit(edit));
                }
                Some(&self.tree)
            }
            SyntaxDrain::Overflowed => None,
        };
        self.tree = parse(&mut self.parser, buffer, old)?;
        self.version = buffer.version();
        Ok(())
    }

    /// The language this syntax state parses.
    pub fn language_name(&self) -> &str {
        &self.name
    }

    /// The buffer version the tree currently reflects.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// The smallest *named* node covering the byte range `[start, end]`.
    pub fn node_at(&self, start: usize, end: usize) -> Option<NodeInfo> {
        self.tree
            .root_node()
            .named_descendant_for_byte_range(start, end)
            .map(info)
    }

    /// The named-node chain covering `[start, end]`, innermost first, ending
    /// at the root. One crossing, bulk result (DESIGN §9 boundary patterns).
    pub fn ancestors_at(&self, start: usize, end: usize) -> Vec<NodeInfo> {
        let mut chain = Vec::new();
        let mut node = self
            .tree
            .root_node()
            .named_descendant_for_byte_range(start, end);
        while let Some(n) = node {
            chain.push(info(n));
            node = n.parent().filter(|p| p.is_named());
        }
        chain
    }

    /// The root node's s-expression — test and `describe-node` debug surface,
    /// not a stability contract.
    pub fn root_sexp(&self) -> String {
        self.tree.root_node().to_sexp()
    }
}

fn info(node: tree_sitter::Node<'_>) -> NodeInfo {
    NodeInfo {
        kind: node.kind(),
        start: node.start_byte(),
        end: node.end_byte(),
        named: node.is_named(),
    }
}

fn point(p: EditPoint) -> Point {
    Point {
        row: p.row,
        column: p.col,
    }
}

fn input_edit(e: &SyntaxEdit) -> InputEdit {
    InputEdit {
        start_byte: e.start_byte,
        old_end_byte: e.old_end_byte,
        new_end_byte: e.new_end_byte,
        start_position: point(e.start_point),
        old_end_position: point(e.old_end_point),
        new_end_position: point(e.new_end_point),
    }
}

/// Parse `buffer` (incrementally when `old` is given), streaming text through
/// the store's chunks — no full-text materialization.
fn parse(parser: &mut Parser, buffer: &Buffer, old: Option<&Tree>) -> Result<Tree, Error> {
    parser
        .parse_with_options(
            &mut |byte, _point| {
                let (chunk, start) = buffer.chunk_at_byte(byte);
                &chunk.as_bytes()[byte - start..]
            },
            old,
            None,
        )
        .ok_or(Error::ParseFailed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn rust_buffer(text: &str) -> (Buffer, Syntax) {
        let mut buf = Buffer::from(text);
        let syntax = Syntax::new("rust", &mut buf).unwrap();
        (buf, syntax)
    }

    /// The incremental invariant: after arbitrary edits + sync, the tree must
    /// equal a from-scratch parse of the same text.
    fn assert_matches_fresh(buf: &Buffer, syntax: &Syntax) {
        let mut fresh = Buffer::from(buf.text().as_str());
        let fresh_syntax = Syntax::new(syntax.language_name(), &mut fresh).unwrap();
        assert_eq!(syntax.root_sexp(), fresh_syntax.root_sexp());
    }

    #[test]
    fn unknown_language_is_an_error() {
        let mut buf = Buffer::from("");
        assert!(matches!(
            Syntax::new("cobol", &mut buf),
            Err(Error::UnknownLanguage(_))
        ));
    }

    #[test]
    fn fresh_parse_sees_rust_structure() {
        let (_buf, syntax) = rust_buffer("fn main() {}\n");
        let root = syntax.node_at(0, 12).unwrap();
        assert_eq!(root.kind, "function_item");
        let name = syntax.node_at(3, 7).unwrap();
        assert_eq!(name.kind, "identifier");
    }

    #[test]
    fn incremental_edit_matches_a_fresh_parse() {
        let (mut buf, mut syntax) = rust_buffer("fn main() {}\n");
        buf.insert(11, "let x = 1;").unwrap();
        syntax.sync(&mut buf).unwrap();
        assert_eq!(syntax.version(), buf.version());
        assert_matches_fresh(&buf, &syntax);
        let node = syntax.node_at(11, 12).unwrap();
        assert_eq!(node.kind, "let_declaration");
    }

    #[test]
    fn a_burst_of_random_edits_matches_a_fresh_parse() {
        let (mut buf, mut syntax) = rust_buffer("fn main() { let alpha = beta(1, 2); }\n");
        // Deterministic pseudo-random edit storm: inserts and deletes at
        // shifting offsets, syncing at irregular intervals.
        let mut seed: u64 = 0x5DEE_CE66D;
        for i in 0..200 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let len = buf.len_bytes();
            let at = (seed as usize) % (len + 1);
            // Mid-codepoint offsets are rejected by the buffer; skipping them
            // still exercises plenty of edits, including the multibyte ones.
            if seed & 4 == 0 && at < len {
                let _ = (at + 1..=(at + 4).min(len)).find(|&end| buf.delete(at, end).is_ok());
            } else {
                let text = ["x", "\n", "{", "}", "λ", "fn ", "\"s\""][(seed as usize) % 7];
                let _ = buf.insert(at, text);
            }
            if i % 17 == 0 {
                syntax.sync(&mut buf).unwrap();
            }
        }
        syntax.sync(&mut buf).unwrap();
        assert_matches_fresh(&buf, &syntax);
    }

    #[test]
    fn undo_and_redo_keep_the_tree_consistent() {
        let (mut buf, mut syntax) = rust_buffer("fn a() {}\n");
        buf.insert(9, " let z = 0; ").unwrap();
        buf.commit_undo();
        syntax.sync(&mut buf).unwrap();

        buf.undo().unwrap();
        syntax.sync(&mut buf).unwrap();
        assert_matches_fresh(&buf, &syntax);

        buf.redo().unwrap();
        syntax.sync(&mut buf).unwrap();
        assert_matches_fresh(&buf, &syntax);
    }

    #[test]
    fn overflowed_log_reparses_from_scratch() {
        let (mut buf, mut syntax) = rust_buffer("fn main() {}\n");
        for _ in 0..600 {
            buf.insert(0, "//c\n").unwrap();
        }
        syntax.sync(&mut buf).unwrap();
        assert_matches_fresh(&buf, &syntax);
    }

    #[test]
    fn lua_grammar_parses_too() {
        let mut buf = Buffer::from("local function f() return 1 end\n");
        let mut syntax = Syntax::new("lua", &mut buf).unwrap();
        let chain = syntax.ancestors_at(15, 16);
        assert!(chain.iter().any(|n| n.kind.contains("function")));
        buf.insert(0, "-- header\n").unwrap();
        syntax.sync(&mut buf).unwrap();
        assert_matches_fresh(&buf, &syntax);
    }

    #[test]
    fn ancestors_run_innermost_to_root() {
        let (_buf, syntax) = rust_buffer("fn main() { let x = 1; }\n");
        let chain = syntax.ancestors_at(16, 17); // inside `x`
        let kinds: Vec<&str> = chain.iter().map(|n| n.kind).collect();
        assert_eq!(kinds.first().copied(), Some("identifier"));
        assert_eq!(kinds.last().copied(), Some("source_file"));
        assert!(kinds.contains(&"let_declaration"));
    }
}
