//! Building protocol render messages from editor state.
//!
//! The skeleton emits a full [`ViewSnapshot`] of the focused view's viewport
//! after every change. Minimal damaged-line [`ViewDelta`](iota_protocol::ViewDelta)s
//! are a Phase 5 optimization (DESIGN §6.3); a snapshot is correct and lets the
//! crude client simply reprint.

use iota_core::buffer::Buffer;
use iota_core::editor::Editor;
use iota_core::view::{View, ViewId as CoreViewId};
use iota_protocol::{
    CursorMarker, LineUpdate, Style, StyleId, StyleTableUpdate, StyledSpan,
    ViewId as WireViewId, ViewSnapshot,
};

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

    let mut lines = Vec::with_capacity(end.saturating_sub(top_line));
    for index in top_line..end {
        let text = buffer.line(index).map(|line| strip_eol(&line)).unwrap_or_default();
        let spans = if text.is_empty() {
            Vec::new()
        } else {
            vec![StyledSpan {
                text,
                style: StyleId(0),
            }]
        };
        lines.push(LineUpdate {
            line: index as u64,
            spans,
        });
    }

    Some(ViewSnapshot {
        view: wire_view,
        version: buffer.version(),
        top_line: top_line as u64,
        lines,
        cursors: cursor_markers(view, buffer),
    })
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
