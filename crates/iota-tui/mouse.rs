//! Mouse → server translation: wheel scroll (G1-4, hover-routed per G4-6),
//! click-to-caret (G4-4) and clicks on panel rows (docs/display.org DV-12).
//! Release/drag/middle/right stay client-dropped in v1.

use crossterm::event::MouseEventKind;
use iota_client::ViewState;
use iota_protocol::{Layout, PanelRow, ViewId, Window};
use ratatui::layout::{Position, Rect};

use crate::render;
use crate::width;

/// Rows moved per wheel notch: enough to read as scrolling, small enough
/// that the snap back to the caret its next motion triggers doesn't
/// visibly jump.
const WHEEL_ROWS: i64 = 3;

/// The rows a crossterm mouse event scrolls by as a turn of the wheel, down
/// when positive, or `None` for every other kind — release/drag/move and
/// horizontal wheel are all deferred (the horizontal scroll follows the caret,
/// DP-16; a wheel for it is not bound).
pub fn wheel_rows(kind: MouseEventKind) -> Option<i64> {
    match kind {
        MouseEventKind::ScrollUp => Some(-WHEEL_ROWS),
        MouseEventKind::ScrollDown => Some(WHEEL_ROWS),
        _ => None,
    }
}

/// The layout window whose rect contains cell `(column, row)`, or `None`
/// outside every window (e.g. the global message/status row below the
/// layout area, G3-6). Shared by hover-wheel routing (G4-6) and click
/// translation (G4-4) so both resolve "which window is this cell in"
/// identically.
pub(crate) fn window_at(layout: &Layout, column: u16, row: u16) -> Option<&Window> {
    let point = Position::new(column, row);
    layout
        .windows
        .iter()
        .find(|window| window_rect(window).contains(point))
}

/// The text rows of the window showing `view`, or 0 when the layout has none:
/// what its position is laid out for. Two windows of one view have one position,
/// and like the server this goes by the smaller.
pub(crate) fn text_rows(layout: &Layout, view: ViewId) -> u32 {
    let split = layout.windows.len() >= 2;
    let windows = layout.windows.iter().filter(|window| window.view == view);
    windows
        .map(|window| u32::from(text_height(window, split)))
        .min()
        .unwrap_or(0)
}

/// The rows of `window` that show text: all of them, less its status row in a
/// split (G3-6).
fn text_height(window: &Window, split: bool) -> u16 {
    let height = u16::try_from(window.height).unwrap_or(u16::MAX);
    if split {
        height.saturating_sub(1)
    } else {
        height
    }
}

/// `window`'s cell rect, saturating a server-reported size past `u16`
/// instead of panicking — mirrors `render::clamp_to_frame`'s cell
/// conversion.
fn window_rect(window: &Window) -> Rect {
    let cell = |v: u32| u16::try_from(v).unwrap_or(u16::MAX);
    Rect::new(
        cell(window.x),
        cell(window.y),
        cell(window.width),
        cell(window.height),
    )
}

/// Translate a click at absolute cell `(column, row)` inside `window` into
/// the (line, char-col) pair the server's `mouse-click` command expects
/// (G4-4): line the logical line drawn on the clicked row, counted from
/// `top_line`, col a char-scalar column resolved over that line's cached text.
/// `split` mirrors
/// `render.rs`'s own rule (`layout.windows.len() >= 2`) for whether this
/// window carries a per-window status row (G3-6) — the caller must pass the
/// same value render used, or clicks and paint would disagree about where
/// the text area ends.
///
/// Returns `None` when the click lands on the window's status row, or
/// otherwise outside its text area. A column under the line-number gutter
/// (`render::gutter_in`, contract 5) targets column 0 — a gutter click
/// selects line start, vim's own convention. The cell past the gutter is a
/// display column of the window's scrolled text: `left_col` is added back
/// and tabs count at `tab_width`, the values `render` painted this frame
/// with (`render::Display`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn click_position(
    window: &Window,
    split: bool,
    view: &ViewState,
    top_line: u64,
    column: u16,
    row: u16,
    tab_width: u16,
    left_col: u16,
) -> Option<(u64, u32)> {
    let win_x = u16::try_from(window.x).unwrap_or(u16::MAX);
    let win_y = u16::try_from(window.y).unwrap_or(u16::MAX);
    let win_width = u16::try_from(window.width).unwrap_or(u16::MAX);
    let text_height = text_height(window, split);

    let rel_row = row.checked_sub(win_y)?;
    let rel_col = column.checked_sub(win_x)?;
    if rel_row >= text_height || rel_col >= win_width {
        return None;
    }

    let text_area = Rect::new(win_x, win_y, win_width, text_height);
    let gutter = render::gutter_in(view, top_line, text_area);
    let line = top_line + u64::from(rel_row);
    let line_text = view.line_text(line);
    let char_col = if rel_col < gutter {
        0
    } else {
        let cell = (rel_col - gutter).saturating_add(left_col);
        width::char_column_at(&line_text, cell, tab_width)
    };

    Some((line, u32::try_from(char_col).unwrap_or(u32::MAX)))
}

/// The column a click `cell` cells into the panel row `row` reports: a
/// char-scalar column in the row's text, its length past the end. Rows paint
/// from their own start, so there is no scroll to add back and tab stops count
/// from there.
pub(crate) fn panel_column(row: &PanelRow, cell: u16, tab_width: u16) -> u32 {
    let text: String = row.spans.iter().map(|span| span.text.as_str()).collect();
    u32::try_from(width::char_column_at(&text, cell, tab_width)).unwrap_or(u32::MAX)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use crossterm::event::MouseButton;

    use super::*;

    #[test]
    fn a_wheel_turn_is_three_rows_either_way() {
        assert_eq!(wheel_rows(MouseEventKind::ScrollUp), Some(-3));
        assert_eq!(wheel_rows(MouseEventKind::ScrollDown), Some(3));
    }

    #[test]
    fn non_wheel_kinds_are_none() {
        assert!(wheel_rows(MouseEventKind::Moved).is_none());
        assert!(wheel_rows(MouseEventKind::Down(MouseButton::Left)).is_none());
        assert!(wheel_rows(MouseEventKind::ScrollLeft).is_none());
        assert!(wheel_rows(MouseEventKind::ScrollRight).is_none());
    }

    // ── window_at / click_position (G4-4, G4-6) ─────────────────────────

    use std::collections::BTreeMap;

    use iota_protocol::{CursorMarker, Place, StyleId, StyledSpan, WindowId};

    fn window(id: u64, view: ViewId, x: u32, y: u32, width: u32, height: u32) -> Window {
        Window {
            id: WindowId(id),
            view,
            x,
            y,
            width,
            height,
        }
    }

    /// A view whose only cached line is `text` at `top_line` — enough to
    /// exercise the gutter (floors at 4, G4-3) and click math without a real
    /// connection.
    fn view_with(text: &str, top_line: u64) -> ViewState {
        let mut lines = BTreeMap::new();
        lines.insert(
            top_line,
            vec![StyledSpan {
                text: text.to_owned(),
                style: StyleId(0),
            }],
        );
        ViewState {
            place: Place {
                top_line,
                ..Default::default()
            },
            lines,
            cursors: vec![CursorMarker {
                line: top_line,
                column: 0,
                primary: true,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn window_at_picks_the_right_window_in_a_split() {
        let layout = Layout {
            windows: vec![
                window(1, ViewId(1), 0, 0, 80, 12),
                window(2, ViewId(2), 0, 12, 80, 12),
            ],
            focused: ViewId(1),
        };
        assert_eq!(window_at(&layout, 5, 5).map(|w| w.view), Some(ViewId(1)));
        assert_eq!(window_at(&layout, 5, 15).map(|w| w.view), Some(ViewId(2)));
    }

    #[test]
    fn window_at_outside_every_window_is_none() {
        let layout = Layout {
            windows: vec![window(1, ViewId(1), 0, 0, 80, 24)],
            focused: ViewId(1),
        };
        // The global message/status row sits below the layout area entirely
        // (G3-6) — never part of any window's rect.
        assert!(window_at(&layout, 5, 24).is_none());
    }

    #[test]
    fn click_position_middle_of_text() {
        let win = window(1, ViewId(1), 0, 0, 80, 12);
        let view = view_with("hello world", 0);
        // Gutter floors at 4 (only one line cached); column 10 - 4 = 6.
        assert_eq!(
            click_position(&win, false, &view, view.place.top_line, 10, 0, 8, 0),
            Some((0, 6))
        );
    }

    #[test]
    fn click_position_names_the_line_the_row_shows() {
        let win = window(1, ViewId(1), 0, 0, 80, 12);
        let view = view_with("hello world", 99_998);
        // Six digits and a space of gutter.
        assert_eq!(
            click_position(&win, false, &view, view.place.top_line, 10, 0, 8, 0),
            Some((99_998, 4))
        );
        // A row past the end names the line that would be there.
        assert_eq!(
            click_position(&win, false, &view, view.place.top_line, 10, 3, 8, 0),
            Some((100_001, 0))
        );
    }

    #[test]
    fn text_rows_leaves_out_a_splits_status_row() {
        let solo = Layout {
            windows: vec![window(1, ViewId(1), 0, 0, 80, 24)],
            focused: ViewId(1),
        };
        assert_eq!(text_rows(&solo, ViewId(1)), 24);
        let split = Layout {
            windows: vec![
                window(1, ViewId(1), 0, 0, 80, 12),
                window(2, ViewId(2), 0, 12, 80, 8),
            ],
            focused: ViewId(1),
        };
        assert_eq!(text_rows(&split, ViewId(2)), 7);
        assert_eq!(text_rows(&split, ViewId(9)), 0);

        let twice = Layout {
            windows: vec![
                window(1, ViewId(1), 0, 0, 80, 12),
                window(2, ViewId(1), 0, 12, 80, 8),
            ],
            focused: ViewId(1),
        };
        assert_eq!(text_rows(&twice, ViewId(1)), 7);
    }

    #[test]
    fn click_position_gutter_cell_targets_column_zero() {
        let win = window(1, ViewId(1), 0, 0, 80, 12);
        let view = view_with("hello", 0);
        assert_eq!(
            click_position(&win, false, &view, view.place.top_line, 1, 0, 8, 0),
            Some((0, 0))
        );
    }

    #[test]
    fn click_position_status_row_in_a_split_is_none() {
        let win = window(1, ViewId(1), 0, 0, 80, 12);
        let view = view_with("hello", 0);
        // Split: text_height = 11, so row 11 (0-indexed) is the status row.
        assert!(click_position(&win, true, &view, view.place.top_line, 5, 11, 8, 0).is_none());
    }

    #[test]
    fn click_position_wide_char_line_targets_the_right_char() {
        let win = window(1, ViewId(1), 0, 0, 80, 12);
        let view = view_with("日本語", 0);
        // Gutter width 4; column 4 + 2 = 6 falls inside "本"'s 2-cell span.
        assert_eq!(
            click_position(&win, false, &view, view.place.top_line, 6, 0, 8, 0),
            Some((0, 1))
        );
    }

    #[test]
    fn click_position_inside_an_expanded_tab_targets_the_tab() {
        let win = window(1, ViewId(1), 0, 0, 80, 12);
        let view = view_with("\tab", 0);
        // Gutter 4; cells 4..12 are the tab, "a" is cell 12.
        assert_eq!(
            click_position(&win, false, &view, view.place.top_line, 4, 0, 8, 0),
            Some((0, 0))
        );
        assert_eq!(
            click_position(&win, false, &view, view.place.top_line, 11, 0, 8, 0),
            Some((0, 0))
        );
        assert_eq!(
            click_position(&win, false, &view, view.place.top_line, 12, 0, 8, 0),
            Some((0, 1))
        );
        // At tab width 4 the stop is closer.
        assert_eq!(
            click_position(&win, false, &view, view.place.top_line, 8, 0, 4, 0),
            Some((0, 1))
        );
    }

    #[test]
    fn click_position_on_any_cell_of_a_spelled_control_targets_it() {
        let win = window(1, ViewId(1), 0, 0, 80, 12);
        let view = view_with("\x1ba\u{9b}b", 0);
        // Gutter 4; `^[` is cells 4..6, "a" 6, `<9b>` 7..11, "b" 11.
        for (cell, column) in [(4, 0), (5, 0), (6, 1), (7, 2), (10, 2), (11, 3)] {
            assert_eq!(
                click_position(&win, false, &view, view.place.top_line, cell, 0, 8, 0),
                Some((0, column)),
                "cell {cell}"
            );
        }
    }

    #[test]
    fn click_position_on_a_scrolled_line_adds_the_scroll_back() {
        let win = window(1, ViewId(1), 0, 0, 12, 12);
        let view = view_with("abcdefghijklmnop", 0);
        // Scrolled to column 6, the text area shows "ghijklmn": cell 4 is
        // "g" (column 6), cell 6 is "i" (column 8).
        assert_eq!(
            click_position(&win, false, &view, view.place.top_line, 4, 0, 8, 6),
            Some((0, 6))
        );
        assert_eq!(
            click_position(&win, false, &view, view.place.top_line, 6, 0, 8, 6),
            Some((0, 8))
        );
        // The gutter still targets column 0, not the scrolled column.
        assert_eq!(
            click_position(&win, false, &view, view.place.top_line, 1, 0, 8, 6),
            Some((0, 0))
        );
    }

    #[test]
    fn click_position_solo_window_last_row_is_text() {
        let win = window(1, ViewId(1), 0, 0, 80, 12);
        let view = view_with("hello", 0);
        // Unsplit (G3-6): text_height stays the full window height, so the
        // last row (11) is still text, not a status row.
        assert!(click_position(&win, false, &view, view.place.top_line, 5, 11, 8, 0).is_some());
    }
}
