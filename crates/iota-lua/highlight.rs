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

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use iota_core::buffer::{Buffer, BufferId};
use iota_core::damage::Damage;
use iota_core::editor::Editor;
use iota_treesitter::{Capture, ChangedLines, CompiledQuery, Syntax};
use mlua::{Function, Lua, Table};

use crate::syntax;

/// One styled run within a line: byte offsets relative to the line start
/// (EOL excluded) and an interned style id. Gaps between spans render in the
/// client's default style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineSpan {
    pub start: usize,
    pub end: usize,
    pub style: u32,
}

/// How a run is underlined, engine-side (mirrors the protocol's kind set —
/// GU-1 — without importing it).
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
}

/// A changed-range span this wide or wider invalidates as an open tail
/// rather than line-by-line, bounding per-edit bookkeeping on huge buffers.
const RANGE_TAIL_THRESHOLD: usize = 256;

/// VM-wide style interner. Id 0 is reserved for the client-default style, so
/// interned entries start at 1. The log is append-only — `all[i]` is id
/// `i + 1` — so each connection can track its own high-water mark and ask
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
    /// time a layer of that language is seen in [`refresh`] (TS7-5 — `&Lua` is
    /// in hand there, not in [`line_spans`]). `None` marks a language whose
    /// grammar ships no highlights query: its layer renders root-styled.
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
/// no bundled highlights query gets no highlighter — spans fall back to the
/// default style, feature-testably. Raises on a malformed theme spec
/// (programmer error); policy being absent entirely (core Lua not loaded)
/// just resolves nothing.
pub(crate) fn attach(lua: &Lua, id: BufferId, language: &str) -> mlua::Result<()> {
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
/// (`iota.syntax.style_for_group`) — the non-capture resolution path overlays
/// ride (docs/search.org §5): same registry, same style-table push, no query
/// vocabulary. `None` when policy or the group is absent — the span then
/// degrades to unpainted, like an unmapped capture.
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
/// `set_app_data`, which panics while *any* app data is borrowed — and a
/// render resolves styles between editor borrows. Installing the registry at
/// bootstrap makes that path unreachable in a served runtime; the lazy
/// fallback remains for bare fixtures that skip the install.
pub fn install(lua: &Lua) {
    if lua.app_data_ref::<StyleRegistry>().is_none() {
        lua.set_app_data(StyleRegistry::default());
    }
}

/// Intern one style through the VM-wide registry, creating it on first use
/// (the same lazy-init dance `resolve_styles` performs for its batch).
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
/// no highlights query, or when policy resolution fails — the layer then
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
/// strikethrough = true }`. `underline` also accepts a kind string —
/// `"line"`, `"curl"`, `"dotted"`, `"dashed"`, `"double"` — with `true`
/// meaning `"line"`. Malformed colors and unknown kinds raise.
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
/// *extra* damage — lines whose highlighting changed without a text edit —
/// for the caller to merge into its delta (HL-2, HL-5). Cheap no-op for
/// buffers with no syntax attached.
pub fn refresh(lua: &Lua, id: BufferId, damage: &Damage) -> Damage {
    let mut extra = Damage::default();
    if with_store(lua, |store| store.repaint.remove(&id)) {
        extra.from = Some(0);
    }
    let Some(mut hl) = with_store(lua, |store| store.map.remove(&id)) else {
        return extra;
    };
    let Some(mut syn) = syntax::take(lua, id) else {
        with_store(lua, |store| store.map.insert(id, hl));
        return extra;
    };

    let synced = {
        let mut editor = lua.app_data_mut::<Editor>();
        editor
            .as_mut()
            .and_then(|e| e.buffer_mut(id))
            .map(|buffer| syn.sync(buffer).map(|()| buffer.version()))
    };
    match synced {
        Some(Ok(version)) => {
            match syn.take_changed_lines() {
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

/// Spans for the missing lines: the root's captures first, then each injected
/// layer's over its intersecting lines (TS7-6). One query run per source over
/// the lines' covering byte range; captures are clamped per intersecting line
/// and painted in result order, later paint winning (HL-6) — so layer spans
/// override the root's `@none` fence interiors with no new paint machinery.
fn compute_lines(
    syn: &Syntax,
    hl: &Highlighter,
    buffer: &Buffer,
    lines: &[usize],
) -> HashMap<usize, Vec<LineSpan>> {
    let mut ranges: Vec<(usize, usize, usize)> = Vec::with_capacity(lines.len());
    for &line in lines {
        let Ok(start) = buffer.line_to_byte(line) else {
            continue;
        };
        let content = buffer
            .line(line)
            .map(|text| text.trim_end_matches(['\n', '\r']).len())
            .unwrap_or(0);
        ranges.push((line, start, start + content));
    }
    let mut out: HashMap<usize, Vec<LineSpan>> = ranges
        .iter()
        .map(|&(line, ..)| (line, Vec::new()))
        .collect();

    let Some(lo) = ranges.iter().map(|&(_, start, _)| start).min() else {
        return out;
    };
    let hi = ranges.iter().map(|&(.., end)| end).max().unwrap_or(lo);

    if let Ok(captures) = syn.captures(&hl.root.query, buffer, Some((lo, hi))) {
        paint_captures(&mut out, &ranges, &captures, &hl.root.styles);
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
            paint_captures(&mut out, &ranges, &captures, &state.styles);
        }
    }

    for spans in out.values_mut() {
        coalesce(spans);
    }
    out
}

/// Clamp each capture to every line it intersects and paint it (later paint
/// wins). Shared by the root and each layer so the merge is one code path.
fn paint_captures(
    out: &mut HashMap<usize, Vec<LineSpan>>,
    ranges: &[(usize, usize, usize)],
    captures: &[Capture<'_>],
    styles: &HashMap<String, u32>,
) {
    for capture in captures {
        // `@none` is nvim's "explicitly no highlight": clear any paint under
        // it rather than skip. Markdown captures `(fenced_code_block)
        // @text.literal` over the whole block *and* `(code_fence_content)
        // @none` over the interior; without honoring @none the outer literal
        // leaks onto the interior, so it would never be bare for a layer to
        // repaint (TS7-6) — and an unknown-language fence would render literal
        // rather than plain.
        let style = if capture.name == "none" {
            None
        } else {
            match styles.get(capture.name) {
                Some(&style) => Some(style),
                None => continue,
            }
        };
        for &(line, start, end) in ranges {
            if capture.start < end
                && capture.end > start
                && let Some(spans) = out.get_mut(&line)
            {
                let clamped_start = capture.start.max(start) - start;
                let clamped_end = capture.end.min(end) - start;
                match style {
                    Some(style) => paint(
                        spans,
                        LineSpan {
                            start: clamped_start,
                            end: clamped_end,
                            style,
                        },
                    ),
                    None => clear(spans, clamped_start, clamped_end),
                }
            }
        }
    }
}

/// Overlay `new` on `spans`: overlapped stretches of existing spans are
/// trimmed away, so the latest paint wins. The HL-6 merge primitive — shared
/// by capture painting (root, then injection layers) and the server's
/// view-overlay pass (docs/search.org §5), so the merge stays one code path.
pub fn paint(spans: &mut Vec<LineSpan>, new: LineSpan) {
    if new.start >= new.end {
        return;
    }
    let mut result = Vec::with_capacity(spans.len() + 1);
    for &span in spans.iter() {
        if span.end <= new.start || span.start >= new.end {
            result.push(span);
            continue;
        }
        if span.start < new.start {
            result.push(LineSpan {
                end: new.start,
                ..span
            });
        }
        if span.end > new.end {
            result.push(LineSpan {
                start: new.end,
                ..span
            });
        }
    }
    result.push(new);
    *spans = result;
}

/// Remove the `[from, to)` stretch from `spans`, trimming or splitting any
/// overlapping run — `paint` without laying down a new span. Backs an `@none`
/// capture, which clears highlight under it (nvim semantics).
fn clear(spans: &mut Vec<LineSpan>, from: usize, to: usize) {
    if from >= to {
        return;
    }
    let mut result = Vec::with_capacity(spans.len());
    for &span in spans.iter() {
        if span.end <= from || span.start >= to {
            result.push(span);
            continue;
        }
        if span.start < from {
            result.push(LineSpan { end: from, ..span });
        }
        if span.end > to {
            result.push(LineSpan { start: to, ..span });
        }
    }
    *spans = result;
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
        // buffer — proof the injected layer resolves the same theme policy.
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
        paint(&mut spans, span(3, 6, 2));
        coalesce(&mut spans);
        assert_eq!(spans, vec![span(0, 3, 1), span(3, 6, 2), span(6, 10, 1)]);
    }

    #[test]
    fn paint_ignores_empty_and_coalesce_merges_adjacent() {
        let mut spans = vec![span(0, 4, 1)];
        paint(&mut spans, span(2, 2, 9));
        paint(&mut spans, span(4, 8, 1));
        coalesce(&mut spans);
        assert_eq!(spans, vec![span(0, 8, 1)]);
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
        };
        lua.set_app_data(7u8);
        let guard = lua.app_data_ref::<u8>().unwrap();
        let id = intern(&lua, bold());
        drop(guard);
        assert_eq!(id, intern(&lua, bold()), "the same style interns once");
    }
}
