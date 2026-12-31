//! The modal prompt overlay (GC-3, GU-12): deferred answers to
//! `ServerRequest::Prompt`. The GUI cannot block inside the `on_prompt`
//! callback the way the TUI does, because the keys that would answer arrive as
//! winit events on the loop the callback would block. Intercepted requests are
//! therefore kept here as overlay state and are answered via `Client::respond`
//! when the user accepts or cancels.
//!
//! [`PromptInput`] is the pure line-editing state machine, fed protocol
//! [`KeyEvent`]s (the output of `key::to_protocol`) so it is unit-testable
//! without winit. It is the TUI's `PromptLine` (G4-7) plus a real caret,
//! since the GUI draws one.

use iota_protocol::{KeyCode, KeyEvent, RequestId};

/// An intercepted `ServerRequest::Prompt` awaiting the user's answer. The
/// shaped buffers are paint-local: the overlay reshapes per frame (a prompt
/// is two short lines; frames are event-driven while it is up).
pub(crate) struct PromptOverlay {
    pub id: RequestId,
    pub message: String,
    pub input: PromptInput,
}

impl PromptOverlay {
    pub fn new(id: RequestId, message: String, default: Option<&str>) -> Self {
        PromptOverlay {
            id,
            message,
            input: PromptInput::new(default),
        }
    }
}

/// The result of feeding one key to a [`PromptInput`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PromptOutcome {
    Pending,
    /// `Enter`: the answer as typed. An empty line is a valid `Some("")`,
    /// distinct from cancel (TUI parity).
    Accept(String),
    /// `Esc` / `C-g`.
    Cancel,
}

/// Line editing for the prompt: a byte-offset caret always on a char
/// boundary. Editing set: chars insert at the caret, `Left`/`Right`/`Home`/
/// `End` move it, `Backspace`/`Delete` edit around it, `C-u` clears, `Enter`
/// accepts, `Esc`/`C-g` cancels.
#[derive(Debug, Clone, Default)]
pub(crate) struct PromptInput {
    text: String,
    cursor: usize,
}

impl PromptInput {
    /// The request's `default` prefills, caret at the end.
    pub fn new(default: Option<&str>) -> Self {
        let text = default.unwrap_or_default().to_owned();
        let cursor = text.len();
        PromptInput { text, cursor }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Caret byte offset into [`text`](Self::text).
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Insert at the caret with newlines stripped, since a prompt line is one
    /// line however many an IME commit or paste delivered (TUI paste parity).
    pub fn insert(&mut self, s: &str) {
        for c in s.chars().filter(|&c| c != '\n' && c != '\r') {
            self.text.insert(self.cursor, c);
            self.cursor += c.len_utf8();
        }
    }

    /// The byte offset of the char before the caret, if any.
    fn prev_boundary(&self) -> Option<usize> {
        self.text[..self.cursor]
            .chars()
            .next_back()
            .map(|c| self.cursor - c.len_utf8())
    }

    pub fn apply(&mut self, key: &KeyEvent) -> PromptOutcome {
        let m = key.modifiers;
        match key.code {
            KeyCode::Char('u') if m.ctrl && !m.alt && !m.meta => {
                self.text.clear();
                self.cursor = 0;
            }
            KeyCode::Char('g') if m.ctrl && !m.alt && !m.meta => return PromptOutcome::Cancel,
            // Only plain/shifted chars self-insert; any other chorded char is
            // an unbound prompt command, not text (the TUI's guard).
            KeyCode::Char(c) if !m.ctrl && !m.alt && !m.meta => {
                self.text.insert(self.cursor, c);
                self.cursor += c.len_utf8();
            }
            KeyCode::Backspace => {
                if let Some(prev) = self.prev_boundary() {
                    self.text.remove(prev);
                    self.cursor = prev;
                }
            }
            KeyCode::Delete => {
                if self.cursor < self.text.len() {
                    self.text.remove(self.cursor);
                }
            }
            KeyCode::Left => {
                if let Some(prev) = self.prev_boundary() {
                    self.cursor = prev;
                }
            }
            KeyCode::Right => {
                if let Some(c) = self.text[self.cursor..].chars().next() {
                    self.cursor += c.len_utf8();
                }
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Enter => return PromptOutcome::Accept(self.text.clone()),
            KeyCode::Escape => return PromptOutcome::Cancel,
            _ => {}
        }
        PromptOutcome::Pending
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use iota_protocol::Modifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, Modifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(
            KeyCode::Char(c),
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        )
    }

    fn type_str(input: &mut PromptInput, s: &str) {
        for c in s.chars() {
            assert_eq!(input.apply(&key(KeyCode::Char(c))), PromptOutcome::Pending);
        }
    }

    #[test]
    fn typing_then_enter_accepts() {
        let mut input = PromptInput::new(None);
        type_str(&mut input, "ab");
        assert_eq!(
            input.apply(&key(KeyCode::Enter)),
            PromptOutcome::Accept("ab".to_owned())
        );
    }

    #[test]
    fn empty_accept_is_distinct_from_cancel() {
        let mut input = PromptInput::new(None);
        assert_eq!(
            input.apply(&key(KeyCode::Enter)),
            PromptOutcome::Accept(String::new())
        );
        assert_eq!(input.apply(&key(KeyCode::Escape)), PromptOutcome::Cancel);
        assert_eq!(input.apply(&ctrl('g')), PromptOutcome::Cancel);
    }

    #[test]
    fn default_prefills_with_the_caret_at_the_end() {
        let mut input = PromptInput::new(Some("dir/"));
        assert_eq!(input.cursor(), 4);
        type_str(&mut input, "f");
        assert_eq!(input.text(), "dir/f");
    }

    #[test]
    fn caret_motion_and_mid_line_editing() {
        let mut input = PromptInput::new(Some("ac"));
        input.apply(&key(KeyCode::Left));
        type_str(&mut input, "b");
        assert_eq!(input.text(), "abc");
        input.apply(&key(KeyCode::Home));
        input.apply(&key(KeyCode::Delete));
        assert_eq!(input.text(), "bc");
        input.apply(&key(KeyCode::End));
        input.apply(&key(KeyCode::Backspace));
        assert_eq!(input.text(), "b");
        // Motion past either end holds.
        input.apply(&key(KeyCode::Right));
        input.apply(&key(KeyCode::Right));
        assert_eq!(input.cursor(), 1);
        input.apply(&key(KeyCode::Left));
        input.apply(&key(KeyCode::Left));
        assert_eq!(input.cursor(), 0);
    }

    #[test]
    fn multibyte_chars_move_and_delete_whole() {
        let mut input = PromptInput::new(None);
        type_str(&mut input, "日本");
        assert_eq!(input.cursor(), 6);
        input.apply(&key(KeyCode::Left));
        assert_eq!(input.cursor(), 3);
        input.apply(&key(KeyCode::Backspace));
        assert_eq!(input.text(), "本");
        assert_eq!(input.cursor(), 0);
    }

    #[test]
    fn ctrl_u_clears_and_chorded_chars_do_not_insert() {
        let mut input = PromptInput::new(Some("stale"));
        assert_eq!(input.apply(&ctrl('u')), PromptOutcome::Pending);
        assert_eq!(input.text(), "");
        assert_eq!(input.cursor(), 0);
        assert_eq!(input.apply(&ctrl('a')), PromptOutcome::Pending);
        let alt_x = KeyEvent::new(
            KeyCode::Char('x'),
            Modifiers {
                alt: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(input.apply(&alt_x), PromptOutcome::Pending);
        assert_eq!(input.text(), "");
    }

    #[test]
    fn insert_strips_newlines_and_lands_at_the_caret() {
        let mut input = PromptInput::new(Some("ad"));
        input.apply(&key(KeyCode::Left));
        input.insert("b\r\nc");
        assert_eq!(input.text(), "abcd");
        assert_eq!(input.cursor(), 3);
    }
}
