//! Tree-sitter integration: one syntax tree per buffer, updated
//! incrementally from the buffer's syntax-edit log (docs/treesitter.md).
//!
//! This crate owns parsing and tree state; it depends on `iota-core` for
//! text access and the [`SyntaxEdit`] stream and is consumed only by
//! `iota-lua`, which stores one [`Syntax`] per attached buffer. Grammars are
//! compiled in (§2): adding a language is a [`language`] registry arm plus a
//! Cargo dependency.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use iota_core::buffer::Buffer;
use iota_core::syntax::{EditPoint, SyntaxDrain, SyntaxEdit};
use iota_core::textstore::TextStore;
use thiserror::Error;
use tree_sitter::{
    InputEdit, Language, Parser, Point, Query, QueryCursor, StreamingIterator as _, TextProvider,
    Tree,
};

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
    #[error("query rejected by tree-sitter: {0}")]
    Query(#[from] tree_sitter::QueryError),
    #[error("query compiled for `{query}` cannot run against a `{syntax}` tree")]
    QueryLanguageMismatch { query: String, syntax: String },
}

/// The compiled-in grammar registry (docs/treesitter.md §2).
pub fn language(name: &str) -> Option<Language> {
    match name {
        "rust" => Some(tree_sitter_rust::LANGUAGE.into()),
        "lua" => Some(tree_sitter_lua::LANGUAGE.into()),
        // tree-sitter-md splits block and inline grammars; the block grammar
        // is the one that stands alone. The inline grammar is an injection
        // layer (code-fence interiors, emphasis) and waits for TS-7.
        "markdown" => Some(tree_sitter_md::LANGUAGE.into()),
        "toml" => Some(tree_sitter_toml_ng::LANGUAGE.into()),
        "json" => Some(tree_sitter_json::LANGUAGE.into()),
        _ => None,
    }
}

/// The bundled highlights query for a compiled-in language. Queries ride the
/// grammar registry so a grammar/query version mismatch is a build error, not
/// a runtime condition (docs/treesitter.md §10). `None` for unknown languages
/// or languages that ship no highlights query — feature-testable, not an
/// error.
pub fn highlights_query(name: &str) -> Option<&'static str> {
    match name {
        "rust" => Some(tree_sitter_rust::HIGHLIGHTS_QUERY),
        "lua" => Some(tree_sitter_lua::HIGHLIGHTS_QUERY),
        // Block grammar only (see `language`): the block highlights query
        // covers headings, fences, and lists; inline emphasis is TS-7.
        "markdown" => Some(tree_sitter_md::HIGHLIGHT_QUERY_BLOCK),
        "toml" => Some(tree_sitter_toml_ng::HIGHLIGHTS_QUERY),
        "json" => Some(tree_sitter_json::HIGHLIGHTS_QUERY),
        _ => None,
    }
}

/// The bundled indents query for a compiled-in language (docs/treesitter.md
/// §8, IN-4). Hand-written — the grammar crates ship no indents queries —
/// and bundled beside the registry so drift against the pinned grammar fails
/// this crate's tests, not the editor at runtime. `None` for unknown
/// languages or languages that ship none.
pub fn indents_query(name: &str) -> Option<&'static str> {
    match name {
        "rust" => Some(include_str!("queries/rust/indents.scm")),
        "lua" => Some(include_str!("queries/lua/indents.scm")),
        _ => None,
    }
}

/// A query compiled for one language. Queries bind to the grammar, never to a
/// tree, so one compilation serves every buffer and survives every reparse.
/// Compilation is the expensive step — callers share these through
/// [`QueryCache`].
pub struct CompiledQuery {
    language: String,
    query: Query,
}

impl CompiledQuery {
    pub fn new(language_name: &str, source: &str) -> Result<Self, Error> {
        let lang = language(language_name)
            .ok_or_else(|| Error::UnknownLanguage(language_name.to_owned()))?;
        let query = Query::new(&lang, source)?;
        Ok(Self {
            language: language_name.to_owned(),
            query,
        })
    }

    /// The language this query was compiled against.
    pub fn language_name(&self) -> &str {
        &self.language
    }

    /// The query's capture names (without the `@`), in capture-index order.
    /// The highlight layer hands these to Lua policy at attach time
    /// (docs/treesitter.md §6, HL-3).
    pub fn capture_names(&self) -> &[&str] {
        self.query.capture_names()
    }
}

impl std::fmt::Debug for CompiledQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledQuery")
            .field("language", &self.language)
            .finish_non_exhaustive()
    }
}

/// Compile-once cache keyed by (language, source) — docs/treesitter.md §5.
/// Nested maps so a hit borrows `&str` keys without allocating.
#[derive(Debug, Default)]
pub struct QueryCache {
    map: HashMap<String, HashMap<String, Arc<CompiledQuery>>>,
}

impl QueryCache {
    pub fn get_or_compile(
        &mut self,
        language: &str,
        source: &str,
    ) -> Result<Arc<CompiledQuery>, Error> {
        if let Some(query) = self.map.get(language).and_then(|m| m.get(source)) {
            return Ok(Arc::clone(query));
        }
        let compiled = Arc::new(CompiledQuery::new(language, source)?);
        self.map
            .entry(language.to_owned())
            .or_default()
            .insert(source.to_owned(), Arc::clone(&compiled));
        Ok(compiled)
    }
}

/// One captured node from a query run: capture name (without the `@`), the
/// node's byte range, and its kind. Plain data returned in bulk — like
/// [`NodeInfo`], nothing here can go stale when the tree is replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capture<'q> {
    pub name: &'q str,
    pub start: usize,
    pub end: usize,
    pub kind: &'static str,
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

/// Lines whose syntactic structure changed since the last drain — the
/// highlight layer's invalidation feed (docs/treesitter.md §6, HL-2). Edit
/// damage alone under-invalidates: an opening `/*` recolors every line below
/// it, and only the reparse knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangedLines {
    /// The tree was rebuilt from scratch (or the range log overflowed):
    /// everything may have changed.
    All,
    /// Inclusive `(first, last)` row ranges, in accumulation order.
    Ranges(Vec<(usize, usize)>),
}

/// Accumulated changed ranges kept before collapsing to [`ChangedLines::All`].
/// Any consumer may sync; ranges pile up until the highlighter drains them at
/// render, so an undrained buffer must not grow without bound.
const CHANGED_RANGE_CAP: usize = 256;

/// Mints the per-attach [`epoch`](Syntax::epoch) ids (N-3): retained node
/// paths must never resolve against a tree from a different attach, and the
/// buffer version cannot tell attaches apart (attaching is not an edit).
static NEXT_EPOCH: AtomicU64 = AtomicU64::new(0);

/// A root-descent path of raw child indices identifying one node (N-1).
/// Meaningful only against the exact tree it was derived from — callers pair
/// it with [`Syntax::epoch`] and the buffer version to enforce that.
pub type NodePath = Vec<usize>;

/// The result of [`Syntax::catch_up`] (`docs/async-loop.md` AL1-7's install
/// step).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatchUp {
    /// The tree now reflects the buffer's current version.
    Done,
    /// The edit log accumulated since the snapshot overflowed; the tree and
    /// version are left untouched (stale). The caller must respawn a
    /// background parse from a fresh snapshot rather than catch up in place.
    Overflowed,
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
    epoch: u64,
    changed: Vec<(usize, usize)>,
    changed_all: bool,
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
            epoch: NEXT_EPOCH.fetch_add(1, Ordering::Relaxed),
            changed: Vec::new(),
            changed_all: false,
        })
    }

    /// Assemble a [`Syntax`] from a completed background parse
    /// (`docs/async-loop.md` AL1-6/7): a fresh epoch, and `changed_all =
    /// true` since the consumer full-repaints on attach regardless — there
    /// is no prior render to compute incremental damage against, so
    /// per-range bookkeeping here would be pointless.
    pub fn from_background(name: &str, parser: Parser, tree: Tree, version: u64) -> Syntax {
        Syntax {
            name: name.to_owned(),
            parser,
            tree,
            version,
            epoch: NEXT_EPOCH.fetch_add(1, Ordering::Relaxed),
            changed: Vec::new(),
            changed_all: true,
        }
    }

    /// Bring the tree up to the buffer's current version: drain the edit log,
    /// splice the edits into the old tree, and reparse incrementally (or from
    /// scratch when the log overflowed). No-op when already current.
    ///
    /// Each incremental reparse records the changed line ranges between the
    /// old and new trees for [`take_changed_lines`](Self::take_changed_lines).
    pub fn sync(&mut self, buffer: &mut Buffer) -> Result<(), Error> {
        if self.version == buffer.version() {
            return Ok(());
        }
        match buffer.take_syntax_edits() {
            SyntaxDrain::Edits(edits) => {
                for edit in &edits {
                    self.tree.edit(&input_edit(edit));
                }
                let new = parse(&mut self.parser, buffer, Some(&self.tree))?;
                if !self.changed_all {
                    for range in self.tree.changed_ranges(&new) {
                        self.changed
                            .push((range.start_point.row, range.end_point.row));
                    }
                    if self.changed.len() > CHANGED_RANGE_CAP {
                        self.changed.clear();
                        self.changed_all = true;
                    }
                }
                self.tree = new;
            }
            SyntaxDrain::Overflowed => {
                self.tree = parse(&mut self.parser, buffer, None)?;
                self.changed.clear();
                self.changed_all = true;
            }
        }
        self.version = buffer.version();
        Ok(())
    }

    /// Bring a background-assembled tree (`docs/async-loop.md` AL1-7's
    /// install step) up to the buffer's current version by replaying the
    /// edit log accumulated since the snapshot was taken. The log must
    /// contain *exactly* the edits applied since the snapshot — draining and
    /// discarding any earlier history at snapshot time is the caller's job
    /// (the background analogue of [`new`](Self::new)'s discard-then-parse
    /// ordering).
    ///
    /// A no-op returning `Done` when the tree is already current — unlike
    /// [`sync`](Self::sync), this does *not* drain the log in that case:
    /// nothing here consumed it, so a version-equal caller has nothing to
    /// reconcile and the log stays intact for whoever drains it next.
    /// Otherwise: on [`SyntaxDrain::Edits`], replay each edit into the tree
    /// and reparse incrementally once (same as [`sync`](Self::sync)'s edits
    /// branch), always setting `changed_all` instead of computing changed
    /// ranges — install always full-repaints, so per-range bookkeeping is
    /// skipped — then stamp the version and return `Done`. On
    /// [`SyntaxDrain::Overflowed`] (or the practically-unreachable case
    /// where the reparse itself fails), the tree and version are left
    /// untouched — stale — and [`CatchUp::Overflowed`] is returned; the
    /// caller respawns a background parse from a fresh snapshot rather than
    /// catching up in place.
    pub fn catch_up(&mut self, buffer: &mut Buffer) -> CatchUp {
        if self.version == buffer.version() {
            return CatchUp::Done;
        }
        let SyntaxDrain::Edits(edits) = buffer.take_syntax_edits() else {
            return CatchUp::Overflowed;
        };
        for edit in &edits {
            self.tree.edit(&input_edit(edit));
        }
        let Ok(new) = parse(&mut self.parser, buffer, Some(&self.tree)) else {
            return CatchUp::Overflowed;
        };
        self.tree = new;
        self.changed.clear();
        self.changed_all = true;
        self.version = buffer.version();
        CatchUp::Done
    }

    /// Drain the lines whose syntactic structure changed since the last
    /// drain. Ranges accumulated across multiple syncs stay valid to merge
    /// with render damage: line-shifting edits are structural and carry
    /// open-tail damage of their own (docs/treesitter.md §6, HL-2).
    pub fn take_changed_lines(&mut self) -> ChangedLines {
        if std::mem::take(&mut self.changed_all) {
            self.changed.clear();
            ChangedLines::All
        } else {
            ChangedLines::Ranges(std::mem::take(&mut self.changed))
        }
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

    /// The VM-unique id of this attach (N-3). A [`NodePath`] is valid only
    /// against the `(epoch, buffer version)` pair it was derived under.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The path of the smallest *named* node covering `[start, end]` — the
    /// retained-handle counterpart of [`node_at`](Self::node_at).
    pub fn path_at(&self, start: usize, end: usize) -> Option<NodePath> {
        let node = self
            .tree
            .root_node()
            .named_descendant_for_byte_range(start, end)?;
        Some(path_of(node))
    }

    /// Resolve a path to its node's description. `None` means the path does
    /// not exist in this tree — impossible for a path derived from this tree
    /// under a matching epoch/version, so callers treat it as a logic error.
    pub fn node_at_path(&self, path: &[usize]) -> Option<NodeInfo> {
        self.resolve(path).map(info)
    }

    /// The nearest *named* ancestor's path; `None` at the root.
    pub fn parent_path(&self, path: &[usize]) -> Option<NodePath> {
        let mut p = path.to_vec();
        while !p.is_empty() {
            p.pop();
            if self.resolve(&p)?.is_named() {
                return Some(p);
            }
        }
        None
    }

    /// The raw child indices of the node's *named* children, in order. Bulk:
    /// one call serves `child(i)`, `child_count`, and `children` alike.
    pub fn named_child_indices(&self, path: &[usize]) -> Option<Vec<usize>> {
        let node = self.resolve(path)?;
        let mut cursor = node.walk();
        let mut out = Vec::new();
        if cursor.goto_first_child() {
            let mut i = 0;
            loop {
                if cursor.node().is_named() {
                    out.push(i);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
                i += 1;
            }
        }
        Some(out)
    }

    /// The nearest *named* sibling's path, forward or backward. `None` at the
    /// root or when no named sibling exists in that direction.
    pub fn sibling_path(&self, path: &[usize], forward: bool) -> Option<NodePath> {
        let (&idx, parent) = path.split_last()?;
        let siblings = self.named_child_indices(parent)?;
        let found = if forward {
            siblings.into_iter().find(|&s| s > idx)
        } else {
            siblings.into_iter().rev().find(|&s| s < idx)
        }?;
        let mut p = parent.to_vec();
        p.push(found);
        Some(p)
    }

    /// The path of the first child filling grammar field `field` (N-4). Field
    /// children may be unnamed; field identity beats namedness here.
    pub fn field_path(&self, path: &[usize], field: &str) -> Option<NodePath> {
        let node = self.resolve(path)?;
        let mut cursor = node.walk();
        if !cursor.goto_first_child() {
            return None;
        }
        let mut i = 0;
        loop {
            if cursor.field_name() == Some(field) {
                let mut p = path.to_vec();
                p.push(i);
                return Some(p);
            }
            if !cursor.goto_next_sibling() {
                return None;
            }
            i += 1;
        }
    }

    fn resolve(&self, path: &[usize]) -> Option<tree_sitter::Node<'_>> {
        let mut node = self.tree.root_node();
        for &idx in path {
            node = node.child(idx)?;
        }
        Some(node)
    }

    /// Run `query` over the tree, returning every capture whose node
    /// intersects `range` (the whole tree when `None`), ordered by start
    /// byte. Text predicates (`#eq?` / `#match?` / `#any-of?`) are evaluated
    /// against `buffer` through its chunk iterator — the tree alone cannot
    /// answer them, which is why the buffer appears here at all. The caller
    /// must have [`sync`](Self::sync)ed first; `buffer` is only the
    /// predicate text source.
    pub fn captures<'q>(
        &self,
        query: &'q CompiledQuery,
        buffer: &Buffer,
        range: Option<(usize, usize)>,
    ) -> Result<Vec<Capture<'q>>, Error> {
        if query.language != self.name {
            return Err(Error::QueryLanguageMismatch {
                query: query.language.clone(),
                syntax: self.name.clone(),
            });
        }
        let mut cursor = QueryCursor::new();
        if let Some((a, b)) = range {
            cursor.set_byte_range(a.min(b)..a.max(b));
        }
        let names = query.query.capture_names();
        let mut out = Vec::new();
        let mut captures = cursor.captures(&query.query, self.tree.root_node(), ChunkText(buffer));
        while let Some((matched, index)) = captures.next() {
            let Some(capture) = matched.captures.get(*index) else {
                continue;
            };
            out.push(Capture {
                name: names.get(capture.index as usize).copied().unwrap_or(""),
                start: capture.node.start_byte(),
                end: capture.node.end_byte(),
                kind: capture.node.kind(),
            });
        }
        Ok(out)
    }

    /// The root node's s-expression — test and `describe-node` debug surface,
    /// not a stability contract.
    pub fn root_sexp(&self) -> String {
        self.tree.root_node().to_sexp()
    }
}

/// Streams a node's text out of the buffer chunk-by-chunk for query text
/// predicates — the query path's analogue of the parse callback.
struct ChunkText<'a>(&'a Buffer);

struct ChunkIter<'a> {
    buffer: &'a Buffer,
    at: usize,
    end: usize,
}

impl<'a> Iterator for ChunkIter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.at >= self.end {
            return None;
        }
        let (chunk, start) = self.buffer.chunk_at_byte(self.at);
        let lo = self.at - start;
        let hi = chunk.len().min(self.end - start);
        if hi <= lo {
            return None;
        }
        self.at = start + hi;
        chunk.as_bytes().get(lo..hi)
    }
}

impl<'a> TextProvider<&'a [u8]> for ChunkText<'a> {
    type I = ChunkIter<'a>;

    fn text(&mut self, node: tree_sitter::Node) -> ChunkIter<'a> {
        ChunkIter {
            buffer: self.0,
            at: node.start_byte(),
            end: node.end_byte().min(self.0.len_bytes()),
        }
    }
}

/// The root-descent child-index path of `node`, computed by walking up to the
/// root and locating each node among its parent's children by identity.
fn path_of(node: tree_sitter::Node<'_>) -> NodePath {
    let mut path = Vec::new();
    let mut current = node;
    while let Some(parent) = current.parent() {
        let mut cursor = parent.walk();
        let mut idx = 0;
        if cursor.goto_first_child() {
            while cursor.node().id() != current.id() && cursor.goto_next_sibling() {
                idx += 1;
            }
        }
        path.push(idx);
        current = parent;
    }
    path.reverse();
    path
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

/// A source the incremental parser can stream chunks from: either a
/// [`Buffer`] (interactive [`sync`](Syntax::sync)) or a bare [`TextStore`]
/// snapshot (background parsing, `docs/async-loop.md` AL1-6) — one streaming
/// implementation serves both.
trait ChunkSource {
    fn chunk_at_byte(&self, byte: usize) -> (&str, usize);
}

impl ChunkSource for Buffer {
    fn chunk_at_byte(&self, byte: usize) -> (&str, usize) {
        Buffer::chunk_at_byte(self, byte)
    }
}

// Written over `dyn TextStore + 'a` rather than bare `dyn TextStore`: an
// `impl` item's trait-object bound defaults to `'static`, which would make
// this apply only to a `'static` store and force every caller's borrow to
// outlive the function — exactly the borrow a snapshot is meant to avoid.
impl<'a> ChunkSource for dyn TextStore + 'a {
    fn chunk_at_byte(&self, byte: usize) -> (&str, usize) {
        TextStore::chunk_at_byte(self, byte)
    }
}

/// Parse `source` (incrementally when `old` is given), streaming text through
/// its chunks — no full-text materialization.
fn parse<S: ChunkSource + ?Sized>(
    parser: &mut Parser,
    source: &S,
    old: Option<&Tree>,
) -> Result<Tree, Error> {
    parser
        .parse_with_options(
            &mut |byte, _point| {
                let (chunk, start) = source.chunk_at_byte(byte);
                &chunk.as_bytes()[byte - start..]
            },
            old,
            None,
        )
        .ok_or(Error::ParseFailed)
}

/// Full non-incremental parse of a store snapshot: the function a background
/// scheduler task calls (`docs/async-loop.md` AL1-6). Touches no [`Buffer`],
/// no Lua, and no global mutable state — [`Syntax::from_background`] reads
/// the epoch counter at install time, not here.
pub fn parse_snapshot(name: &str, store: &dyn TextStore) -> Result<(Parser, Tree), Error> {
    let lang = language(name).ok_or_else(|| Error::UnknownLanguage(name.to_owned()))?;
    let mut parser = Parser::new();
    parser.set_language(&lang)?;
    let tree = parse(&mut parser, store, None)?;
    Ok((parser, tree))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Every compiled-in grammar. The registry-iterating tests share this so
    /// adding a language is a one-line edit here, not a hunt through tests.
    const BUNDLED_LANGUAGES: [&str; 5] = ["rust", "lua", "markdown", "toml", "json"];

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

    // ── TS-3: changed-line reporting ─────────────────────────────────────

    #[test]
    fn cross_line_edits_report_changed_lines_beyond_the_edit() {
        let (mut buf, mut syntax) = rust_buffer("fn a() {}\nfn b() {}\nfn c() {}\n");
        let _ = syntax.take_changed_lines();

        // An unterminated block comment swallows every following line: the
        // reparse must report lines the edit never touched.
        buf.insert(0, "/*").unwrap();
        syntax.sync(&mut buf).unwrap();
        match syntax.take_changed_lines() {
            ChangedLines::Ranges(ranges) => {
                let max_row = ranges.iter().map(|&(_, last)| last).max().unwrap();
                assert!(
                    max_row >= 1,
                    "expected changed lines past the edited line, got {ranges:?}"
                );
            }
            ChangedLines::All => {}
        }
    }

    #[test]
    fn changed_lines_drain_and_reset() {
        let (mut buf, mut syntax) = rust_buffer("fn a() {}\n");
        buf.insert(0, "//x\n").unwrap();
        syntax.sync(&mut buf).unwrap();
        assert_ne!(
            syntax.take_changed_lines(),
            ChangedLines::Ranges(Vec::new()),
            "a structural edit should report changed lines"
        );
        assert_eq!(
            syntax.take_changed_lines(),
            ChangedLines::Ranges(Vec::new()),
            "drain should reset the accumulator"
        );
    }

    #[test]
    fn overflowed_log_reports_all_lines_changed() {
        let (mut buf, mut syntax) = rust_buffer("fn main() {}\n");
        let _ = syntax.take_changed_lines();
        for _ in 0..600 {
            buf.insert(0, "//c\n").unwrap();
        }
        syntax.sync(&mut buf).unwrap();
        assert_eq!(syntax.take_changed_lines(), ChangedLines::All);
    }

    // ── TS-2: query compilation and captures ────────────────────────────

    /// Every capture as `(name, captured text)` — offsets are asserted
    /// separately where they matter.
    fn capture_texts(buf: &Buffer, caps: &[Capture<'_>]) -> Vec<(String, String)> {
        caps.iter()
            .map(|c| {
                let text = buf.text().as_str()[c.start..c.end].to_owned();
                (c.name.to_owned(), text)
            })
            .collect()
    }

    #[test]
    fn every_bundled_language_is_registered() {
        for lang in BUNDLED_LANGUAGES {
            assert!(language(lang).is_some(), "{lang} missing from registry");
        }
        assert!(language("cobol").is_none());
    }

    #[test]
    fn bundled_highlights_queries_exist_and_compile() {
        for lang in BUNDLED_LANGUAGES {
            let source = highlights_query(lang).unwrap();
            CompiledQuery::new(lang, source).unwrap();
        }
        assert!(highlights_query("cobol").is_none());
    }

    /// A grammar-crate upgrade that renamed these captures would silently
    /// unstyle the tokens `runtime/core/syntax.lua`'s `capture_groups` maps —
    /// the failure would be invisible in this crate. Pin the vocabulary the
    /// Lua policy targets so drift fails a test here instead (TS6-3).
    #[test]
    fn bundled_highlights_expose_the_captures_policy_targets() {
        let expected: &[(&str, &[&str])] = &[
            ("rust", &["keyword", "function", "string", "comment"]),
            ("lua", &["keyword", "string", "comment", "constant"]),
            (
                "markdown",
                &["text.title", "text.literal", "punctuation.special"],
            ),
            (
                "toml",
                &["type", "property", "string", "number", "boolean", "comment"],
            ),
            (
                "json",
                &[
                    "string.special.key",
                    "string",
                    "number",
                    "constant.builtin",
                    "comment",
                ],
            ),
        ];
        for &(lang, wanted) in expected {
            let source = highlights_query(lang).unwrap();
            let query = CompiledQuery::new(lang, source).unwrap();
            let names = query.capture_names();
            for &want in wanted {
                assert!(
                    names.contains(&want),
                    "{lang}: query no longer captures @{want}; names = {names:?}"
                );
            }
        }
    }

    #[test]
    fn markdown_highlights_capture_heading_fence_and_marker() {
        let doc = "# Title\n\n```\nlet x = 1;\n```\n\n- item\n";
        let mut buf = Buffer::from(doc);
        let syntax = Syntax::new("markdown", &mut buf).unwrap();
        let query = CompiledQuery::new("markdown", highlights_query("markdown").unwrap()).unwrap();
        let caps = syntax.captures(&query, &buf, None).unwrap();

        // The heading text lands exactly on `Title` (past the `# ` marker).
        assert!(
            caps.iter()
                .any(|c| c.name == "text.title" && (c.start, c.end) == (2, 7)),
            "missing heading capture: {caps:?}"
        );
        assert!(
            caps.iter().any(|c| c.name == "text.literal"),
            "missing fenced-code-block capture: {caps:?}"
        );
        // Heading markers, list markers, and thematic breaks share this.
        assert!(
            caps.iter().any(|c| c.name == "punctuation.special"),
            "missing marker capture: {caps:?}"
        );
    }

    #[test]
    fn toml_highlights_capture_table_key_and_value() {
        let mut buf = Buffer::from("[table]\nkey = \"value\"\nn = 42\n");
        let syntax = Syntax::new("toml", &mut buf).unwrap();
        let query = CompiledQuery::new("toml", highlights_query("toml").unwrap()).unwrap();
        let caps = syntax.captures(&query, &buf, None).unwrap();
        let texts = capture_texts(&buf, &caps);

        assert!(
            texts.contains(&("type".into(), "table".into())),
            "missing table-header key: {texts:?}"
        );
        assert!(
            caps.iter().any(|c| c.name == "property"),
            "missing property capture: {caps:?}"
        );
        assert!(
            texts.contains(&("string".into(), "\"value\"".into())),
            "missing string value: {texts:?}"
        );
        assert!(
            texts.contains(&("number".into(), "42".into())),
            "missing number: {texts:?}"
        );
    }

    #[test]
    fn json_highlights_distinguish_key_string_and_number() {
        let mut buf = Buffer::from("{\n  \"name\": \"iota\",\n  \"n\": 3,\n  \"ok\": true\n}\n");
        let syntax = Syntax::new("json", &mut buf).unwrap();
        let query = CompiledQuery::new("json", highlights_query("json").unwrap()).unwrap();
        let caps = syntax.captures(&query, &buf, None).unwrap();
        let texts = capture_texts(&buf, &caps);

        // Keys carry their own capture so policy can style them apart from
        // string values (TS6-3 maps `string.special.key` → property).
        assert!(
            texts.contains(&("string.special.key".into(), "\"name\"".into())),
            "missing object key capture: {texts:?}"
        );
        assert!(
            texts.contains(&("string".into(), "\"iota\"".into())),
            "missing string value: {texts:?}"
        );
        assert!(
            texts.contains(&("number".into(), "3".into())),
            "missing number: {texts:?}"
        );
        assert!(
            texts.contains(&("constant.builtin".into(), "true".into())),
            "missing boolean literal: {texts:?}"
        );
    }

    #[test]
    fn new_grammars_attach_and_parse_to_sensible_roots() {
        let mut md = Buffer::from("# Title\n");
        let md_syntax = Syntax::new("markdown", &mut md).unwrap();
        assert_eq!(md_syntax.node_at_path(&[]).unwrap().kind, "document");

        let mut tm = Buffer::from("key = 1\n");
        let tm_syntax = Syntax::new("toml", &mut tm).unwrap();
        assert_eq!(tm_syntax.node_at_path(&[]).unwrap().kind, "document");

        let mut js = Buffer::from("{ \"a\": 1 }\n");
        let js_syntax = Syntax::new("json", &mut js).unwrap();
        assert_eq!(js_syntax.node_at_path(&[]).unwrap().kind, "document");
    }

    #[test]
    fn rust_highlights_capture_expected_spans() {
        let (buf, syntax) = rust_buffer("fn main() { let x = 1; }\n");
        let query = CompiledQuery::new("rust", highlights_query("rust").unwrap()).unwrap();
        let caps = syntax.captures(&query, &buf, None).unwrap();

        // Exact offsets against a known source: `fn` keyword and the
        // function name.
        assert!(
            caps.iter()
                .any(|c| c.name == "keyword" && (c.start, c.end) == (0, 2)),
            "missing `fn` keyword capture: {caps:?}"
        );
        assert!(
            caps.iter().any(|c| c.name == "function"
                && (c.start, c.end) == (3, 7)
                && c.kind == "identifier"),
            "missing `main` function capture: {caps:?}"
        );
        assert!(
            capture_texts(&buf, &caps).contains(&("keyword".into(), "let".into())),
            "missing `let` keyword capture"
        );

        // next_capture yields in start-byte order.
        let starts: Vec<usize> = caps.iter().map(|c| c.start).collect();
        assert!(
            starts.is_sorted(),
            "captures not in buffer order: {starts:?}"
        );
    }

    #[test]
    fn lua_text_predicates_filter_matches() {
        // tree-sitter-lua's highlights query captures `@constant` only for
        // identifiers passing `(#match? @constant "^[A-Z][A-Z_0-9]*$")` — a
        // predicate evaluated against buffer text, exercising ChunkText.
        let mut buf = Buffer::from("local FOO = 1\nlocal bar = 2\n");
        let syntax = Syntax::new("lua", &mut buf).unwrap();
        let query = CompiledQuery::new("lua", highlights_query("lua").unwrap()).unwrap();
        let caps = syntax.captures(&query, &buf, None).unwrap();
        let texts = capture_texts(&buf, &caps);
        assert!(
            texts.contains(&("constant".into(), "FOO".into())),
            "{texts:?}"
        );
        assert!(
            !texts.contains(&("constant".into(), "bar".into())),
            "predicate failed to filter lowercase identifier: {texts:?}"
        );
    }

    #[test]
    fn byte_range_restricts_captures() {
        let (buf, syntax) = rust_buffer("fn main() { let x = 1; }\n");
        let query = CompiledQuery::new("rust", highlights_query("rust").unwrap()).unwrap();
        // Only the `fn` keyword's range: nothing at or past `main`.
        let caps = syntax.captures(&query, &buf, Some((0, 2))).unwrap();
        assert!(caps.iter().any(|c| c.name == "keyword" && c.start == 0));
        assert!(
            caps.iter().all(|c| c.start < 2),
            "capture outside requested range: {caps:?}"
        );
    }

    #[test]
    fn captures_track_edits_after_sync() {
        let (mut buf, mut syntax) = rust_buffer("fn main() {}\n");
        buf.insert(0, "// header\n").unwrap();
        syntax.sync(&mut buf).unwrap();
        let query = CompiledQuery::new("rust", highlights_query("rust").unwrap()).unwrap();
        let caps = syntax.captures(&query, &buf, None).unwrap();
        assert!(
            caps.iter()
                .any(|c| c.name == "keyword" && (c.start, c.end) == (10, 12)),
            "`fn` keyword did not shift with the edit: {caps:?}"
        );
    }

    #[test]
    fn query_cache_compiles_once_per_language_and_source() {
        let mut cache = QueryCache::default();
        let source = highlights_query("rust").unwrap();
        let a = cache.get_or_compile("rust", source).unwrap();
        let b = cache.get_or_compile("rust", source).unwrap();
        assert!(Arc::ptr_eq(&a, &b), "same (language, source) recompiled");
        let c = cache.get_or_compile("rust", "(identifier) @id").unwrap();
        assert!(!Arc::ptr_eq(&a, &c));
    }

    #[test]
    fn query_language_mismatch_is_an_error() {
        let (buf, syntax) = rust_buffer("fn main() {}\n");
        let query = CompiledQuery::new("lua", highlights_query("lua").unwrap()).unwrap();
        assert!(matches!(
            syntax.captures(&query, &buf, None),
            Err(Error::QueryLanguageMismatch { .. })
        ));
    }

    #[test]
    fn malformed_query_source_is_an_error() {
        assert!(matches!(
            CompiledQuery::new("rust", "(no_such_node) @x"),
            Err(Error::Query(_))
        ));
        assert!(matches!(
            CompiledQuery::new("cobol", "(identifier) @id"),
            Err(Error::UnknownLanguage(_))
        ));
    }

    // ── TS-5: bundled indents queries ────────────────────────────────────

    #[test]
    fn bundled_indents_queries_exist_and_compile() {
        for lang in ["rust", "lua"] {
            let source = indents_query(lang).unwrap();
            CompiledQuery::new(lang, source).unwrap();
        }
        // The TS-6 grammars ship no indents query (TS6-5): markdown/json
        // indentation flows through the no-language fallback, and the Option
        // registry already models the absence.
        for lang in ["markdown", "toml", "json", "cobol"] {
            assert!(indents_query(lang).is_none());
        }
    }

    #[test]
    fn rust_indents_capture_begin_branch_and_ignore() {
        let (buf, syntax) = rust_buffer("fn main() {\n    let s = \"a\";\n}\n");
        let query = CompiledQuery::new("rust", indents_query("rust").unwrap()).unwrap();
        let caps = syntax.captures(&query, &buf, None).unwrap();
        assert!(
            caps.iter()
                .any(|c| c.name == "indent.begin" && c.kind == "block" && c.start == 10),
            "missing block begin: {caps:?}"
        );
        assert!(
            caps.iter()
                .any(|c| c.name == "indent.branch" && c.kind == "}"),
            "missing closing-brace branch: {caps:?}"
        );
        assert!(
            caps.iter()
                .any(|c| c.name == "indent.ignore" && c.kind == "string_literal"),
            "missing string ignore: {caps:?}"
        );
    }

    #[test]
    fn error_nodes_are_indent_begins() {
        // Unclosed constructs parse as a flat ERROR; the indents query must
        // capture it so typing inside one still indents (IN-7).
        let (buf, syntax) = rust_buffer("fn main() {\nlet x = 1;\n");
        let query = CompiledQuery::new("rust", indents_query("rust").unwrap()).unwrap();
        let caps = syntax.captures(&query, &buf, None).unwrap();
        assert!(
            caps.iter()
                .any(|c| c.name == "indent.begin" && c.kind == "ERROR"),
            "ERROR node not captured: {caps:?}"
        );
    }

    #[test]
    fn lua_indents_capture_keyword_blocks() {
        let mut buf = Buffer::from("if x then\n  f()\nend\n");
        let syntax = Syntax::new("lua", &mut buf).unwrap();
        let query = CompiledQuery::new("lua", indents_query("lua").unwrap()).unwrap();
        let caps = syntax.captures(&query, &buf, None).unwrap();
        assert!(
            caps.iter()
                .any(|c| c.name == "indent.begin" && c.kind == "if_statement"),
            "missing if begin: {caps:?}"
        );
        assert!(
            caps.iter()
                .any(|c| c.name == "indent.branch" && c.kind == "end" && c.start == 16),
            "missing end branch: {caps:?}"
        );
    }

    // ── TS-4: path-based node navigation ─────────────────────────────────

    #[test]
    fn path_at_round_trips_through_node_at_path() {
        let (_buf, syntax) = rust_buffer("fn main() { let x = 1; }\n");
        let path = syntax.path_at(16, 17).unwrap(); // inside `x`
        let node = syntax.node_at_path(&path).unwrap();
        assert_eq!(node.kind, "identifier");
        assert_eq!(node, syntax.node_at(16, 17).unwrap());
        // The root is the empty path.
        assert_eq!(syntax.node_at_path(&[]).unwrap().kind, "source_file");
    }

    #[test]
    fn parent_path_climbs_named_ancestors_to_the_root() {
        let (_buf, syntax) = rust_buffer("fn main() { let x = 1; }\n");
        let mut path = syntax.path_at(16, 17).unwrap();
        let mut kinds = Vec::new();
        loop {
            kinds.push(syntax.node_at_path(&path).unwrap().kind);
            match syntax.parent_path(&path) {
                Some(p) => path = p,
                None => break,
            }
        }
        // Must match the TS-1 ancestor chain exactly.
        let expected: Vec<&str> = syntax.ancestors_at(16, 17).iter().map(|n| n.kind).collect();
        assert_eq!(kinds, expected);
    }

    #[test]
    fn named_children_and_siblings_walk_in_order() {
        let (_buf, syntax) = rust_buffer("fn a() {}\nfn b() {}\nfn c() {}\n");
        let children = syntax.named_child_indices(&[]).unwrap();
        assert_eq!(children.len(), 3);

        let first = vec![children[0]];
        let second = syntax.sibling_path(&first, true).unwrap();
        let third = syntax.sibling_path(&second, true).unwrap();
        assert_eq!(syntax.sibling_path(&third, true), None);
        assert_eq!(syntax.sibling_path(&second, false).unwrap(), first);
        assert_eq!(syntax.sibling_path(&[], true), None, "root has no siblings");

        for path in [&first, &second, &third] {
            assert_eq!(syntax.node_at_path(path).unwrap().kind, "function_item");
        }
    }

    #[test]
    fn field_path_finds_grammar_fields() {
        let (buf, syntax) = rust_buffer("fn main() { let x = 1; }\n");
        let func = syntax.path_at(0, 12).unwrap();
        assert_eq!(syntax.node_at_path(&func).unwrap().kind, "function_item");
        let name = syntax.field_path(&func, "name").unwrap();
        let info = syntax.node_at_path(&name).unwrap();
        assert_eq!(&buf.text()[info.start..info.end], "main");
        let body = syntax.field_path(&func, "body").unwrap();
        assert_eq!(syntax.node_at_path(&body).unwrap().kind, "block");
        assert_eq!(syntax.field_path(&func, "no_such_field"), None);
    }

    #[test]
    fn each_attach_mints_a_distinct_epoch() {
        let mut buf = Buffer::from("fn main() {}\n");
        let first = Syntax::new("rust", &mut buf).unwrap().epoch();
        let second = Syntax::new("rust", &mut buf).unwrap().epoch();
        assert_ne!(first, second);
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

    // ── Background parse (docs/async-loop.md AL1-6/7) ────────────────────

    #[test]
    fn parse_snapshot_matches_an_inline_attach_parse() {
        let mut buf = Buffer::from("fn main() { let x = 1; }\n");
        let snapshot = buf.snapshot_store();
        let (_parser, tree) = parse_snapshot("rust", snapshot.as_ref()).unwrap();
        let syntax = Syntax::new("rust", &mut buf).unwrap();
        assert_eq!(tree.root_node().to_sexp(), syntax.root_sexp());
    }

    #[test]
    fn parse_snapshot_unknown_language_is_an_error() {
        let buf = Buffer::from("");
        let snapshot = buf.snapshot_store();
        assert!(matches!(
            parse_snapshot("cobol", snapshot.as_ref()),
            Err(Error::UnknownLanguage(_))
        ));
    }

    #[test]
    fn from_background_then_catch_up_matches_a_fresh_parse_after_edits() {
        let mut buf = Buffer::from("fn main() {}\n");
        let snapshot = buf.snapshot_store();
        let (parser, tree) = parse_snapshot("rust", snapshot.as_ref()).unwrap();
        let mut syntax = Syntax::from_background("rust", parser, tree, buf.version());

        buf.insert(11, "let x = 1;").unwrap();
        assert_eq!(syntax.catch_up(&mut buf), CatchUp::Done);
        assert_eq!(syntax.version(), buf.version());
        assert_matches_fresh(&buf, &syntax);
    }

    #[test]
    fn catch_up_when_versions_match_does_not_drain_the_log() {
        let mut buf = Buffer::from("fn main() {}\n");
        buf.insert(11, "//x").unwrap();
        let snapshot = buf.snapshot_store();
        let (parser, tree) = parse_snapshot("rust", snapshot.as_ref()).unwrap();
        // Stamped to the buffer's current version without ever draining the
        // log: a version-equal catch_up must leave it for the next drain.
        let mut syntax = Syntax::from_background("rust", parser, tree, buf.version());

        assert_eq!(syntax.catch_up(&mut buf), CatchUp::Done);
        assert!(matches!(
            buf.take_syntax_edits(),
            SyntaxDrain::Edits(edits) if edits.len() == 1
        ));
    }

    #[test]
    fn catch_up_overflow_leaves_the_tree_and_version_stale() {
        let mut buf = Buffer::from("fn main() {}\n");
        let snapshot = buf.snapshot_store();
        let (parser, tree) = parse_snapshot("rust", snapshot.as_ref()).unwrap();
        let mut syntax = Syntax::from_background("rust", parser, tree, buf.version());
        let stale_version = syntax.version();

        for _ in 0..600 {
            buf.insert(0, "//c\n").unwrap();
        }
        assert_eq!(syntax.catch_up(&mut buf), CatchUp::Overflowed);
        assert_eq!(syntax.version(), stale_version);
    }
}
