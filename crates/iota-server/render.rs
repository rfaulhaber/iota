//! Building protocol render messages from editor state.
//!
//! Every handled input ends in exactly one render message for the focused
//! view (the client's sync point): a full [`ViewSnapshot`] on first render,
//! resize, or scroll, and a damaged-line [`ViewDelta`] otherwise (DESIGN
//! §6.3). The delta covers the buffer's accumulated damage clamped to
//! the viewport — possibly no lines at all, when only cursors moved — and
//! carries a `truncate` count when a structural edit may have shrunk the
//! buffer. A `scroll`-carrying delta is a later optimization; scrolling
//! re-snapshots.

use iota_core::buffer::Buffer;
use iota_core::editor::Editor;
use iota_core::view::{View, ViewId as CoreViewId};
use iota_protocol::{
    CursorMarker, LineUpdate, Style, StyleId, StyleTableUpdate, StyledSpan, ViewDelta,
    ViewId as WireViewId, ViewSnapshot,
};

/// What the server last rendered for one wire view; the render decision
/// compares against it (snapshot on viewport change, delta otherwise).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RenderState {
    pub(crate) top_line: u64,
    pub(crate) height: u64,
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
    editor: &mut Editor,
    core_view: CoreViewId,
    wire_view: WireViewId,
    height: u64,
    last: Option<RenderState>,
) -> Option<(Render, RenderState)> {
    let view = editor.view(core_view)?;
    let buffer_id = view.buffer_id();
    let buffer = editor.buffer(buffer_id)?;
    let top_line = buffer.byte_to_line(view.scroll_top()).unwrap_or(0) as u64;

    let state = RenderState { top_line, height };
    let damage = editor.buffer_mut(buffer_id)?.take_damage();

    if last != Some(state) {
        return Some((
            Render::Snapshot(snapshot(editor, core_view, wire_view, height)?),
            state,
        ));
    }

    let view = editor.view(core_view)?;
    let buffer = editor.buffer(buffer_id)?;
    let total = buffer.len_lines();
    let end = (top_line as usize + height as usize).min(total);

    let lines = (top_line as usize..end)
        .filter(|&index| damage.contains(index))
        .map(|index| line_update(buffer, index))
        .collect();

    let delta = ViewDelta {
        view: wire_view,
        version: buffer.version(),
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

/// A one-entry default palette, sent once after `Hello` so deltas/snapshots can
/// reference [`StyleId`]`(0)`.
pub(crate) fn default_style_table() -> StyleTableUpdate {
    StyleTableUpdate {
        entries: vec![(StyleId(0), Style::default())],
    }
}

/// Build a full-viewport snapshot of `core_view`, addressed by its wire id.
pub(crate) fn snapshot(
    editor: &Editor,
    core_view: CoreViewId,
    wire_view: WireViewId,
    height: u64,
) -> Option<ViewSnapshot> {
    let view = editor.view(core_view)?;
    let buffer = editor.buffer(view.buffer_id())?;

    let top_line = buffer.byte_to_line(view.scroll_top()).unwrap_or(0);
    let total = buffer.len_lines();
    let end = (top_line + height as usize).min(total);

    let lines = (top_line..end)
        .map(|index| line_update(buffer, index))
        .collect();

    Some(ViewSnapshot {
        view: wire_view,
        version: buffer.version(),
        top_line: top_line as u64,
        lines,
        cursors: cursor_markers(view, buffer),
    })
}

/// The full styled content of one logical line (a single default-styled span
/// until highlighting lands).
fn line_update(buffer: &Buffer, index: usize) -> LineUpdate {
    let text = buffer
        .line(index)
        .map(|line| strip_eol(&line))
        .unwrap_or_default();
    let spans = if text.is_empty() {
        Vec::new()
    } else {
        vec![StyledSpan {
            text,
            style: StyleId(0),
        }]
    };
    LineUpdate {
        line: index as u64,
        spans,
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
