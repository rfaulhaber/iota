//! `iota-tui`: the interactive terminal client (a Phase 5 pull-forward, design
//! in `docs/tui.org`). It renders the client-side read model and forwards raw key
//! events; all editor semantics live on the server.
//!
//! Per Protocol Discipline (Rule 2) this crate depends only on `iota-client` and
//! `iota-protocol` (plus ratatui/crossterm). The server is wired in-process by
//! the root binary, which hands us a connected [`Client`].

mod cursor_style;
mod key;
mod mouse;
mod osc52;
mod prompt;
mod render;
mod width;

use std::cell::Cell;
use std::io::{self, Stdout, Write};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crossterm::cursor::SetCursorStyle;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use iota_client::Client;
use iota_protocol::CursorStyle;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

pub use render::Display;

/// How long to wait for input before draining async server pushes and repainting.
const POLL: Duration = Duration::from_millis(100);

/// How long a non-empty `client.message()` stays on screen before the event
/// loop clears it itself (G4-8) — a message is transient chrome, not a
/// standing status.
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(5);

type Term = Terminal<CrosstermBackend<Stdout>>;

/// Client-local presentation knobs (docs/documentation_and_polish.org DP-15):
/// flags in v1, never editor state — the server has no business knowing a
/// terminal's tab stops.
#[derive(Debug, Clone)]
pub struct Options {
    /// Cells per tab stop, 1..=16; the binary clamps the flag.
    pub tab_width: u16,
}

impl Default for Options {
    fn default() -> Self {
        Options { tab_width: 8 }
    }
}

/// Run the interactive TUI against `client` until the user quits (`Ctrl-Q`) or
/// the server shuts down. Restores the terminal on every exit path — clean,
/// errored, or panicking — then tells the server this client is leaving.
pub fn run(client: &mut Client, options: Options) -> io::Result<()> {
    let mut terminal = setup()?;
    let mut display = Display::new(options.tab_width);
    let outcome = event_loop(&mut terminal, client, &mut display);
    let restored = restore(&mut terminal);
    // Best-effort: lets the server reclaim this session immediately (P4-19)
    // instead of waiting on socket EOF to notice the process exited.
    let _ = client.goodbye();
    // Surface the loop's error first, then any restore error.
    outcome.and(restored)
}

fn event_loop(terminal: &mut Term, client: &mut Client, display: &mut Display) -> io::Result<()> {
    // Set once per run: the handlers are `'static` closures stored inside
    // `client`, not something threaded through the loop by value.
    let overlay_dirty = Rc::new(Cell::new(false));
    install_osc52_clipboard(client, Rc::clone(&overlay_dirty));
    install_prompt(client, Rc::clone(&overlay_dirty));
    // Clipboard *read* stays unregistered (P4-23): OSC 52 read is widely
    // disabled by terminals, so `Client`'s decline default stands for it.
    // The modal prompt (G4-7) is registered above — it no longer falls
    // through to that default.

    // G1-5: the server renders at a default 24-row height until told
    // otherwise, so a taller/shorter terminal is clipped or wasted from the
    // very first paint unless the real size is reported before it.
    let (width, height) = crossterm::terminal::size()?;
    if !report_resize(client, width, height) {
        return Ok(());
    }

    let mut applied_cursor_style: Option<CursorStyle> = None;
    let mut message_timer = MessageTimer::new();

    loop {
        terminal.draw(|frame| render::draw(frame, client, display))?;

        if event::poll(POLL)? {
            match event::read()? {
                Event::Key(event) => {
                    // Quit is a server command like everything else (G2-5): C-q
                    // reaches the package keymap, the server replies `Shutdown`,
                    // and `is_running()` ends the loop below. No local intercept.
                    if let Some(protocol_key) = key::to_protocol(event) {
                        // The server answers each input with exactly one render;
                        // block for it so the next paint reflects the keystroke.
                        if client.send_key(protocol_key).is_err() || client.tick().is_err() {
                            break;
                        }
                    }
                }
                // G1-5: mirror the new size to the server so `View::viewport_height`
                // (and the F-5 layout window) tracks the terminal instead of
                // staying pinned at whatever was last reported.
                Event::Resize(width, height) => {
                    if !report_resize(client, width, height) {
                        break;
                    }
                }
                // G4-1: bracketed paste arrives as one block of text, not a
                // replay of keystrokes — sent as a single `TextInput` so the
                // server coalesces it into one undo unit (decision 16); the
                // `command-line` state's `commit` intercept already routes it
                // into a prompt line instead of the document when relevant.
                Event::Paste(text) => {
                    let normalized = normalize_paste(&text);
                    if client.send_text(normalized).is_err() || client.tick().is_err() {
                        break;
                    }
                }
                Event::Mouse(mouse) => {
                    if let Some(direction) = mouse::wheel_direction(mouse.kind) {
                        // G4-6: hover routing — the wheel scrolls the window
                        // *under the pointer*, using that window's own cached
                        // `top_line`, not the focused view's. Falls back to
                        // the focused-view behavior (as before G4-6) when no
                        // layout is cached yet, or the pointer sits outside
                        // every window. Focus itself never changes here
                        // (hover ≠ click) — the server's caret-moved gate
                        // (G1-1) leaves the caret alone regardless of which
                        // view scrolled.
                        let hovered = client
                            .layout()
                            .and_then(|layout| mouse::window_at(layout, mouse.column, mouse.row))
                            .map(|window| window.view);
                        let target = match hovered {
                            Some(view) => client.view(view).map(|state| (view, state.top_line)),
                            None => client
                                .primary_view()
                                .map(|(view, state)| (view, state.top_line)),
                        };
                        if let Some((view, top_line)) = target {
                            let top_line = mouse::wheel_target(top_line, direction);
                            if client.viewport_moved(view, top_line).is_err()
                                || client.tick().is_err()
                            {
                                break;
                            }
                        }
                    } else if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
                        // G4-4: click-to-caret, left press only — every other
                        // button/kind is client-dropped in v1. Ignored (no
                        // send, no tick) when the pointer is outside every
                        // window, or the clicked window's view has no cached
                        // state yet. Resolved to owned (view, row, col) before
                        // sending, so no cached-state borrow outlives the
                        // lookup into the `client.click`/`tick` calls below.
                        let click = client
                            .layout()
                            .and_then(|layout| {
                                let window = *mouse::window_at(layout, mouse.column, mouse.row)?;
                                Some((window, layout.windows.len() >= 2))
                            })
                            .and_then(|(window, split)| {
                                let view_state = client.view(window.view)?;
                                mouse::click_position(
                                    &window,
                                    split,
                                    view_state,
                                    mouse.column,
                                    mouse.row,
                                    display.tab_width(),
                                    display.left_col(window.view),
                                )
                                .map(|(row, col)| (window.view, row, col))
                            });
                        if let Some((view, row, col)) = click
                            && (client.click(view, row, col).is_err() || client.tick().is_err())
                        {
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if client.drain().is_err() {
            break;
        }

        // Two handlers write straight to the terminal outside ratatui's
        // frame buffer: a clipboard write (P4-23) emits an invisible OSC 52
        // escape, and the modal prompt (G4-7) visibly borrows the last row
        // for its own drawing. Either leaves the backend's diffed buffer
        // unaware of what's actually on screen, so force a full repaint —
        // the draw at the top of the next iteration paints over both.
        if overlay_dirty.take() {
            terminal.clear()?;
        }

        apply_cursor_style(terminal, client, &mut applied_cursor_style)?;

        // G4-8: a message is transient chrome; clear it once it's shown past
        // `MESSAGE_TIMEOUT` so the next draw at the top of the loop drops it.
        if message_timer.observe(client.message(), Instant::now()) {
            client.clear_message();
        }

        if !client.is_running() {
            break;
        }
    }
    Ok(())
}

/// Forward the client's drawable area and block for the resulting render
/// (G1-5). `height` drops one row for the status line — client chrome the
/// server never lays buffer text into. Guarded at `height >= 2` so a
/// terminal too short for a text row plus a status row sends nothing rather
/// than an underflowed size; in that case there is no notification and thus
/// no render coming, so the paired `tick()` is skipped too (it would
/// otherwise block forever). Returns `false` on a transport failure, the
/// caller's signal to stop the loop.
fn report_resize(client: &mut Client, width: u16, height: u16) -> bool {
    if height < 2 {
        return true;
    }
    let text_height = height - 1;
    client
        .resize(u32::from(width), u32::from(text_height))
        .is_ok()
        && client.tick().is_ok()
}

/// Register the OSC 52 clipboard-write handler (P4-23). The write goes
/// straight to the process's own stdout — not the ratatui backend's buffered
/// writer — since it must reach the terminal immediately as a control
/// sequence, not wait for the next diffed frame.
fn install_osc52_clipboard(client: &mut Client, dirty: Rc<Cell<bool>>) {
    client.on_clipboard_write(move |_register, text| {
        let mut stdout = io::stdout();
        let _ = stdout.write_all(osc52::clipboard_write_sequence(text).as_bytes());
        let _ = stdout.flush();
        dirty.set(true);
    });
}

/// Apply the focused view's cached [`CursorStyle`] (P4-25) via crossterm,
/// re-issuing the escape only when the style actually changed.
fn apply_cursor_style(
    terminal: &mut Term,
    client: &Client,
    applied: &mut Option<CursorStyle>,
) -> io::Result<()> {
    let style = client
        .primary_view()
        .and_then(|(view, _)| client.cursor_style(view));
    if style == *applied {
        return Ok(());
    }
    if let Some(style) = style {
        execute!(terminal.backend_mut(), cursor_style::to_crossterm(style))?;
    }
    *applied = style;
    Ok(())
}

/// Enter raw mode + the alternate screen, and install a panic hook that restores
/// the terminal before the default hook prints the message — otherwise a panic
/// would leave the user's terminal unusable.
fn setup() -> io::Result<Term> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // EnableMouseCapture (G1-4) turns on wheel reporting; EnableBracketedPaste
    // (G4-1) makes a terminal paste arrive as one `Event::Paste` instead of a
    // replayed keystroke burst. Both must be undone on every exit path or the
    // shell inherits a terminal still sending these escape sequences.
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        default_hook(info);
    }));

    Terminal::new(CrosstermBackend::new(stdout))
}

fn restore(terminal: &mut Term) -> io::Result<()> {
    disable_raw_mode()?;
    // Restore the terminal's own cursor shape (P4-25) alongside the rest of
    // the teardown — otherwise a session left in `bar` (e.g. mid-insert)
    // would leak that shape into the shell prompt after exit. Undoing mouse
    // capture (G1-4) and bracketed paste (G4-1) belong here too, mirroring
    // the panic-hook path.
    execute!(
        terminal.backend_mut(),
        SetCursorStyle::DefaultUserShape,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()
}

/// Register the modal-prompt handler (G4-7): answers `ServerRequest::Prompt`
/// by running the blocking `prompt::modal_prompt` loop, which borrows the
/// terminal's last row directly (bypassing ratatui, like the OSC 52 write
/// above) — so its completion also marks `dirty` for the same forced
/// repaint. An I/O failure reading the next event is treated as a cancelled
/// prompt: a broken terminal read leaves nothing sound to keep waiting for.
fn install_prompt(client: &mut Client, dirty: Rc<Cell<bool>>) {
    client.on_prompt(move |message, default| {
        let answer = prompt::modal_prompt(message, default).unwrap_or(None);
        dirty.set(true);
        answer
    });
}

/// Normalize a bracketed paste's newlines to `\n` (G4-1): terminals commonly
/// deliver `\r\n` for real line breaks, and a bare `\r` for `Enter`
/// keystrokes captured inside the paste — neither of which the server's line
/// model expects.
fn normalize_paste(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Tracks how long the current non-empty `client.message()` has been showing
/// (G4-8), so the event loop can clear it once `MESSAGE_TIMEOUT` elapses.
/// Unit-testable against synthetic `Instant`s without a real clock or a
/// running loop.
struct MessageTimer {
    last_seen: String,
    shown_since: Option<Instant>,
    /// Set once `observe` has returned `true` for the current message, so a
    /// caller that polls again before the message actually changes (e.g. a
    /// `clear_message` call that raced a slow render) doesn't get told to
    /// clear it over and over.
    fired: bool,
}

impl MessageTimer {
    fn new() -> Self {
        MessageTimer {
            last_seen: String::new(),
            shown_since: None,
            fired: false,
        }
    }

    /// Feed the current message and the time. Returns `true` exactly once
    /// per distinct non-empty message: the first `observe` call after it has
    /// been showing for at least `MESSAGE_TIMEOUT`. A message change
    /// (including to empty, e.g. right after the caller clears it) re-arms.
    fn observe(&mut self, current: &str, now: Instant) -> bool {
        if current != self.last_seen {
            self.last_seen = current.to_owned();
            self.shown_since = (!current.is_empty()).then_some(now);
            self.fired = false;
            return false;
        }
        if self.fired {
            return false;
        }
        let due = matches!(
            self.shown_since,
            Some(since) if !current.is_empty() && now.duration_since(since) >= MESSAGE_TIMEOUT
        );
        self.fired |= due;
        due
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn normalize_paste_converts_crlf() {
        assert_eq!(normalize_paste("one\r\ntwo\r\nthree"), "one\ntwo\nthree");
    }

    #[test]
    fn normalize_paste_converts_lone_cr() {
        assert_eq!(normalize_paste("one\rtwo"), "one\ntwo");
    }

    #[test]
    fn normalize_paste_handles_mixed_newlines() {
        assert_eq!(normalize_paste("a\r\nb\rc\nd"), "a\nb\nc\nd");
    }

    #[test]
    fn normalize_paste_leaves_clean_text_alone() {
        assert_eq!(normalize_paste("already\nclean"), "already\nclean");
    }

    #[test]
    fn message_timer_arms_on_a_new_message() {
        let mut timer = MessageTimer::new();
        let t0 = Instant::now();
        assert!(!timer.observe("saved", t0));
    }

    #[test]
    fn message_timer_fires_once_after_the_timeout() {
        let mut timer = MessageTimer::new();
        let t0 = Instant::now();
        assert!(!timer.observe("saved", t0));
        assert!(!timer.observe("saved", t0 + Duration::from_secs(4)));
        assert!(timer.observe("saved", t0 + MESSAGE_TIMEOUT));
        // A caller that polls again before actually clearing the message —
        // even much later — must not be told to clear it a second time.
        assert!(!timer.observe("saved", t0 + MESSAGE_TIMEOUT));
        assert!(!timer.observe("saved", t0 + MESSAGE_TIMEOUT * 2));
    }

    #[test]
    fn message_timer_rearms_on_message_change() {
        let mut timer = MessageTimer::new();
        let t0 = Instant::now();
        assert!(!timer.observe("first", t0));
        assert!(timer.observe("first", t0 + MESSAGE_TIMEOUT));
        // A new message resets the clock even though the old one just fired.
        let t1 = t0 + MESSAGE_TIMEOUT;
        assert!(!timer.observe("second", t1));
        assert!(!timer.observe("second", t1 + Duration::from_secs(4)));
        assert!(timer.observe("second", t1 + MESSAGE_TIMEOUT));
    }

    #[test]
    fn message_timer_never_fires_for_an_empty_message() {
        let mut timer = MessageTimer::new();
        let t0 = Instant::now();
        assert!(!timer.observe("", t0));
        assert!(!timer.observe("", t0 + MESSAGE_TIMEOUT * 10));
    }
}
