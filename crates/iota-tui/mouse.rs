//! Mouse wheel → viewport scroll translation (G1-4). Click-to-caret and every
//! other mouse gesture stay server-ignored until G-4; only the wheel is wired
//! up here.

use crossterm::event::MouseEventKind;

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
}
