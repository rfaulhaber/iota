//! Mouse → server translation: wheel scroll (G1-4, hover-routed per G4-6) and
//! click-to-caret (G4-4). Release/drag/middle/right stay client-dropped in
//! v1.

use crossterm::event::MouseEventKind;
use iota_client::ViewState;
use iota_protocol::{Layout, Window};
use ratatui::layout::{Position, Rect};

use crate::render;
use crate::width;

/// Lines moved per wheel notch: enough to read as scrolling, small enough
/// that the snap-back clamp (G1-1) the next caret motion triggers doesn't
/// visibly jump.
const WHEEL_LINES: u64 = 3;

/// Which way the wheel turned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelDirection {
    Up,
    Down,
}

/// Classify a crossterm mouse event as a wheel scroll, or `None` for every
/// other kind — press/release/drag/move and horizontal scroll are all
/// deferred (click-to-caret is G-4; there is no horizontal viewport yet).
pub fn wheel_direction(kind: MouseEventKind) -> Option<WheelDirection> {
    match kind {
        MouseEventKind::ScrollUp => Some(WheelDirection::Up),
        MouseEventKind::ScrollDown => Some(WheelDirection::Down),
        _ => None,
    }
}

/// The `top_line` a wheel notch scrolls to from `current_top` (G1-4): the
/// caret does not move, so there is no buffer-end bound to respect here — the
/// server owns that; this only has to keep the line above 0.
pub fn wheel_target(current_top: u64, direction: WheelDirection) -> u64 {
    match direction {
        WheelDirection::Up => current_top.saturating_sub(WHEEL_LINES),
        WheelDirection::Down => current_top.saturating_add(WHEEL_LINES),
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
/// the (text-row, char-col) pair the server's `mouse-click` command expects
/// (G4-4): row relative to the window's text-area top, col a char-scalar
/// column resolved over the clicked line's cached text. `split` mirrors
/// `render.rs`'s own rule (`layout.windows.len() >= 2`) for whether this
/// window carries a per-window status row (G3-6) — the caller must pass the
/// same value render used, or clicks and paint would disagree about where
/// the text area ends.
///
/// Returns `None` when the click lands on the window's status row, or
/// otherwise outside its text area. A column under the line-number gutter
/// (`render::gutter_width`, contract 5) targets column 0 — a gutter click
/// selects line start, vim's own convention.
pub(crate) fn click_position(
    window: &Window,
    split: bool,
    view: &ViewState,
    column: u16,
    row: u16,
) -> Option<(u32, u32)> {
    let win_x = u16::try_from(window.x).unwrap_or(u16::MAX);
    let win_y = u16::try_from(window.y).unwrap_or(u16::MAX);
    let win_width = u16::try_from(window.width).unwrap_or(u16::MAX);
    let win_height = u16::try_from(window.height).unwrap_or(u16::MAX);
    let text_height = if split {
        win_height.saturating_sub(1)
    } else {
        win_height
    };

    let rel_row = row.checked_sub(win_y)?;
    let rel_col = column.checked_sub(win_x)?;
    if rel_row >= text_height || rel_col >= win_width {
        return None;
    }

    let gutter = render::gutter_width(view, text_height);
    let line_text = view.line_text(view.top_line + u64::from(rel_row));
    let char_col = if rel_col < gutter {
        0
    } else {
        width::char_column_at(&line_text, rel_col - gutter)
    };

    Some((
        u32::from(rel_row),
        u32::try_from(char_col).unwrap_or(u32::MAX),
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use crossterm::event::MouseButton;

    use super::*;

    #[test]
    fn scroll_up_at_top_clamps_to_zero() {
        assert_eq!(wheel_target(0, WheelDirection::Up), 0);
        assert_eq!(wheel_target(2, WheelDirection::Up), 0);
    }

    #[test]
    fn scroll_up_subtracts_three_lines() {
        assert_eq!(wheel_target(10, WheelDirection::Up), 7);
    }

    #[test]
    fn scroll_down_adds_three_lines() {
        assert_eq!(wheel_target(0, WheelDirection::Down), 3);
        assert_eq!(wheel_target(10, WheelDirection::Down), 13);
    }

    #[test]
    fn wheel_kinds_translate_to_a_direction() {
        assert_eq!(
            wheel_direction(MouseEventKind::ScrollUp),
            Some(WheelDirection::Up)
        );
        assert_eq!(
            wheel_direction(MouseEventKind::ScrollDown),
            Some(WheelDirection::Down)
        );
    }

    #[test]
    fn non_wheel_kinds_are_none() {
        assert!(wheel_direction(MouseEventKind::Moved).is_none());
        assert!(wheel_direction(MouseEventKind::Down(MouseButton::Left)).is_none());
        assert!(wheel_direction(MouseEventKind::ScrollLeft).is_none());
        assert!(wheel_direction(MouseEventKind::ScrollRight).is_none());
    }

    // ── window_at / click_position (G4-4, G4-6) ─────────────────────────

    use std::collections::BTreeMap;

    use iota_protocol::{CursorMarker, StyleId, StyledSpan, ViewId, WindowId};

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
            top_line,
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
        assert_eq!(click_position(&win, false, &view, 10, 0), Some((0, 6)));
    }

    #[test]
    fn click_position_gutter_cell_targets_column_zero() {
        let win = window(1, ViewId(1), 0, 0, 80, 12);
        let view = view_with("hello", 0);
        assert_eq!(click_position(&win, false, &view, 1, 0), Some((0, 0)));
    }

    #[test]
    fn click_position_status_row_in_a_split_is_none() {
        let win = window(1, ViewId(1), 0, 0, 80, 12);
        let view = view_with("hello", 0);
        // Split: text_height = 11, so row 11 (0-indexed) is the status row.
        assert!(click_position(&win, true, &view, 5, 11).is_none());
    }

    #[test]
    fn click_position_wide_char_line_targets_the_right_char() {
        let win = window(1, ViewId(1), 0, 0, 80, 12);
        let view = view_with("日本語", 0);
        // Gutter width 4; column 4 + 2 = 6 falls inside "本"'s 2-cell span.
        assert_eq!(click_position(&win, false, &view, 6, 0), Some((0, 1)));
    }

    #[test]
    fn click_position_solo_window_last_row_is_text() {
        let win = window(1, ViewId(1), 0, 0, 80, 12);
        let view = view_with("hello", 0);
        // Unsplit (G3-6): text_height stays the full window height, so the
        // last row (11) is still text, not a status row.
        assert!(click_position(&win, false, &view, 5, 11).is_some());
    }
}
