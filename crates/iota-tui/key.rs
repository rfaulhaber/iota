//! Translate crossterm key events into protocol key events. The TUI interprets
//! nothing: it forwards raw input, and the server's keymap layer decides what
//! it means.

use crossterm::event::{KeyCode as CtCode, KeyEvent as CtKey, KeyEventKind, KeyModifiers};
use iota_protocol::{KeyCode, KeyEvent, Modifiers};

/// Asks the terminal to send Alt as an Escape before the key, which is how
/// crossterm reads it. xterm sends the character with its high bit set instead
/// unless its `metaSendsEscape` mode (1036) is on, so Alt with `x` would type
/// `ø`. The mode is saved first for [`RESTORE_ALT`]. Terminals without it ignore
/// both. A Windows console reports keys as events and needs neither.
pub(crate) const ALT_SENDS_ESCAPE: &str = if cfg!(windows) {
    ""
} else {
    "\x1b[?1036s\x1b[?1036h"
};

/// Puts back what [`ALT_SENDS_ESCAPE`] changed.
pub(crate) const RESTORE_ALT: &str = if cfg!(windows) { "" } else { "\x1b[?1036r" };

/// Convert a crossterm key event into a protocol [`KeyEvent`], or `None` for a
/// key with no protocol form or a `Release` event (which some platforms report
/// and which would otherwise double every keystroke).
pub fn to_protocol(event: CtKey) -> Option<KeyEvent> {
    if matches!(event.kind, KeyEventKind::Release) {
        return None;
    }
    let code = match event.code {
        CtCode::Char(c) if cfg!(unix) && event.modifiers.contains(KeyModifiers::CONTROL) => {
            KeyCode::Char(control_byte_key(c))
        }
        CtCode::Char(c) => KeyCode::Char(c),
        CtCode::Enter => KeyCode::Enter,
        // Terminals report shift-tab as its own key.
        CtCode::Tab | CtCode::BackTab => KeyCode::Tab,
        CtCode::Backspace => KeyCode::Backspace,
        CtCode::Delete => KeyCode::Delete,
        CtCode::Insert => KeyCode::Insert,
        CtCode::Esc => KeyCode::Escape,
        CtCode::Up => KeyCode::Up,
        CtCode::Down => KeyCode::Down,
        CtCode::Left => KeyCode::Left,
        CtCode::Right => KeyCode::Right,
        CtCode::Home => KeyCode::Home,
        CtCode::End => KeyCode::End,
        CtCode::PageUp => KeyCode::PageUp,
        CtCode::PageDown => KeyCode::PageDown,
        CtCode::F(n) => KeyCode::Function(n),
        _ => return None,
    };
    // A shifted printable already has its case (`X`), so `shift` is redundant
    // there. This mirrors the server's `key_token`, which never emits `S-` for
    // a `Char`. Named keys keep shift (e.g. shift-tab).
    let m = event.modifiers;
    // `BackTab` implies shift, with or without the modifier.
    let shift = event.code == CtCode::BackTab
        || (!matches!(code, KeyCode::Char(_)) && m.contains(KeyModifiers::SHIFT));
    Some(KeyEvent::new(
        code,
        Modifiers {
            ctrl: m.contains(KeyModifiers::CONTROL),
            alt: m.contains(KeyModifiers::ALT),
            shift,
            meta: m.contains(KeyModifiers::SUPER) || m.contains(KeyModifiers::META),
        },
    ))
}

/// The key to report for a control byte that crossterm names by its digit.
///
/// The bytes 0x1c to 0x1f are Ctrl with `\\`, `]`, `^` and `_`, and most
/// terminals send the last for Ctrl-/ as well. On Unix crossterm calls them
/// Ctrl-4 to Ctrl-7, after the digits that send the same bytes. No keymap
/// expects a chord under that name, and emacs reads it as a numeric argument.
fn control_byte_key(c: char) -> char {
    match c {
        '4' => '\\',
        '5' => ']',
        '6' => '^',
        '7' => '_',
        other => other,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn ct(code: CtCode, mods: KeyModifiers) -> CtKey {
        CtKey::new(code, mods)
    }

    #[test]
    fn plain_char_has_no_modifiers() {
        let k = to_protocol(ct(CtCode::Char('a'), KeyModifiers::NONE)).unwrap();
        assert_eq!(k.code, KeyCode::Char('a'));
        assert!(!k.modifiers.any());
    }

    #[test]
    fn ctrl_char_carries_ctrl() {
        let k = to_protocol(ct(CtCode::Char('s'), KeyModifiers::CONTROL)).unwrap();
        assert_eq!(k.code, KeyCode::Char('s'));
        assert!(k.modifiers.ctrl);
    }

    #[test]
    fn shifted_char_keeps_the_case_and_drops_shift() {
        let k = to_protocol(ct(CtCode::Char('X'), KeyModifiers::SHIFT)).unwrap();
        assert_eq!(k.code, KeyCode::Char('X'));
        assert!(!k.modifiers.shift);
    }

    #[test]
    fn named_keys_map_across() {
        let code = |c, m| to_protocol(ct(c, m)).unwrap().code;
        assert_eq!(code(CtCode::Esc, KeyModifiers::NONE), KeyCode::Escape);
        assert_eq!(code(CtCode::Enter, KeyModifiers::NONE), KeyCode::Enter);
        assert_eq!(code(CtCode::Left, KeyModifiers::NONE), KeyCode::Left);
        assert_eq!(code(CtCode::F(5), KeyModifiers::NONE), KeyCode::Function(5));
    }

    #[test]
    fn shift_tab_keeps_shift_on_a_named_key() {
        let k = to_protocol(ct(CtCode::Tab, KeyModifiers::SHIFT)).unwrap();
        assert!(k.modifiers.shift);
    }

    #[test]
    fn back_tab_is_shift_tab() {
        for modifiers in [KeyModifiers::SHIFT, KeyModifiers::NONE] {
            let k = to_protocol(ct(CtCode::BackTab, modifiers)).unwrap();
            assert_eq!(k.code, KeyCode::Tab);
            assert!(k.modifiers.shift);
        }
    }

    #[test]
    fn insert_maps_across() {
        let k = to_protocol(ct(CtCode::Insert, KeyModifiers::NONE)).unwrap();
        assert_eq!(k.code, KeyCode::Insert);
    }

    #[test]
    fn release_events_are_ignored() {
        let mut ev = ct(CtCode::Char('a'), KeyModifiers::NONE);
        ev.kind = KeyEventKind::Release;
        assert!(to_protocol(ev).is_none());
    }

    /// The digits are crossterm's names for the bytes 0x1c to 0x1f.
    #[cfg(unix)]
    #[test]
    fn a_control_byte_is_the_punctuation_chord_and_not_a_digit() {
        for (reported, key) in [('4', '\\'), ('5', ']'), ('6', '^'), ('7', '_')] {
            for alt in [KeyModifiers::NONE, KeyModifiers::ALT] {
                let k =
                    to_protocol(ct(CtCode::Char(reported), KeyModifiers::CONTROL | alt)).unwrap();
                assert_eq!(k.code, KeyCode::Char(key));
                assert!(k.modifiers.ctrl);
                assert_eq!(k.modifiers.alt, alt == KeyModifiers::ALT);
            }
        }
        for modifiers in [KeyModifiers::NONE, KeyModifiers::ALT] {
            let k = to_protocol(ct(CtCode::Char('7'), modifiers)).unwrap();
            assert_eq!(k.code, KeyCode::Char('7'));
        }
    }

    #[test]
    fn an_unmapped_key_is_none() {
        assert!(to_protocol(ct(CtCode::CapsLock, KeyModifiers::NONE)).is_none());
    }
}
