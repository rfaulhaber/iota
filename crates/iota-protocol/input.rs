//! Input events sent client → server (DESIGN §6.2).
//!
//! The client reports *what was pressed*; it assigns no meaning. The server
//! interprets these through the Lua keybinding layer — semantics live on the
//! server (Protocol Discipline). That is why a [`KeyEvent`] is a raw code plus
//! modifiers, not a resolved command.

use serde::{Deserialize, Serialize};

use crate::ids::ViewId;

/// Keyboard modifier state accompanying a key or mouse event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// The platform "super" / "command" / "meta" key.
    pub meta: bool,
}

impl Modifiers {
    /// No modifiers held.
    pub const NONE: Modifiers = Modifiers {
        ctrl: false,
        alt: false,
        shift: false,
        meta: false,
    };

    /// Whether any modifier is held.
    pub const fn any(self) -> bool {
        self.ctrl || self.alt || self.shift || self.meta
    }
}

/// A physical/logical key, independent of any keymap interpretation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KeyCode {
    /// A character key, reported as the produced Unicode scalar.
    Char(char),
    Enter,
    Tab,
    Backspace,
    Delete,
    Insert,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    /// A function key, 1-based (`Function(1)` is F1).
    Function(u8),
}

/// A key press with its modifier state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyEvent {
    pub code: KeyCode,
    pub modifiers: Modifiers,
}

impl KeyEvent {
    pub const fn new(code: KeyCode, modifiers: Modifiers) -> Self {
        Self { code, modifiers }
    }
}

/// A mouse button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

/// What a mouse event represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseKind {
    Press(MouseButton),
    Release(MouseButton),
    Drag(MouseButton),
    ScrollUp,
    ScrollDown,
}

/// A mouse event at a position in a view's text.
///
/// `line` is a 0-based logical line of the buffer, not a row of the window:
/// only the client knows which line it drew on a row. A row past the end of
/// the text names the line it would show, and the server clamps. `col` is a
/// char-scalar column, the same units as render-coordinate
/// [`crate::render::CursorMarker::column`] — not a display cell; wide
/// graphemes are client math (G4-2). `view` names which layout window the
/// event landed in, so the server knows which core view to act on without
/// guessing from focus (G4-4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MouseEvent {
    pub kind: MouseKind,
    pub view: ViewId,
    pub line: u64,
    pub col: u32,
    pub modifiers: Modifiers,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifiers_any() {
        assert!(!Modifiers::NONE.any());
        assert!(
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            }
            .any()
        );
    }
}
