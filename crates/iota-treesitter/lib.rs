//! Tree-sitter integration: one syntax tree per buffer, updated
//! incrementally from the buffer's syntax-edit log (docs/treesitter.org).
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
    InputEdit, Language, Parser, Point, Query, QueryCursor, Range, StreamingIterator as _,
    TextProvider, Tree,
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
    #[error("injection ranges rejected by tree-sitter")]
    IncludedRanges,
}

/// The compiled-in grammar registry (docs/treesitter.org §2).
pub fn language(name: &str) -> Option<Language> {
    match name {
        "rust" => Some(tree_sitter_rust::LANGUAGE.into()),
        "lua" => Some(tree_sitter_lua::LANGUAGE.into()),
        // tree-sitter-md splits block and inline grammars; the block grammar
        // is the one that stands alone. The inline grammar is an injection
        // layer (emphasis, code spans, links over paragraph interiors) the
        // block grammar injects — registry-internal, reachable by name but not
        // by extension/mode (TS7-7).
        "markdown" => Some(tree_sitter_md::LANGUAGE.into()),
        "markdown_inline" => Some(tree_sitter_md::INLINE_LANGUAGE.into()),
        "toml" => Some(tree_sitter_toml_ng::LANGUAGE.into()),
        "json" => Some(tree_sitter_json::LANGUAGE.into()),
        _ => None,
    }
}

/// The bundled highlights query for a compiled-in language. Queries ride the
/// grammar registry so a grammar/query version mismatch is a build error, not
/// a runtime condition (docs/treesitter.org §10). `None` for unknown languages
/// or languages that ship no highlights query — feature-testable, not an
/// error.
pub fn highlights_query(name: &str) -> Option<&'static str> {
    match name {
        "rust" => Some(tree_sitter_rust::HIGHLIGHTS_QUERY),
        "lua" => Some(tree_sitter_lua::HIGHLIGHTS_QUERY),
        // The block query covers headings, fences, and lists; the inline
        // query (emphasis, code spans, links) styles the injected inline layer
        // TS-7 spawns over paragraph interiors.
        "markdown" => Some(tree_sitter_md::HIGHLIGHT_QUERY_BLOCK),
        "markdown_inline" => Some(tree_sitter_md::HIGHLIGHT_QUERY_INLINE),
        "toml" => Some(tree_sitter_toml_ng::HIGHLIGHTS_QUERY),
        "json" => Some(tree_sitter_json::HIGHLIGHTS_QUERY),
        _ => None,
    }
}

/// The bundled injections query for a compiled-in language (docs/treesitter.org
/// §11, TS7-2/3). Only languages that inject register one; the registry is the
/// depth bound (TS7-3): v1 registers `markdown` (fenced code, front-matter,
/// the inline layer) and `markdown_inline` (html/latex — grammars we lack, so
/// discovery from the inline layer terminates naturally). `None` for every
/// other language, which is what stops the layer forest from recursing.
pub fn injections_query(name: &str) -> Option<&'static str> {
    match name {
        "markdown" => Some(tree_sitter_md::INJECTION_QUERY_BLOCK),
        "markdown_inline" => Some(tree_sitter_md::INJECTION_QUERY_INLINE),
        _ => None,
    }
}

/// The bundled indents query for a compiled-in language (docs/treesitter.org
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
    /// (docs/treesitter.org §6, HL-3).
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

/// Compile-once cache keyed by (language, source) — docs/treesitter.org §5.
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
/// highlight layer's invalidation feed (docs/treesitter.org §6, HL-2). Edit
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

/// The result of [`Syntax::catch_up`] (`docs/async-loop.org` AL1-7's install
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
/// no longer exists (docs/treesitter.org §4).
pub struct Syntax {
    name: String,
    parser: Parser,
    tree: Tree,
    version: u64,
    epoch: u64,
    changed: Vec<(usize, usize)>,
    changed_all: bool,
    /// The root language's compiled injections query, or `None` when it
    /// injects nothing (TS7-2). Compiled once at attach, reused every sync.
    injections: Option<Query>,
    /// The injection forest (TS7-1): one [`Layer`] per injected *language*,
    /// each holding all its regions on one tree. Buffer-global offsets, so a
    /// consumer still sees a single handle over the buffer.
    layers: Vec<Layer>,
}

impl std::fmt::Debug for Syntax {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Syntax")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("layers", &self.layers.len())
            .finish_non_exhaustive()
    }
}

/// One injected region: a buffer-global byte range and the small tree parsed
/// for that range alone. Per-region trees — not one tree over the whole range
/// set — because a multi-range `set_included_ranges` reparse is O(document)
/// for grammars whose incremental reuse fails when the included ranges shift
/// (measured 2026-07-10: `markdown_inline` over ~1400 paragraph ranges reparses
/// the whole document on any keystroke, a pure shift as costly as a content
/// edit). A per-region tree reparses only the edited region (docs §11.1
/// as-built).
struct Region {
    range: Range,
    tree: Tree,
}

/// One injected-language layer of the forest (TS7-1): every [`Region`] of a
/// single injected language, buffer-global offsets. The root tree is
/// unaffected. A layer whose language itself injects (only `markdown_inline`
/// in v1) carries its own compiled injections query so the one-level-down
/// fan-out (TS7-3) needs no re-compile.
pub struct Layer {
    name: String,
    parser: Parser,
    regions: Vec<Region>,
    /// Flat range mirror of `regions` (start-byte sorted), so [`ranges`](Self::ranges)
    /// can lend a slice and callers can byte-intersect without touching trees.
    ranges: Vec<Range>,
    injections: Option<Query>,
    /// Edit-driven region reparses since attach (create does not count). The
    /// pin that a prose edit leaves the fence layer's regions untouched.
    #[cfg(test)]
    region_reparses: usize,
}

impl std::fmt::Debug for Layer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Layer")
            .field("name", &self.name)
            .field("ranges", &self.ranges.len())
            .finish_non_exhaustive()
    }
}

impl Layer {
    /// The injected language this layer parses.
    pub fn language(&self) -> &str {
        &self.name
    }

    /// The buffer-global byte ranges this layer covers, sorted by start.
    pub fn ranges(&self) -> &[Range] {
        &self.ranges
    }

    /// Captures over this layer's regions — the layer counterpart of
    /// [`Syntax::captures`]. Runs `query` over each region tree intersecting
    /// `range` (all regions when `None`) and merges the results in start-byte
    /// order. `query` must be compiled for the layer's language; a mismatch is
    /// a [`Error::QueryLanguageMismatch`].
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
        let clamp = range.map(|(a, b)| (a.min(b), a.max(b)));
        let mut out = Vec::new();
        for region in &self.regions {
            if let Some((lo, hi)) = clamp
                && (region.range.start_byte >= hi || region.range.end_byte <= lo)
            {
                continue;
            }
            out.extend(run_captures(
                &region.tree,
                query,
                &self.name,
                buffer,
                range,
            )?);
        }
        out.sort_by_key(|capture| capture.start);
        Ok(out)
    }

    /// Fresh layer over `ranges`: a parser bound to `grammar`, one small tree
    /// per region (each restricted to its own range, parsed from scratch).
    fn create(
        name: &str,
        grammar: &Language,
        mut ranges: Vec<Range>,
        buffer: &Buffer,
    ) -> Result<Layer, Error> {
        ranges.sort_by_key(|range| range.start_byte);
        let mut parser = Parser::new();
        parser.set_language(grammar)?;
        let mut regions = Vec::with_capacity(ranges.len());
        for &range in &ranges {
            let tree = parse_region(&mut parser, range, buffer)?;
            regions.push(Region { range, tree });
        }
        Ok(Layer {
            name: name.to_owned(),
            parser,
            regions,
            ranges,
            injections: compile_injections(name, grammar),
            #[cfg(test)]
            region_reparses: 0,
        })
    }

    /// Rebuild the flat `ranges` mirror after `regions` changed.
    fn sync_ranges(&mut self) {
        self.ranges = self.regions.iter().map(|region| region.range).collect();
    }

    #[cfg(test)]
    fn region_sexps(&self) -> Vec<String> {
        self.regions
            .iter()
            .map(|region| region.tree.root_node().to_sexp())
            .collect()
    }

    #[cfg(test)]
    fn region_reparses(&self) -> usize {
        self.region_reparses
    }

    #[cfg(test)]
    fn node_at(&self, start: usize, end: usize) -> Option<NodeInfo> {
        self.regions
            .iter()
            .find(|region| region.range.start_byte <= start && end <= region.range.end_byte)
            .and_then(|region| {
                region
                    .tree
                    .root_node()
                    .named_descendant_for_byte_range(start, end)
            })
            .map(info)
    }

    #[cfg(test)]
    fn ancestors_at(&self, start: usize, end: usize) -> Vec<NodeInfo> {
        let mut chain = Vec::new();
        if let Some(region) = self
            .regions
            .iter()
            .find(|region| region.range.start_byte <= start && end <= region.range.end_byte)
        {
            let mut node = region
                .tree
                .root_node()
                .named_descendant_for_byte_range(start, end);
            while let Some(n) = node {
                chain.push(info(n));
                node = n.parent().filter(|parent| parent.is_named());
            }
        }
        chain
    }
}

/// Parse one injected region into its own tree: an unseeded parse restricted to
/// `range`'s buffer-global offsets. Regions are small, so a fresh parse (29 µs
/// measured for a paragraph) beats seeding, and a fresh parse cannot inherit a
/// stale seed across a membership change (TS7-4 as-built).
fn parse_region(parser: &mut Parser, range: Range, buffer: &Buffer) -> Result<Tree, Error> {
    parser
        .set_included_ranges(&[range])
        .map_err(|_| Error::IncludedRanges)?;
    parse(parser, buffer, None)
}

/// Compile a language's bundled injections query, if it registers one. A
/// bundled query is build-verified to compile (§10), so a compile failure
/// silently disables injections for that language rather than aborting attach.
fn compile_injections(name: &str, grammar: &Language) -> Option<Query> {
    injections_query(name).and_then(|source| Query::new(grammar, source).ok())
}

/// The row spans of a range set — a range's start/end `Point` rows, the
/// invalidation feed's unit (docs/treesitter.org §6, HL-2).
fn range_rows(ranges: &[Range]) -> Vec<(usize, usize)> {
    ranges
        .iter()
        .map(|r| (r.start_point.row, r.end_point.row))
        .collect()
}

/// The byte window scoped injection discovery runs over for one incremental
/// sync: the union bounds of the root's structural `changed` ranges and the
/// edits' own new spans (both post-edit). Every injection whose membership
/// could have moved is inside it; untouched regions are only shifted (docs
/// §11.1 as-built).
fn injection_window(changed: &[Range], edits: &[SyntaxEdit]) -> (usize, usize) {
    let mut lo = usize::MAX;
    let mut hi = 0;
    for range in changed {
        lo = lo.min(range.start_byte);
        hi = hi.max(range.end_byte);
    }
    for edit in edits {
        lo = lo.min(edit.start_byte);
        hi = hi.max(edit.new_end_byte);
    }
    if lo > hi { (0, 0) } else { (lo, hi) }
}

/// Arithmetic-shift a range through the edit batch — the position update for a
/// region the edit only moved. Pure delta arithmetic, no store queries: the
/// per-keystroke path shifts thousands of regions, so even O(log n) rope
/// lookups per region would dominate. A boundary landing inside a deleted span
/// clamps to the edit's new end; such a region is edit-touching and gets
/// reparsed, not reused.
fn shift_range(range: Range, edits: &[SyntaxEdit]) -> Range {
    let (start_byte, start_point) = shift_position(range.start_byte, range.start_point, edits);
    let (end_byte, end_point) = shift_position(range.end_byte, range.end_point, edits);
    Range {
        start_byte,
        end_byte,
        start_point,
        end_point,
    }
}

/// Carry one (byte, point) position through the edit batch — the same delta
/// logic `Tree::edit` applies to node positions. Edits arrive in application
/// order, each in the frame left by its predecessors (the same replay the root
/// tree sees). A position past the edit shifts by the edit's byte/row delta; a
/// position on the old end's row also rebases its column onto the new end.
fn shift_position(mut byte: usize, mut at: Point, edits: &[SyntaxEdit]) -> (usize, Point) {
    for edit in edits {
        if byte >= edit.old_end_byte {
            byte = byte - edit.old_end_byte + edit.new_end_byte;
            if at.row == edit.old_end_point.row {
                at.column = at.column - edit.old_end_point.col + edit.new_end_point.col;
                at.row = edit.new_end_point.row;
            } else {
                at.row = at.row - edit.old_end_point.row + edit.new_end_point.row;
            }
        } else if byte > edit.start_byte {
            byte = edit.new_end_byte;
            at = point(edit.new_end_point);
        }
    }
    (byte, at)
}

/// Injected languages and their content ranges, discovery order preserved and
/// per-language ranges accumulated — the target the layer set reconciles to.
#[derive(Default)]
struct TargetLanguages {
    order: Vec<String>,
    ranges: HashMap<String, Vec<Range>>,
}

impl TargetLanguages {
    fn add(&mut self, language: String, range: Range) {
        if let Some(ranges) = self.ranges.get_mut(&language) {
            ranges.push(range);
        } else {
            self.order.push(language.clone());
            self.ranges.insert(language, vec![range]);
        }
    }
}

/// Run an injections query over `tree`, feeding each match's `(language,
/// content range)` into `targets` (TS7-2). When `range` is `Some`, discovery
/// is scoped to injections intersecting that byte window (the incremental sync
/// path); `None` runs the whole tree (attach / overflow / catch-up). The
/// language is the static `#set! injection.language` value when present, else
/// the `@injection.language` node's lowercased text (fence info strings); the
/// content is the `@injection.content` node's range. Empty content is skipped.
fn discover_into(
    targets: &mut TargetLanguages,
    query: &Query,
    tree: &Tree,
    buffer: &Buffer,
    range: Option<(usize, usize)>,
) {
    let content_index = query.capture_index_for_name("injection.content");
    let language_index = query.capture_index_for_name("injection.language");
    let mut cursor = QueryCursor::new();
    if let Some((lo, hi)) = range {
        cursor.set_byte_range(lo..hi);
    }
    let mut matches = cursor.matches(query, tree.root_node(), ChunkText(buffer));
    while let Some(matched) = matches.next() {
        let mut language = query
            .property_settings(matched.pattern_index)
            .iter()
            .find(|property| &*property.key == "injection.language")
            .and_then(|property| property.value.as_ref().map(|value| value.to_string()));
        let mut content: Option<Range> = None;
        for capture in matched.captures {
            if content_index == Some(capture.index) {
                content = Some(capture.node.range());
            } else if language_index == Some(capture.index)
                && language.is_none()
                && let Ok(text) = buffer.slice(capture.node.start_byte(), capture.node.end_byte())
            {
                let name = text.trim().to_lowercase();
                if !name.is_empty() {
                    language = Some(name);
                }
            }
        }
        if let (Some(language), Some(range)) = (language, content)
            && range.end_byte > range.start_byte
        {
            targets.add(language, range);
        }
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
        let mut syntax = Self {
            name: name.to_owned(),
            parser,
            tree,
            version: buffer.version(),
            epoch: NEXT_EPOCH.fetch_add(1, Ordering::Relaxed),
            changed: Vec::new(),
            changed_all: false,
            injections: compile_injections(name, &lang),
            layers: Vec::new(),
        };
        syntax.reconcile_layers(buffer, &[], None);
        Ok(syntax)
    }

    /// Assemble a [`Syntax`] from a completed background parse
    /// (`docs/async-loop.org` AL1-6/7): a fresh epoch, and `changed_all =
    /// true` since the consumer full-repaints on attach regardless — there
    /// is no prior render to compute incremental damage against, so
    /// per-range bookkeeping here would be pointless.
    pub fn from_background(name: &str, parser: Parser, tree: Tree, version: u64) -> Syntax {
        let injections = language(name).and_then(|lang| compile_injections(name, &lang));
        Syntax {
            name: name.to_owned(),
            parser,
            tree,
            version,
            epoch: NEXT_EPOCH.fetch_add(1, Ordering::Relaxed),
            changed: Vec::new(),
            changed_all: true,
            injections,
            // Discovered by `catch_up`, which owns the buffer needed to parse
            // them; the background root parse produced no layers of its own.
            layers: Vec::new(),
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
                // The root's structural diff both feeds line invalidation and
                // bounds the injection-discovery window for this sync.
                let changed: Vec<Range> = self.tree.changed_ranges(&new).collect();
                if !self.changed_all {
                    for range in &changed {
                        self.changed
                            .push((range.start_point.row, range.end_point.row));
                    }
                    if self.changed.len() > CHANGED_RANGE_CAP {
                        self.changed.clear();
                        self.changed_all = true;
                    }
                }
                self.tree = new;
                // Reconcile the forest scoped to the changed window (TS7-4): the
                // root reparse just happened, so injections may have moved,
                // appeared, or vanished within it; regions outside only shift.
                let window = injection_window(&changed, &edits);
                self.reconcile_layers(buffer, &edits, Some(window));
            }
            SyntaxDrain::Overflowed => {
                self.tree = parse(&mut self.parser, buffer, None)?;
                self.changed.clear();
                self.changed_all = true;
                // Layer trees reflected the pre-overflow text with no edits
                // replayed; rebuild the forest from scratch alongside the root.
                self.layers.clear();
                self.reconcile_layers(buffer, &[], None);
            }
        }
        // Rows end at LF alone. In a text with a lone CR they number other
        // lines than the ones the consumer paints, so no range is reportable.
        if !buffer.store().rows_are_lines() {
            self.changed.clear();
            self.changed_all = true;
        }
        self.version = buffer.version();
        Ok(())
    }

    /// Bring a background-assembled tree (`docs/async-loop.org` AL1-7's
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
            // The background root parse produced no layers; discover them now
            // without draining the log (nothing here consumes it — a
            // version-equal caller reconciles only the forest).
            self.reconcile_layers(buffer, &[], None);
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
        // Layers start empty here (from a background root parse), so this is
        // fresh whole-tree discovery; `changed_all` suppresses the row folding.
        self.reconcile_layers(buffer, &edits, None);
        self.version = buffer.version();
        CatchUp::Done
    }

    /// Drain the lines whose syntactic structure changed since the last
    /// drain. Ranges accumulated across multiple syncs stay valid to merge
    /// with render damage: line-shifting edits are structural and carry
    /// open-tail damage of their own (docs/treesitter.org §6, HL-2).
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
        run_captures(&self.tree, query, &self.name, buffer, range)
    }

    /// The injection forest (TS7-1): one layer per injected language, in
    /// discovery order. Empty when the root injects nothing. Consumers merge
    /// each layer's captures after the root's (TS7-6).
    pub fn layers(&self) -> &[Layer] {
        &self.layers
    }

    /// Reconcile the injection forest after a root reparse (TS7-2/4). `window`
    /// is the byte span the root's edits could have moved injection membership
    /// within (`None` for a whole-tree rediscovery — attach / overflow /
    /// catch-up). Called from every path that (re)parses the root, so the
    /// forest never lags the tree it was injected from.
    ///
    /// The incremental path (`Some`) is the keystroke hot path: it runs the
    /// injections query only over `window`, arithmetic-shifts every untouched
    /// region, and reparses only the regions the edit actually reached — never
    /// the whole document (docs §11.1 as-built). The full path re-discovers the
    /// whole tree and rebuilds every layer from scratch. Layer fan-out one level
    /// down (TS7-3) is bounded by the registry: in v1 only `markdown` and
    /// `markdown_inline` inject, and the inline layer's targets (html/latex)
    /// have no grammar, so the forest is flat in practice.
    fn reconcile_layers(
        &mut self,
        buffer: &Buffer,
        edits: &[SyntaxEdit],
        window: Option<(usize, usize)>,
    ) {
        // Nothing injects and nothing to retire: the common non-markdown case.
        if self.injections.is_none() && self.layers.is_empty() {
            return;
        }

        let fold = match window {
            Some(win) => self.reconcile_window(buffer, edits, win),
            None => self.rediscover_all(buffer),
        };

        if !self.changed_all {
            self.changed.extend(fold);
            if self.changed.len() > CHANGED_RANGE_CAP {
                self.changed.clear();
                self.changed_all = true;
            }
        }
    }

    /// Whole-tree forest rebuild (attach / overflow / catch-up): discover every
    /// injection and build each layer's regions from scratch. Returns the rows
    /// to fold into invalidation (all covered rows — the consumer full-repaints
    /// on these events anyway).
    fn rediscover_all(&mut self, buffer: &Buffer) -> Vec<(usize, usize)> {
        let mut targets = TargetLanguages::default();
        if let Some(query) = &self.injections {
            discover_into(&mut targets, query, &self.tree, buffer, None);
        }
        let mut built: Vec<Layer> = Vec::new();
        let mut fold: Vec<(usize, usize)> = Vec::new();
        let mut index = 0;
        // `discover_into` may append to `targets.order` as layers parse, so
        // re-read the length each iteration rather than snapshotting it.
        while index < targets.order.len() {
            let language_name = targets.order[index].clone();
            index += 1;
            let Some(ranges) = targets.ranges.remove(&language_name) else {
                continue;
            };
            let Some(grammar) = language(&language_name) else {
                // Unknown injected language (```brainfuck, html/yaml/latex):
                // skip silently (TS7-2), leaving the region root-styled.
                continue;
            };
            if let Ok(layer) = Layer::create(&language_name, &grammar, ranges, buffer) {
                fold.extend(range_rows(&layer.ranges));
                // One level down (TS7-3), over each of this layer's fresh region
                // trees; the registry (only `markdown_inline` here) terminates it.
                if let Some(query) = &layer.injections {
                    for region in &layer.regions {
                        discover_into(&mut targets, query, &region.tree, buffer, None);
                    }
                }
                built.push(layer);
            }
        }
        self.layers = built;
        fold
    }

    /// Incremental forest reconcile scoped to the edit's changed `window`
    /// (post-edit byte coordinates). Regions outside the window only shift;
    /// membership changes and content reparses happen only inside it, so a
    /// keystroke costs work proportional to the edit, not the document.
    fn reconcile_window(
        &mut self,
        buffer: &Buffer,
        edits: &[SyntaxEdit],
        window: (usize, usize),
    ) -> Vec<(usize, usize)> {
        let (lo, hi) = window;
        let mut old = std::mem::take(&mut self.layers);

        // Scoped discovery: only injections intersecting the window.
        let mut targets = TargetLanguages::default();
        if let Some(query) = &self.injections {
            discover_into(&mut targets, query, &self.tree, buffer, Some(window));
        }

        // Process every existing layer (to keep its out-of-window regions) and
        // every newly discovered language, in a stable order; fan-out appends.
        let mut order: Vec<String> = old.iter().map(|layer| layer.name.clone()).collect();
        for language_name in &targets.order {
            if !order.contains(language_name) {
                order.push(language_name.clone());
            }
        }
        let mut built: Vec<Layer> = Vec::new();
        let mut fold: Vec<(usize, usize)> = Vec::new();
        let mut index = 0;
        while index < order.len() {
            let language_name = order[index].clone();
            index += 1;
            let window_ranges = targets.ranges.remove(&language_name).unwrap_or_default();
            let existing = old
                .iter()
                .position(|layer| layer.name == language_name)
                .map(|position| old.remove(position));

            let built_layer = match existing {
                Some(layer) => {
                    Self::update_window(layer, window_ranges, window, edits, buffer, &mut fold)
                }
                None => {
                    // A newly injected language: it just appeared, so every range
                    // is in-window. Unknown language → skip silently (TS7-2).
                    if window_ranges.is_empty() {
                        None
                    } else if let Some(grammar) = language(&language_name) {
                        Layer::create(&language_name, &grammar, window_ranges, buffer)
                            .ok()
                            .inspect(|layer| fold.extend(range_rows(&layer.ranges)))
                    } else {
                        None
                    }
                }
            };

            if let Some(layer) = built_layer {
                // One level down (TS7-3), scoped like the root discovery to the
                // in-window region trees so nested injections are rediscovered
                // only where the edit reached.
                if let Some(query) = &layer.injections {
                    for region in &layer.regions {
                        if region.range.start_byte < hi && region.range.end_byte > lo {
                            discover_into(&mut targets, query, &region.tree, buffer, Some(window));
                        }
                    }
                    for language_name in &targets.order {
                        if !order.contains(language_name) {
                            order.push(language_name.clone());
                        }
                    }
                }
                built.push(layer);
            }
        }
        self.layers = built;
        fold
    }

    /// Reconcile one surviving layer's regions against the window's freshly
    /// discovered ranges. Every region an edit *touched* (pre-edit overlap) is
    /// dirty — dropped and left for discovery to rebuild, since a deletion can
    /// collapse a range to the window boundary where geometry alone can't tell
    /// it apart from a stable neighbour. Untouched regions shift; those outside
    /// the window are kept as-is, those inside are matched against discovery
    /// (positional match, no content edit → reuse the shifted tree; otherwise
    /// reparse just that region). Dropped/reparsed regions' rows fold into
    /// invalidation. `None` when the layer emptied.
    fn update_window(
        mut layer: Layer,
        window_ranges: Vec<Range>,
        window: (usize, usize),
        edits: &[SyntaxEdit],
        buffer: &Buffer,
        fold: &mut Vec<(usize, usize)>,
    ) -> Option<Layer> {
        let (lo, hi) = window;
        let first_edit = edits.iter().map(|edit| edit.start_byte).min().unwrap_or(0);
        let mut kept: Vec<Region> = Vec::new();
        let mut reusable: Vec<Region> = Vec::new();
        for mut region in std::mem::take(&mut layer.regions) {
            let touched = edits.iter().any(|edit| {
                edit.start_byte < region.range.end_byte
                    && edit.old_end_byte > region.range.start_byte
            });
            if touched {
                // Dirty: its content or extent changed. Drop it; discovery
                // rebuilds whatever still exists. Invalidate its shifted rows.
                let shifted = shift_range(region.range, edits);
                fold.push((shifted.start_point.row, shifted.end_point.row));
                continue;
            }
            // Untouched: only moved. Shift it to post-edit coordinates.
            if region.range.end_byte > first_edit {
                for edit in edits {
                    region.tree.edit(&input_edit(edit));
                }
                region.range = shift_range(region.range, edits);
            }
            if region.range.end_byte <= lo || region.range.start_byte >= hi {
                kept.push(region);
            } else {
                reusable.push(region);
            }
        }

        let overlaps = |range: &Range, wr: &Range| {
            range.start_byte < wr.end_byte && range.end_byte > wr.start_byte
        };
        let mut result = kept;
        for wr in window_ranges {
            let same = |region: &Region| {
                region.range.start_byte == wr.start_byte && region.range.end_byte == wr.end_byte
            };
            // A kept out-of-window region discovery also returned at the window
            // boundary (set_byte_range includes boundary-touching nodes): already
            // present, do not duplicate it.
            if result.iter().any(same) {
                continue;
            }
            // Discovery is authoritative over the bytes it covers: an untouched
            // region overlapping this range is a stale extent an out-of-window
            // edit reshaped (a fence left unclosed grows its content past the
            // edit) — drop it and let this range stand.
            result.retain(|region| !overlaps(&region.range, &wr));
            // Reuse a shifted in-window region only when it matches position:
            // an untouched region that discovery re-found unchanged.
            if let Some(position) = reusable.iter().position(same) {
                result.push(reusable.swap_remove(position));
                continue;
            }
            if let Ok(tree) = parse_region(&mut layer.parser, wr, buffer) {
                fold.push((wr.start_point.row, wr.end_point.row));
                #[cfg(test)]
                {
                    layer.region_reparses += 1;
                }
                result.push(Region { range: wr, tree });
            }
        }
        // Any untouched in-window region discovery did not re-find is kept, so
        // scoped discovery clipping a boundary node never unstyles live text —
        // unless a discovered range already supersedes it.
        reusable.retain(|region| {
            !result
                .iter()
                .any(|kept| overlaps(&kept.range, &region.range))
        });
        result.append(&mut reusable);
        result.sort_by_key(|region| region.range.start_byte);
        layer.regions = result;
        layer.sync_ranges();
        if layer.regions.is_empty() {
            None
        } else {
            Some(layer)
        }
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

/// Run `query` over `tree`, returning every capture whose node intersects
/// `range` (whole tree when `None`), start-byte ordered. Shared by the root
/// ([`Syntax::captures`]) and each injected [`Layer::captures`]; `self_lang`
/// is the tree's language, checked against the query's. Text predicates read
/// `buffer` through its chunk iterator.
fn run_captures<'q>(
    tree: &Tree,
    query: &'q CompiledQuery,
    self_lang: &str,
    buffer: &Buffer,
    range: Option<(usize, usize)>,
) -> Result<Vec<Capture<'q>>, Error> {
    if query.language != self_lang {
        return Err(Error::QueryLanguageMismatch {
            query: query.language.clone(),
            syntax: self_lang.to_owned(),
        });
    }
    let mut cursor = QueryCursor::new();
    if let Some((a, b)) = range {
        cursor.set_byte_range(a.min(b)..a.max(b));
    }
    let names = query.query.capture_names();
    let mut out = Vec::new();
    let mut captures = cursor.captures(&query.query, tree.root_node(), ChunkText(buffer));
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
/// snapshot (background parsing, `docs/async-loop.org` AL1-6) — one streaming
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
/// scheduler task calls (`docs/async-loop.org` AL1-6). Touches no [`Buffer`],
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
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Every compiled-in grammar, including the registry-internal
    /// `markdown_inline` injection grammar (TS7-2): it has a highlights query
    /// but no indents query, and the iterating tests below stay honest about
    /// that. It has no extension/mode — reachable only by name (TS7-7).
    const BUNDLED_LANGUAGES: [&str; 6] =
        ["rust", "lua", "markdown", "markdown_inline", "toml", "json"];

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
            // markdown_inline: the injection layer's emphasis/strong/link
            // vocabulary the Lua policy styles (TS-7). `punctuation.delimiter`
            // and `string.escape` ride the dotted fallback, so they are not
            // pinned here — only the exact names `capture_groups` targets.
            (
                "markdown_inline",
                &[
                    "text.emphasis",
                    "text.strong",
                    "text.literal",
                    "text.uri",
                    "text.reference",
                ],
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
        // The TS-6 grammars and the inline injection grammar ship no indents
        // query (TS6-5, TS7): markdown/json indentation flows through the
        // no-language fallback, and the Option registry models the absence.
        for lang in ["markdown", "markdown_inline", "toml", "json", "cobol"] {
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

    // ── Background parse (docs/async-loop.org AL1-6/7) ────────────────────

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

    // ── TS-7: injection layers ───────────────────────────────────────────

    fn markdown_buffer(text: &str) -> (Buffer, Syntax) {
        let mut buf = Buffer::from(text);
        let syntax = Syntax::new("markdown", &mut buf).unwrap();
        (buf, syntax)
    }

    fn layer<'a>(syntax: &'a Syntax, name: &str) -> Option<&'a Layer> {
        syntax.layers().iter().find(|l| l.language() == name)
    }

    /// The forest invariant: after edits + sync, every layer's tree must equal
    /// a from-scratch attach's layer of the same language — the incremental
    /// seeded reparse (unchanged fence) and fresh reparse (changed fence) both
    /// have to land on the same tree the grammar would build cold.
    fn assert_layers_match_fresh(buf: &Buffer, syntax: &Syntax) {
        let mut fresh_buf = Buffer::from(buf.text().as_str());
        let fresh = Syntax::new(syntax.language_name(), &mut fresh_buf).unwrap();
        // Per-region sexps in start-byte order: incremental region maintenance
        // (shift + splice + selective reparse) must land the same region set and
        // trees a cold per-region attach would build.
        let got: Vec<(String, Vec<String>)> = syntax
            .layers()
            .iter()
            .map(|l| (l.name.clone(), l.region_sexps()))
            .collect();
        let want: Vec<(String, Vec<String>)> = fresh
            .layers()
            .iter()
            .map(|l| (l.name.clone(), l.region_sexps()))
            .collect();
        assert_eq!(got, want, "incremental layers diverged from a fresh parse");
    }

    #[test]
    fn bundled_injections_queries_exist_and_compile() {
        for lang in ["markdown", "markdown_inline"] {
            let source = injections_query(lang).unwrap();
            CompiledQuery::new(lang, source).unwrap();
        }
        // Only injecting languages register one; this is the depth bound.
        for lang in ["rust", "lua", "toml", "json", "cobol"] {
            assert!(injections_query(lang).is_none());
        }
    }

    #[test]
    fn a_code_fence_spawns_a_language_layer() {
        let (buf, syntax) = markdown_buffer("# Title\n\n```rust\nfn main() {}\n```\n");
        let rust = layer(&syntax, "rust").expect("rust fence should spawn a layer");
        assert_eq!(rust.ranges().len(), 1);
        let range = rust.ranges()[0];
        let content = buf.slice(range.start_byte, range.end_byte).unwrap();
        assert!(
            content.contains("fn main() {}"),
            "fence range should cover the code, got {content:?}"
        );
        // The layer tree, restricted to the fence, parses rust structure.
        let off = buf.text().find("fn main").unwrap();
        assert_eq!(rust.node_at(off, off + 2).unwrap().kind, "function_item");
    }

    #[test]
    fn toml_front_matter_spawns_a_toml_layer() {
        let (buf, syntax) = markdown_buffer("+++\ntitle = \"iota\"\n+++\n\n# Body\n");
        let toml = layer(&syntax, "toml").expect("+++ front matter should inject toml");
        let range = toml.ranges()[0];
        let content = buf.slice(range.start_byte, range.end_byte).unwrap();
        assert!(
            content.contains("title = \"iota\""),
            "front-matter range should cover the toml, got {content:?}"
        );
    }

    #[test]
    fn an_unknown_fence_language_creates_no_layer_and_no_error() {
        let (_buf, syntax) = markdown_buffer("```brainfuck\n+[-]\n```\n");
        assert!(
            layer(&syntax, "brainfuck").is_none(),
            "unknown language must not become a layer"
        );
        // The inline layer is still discovered elsewhere, but nothing errored:
        // an unresolved fence is skipped silently (TS7-2).
        assert!(!syntax.layers().iter().any(|l| l.language() == "brainfuck"));
    }

    #[test]
    fn paragraph_interiors_get_the_inline_layer() {
        let (_buf, syntax) = markdown_buffer("Hello *world* and `code`.\n");
        let inline =
            layer(&syntax, "markdown_inline").expect("prose should inject the inline layer");
        assert!(!inline.ranges().is_empty());
    }

    #[test]
    fn editing_inside_a_fence_updates_its_layer_tree() {
        let (mut buf, mut syntax) = markdown_buffer("```rust\nfn main() {}\n```\n");
        assert!(layer(&syntax, "rust").is_some());

        // Insert a statement inside the braces; the fence content grows, so the
        // range set changes and the layer reparses.
        let at = buf.text().find("{}").unwrap() + 1;
        buf.insert(at, " let x = 1; ").unwrap();
        syntax.sync(&mut buf).unwrap();
        assert_eq!(syntax.version(), buf.version());

        let rust = layer(&syntax, "rust").expect("rust layer survives the edit");
        let off = buf.text().find("let x").unwrap();
        assert!(
            rust.ancestors_at(off, off + 3)
                .iter()
                .any(|n| n.kind == "let_declaration"),
            "layer tree did not pick up the inserted statement"
        );
        assert_layers_match_fresh(&buf, &syntax);
    }

    #[test]
    fn a_length_preserving_fence_edit_seeds_and_matches_fresh() {
        // Replacing `main` with `MAIN` keeps the fence content length, so the
        // range set is unchanged — the plain in-fence keystroke the seeded
        // incremental reparse (TS7-4) must reproduce exactly against a fresh
        // parse. (Range *changes* take the same seeded path; other tests pin
        // those.)
        let (mut buf, mut syntax) = markdown_buffer("```rust\nfn main() {}\n```\n");
        let at = buf.text().find("main").unwrap();
        buf.delete(at, at + 4).unwrap();
        buf.insert(at, "MAIN").unwrap();
        syntax.sync(&mut buf).unwrap();
        let rust = layer(&syntax, "rust").unwrap();
        assert_eq!(rust.ranges().len(), 1);
        assert_layers_match_fresh(&buf, &syntax);
    }

    #[test]
    fn a_second_fence_extends_the_same_layer() {
        let (mut buf, mut syntax) = markdown_buffer("```rust\nfn a() {}\n```\n");
        assert_eq!(layer(&syntax, "rust").unwrap().ranges().len(), 1);

        buf.insert(buf.len_bytes(), "\n```rust\nfn b() {}\n```\n")
            .unwrap();
        syntax.sync(&mut buf).unwrap();

        let rust_layers = syntax
            .layers()
            .iter()
            .filter(|l| l.language() == "rust")
            .count();
        assert_eq!(rust_layers, 1, "same language shares one layer (TS7-1)");
        assert_eq!(
            layer(&syntax, "rust").unwrap().ranges().len(),
            2,
            "the second fence should extend the rust layer's range set"
        );
        assert_layers_match_fresh(&buf, &syntax);
    }

    #[test]
    fn deleting_a_fence_shrinks_the_layer_range_set() {
        let (mut buf, mut syntax) =
            markdown_buffer("```rust\nfn a() {}\n```\n\n```rust\nfn b() {}\n```\n");
        assert_eq!(layer(&syntax, "rust").unwrap().ranges().len(), 2);

        // Drop the second fence block (from the blank line to end of buffer).
        let cut = buf.text().find("\n\n```rust\nfn b").unwrap();
        buf.delete(cut, buf.len_bytes()).unwrap();
        syntax.sync(&mut buf).unwrap();
        assert_eq!(
            layer(&syntax, "rust").unwrap().ranges().len(),
            1,
            "deleting a fence should shrink the range set"
        );
        assert_layers_match_fresh(&buf, &syntax);
    }

    #[test]
    fn a_prose_edit_does_not_reparse_the_fence_layer() {
        // The inline layer spans every paragraph, but a prose edit lands outside
        // every fence, so the rust layer's regions must only shift — never
        // reparse. This is the shape of the TS-7 perf fix (docs §11.1): work
        // proportional to the edit, not the document.
        let (mut buf, mut syntax) =
            markdown_buffer("```rust\nfn a() {}\n```\n\nSome *prose* here.\n\nmore text\n");
        assert_eq!(
            layer(&syntax, "rust").unwrap().region_reparses(),
            0,
            "attach builds regions via create, which does not count as reparse"
        );
        assert_eq!(
            layer(&syntax, "markdown_inline").unwrap().region_reparses(),
            0
        );

        // Edit inside the prose paragraph, clear of the fence.
        let at = buf.text().find("prose").unwrap();
        buf.insert(at, "X").unwrap();
        syntax.sync(&mut buf).unwrap();

        assert_eq!(
            layer(&syntax, "rust").unwrap().region_reparses(),
            0,
            "a prose edit must not reparse any fence-layer region"
        );
        assert!(
            layer(&syntax, "markdown_inline").unwrap().region_reparses() >= 1,
            "the edited paragraph's inline region should have reparsed"
        );
        assert_layers_match_fresh(&buf, &syntax);
    }

    #[test]
    fn a_burst_of_random_edits_keeps_layers_consistent() {
        let (mut buf, mut syntax) =
            markdown_buffer("# Doc\n\n```rust\nfn f() { let a = 1; }\n```\n\ntext *em*\n");
        let mut seed: u64 = 0x1234_5678;
        for i in 0..200 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let len = buf.len_bytes();
            let at = (seed as usize) % (len + 1);
            if seed & 4 == 0 && at < len {
                let _ = (at + 1..=(at + 3).min(len)).find(|&end| buf.delete(at, end).is_ok());
            } else {
                let text = ["x", "\n", "`", "*", "fn ", "```rust\n", "{}"][(seed as usize) % 7];
                let _ = buf.insert(at, text);
            }
            if i % 13 == 0 {
                syntax.sync(&mut buf).unwrap();
                // Every layer answers structural queries and stays in bounds.
                let bytes = buf.len_bytes();
                for l in syntax.layers() {
                    let _ = l.node_at(0, 0);
                    for r in l.ranges() {
                        assert!(
                            r.start_byte <= r.end_byte && r.end_byte <= bytes,
                            "layer range {r:?} out of bounds for {bytes} bytes"
                        );
                    }
                }
            }
        }
        syntax.sync(&mut buf).unwrap();
        assert_matches_fresh(&buf, &syntax);
        assert_layers_match_fresh(&buf, &syntax);
    }

    #[test]
    fn a_burst_of_edits_around_lone_crs_matches_a_fresh_parse() {
        // A lone CR ends a buffer line and no tree-sitter row, so every point
        // handed over has to be in rows; the root's end point shows a drift
        // the node kinds alone would hide.
        let (mut buf, mut syntax) =
            markdown_buffer("one\rtwo\n\n*em* text\r\n\n```rust\nfn a() {}\n```\n\rend\n");
        let mut seed: u64 = 0x5DEE_CE66D;
        for _ in 0..300 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let at = (seed >> 33) as usize % (buf.len_bytes() + 1);
            if seed & (1 << 20) == 0 {
                let end = (at + 3).min(buf.len_bytes());
                buf.delete(at, end).unwrap();
            } else {
                let texts = ["x", "\r", "\n", "\r\n", "*", "fn "];
                buf.insert(at, texts[(seed >> 40) as usize % 6]).unwrap();
            }
            syntax.sync(&mut buf).unwrap();
            let mut fresh_buf = Buffer::from(buf.text().as_str());
            let fresh = Syntax::new("markdown", &mut fresh_buf).unwrap();
            assert_eq!(
                syntax.tree.root_node().range(),
                fresh.tree.root_node().range(),
                "{:?}",
                buf.text()
            );
        }
    }

    #[test]
    fn a_text_with_a_lone_cr_reports_everything_changed() {
        let (mut buf, mut syntax) = rust_buffer("// a\nfn main() {}\n/* c */\n");
        syntax.take_changed_lines();
        buf.insert(3, "\r").unwrap();
        syntax.sync(&mut buf).unwrap();
        assert_eq!(syntax.take_changed_lines(), ChangedLines::All);
        // Completed to a CRLF, rows are lines again.
        buf.insert(4, "\n").unwrap();
        syntax.sync(&mut buf).unwrap();
        assert!(matches!(
            syntax.take_changed_lines(),
            ChangedLines::Ranges(_)
        ));
    }
}
