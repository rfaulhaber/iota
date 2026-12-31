//! Damage-driven highlight span tables (docs/treesitter.org §6).
//!
//! One [`Highlighter`] per attached buffer: the compiled highlights query,
//! the attach-time capture → style resolution (Lua policy, resolved once so
//! the render path never crosses the boundary), and a per-line span cache
//! stamped with the buffer version. The renderer drives it through
//! [`refresh`] (sync + invalidate, returning extra damage) and
//! [`line_spans`] (compute-and-cache for the lines it will send).
//!
//! Like the [`syntax`](crate::syntax) store, accessors move state out of the
//! app-data entry and put it back, so no two app-data borrows ever overlap.

use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use iota_core::buffer::{Buffer, BufferId};
use iota_core::damage::Damage;
use iota_core::editor::Editor;
use iota_treesitter::{Capture, ChangedLines, CompiledQuery, Syntax};
use mlua::{Function, Lua, Table};

use crate::{syntax, syntax_jobs};

/// One styled run within a line: byte offsets relative to the line start
/// (EOL excluded) and an interned style id. Gaps between spans render in the
/// client's default style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineSpan {
    pub start: usize,
    pub end: usize,
    pub style: u32,
}

/// How a run is underlined, engine-side (mirrors the protocol's kind set,
/// GU-1, without importing it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnderlineKind {
    Line,
    Curl,
    Dotted,
    Dashed,
    Double,
}

/// A resolved visual style, engine-side. The server converts these into
/// protocol palette entries; `iota-lua` stays protocol-free.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct StyleDef {
    pub fg: Option<(u8, u8, u8)>,
    pub bg: Option<(u8, u8, u8)>,
    pub bold: bool,
    pub italic: bool,
    pub underline: Option<UnderlineKind>,
    pub underline_color: Option<(u8, u8, u8)>,
    pub strikethrough: bool,
    /// The foreground halfway to the background.
    pub dim: bool,
    /// Foreground and background swapped, each filled in by the client first
    /// if the style leaves it out.
    pub reverse: bool,
}

/// A changed-range span this wide or wider invalidates as an open tail
/// rather than line-by-line, bounding per-edit bookkeeping on huge buffers.
const RANGE_TAIL_THRESHOLD: usize = 256;

/// VM-wide style interner. Id 0 is reserved for the client-default style, so
/// interned entries start at 1. The log is append-only (`all[i]` is id
/// `i + 1`), so each connection can track its own high-water mark and ask
/// for everything interned since its last look via [`styles_since`],
/// independently of what any other connection has already seen (HL-4).
/// Growth is bounded in practice: styles come from theme policy resolving a
/// fixed vocabulary of highlight captures, not from user input.
#[derive(Debug, Default)]
struct StyleRegistry {
    ids: HashMap<StyleDef, u32>,
    all: Vec<StyleDef>,
}

impl StyleRegistry {
    fn intern(&mut self, def: StyleDef) -> u32 {
        if let Some(&id) = self.ids.get(&def) {
            return id;
        }
        let id = self.ids.len() as u32 + 1;
        self.ids.insert(def, id);
        self.all.push(def);
        id
    }
}

/// Compiled query + resolved style map for one language — the root's
/// highlight state and, per injected language, each layer's (TS7-5).
struct LangHighlight {
    query: Arc<CompiledQuery>,
    /// Capture name → interned style id; unmapped captures render default.
    styles: HashMap<String, u32>,
}

/// Per-buffer highlight state.
struct Highlighter {
    root: LangHighlight,
    /// Highlight state per injected-language layer, resolved lazily the first
    /// time a layer of that language is seen in [`refresh`] (TS7-5: `&Lua` is
    /// available there but not in [`line_spans`]). `None` marks a language
    /// whose grammar ships no highlights query: its layer renders root-styled.
    layers: HashMap<String, Option<LangHighlight>>,
    /// Line → spans, valid only for the buffer version stamped below.
    cache: HashMap<usize, Vec<LineSpan>>,
    version: Option<u64>,
}

#[derive(Default)]
struct HighlightStore {
    map: HashMap<BufferId, Highlighter>,
    /// Buffers whose whole viewport must be resent: attaching or detaching a
    /// language restyles everything without producing buffer damage.
    repaint: HashSet<BufferId>,
    /// Buffers whose tree a background parse replaced since the last refresh.
    replaced: HashSet<BufferId>,
    /// Per buffer, how often its lines were restyled without an edit; see
    /// [`epoch`].
    epochs: HashMap<BufferId, u64>,
}

fn with_store<R>(lua: &Lua, f: impl FnOnce(&mut HighlightStore) -> R) -> R {
    if let Some(mut store) = lua.app_data_mut::<HighlightStore>() {
        return f(&mut store);
    }
    let mut store = HighlightStore::default();
    let result = f(&mut store);
    lua.set_app_data(store);
    result
}

/// Build highlight state for `id` after a language attach. A language with
/// no bundled highlights query gets no highlighter, so its spans fall back to
/// the default style, and callers can feature-test for that. Raises on a
/// malformed theme spec (programmer error); policy being absent entirely
/// (core Lua not loaded) just resolves nothing.
pub(crate) fn attach(lua: &Lua, id: BufferId, language: &str) -> mlua::Result<()> {
    // A reparse of the previous attachment has nothing left to finish.
    syntax_jobs::forget(lua, id);
    with_store(lua, |store| {
        store.map.remove(&id);
        store.repaint.insert(id);
    });
    let Some(source) = iota_treesitter::highlights_query(language) else {
        return Ok(());
    };
    let query = syntax::cached_query(lua, language, source)?;
    let styles = resolve_styles(lua, &query)?;
    with_store(lua, |store| {
        store.map.insert(
            id,
            Highlighter {
                root: LangHighlight { query, styles },
                layers: HashMap::new(),
                cache: HashMap::new(),
                version: None,
            },
        );
    });
    Ok(())
}

/// Drop `id`'s highlight state (language detach).
pub(crate) fn detach(lua: &Lua, id: BufferId) {
    with_store(lua, |store| {
        if store.map.remove(&id).is_some() {
            store.repaint.insert(id);
        }
    });
}

/// Note that a background parse replaced `id`'s tree, so the next
/// [`refresh`] restyles lines at a version its windows have already drawn.
pub(crate) fn replaced(lua: &Lua, id: BufferId) {
    with_store(lua, |store| store.replaced.insert(id));
}

/// A counter that moves whenever `id`'s lines are restyled without an edit: an
/// attach, a detach, or a parse that finished after its text was drawn. The
/// first window to refresh drains the damage, and the buffer version does not
/// move, so this is what tells the other windows to redraw.
pub fn epoch(lua: &Lua, id: BufferId) -> u64 {
    with_store(lua, |store| store.epochs.get(&id).copied().unwrap_or(0))
}

/// Resolve the query's capture names to interned style ids through Lua
/// policy: one bulk call to `iota.syntax.styles_for(names)` (HL-3).
fn resolve_styles(lua: &Lua, query: &CompiledQuery) -> mlua::Result<HashMap<String, u32>> {
    let Some(styles_for) = policy_styles_for(lua) else {
        return Ok(HashMap::new());
    };
    let names = lua.create_sequence_from(query.capture_names().iter().copied())?;
    let specs: Table = styles_for.call(names)?;

    let mut defs = Vec::new();
    for pair in specs.pairs::<String, Table>() {
        let (name, spec) = pair?;
        defs.push((name, parse_spec(&spec)?));
    }
    let mut out = HashMap::new();
    if let Some(mut registry) = lua.app_data_mut::<StyleRegistry>() {
        for (name, def) in defs {
            out.insert(name, registry.intern(def));
        }
        return Ok(out);
    }
    let mut registry = StyleRegistry::default();
    for (name, def) in defs {
        out.insert(name, registry.intern(def));
    }
    lua.set_app_data(registry);
    Ok(out)
}

/// Resolve one theme group name to an interned style id through Lua policy
/// (`iota.syntax.style_for_group`). Overlays use this path for styles that do
/// not come from captures (docs/search.org §5): same registry, same
/// style-table push, no query vocabulary. `None` when policy or the group is
/// absent, and the span then degrades to unpainted, like an unmapped capture.
pub fn style_for_group(lua: &Lua, group: &str) -> mlua::Result<Option<u32>> {
    let Some(func) = policy_style_for_group(lua) else {
        return Ok(None);
    };
    let spec: Option<Table> = func.call(group)?;
    let Some(spec) = spec else {
        return Ok(None);
    };
    let def = parse_spec(&spec)?;
    Ok(Some(intern(lua, def)))
}

fn policy_style_for_group(lua: &Lua) -> Option<Function> {
    let iota: Table = lua.globals().get("iota").ok()?;
    let syntax_table: Table = iota.get("syntax").ok()?;
    syntax_table.get::<Function>("style_for_group").ok()
}

/// Create the VM-wide style registry ahead of any interning. Every intern
/// path below can still create it lazily, but a lazy creation runs
/// `set_app_data`, which panics while *any* app data is borrowed, and a
/// render resolves styles between editor borrows. Installing the registry at
/// bootstrap makes that path unreachable in a served runtime; the lazy
/// fallback remains for bare fixtures that skip the install.
pub fn install(lua: &Lua) {
    if lua.app_data_ref::<StyleRegistry>().is_none() {
        lua.set_app_data(StyleRegistry::default());
    }
}

/// Intern one style through the VM-wide registry, creating it on first use
/// (lazily, as `resolve_styles` does for its batch).
fn intern(lua: &Lua, def: StyleDef) -> u32 {
    if let Some(mut registry) = lua.app_data_mut::<StyleRegistry>() {
        return registry.intern(def);
    }
    let mut registry = StyleRegistry::default();
    let id = registry.intern(def);
    lua.set_app_data(registry);
    id
}

/// Resolve highlight state for an injected-language layer (TS7-5), the cold
/// path taken once per language on first sight. `None` when the language ships
/// no highlights query, or when policy resolution fails; the layer then
/// renders root-styled rather than aborting a render (`refresh` cannot raise).
fn resolve_layer(lua: &Lua, language: &str) -> Option<LangHighlight> {
    let source = iota_treesitter::highlights_query(language)?;
    let query = syntax::cached_query(lua, language, source).ok()?;
    let styles = resolve_styles(lua, &query).ok()?;
    Some(LangHighlight { query, styles })
}

fn policy_styles_for(lua: &Lua) -> Option<Function> {
    let iota: Table = lua.globals().get("iota").ok()?;
    let syntax_table: Table = iota.get("syntax").ok()?;
    syntax_table.get::<Function>("styles_for").ok()
}

/// Parse a theme spec table: `{ fg = "#rrggbb", bg = "#rrggbb", bold = true,
/// italic = true, underline = true, underline_color = "#rrggbb",
/// strikethrough = true, dim = true, reverse = true }`. `underline` also
/// accepts a kind string — `"line"`, `"curl"`, `"dotted"`, `"dashed"`,
/// `"double"` — with `true` meaning `"line"`. Malformed colors and unknown
/// kinds raise.
fn parse_spec(spec: &Table) -> mlua::Result<StyleDef> {
    let color = |key: &str| -> mlua::Result<Option<(u8, u8, u8)>> {
        match spec.get::<Option<String>>(key)? {
            Some(hex) => parse_hex(&hex).map(Some).ok_or_else(|| {
                mlua::Error::external(format!("malformed color for `{key}`: {hex:?}"))
            }),
            None => Ok(None),
        }
    };
    let underline = match spec.get::<Option<mlua::Value>>("underline")? {
        None => None,
        Some(mlua::Value::Boolean(on)) => on.then_some(UnderlineKind::Line),
        Some(mlua::Value::String(kind)) => Some(match &*kind.to_str()? {
            "line" => UnderlineKind::Line,
            "curl" => UnderlineKind::Curl,
            "dotted" => UnderlineKind::Dotted,
            "dashed" => UnderlineKind::Dashed,
            "double" => UnderlineKind::Double,
            other => {
                return Err(mlua::Error::external(format!(
                    "unknown underline kind: {other:?}"
                )));
            }
        }),
        Some(other) => {
            return Err(mlua::Error::external(format!(
                "`underline` must be a boolean or kind string, got {}",
                other.type_name()
            )));
        }
    };
    Ok(StyleDef {
        fg: color("fg")?,
        bg: color("bg")?,
        bold: spec.get::<Option<bool>>("bold")?.unwrap_or(false),
        italic: spec.get::<Option<bool>>("italic")?.unwrap_or(false),
        underline,
        underline_color: color("underline_color")?,
        strikethrough: spec.get::<Option<bool>>("strikethrough")?.unwrap_or(false),
        dim: spec.get::<Option<bool>>("dim")?.unwrap_or(false),
        reverse: spec.get::<Option<bool>>("reverse")?.unwrap_or(false),
    })
}

fn parse_hex(hex: &str) -> Option<(u8, u8, u8)> {
    let hex = hex.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let byte = |range: std::ops::Range<usize>| u8::from_str_radix(hex.get(range)?, 16).ok();
    Some((byte(0..2)?, byte(2..4)?, byte(4..6)?))
}

/// Sync `id`'s tree and invalidate cached spans against `damage` (the render
/// damage the caller drained) plus the reparse's changed lines. Returns the
/// *extra* damage (lines whose highlighting changed without a text edit)
/// for the caller to merge into its delta (HL-2, HL-5). Cheap no-op for
/// buffers with no syntax attached.
///
/// The sync has a time budget when background parsing is installed
/// ([`syntax_jobs::sync_for_render`]). A parse that exceeds it leaves the
/// previous structure at the new offsets, which colors all but the edited
/// text correctly until the finished tree lands.
pub fn refresh(lua: &Lua, id: BufferId, damage: &Damage) -> Damage {
    let mut extra = Damage::default();
    let (repaint, replaced) = with_store(lua, |store| {
        (store.repaint.remove(&id), store.replaced.remove(&id))
    });
    if repaint {
        extra.from = Some(0);
        bump_epoch(lua, id);
    }
    let Some(mut hl) = with_store(lua, |store| store.map.remove(&id)) else {
        return extra;
    };
    let Some(mut syn) = syntax::take(lua, id) else {
        with_store(lua, |store| store.map.insert(id, hl));
        return extra;
    };

    let late = replaced || !syn.is_exact();
    let synced = {
        let mut editor = lua.app_data_mut::<Editor>();
        editor
            .as_mut()
            .and_then(|e| e.buffer_mut(id))
            .map(|buffer| {
                syntax_jobs::sync_for_render(lua, id, &mut syn, buffer).map(|()| buffer.version())
            })
    };
    match synced {
        Some(Ok(version)) => {
            let changed = syn.take_changed_lines();
            // Windows may hold this version already, drawn from an older
            // structure, or unstyled if there was no version yet.
            let drawn = hl.version.is_none_or(|drawn| drawn == version);
            if (late || drawn) && !repaint && changed != ChangedLines::Ranges(Vec::new()) {
                bump_epoch(lua, id);
            }
            match changed {
                ChangedLines::All => {
                    hl.cache.clear();
                    extra.from = Some(0);
                }
                ChangedLines::Ranges(ranges) => {
                    for (first, last) in ranges {
                        if last.saturating_sub(first) >= RANGE_TAIL_THRESHOLD {
                            hl.cache.retain(|&line, _| line < first);
                            extra.from = Some(extra.from.map_or(first, |f| f.min(first)));
                        } else {
                            for line in first..=last {
                                hl.cache.remove(&line);
                                extra.lines.insert(line);
                            }
                        }
                    }
                }
            }
            // The caller's damage: edited lines shift span offsets even when
            // the tree's structure is unchanged.
            hl.cache
                .retain(|&line, _| !damage.contains(line) && !extra.contains(line));
            hl.version = Some(version);
            if syn.is_lost() {
                hl.cache.clear();
                hl.version = None;
            }
        }
        Some(Err(err)) => {
            // A failed reparse leaves the old tree; render unstyled rather
            // than wrong (stale offsets against new text).
            log::warn!("highlight sync failed: {err}");
            hl.cache.clear();
            hl.version = None;
        }
        None => {
            hl.cache.clear();
            hl.version = None;
        }
    }

    // Resolve highlight state for any newly-seen injected language (TS7-5).
    // `sync` reconciled the forest above, so `syn.layers()` is current; this
    // is where `&Lua` is available for the policy crossing, not `line_spans`.
    let layer_langs: Vec<String> = syn
        .layers()
        .iter()
        .map(|layer| layer.language().to_owned())
        .filter(|lang| !hl.layers.contains_key(lang))
        .collect();
    for lang in layer_langs {
        let resolved = resolve_layer(lua, &lang);
        hl.layers.insert(lang, resolved);
    }

    syntax::put(lua, id, syn);
    with_store(lua, |store| store.map.insert(id, hl));
    extra
}

fn bump_epoch(lua: &Lua, id: BufferId) {
    with_store(lua, |store| *store.epochs.entry(id).or_default() += 1);
}

/// Spans for each requested line, computing and caching the missing ones.
/// `None` when the buffer has no highlighter (the caller renders unstyled).
/// The caller must [`refresh`] first; a version mismatch yields default
/// styling for the affected lines instead of stale spans.
pub fn line_spans(
    lua: &Lua,
    id: BufferId,
    lines: &[usize],
) -> Option<HashMap<usize, Vec<LineSpan>>> {
    let mut hl = with_store(lua, |store| store.map.remove(&id))?;
    let Some(syn) = syntax::take(lua, id) else {
        with_store(lua, |store| store.map.insert(id, hl));
        return None;
    };

    let missing: Vec<usize> = lines
        .iter()
        .copied()
        .filter(|line| !hl.cache.contains_key(line))
        .collect();
    if !missing.is_empty() {
        let editor = lua.app_data_ref::<Editor>();
        if let Some(buffer) = editor.as_ref().and_then(|e| e.buffer(id))
            && hl.version == Some(buffer.version())
            && syn.version() == buffer.version()
        {
            let computed = compute_lines(&syn, &hl, buffer, &missing);
            for (line, spans) in computed {
                hl.cache.insert(line, spans);
            }
        }
    }

    let out = lines
        .iter()
        .map(|&line| (line, hl.cache.get(&line).cloned().unwrap_or_default()))
        .collect();

    syntax::put(lua, id, syn);
    with_store(lua, |store| store.map.insert(id, hl));
    Some(out)
}

/// Styles interned since `mark` (a prior call's returned high-water mark),
/// plus the mark to pass next time. Each connection keeps its own mark, so a
/// fresh connection (mark 0) replays the whole backlog while an
/// already-caught-up one gets only what's new; the server pushes these as a
/// style-table update before the render message referencing them. `mark` is
/// clamped defensively; it should never exceed the log's length, since it
/// only ever comes from this function's own return value.
pub fn styles_since(lua: &Lua, mark: u32) -> (Vec<(u32, StyleDef)>, u32) {
    let Some(registry) = lua.app_data_ref::<StyleRegistry>() else {
        return (Vec::new(), mark);
    };
    let start = (mark as usize).min(registry.all.len());
    let new = registry.all[start..]
        .iter()
        .enumerate()
        .map(|(i, &def)| ((start + i) as u32 + 1, def))
        .collect();
    (new, registry.all.len() as u32)
}

/// Bytes of one line that get syntax highlighting; the rest renders in the
/// default style. A whole line is resent whenever anything on it changes, so
/// its styled runs are a per-keystroke cost of querying, encoding, decoding
/// and drawing. Measured on one-line JSON of 100 KB to 1 MB: 7–8 ms to render
/// and encode, half a frame, against 13–15 ms at twice this cap, and no bound
/// without a cap. Only generated and minified text has such lines.
const STYLED_LINE_MAX: usize = 32 * 1024;

/// Spans for the missing lines: the root's captures first, then each injected
/// layer's over its intersecting lines (TS7-6). One query run per source over
/// each stretch of lines; captures are clamped per intersecting line and
/// painted in result order, later paint winning (HL-6), so layer spans
/// override the root's `@none` fence interiors with no new paint machinery.
fn compute_lines(
    syn: &Syntax,
    hl: &Highlighter,
    buffer: &Buffer,
    lines: &[usize],
) -> HashMap<usize, Vec<LineSpan>> {
    let mut extents = line_extents(buffer, lines);
    extents.sort_unstable();
    // A stretch ends at a line too long to style whole, so that no query runs
    // over the part of it that is skipped.
    let mut stretches: Vec<Vec<LineExtent>> = Vec::new();
    let mut open = false;
    for (line, start, end) in extents {
        let mut styled = (line, start, end.min(start + STYLED_LINE_MAX));
        while !buffer.is_char_boundary(styled.2) {
            styled.2 -= 1;
        }
        match stretches.last_mut() {
            Some(stretch) if open => stretch.push(styled),
            _ => stretches.push(vec![styled]),
        }
        open = styled.2 == end;
    }

    let mut out = HashMap::new();
    for stretch in &stretches {
        let (Some(&(_, lo, _)), Some(&(.., hi))) = (stretch.first(), stretch.last()) else {
            continue;
        };
        let mut paints: Vec<Vec<Paint>> = vec![Vec::new(); stretch.len()];
        if let Ok(captures) = syn.captures(&hl.root.query, buffer, Some((lo, hi))) {
            paint_captures(&mut paints, stretch, &captures, &hl.root.styles);
        }

        // Layers after the root, discovery order: later paint wins (HL-6), so a
        // fenced-code / inline layer overrides the root's fence-interior `@none`.
        for layer in syn.layers() {
            if !layer
                .ranges()
                .iter()
                .any(|range| range.start_byte < hi && range.end_byte > lo)
            {
                continue;
            }
            let Some(Some(state)) = hl.layers.get(layer.language()) else {
                continue;
            };
            if let Ok(captures) = layer.captures(&state.query, buffer, Some((lo, hi))) {
                paint_captures(&mut paints, stretch, &captures, &state.styles);
            }
        }

        for (&(line, ..), paints) in stretch.iter().zip(&paints) {
            let mut spans = Vec::new();
            paint_all(&mut spans, paints);
            coalesce(&mut spans);
            out.insert(line, spans);
        }
    }
    out
}

/// Clamp each capture to every line it intersects and queue its paint there.
/// Shared by the root and each layer so the merge is one code path. `lines`
/// ascend; `paints` runs parallel to it.
fn paint_captures(
    paints: &mut [Vec<Paint>],
    lines: &[LineExtent],
    captures: &[Capture<'_>],
    styles: &HashMap<String, u32>,
) {
    for capture in captures {
        // `@none` is nvim's "explicitly no highlight": clear any paint under
        // it rather than skip. Markdown captures `(fenced_code_block)
        // @text.literal` over the whole block *and* `(code_fence_content)
        // @none` over the interior; without honoring @none the outer literal
        // leaks onto the interior, so it would never be bare for a layer to
        // repaint (TS7-6). An unknown-language fence would also render literal
        // rather than plain.
        let style = if capture.name == "none" {
            None
        } else {
            match styles.get(capture.name) {
                Some(&style) => Some(style),
                None => continue,
            }
        };
        let first = lines.partition_point(|&(.., end)| end <= capture.start);
        for (&(_, start, end), paints) in lines[first..].iter().zip(&mut paints[first..]) {
            if start >= capture.end {
                break;
            }
            paints.push(Paint {
                start: capture.start.max(start) - start,
                end: capture.end.min(end).saturating_sub(start),
                style,
            });
        }
    }
}

/// One stretch of a line to restyle: laid down in `style`, or cleared back to
/// the default when there is none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Paint {
    pub start: usize,
    pub end: usize,
    pub style: Option<u32>,
}

/// Lay `paints` over `spans` in order: each covers whatever it overlaps, so
/// the latest paint wins and earlier ones survive where nothing covers them.
/// This is the HL-6 merge primitive, shared by capture painting (root, then
/// injection layers), diagnostics and the server's view-overlay pass
/// (docs/search.org §5), so the merge stays one code path. `spans` must be
/// disjoint; the result is disjoint and ascending. Touching runs of one style
/// are left separate.
///
/// One sweep over the starts, with the paints covering the current position in
/// a heap: O(n log n) however many of them share a line.
pub fn paint_all(spans: &mut Vec<LineSpan>, paints: &[Paint]) {
    if paints.is_empty() {
        return;
    }
    let mut layers: Vec<Paint> = spans
        .iter()
        .map(|span| Paint {
            start: span.start,
            end: span.end,
            style: Some(span.style),
        })
        .collect();
    layers.extend(paints.iter().filter(|paint| paint.start < paint.end));
    let mut by_start: Vec<usize> = (0..layers.len()).collect();
    by_start.sort_by_key(|&index| layers[index].start);

    spans.clear();
    // The indices of the paints covering `at`, latest on top. One that ended
    // is dropped when it reaches the top.
    let mut covering: BinaryHeap<usize> = BinaryHeap::new();
    let mut upcoming = by_start.into_iter().peekable();
    let mut at = 0;
    // The paint the last span came from, for as long as nothing interrupts it.
    let mut running = None;
    loop {
        while covering.peek().is_some_and(|&top| layers[top].end <= at) {
            covering.pop();
        }
        let next = upcoming.peek().map(|&index| layers[index].start);
        let Some(&top) = covering.peek() else {
            let Some(next) = next else { break };
            at = next;
            while let Some(index) = upcoming.next_if(|&index| layers[index].start == at) {
                covering.push(index);
            }
            continue;
        };
        let until = next.map_or(layers[top].end, |next| next.min(layers[top].end));
        if until > at {
            match spans.last_mut() {
                Some(last) if running == Some(top) && last.end == at => last.end = until,
                _ => spans.extend(layers[top].style.map(|style| LineSpan {
                    start: at,
                    end: until,
                    style,
                })),
            }
            running = Some(top);
            at = until;
        }
        while let Some(index) = upcoming.next_if(|&index| layers[index].start <= at) {
            covering.push(index);
        }
    }
}

/// A line's index and the byte range of its content, line ending excluded.
pub type LineExtent = (usize, usize, usize);

/// The extents of `lines`, in the order given.
pub fn line_extents(buffer: &Buffer, lines: &[usize]) -> Vec<LineExtent> {
    let mut extents = Vec::with_capacity(lines.len());
    for &line in lines {
        let Ok(start) = buffer.line_to_byte(line) else {
            continue;
        };
        let content = buffer
            .line(line)
            .map(|text| text.trim_end_matches(['\n', '\r']).len())
            .unwrap_or(0);
        extents.push((line, start, start + content));
    }
    extents
}

/// Paint buffer-offset `ranges` (sorted by start) onto the per-line spans of
/// `lines` (ascending), clamped to each line's content.
pub fn paint_ranges(
    map: &mut HashMap<usize, Vec<LineSpan>>,
    lines: &[LineExtent],
    ranges: &[(Range<usize>, u32)],
) {
    let mut paints = Vec::new();
    let mut base = 0;
    for &(line, start, end) in lines {
        while base < ranges.len() && ranges[base].0.end <= start {
            base += 1;
        }
        paints.clear();
        for (range, style) in &ranges[base..] {
            if range.start >= end {
                break;
            }
            if range.end <= start {
                continue;
            }
            paints.push(Paint {
                start: range.start.max(start) - start,
                end: range.end.min(end) - start,
                style: Some(*style),
            });
        }
        if !paints.is_empty() {
            paint_all(map.entry(line).or_default(), &paints);
        }
    }
}

/// Sort by start and merge adjacent runs sharing a style.
fn coalesce(spans: &mut Vec<LineSpan>) {
    spans.sort_by_key(|span| span.start);
    let mut merged: Vec<LineSpan> = Vec::with_capacity(spans.len());
    for &span in spans.iter() {
        match merged.last_mut() {
            Some(last) if last.end == span.start && last.style == span.style => {
                last.end = span.end;
            }
            _ => merged.push(span),
        }
    }
    *spans = merged;
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::Arc;

    use tokio::runtime::Handle;

    use super::*;
    use crate::buffer::BufferHandle;
    use crate::command::Dispatcher;
    use crate::runtime::LuaRuntime;
    use crate::scheduler::Scheduler;
    use crate::ui;

    fn span(start: usize, end: usize, style: u32) -> LineSpan {
        LineSpan { start, end, style }
    }

    fn paint(start: usize, end: usize, style: u32) -> Paint {
        Paint {
            start,
            end,
            style: Some(style),
        }
    }

    /// A runtime with the full core policy layer loaded and one buffer,
    /// exposed to Lua as the global `buf`.
    fn setup(text: &str) -> (LuaRuntime, BufferId) {
        let mut editor = Editor::new();
        let id = editor.create_buffer_from_text(text);

        let runtime = LuaRuntime::new(editor).unwrap();
        ui::install(runtime.lua()).unwrap();
        crate::register::install(runtime.lua()).unwrap();
        let dispatcher = Dispatcher::new(Arc::new(Scheduler::new(Handle::current())));
        dispatcher.install(runtime.lua()).unwrap();
        crate::keymap::install(runtime.lua()).unwrap();

        runtime
            .lua()
            .globals()
            .set("buf", BufferHandle::new(id))
            .unwrap();
        (runtime, id)
    }

    fn take_buffer_damage(runtime: &LuaRuntime, id: BufferId) -> Damage {
        let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
        editor.buffer_mut(id).unwrap().take_damage()
    }

    #[tokio::test]
    async fn attach_resolves_theme_styles_and_repaints() {
        let (runtime, id) = setup("fn main() { let x = 1; }\n");
        runtime.exec(r#"buf:set_language("rust")"#).unwrap();

        let damage = take_buffer_damage(&runtime, id);
        let extra = refresh(runtime.lua(), id, &damage);
        assert_eq!(extra.from, Some(0), "attach must force a full repaint");

        let spans = line_spans(runtime.lua(), id, &[0]).expect("highlighter attached");
        let line = &spans[&0];
        assert!(!line.is_empty(), "expected styled spans on line 0");
        let keyword = line.iter().find(|s| s.start == 0).expect("span at `fn`");
        assert!(keyword.end >= 2 && keyword.style > 0, "{keyword:?}");
        // `main` (bytes 3..7) resolves through a different group than `fn`.
        let name = line
            .iter()
            .find(|s| s.start == 3 && s.end == 7)
            .expect("span over `main`");
        assert_ne!(name.style, keyword.style);

        let (new, _) = styles_since(runtime.lua(), 0);
        assert!(
            new.iter().any(|(sid, _)| *sid == keyword.style),
            "keyword style must be queued for the style table"
        );
    }

    #[tokio::test]
    async fn edits_recompute_spans_at_shifted_offsets() {
        let (runtime, id) = setup("fn main() {}\n");
        runtime.exec(r#"buf:set_language("rust")"#).unwrap();
        let damage = take_buffer_damage(&runtime, id);
        refresh(runtime.lua(), id, &damage);
        let before = line_spans(runtime.lua(), id, &[0]).unwrap()[&0].clone();

        runtime.exec(r#"buf:insert(0, "// c\n")"#).unwrap();
        let damage = take_buffer_damage(&runtime, id);
        refresh(runtime.lua(), id, &damage);
        let spans = line_spans(runtime.lua(), id, &[0, 1]).unwrap();
        assert!(
            !spans[&0].is_empty(),
            "the comment line should be styled: {spans:?}"
        );
        assert_eq!(
            spans[&1], before,
            "`fn main` moved down one line with identical line-relative spans"
        );
    }

    #[tokio::test]
    async fn cross_line_reparse_damage_reaches_the_caller() {
        let (runtime, id) = setup("fn a() {}\nfn b() {}\nfn c() {}\n");
        runtime.exec(r#"buf:set_language("rust")"#).unwrap();
        let damage = take_buffer_damage(&runtime, id);
        refresh(runtime.lua(), id, &damage);
        let _ = line_spans(runtime.lua(), id, &[0, 1, 2]);

        // `/*` on line 0 recolors lines the edit never touched; the extra
        // damage must cover them or clients keep stale colors (HL-2/HL-5).
        runtime.exec(r#"buf:insert(0, "/*")"#).unwrap();
        let damage = take_buffer_damage(&runtime, id);
        let extra = refresh(runtime.lua(), id, &damage);
        assert!(
            extra.contains(2),
            "expected line 2 in highlight damage: {extra:?}"
        );
        let spans = line_spans(runtime.lua(), id, &[2]).unwrap();
        assert!(
            !spans[&2].is_empty(),
            "line 2 should now be styled as comment: {spans:?}"
        );
    }

    #[tokio::test]
    async fn detach_repaints_and_reports_no_highlighter() {
        let (runtime, id) = setup("fn main() {}\n");
        runtime.exec(r#"buf:set_language("rust")"#).unwrap();
        let damage = take_buffer_damage(&runtime, id);
        refresh(runtime.lua(), id, &damage);
        assert!(line_spans(runtime.lua(), id, &[0]).is_some());

        runtime.exec("buf:set_language(nil)").unwrap();
        let extra = refresh(runtime.lua(), id, &Damage::default());
        assert_eq!(extra.from, Some(0), "detach must force a full repaint");
        assert!(line_spans(runtime.lua(), id, &[0]).is_none());
    }

    #[tokio::test]
    async fn missing_policy_degrades_to_default_styling() {
        // No keymap/core Lua loaded: `iota.syntax.styles_for` is absent, so
        // attach resolves nothing and every line renders default-styled.
        let mut editor = Editor::new();
        let id = editor.create_buffer_from_text("fn main() {}\n");
        let runtime = LuaRuntime::new(editor).unwrap();
        runtime
            .lua()
            .globals()
            .set("buf", BufferHandle::new(id))
            .unwrap();
        runtime.exec(r#"buf:set_language("rust")"#).unwrap();

        let extra = refresh(runtime.lua(), id, &Damage::default());
        assert_eq!(extra.from, Some(0));
        let spans = line_spans(runtime.lua(), id, &[0]).expect("highlighter still attaches");
        assert!(spans[&0].is_empty(), "no theme → no styled spans");
        assert!(styles_since(runtime.lua(), 0).0.is_empty());
    }

    // ── TS-7: injection layer highlighting ───────────────────────────────

    /// Attach `language` to a fresh buffer in the same VM and return its
    /// line-0 spans — used to read a reference style (e.g. rust's keyword id)
    /// the interner shares VM-wide with an injected layer of the same language.
    fn attach_and_spans(
        runtime: &LuaRuntime,
        text: &str,
        language: &str,
        line: usize,
    ) -> Vec<LineSpan> {
        let id = {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            editor.create_buffer_from_text(text)
        };
        runtime
            .lua()
            .globals()
            .set("ref_buf", BufferHandle::new(id))
            .unwrap();
        runtime
            .exec(&format!(r#"ref_buf:set_language({language:?})"#))
            .unwrap();
        let damage = take_buffer_damage(runtime, id);
        refresh(runtime.lua(), id, &damage);
        line_spans(runtime.lua(), id, &[line]).unwrap()[&line].clone()
    }

    #[tokio::test]
    async fn a_line_past_the_cap_keeps_its_tail_unstyled() {
        // Three bytes, then two-byte characters: the cap falls inside one.
        let long = format!("[ \"{}\", \"tail\"]", "é".repeat(STYLED_LINE_MAX));
        let (runtime, id) = setup(&format!("[true]\n{long}\n[true]\n"));
        runtime.exec(r#"buf:set_language("json")"#).unwrap();
        let damage = take_buffer_damage(&runtime, id);
        refresh(runtime.lua(), id, &damage);

        let spans = line_spans(runtime.lua(), id, &[0, 1, 2]).unwrap();
        assert!(!spans[&0].is_empty());
        assert_eq!(spans[&0], spans[&2], "the lines around it are styled whole");
        let end = spans[&1].last().unwrap().end;
        assert!(end <= STYLED_LINE_MAX && end > STYLED_LINE_MAX - 4, "{end}");
        assert!(long.is_char_boundary(end));
    }

    #[tokio::test]
    async fn a_fenced_code_layer_paints_the_keyword_style() {
        // Line 0: ```rust   Line 1: fn main() {}   Line 2: ```
        let (runtime, id) = setup("```rust\nfn main() {}\n```\n");
        runtime.exec(r#"buf:set_language("markdown")"#).unwrap();
        let damage = take_buffer_damage(&runtime, id);
        refresh(runtime.lua(), id, &damage);

        let spans = line_spans(runtime.lua(), id, &[1]).unwrap();
        let line1 = &spans[&1];
        assert!(
            !line1.is_empty(),
            "the fence interior must carry layer spans over the root's @none: {line1:?}"
        );
        let fn_kw = line1
            .iter()
            .find(|s| s.start == 0 && s.end == 2)
            .expect("`fn` keyword span at bytes 0..2 inside the fence");
        let name = line1
            .iter()
            .find(|s| s.start == 3 && s.end == 7)
            .expect("`main` span at bytes 3..7 inside the fence");
        assert_ne!(fn_kw.style, name.style, "keyword and function differ");

        // The layer's `fn` shares the VM-wide keyword style with a real rust
        // buffer: the injected layer resolves the same theme policy.
        let rust = attach_and_spans(&runtime, "fn other() {}\n", "rust", 0);
        let rust_kw = rust
            .iter()
            .find(|s| s.start == 0 && s.end == 2)
            .expect("rust `fn` keyword span");
        assert_eq!(
            fn_kw.style, rust_kw.style,
            "fenced rust must paint the same keyword style as a rust buffer"
        );
    }

    #[tokio::test]
    async fn inline_emphasis_gets_the_italic_style() {
        // `*word*` is bytes 5..11; the word itself is 6..10.
        let (runtime, id) = setup("text *word* end\n");
        runtime.exec(r#"buf:set_language("markdown")"#).unwrap();
        let damage = take_buffer_damage(&runtime, id);
        refresh(runtime.lua(), id, &damage);
        let spans = line_spans(runtime.lua(), id, &[0]).unwrap();

        let italic: HashSet<u32> = styles_since(runtime.lua(), 0)
            .0
            .iter()
            .filter(|(_, def)| def.italic)
            .map(|(sid, _)| *sid)
            .collect();
        assert!(
            !italic.is_empty(),
            "the theme should intern an italic style"
        );
        assert!(
            spans[&0]
                .iter()
                .any(|s| s.start < 10 && s.end > 6 && italic.contains(&s.style)),
            "the emphasized word should be italic via the inline layer: {:?}",
            spans[&0]
        );
    }

    #[tokio::test]
    async fn an_unknown_fence_language_leaves_its_interior_unstyled() {
        // Line 1 `+[-]` sits in a ```brainfuck fence with no grammar: no layer
        // spawns and the root captures the content as @none, so it stays bare.
        let (runtime, id) = setup("```brainfuck\n+[-]\n```\n");
        runtime.exec(r#"buf:set_language("markdown")"#).unwrap();
        let damage = take_buffer_damage(&runtime, id);
        refresh(runtime.lua(), id, &damage);
        let spans = line_spans(runtime.lua(), id, &[1]).unwrap();
        assert!(
            spans[&1].is_empty(),
            "unknown-language fence interior must stay unstyled: {:?}",
            spans[&1]
        );
    }

    #[tokio::test]
    async fn typing_inside_a_fence_restyles_that_line() {
        let (runtime, id) = setup("```rust\nfn main() {}\n```\n");
        runtime.exec(r#"buf:set_language("markdown")"#).unwrap();
        let damage = take_buffer_damage(&runtime, id);
        refresh(runtime.lua(), id, &damage);
        let before = line_spans(runtime.lua(), id, &[1]).unwrap()[&1].clone();
        assert!(!before.iter().any(|s| s.start == 0 && s.end == 3));

        // Prepend `pub ` inside the fence: `fn` shifts right and a new `pub`
        // keyword span appears once the layer reparses and the line recomputes.
        let at = {
            let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
            editor.buffer(id).unwrap().text().find("fn main").unwrap()
        };
        runtime
            .exec(&format!(r#"buf:insert({at}, "pub ")"#))
            .unwrap();
        let damage = take_buffer_damage(&runtime, id);
        refresh(runtime.lua(), id, &damage);
        let after = line_spans(runtime.lua(), id, &[1]).unwrap();
        assert!(
            after[&1].iter().any(|s| s.start == 0 && s.end == 3),
            "the `pub` keyword should be styled after typing inside the fence: {:?}",
            after[&1]
        );
    }

    #[test]
    fn paint_splits_overlapped_spans_and_later_wins() {
        let mut spans = vec![span(0, 10, 1)];
        paint_all(&mut spans, &[paint(3, 6, 2)]);
        coalesce(&mut spans);
        assert_eq!(spans, vec![span(0, 3, 1), span(3, 6, 2), span(6, 10, 1)]);
    }

    #[test]
    fn paint_ignores_empty_and_coalesce_merges_adjacent() {
        let mut spans = vec![span(0, 4, 1)];
        paint_all(&mut spans, &[paint(2, 2, 9), paint(4, 8, 1)]);
        coalesce(&mut spans);
        assert_eq!(spans, vec![span(0, 8, 1)]);
    }

    /// The paint rule in its plainest form, one paint at a time over the whole
    /// line, to hold [`paint_all`]'s sweep against.
    fn paint_one_by_one(spans: &mut Vec<LineSpan>, paints: &[Paint]) {
        for paint in paints.iter().filter(|paint| paint.start < paint.end) {
            let mut result = Vec::with_capacity(spans.len() + 1);
            for &span in spans.iter() {
                if span.end <= paint.start || span.start >= paint.end {
                    result.push(span);
                    continue;
                }
                if span.start < paint.start {
                    result.push(LineSpan {
                        end: paint.start,
                        ..span
                    });
                }
                if span.end > paint.end {
                    result.push(LineSpan {
                        start: paint.end,
                        ..span
                    });
                }
            }
            result.extend(paint.style.map(|style| LineSpan {
                start: paint.start,
                end: paint.end,
                style,
            }));
            *spans = result;
        }
        spans.sort_by_key(|span| span.start);
    }

    #[test]
    fn painting_at_once_equals_painting_one_by_one() {
        let mut seed: u64 = 42;
        let mut below = |bound: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 33) as usize) % bound
        };
        for round in 0..20_000 {
            // Short lines force shared starts, nesting, exact covers and empty
            // paints; longer ones leave gaps.
            let width = 4 + below(30);
            let mut base = Vec::new();
            let mut at = below(3);
            while at < width && round % 3 != 0 {
                let end = (at + 1 + below(5)).min(width);
                base.push(span(at, end, 1 + below(3) as u32));
                at = end + below(3);
            }
            let paints: Vec<Paint> = (0..below(12))
                .map(|_| {
                    let start = below(width);
                    Paint {
                        start,
                        end: (start + below(9)).min(width),
                        style: (below(4) != 0).then(|| 1 + below(3) as u32),
                    }
                })
                .collect();
            let mut expected = base.clone();
            paint_one_by_one(&mut expected, &paints);
            let mut got = base.clone();
            paint_all(&mut got, &paints);
            assert_eq!(got, expected, "{base:?} under {paints:?}");
            coalesce(&mut expected);
            coalesce(&mut got);
            assert_eq!(got, expected);
        }
    }

    #[test]
    fn hex_colors_parse() {
        assert_eq!(parse_hex("#61afef"), Some((0x61, 0xaf, 0xef)));
        assert_eq!(parse_hex("61afef"), None);
        assert_eq!(parse_hex("#61af"), None);
        assert_eq!(parse_hex("#61afzz"), None);
    }

    #[test]
    fn specs_parse_the_underline_vocabulary() {
        let lua = Lua::new();
        let spec = |src: &str| -> mlua::Result<StyleDef> {
            parse_spec(&lua.load(src).eval::<Table>().unwrap())
        };

        // Boolean form stays valid: `true` is a plain line.
        let plain = spec("{ underline = true }").unwrap();
        assert_eq!(plain.underline, Some(UnderlineKind::Line));
        assert_eq!(spec("{ underline = false }").unwrap().underline, None);

        let curl =
            spec(r##"{ underline = "curl", underline_color = "#e06c75", strikethrough = true }"##)
                .unwrap();
        assert_eq!(curl.underline, Some(UnderlineKind::Curl));
        assert_eq!(curl.underline_color, Some((0xe0, 0x6c, 0x75)));
        assert!(curl.strikethrough);

        assert!(spec(r#"{ underline = "wavy" }"#).is_err());
        assert!(spec("{ underline = 4 }").is_err());
    }

    /// The renderer tells styles apart by id alone.
    #[test]
    fn dim_and_reverse_make_a_style_of_their_own() {
        let lua = Lua::new();
        install(&lua);
        let id = |src: &str| {
            let def = parse_spec(&lua.load(src).eval::<Table>().unwrap()).unwrap();
            ((def.dim, def.reverse), intern(&lua, def))
        };
        let specs = [
            (r##"{ fg = "#e06c75" }"##, (false, false)),
            (r##"{ fg = "#e06c75", dim = true }"##, (true, false)),
            (r##"{ fg = "#e06c75", reverse = true }"##, (false, true)),
            (
                r##"{ fg = "#e06c75", dim = true, reverse = true }"##,
                (true, true),
            ),
        ];
        for (next, (src, bits)) in (1..).zip(specs) {
            assert_eq!(id(src), (bits, next), "{src}");
        }
    }

    #[test]
    fn registry_interns_once_and_appends_new_entries() {
        let mut registry = StyleRegistry::default();
        let def = StyleDef {
            bold: true,
            ..StyleDef::default()
        };
        let a = registry.intern(def);
        let b = registry.intern(def);
        assert_eq!(a, b);
        assert_eq!(a, 1, "interned ids start after the default id 0");
        assert_eq!(registry.all.len(), 1);
    }

    #[test]
    fn styles_since_returns_only_the_entries_above_the_mark() {
        let lua = Lua::new();
        let first = StyleDef {
            bold: true,
            ..StyleDef::default()
        };
        let second = StyleDef {
            italic: true,
            ..StyleDef::default()
        };
        intern(&lua, first);
        intern(&lua, second);

        let (since_0, mark) = styles_since(&lua, 0);
        assert_eq!(since_0, vec![(1, first), (2, second)]);
        assert_eq!(mark, 2);

        let (since_1, mark) = styles_since(&lua, 1);
        assert_eq!(since_1, vec![(2, second)]);
        assert_eq!(mark, 2);

        let (since_2, mark) = styles_since(&lua, 2);
        assert!(since_2.is_empty());
        assert_eq!(mark, 2);
    }

    /// One measurement pass for [`measure_highlight_phases`]: per-keystroke
    /// sync / invalidation / span-query p50s plus the bulk 40-line repaint,
    /// on `source` attached as `language`.
    #[allow(clippy::print_stdout)]
    async fn measure_source(label: &str, language: &str, source: &str) {
        let (runtime, id) = setup(source);
        runtime
            .exec(&format!(r#"buf:set_language("{language}")"#))
            .unwrap();
        let damage = take_buffer_damage(&runtime, id);
        refresh(runtime.lua(), id, &damage);
        let _ = line_spans(runtime.lua(), id, &(0..40).collect::<Vec<_>>());

        let offset = source.len() / 2;
        let mut sync_us = Vec::new();
        let mut refresh_us = Vec::new();
        let mut spans_us = Vec::new();
        for i in 0..200u32 {
            let edited_line = {
                let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
                let buffer = editor.buffer_mut(id).unwrap();
                if i % 2 == 0 {
                    buffer.insert(offset, "x").unwrap();
                } else {
                    buffer.delete(offset, offset + 1).unwrap();
                }
                buffer.byte_to_line(offset).unwrap()
            };
            let damage = take_buffer_damage(&runtime, id);

            let t = std::time::Instant::now();
            {
                let mut syn = crate::syntax::take(runtime.lua(), id).unwrap();
                let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
                syn.sync(editor.buffer_mut(id).unwrap()).unwrap();
                drop(editor);
                crate::syntax::put(runtime.lua(), id, syn);
            }
            sync_us.push(t.elapsed().as_micros());

            let t = std::time::Instant::now();
            let extra = refresh(runtime.lua(), id, &damage);
            refresh_us.push(t.elapsed().as_micros());

            let mut lines: Vec<usize> = damage.lines.iter().copied().collect();
            lines.push(edited_line);
            lines.extend(extra.lines.iter().copied());
            lines.sort_unstable();
            lines.dedup();
            let t = std::time::Instant::now();
            let _ = line_spans(runtime.lua(), id, &lines);
            spans_us.push(t.elapsed().as_micros());
        }

        let mut bulk_us = Vec::new();
        for _ in 0..50 {
            runtime.exec(r#"buf:set_language(nil)"#).unwrap();
            runtime
                .exec(&format!(r#"buf:set_language("{language}")"#))
                .unwrap();
            let damage = take_buffer_damage(&runtime, id);
            refresh(runtime.lua(), id, &damage);
            let viewport: Vec<usize> = (0..40).collect();
            let t = std::time::Instant::now();
            let _ = line_spans(runtime.lua(), id, &viewport);
            bulk_us.push(t.elapsed().as_micros());
        }

        let p50 = |v: &mut Vec<u128>| {
            v.sort_unstable();
            v[v.len() / 2]
        };
        println!(
            "keystroke phases on {} KiB {label}: sync p50={}us  refresh p50={}us  line_spans p50={}us",
            source.len() / 1024,
            p50(&mut sync_us),
            p50(&mut refresh_us),
            p50(&mut spans_us),
        );
        println!(
            "bulk 40-line viewport spans after full invalidation ({label}): p50={}us",
            p50(&mut bulk_us),
        );
    }

    /// Manual measurement hook (the `:bench` of the highlight path):
    /// decomposes the large-buffer render path into sync / invalidation /
    /// span-query phases, on plain rust and on fence-heavy markdown (the
    /// TS-7 layer costs — inline layer over every paragraph, a rust layer
    /// over the fences, whole-tree injection discovery per reparse). Grounds
    /// the background-highlighting decision (`docs/treesitter.org` §6.5). Run:
    /// `cargo test -p iota-lua --release measure_highlight_phases -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn measure_highlight_phases() {
        let rust_unit = r#"
/// Frobnicates the widget registry against the damage plan.
pub fn frobnicate(registry: &mut Registry, plan: &DamagePlan) -> Result<Vec<Span>, Error> {
    let mut spans = Vec::with_capacity(plan.len());
    for (line, entry) in plan.iter().enumerate() {
        match entry.kind {
            Kind::Insert { at, ref text } => {
                registry.apply(at, text)?;
                spans.push(Span { line, from: at, to: at + text.len() });
            }
            Kind::Delete { range } => registry.remove(range.clone()),
        }
    }
    Ok(spans)
}
"#;
        let md_unit = "\
## Frobnication, *explained* with `care`

The widget registry applies each **damage plan** entry in order; see the
[reference](https://example.invalid/frob) for the full contract.

```rust
pub fn frobnicate(registry: &mut Registry) -> Result<(), Error> {
    registry.apply()?;
    Ok(())
}
```

";
        let mut rust_source = String::new();
        while rust_source.len() < 200 * 1024 {
            rust_source.push_str(rust_unit);
        }
        let mut md_source = String::new();
        while md_source.len() < 200 * 1024 {
            md_source.push_str(md_unit);
        }
        measure_source("rust", "rust", &rust_source).await;
        measure_source("fenced markdown", "markdown", &md_source).await;
    }

    /// The registry exists from install, so an intern that runs while
    /// another app-data value is borrowed (a render resolving a style
    /// between its editor borrows) never reaches the lazy `set_app_data`,
    /// which would panic under that borrow.
    #[test]
    fn install_creates_the_registry_so_interning_never_runs_under_a_borrow() {
        let lua = Lua::new();
        install(&lua);
        assert!(lua.app_data_ref::<StyleRegistry>().is_some());
        let bold = || StyleDef {
            fg: None,
            bg: None,
            bold: true,
            italic: false,
            underline: None,
            underline_color: None,
            strikethrough: false,
            dim: false,
            reverse: false,
        };
        lua.set_app_data(7u8);
        let guard = lua.app_data_ref::<u8>().unwrap();
        let id = intern(&lua, bold());
        drop(guard);
        assert_eq!(id, intern(&lua, bold()), "the same style interns once");
    }
}
