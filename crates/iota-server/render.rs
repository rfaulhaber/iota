//! Building protocol render messages from editor state.
//!
//! Every handled input ends in exactly one render message for the focused
//! view (the client's sync point): a full [`ViewSnapshot`] on first render,
//! resize, or scroll, and a damaged-line [`ViewDelta`] otherwise (DESIGN
//! §6.3). The delta covers the buffer's accumulated damage — merged with
//! highlight damage, since a reparse can recolor lines no edit touched
//! (docs/treesitter.org §6) — clamped to the viewport, and carries a
//! `truncate` count when a structural edit may have shrunk the buffer. A
//! `scroll`-carrying delta is a later optimization; scrolling re-snapshots.
//!
//! Everything here takes `&Lua` rather than `&mut Editor`: the highlight
//! layer keeps its own app-data state beside the editor's, so borrows are
//! scoped per phase instead of held across the whole render.

use iota_core::buffer::{Buffer, BufferId};
use iota_core::editor::Editor;
use iota_core::view::{View, ViewId as CoreViewId};
use iota_lua::completion;
use iota_lua::diagnostics;
use iota_lua::highlight::{self, LineSpan, StyleDef, UnderlineKind as EngineUnderline};
use iota_protocol::{
    CursorMarker, LineUpdate, Panel, PanelAnchor, PanelRow, Rgb, Style, StyleId, StyleTableUpdate,
    StyledSpan, UnderlineKind, ViewDelta, ViewId as WireViewId, ViewSnapshot,
};
use mlua::Lua;

/// What the server last rendered for one wire view; the render decision
/// compares against it (snapshot on viewport change, delta otherwise). The
/// `version` is the buffer version last shown — a view whose buffer advanced but
/// whose damage another view already drained re-syncs with a snapshot (P4-10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenderState {
    pub(crate) top_line: u64,
    pub(crate) height: u64,
    pub(crate) version: u64,
    /// The primary caret (line, column) this view last rendered. The G1-1
    /// follow-caret clamp fires only when the caret *moved* since then, so a
    /// wheel peek (G1-4) that leaves the caret alone is not snapped back on the
    /// next render. `None` when no caret could be resolved.
    pub(crate) caret: Option<(u64, u64)>,
    /// The buffer's path as of this render (`None` for scratch) — the G5-3
    /// chokepoint (`render_view`, iota-server/lib.rs) diffs this against what
    /// was last sent to decide whether a `ViewInfo` precedes the render
    /// message. A fresh (absent) map entry counts as "never sent," so the
    /// first render for any (connection, view) always emits one.
    pub(crate) path: Option<String>,
    /// The view's overlay epoch as of this render (docs/search.org §5).
    /// Overlay changes bump no buffer version, so this is what tells a
    /// connection its painted lines are behind — including view-sharing
    /// mirrors, which each compare their own last-seen epoch.
    pub(crate) overlay_epoch: u64,
    /// The buffer's diagnostics epoch as of this render (docs/lsp.org §6)
    /// — the overlay-epoch mechanism, buffer-scoped: a publish or clear
    /// damages no lines, so this is what makes every window showing the
    /// buffer repaint its squiggles independently.
    pub(crate) diag_epoch: u64,
    /// The view's completion-panel epoch as of this render
    /// (docs/completion.org CP-1) — the same mechanism, view-scoped. A
    /// mismatch makes `render_view` re-emit the panel (or its close) ahead
    /// of the render message; it does not force a snapshot, since the
    /// panel rides its own notification.
    pub(crate) panel_epoch: u64,
}

/// One render message: a full snapshot or a damaged-line delta.
pub(crate) enum Render {
    Snapshot(ViewSnapshot),
    Delta(ViewDelta),
}

/// Render `core_view` against what was last sent for it: a [`ViewSnapshot`]
/// on first render or when the viewport changed (resize, scroll), a
/// damaged-line [`ViewDelta`] otherwise. Consumes the buffer's accumulated
/// damage either way (a snapshot supersedes it).
pub(crate) fn render(
    lua: &Lua,
    core_view: CoreViewId,
    wire_view: WireViewId,
    last: Option<RenderState>,
) -> Option<(Render, RenderState)> {
    let (buffer_id, mut top_line, height, version, caret, path, mut damage, overlay_epoch) = {
        let mut editor = lua.app_data_mut::<Editor>()?;
        let view = editor.view(core_view)?;
        let buffer_id = view.buffer_id();
        // G1-2/G1-5: the view carries its own height (last focuser/resizer
        // wins), read here in place of the per-connection height.
        let height = view.viewport_height() as u64;
        let scroll_top = view.scroll_top();
        let (top_line, version, caret, path) = {
            let buffer = editor.buffer(buffer_id)?;
            (
                buffer.byte_to_line(scroll_top).unwrap_or(0) as u64,
                buffer.version(),
                primary_caret(view, buffer),
                buffer.file_path().map(|p| p.to_string()),
            )
        };
        let damage = editor.buffer_mut(buffer_id)?.take_damage();
        // Overlays outlived by an edit are dropped here, once, on the first
        // render after the buffer moved (docs/search.org §5): dropping bumps
        // the epoch, so previously painted lines repaint clean below.
        let overlay_epoch = {
            let view = editor.view_mut(core_view)?;
            view.drop_stale_overlays(version);
            view.overlay_epoch()
        };
        (
            buffer_id,
            top_line,
            height,
            version,
            caret,
            path,
            damage,
            overlay_epoch,
        )
    };

    // G1-1: follow the caret. When the primary caret *moved* since this view's
    // last render and now lies outside `[top_line, top_line + height)`, scroll
    // the minimal distance to reveal it (above → caret at the top row; below →
    // at the bottom row) and render from the corrected top. The caret-moved
    // gate is the crux: an unconditional clamp would snap a wheel peek (G1-4)
    // back on the very next render — the mirror broadcast included — before it
    // was ever seen. This runs before the viewport-changed test below, so a
    // clamped render naturally re-snapshots.
    if let (Some(prev), Some((caret_line, _))) = (last.as_ref(), caret)
        && prev.caret != caret
        && (caret_line < top_line || caret_line >= top_line + height)
    {
        top_line = if caret_line < top_line {
            caret_line
        } else {
            caret_line - (height - 1)
        };
        set_scroll_line(lua, core_view, buffer_id, top_line);
    }

    // Sync the syntax tree and fold in lines whose highlighting changed
    // without a text edit (attach repaint, cross-line reparse effects).
    damage.merge(&highlight::refresh(lua, buffer_id, &damage));

    let diag_epoch = diagnostics::epoch(lua, buffer_id);
    let state = RenderState {
        top_line,
        height,
        version,
        caret,
        path,
        overlay_epoch,
        diag_epoch,
        panel_epoch: completion::epoch(lua, core_view),
    };
    // Snapshot on a viewport change (resize / scroll), on — the multi-client
    // observer case (P4-10) — a buffer that advanced while a sibling view
    // already drained the damage, or on an overlay change (set/clear/stale
    // drop), which damages no lines but restyles any it covered.
    let viewport_changed = last
        .as_ref()
        .is_none_or(|l| l.top_line != top_line || l.height != height);
    let stale_without_damage =
        damage.is_empty() && last.as_ref().is_some_and(|l| l.version != version);
    let overlay_changed = last
        .as_ref()
        .is_some_and(|l| l.overlay_epoch != overlay_epoch);
    let diagnostics_changed = last.as_ref().is_some_and(|l| l.diag_epoch != diag_epoch);
    if viewport_changed || stale_without_damage || overlay_changed || diagnostics_changed {
        return Some((
            Render::Snapshot(snapshot(lua, core_view, wire_view)?),
            state,
        ));
    }

    let (total, indices) = {
        let editor = lua.app_data_ref::<Editor>()?;
        let buffer = editor.buffer(buffer_id)?;
        let total = buffer.len_lines();
        let end = (top_line as usize + height as usize).min(total);
        let indices: Vec<usize> = (top_line as usize..end)
            .filter(|&index| damage.contains(index))
            .collect();
        (total, indices)
    };
    let spans = highlight::line_spans(lua, buffer_id, &indices);

    let editor = lua.app_data_ref::<Editor>()?;
    let view = editor.view(core_view)?;
    let buffer = editor.buffer(buffer_id)?;
    // Paint order (docs/lsp.org §6): syntax, then diagnostics, then view
    // overlays — search highlights win over squiggles by later paint.
    let spans = diagnostics::merge_spans(lua, buffer, buffer_id, spans, &indices);
    let spans = merge_overlays(view, buffer, spans, &indices);
    let lines = indices
        .iter()
        .map(|&index| line_update(buffer, index, spans_for(&spans, index)))
        .collect();

    let delta = ViewDelta {
        view: wire_view,
        version,
        scroll: None,
        // A structural edit may have shrunk the buffer; over-reporting is
        // harmless (the client evicts nothing when no cached line is past
        // the end).
        truncate: damage.from.map(|_| total as u64),
        lines,
        cursors: cursor_markers(view, buffer),
    };
    Some((Render::Delta(delta), state))
}

/// Build `core_view`'s wire panel from the engine's session data (CP-1):
/// rows arrive pre-paged and pre-styled, so this is a pure representation
/// change. `None` when the view shows no panel (no session, or the filter
/// matches nothing).
pub(crate) fn panel(lua: &Lua, core_view: CoreViewId, wire_view: WireViewId) -> Option<Panel> {
    let data = completion::panel(lua, core_view)?;
    Some(Panel {
        view: wire_view,
        anchor: match data.anchor {
            completion::PanelDataAnchor::Text { line, col } => PanelAnchor::Text { line, col },
            completion::PanelDataAnchor::EchoArea => PanelAnchor::EchoArea,
        },
        rows: data
            .rows
            .into_iter()
            .map(|spans| PanelRow {
                spans: spans
                    .into_iter()
                    .map(|(text, style)| StyledSpan {
                        text,
                        style: StyleId(style),
                    })
                    .collect(),
            })
            .collect(),
        selected: data.selected,
    })
}

/// A one-entry default palette, sent once after `Hello` so deltas/snapshots can
/// reference [`StyleId`]`(0)`. Highlight styles are interned above id 0 and
/// pushed incrementally as they appear.
pub(crate) fn default_style_table() -> StyleTableUpdate {
    StyleTableUpdate {
        entries: vec![(StyleId(0), Style::default())],
    }
}

/// Convert newly interned engine styles into a protocol palette update.
pub(crate) fn style_updates(defs: Vec<(u32, StyleDef)>) -> StyleTableUpdate {
    let rgb = |(r, g, b)| Rgb { r, g, b };
    let underline = |kind| match kind {
        EngineUnderline::Line => UnderlineKind::Line,
        EngineUnderline::Curl => UnderlineKind::Curl,
        EngineUnderline::Dotted => UnderlineKind::Dotted,
        EngineUnderline::Dashed => UnderlineKind::Dashed,
        EngineUnderline::Double => UnderlineKind::Double,
    };
    StyleTableUpdate {
        entries: defs
            .into_iter()
            .map(|(id, def)| {
                (
                    StyleId(id),
                    Style {
                        fg: def.fg.map(rgb),
                        bg: def.bg.map(rgb),
                        bold: def.bold,
                        italic: def.italic,
                        underline: def.underline.map(underline),
                        underline_color: def.underline_color.map(rgb),
                        strikethrough: def.strikethrough,
                    },
                )
            })
            .collect(),
    }
}

/// Build a full-viewport snapshot of `core_view`, addressed by its wire id.
/// The caller is expected to have run [`highlight::refresh`] this render.
pub(crate) fn snapshot(
    lua: &Lua,
    core_view: CoreViewId,
    wire_view: WireViewId,
) -> Option<ViewSnapshot> {
    let (buffer_id, top_line, indices, version) = {
        let editor = lua.app_data_ref::<Editor>()?;
        let view = editor.view(core_view)?;
        let buffer_id = view.buffer_id();
        // G1-2: the viewport spans the view's own height from its scroll top.
        let height = view.viewport_height();
        let buffer = editor.buffer(buffer_id)?;
        let top_line = buffer.byte_to_line(view.scroll_top()).unwrap_or(0);
        let end = (top_line + height).min(buffer.len_lines());
        let indices: Vec<usize> = (top_line..end).collect();
        (buffer_id, top_line, indices, buffer.version())
    };
    let spans = highlight::line_spans(lua, buffer_id, &indices);

    let editor = lua.app_data_ref::<Editor>()?;
    let view = editor.view(core_view)?;
    let buffer = editor.buffer(buffer_id)?;
    // Same paint order as the delta path: diagnostics under overlays.
    let spans = diagnostics::merge_spans(lua, buffer, buffer_id, spans, &indices);
    let spans = merge_overlays(view, buffer, spans, &indices);
    let lines = indices
        .iter()
        .map(|&index| line_update(buffer, index, spans_for(&spans, index)))
        .collect();

    Some(ViewSnapshot {
        view: wire_view,
        version,
        top_line: top_line as u64,
        lines,
        cursors: cursor_markers(view, buffer),
    })
}

fn spans_for(
    spans: &Option<std::collections::HashMap<usize, Vec<LineSpan>>>,
    index: usize,
) -> Option<&[LineSpan]> {
    spans
        .as_ref()
        .and_then(|map| map.get(&index))
        .map(Vec::as_slice)
}

/// Merge the view's overlays into the syntax span map for `indices` — the
/// third client of the later-paint-wins merge (HL-6), after the root and
/// injection layers (docs/search.org §5). Namespaces paint in name order
/// (deterministic across the HashMap); span order within a namespace is
/// preserved by the stable sort at set time, so a later same-range span
/// (`search.current` over its `search.match` twin) wins. Overlays not
/// stamped with the buffer's current version are skipped — `render` drops
/// those, but `snapshot` can be reached directly.
fn merge_overlays(
    view: &View,
    buffer: &Buffer,
    spans: Option<std::collections::HashMap<usize, Vec<LineSpan>>>,
    indices: &[usize],
) -> Option<std::collections::HashMap<usize, Vec<LineSpan>>> {
    let mut names: Vec<&str> = view
        .overlays()
        .iter()
        .filter(|(_, overlay)| overlay.version == buffer.version() && !overlay.spans.is_empty())
        .map(|(name, _)| name.as_str())
        .collect();
    if names.is_empty() {
        return spans;
    }
    names.sort_unstable();

    // Line extents once; `indices` ascend at both call sites, which the
    // two-pointer walk below relies on.
    let mut lines: Vec<(usize, usize, usize)> = Vec::with_capacity(indices.len());
    for &line in indices {
        let Ok(start) = buffer.line_to_byte(line) else {
            continue;
        };
        let content = buffer
            .line(line)
            .map(|text| text.trim_end_matches(['\n', '\r']).len())
            .unwrap_or(0);
        lines.push((line, start, start + content));
    }

    let mut map = spans.unwrap_or_default();
    for name in names {
        let overlay = &view.overlays()[name];
        // Spans sorted by start + ascending lines: `base` only ever moves
        // forward, so the walk is O(lines + spans) per namespace.
        let mut base = 0;
        for &(line, start, end) in &lines {
            while base < overlay.spans.len() && overlay.spans[base].0.end <= start {
                base += 1;
            }
            for (range, style) in &overlay.spans[base..] {
                if range.start >= end {
                    break;
                }
                if range.end <= start {
                    continue;
                }
                let spans = map.entry(line).or_default();
                highlight::paint(
                    spans,
                    LineSpan {
                        start: range.start.max(start) - start,
                        end: range.end.min(end) - start,
                        style: *style,
                    },
                );
            }
        }
    }
    // `paint` appends the winning span; downstream baking expects start
    // order (the highlight path restores it via its own coalesce pass).
    for spans in map.values_mut() {
        spans.sort_by_key(|span| span.start);
    }
    Some(map)
}

/// The full styled content of one logical line: highlight spans over the
/// line's text, gaps in the default style. A single default span (the D-3
/// shape) when the buffer has no highlighter.
fn line_update(buffer: &Buffer, index: usize, spans: Option<&[LineSpan]>) -> LineUpdate {
    let text = buffer
        .line(index)
        .map(|line| strip_eol(&line))
        .unwrap_or_default();
    LineUpdate {
        line: index as u64,
        spans: styled_spans(&text, spans),
    }
}

fn styled_spans(text: &str, spans: Option<&[LineSpan]>) -> Vec<StyledSpan> {
    let plain = || -> Vec<StyledSpan> {
        if text.is_empty() {
            Vec::new()
        } else {
            vec![StyledSpan {
                text: text.to_owned(),
                style: StyleId(0),
            }]
        }
    };
    let Some(spans) = spans.filter(|spans| !spans.is_empty()) else {
        return plain();
    };
    // Highlight offsets are node boundaries and therefore char boundaries;
    // if clamping ever lands inside a codepoint, fall back to an unstyled
    // line rather than panicking or splitting a character.
    let Some(out) = try_styled_spans(text, spans) else {
        return plain();
    };
    out
}

fn try_styled_spans(text: &str, spans: &[LineSpan]) -> Option<Vec<StyledSpan>> {
    let mut out = Vec::new();
    let mut at = 0;
    let mut push = |range: std::ops::Range<usize>, style: u32| -> Option<()> {
        if range.start < range.end {
            out.push(StyledSpan {
                text: text.get(range)?.to_owned(),
                style: StyleId(style),
            });
        }
        Some(())
    };
    for span in spans {
        let start = span.start.min(text.len()).max(at);
        let end = span.end.min(text.len()).max(start);
        push(at..start, 0)?;
        push(start..end, span.style)?;
        at = end;
    }
    push(at..text.len(), 0)?;
    Some(out)
}

/// The primary caret's (line, column) for the G1-1 move gate, derived the same
/// way [`cursor_markers`] builds a [`CursorMarker`] — column as a scalar count
/// for now. `None` when the cursor cannot be resolved against the buffer.
fn primary_caret(view: &View, buffer: &Buffer) -> Option<(u64, u64)> {
    let head = view.primary().head_offset(buffer)?;
    let (line, _) = buffer.byte_to_line_col(head).ok()?;
    let line_start = buffer.line_to_byte(line).ok()?;
    let column = buffer.slice(line_start, head).ok()?.chars().count() as u64;
    Some((line as u64, column))
}

/// Move `core`'s scroll top to the byte offset of `line` (the G1-1 clamp),
/// using the same line→byte conversion `ViewportMoved` performs.
fn set_scroll_line(lua: &Lua, core: CoreViewId, buffer_id: BufferId, line: u64) {
    let Some(mut editor) = lua.app_data_mut::<Editor>() else {
        return;
    };
    let Some(offset) = editor
        .buffer(buffer_id)
        .and_then(|buffer| buffer.line_to_byte(line as usize).ok())
    else {
        return;
    };
    if let Some(view) = editor.view_mut(core) {
        view.set_scroll_top(offset);
    }
}

fn cursor_markers(view: &View, buffer: &Buffer) -> Vec<CursorMarker> {
    let primary = view.primary_index();
    view.cursors()
        .iter()
        .enumerate()
        .filter_map(|(i, cursor)| {
            let head = cursor.head_offset(buffer)?;
            let (line, _) = buffer.byte_to_line_col(head).ok()?;
            let line_start = buffer.line_to_byte(line).ok()?;
            // Grapheme columns are approximated by scalar count for now.
            let column = buffer.slice(line_start, head).ok()?.chars().count() as u64;
            Some(CursorMarker {
                line: line as u64,
                column,
                primary: i == primary,
            })
        })
        .collect()
}

fn strip_eol(line: &str) -> String {
    line.trim_end_matches(['\n', '\r']).to_owned()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn texts(spans: &[StyledSpan]) -> Vec<(String, u32)> {
        spans
            .iter()
            .map(|span| (span.text.clone(), span.style.0))
            .collect()
    }

    #[test]
    fn styled_spans_fill_gaps_with_default() {
        let spans = [
            LineSpan {
                start: 3,
                end: 5,
                style: 2,
            },
            LineSpan {
                start: 8,
                end: 10,
                style: 4,
            },
        ];
        let out = styled_spans("fn main(): ", Some(&spans));
        assert_eq!(
            texts(&out),
            vec![
                ("fn ".to_owned(), 0),
                ("ma".to_owned(), 2),
                ("in(".to_owned(), 0),
                ("):".to_owned(), 4),
                (" ".to_owned(), 0),
            ]
        );
    }

    #[test]
    fn styled_spans_without_highlighter_match_the_d3_shape() {
        assert_eq!(
            texts(&styled_spans("plain", None)),
            vec![("plain".to_owned(), 0)]
        );
        assert!(styled_spans("", None).is_empty());
        assert!(styled_spans("", Some(&[])).is_empty());
    }

    #[test]
    fn styled_spans_clamp_out_of_range_offsets() {
        let spans = [LineSpan {
            start: 2,
            end: 99,
            style: 1,
        }];
        assert_eq!(
            texts(&styled_spans("abcd", Some(&spans))),
            vec![("ab".to_owned(), 0), ("cd".to_owned(), 1)]
        );
    }

    #[test]
    fn styled_spans_fall_back_on_mid_codepoint_boundaries() {
        // 'λ' is two bytes; a span ending inside it must not split the char.
        let spans = [LineSpan {
            start: 0,
            end: 1,
            style: 1,
        }];
        assert_eq!(
            texts(&styled_spans("λx", Some(&spans))),
            vec![("λx".to_owned(), 0)]
        );
    }

    // ── Overlay merge (docs/search.org §5) ────────────────────────────

    use iota_core::buffer::BufferId;
    use iota_core::view::Overlay;

    /// A view on `buffer` with a "search" overlay of `spans`, stamped with
    /// the buffer's current version.
    fn view_with_overlay(buffer: &mut Buffer, spans: Vec<(std::ops::Range<usize>, u32)>) -> View {
        let version = buffer.version();
        let mut view = View::new(BufferId::default(), buffer).unwrap();
        view.set_overlay("search", Overlay { version, spans });
        view
    }

    #[test]
    fn overlays_paint_lines_without_a_highlighter() {
        let mut buffer = Buffer::from("cat dog\ncat");
        let view = view_with_overlay(&mut buffer, vec![(0..3, 7), (8..11, 7)]);
        let map = merge_overlays(&view, &buffer, None, &[0, 1]).unwrap();
        assert_eq!(
            map[&0],
            vec![LineSpan {
                start: 0,
                end: 3,
                style: 7
            }]
        );
        // Line 1 starts at byte 8: the span lands line-relative.
        assert_eq!(
            map[&1],
            vec![LineSpan {
                start: 0,
                end: 3,
                style: 7
            }]
        );
    }

    #[test]
    fn overlay_wins_over_syntax_spans_and_current_wins_over_match() {
        let mut buffer = Buffer::from("cat dog");
        // The match span and its same-range "current" twin: set order is
        // preserved, so the later (current) paint wins.
        let view = view_with_overlay(&mut buffer, vec![(0..3, 7), (0..3, 8)]);
        let syntax: std::collections::HashMap<usize, Vec<LineSpan>> = [(
            0usize,
            vec![LineSpan {
                start: 0,
                end: 7,
                style: 2,
            }],
        )]
        .into();
        let map = merge_overlays(&view, &buffer, Some(syntax), &[0]).unwrap();
        assert_eq!(
            map[&0],
            vec![
                LineSpan {
                    start: 0,
                    end: 3,
                    style: 8
                },
                LineSpan {
                    start: 3,
                    end: 7,
                    style: 2
                },
            ]
        );
    }

    /// The full §6 merge order through the real chain: syntax spans, then
    /// diagnostics, then overlays — a search highlight paints over the
    /// stretch of squiggle it covers, the rest of the squiggle survives.
    #[tokio::test]
    async fn overlays_win_over_diagnostics_in_the_render_merge() {
        use iota_lua::runtime::LuaRuntime;

        let mut editor = Editor::new();
        let id = editor.create_buffer_from_text("cat dog\n");
        let runtime = LuaRuntime::new(editor).unwrap();
        iota_lua::ui::install(runtime.lua()).unwrap();
        iota_lua::register::install(runtime.lua()).unwrap();
        let dispatcher = iota_lua::command::Dispatcher::new(std::sync::Arc::new(
            iota_lua::scheduler::Scheduler::new(tokio::runtime::Handle::current()),
        ));
        dispatcher.install(runtime.lua()).unwrap();
        iota_lua::keymap::install(runtime.lua()).unwrap();

        let installed = diagnostics::publish(
            runtime.lua(),
            id,
            &serde_json::json!([{
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 7 },
                },
                "severity": 1,
                "message": "squiggle",
            }]),
            true,
        );
        assert!(installed);

        let (version, mut view) = {
            let mut lua_editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            let buffer = lua_editor.buffer_mut(id).unwrap();
            (
                buffer.version(),
                View::new(BufferId::default(), buffer).unwrap(),
            )
        };
        view.set_overlay(
            "search",
            Overlay {
                version,
                spans: vec![(0..3, 7)],
            },
        );
        let lua_editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        let buffer = lua_editor.buffer(id).unwrap();

        let spans = diagnostics::merge_spans(runtime.lua(), buffer, id, None, &[0]).unwrap();
        let diag_style = spans[&0][0].style;
        assert_ne!(diag_style, 7);
        let map = merge_overlays(&view, buffer, Some(spans), &[0]).unwrap();
        assert_eq!(
            map[&0],
            vec![
                LineSpan {
                    start: 0,
                    end: 3,
                    style: 7
                },
                LineSpan {
                    start: 3,
                    end: 7,
                    style: diag_style
                },
            ]
        );
    }

    #[test]
    fn stale_overlays_do_not_paint() {
        let mut buffer = Buffer::from("cat dog");
        let view = view_with_overlay(&mut buffer, vec![(0..3, 7)]);
        buffer.insert(0, "x").unwrap();
        assert!(merge_overlays(&view, &buffer, None, &[0]).is_none());
    }

    #[test]
    fn overlay_spans_clamp_to_line_content() {
        // A span crossing the newline paints each line's intersection only,
        // excluding the EOL itself.
        let mut buffer = Buffer::from("abc\ndef");
        let view = view_with_overlay(&mut buffer, vec![(1..6, 7)]);
        let map = merge_overlays(&view, &buffer, None, &[0, 1]).unwrap();
        assert_eq!(
            map[&0],
            vec![LineSpan {
                start: 1,
                end: 3,
                style: 7
            }]
        );
        assert_eq!(
            map[&1],
            vec![LineSpan {
                start: 0,
                end: 2,
                style: 7
            }]
        );
    }
}
