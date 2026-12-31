//! Building protocol render messages from editor state.
//!
//! Every handled input ends in exactly one render message for the focused
//! view (the client's sync point): a full [`ViewSnapshot`] on first render,
//! resize, or scroll, and a damaged-line [`ViewDelta`] otherwise (DESIGN
//! §6.3). The delta covers the buffer's accumulated damage — merged with
//! highlight damage, since a reparse can recolor lines no edit touched
//! (docs/treesitter.org §6) — clamped to the lines the client holds
//! ([`sent_range`]), and carries a `truncate` count when a structural edit may
//! have shrunk the buffer. Scrolling re-snapshots.
//!
//! Everything here takes `&Lua` rather than `&mut Editor`: the highlight
//! layer keeps its own app-data state beside the editor's, so borrows are
//! scoped per phase instead of held across the whole render.

use iota_core::buffer::Buffer;
use iota_core::editor::Editor;
use iota_core::view::{View, ViewId as CoreViewId};
use iota_lua::decorations::{self, LineMark};
use iota_lua::diagnostics;
use iota_lua::display::{self, Hints};
use iota_lua::highlight::{self, LineSpan, StyleDef, UnderlineKind as EngineUnderline};
use iota_lua::panel;
use iota_protocol::{
    CursorMarker, LineHint, LineUpdate, Panel, PanelAnchor, PanelRow, Place, Rgb, Style, StyleId,
    StyleTableUpdate, StyledSpan, UnderlineKind, ViewDelta, ViewHint, ViewId as WireViewId,
    ViewSnapshot,
};
use mlua::Lua;

use crate::place::WindowPlace;

/// What the server last rendered for one wire view; the render decision
/// compares against it (snapshot on viewport change, delta otherwise). The
/// `version` is the buffer version last shown — a view whose buffer advanced but
/// whose damage another view already drained re-syncs with a snapshot (P4-10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenderState {
    /// Where the window was. A client waits for the acknowledgment of each of
    /// its reports, so one that moved nothing is still another place.
    pub(crate) place: Place,
    /// How many rows of text it had.
    pub(crate) rows: u64,
    pub(crate) version: u64,
    /// The buffer's path as of this render (`None` for scratch) — the G5-3
    /// chokepoint (`render_view`, iota-server/lib.rs) diffs this against what
    /// was last sent to decide whether a `ViewInfo` precedes the render
    /// message. A fresh (absent) map entry counts as "never sent," so the
    /// first render for any (connection, view) always emits one.
    pub(crate) path: Option<String>,
    /// The name the buffer was given, diffed and sent as the path is
    /// (docs/display.org DV-10, DV-21).
    pub(crate) name: Option<String>,
    /// What the buffer's settings said about drawing it, likewise.
    pub(crate) hints: Hints,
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
    /// The view's merged panel epoch as of this render (docs/completion.org
    /// CP-1, documentation_and_polish.org DP-12: completion's epoch plus
    /// the generic store's) — the same mechanism, view-scoped. A mismatch
    /// makes `render_view` re-emit the panel (or its close) ahead of the
    /// render message; it does not force a snapshot, since the panel rides
    /// its own notification.
    pub(crate) panel_epoch: u64,
    /// The buffer's [`highlight::epoch`] at that render. A tree that lands in
    /// the background restyles lines without an edit, and the first window to
    /// render drains that damage; a mismatch re-snapshots the others.
    pub(crate) syntax_epoch: u64,
    /// The buffer's [`decorations::epoch`] at that render: decorating a
    /// buffer is no edit either, so a mismatch re-snapshots.
    pub(crate) decoration_epoch: u64,
    /// A signature of the view's non-collapsed cursors — every `(anchor,
    /// head)` pair, hashed; `0` when every cursor is collapsed
    /// (docs/keybinding_packages.org K-10). Selections are painted from the
    /// cursors at render time and no epoch tracks cursor motion, so this is
    /// what tells a connection the painted region moved: a mismatch
    /// re-snapshots, while a collapsed caret moving keeps the signature at
    /// `0` and costs nothing.
    pub(crate) selection_sig: u64,
}

impl RenderState {
    /// Whether a `ViewInfo` says the same of both.
    pub(crate) fn has_same_info(&self, other: &Self) -> bool {
        self.path == other.path && self.name == other.name && self.hints == other.hints
    }
}

/// One render message: a full snapshot or a damaged-line delta.
pub(crate) enum Render {
    Snapshot(ViewSnapshot),
    Delta(ViewDelta),
}

/// Render `core_view` against what was last sent for it: a [`ViewSnapshot`]
/// on first render or when the lines it is to hold changed (resize, scroll,
/// wrapping), a damaged-line [`ViewDelta`] otherwise. Consumes the buffer's
/// accumulated damage either way (a snapshot supersedes it). `place` is where
/// the window is, which is `rows` rows of text high: if it follows its caret and
/// the caret left it, it moves first (docs/display.org DV-13).
pub(crate) fn render(
    lua: &Lua,
    core_view: CoreViewId,
    wire_view: WireViewId,
    last: Option<RenderState>,
    place: &mut WindowPlace,
    rows: u64,
) -> Option<(Render, RenderState)> {
    // Before anything is read or taken: this can run the user's Lua.
    let buffer_id = lua.app_data_ref::<Editor>()?.view(core_view)?.buffer_id();
    let hints = display::hints(lua, buffer_id);
    let (place, version, path, name, mut damage, overlay_epoch, selection_sig) = {
        let mut editor = lua.app_data_mut::<Editor>()?;
        let (view, buffer) = editor.view_and_buffer_mut(core_view)?;
        follow_caret(view, buffer, place, rows, hints.wrap);
        let version = buffer.version();
        // Overlays outlived by an edit are dropped here, once, on the first
        // render after the buffer moved (docs/search.org §5): dropping bumps
        // the epoch, so previously painted lines repaint clean below.
        view.drop_stale_overlays(version);
        (
            place.wire(buffer),
            version,
            buffer.file_path().map(|p| p.to_string()),
            buffer.display_name().map(str::to_owned),
            buffer.take_damage(),
            view.overlay_epoch(),
            selection_signature(view, buffer),
        )
    };

    decorations::prune(lua, buffer_id, &damage);

    // Sync the syntax tree and fold in lines whose highlighting changed
    // without a text edit (attach repaint, cross-line reparse effects).
    damage.merge(&highlight::refresh(lua, buffer_id, &damage));

    let diag_epoch = diagnostics::epoch(lua, buffer_id);
    let syntax_epoch = highlight::epoch(lua, buffer_id);
    let decoration_epoch = decorations::epoch(lua, buffer_id);
    let state = RenderState {
        place,
        rows,
        version,
        path,
        name,
        hints,
        overlay_epoch,
        diag_epoch,
        syntax_epoch,
        decoration_epoch,
        panel_epoch: panel::epoch(lua, core_view),
        selection_sig,
    };
    // Snapshot on a viewport change (resize / scroll / wrapping, each of which
    // moves the `sent_range`), when the text goes into or out of a cell grid,
    // which lays every line out anew (docs/display.org DV-21), on — the
    // multi-client observer case (P4-10) — a buffer that advanced while a
    // sibling view already drained the damage, on an overlay change
    // (set/clear/stale drop), which damages no lines but restyles any it
    // covered, or on a selection change, which restyles lines the same way
    // (K-10).
    let viewport_changed = last.as_ref().is_none_or(|l| {
        l.place.top_line != place.top_line || l.rows != rows || l.hints.wrap != hints.wrap
    });
    let grid_changed = last
        .as_ref()
        .is_some_and(|l| l.hints.cell_grid != hints.cell_grid);
    let stale_without_damage =
        damage.is_empty() && last.as_ref().is_some_and(|l| l.version != version);
    let overlay_changed = last
        .as_ref()
        .is_some_and(|l| l.overlay_epoch != overlay_epoch);
    let diagnostics_changed = last.as_ref().is_some_and(|l| l.diag_epoch != diag_epoch);
    let syntax_changed = last
        .as_ref()
        .is_some_and(|l| l.syntax_epoch != syntax_epoch);
    let decorations_changed = last
        .as_ref()
        .is_some_and(|l| l.decoration_epoch != decoration_epoch);
    let selection_changed = last
        .as_ref()
        .is_some_and(|l| l.selection_sig != selection_sig);
    if viewport_changed
        || grid_changed
        || stale_without_damage
        || overlay_changed
        || diagnostics_changed
        || syntax_changed
        || decorations_changed
        || selection_changed
    {
        return Some((
            Render::Snapshot(snapshot(
                lua, core_view, wire_view, place, rows, hints.wrap,
            )?),
            state,
        ));
    }

    let (total, indices) = {
        let editor = lua.app_data_ref::<Editor>()?;
        let buffer = editor.buffer(buffer_id)?;
        let total = buffer.len_lines();
        let indices: Vec<usize> =
            sent_range(place.top_line as usize, rows as usize, hints.wrap, total)
                .filter(|&index| damage.contains(index))
                .collect();
        (total, indices)
    };
    let spans = highlight::line_spans(lua, buffer_id, &indices);
    let selection_style = selection_style(lua, selection_sig);

    let editor = lua.app_data_ref::<Editor>()?;
    let view = editor.view(core_view)?;
    let buffer = editor.buffer(buffer_id)?;
    // Paint order (docs/display.org DV-17, docs/lsp.org §6, K-10): syntax,
    // then decorations, then diagnostics, then view overlays, then
    // selections — search highlights win over squiggles and a region wins
    // over both, by later paint.
    let spans = decorations::merge_spans(lua, buffer, buffer_id, spans, &indices);
    let spans = diagnostics::merge_spans(lua, buffer, buffer_id, spans, &indices);
    let spans = merge_overlays(view, buffer, spans, &indices);
    let spans = merge_selections(view, buffer, spans, &indices, selection_style);
    let marks = decorations::line_marks(lua, buffer, buffer_id, &indices);
    let lines = indices
        .iter()
        .map(|&index| {
            let hints = line_hints(marks.get(&index).map_or(&[], Vec::as_slice));
            line_update(buffer, index, spans_for(&spans, index), hints)
        })
        .collect();

    let delta = ViewDelta {
        view: wire_view,
        version,
        place,
        // A structural edit may have shrunk the buffer; over-reporting is
        // harmless (the client evicts nothing when no cached line is past
        // the end).
        truncate: damage.from.map(|_| total as u64),
        lines,
        cursors: cursor_markers(view, buffer),
    };
    Some((Render::Delta(delta), state))
}

/// The wire's form of what a buffer's settings say about drawing it. Line
/// numbers are the wire's default, so it is their absence that is named.
pub(crate) fn view_hints(hints: Hints) -> Vec<ViewHint> {
    let mut named = Vec::new();
    if !hints.line_numbers {
        named.push(ViewHint::NoLineNumbers);
    }
    if hints.wrap {
        named.push(ViewHint::Wrap);
    }
    if hints.cell_grid {
        named.push(ViewHint::CellGrid);
    }
    named
}

/// Build `core_view`'s wire panel from the engine's winning producer
/// (CP-1, DP-12): completion's session while it has rows, else the
/// generic store's highest-priority one. Rows arrive pre-paged and
/// pre-styled, so this is a pure representation change. `None` when the
/// view shows no panel.
pub(crate) fn panel(lua: &Lua, core_view: CoreViewId, wire_view: WireViewId) -> Option<Panel> {
    let data = panel::winner(lua, core_view)?;
    let selected = data.selected.map(|row| row as usize);
    // DV-5: the selected row reads as one bar whatever its text is. A theme
    // without the style leaves it to the row's own spans.
    let hints = |row| match data.selected_style {
        style if style > 0 && selected == Some(row) => vec![LineHint::Fill(StyleId(style))],
        _ => Vec::new(),
    };
    Some(Panel {
        view: wire_view,
        serial: panel::epoch(lua, core_view),
        anchor: match data.anchor {
            panel::PanelDataAnchor::Text { line, col } => PanelAnchor::Text { line, col },
            panel::PanelDataAnchor::EchoArea => PanelAnchor::EchoArea,
        },
        rows: data
            .rows
            .into_iter()
            .enumerate()
            .map(|(row, spans)| PanelRow {
                spans: spans
                    .into_iter()
                    .map(|(text, style)| StyledSpan {
                        text,
                        style: StyleId(style),
                    })
                    .collect(),
                hints: hints(row),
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
                let bit = |on, bit| if on { bit } else { 0 };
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
                        attrs: bit(def.dim, Style::DIM) | bit(def.reverse, Style::REVERSE),
                    },
                )
            })
            .collect(),
    }
}

/// Look for the view's caret on behalf of the window at `place`, and move the
/// window to where a command asked for, and to the caret if it follows.
fn follow_caret(
    view: &mut View,
    buffer: &mut Buffer,
    place: &mut WindowPlace,
    rows: u64,
    wraps: bool,
) {
    let described = place.visible(buffer, rows, wraps);
    let is_described = described == (view.scroll_top(buffer), view.viewport_height() as u64);
    if let Some(caret) = view.primary().head_offset(buffer) {
        place.caret(buffer, caret, view.own_edits());
    }
    place.requested(buffer, view.scroll_request(buffer));
    view.take_scroll_request();
    place.follow(buffer, rows);
    // The window commands are told about is still the one they were told about,
    // while another client's window of the view moves without their knowing.
    if is_described {
        let (top, lines) = place.visible(buffer, rows, wraps);
        view.set_visible(buffer, top, lines as usize, place.following());
    }
}

/// The lines a client holds for a window of `rows` rows from line `top` on, of
/// a buffer with `total`. One that wraps is laid out by the client, which looks
/// for the caret and turns the wheel among them, up to a window's height either
/// way before it is answered (docs/display.org DV-14). So it has as many lines
/// above the window, and twice as many from its top on.
fn sent_range(top: usize, rows: usize, wrap: bool, total: usize) -> std::ops::Range<usize> {
    let (above, below) = if wrap {
        (rows, rows.saturating_mul(2))
    } else {
        (0, rows)
    };
    let top = top.min(total);
    top.saturating_sub(above)..top.saturating_add(below).min(total)
}

/// Build a full snapshot of a window on `core_view`, addressed by its wire id.
/// The caller is expected to have run [`highlight::refresh`] this render.
pub(crate) fn snapshot(
    lua: &Lua,
    core_view: CoreViewId,
    wire_view: WireViewId,
    place: Place,
    rows: u64,
    wraps: bool,
) -> Option<ViewSnapshot> {
    let (buffer_id, indices, version, selection_sig) = {
        let editor = lua.app_data_ref::<Editor>()?;
        let view = editor.view(core_view)?;
        let buffer_id = view.buffer_id();
        let buffer = editor.buffer(buffer_id)?;
        let total = buffer.len_lines();
        let indices: Vec<usize> =
            sent_range(place.top_line as usize, rows as usize, wraps, total).collect();
        (
            buffer_id,
            indices,
            buffer.version(),
            selection_signature(view, buffer),
        )
    };
    let spans = highlight::line_spans(lua, buffer_id, &indices);
    let selection_style = selection_style(lua, selection_sig);

    let editor = lua.app_data_ref::<Editor>()?;
    let view = editor.view(core_view)?;
    let buffer = editor.buffer(buffer_id)?;
    // Same paint order as the delta path: decorations under diagnostics
    // under overlays under selections.
    let spans = decorations::merge_spans(lua, buffer, buffer_id, spans, &indices);
    let spans = diagnostics::merge_spans(lua, buffer, buffer_id, spans, &indices);
    let spans = merge_overlays(view, buffer, spans, &indices);
    let spans = merge_selections(view, buffer, spans, &indices, selection_style);
    let marks = decorations::line_marks(lua, buffer, buffer_id, &indices);
    let lines = indices
        .iter()
        .map(|&index| {
            let hints = line_hints(marks.get(&index).map_or(&[], Vec::as_slice));
            line_update(buffer, index, spans_for(&spans, index), hints)
        })
        .collect();

    Some(ViewSnapshot {
        view: wire_view,
        version,
        place,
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

    let lines = highlight::line_extents(buffer, indices);
    let mut map = spans.unwrap_or_default();
    for name in names {
        highlight::paint_ranges(&mut map, &lines, &view.overlays()[name].spans);
    }
    Some(map)
}

/// The interned `selection` style, resolved only when the view has a region
/// (`selection_sig != 0`) and — this matters — while no app data is borrowed:
/// interning may create the style registry with `set_app_data`, which panics
/// under any live app-data borrow, so the lookup runs between the render's
/// editor borrows rather than inside the merge. `None` when the theme has no
/// such group.
fn selection_style(lua: &Lua, selection_sig: u64) -> Option<u32> {
    if selection_sig == 0 {
        return None;
    }
    highlight::style_for_group(lua, "selection").ok().flatten()
}

/// Paint every non-collapsed cursor's `[min(anchor, head), max)` in the
/// `selection` theme group, last in the paint order (K-10). A view whose
/// cursors are all collapsed — the common case — adds nothing; an unthemed
/// group (`style` is `None`) paints nothing.
fn merge_selections(
    view: &View,
    buffer: &Buffer,
    spans: Option<std::collections::HashMap<usize, Vec<LineSpan>>>,
    indices: &[usize],
    style: Option<u32>,
) -> Option<std::collections::HashMap<usize, Vec<LineSpan>>> {
    let Some(style) = style else {
        return spans;
    };
    let mut ranges: Vec<std::ops::Range<usize>> = view
        .cursors()
        .iter()
        .filter_map(|cursor| {
            let anchor = cursor.anchor_offset(buffer)?;
            let head = cursor.head_offset(buffer)?;
            (anchor != head).then(|| anchor.min(head)..anchor.max(head))
        })
        .collect();
    if ranges.is_empty() {
        return spans;
    }
    ranges.sort_by_key(|range| range.start);
    let ranges: Vec<(std::ops::Range<usize>, u32)> =
        ranges.into_iter().map(|range| (range, style)).collect();

    let lines = highlight::line_extents(buffer, indices);
    let mut map = spans.unwrap_or_default();
    highlight::paint_ranges(&mut map, &lines, &ranges);
    Some(map)
}

/// The K-10 selection signature: a hash of every non-collapsed cursor's
/// `(anchor, head)`, in cursor order; `0` when all are collapsed. Two renders
/// with equal signatures paint the same region, so the render decision can
/// treat a mismatch like an overlay-epoch change.
fn selection_signature(view: &View, buffer: &Buffer) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    let mut any = false;
    for cursor in view.cursors() {
        let (Some(anchor), Some(head)) = (cursor.anchor_offset(buffer), cursor.head_offset(buffer))
        else {
            continue;
        };
        if anchor != head {
            any = true;
            (anchor, head).hash(&mut hasher);
        }
    }
    if any { hasher.finish().max(1) } else { 0 }
}

/// The full styled content of one logical line: highlight spans over the
/// line's text, gaps in the default style. A single default span (the D-3
/// shape) when the buffer has no highlighter.
fn line_update(
    buffer: &Buffer,
    index: usize,
    spans: Option<&[LineSpan]>,
    hints: Vec<LineHint>,
) -> LineUpdate {
    let text = buffer
        .line(index)
        .map(|line| strip_eol(&line))
        .unwrap_or_default();
    LineUpdate {
        line: index as u64,
        spans: styled_spans(&text, spans),
        hints,
    }
}

/// The hints for a line's decorations: at most one fill and one sign, the
/// last of each.
fn line_hints(marks: &[LineMark]) -> Vec<LineHint> {
    let last = |wanted: fn(&LineMark) -> bool| marks.iter().rev().find(|&mark| wanted(mark));
    [
        last(|mark| matches!(mark, LineMark::Fill(_))),
        last(|mark| matches!(mark, LineMark::Sign(..))),
    ]
    .into_iter()
    .flatten()
    .map(|mark| match mark {
        LineMark::Fill(style) => LineHint::Fill(StyleId(*style)),
        LineMark::Sign(text, style) => LineHint::Sign(StyledSpan {
            text: text.clone(),
            style: StyleId(*style),
        }),
    })
    .collect()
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
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::place::ViewportMoved;

    fn texts(spans: &[StyledSpan]) -> Vec<(String, u32)> {
        spans
            .iter()
            .map(|span| (span.text.clone(), span.style.0))
            .collect()
    }

    #[test]
    fn a_window_is_sent_the_lines_it_shows_and_a_wrapped_one_those_around_it() {
        // The first line, the rows, the lines there are; then what is sent
        // unwrapped and wrapped.
        let cases = [
            ((0, 10, 100), 0..10, 0..20),
            ((4, 10, 100), 4..14, 0..24),
            ((50, 10, 100), 50..60, 40..70),
            ((85, 10, 100), 85..95, 75..100),
            ((99, 10, 100), 99..100, 89..100),
            ((0, 10, 1), 0..1, 0..1),
            // A line that is gone, and a window no buffer fills.
            ((100, 10, 100), 100..100, 90..100),
            ((120, 10, 100), 100..100, 90..100),
            ((3, usize::MAX, 100), 3..100, 0..100),
        ];
        for ((top, rows, total), unwrapped, wrapped) in cases {
            let sent = [false, true].map(|wrap| sent_range(top, rows, wrap, total));
            assert_eq!(sent, [unwrapped, wrapped], "{rows} rows from {top}");
        }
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

    #[test]
    fn dim_and_reverse_reach_the_palette_as_bits() {
        for (dim, reverse) in [(false, false), (true, false), (false, true), (true, true)] {
            let def = StyleDef {
                dim,
                reverse,
                ..StyleDef::default()
            };
            let update = style_updates(vec![(3, def)]);
            let [(StyleId(3), style)] = update.entries[..] else {
                panic!("one entry: {update:?}");
            };
            assert_eq!((style.dim(), style.reverse()), (dim, reverse));
            let plain = Style { attrs: 0, ..style };
            assert_eq!(plain, Style::default());
        }
    }

    // ── Overlay merge (docs/search.org §5) ────────────────────────────

    use iota_core::buffer::BufferId;
    use iota_core::edit::EditOp;
    use iota_core::search::SearchSpec;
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

    // ── Selection paint (docs/keybinding_packages.org K-10) ──────────────

    /// How many rows of text the windows of these tests have.
    const ROWS: u64 = 5;

    /// A runtime with the neutral install (the theme included), one buffer
    /// of `text`, and a core view on it that a window of [`ROWS`] shows.
    async fn runtime_with_view(
        text: &str,
    ) -> (iota_lua::runtime::LuaRuntime, BufferId, CoreViewId) {
        use iota_lua::runtime::LuaRuntime;
        let mut editor = Editor::new();
        let id = editor.create_buffer_from_text(text);
        let core_view = editor.open_view(id).unwrap();
        let runtime = LuaRuntime::new(editor).unwrap();
        iota_lua::ui::install(runtime.lua()).unwrap();
        iota_lua::register::install(runtime.lua()).unwrap();
        let dispatcher = iota_lua::command::Dispatcher::new(std::sync::Arc::new(
            iota_lua::scheduler::Scheduler::new(tokio::runtime::Handle::current()),
        ));
        dispatcher.install(runtime.lua()).unwrap();
        iota_lua::keymap::install(runtime.lua()).unwrap();
        {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            let (view, buffer) = editor.view_and_buffer_mut(core_view).unwrap();
            view.set_visible(buffer, 0, ROWS as usize, true);
        }
        (runtime, id, core_view)
    }

    /// The place of a window opened on `view` where the view is.
    fn window_on(lua: &Lua, view: CoreViewId) -> WindowPlace {
        let mut editor = lua.app_data_mut::<Editor>().unwrap();
        let (view_ref, buffer) = editor.view_and_buffer_mut(view).unwrap();
        let top = view_ref.scroll_top(buffer);
        let caret = view_ref.primary().head_offset(buffer).unwrap();
        WindowPlace::new(view, view_ref.buffer_id(), buffer, top, caret, 0).unwrap()
    }

    /// Resolving a buffer's settings runs the user's Lua, which may do
    /// anything a command may. It comes before a render reads the buffer, so
    /// the render is of one state.
    #[tokio::test]
    async fn an_edit_made_while_settings_resolve_is_in_the_same_render() {
        let (runtime, id, core_view) = runtime_with_view("one\ntwo\n").await;
        let wire = WireViewId(1);
        let mut place = window_on(runtime.lua(), core_view);
        let (_, first) = render(runtime.lua(), core_view, wire, None, &mut place, ROWS).unwrap();
        runtime
            .exec(
                r#"local get = iota.settings.get
                   iota.settings.get = function(...)
                     iota.settings.get = get
                     iota.buffers()[1]:insert(0, "x")
                     return get(...)
                   end
                   iota.settings.set("tab_width", 4)"#,
            )
            .unwrap();
        let (message, state) = render(
            runtime.lua(),
            core_view,
            wire,
            Some(first),
            &mut place,
            ROWS,
        )
        .unwrap();
        let version = {
            let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
            editor.buffer(id).unwrap().version()
        };
        assert_eq!(state.version, version);
        let Render::Delta(delta) = message else {
            panic!("an edit on one line is a delta");
        };
        assert_eq!(delta.version, version);
        assert_eq!(delta.lines[0].spans[0].text, "xone");
    }

    /// The selection is the last paint: it wins over the overlay it covers,
    /// the rest of the overlay survives, and a view whose cursors are all
    /// collapsed leaves the spans untouched.
    #[tokio::test]
    async fn selections_paint_last_and_collapsed_cursors_paint_nothing() {
        let (runtime, id, core_view) = runtime_with_view("cat dog\n").await;
        let selection = highlight::style_for_group(runtime.lua(), "selection")
            .unwrap()
            .unwrap();
        assert_ne!(selection, 7);

        // Overlay 0..5, selection 0..3 on the editor's own view.
        {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            let (view, buffer) = editor.view_and_buffer_mut(core_view).unwrap();
            let version = buffer.version();
            view.set_overlay(
                "search",
                Overlay {
                    version,
                    spans: vec![(0..5, 7)],
                },
            );
            view.primary().extend_to(buffer, 3).unwrap();
        }
        let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        let view = editor.view(core_view).unwrap();
        let buffer = editor.buffer(id).unwrap();
        let spans = merge_overlays(view, buffer, None, &[0]);
        let map = merge_selections(view, buffer, spans, &[0], Some(selection)).unwrap();
        assert_eq!(
            map[&0],
            vec![
                LineSpan {
                    start: 0,
                    end: 3,
                    style: selection
                },
                LineSpan {
                    start: 3,
                    end: 5,
                    style: 7
                },
            ]
        );

        // A detached view with a collapsed cursor: nothing added.
        let collapsed = {
            drop(editor);
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            let buffer = editor.buffer_mut(id).unwrap();
            View::new(BufferId::default(), buffer).unwrap()
        };
        let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        let buffer = editor.buffer(id).unwrap();
        let before = Some(std::collections::HashMap::from([(
            0,
            vec![LineSpan {
                start: 0,
                end: 5,
                style: 7,
            }],
        )]));
        assert_eq!(
            merge_selections(&collapsed, buffer, before.clone(), &[0], Some(selection)),
            before
        );
    }

    /// Through the real render decision: a plain caret move is a lineless
    /// delta, extending the selection re-snapshots with the region painted,
    /// moving its head re-snapshots again, and collapsing re-snapshots once
    /// more to clear the paint (the signature returns to zero).
    #[tokio::test]
    async fn a_selection_change_re_snapshots_and_a_plain_caret_move_does_not() {
        let (runtime, _id, core_view) = runtime_with_view("cat dog\nfish\n").await;
        let wire = WireViewId(0);
        let selection = highlight::style_for_group(runtime.lua(), "selection")
            .unwrap()
            .unwrap();
        let lua = runtime.lua();

        let mut place = window_on(lua, core_view);
        let (first, state) = render(lua, core_view, wire, None, &mut place, ROWS).unwrap();
        assert!(matches!(first, Render::Snapshot(_)));
        assert_eq!(state.selection_sig, 0);

        let move_to = |offset: usize| {
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            let (view, buffer) = editor.view_and_buffer_mut(core_view).unwrap();
            view.primary().move_to(buffer, offset).unwrap();
        };
        let extend_to = |offset: usize| {
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            let (view, buffer) = editor.view_and_buffer_mut(core_view).unwrap();
            view.primary().extend_to(buffer, offset).unwrap();
        };

        move_to(4);
        let (second, state) = render(lua, core_view, wire, Some(state), &mut place, ROWS).unwrap();
        match second {
            Render::Delta(delta) => {
                assert!(delta.lines.is_empty(), "a caret move repaints nothing");
                assert_eq!(delta.cursors[0].column, 4);
            }
            Render::Snapshot(_) => panic!("a collapsed caret move must not snapshot"),
        }
        assert_eq!(state.selection_sig, 0);

        extend_to(7);
        let (third, state) = render(lua, core_view, wire, Some(state), &mut place, ROWS).unwrap();
        let Render::Snapshot(snapshot) = third else {
            panic!("a new selection must snapshot");
        };
        assert_ne!(state.selection_sig, 0);
        let painted: Vec<(String, u32)> = snapshot.lines[0]
            .spans
            .iter()
            .filter(|span| span.style == StyleId(selection))
            .map(|span| (span.text.clone(), span.style.0))
            .collect();
        assert_eq!(painted, vec![("dog".to_owned(), selection)]);
        assert!(
            snapshot.lines[1]
                .spans
                .iter()
                .all(|span| span.style != StyleId(selection)),
            "the second line is outside the region"
        );

        extend_to(5);
        let (fourth, state) = render(lua, core_view, wire, Some(state), &mut place, ROWS).unwrap();
        assert!(
            matches!(fourth, Render::Snapshot(_)),
            "a moved head repaints"
        );
        let sig_after_move = state.selection_sig;
        assert_ne!(sig_after_move, 0);

        move_to(5);
        let (fifth, state) = render(lua, core_view, wire, Some(state), &mut place, ROWS).unwrap();
        let Render::Snapshot(snapshot) = fifth else {
            panic!("collapsing must repaint the region away");
        };
        assert_eq!(state.selection_sig, 0);
        assert!(
            snapshot
                .lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .all(|span| span.style != StyleId(selection))
        );
    }

    // ── First-render clamp (workspaces_sessions.org WS-10) ───────────────

    /// A caret placed before its view was ever drawn — a restored session, a
    /// buffer switch — is inside the viewport of the view's first frame, and
    /// the corrected scroll is the view's own from then on.
    #[tokio::test]
    async fn a_first_render_reveals_a_caret_placed_off_screen() {
        let text: String = (0..300).map(|i| format!("line {i}\n")).collect();
        let (runtime, id, core_view) = runtime_with_view(&text).await;
        let lua = runtime.lua();
        {
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            let (view, buffer) = editor.view_and_buffer_mut(core_view).unwrap();
            let offset = buffer.line_to_byte(200).unwrap();
            view.primary().move_to(buffer, offset).unwrap();
        }

        let mut place = window_on(lua, core_view);
        let (first, state) = render(lua, core_view, WireViewId(0), None, &mut place, ROWS).unwrap();
        assert_eq!(caret_line(&runtime, core_view), 200);
        assert!(
            shows_caret(&runtime, core_view, &state),
            "the caret line is inside the first frame's viewport"
        );
        let Render::Snapshot(snapshot) = first else {
            panic!("a first render is a snapshot");
        };
        assert_eq!(snapshot.place, state.place);
        assert!(snapshot.lines.iter().any(|line| line.line == 200));

        let editor = lua.app_data_ref::<Editor>().unwrap();
        let scroll_top = editor
            .view(core_view)
            .unwrap()
            .scroll_top(editor.buffer(id).unwrap());
        let expected = editor
            .buffer(id)
            .unwrap()
            .line_to_byte(state.place.top_line as usize)
            .unwrap();
        assert_eq!(scroll_top, expected, "the clamp persists the new scroll");
    }

    // ── Edits made elsewhere (DESIGN §3.2) ───────────────────────────────

    /// The last fill and the last sign are what a line gets, after an edit as
    /// in a snapshot, and a range lies between syntax and diagnostics.
    #[tokio::test]
    async fn decorations_reach_the_wire_in_a_snapshot_and_in_a_delta() {
        let (runtime, id, view) = runtime_with_view("one two\n").await;
        let lua = runtime.lua();
        runtime.exec("buf = iota.buffers()[1]").unwrap();
        runtime
            .exec(
                r#"buf:set_decorations("a", {
                     { line = 0, fill = "diff.removed" }, { line = 0, sign = { "-", "diff.removed" } },
                     { from = 0, to = 7, group = "keyword" },
                   })
                   buf:set_decorations("b", {
                     { line = 0, sign = { "+", "diff.added" } }, { line = 0, fill = "diff.added" },
                   })"#,
            )
            .unwrap();
        let publish = |start: u64, end: u64| {
            let at = |character: u64| serde_json::json!({ "line": 0, "character": character });
            let range = serde_json::json!({ "start": at(start), "end": at(end) });
            let list = serde_json::json!([{ "range": range, "severity": 1, "message": "" }]);
            assert!(diagnostics::publish(lua, id, &list, true));
        };
        publish(4, 7);
        let style = |group: &str| StyleId(highlight::style_for_group(lua, group).unwrap().unwrap());
        let added = style("diff.added");
        let hints = [
            LineHint::Fill(added),
            LineHint::Sign(StyledSpan {
                text: "+".to_owned(),
                style: added,
            }),
        ];
        let runs = |line: &LineUpdate| -> Vec<(String, StyleId)> {
            let spans = line.spans.iter();
            spans.map(|span| (span.text.clone(), span.style)).collect()
        };

        let mut place = window_on(lua, view);
        let (first, state) = render(lua, view, WireViewId(0), None, &mut place, ROWS).unwrap();
        let Render::Snapshot(snapshot) = first else {
            panic!("the first render is a snapshot");
        };
        assert_eq!(snapshot.lines[0].hints, hints);
        assert_eq!(snapshot.lines[1].hints, []);
        assert_eq!(
            runs(&snapshot.lines[0]),
            [
                ("one ".to_owned(), style("keyword")),
                ("two".to_owned(), style("diagnostic.error")),
            ]
        );

        edit(&runtime, view, 0, 0, "x");
        let (second, _) = render(lua, view, WireViewId(0), Some(state), &mut place, ROWS).unwrap();
        let Render::Delta(delta) = second else {
            panic!("an edit is a delta");
        };
        assert_eq!(delta.lines[0].hints, hints);
        assert_eq!(
            runs(&delta.lines[0]),
            [
                ("x".to_owned(), StyleId(0)),
                ("one ".to_owned(), style("keyword")),
                ("two".to_owned(), style("diagnostic.error")),
            ]
        );
    }

    /// What decorations cost: 10 000 lines with a fill and three ranges each
    /// set in one call, ten decorated lines appended, one window rendered,
    /// one key typed at the top, which moves every mark, and a decorated word
    /// replaced on every line, which kills a range on each. The numbers are in
    /// docs/display.org §6. Run:
    /// `cargo test -p iota-server --release measure_decorations -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    #[allow(clippy::print_stdout)]
    async fn measure_decorations() {
        const LINES: usize = 10_000;
        const ROUNDS: usize = 40;
        let line = "let value = compute(value); // a comment\n";
        let mut costs: Vec<(&str, Vec<std::time::Duration>)> = Vec::new();
        let mut note = |what: &'static str, cost| match costs.iter_mut().find(|c| c.0 == what) {
            Some((_, all)) => all.push(cost),
            None => costs.push((what, vec![cost])),
        };
        for _ in 0..ROUNDS {
            let (runtime, id, view) = runtime_with_view(&line.repeat(LINES)).await;
            let lua = runtime.lua();
            runtime.exec("buf = iota.buffers()[1]").unwrap();
            runtime
                .exec(&format!(
                    r#"WIDTH = {}
                       function items(first, last)
                         local out = {{}}
                         for line = first, last do
                           local at = line * WIDTH
                           out[#out + 1] = {{ line = line, fill = "diff.added" }}
                           out[#out + 1] = {{ from = at, to = at + 3, group = "keyword" }}
                           out[#out + 1] = {{ from = at + 12, to = at + 19, group = "function" }}
                           out[#out + 1] = {{ from = at + 28, to = at + 40, group = "comment" }}
                         end
                         return out
                       end
                       ALL, MORE = items(0, {}), items({}, {})
                       ONE = {{ line = {}, fill = "diff.added" }}"#,
                    line.len(),
                    LINES - 1,
                    LINES,
                    LINES + 9,
                    LINES + 9,
                ))
                .unwrap();
            let mut place = window_on(lua, view);
            let mut draw = |last| {
                render(lua, view, WireViewId(0), last, &mut place, 50)
                    .unwrap()
                    .1
            };
            let state = draw(None);
            let held = |lua: &Lua| {
                let editor = lua.app_data_ref::<Editor>().unwrap();
                let buffer = editor.buffer(id).unwrap();
                (buffer.mark_count(), buffer.line_anchor_count())
            };

            let start = std::time::Instant::now();
            edit(&runtime, view, 0, 0, "x");
            draw(Some(state.clone()));
            note("key at the top, undecorated", start.elapsed());
            edit_undo(&runtime, view);
            let state = draw(Some(state));

            let before = held(lua);
            let start = std::time::Instant::now();
            runtime.exec("buf:set_decorations('n', ALL)").unwrap();
            note("set_decorations", start.elapsed());
            let (marks, anchors) = held(lua);
            assert_eq!((marks - before.0, anchors), (6 * LINES, LINES));

            let start = std::time::Instant::now();
            let state = draw(Some(state));
            note("render", start.elapsed());

            let start = std::time::Instant::now();
            edit(&runtime, view, 0, 0, "x");
            note("key at the top, decorated: edit", start.elapsed());
            let state = draw(Some(state));
            note(
                "key at the top, decorated: edit and render",
                start.elapsed(),
            );
            edit_undo(&runtime, view);
            let state = draw(Some(state));

            let end = line.len() * LINES;
            {
                let mut editor = lua.app_data_mut::<Editor>().unwrap();
                let (_, buffer) = editor.view_and_buffer_mut(view).unwrap();
                buffer.insert(end, &line.repeat(10)).unwrap();
            }
            let start = std::time::Instant::now();
            runtime.exec("buf:add_decorations('n', MORE)").unwrap();
            note("add_decorations, 10 lines", start.elapsed());
            let start = std::time::Instant::now();
            runtime
                .exec("buf:add_decorations('other', { ONE })")
                .unwrap();
            note("add_decorations, one fill", start.elapsed());
            runtime.exec("buf:clear_decorations('other')").unwrap();
            draw(Some(state));

            let start = std::time::Instant::now();
            runtime.exec("buf:clear_decorations('n')").unwrap();
            note("clear_decorations", start.elapsed());
            assert_eq!(held(lua), before);

            runtime.exec("buf:set_decorations('n', ALL)").unwrap();
            let state = draw(None);
            {
                let mut editor = lua.app_data_mut::<Editor>().unwrap();
                let (_, buffer) = editor.view_and_buffer_mut(view).unwrap();
                let word = SearchSpec {
                    pattern: "let".to_owned(),
                    ..SearchSpec::default()
                };
                let replaced = buffer.replace_all(&word, "var", Some(0..end)).unwrap();
                assert_eq!(replaced, LINES);
            }
            let start = std::time::Instant::now();
            draw(Some(state));
            note(
                "render after a replaced word on every line",
                start.elapsed(),
            );
            assert_eq!(held(lua).0 - before.0, 4 * LINES);
        }
        for (what, mut all) in costs {
            all.sort();
            println!(
                "{what:<45} min {:>10.1?}  p50 {:>10.1?}  max {:>10.1?}",
                all[0],
                all[all.len() / 2],
                all[all.len() - 1]
            );
        }
    }

    /// Two views on thirty numbered lines, and a window on the second one with
    /// line 10 first and the caret on line `caret`, drawn once.
    struct Watching {
        runtime: iota_lua::runtime::LuaRuntime,
        buffer: BufferId,
        typing: CoreViewId,
        view: CoreViewId,
        place: WindowPlace,
        state: RenderState,
    }

    impl Watching {
        async fn new(caret: usize) -> Self {
            let text: String = (0..30).map(|i| format!("line {i}\n")).collect();
            let (runtime, buffer, typing) = runtime_with_view(&text).await;
            let view = {
                let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
                let watching = editor.open_view(buffer).unwrap();
                let (view, buffer) = editor.view_and_buffer_mut(watching).unwrap();
                let (top, at) = (
                    buffer.line_to_byte(10).unwrap(),
                    buffer.line_to_byte(caret).unwrap(),
                );
                view.primary().move_to(buffer, at + 2).unwrap();
                view.set_visible(buffer, top, ROWS as usize, true);
                watching
            };
            let mut place = window_on(runtime.lua(), view);
            let first = render(runtime.lua(), view, WireViewId(0), None, &mut place, ROWS);
            let (_, state) = first.unwrap();
            Self {
                runtime,
                buffer,
                typing,
                view,
                place,
                state,
            }
        }

        /// Turn the wheel until line 10 is first, which leaves the caret where
        /// it is.
        fn peek(&mut self) {
            {
                let mut editor = self.runtime.lua().app_data_mut::<Editor>().unwrap();
                let buffer = editor.buffer_mut(self.buffer).unwrap();
                let turn = ViewportMoved {
                    serial: 1,
                    version: buffer.version(),
                    placement: self.state.place.placement,
                    first_line: 10,
                    line_count: ROWS,
                    by_user: true,
                };
                self.place.reported(buffer, &turn);
            }
            assert_eq!(self.draw().0, 10);
        }

        /// Draw the window. Returns its first line and the caret's.
        fn draw(&mut self) -> (u64, u64) {
            let (_, state) = render(
                self.runtime.lua(),
                self.view,
                WireViewId(0),
                Some(self.state.clone()),
                &mut self.place,
                ROWS,
            )
            .unwrap();
            self.state = state;
            (
                self.state.place.top_line,
                caret_line(&self.runtime, self.view),
            )
        }
    }

    fn caret_line(runtime: &iota_lua::runtime::LuaRuntime, view: CoreViewId) -> u64 {
        let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        let view = editor.view(view).unwrap();
        let buffer = editor.buffer(view.buffer_id()).unwrap();
        let caret = view.primary().head_offset(buffer).unwrap();
        buffer.byte_to_line(caret).unwrap() as u64
    }

    fn shows_caret(
        runtime: &iota_lua::runtime::LuaRuntime,
        view: CoreViewId,
        state: &RenderState,
    ) -> bool {
        let top = state.place.top_line;
        (top..top + state.rows).contains(&caret_line(runtime, view))
    }

    fn edit_undo(runtime: &iota_lua::runtime::LuaRuntime, view: CoreViewId) {
        let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
        assert!(editor.undo(view).unwrap());
    }

    fn edit(
        runtime: &iota_lua::runtime::LuaRuntime,
        view: CoreViewId,
        line: usize,
        delete: usize,
        text: &str,
    ) {
        let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
        let buffer = editor.buffer(editor.view(view).unwrap().buffer_id());
        let at = buffer.unwrap().line_to_byte(line).unwrap();
        let end = buffer.unwrap().line_to_byte(line + delete).unwrap();
        editor
            .edit(
                view,
                &[
                    EditOp::Delete { range: at..end },
                    EditOp::Insert {
                        at,
                        text: text.to_owned(),
                    },
                ],
            )
            .unwrap();
    }

    #[tokio::test]
    async fn an_edit_above_a_window_does_not_scroll_it() {
        let mut window = Watching::new(12).await;
        window.peek();
        edit(&window.runtime, window.typing, 0, 0, "one\ntwo\nthree\n");
        assert_eq!(window.draw(), (13, 15));
        edit(&window.runtime, window.typing, 0, 6, "");
        assert_eq!(window.draw(), (7, 9));
        for _ in 0..2 {
            edit_undo(&window.runtime, window.typing);
        }
        assert_eq!(window.draw(), (10, 12));
    }

    /// The caret is on line 25, out of sight: the window was wheeled away.
    /// An edit above changes its line number without having moved it.
    #[tokio::test]
    async fn an_edit_above_a_peeking_window_leaves_the_peek() {
        let mut window = Watching::new(25).await;
        window.peek();
        edit(&window.runtime, window.typing, 0, 0, "one\ntwo\n");
        assert_eq!(window.draw(), (12, 27));
        edit(&window.runtime, window.typing, 20, 0, "below\n");
        assert_eq!(window.draw(), (12, 28));

        // Typing in the peeking window itself brings its caret back.
        {
            let mut editor = window.runtime.lua().app_data_mut::<Editor>().unwrap();
            let head = {
                let view = editor.view(window.view).unwrap();
                let buffer = editor.buffer(view.buffer_id()).unwrap();
                view.primary().head_offset(buffer).unwrap()
            };
            editor
                .edit(
                    window.view,
                    &[EditOp::Insert {
                        at: head,
                        text: "x".to_owned(),
                    }],
                )
                .unwrap();
        }
        assert_eq!(window.draw(), (24, 28));
    }

    #[tokio::test]
    async fn a_caret_pushed_out_of_sight_by_another_window_stays_visible() {
        let mut window = Watching::new(13).await;
        edit(&window.runtime, window.typing, 12, 0, "a\nb\nc\nd\ne\n");
        assert_eq!(window.draw(), (14, 18));

        // The whole text replaced, by a reload or a format: the carets go to
        // the end with the text that held them, and the window goes along.
        {
            let mut editor = window.runtime.lua().app_data_mut::<Editor>().unwrap();
            let len = editor.buffer(window.buffer).unwrap().len_bytes();
            editor
                .transact_buffer(window.buffer, |buffer| {
                    buffer.apply(&[
                        EditOp::Delete { range: 0..len },
                        EditOp::Insert {
                            at: 0,
                            text: "row\n".repeat(40),
                        },
                    ])?;
                    Ok(())
                })
                .unwrap();
        }
        window.draw();
        assert!(shows_caret(&window.runtime, window.view, &window.state));
    }

    /// `view:viewport()` tells commands about the window of the client that
    /// typed. Its render keeps that up to date, and another window's does not
    /// touch it.
    #[tokio::test]
    async fn a_render_describes_only_the_window_it_was_told_to() {
        let mut window = Watching::new(13).await;
        let visible = |window: &Watching| {
            let editor = window.runtime.lua().app_data_ref::<Editor>().unwrap();
            let view = editor.view(window.view).unwrap();
            let buffer = editor.buffer(window.buffer).unwrap();
            let top = buffer.byte_to_line(view.scroll_top(buffer)).unwrap();
            (top, view.viewport_height())
        };
        let mut other = window_on(window.runtime.lua(), window.view);
        {
            let mut editor = window.runtime.lua().app_data_mut::<Editor>().unwrap();
            let (view, buffer) = editor.view_and_buffer_mut(window.view).unwrap();
            let caret = buffer.line_to_byte(20).unwrap();
            view.primary().move_to(buffer, caret).unwrap();
        }
        let lua = window.runtime.lua();
        render(lua, window.view, WireViewId(1), None, &mut other, 3).unwrap();
        assert_eq!(visible(&window), (10, 5));
        window.draw();
        assert_eq!(visible(&window), (16, 5));
    }
}
