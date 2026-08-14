//! Translate winit key events into protocol key events — the `key.rs` twin of
//! the TUI's crossterm translation. The GUI interprets nothing: it forwards raw
//! input and the server's keymap layer gives it meaning (clients send input;
//! semantics live on the server).

use iota_protocol::{KeyCode, KeyEvent, Modifiers};
use winit::keyboard::{Key, NamedKey};

/// Convert a winit logical key into a protocol [`KeyEvent`] under the tracked
/// modifier state, or `None` for a key with no protocol form (bare modifier
/// presses, media keys, dead keys).
///
/// Works over the *logical* key: winit reports the produced character
/// (`shift-1` arrives as `"!"`), matching the protocol's "reported as the
/// produced Unicode scalar" contract, and — unlike a terminal — leaves the
/// character intact under `ctrl` (no control-code folding), with the modifier
/// carried separately.
pub(crate) fn to_protocol(key: &Key, modifiers: Modifiers) -> Option<KeyEvent> {
    let code = match key {
        Key::Named(named) => match named {
            NamedKey::Enter => KeyCode::Enter,
            NamedKey::Tab => KeyCode::Tab,
            NamedKey::Backspace => KeyCode::Backspace,
            NamedKey::Delete => KeyCode::Delete,
            NamedKey::Insert => KeyCode::Insert,
            NamedKey::Escape => KeyCode::Escape,
            NamedKey::ArrowUp => KeyCode::Up,
            NamedKey::ArrowDown => KeyCode::Down,
            NamedKey::ArrowLeft => KeyCode::Left,
            NamedKey::ArrowRight => KeyCode::Right,
            NamedKey::Home => KeyCode::Home,
            NamedKey::End => KeyCode::End,
            NamedKey::PageUp => KeyCode::PageUp,
            NamedKey::PageDown => KeyCode::PageDown,
            NamedKey::Space => KeyCode::Char(' '),
            NamedKey::F1 => KeyCode::Function(1),
            NamedKey::F2 => KeyCode::Function(2),
            NamedKey::F3 => KeyCode::Function(3),
            NamedKey::F4 => KeyCode::Function(4),
            NamedKey::F5 => KeyCode::Function(5),
            NamedKey::F6 => KeyCode::Function(6),
            NamedKey::F7 => KeyCode::Function(7),
            NamedKey::F8 => KeyCode::Function(8),
            NamedKey::F9 => KeyCode::Function(9),
            NamedKey::F10 => KeyCode::Function(10),
            NamedKey::F11 => KeyCode::Function(11),
            NamedKey::F12 => KeyCode::Function(12),
            _ => return None,
        },
        Key::Character(s) => {
            let mut chars = s.chars();
            let c = chars.next()?;
            // A multi-char logical key (some IME/compose products) has no
            // single-scalar protocol form; composed text arrives via the IME
            // commit path (`TextInput`) instead.
            if chars.next().is_some() {
                return None;
            }
            KeyCode::Char(c)
        }
        _ => return None,
    };
    // A shifted printable already carries its case (`X`) or symbol (`!`), so
    // `shift` is redundant there — mirroring the server's `key_token`, which
    // never emits `S-` for a `Char`. Named keys keep shift (e.g. shift-tab).
    let shift = !matches!(code, KeyCode::Char(_)) && modifiers.shift;
    Some(KeyEvent::new(code, Modifiers { shift, ..modifiers }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use winit::keyboard::SmolStr;

    fn ch(s: &str) -> Key {
        Key::Character(SmolStr::new(s))
    }

    #[test]
    fn plain_char_has_no_modifiers() {
        let k = to_protocol(&ch("a"), Modifiers::NONE).unwrap();
        assert_eq!(k.code, KeyCode::Char('a'));
        assert!(!k.modifiers.any());
    }

    #[test]
    fn ctrl_char_carries_ctrl() {
        let mods = Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        };
        let k = to_protocol(&ch("s"), mods).unwrap();
        assert_eq!(k.code, KeyCode::Char('s'));
        assert!(k.modifiers.ctrl);
    }

    #[test]
    fn shifted_char_keeps_the_case_and_drops_shift() {
        let mods = Modifiers {
            shift: true,
            ..Modifiers::NONE
        };
        let k = to_protocol(&ch("X"), mods).unwrap();
        assert_eq!(k.code, KeyCode::Char('X'));
        assert!(!k.modifiers.shift);
    }

    #[test]
    fn shifted_symbol_drops_shift_too() {
        let mods = Modifiers {
            shift: true,
            ..Modifiers::NONE
        };
        let k = to_protocol(&ch("!"), mods).unwrap();
        assert_eq!(k.code, KeyCode::Char('!'));
        assert!(!k.modifiers.shift);
    }

    #[test]
    fn named_keys_map_across() {
        let code = |n| to_protocol(&Key::Named(n), Modifiers::NONE).unwrap().code;
        assert_eq!(code(NamedKey::Escape), KeyCode::Escape);
        assert_eq!(code(NamedKey::Enter), KeyCode::Enter);
        assert_eq!(code(NamedKey::ArrowLeft), KeyCode::Left);
        assert_eq!(code(NamedKey::F5), KeyCode::Function(5));
        assert_eq!(code(NamedKey::Insert), KeyCode::Insert);
        assert_eq!(code(NamedKey::Space), KeyCode::Char(' '));
    }

    #[test]
    fn shift_tab_keeps_shift_on_a_named_key() {
        let mods = Modifiers {
            shift: true,
            ..Modifiers::NONE
        };
        let k = to_protocol(&Key::Named(NamedKey::Tab), mods).unwrap();
        assert!(k.modifiers.shift);
    }

    #[test]
    fn bare_modifier_and_multi_char_keys_are_none() {
        assert!(to_protocol(&Key::Named(NamedKey::Shift), Modifiers::NONE).is_none());
        assert!(to_protocol(&ch("ab"), Modifiers::NONE).is_none());
    }
}
