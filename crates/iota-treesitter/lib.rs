//! Tree-sitter integration: one syntax tree per buffer, updated
//! incrementally from the buffer's syntax-edit log (docs/treesitter.org).
//!
//! This crate owns parsing and tree state. It depends on `iota-core` for
//! text access and the [`SyntaxEdit`] stream, and is consumed only by
//! `iota-lua`, which stores one [`Syntax`] per attached buffer. Grammars are
//! compiled in (§2): adding a language is a [`language`] registry arm plus a
//! Cargo dependency.

mod splice;

use std::cell::Cell;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use iota_core::buffer::Buffer;
use iota_core::syntax::{EditPoint, SyntaxDrain, SyntaxEdit};
use iota_core::textstore::TextStore;
use thiserror::Error;
use tree_sitter::{
    InputEdit, Language, ParseOptions, ParseState, Parser, Point, Query, QueryCursor,
    QueryCursorOptions, QueryCursorState, Range, StreamingIterator as _, TextProvider, Tree,
};

use crate::splice::Splice;

#[derive(Debug, Error)]
pub enum Error {
    #[error("unknown language: {0}")]
    UnknownLanguage(String),
    #[error("grammar rejected by tree-sitter: {0}")]
    Grammar(#[from] tree_sitter::LanguageError),
    /// `Parser::parse` returned nothing although it was not interrupted. This
    /// indicates a bug, not an environmental state.
    #[error("parse produced no tree")]
    ParseFailed,
    /// The caller's [`Stop`] ended the parse early.
    #[error("parse interrupted")]
    Interrupted,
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
        // block grammar injects. It is registry-internal, reachable by name
        // but not by extension/mode (TS7-7).
        "markdown" => Some(tree_sitter_md::LANGUAGE.into()),
        "markdown_inline" => Some(tree_sitter_md::INLINE_LANGUAGE.into()),
        "toml" => Some(tree_sitter_toml_ng::LANGUAGE.into()),
        "json" => Some(tree_sitter_json::LANGUAGE.into()),
        _ => None,
    }
}

/// The bundled highlights query for a compiled-in language.
///
/// Queries are bundled through the grammar registry so that a grammar/query
/// version mismatch is a build error, not a runtime condition
/// (docs/treesitter.org §10). `None` for unknown languages or languages that
/// ship no highlights query. Callers can test for this; it is not an error.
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
/// §11, TS7-2/3). Only languages that inject register one, and the registry is
/// what bounds the depth (TS7-3). v1 registers `markdown` (fenced code,
/// front-matter, the inline layer) and `markdown_inline` (html/latex; we lack
/// those grammars, so discovery from the inline layer stops there). `None` for
/// every other language, which stops the layer forest from recursing.
pub fn injections_query(name: &str) -> Option<&'static str> {
    match name {
        "markdown" => Some(tree_sitter_md::INJECTION_QUERY_BLOCK),
        "markdown_inline" => Some(tree_sitter_md::INJECTION_QUERY_INLINE),
        _ => None,
    }
}

/// The bundled indents query for a compiled-in language (docs/treesitter.org
/// §8, IN-4). Hand-written, because the grammar crates ship no indents
/// queries, and bundled beside the registry so that drift against the pinned
/// grammar fails this crate's tests and not the editor at runtime. `None` for
/// unknown languages or languages that ship none.
pub fn indents_query(name: &str) -> Option<&'static str> {
    match name {
        "rust" => Some(include_str!("queries/rust/indents.scm")),
        "lua" => Some(include_str!("queries/lua/indents.scm")),
        _ => None,
    }
}

/// A query compiled for one language. Queries bind to the grammar, never to a
/// tree, so one compilation serves every buffer and survives every reparse.
/// Compilation is the expensive step, so callers share these through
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

/// Compile-once cache keyed by (language, source) (docs/treesitter.org §5).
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
/// node's byte range, and its kind. Plain data returned in bulk. As with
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

/// Lines whose syntactic structure changed since the last drain.
///
/// This is the highlight layer's invalidation feed (docs/treesitter.org §6,
/// HL-2). Edit damage alone is not enough: an opening `/*` recolors every line
/// below it, and only the reparse can tell.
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
/// Meaningful only against the exact tree it was derived from. Callers pair
/// it with [`Syntax::epoch`] and the buffer version to enforce that.
pub type NodePath = Vec<usize>;

/// The result of [`Syntax::catch_up`] (`docs/async-loop.org` AL1-7's install
/// step).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatchUp {
    /// The tree's offsets reflect the buffer's current version.
    Done,
    /// The edit log accumulated since the snapshot overflowed; the tree and
    /// version are left untouched (stale). The caller must respawn a
    /// background parse from a fresh snapshot rather than catch up in place.
    Overflowed,
}

/// What a budgeted sync achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Synced {
    /// The tree is the parse of the buffer's current text.
    Current,
    /// The parse did not finish. Offsets match the current text, but the
    /// structure is the previous parse's; see [`Syntax::is_exact`].
    Deferred,
}

/// Asked throughout a parse whether to give up. Once it answers `true` it must
/// keep doing so.
pub type Stop<'a> = &'a dyn Fn() -> bool;

/// How the root tree relates to the text at [`Syntax::version`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Root {
    /// It is that text's parse.
    Parsed,
    /// An older parse with every later edit spliced in: offsets hold,
    /// structure near the edits does not.
    Edited,
    /// The edits since the parse were not recorded, so not even its offsets
    /// are valid.
    Lost,
}

/// Edits kept for [`Syntax::adopt`] before giving up on the running parse.
/// Its result would then need so much splicing that starting over is better.
const REPLAY_CAP: usize = 512;

/// The edits absorbed since [`Syntax::fork`].
enum Replay {
    Edits(Vec<SyntaxEdit>),
    Overflowed,
}

/// Separate stretches a reconcile looks at before neighbors are merged. Each
/// costs a query run of its own, and merging only widens the search.
const WINDOW_CAP: usize = 64;

/// Per-buffer syntax state: parser, current tree, and the buffer version the
/// tree's offsets reflect.
///
/// [`sync`](Self::sync) parses to completion, so a consumer that acts on
/// structure never sees a tree that disagrees with the text
/// (docs/treesitter.org §4). The highlighter instead calls
/// [`sync_within`](Self::sync_within) or [`defer`](Self::defer), which may
/// leave the tree inexact, and finishes the parse on another thread through
/// [`fork`](Self::fork) and [`adopt`](Self::adopt).
pub struct Syntax {
    name: String,
    parser: Parser,
    tree: Tree,
    root: Root,
    version: u64,
    epoch: u64,
    changed: Vec<Range>,
    changed_all: bool,
    /// Whether the rows in `changed` number the buffer's lines. Rows end at LF
    /// alone, so in a text with a lone CR they number other lines than the
    /// ones the consumer paints, and no range is reportable.
    rows_are_lines: bool,
    /// The root language's compiled injections query, or `None` when it
    /// injects nothing (TS7-2). Compiled once at attach, reused every sync.
    injections: Option<Arc<Query>>,
    /// The injection forest (TS7-1): one [`Layer`] per injected *language*,
    /// each holding all its regions. Buffer-global offsets, so a consumer
    /// still sees a single handle over the buffer.
    layers: Vec<Layer>,
    /// Every injected language seen so far, `None` for one with no grammar.
    injected: HashMap<String, Option<Injected>>,
    /// Text whose injections have not been reconciled with the tree yet, in
    /// the current frame.
    windows: Vec<Range>,
    /// Whether text was edited while the tree stayed inexact. Those lines were
    /// drawn from an approximate tree, so the parse that settles them has to
    /// report them as changed even where the structure did not move.
    lagging: bool,
    replay: Option<Replay>,
}

impl std::fmt::Debug for Syntax {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Syntax")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("root", &self.root)
            .field("layers", &self.layers.len())
            .finish_non_exhaustive()
    }
}

/// A copy of a [`Syntax`] with the text it still has to parse, ready to finish
/// on another thread. Made by [`Syntax::fork`].
#[derive(Debug)]
pub struct Reparse {
    syntax: Syntax,
    store: Box<dyn TextStore>,
}

impl Reparse {
    /// Finish the parse. Fails with [`Error::Interrupted`] once `stop` answers
    /// `true`.
    pub fn run(mut self, stop: Stop<'_>) -> Result<Syntax, Error> {
        self.syntax.settle(&self.store.as_ref(), stop)?;
        Ok(self.syntax)
    }
}

/// A language the forest can parse, with its own injections query so the
/// one-level-down fan-out (TS7-3) needs no re-compile.
#[derive(Clone)]
struct Injected {
    grammar: Language,
    injections: Option<Arc<Query>>,
}

/// One injected region: a buffer-global byte range and the small tree parsed
/// for that range alone. There is a tree per region, not one tree over the
/// whole range set, because a multi-range `set_included_ranges` reparse is
/// O(document) for grammars whose incremental reuse fails when the included
/// ranges shift (measured 2026-07-10: `markdown_inline` over ~1400 paragraph
/// ranges reparses the whole document on any keystroke, and a pure shift costs
/// as much as a content edit). A per-region tree reparses only the edited
/// region (docs §11.1 as-built).
#[derive(Clone)]
struct Region {
    range: Range,
    /// The text the injection match depends on: the content plus, for a fence,
    /// the info string naming its language. An edit there can end the
    /// injection without touching the content.
    extent: Range,
    tree: Tree,
    /// Whether the text inside `range` changed since `tree` was parsed.
    dirty: bool,
}

/// One injected-language layer of the forest (TS7-1): every [`Region`] of a
/// single injected language, buffer-global offsets, ascending and disjoint.
/// The root tree is unaffected.
#[derive(Clone)]
pub struct Layer {
    name: String,
    regions: Vec<Region>,
    /// Flat range mirror of `regions` (start-byte sorted), so [`ranges`](Self::ranges)
    /// can lend a slice and callers can byte-intersect without touching trees.
    ranges: Vec<Range>,
    /// Edit-driven region parses since attach (creating the layer does not
    /// count). Tests use it to check that a prose edit leaves the fence layer
    /// untouched.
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
    fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            regions: Vec::new(),
            ranges: Vec::new(),
            #[cfg(test)]
            region_reparses: 0,
        }
    }

    /// The injected language this layer parses.
    pub fn language(&self) -> &str {
        &self.name
    }

    /// The buffer-global byte ranges this layer covers, sorted by start.
    pub fn ranges(&self) -> &[Range] {
        &self.ranges
    }

    /// Captures over this layer's regions.
    ///
    /// This is the layer counterpart of
    /// [`Syntax::captures`]. It runs `query` over each region tree intersecting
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

    /// Move every region across an edit batch, marking the ones whose text it
    /// changed.
    fn splice(&mut self, splice: &Splice) {
        let Some(first_byte) = splice.first_byte() else {
            return;
        };
        let from = self
            .regions
            .partition_point(|region| region.extent.end_byte < first_byte);
        let to = self
            .regions
            .partition_point(|region| !splice.is_before(region.extent.start_byte));
        let (met, below) = self.regions[from..].split_at_mut(to.saturating_sub(from));
        for region in met {
            let carried = splice.carry_range(region.range);
            for edit in &carried.edits {
                region.tree.edit(edit);
            }
            region.range = carried.range;
            region.extent = splice.carry_window(region.extent);
            region.dirty |= carried.touched;
        }
        // Every region below the edits, which is most of them, only moves.
        if let Some(moved) = splice.whole() {
            for region in below {
                region.tree.edit(&moved);
                region.range = splice.shift(region.range);
                region.extent = splice.shift(region.extent);
            }
        }
        // A region whose text is all gone has nothing left for a later window
        // to meet, so no later pass would examine it.
        self.regions
            .retain(|region| region.range.start_byte < region.range.end_byte);
        self.sync_ranges();
    }

    /// The indices of the regions whose extent meets `window`.
    fn met_by(&self, window: (usize, usize)) -> std::ops::Range<usize> {
        let (lo, hi) = window;
        let first = self
            .regions
            .partition_point(|region| region.extent.end_byte <= lo);
        let count = self.regions[first..].partition_point(|region| region.extent.start_byte < hi);
        first..first + count
    }

    /// The index of the region covering exactly `range`, if its tree is still
    /// that text's parse.
    fn reusable(&self, range: Range) -> Option<usize> {
        let first = self
            .regions
            .partition_point(|region| region.range.start_byte < range.start_byte);
        self.regions[first..]
            .iter()
            .take_while(|region| region.range.start_byte == range.start_byte)
            .position(|region| region.range.end_byte == range.end_byte && !region.dirty)
            .map(|offset| first + offset)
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
fn parse_region(
    parser: &mut Parser,
    range: Range,
    source: &dyn ChunkSource,
    stop: Stop<'_>,
) -> Result<Tree, Error> {
    parser
        .set_included_ranges(&[range])
        .map_err(|_| Error::IncludedRanges)?;
    parse(parser, source, None, stop)
}

/// Compile a language's bundled injections query, if it registers one. A
/// bundled query is build-verified to compile (§10), so a compile failure
/// silently disables injections for that language rather than aborting attach.
fn compile_injections(name: &str, grammar: &Language) -> Option<Arc<Query>> {
    injections_query(name)
        .and_then(|source| Query::new(grammar, source).ok())
        .map(Arc::new)
}

/// Sort byte windows and merge the ones that meet, then merge the closest
/// neighbors until at most [`WINDOW_CAP`] are left.
fn normalize(windows: &mut Vec<(usize, usize)>) {
    windows.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(windows.len());
    for &(lo, hi) in windows.iter() {
        match merged.last_mut() {
            Some(last) if lo <= last.1 => last.1 = last.1.max(hi),
            _ => merged.push((lo, hi)),
        }
    }
    if merged.len() > WINDOW_CAP {
        let mut gaps: Vec<usize> = merged
            .windows(2)
            .map(|pair| pair[1].0 - pair[0].1)
            .collect();
        gaps.sort_unstable();
        let widest_closed = gaps[merged.len() - WINDOW_CAP - 1];
        let mut capped: Vec<(usize, usize)> = Vec::with_capacity(WINDOW_CAP);
        for (lo, hi) in merged {
            match capped.last_mut() {
                Some(last) if lo - last.1 <= widest_closed => last.1 = hi,
                _ => capped.push((lo, hi)),
            }
        }
        merged = capped;
    }
    *windows = merged;
}

/// One injection the query found.
struct Found {
    language: String,
    range: Range,
    /// See [`Region::extent`].
    extent: Range,
}

/// The smallest range covering both.
fn hull(a: Range, b: Range) -> Range {
    let first = if b.start_byte < a.start_byte { b } else { a };
    let last = if b.end_byte > a.end_byte { b } else { a };
    Range {
        start_byte: first.start_byte,
        start_point: first.start_point,
        end_byte: last.end_byte,
        end_point: last.end_point,
    }
}

/// Run an injections query over the parts of `tree` that meet `windows`,
/// appending every match (TS7-2). The language is the static
/// `#set! injection.language` value when present, else the
/// `@injection.language` node's lowercased text (fence info strings); the
/// content is the `@injection.content` node's range. Empty content is skipped.
fn discover(
    found: &mut Vec<Found>,
    query: &Query,
    tree: &Tree,
    source: &dyn ChunkSource,
    windows: &[(usize, usize)],
    stop: Stop<'_>,
) -> Result<(), Error> {
    let content_index = query.capture_index_for_name("injection.content");
    let language_index = query.capture_index_for_name("injection.language");
    let begin = found.len();
    for &(lo, hi) in windows {
        let mut progress = |_: &QueryCursorState| stop();
        let mut cursor = QueryCursor::new();
        cursor.set_byte_range(lo..hi);
        let mut matches = cursor.matches_with_options(
            query,
            tree.root_node(),
            ChunkText(source),
            QueryCursorOptions::new().progress_callback(&mut progress),
        );
        while let Some(matched) = matches.next() {
            let mut language = query
                .property_settings(matched.pattern_index)
                .iter()
                .find(|property| &*property.key == "injection.language")
                .and_then(|property| property.value.as_ref().map(|value| value.to_string()));
            let mut content: Option<Range> = None;
            let mut extent: Option<Range> = None;
            for capture in matched.captures {
                let range = capture.node.range();
                extent = Some(extent.map_or(range, |extent| hull(extent, range)));
                if content_index == Some(capture.index) {
                    content = Some(range);
                } else if language_index == Some(capture.index) && language.is_none() {
                    let text = text_of(source, range.start_byte, range.end_byte);
                    let name = text.trim().to_lowercase();
                    if !name.is_empty() {
                        language = Some(name);
                    }
                }
            }
            if let (Some(language), Some(range), Some(extent)) = (language, content, extent)
                && range.end_byte > range.start_byte
            {
                found.push(Found {
                    language,
                    range,
                    extent,
                });
            }
        }
        // A stopped cursor runs out of matches, which would look like
        // "nothing here".
        if stop() {
            return Err(Error::Interrupted);
        }
    }
    // A match that spans two windows is found once in each.
    if windows.len() > 1 {
        let key = |found: &Found| (found.range.start_byte, found.range.end_byte);
        let mut tail = found.split_off(begin);
        tail.sort_by(|a, b| {
            key(a)
                .cmp(&key(b))
                .then_with(|| a.language.cmp(&b.language))
        });
        tail.dedup_by(|a, b| key(a) == key(b) && a.language == b.language);
        found.append(&mut tail);
    }
    Ok(())
}

impl Syntax {
    /// Attach `language` to `buffer`: full parse of the current text. Drains
    /// and discards the buffer's accumulated edit log, which describes history
    /// from before this tree existed.
    pub fn new(name: &str, buffer: &mut Buffer) -> Result<Self, Error> {
        let mut syntax = Self::unparsed(name, buffer.version())?;
        let _ = buffer.take_syntax_edits();
        syntax.settle(&*buffer, &|| false)?;
        // Whoever attaches repaints everything, so there is nothing to report.
        syntax.changed_all = false;
        syntax.changed.clear();
        Ok(syntax)
    }

    /// The background counterpart of [`new`](Self::new) (`docs/async-loop.org`
    /// AL1-6): attach `name` to a store snapshot taken at `version`, injection
    /// layers included. Touches no [`Buffer`] and no Lua, so it can run on any
    /// thread. Fails with [`Error::Interrupted`] once `stop` answers `true`.
    ///
    /// The result reports every line as changed, since the install repaints
    /// the whole buffer.
    pub fn from_snapshot(
        name: &str,
        store: &dyn TextStore,
        version: u64,
        stop: Stop<'_>,
    ) -> Result<Self, Error> {
        let mut syntax = Self::unparsed(name, version)?;
        syntax.settle(&store, stop)?;
        Ok(syntax)
    }

    /// State for a language whose text has not been looked at.
    fn unparsed(name: &str, version: u64) -> Result<Self, Error> {
        let grammar = language(name).ok_or_else(|| Error::UnknownLanguage(name.to_owned()))?;
        let mut parser = Parser::new();
        parser.set_language(&grammar)?;
        let tree = parser.parse("", None).ok_or(Error::ParseFailed)?;
        Ok(Self {
            name: name.to_owned(),
            parser,
            tree,
            root: Root::Lost,
            version,
            epoch: NEXT_EPOCH.fetch_add(1, Ordering::Relaxed),
            changed: Vec::new(),
            changed_all: false,
            rows_are_lines: true,
            injections: compile_injections(name, &grammar),
            layers: Vec::new(),
            injected: HashMap::new(),
            windows: Vec::new(),
            lagging: false,
            replay: None,
        })
    }

    /// Bring the tree up to the buffer's current version: drain the edit log,
    /// splice the edits into the old tree, and reparse incrementally (or from
    /// scratch when the log overflowed). No-op when already current. Runs to
    /// completion, however long the parse takes.
    ///
    /// Each incremental reparse records the changed line ranges between the
    /// old and new trees for [`take_changed_lines`](Self::take_changed_lines).
    pub fn sync(&mut self, buffer: &mut Buffer) -> Result<(), Error> {
        self.absorb(buffer);
        self.settle(&*buffer, &|| false)
    }

    /// [`sync`](Self::sync), giving up once `budget` has passed. The tree then
    /// keeps its previous structure with every edit spliced in, and a later
    /// sync or an [`adopt`](Self::adopt)ed background parse finishes the work.
    pub fn sync_within(&mut self, buffer: &mut Buffer, budget: Duration) -> Result<Synced, Error> {
        self.absorb(buffer);
        let started = Instant::now();
        match self.settle(&*buffer, &|| started.elapsed() >= budget) {
            Ok(()) => Ok(Synced::Current),
            Err(Error::Interrupted) => {
                self.lagging = true;
                Ok(Synced::Deferred)
            }
            Err(err) => Err(err),
        }
    }

    /// Splice in the buffer's edits without parsing: the offsets become
    /// current and the structure stays as it was.
    pub fn defer(&mut self, buffer: &mut Buffer) -> Synced {
        self.absorb(buffer);
        if self.is_exact() {
            return Synced::Current;
        }
        self.lagging = true;
        Synced::Deferred
    }

    /// Whether the tree is the parse of the text at [`version`](Self::version).
    /// When it is not, offsets still hold (unless [`is_lost`](Self::is_lost))
    /// but the structure is older: good enough to color text, not to edit it.
    pub fn is_exact(&self) -> bool {
        self.root == Root::Parsed && self.windows.is_empty()
    }

    /// Whether the edit log overflowed and no parse has finished since. The
    /// tree then says nothing about the text at all.
    pub fn is_lost(&self) -> bool {
        self.root == Root::Lost
    }

    /// Take the edit log into the tree's offsets.
    fn absorb(&mut self, buffer: &mut Buffer) {
        if self.version == buffer.version() {
            return;
        }
        match buffer.take_syntax_edits() {
            SyntaxDrain::Edits(edits) => self.splice(&edits),
            SyntaxDrain::Overflowed => {
                self.root = Root::Lost;
                self.changed.clear();
                self.windows.clear();
                self.layers.clear();
                if self.replay.is_some() {
                    self.replay = Some(Replay::Overflowed);
                }
            }
        }
        self.reached(buffer);
    }

    /// Record that the offsets are `buffer`'s current ones.
    fn reached(&mut self, buffer: &Buffer) {
        self.rows_are_lines = buffer.store().rows_are_lines();
        if !self.rows_are_lines {
            self.changed_all = true;
            self.cap_changed();
        }
        self.version = buffer.version();
    }

    /// Carry everything that holds an offset across `edits`.
    fn splice(&mut self, edits: &[SyntaxEdit]) {
        if edits.is_empty() {
            return;
        }
        if let Some(Replay::Edits(replay)) = &mut self.replay {
            if replay.len() + edits.len() > REPLAY_CAP {
                self.replay = Some(Replay::Overflowed);
            } else {
                replay.extend_from_slice(edits);
            }
        }
        if self.root == Root::Lost {
            return;
        }
        self.root = Root::Edited;
        for edit in edits {
            self.tree.edit(&input_edit(edit));
        }
        let splice = Splice::compose(edits);
        for range in self.changed.iter_mut().chain(&mut self.windows) {
            *range = splice.carry_window(*range);
        }
        self.windows.extend(splice.new_ranges());
        for layer in &mut self.layers {
            layer.splice(&splice);
        }
    }

    /// Do whatever parsing the tree and its layers still need. If interrupted,
    /// it keeps the steps it finished and leaves the rest for the next call.
    fn settle(&mut self, source: &dyn ChunkSource, stop: Stop<'_>) -> Result<(), Error> {
        match self.root {
            Root::Parsed => {}
            Root::Edited => {
                let new = parse(&mut self.parser, source, Some(&self.tree), stop)?;
                for range in self.tree.changed_ranges(&new) {
                    self.windows.push(range);
                    self.changed.push(range);
                }
                self.tree = new;
                self.root = Root::Parsed;
            }
            Root::Lost => {
                self.tree = parse(&mut self.parser, source, None, stop)?;
                self.root = Root::Parsed;
                self.layers.clear();
                self.changed_all = true;
                self.windows = vec![Range {
                    start_byte: 0,
                    start_point: Point::default(),
                    end_byte: source.len_bytes(),
                    end_point: self.tree.root_node().end_position(),
                }];
            }
        }
        if self.windows.is_empty() {
            return Ok(());
        }
        self.reconcile_layers(source, stop)?;
        if std::mem::take(&mut self.lagging) {
            self.changed.append(&mut self.windows);
        } else {
            self.windows.clear();
        }
        self.cap_changed();
        Ok(())
    }

    fn cap_changed(&mut self) {
        self.changed_all |= self.changed.len() > CHANGED_RANGE_CAP;
        if self.changed_all {
            self.changed.clear();
        }
    }

    /// Bring a tree from [`from_snapshot`](Self::from_snapshot) up to the
    /// buffer's current version (`docs/async-loop.org` AL1-7's install step)
    /// by replaying the edit log accumulated since the snapshot was taken. The
    /// log must contain *exactly* the edits applied since the snapshot.
    /// Draining and discarding any earlier history at snapshot time is the
    /// caller's job (the background analogue of [`new`](Self::new)'s
    /// discard-then-parse ordering).
    ///
    /// A no-op returning `Done` when the tree is already current. Unlike
    /// [`sync`](Self::sync), this does *not* drain the log in that case:
    /// nothing here consumed it, so the log stays intact for whoever drains it
    /// next. Otherwise the edits are spliced in and reparsed within `budget`.
    /// `Done` means that the offsets are current, and a parse that ran out of
    /// time leaves the tree inexact, as [`sync_within`](Self::sync_within)
    /// does. On [`SyntaxDrain::Overflowed`] the tree and version are left
    /// untouched (stale) and [`CatchUp::Overflowed`] is returned; the caller
    /// respawns a background parse from a fresh snapshot rather than catching
    /// up in place.
    pub fn catch_up(&mut self, buffer: &mut Buffer, budget: Duration) -> CatchUp {
        if self.version == buffer.version() {
            return CatchUp::Done;
        }
        let SyntaxDrain::Edits(edits) = buffer.take_syntax_edits() else {
            return CatchUp::Overflowed;
        };
        self.splice(&edits);
        self.reached(buffer);
        match self.sync_within(buffer, budget) {
            Ok(_) => CatchUp::Done,
            Err(_) => CatchUp::Overflowed,
        }
    }

    /// Split off a copy that can finish this parse on another thread, and
    /// start recording the edits [`adopt`](Self::adopt) will have to replay
    /// onto it. `buffer` must be at [`version`](Self::version).
    pub fn fork(&mut self, buffer: &Buffer) -> Result<Reparse, Error> {
        let grammar =
            language(&self.name).ok_or_else(|| Error::UnknownLanguage(self.name.clone()))?;
        let mut parser = Parser::new();
        parser.set_language(&grammar)?;
        self.replay = Some(Replay::Edits(Vec::new()));
        Ok(Reparse {
            syntax: Self {
                name: self.name.clone(),
                parser,
                tree: self.tree.clone(),
                root: self.root,
                version: self.version,
                epoch: self.epoch,
                changed: Vec::new(),
                changed_all: false,
                rows_are_lines: self.rows_are_lines,
                injections: self.injections.clone(),
                layers: self.layers.clone(),
                injected: self.injected.clone(),
                windows: self.windows.clone(),
                lagging: self.lagging,
                replay: None,
            },
            store: buffer.snapshot_store(),
        })
    }

    /// Whether text changed since the last [`fork`](Self::fork), so its result
    /// will not be the current text's parse.
    pub fn outran_fork(&self) -> bool {
        match &self.replay {
            Some(Replay::Edits(edits)) => !edits.is_empty(),
            Some(Replay::Overflowed) => true,
            None => false,
        }
    }

    /// Take over a finished [`fork`](Self::fork), replaying the edits made
    /// while it ran. The offsets stay at the current version; the structure is
    /// exact if there were none, and otherwise newer than what it replaces.
    /// Returns `false`, keeping this tree, when `done` is of no use: it came
    /// from another attach, too much was edited since, or this tree is already
    /// exact.
    ///
    /// Otherwise `done` holds the replaced state afterwards. Freeing a tree
    /// that shares little with its successor takes milliseconds, so the
    /// caller may want to do it elsewhere.
    pub fn adopt(&mut self, done: &mut Syntax) -> bool {
        if self.is_exact() || self.epoch != done.epoch {
            return false;
        }
        let Some(Replay::Edits(edits)) = self.replay.take() else {
            return false;
        };
        done.splice(&edits);
        done.version = self.version;
        done.rows_are_lines = self.rows_are_lines;
        done.lagging |= !edits.is_empty();
        done.changed_all |= self.changed_all;
        done.changed.append(&mut self.changed);
        done.cap_changed();
        std::mem::swap(self, done);
        true
    }

    /// Drain the lines whose syntactic structure changed since the last
    /// drain. Ranges accumulated across multiple syncs stay valid to merge
    /// with render damage: line-shifting edits are structural and have
    /// open-tail damage of their own (docs/treesitter.org §6, HL-2).
    pub fn take_changed_lines(&mut self) -> ChangedLines {
        let changed = std::mem::take(&mut self.changed);
        let unnumbered = !self.rows_are_lines && !changed.is_empty();
        if std::mem::take(&mut self.changed_all) || unnumbered {
            return ChangedLines::All;
        }
        ChangedLines::Ranges(
            changed
                .iter()
                .map(|range| (range.start_point.row, range.end_point.row))
                .collect(),
        )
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

    /// The path of the smallest *named* node covering `[start, end]`, the
    /// retained-handle counterpart of [`node_at`](Self::node_at).
    pub fn path_at(&self, start: usize, end: usize) -> Option<NodePath> {
        let node = self
            .tree
            .root_node()
            .named_descendant_for_byte_range(start, end)?;
        Some(path_of(node))
    }

    /// Resolve a path to its node's description. `None` means the path does
    /// not exist in this tree. That is impossible for a path derived from this
    /// tree under a matching epoch/version, so callers treat it as a logic
    /// error.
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
    /// children may be unnamed, and the field match takes precedence over
    /// whether the node is named.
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
    /// against `buffer` through its chunk iterator. The tree alone cannot
    /// answer them, so this function takes the buffer too. The caller must
    /// have [`sync`](Self::sync)ed first; `buffer` is only the predicate text
    /// source.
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

    /// Bring the injection forest in line with the freshly parsed root
    /// (TS7-2/4), looking only at `windows`: the text that was edited and the
    /// text whose structure changed. Regions elsewhere were already moved when
    /// the edits were spliced in, so a keystroke costs work proportional to
    /// the edit, not the document (docs §11.1 as-built).
    ///
    /// Within the windows the result of discovery decides each region: a
    /// region it finds again unchanged keeps its tree, one it finds changed or
    /// new is parsed, and one it does not find is gone. Nothing is committed
    /// until all of that has succeeded, so an interrupted pass leaves the old
    /// forest.
    ///
    /// Layer fan-out one level down (TS7-3) is bounded by the registry: in v1
    /// only `markdown` and `markdown_inline` inject, and the inline layer's
    /// targets (html/latex) have no grammar, so the forest is flat in practice.
    fn reconcile_layers(&mut self, source: &dyn ChunkSource, stop: Stop<'_>) -> Result<(), Error> {
        let Some(query) = self.injections.clone() else {
            return Ok(());
        };
        // One byte more on each side: an edit can end or extend a node it only
        // touches, and the cursor skips nodes that merely touch its range.
        let mut windows: Vec<(usize, usize)> = self
            .windows
            .iter()
            .map(|range| (range.start_byte.saturating_sub(1), range.end_byte + 1))
            .collect();
        normalize(&mut windows);

        let mut found = loop {
            let met = self.cover_met_regions(&mut windows);
            let mut found = Vec::new();
            discover(&mut found, &query, &self.tree, source, &windows, stop)?;
            // An injection found here can reach past the windows and displace
            // regions out there (a fence renamed from rust to lua, a fence
            // left unclosed), so those have to be examined as well.
            let mut reach = windows.clone();
            reach.extend(
                found
                    .iter()
                    .map(|found| (found.extent.start_byte, found.extent.end_byte)),
            );
            normalize(&mut reach);
            if self.count_met(&reach) == met {
                break found;
            }
            windows = reach;
        };

        let mut reused: Vec<Vec<bool>> = self
            .layers
            .iter()
            .map(|layer| vec![false; layer.regions.len()])
            .collect();
        let mut fresh: Vec<(String, Region)> = Vec::new();
        let mut parsers: HashMap<String, Parser> = HashMap::new();
        let mut index = 0;
        while index < found.len() {
            let name = std::mem::take(&mut found[index].language);
            let Found { range, extent, .. } = found[index];
            index += 1;
            if !self.injected.contains_key(&name) {
                let injected = language(&name).map(|grammar| Injected {
                    injections: compile_injections(&name, &grammar),
                    grammar,
                });
                self.injected.insert(name.clone(), injected);
            }
            // Unknown injected language (```brainfuck, html/yaml/latex): skip
            // silently (TS7-2), leaving the region root-styled.
            let Some(Some(injected)) = self.injected.get(&name) else {
                continue;
            };
            let within = [(range.start_byte, range.end_byte)];
            let existing = self
                .layers
                .iter()
                .position(|layer| layer.name == name)
                .and_then(|layer| Some((layer, self.layers[layer].reusable(range)?)));
            if let Some((layer, region)) = existing {
                reused[layer][region] = true;
                let region = &mut self.layers[layer].regions[region];
                region.extent = extent;
                if let Some(query) = &injected.injections {
                    discover(&mut found, query, &region.tree, source, &within, stop)?;
                }
                continue;
            }
            let parser = match parsers.entry(name.clone()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let mut parser = Parser::new();
                    parser.set_language(&injected.grammar)?;
                    entry.insert(parser)
                }
            };
            let tree = match parse_region(parser, range, source, stop) {
                Ok(tree) => tree,
                Err(Error::Interrupted) => return Err(Error::Interrupted),
                // A region that cannot be parsed stays root-styled.
                Err(_) => continue,
            };
            if let Some(query) = &injected.injections {
                discover(&mut found, query, &tree, source, &within, stop)?;
            }
            let region = Region {
                range,
                extent,
                tree,
                dirty: false,
            };
            fresh.push((name, region));
        }

        for (layer, reused) in self.layers.iter_mut().zip(&reused) {
            let mut kept = vec![true; reused.len()];
            for &window in &windows {
                for index in layer.met_by(window) {
                    kept[index] = reused[index];
                }
            }
            let changed = &mut self.changed;
            let mut kept = kept.into_iter();
            layer.regions.retain(|region| {
                let keep = kept.next().unwrap_or(true);
                if !keep {
                    changed.push(region.range);
                }
                keep
            });
        }
        #[cfg(test)]
        let survivors: Vec<String> = self.layers.iter().map(|l| l.name.clone()).collect();
        for (name, region) in fresh {
            self.changed.push(region.range);
            let position = match self.layers.iter().position(|layer| layer.name == name) {
                Some(position) => position,
                None => {
                    self.layers.push(Layer::new(&name));
                    self.layers.len() - 1
                }
            };
            let layer = &mut self.layers[position];
            #[cfg(test)]
            {
                layer.region_reparses += usize::from(survivors.contains(&name));
            }
            layer.regions.push(region);
        }
        self.layers.retain(|layer| !layer.regions.is_empty());
        for layer in &mut self.layers {
            layer.regions.sort_by_key(|region| region.range.start_byte);
            layer.sync_ranges();
        }
        Ok(())
    }

    /// Grow `windows` until no region is cut by a window's edge, and return
    /// how many regions they then hold.
    fn cover_met_regions(&self, windows: &mut Vec<(usize, usize)>) -> usize {
        let mut met = self.count_met(windows);
        loop {
            let mut covered = windows.clone();
            for layer in &self.layers {
                for &window in windows.iter() {
                    covered.extend(
                        layer.regions[layer.met_by(window)]
                            .iter()
                            .map(|region| (region.extent.start_byte, region.extent.end_byte)),
                    );
                }
            }
            normalize(&mut covered);
            *windows = covered;
            let now = self.count_met(windows);
            if now == met {
                return met;
            }
            met = now;
        }
    }

    /// How many regions meet any of `windows`, which must be disjoint and
    /// ascending.
    fn count_met(&self, windows: &[(usize, usize)]) -> usize {
        self.layers
            .iter()
            .map(|layer| {
                let mut past = 0;
                let mut count = 0;
                for &window in windows {
                    let met = layer.met_by(window);
                    count += met.end.saturating_sub(met.start.max(past));
                    past = past.max(met.end);
                }
                count
            })
            .sum()
    }

    /// The root node's s-expression, for tests and `describe-node` debugging.
    /// It is not a stability contract.
    pub fn root_sexp(&self) -> String {
        self.tree.root_node().to_sexp()
    }
}

/// Streams a node's text out of the buffer chunk-by-chunk for query text
/// predicates, as the parse callback does for parsing.
struct ChunkText<'a>(&'a dyn ChunkSource);

struct ChunkIter<'a> {
    source: &'a dyn ChunkSource,
    at: usize,
    end: usize,
}

impl<'a> Iterator for ChunkIter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.at >= self.end {
            return None;
        }
        let (chunk, start) = self.source.chunk_at_byte(self.at);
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
            source: self.0,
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

/// Text the parser and the query predicates can stream chunks from: either a
/// [`Buffer`] or a bare [`TextStore`] snapshot (background parsing,
/// `docs/async-loop.org` AL1-6).
trait ChunkSource {
    fn len_bytes(&self) -> usize;
    fn chunk_at_byte(&self, byte: usize) -> (&str, usize);
}

impl ChunkSource for Buffer {
    fn len_bytes(&self) -> usize {
        Buffer::len_bytes(self)
    }

    fn chunk_at_byte(&self, byte: usize) -> (&str, usize) {
        Buffer::chunk_at_byte(self, byte)
    }
}

impl ChunkSource for &(dyn TextStore + '_) {
    fn len_bytes(&self) -> usize {
        TextStore::len_bytes(*self)
    }

    fn chunk_at_byte(&self, byte: usize) -> (&str, usize) {
        TextStore::chunk_at_byte(*self, byte)
    }
}

/// The text of `[start, end)`, clamped to the source.
fn text_of(source: &dyn ChunkSource, start: usize, end: usize) -> String {
    let bytes: Vec<u8> = ChunkIter {
        source,
        at: start,
        end: end.min(source.len_bytes()),
    }
    .flatten()
    .copied()
    .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Parse `source` (incrementally when `old` is given), streaming text through
/// its chunks with no full-text materialization. Fails with
/// [`Error::Interrupted`] once `stop` answers `true`, leaving the parser ready
/// for an unrelated parse.
///
/// Tree-sitter polls its progress callback every hundred operations, and one
/// operation can lex to the end of the buffer (an unclosed string), so the
/// callback alone overruns a deadline by many times the budget. Reads happen
/// far more often. Once `stop` has answered `true`, they report the end of the
/// text, which makes the remaining operations cheap and brings on the next
/// poll at once. Whatever that parse produces is discarded.
fn parse(
    parser: &mut Parser,
    source: &dyn ChunkSource,
    old: Option<&Tree>,
    stop: Stop<'_>,
) -> Result<Tree, Error> {
    let stopped = Cell::new(false);
    let poll = || {
        if !stopped.get() && stop() {
            stopped.set(true);
        }
        stopped.get()
    };
    let mut progress = |_: &ParseState| poll();
    let parsed = parser.parse_with_options(
        &mut |byte, _point| {
            if poll() {
                return &[][..];
            }
            let (chunk, start) = source.chunk_at_byte(byte);
            &chunk.as_bytes()[byte - start..]
        },
        old,
        Some(ParseOptions::new().progress_callback(&mut progress)),
    );
    if stopped.get() {
        // An aborted parser otherwise resumes where it stopped.
        parser.reset();
        return Err(Error::Interrupted);
    }
    parsed.ok_or(Error::ParseFailed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use iota_core::edit::EditOp;

    use super::*;

    /// Every compiled-in grammar, including the registry-internal
    /// `markdown_inline` injection grammar (TS7-2): it has a highlights query
    /// but no indents query, and the iterating tests below account for that.
    /// It has no extension/mode and is reachable only by name (TS7-7).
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

        // An unterminated block comment covers every following line: the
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

    /// Every capture as `(name, captured text)`. Offsets are asserted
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
    /// unstyle the tokens `runtime/core/syntax.lua`'s `capture_groups` maps,
    /// and nothing in this crate would fail. Pin the vocabulary the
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
            // and `string.escape` are matched by the dotted fallback, so they
            // are not pinned here. Only the exact names `capture_groups`
            // targets are.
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

        // The heading capture covers exactly `Title` (past the `# ` marker).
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

        // Keys have their own capture so policy can style them apart from
        // string values (TS6-3 maps `string.special.key` to property).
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
        // identifiers passing `(#match? @constant "^[A-Z][A-Z_0-9]*$")`, a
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
        // query (TS6-5, TS7): markdown/json indentation is handled by the
        // no-language fallback, and the registry represents the absence as
        // `None`.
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
    fn a_snapshot_parse_matches_an_inline_attach_parse() {
        let mut buf = Buffer::from("fn main() { let x = 1; }\n");
        let snapshot = buf.snapshot_store();
        let parsed =
            Syntax::from_snapshot("rust", snapshot.as_ref(), buf.version(), &|| false).unwrap();
        let syntax = Syntax::new("rust", &mut buf).unwrap();
        assert_eq!(parsed.root_sexp(), syntax.root_sexp());
    }

    #[test]
    fn a_snapshot_parse_of_an_unknown_language_is_an_error() {
        let buf = Buffer::from("");
        let snapshot = buf.snapshot_store();
        assert!(matches!(
            Syntax::from_snapshot("cobol", snapshot.as_ref(), 0, &|| false),
            Err(Error::UnknownLanguage(_))
        ));
    }

    #[test]
    fn from_snapshot_then_catch_up_matches_a_fresh_parse_after_edits() {
        let mut buf = Buffer::from("fn main() {}\n");
        let snapshot = buf.snapshot_store();
        let mut syntax =
            Syntax::from_snapshot("rust", snapshot.as_ref(), buf.version(), &|| false).unwrap();

        buf.insert(11, "let x = 1;").unwrap();
        assert_eq!(syntax.catch_up(&mut buf, Duration::MAX), CatchUp::Done);
        assert_eq!(syntax.version(), buf.version());
        assert_matches_fresh(&buf, &syntax);
    }

    /// tree-sitter numbers rows by LF alone, so where a lone CR ends a line its
    /// row numbers point at the wrong lines.
    #[test]
    fn catching_up_on_text_with_a_lone_cr_changes_every_line() {
        let mut buf = Buffer::from("local a = 1\rlocal b = 2\nlocal c = 3\n");
        let _ = buf.take_syntax_edits();
        let mut syntax =
            Syntax::from_snapshot("lua", buf.snapshot_store().as_ref(), buf.version(), &|| {
                false
            })
            .unwrap();
        syntax.take_changed_lines();
        buf.insert(24, "--").unwrap();
        assert_eq!(syntax.catch_up(&mut buf, Duration::MAX), CatchUp::Done);
        assert_eq!(syntax.take_changed_lines(), ChangedLines::All);
    }

    #[test]
    fn catch_up_when_versions_match_does_not_drain_the_log() {
        let mut buf = Buffer::from("fn main() {}\n");
        buf.insert(11, "//x").unwrap();
        let snapshot = buf.snapshot_store();
        // Stamped to the buffer's current version without ever draining the
        // log: a version-equal catch_up must leave it for the next drain.
        let mut syntax =
            Syntax::from_snapshot("rust", snapshot.as_ref(), buf.version(), &|| false).unwrap();

        assert_eq!(syntax.catch_up(&mut buf, Duration::MAX), CatchUp::Done);
        assert!(matches!(
            buf.take_syntax_edits(),
            SyntaxDrain::Edits(edits) if edits.len() == 1
        ));
    }

    #[test]
    fn catch_up_overflow_leaves_the_tree_and_version_stale() {
        let mut buf = Buffer::from("fn main() {}\n");
        let snapshot = buf.snapshot_store();
        let mut syntax =
            Syntax::from_snapshot("rust", snapshot.as_ref(), buf.version(), &|| false).unwrap();
        let stale_version = syntax.version();

        for _ in 0..600 {
            buf.insert(0, "//c\n").unwrap();
        }
        assert_eq!(
            syntax.catch_up(&mut buf, Duration::MAX),
            CatchUp::Overflowed
        );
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
    /// a from-scratch attach's layer of the same language. The incremental
    /// seeded reparse (unchanged fence) and the fresh reparse (changed fence)
    /// both have to produce the tree the grammar would build from scratch.
    fn assert_layers_match_fresh(buf: &Buffer, syntax: &Syntax) {
        let mut fresh_buf = Buffer::from(buf.text().as_str());
        let fresh = Syntax::new(syntax.language_name(), &mut fresh_buf).unwrap();
        // Per-region sexps in start-byte order: incremental region maintenance
        // (shift + splice + selective reparse) must produce the same region set
        // and trees that a fresh per-region attach would build.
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
        // Only injecting languages register one, which is the depth bound.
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
        // range set is unchanged. This is the plain in-fence keystroke for
        // which the seeded incremental reparse (TS7-4) must reproduce a fresh
        // parse exactly. (Range *changes* take the same seeded path; other
        // tests pin those.)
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
        // The inline layer spans every paragraph, but a prose edit falls
        // outside every fence, so the rust layer's regions must only shift and
        // never reparse. This is what the TS-7 perf fix (docs §11.1) is for:
        // work proportional to the edit, not the document.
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
        // A lone CR ends a buffer line but no tree-sitter row, so every point
        // handed to tree-sitter has to be in rows. The root's end point shows
        // a drift that the node kinds alone would hide.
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
        // Once the CR is completed to a CRLF, rows are lines again.
        buf.insert(4, "\n").unwrap();
        syntax.sync(&mut buf).unwrap();
        assert!(matches!(
            syntax.take_changed_lines(),
            ChangedLines::Ranges(_)
        ));
    }

    #[test]
    fn a_deferred_parse_of_a_text_with_a_lone_cr_reports_everything_changed() {
        let (mut buf, mut syntax) = rust_buffer("// a\rb\nfn a() {}\nfn b() {}\n");
        let at = buf.text().find("fn b").unwrap();
        buf.insert(at, "//").unwrap();
        syntax.sync_within(&mut buf, Duration::ZERO).unwrap();
        syntax.take_changed_lines();
        let mut done = syntax.fork(&buf).unwrap().run(&|| false).unwrap();
        assert!(syntax.adopt(&mut done));
        assert_eq!(syntax.take_changed_lines(), ChangedLines::All);
        // With nothing new, nothing is reported.
        syntax.sync(&mut buf).unwrap();
        assert_eq!(
            syntax.take_changed_lines(),
            ChangedLines::Ranges(Vec::new())
        );
    }

    /// The forest as `(language, [(start, end, sexp)])`, language order aside:
    /// layers of different languages never overlap, so their order is not
    /// observable, and an incremental forest keeps the order it grew in.
    ///
    /// A region with a syntax error is compared by extent only. Tree-sitter
    /// weighs a repair by its absolute offset when included ranges are set, so
    /// the same erroneous text can be repaired differently once it has moved.
    fn forest(syntax: &Syntax) -> Vec<(String, Vec<(Range, String)>)> {
        let mut layers: Vec<(String, Vec<(Range, String)>)> = syntax
            .layers()
            .iter()
            .map(|layer| {
                let regions = layer.regions.iter().map(|region| {
                    let root = region.tree.root_node();
                    let shape = if root.has_error() {
                        "(error)".to_owned()
                    } else {
                        root.to_sexp()
                    };
                    (region.range, shape)
                });
                assert!(layer.regions.iter().all(|region| !region.dirty));
                (layer.name.clone(), regions.collect())
            })
            .collect();
        layers.sort_by(|a, b| a.0.cmp(&b.0));
        layers
    }

    /// Root, layer set, region ranges (points included) and region trees all
    /// equal what a fresh attach builds.
    fn assert_forest_matches_fresh(buf: &Buffer, syntax: &Syntax) {
        assert!(syntax.is_exact());
        assert_eq!(syntax.version(), buf.version());
        let text = buf.text();
        let mut fresh_buf = Buffer::from(text.as_str());
        let fresh = Syntax::new(syntax.language_name(), &mut fresh_buf).unwrap();
        assert_eq!(syntax.root_sexp(), fresh.root_sexp(), "root of {text:?}");
        assert_eq!(forest(syntax), forest(&fresh), "layers of {text:?}");
    }

    /// Deterministic pseudo-random numbers for the edit storms.
    struct Lcg(u64);

    impl Lcg {
        fn below(&mut self, bound: usize) -> usize {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((self.0 >> 33) as usize) % bound.max(1)
        }
    }

    const MARKDOWN_BITS: [&str; 14] = [
        "x",
        "\n",
        "\n\n",
        "`",
        "*em* ",
        "fn ",
        "```rust\n",
        "```\n",
        "```lua\nlocal x = 1\n```\n",
        "{}",
        "# ",
        "lua",
        "- ",
        "    ",
    ];

    /// One command's worth of edits at several places, submitted in document
    /// order. The buffer applies them last to first, as it does for multiple
    /// carets and for replace-all.
    fn random_batch(rng: &mut Lcg, buf: &mut Buffer) {
        let text = buf.text();
        let mut at = 0;
        let mut ops = Vec::new();
        for _ in 0..1 + rng.below(6) {
            at += rng.below(text.len() / 3 + 2);
            if at > text.len() {
                break;
            }
            match rng.below(3) {
                0 => {
                    let end = (at + 1 + rng.below(12)).min(text.len());
                    if end > at {
                        ops.push(EditOp::Delete { range: at..end });
                        at = end + 1;
                    }
                }
                _ => {
                    ops.push(EditOp::Insert {
                        at,
                        text: MARKDOWN_BITS[rng.below(MARKDOWN_BITS.len())].into(),
                    });
                    at += 1;
                }
            }
        }
        buf.apply(&ops).unwrap();
        if rng.below(8) == 0 {
            buf.commit_undo();
            buf.undo();
        }
    }

    const MARKDOWN_SEED: &str = "# Doc\n\nintro *em* text\n\n```rust\nfn f() { let a = 1; }\n```\n\n\
        mid `code`\n\n```lua\nlocal t = {}\n```\n\n- item *one*\n- item two\n\nend\n";

    #[test]
    fn random_batches_keep_layers_equal_to_a_fresh_parse_after_every_sync() {
        for seed in 0..12 {
            let mut rng = Lcg(seed);
            let (mut buf, mut syntax) = markdown_buffer(MARKDOWN_SEED);
            for _ in 0..25 {
                for _ in 0..1 + rng.below(3) {
                    random_batch(&mut rng, &mut buf);
                }
                syntax.sync(&mut buf).unwrap();
                assert_forest_matches_fresh(&buf, &syntax);
            }
        }
    }

    #[test]
    fn a_replace_all_keeps_the_fence_below_it() {
        let mut text = String::new();
        for i in 0..20 {
            text.push_str(&format!("Paragraph {i} uses foo in *emphasis* text.\n\n"));
        }
        text.push_str("```rust\nfn foo() { let x = 1; }\n```\n");
        let (mut buf, mut syntax) = markdown_buffer(&text);
        let spec = iota_core::search::SearchSpec {
            pattern: "foo".into(),
            ..Default::default()
        };
        buf.replace_all(&spec, "foobarbazquux", None).unwrap();
        syntax.sync(&mut buf).unwrap();
        assert_forest_matches_fresh(&buf, &syntax);
    }

    #[test]
    fn edits_in_two_batches_reach_the_fence_they_landed_in() {
        let (mut buf, mut syntax) =
            markdown_buffer("intro\n\n```rust\nfn main() {}\n```\n\nmid\n\nend\n");
        buf.insert(0, &"long prefix ".repeat(10)).unwrap();
        let at = buf.text().find("main() {}").unwrap() + 8;
        buf.insert(at, " let y = 2; ").unwrap();
        syntax.sync(&mut buf).unwrap();
        assert_forest_matches_fresh(&buf, &syntax);
    }

    #[test]
    fn renaming_a_fence_moves_its_content_to_the_other_layer() {
        let (mut buf, mut syntax) = markdown_buffer("```rust\nlocal x = 1\n```\n\ntext\n");
        buf.delete(3, 7).unwrap();
        buf.insert(3, "lua").unwrap();
        syntax.sync(&mut buf).unwrap();
        assert!(layer(&syntax, "rust").is_none());
        assert!(layer(&syntax, "lua").is_some());
        assert_forest_matches_fresh(&buf, &syntax);

        buf.delete(3, 6).unwrap();
        syntax.sync(&mut buf).unwrap();
        assert!(layer(&syntax, "lua").is_none());
        assert_forest_matches_fresh(&buf, &syntax);
    }

    // ── Budgeted parses ──────────────────────────────────────────────────

    /// Lua whose reparse after an unclosed quote is quadratic.
    fn lua_table(rows: usize) -> String {
        let mut text = String::from("return {\n");
        for i in 0..rows {
            text.push_str(&format!("  [\"key{i}\"] = {{ {i}, \"v\" }},\n"));
        }
        text.push_str("}\n");
        text
    }

    #[test]
    fn an_interrupted_parse_keeps_the_old_tree_at_the_new_offsets() {
        let mut buf = Buffer::from(lua_table(50).as_str());
        let mut syntax = Syntax::new("lua", &mut buf).unwrap();
        let shape = syntax.root_sexp();
        let key = buf.text().find("key40").unwrap();
        let before = syntax.node_at(key, key + 5).unwrap();

        buf.insert(9, "\"").unwrap();
        let synced = syntax.sync_within(&mut buf, Duration::ZERO).unwrap();
        assert_eq!(synced, Synced::Deferred);
        assert!(!syntax.is_exact());
        assert_eq!(syntax.version(), buf.version());
        assert_eq!(syntax.root_sexp(), shape);
        let after = syntax.node_at(key + 1, key + 6).unwrap();
        assert_eq!(
            (after.kind, after.start, after.end),
            (before.kind, before.start + 1, before.end + 1)
        );

        syntax.sync(&mut buf).unwrap();
        assert!(syntax.is_exact());
        assert_matches_fresh(&buf, &syntax);
    }

    #[test]
    fn an_interrupted_overflow_is_lost_until_a_parse_finishes() {
        let (mut buf, mut syntax) = markdown_buffer(MARKDOWN_SEED);
        for _ in 0..600 {
            buf.insert(0, "*c*\n\n").unwrap();
        }
        let synced = syntax.sync_within(&mut buf, Duration::ZERO).unwrap();
        assert_eq!(synced, Synced::Deferred);
        assert!(syntax.is_lost());
        let mut done = syntax.fork(&buf).unwrap().run(&|| false).unwrap();
        // Edits made while the tree is lost still have to reach the fork.
        buf.insert(0, "one more\n\n").unwrap();
        syntax.defer(&mut buf);
        assert!(syntax.adopt(&mut done));
        assert_eq!(syntax.take_changed_lines(), ChangedLines::All);
        syntax.sync(&mut buf).unwrap();
        assert_forest_matches_fresh(&buf, &syntax);
    }

    /// Checks the time bound on the input that needs it: a single lexer call
    /// runs to the end of this buffer, so polling only between parser
    /// operations overshoots several times over.
    #[test]
    fn a_budget_holds_even_when_one_token_spans_the_buffer() {
        struct Counted<'a> {
            text: &'a Buffer,
            reads: Cell<usize>,
        }
        impl ChunkSource for Counted<'_> {
            fn len_bytes(&self) -> usize {
                self.text.len_bytes()
            }
            fn chunk_at_byte(&self, byte: usize) -> (&str, usize) {
                self.reads.set(self.reads.get() + 1);
                self.text.chunk_at_byte(byte)
            }
        }

        let mut buf = Buffer::from(lua_table(4000).as_str());
        let mut syntax = Syntax::new("lua", &mut buf).unwrap();
        buf.insert(9, "\"").unwrap();
        syntax.absorb(&mut buf);
        let counted = Counted {
            text: &buf,
            reads: Cell::new(0),
        };
        // The stop condition counts reads in place of elapsed time, so it
        // triggers inside the token.
        let stop = || counted.reads.get() >= 20;
        assert!(matches!(
            syntax.settle(&counted, &stop),
            Err(Error::Interrupted)
        ));
        assert_eq!(counted.reads.get(), 20, "the refusal ends the reading");
        // The parser is reusable for another text afterwards.
        buf.delete(9, 10).unwrap();
        syntax.sync(&mut buf).unwrap();
        assert_matches_fresh(&buf, &syntax);
    }

    #[test]
    fn a_fork_is_adopted_once_and_only_while_it_is_needed() {
        let (mut buf, mut syntax) = rust_buffer("fn a() {}\nfn b() {}\n");
        buf.insert(0, "/*").unwrap();
        syntax.sync_within(&mut buf, Duration::ZERO).unwrap();
        let fork = syntax.fork(&buf).unwrap();
        assert!(!syntax.outran_fork());
        assert!(matches!(fork.run(&|| true), Err(Error::Interrupted)));

        let mut done = syntax.fork(&buf).unwrap().run(&|| false).unwrap();
        assert!(syntax.adopt(&mut done));
        assert_matches_fresh(&buf, &syntax);

        // A tree some command parsed to completion is kept.
        buf.insert(0, "x").unwrap();
        syntax.sync_within(&mut buf, Duration::ZERO).unwrap();
        let mut done = syntax.fork(&buf).unwrap().run(&|| false).unwrap();
        syntax.sync(&mut buf).unwrap();
        assert!(!syntax.adopt(&mut done));

        // And one from an earlier attach is rejected.
        buf.insert(0, "x").unwrap();
        syntax.sync_within(&mut buf, Duration::ZERO).unwrap();
        let mut done = syntax.fork(&buf).unwrap().run(&|| false).unwrap();
        let mut other = Syntax::new("rust", &mut buf).unwrap();
        buf.insert(0, "x").unwrap();
        other.sync_within(&mut buf, Duration::ZERO).unwrap();
        let _ = other.fork(&buf).unwrap();
        assert!(!other.adopt(&mut done));
    }

    #[test]
    fn a_deferred_parse_reports_rows_in_the_current_frame() {
        let (mut buf, mut syntax) = rust_buffer("fn a() {}\nfn b() {}\nfn c() {}\n");
        // Comments out row 2 only.
        let at = buf.text().find("fn c").unwrap();
        buf.insert(at, "//").unwrap();
        syntax.sync_within(&mut buf, Duration::ZERO).unwrap();
        assert_eq!(
            syntax.take_changed_lines(),
            ChangedLines::Ranges(Vec::new())
        );
        let mut done = syntax.fork(&buf).unwrap().run(&|| false).unwrap();
        buf.insert(0, "\n\n").unwrap();
        syntax.defer(&mut buf);
        assert!(syntax.outran_fork());
        assert!(syntax.adopt(&mut done));
        let ChangedLines::Ranges(rows) = syntax.take_changed_lines() else {
            unreachable!("a one-line change is reported by row");
        };
        assert!(rows.iter().any(|&(first, last)| first <= 4 && last >= 4));
        assert!(rows.iter().all(|&(first, _)| first >= 4), "{rows:?}");
        syntax.sync(&mut buf).unwrap();
        assert_matches_fresh(&buf, &syntax);
    }

    /// Every interleaving the highlighter can produce — deferrals, forks that
    /// are overtaken, abandoned or adopted, blocking syncs in between — ends
    /// at the fresh parse once a sync completes.
    #[test]
    fn random_deferrals_and_forks_converge_to_a_fresh_parse() {
        for seed in 0..12 {
            let mut rng = Lcg(seed + 1000);
            let (mut buf, mut syntax) = markdown_buffer(MARKDOWN_SEED);
            let mut fork: Option<Reparse> = None;
            for _ in 0..40 {
                random_batch(&mut rng, &mut buf);
                match rng.below(6) {
                    0 => {
                        syntax.sync(&mut buf).unwrap();
                        assert_forest_matches_fresh(&buf, &syntax);
                    }
                    1 => {
                        syntax.sync_within(&mut buf, Duration::ZERO).unwrap();
                    }
                    _ => {
                        syntax.defer(&mut buf);
                    }
                }
                let bytes = buf.len_bytes();
                for range in syntax.layers().iter().flat_map(Layer::ranges) {
                    assert!(range.start_byte <= range.end_byte && range.end_byte <= bytes);
                }
                match fork.take() {
                    Some(running) if rng.below(2) == 0 => {
                        let mut done = running.run(&|| false).unwrap();
                        let overtaken = syntax.outran_fork();
                        if syntax.adopt(&mut done) && !overtaken {
                            assert_forest_matches_fresh(&buf, &syntax);
                        }
                    }
                    Some(running) => fork = Some(running),
                    None => fork = Some(syntax.fork(&buf).unwrap()),
                }
            }
            syntax.sync(&mut buf).unwrap();
            assert_forest_matches_fresh(&buf, &syntax);
        }
    }

    /// An interruption at any point of the reconcile leaves a state the next
    /// sync can finish from.
    #[test]
    fn a_parse_interrupted_anywhere_can_be_finished() {
        for patience in (0..400).step_by(7) {
            let (mut buf, mut syntax) = markdown_buffer(MARKDOWN_SEED);
            buf.insert(0, "```\n").unwrap();
            let at = buf.text().find("intro").unwrap();
            buf.insert(at, "*new* ").unwrap();
            syntax.absorb(&mut buf);
            let asked = Cell::new(0);
            let stop = || {
                asked.set(asked.get() + 1);
                asked.get() > patience
            };
            let finished = syntax.settle(&buf, &stop).is_ok();
            assert_eq!(finished, syntax.is_exact());
            syntax.sync(&mut buf).unwrap();
            assert_forest_matches_fresh(&buf, &syntax);
        }
    }
}
