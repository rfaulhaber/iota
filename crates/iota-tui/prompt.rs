//! The modal prompt (G4-7): a blocking line editor drawn on the terminal's
//! last row, closing the F-5/G-2 `C-o` gap (a real UI for
//! `ServerRequest::Prompt`).

use std::io::{self, Write};

use crossterm::cursor::MoveTo;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::style::Print;
use crossterm::terminal::{self, Clear, ClearType};

use crate::{signal, width};

/// The result of feeding one key event to a [`PromptLine`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum PromptOutcome {
    Pending,
    Accept(String),
    Cancel,
}

/// The pure line-editing state machine behind the modal prompt: separated
/// from [`modal_prompt`]'s blocking I/O loop so editing behavior is
/// unit-testable without a terminal. Constructed with the request's
/// `default` prefilled (F-5: the server may supply one).
#[derive(Debug, Clone, Default)]
pub(crate) struct PromptLine {
    text: String,
}

impl PromptLine {
    pub(crate) fn new(default: Option<&str>) -> Self {
        PromptLine {
            text: default.unwrap_or_default().to_owned(),
        }
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// Feed one key event. Only `Press`/`Repeat` kinds are handled. `Release`
    /// is ignored, as in `key.rs`'s `to_protocol`: some platforms report it,
    /// and it would otherwise double every keystroke.
    fn apply(&mut self, key: KeyEvent) -> PromptOutcome {
        if key.kind == KeyEventKind::Release {
            return PromptOutcome::Pending;
        }
        match key.code {
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.text.clear();
            }
            KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return PromptOutcome::Cancel;
            }
            // Only plain/shifted chars self-insert; any other chorded char
            // (C-a, M-x, …) is an unbound prompt command, not text. Without
            // this guard, pressing one would type its letter.
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.text.push(c)
            }
            KeyCode::Backspace => {
                self.text.pop();
            }
            KeyCode::Enter => return PromptOutcome::Accept(self.text.clone()),
            KeyCode::Esc => return PromptOutcome::Cancel,
            _ => {}
        }
        PromptOutcome::Pending
    }

    /// Insert pasted text with newlines stripped, since a prompt line is one
    /// line however many the terminal's bracketed paste (G4-1) delivered.
    fn paste(&mut self, text: &str) {
        self.text
            .extend(text.chars().filter(|&c| c != '\n' && c != '\r'));
    }
}

/// Run the modal prompt: draw `message` + the growing input line on the
/// terminal's last row and block until the user accepts (`Enter`,
/// `Ok(Some(_))`) or cancels (`Esc`/`Ctrl-g`, `Ok(None)`). A termination
/// signal cancels too, handing control back to the event loop to leave.
///
/// Writes straight to `io::stdout()` with direct crossterm commands, since the
/// prompt draws on the terminal's last row without going through a
/// `ratatui::Frame`. The OSC 52 clipboard write (`osc52.rs`) bypasses
/// ratatui's frame buffer in the same way. Terminal size is read fresh on every
/// draw, so a resize mid-prompt needs no extra handling. The prompt is modal,
/// so it blocks the UI loop on purpose, and server pushes queue in the
/// transport meanwhile. An `Err` here is an I/O failure; the caller (`lib.rs`)
/// maps that to a canceled prompt.
pub(crate) fn modal_prompt(
    message: &str,
    default: Option<&str>,
    tab_width: u16,
) -> io::Result<Option<String>> {
    let mut line = PromptLine::new(default);
    loop {
        draw(message, line.text(), tab_width)?;
        // `event::read` alone would not return until a key arrived.
        while !event::poll(crate::POLL)? {
            if signal::terminate_requested() {
                return Ok(None);
            }
        }
        match event::read()? {
            Event::Key(key) => match line.apply(key) {
                PromptOutcome::Pending => {}
                PromptOutcome::Accept(text) => return Ok(Some(text)),
                PromptOutcome::Cancel => return Ok(None),
            },
            Event::Paste(text) => line.paste(&text),
            // Resize needs no handling of its own: the next loop iteration
            // redraws against the terminal's current size regardless.
            _ => {}
        }
    }
}

fn draw(message: &str, input: &str, tab_width: u16) -> io::Result<()> {
    let (width, height) = terminal::size()?;
    let row = height.saturating_sub(1);
    let visible = prompt_row(message, input, width, tab_width);
    let mut stdout = io::stdout();
    execute!(
        stdout,
        MoveTo(0, row),
        Clear(ClearType::UntilNewLine),
        Print(visible)
    )?;
    stdout.flush()
}

/// What the prompt's row shows. The row is written to the terminal directly, so
/// nothing in it — a file name in `message`, pasted or prefilled input — may be
/// left for the terminal to act on.
fn prompt_row(message: &str, input: &str, width: u16, tab_width: u16) -> String {
    tail(
        &width::painted_line(&format!("{message}{input}"), tab_width),
        width,
    )
}

/// Keep the tail of `text` that fits in `width` cells: once `message` +
/// input overflow the terminal's width, the end of what's being typed
/// matters more than the start of the prompt text. This counts chars rather
/// than display width (G4-2's `unicode-width` conversion), because prompt text
/// is short and ASCII-heavy in v1 (paths, commands).
fn tail(text: &str, width: u16) -> String {
    let width = usize::from(width);
    let overflow = text.chars().count().saturating_sub(width);
    text.chars().skip(overflow).collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    fn char_key(c: char) -> KeyEvent {
        key(KeyCode::Char(c), KeyModifiers::NONE)
    }

    #[test]
    fn types_and_accepts() {
        let mut line = PromptLine::new(None);
        for c in "abc".chars() {
            assert_eq!(line.apply(char_key(c)), PromptOutcome::Pending);
        }
        assert_eq!(
            line.apply(key(KeyCode::Enter, KeyModifiers::NONE)),
            PromptOutcome::Accept("abc".to_owned())
        );
    }

    #[test]
    fn default_is_prefilled_then_editable() {
        let mut line = PromptLine::new(Some("hello"));
        assert_eq!(line.text(), "hello");
        line.apply(char_key('!'));
        assert_eq!(line.text(), "hello!");
    }

    #[test]
    fn backspace_pops_the_last_char() {
        let mut line = PromptLine::new(Some("abc"));
        line.apply(key(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(line.text(), "ab");
    }

    #[test]
    fn backspace_on_empty_line_is_a_no_op() {
        let mut line = PromptLine::new(None);
        line.apply(key(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(line.text(), "");
    }

    #[test]
    fn ctrl_u_clears() {
        let mut line = PromptLine::new(Some("delete me"));
        line.apply(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(line.text(), "");
    }

    #[test]
    fn esc_cancels() {
        let mut line = PromptLine::new(Some("abc"));
        assert_eq!(
            line.apply(key(KeyCode::Esc, KeyModifiers::NONE)),
            PromptOutcome::Cancel
        );
    }

    #[test]
    fn ctrl_g_cancels() {
        let mut line = PromptLine::new(Some("abc"));
        assert_eq!(
            line.apply(key(KeyCode::Char('g'), KeyModifiers::CONTROL)),
            PromptOutcome::Cancel
        );
    }

    #[test]
    fn chorded_chars_do_not_self_insert() {
        let mut line = PromptLine::new(None);
        assert_eq!(
            line.apply(key(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            PromptOutcome::Pending
        );
        assert_eq!(
            line.apply(key(KeyCode::Char('x'), KeyModifiers::ALT)),
            PromptOutcome::Pending
        );
        assert_eq!(line.text(), "");
    }

    #[test]
    fn release_kinds_are_ignored() {
        let mut line = PromptLine::new(None);
        let mut release = char_key('x');
        release.kind = KeyEventKind::Release;
        assert_eq!(line.apply(release), PromptOutcome::Pending);
        assert_eq!(line.text(), "");
    }

    #[test]
    fn paste_strips_newlines() {
        let mut line = PromptLine::new(None);
        line.paste("one\r\ntwo\nthree\r");
        assert_eq!(line.text(), "onetwothree");
    }

    #[test]
    fn the_prompt_row_spells_out_control_characters() {
        let row = prompt_row("discard a\x1b[2J\nb? ", "\x07\t\u{9b}", 80, 8);
        assert!(!row.chars().any(char::is_control), "{row:?}");
        assert_eq!(row, "discard a^[[2J b? ^G    <9b>");
        // The cut counts what is shown.
        assert_eq!(prompt_row("", "ab\x1b", 3, 8), "b^[");
    }

    #[test]
    fn tail_keeps_the_end_when_overflowing() {
        assert_eq!(tail("hello world", 5), "world");
        assert_eq!(tail("short", 20), "short");
    }
}
