//! Damage-driven highlight span tables (docs/treesitter.md §6).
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
use iota_treesitter::{ChangedLines, CompiledQuery, Syntax};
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

/// A resolved visual style, engine-side. The server converts these into
/// protocol palette entries; `iota-lua` stays protocol-free.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct StyleDef {
    pub fg: Option<(u8, u8, u8)>,
    pub bg: Option<(u8, u8, u8)>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

/// A changed-range span this wide or wider invalidates as an open tail
/// rather than line-by-line, bounding per-edit bookkeeping on huge buffers.
const RANGE_TAIL_THRESHOLD: usize = 256;

/// VM-wide style interner. Id 0 is reserved for the client-default style, so
/// interned entries start at 1. Newly interned entries queue for the server
/// to push as a style-table update before any span references them (HL-4).
#[derive(Debug, Default)]
struct StyleRegistry {
    ids: HashMap<StyleDef, u32>,
    pending: Vec<(u32, StyleDef)>,
}

impl StyleRegistry {
    fn intern(&mut self, def: StyleDef) -> u32 {
        if let Some(&id) = self.ids.get(&def) {
            return id;
        }
        let id = self.ids.len() as u32 + 1;
        self.ids.insert(def, id);
        self.pending.push((id, def));
        id
    }
}

/// Per-buffer highlight state.
struct Highlighter {
    query: Arc<CompiledQuery>,
    /// Capture name → interned style id; unmapped captures render default.
    styles: HashMap<String, u32>,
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
                query,
                styles,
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

fn policy_styles_for(lua: &Lua) -> Option<Function> {
    let iota: Table = lua.globals().get("iota").ok()?;
    let syntax_table: Table = iota.get("syntax").ok()?;
    syntax_table.get::<Function>("styles_for").ok()
}

/// Parse a theme spec table: `{ fg = "#rrggbb", bg = "#rrggbb", bold = true,
/// italic = true, underline = true }`. Malformed color strings raise.
fn parse_spec(spec: &Table) -> mlua::Result<StyleDef> {
    let color = |key: &str| -> mlua::Result<Option<(u8, u8, u8)>> {
        match spec.get::<Option<String>>(key)? {
            Some(hex) => parse_hex(&hex).map(Some).ok_or_else(|| {
                mlua::Error::external(format!("malformed color for `{key}`: {hex:?}"))
            }),
            None => Ok(None),
        }
    };
    Ok(StyleDef {
        fg: color("fg")?,
        bg: color("bg")?,
        bold: spec.get::<Option<bool>>("bold")?.unwrap_or(false),
        italic: spec.get::<Option<bool>>("italic")?.unwrap_or(false),
        underline: spec.get::<Option<bool>>("underline")?.unwrap_or(false),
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
            for (line, spans) in compute_lines(&syn, &hl.query, &hl.styles, buffer, &missing) {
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

/// Drain the styles interned since the last drain — the server pushes these
/// as a style-table update before the render message referencing them.
pub fn take_new_styles(lua: &Lua) -> Vec<(u32, StyleDef)> {
    match lua.app_data_mut::<StyleRegistry>() {
        Some(mut registry) => std::mem::take(&mut registry.pending),
        None => Vec::new(),
    }
}

/// One query run over the missing lines' covering byte range; captures are
/// clamped per intersecting line and painted in result order, later paint
/// winning (HL-6).
fn compute_lines(
    syn: &Syntax,
    query: &CompiledQuery,
    styles: &HashMap<String, u32>,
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
    let Ok(captures) = syn.captures(query, buffer, Some((lo, hi))) else {
        return out;
    };

    for capture in &captures {
        let Some(&style) = styles.get(capture.name) else {
            continue;
        };
        for &(line, start, end) in &ranges {
            if capture.start < end
                && capture.end > start
                && let Some(spans) = out.get_mut(&line)
            {
                paint(
                    spans,
                    LineSpan {
                        start: capture.start.max(start) - start,
                        end: capture.end.min(end) - start,
                        style,
                    },
                );
            }
        }
    }
    for spans in out.values_mut() {
        coalesce(spans);
    }
    out
}

/// Overlay `new` on `spans`: overlapped stretches of existing spans are
/// trimmed away, so the latest paint wins.
fn paint(spans: &mut Vec<LineSpan>, new: LineSpan) {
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

        let new = take_new_styles(runtime.lua());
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
        assert!(take_new_styles(runtime.lua()).is_empty());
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
    fn registry_interns_once_and_queues_new_entries() {
        let mut registry = StyleRegistry::default();
        let def = StyleDef {
            bold: true,
            ..StyleDef::default()
        };
        let a = registry.intern(def);
        let b = registry.intern(def);
        assert_eq!(a, b);
        assert_eq!(a, 1, "interned ids start after the default id 0");
        assert_eq!(registry.pending.len(), 1);
    }

    /// Manual measurement hook (the `:bench` of the highlight path):
    /// decomposes the large-buffer render path into sync / invalidation /
    /// span-query phases. Grounds the background-highlighting decision
    /// (`docs/treesitter.md` §6.5) and re-verifies layer costs when
    /// injections land (TS-7). Run:
    /// `cargo test -p iota-lua --release measure_highlight_phases -- --ignored --nocapture`
    #[allow(clippy::print_stdout)]
    #[tokio::test]
    #[ignore]
    async fn measure_highlight_phases() {
        let unit = r#"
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
        let mut source = String::new();
        while source.len() < 200 * 1024 {
            source.push_str(unit);
        }
        let (runtime, id) = setup(&source);
        runtime.exec(r#"buf:set_language("rust")"#).unwrap();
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
            runtime.exec(r#"buf:set_language("rust")"#).unwrap();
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
            "keystroke phases on {} KiB rust: sync p50={}us  refresh p50={}us  line_spans p50={}us",
            source.len() / 1024,
            p50(&mut sync_us),
            p50(&mut refresh_us),
            p50(&mut spans_us),
        );
        println!(
            "bulk 40-line viewport spans after full invalidation: p50={}us",
            p50(&mut bulk_us),
        );
    }
}
