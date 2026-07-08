//! `iota-tui`: the interactive terminal client (a Phase 5 pull-forward, design
//! in `docs/tui.md`). It renders the client-side read model and forwards raw key
//! events; all editor semantics live on the server.
//!
//! Per Protocol Discipline (Rule 2) this crate depends only on `iota-client` and
//! `iota-protocol` (plus ratatui/crossterm). The server is wired in-process by
//! the root binary, which hands us a connected [`Client`].

mod cursor_style;
mod key;
mod mouse;
mod osc52;
mod render;

use std::cell::Cell;
use std::io::{self, Stdout, Write};
use std::rc::Rc;
use std::time::Duration;

use crossterm::cursor::SetCursorStyle;
use crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use iota_client::Client;
use iota_protocol::CursorStyle;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

/// How long to wait for input before draining async server pushes and repainting.
const POLL: Duration = Duration::from_millis(100);

type Term = Terminal<CrosstermBackend<Stdout>>;

/// Run the interactive TUI against `client` until the user quits (`Ctrl-Q`) or
/// the server shuts down. Restores the terminal on every exit path — clean,
/// errored, or panicking — then tells the server this client is leaving.
pub fn run(client: &mut Client) -> io::Result<()> {
    let mut terminal = setup()?;
    let outcome = event_loop(&mut terminal, client);
    let restored = restore(&mut terminal);
    // Best-effort: lets the server reclaim this session immediately (P4-19)
    // instead of waiting on socket EOF to notice the process exited.
    let _ = client.goodbye();
    // Surface the loop's error first, then any restore error.
    outcome.and(restored)
}

fn event_loop(terminal: &mut Term, client: &mut Client) -> io::Result<()> {
    // Set once per run: the handler is a `'static` closure stored inside
    // `client`, not something threaded through the loop by value.
    let clipboard_dirty = Rc::new(Cell::new(false));
    install_osc52_clipboard(client, Rc::clone(&clipboard_dirty));
    // Read and prompt are left unregistered (P4-23): OSC 52 read is widely
    // disabled by terminals, and the modal prompt UI is a Phase 5 gap — both
    // fall through to `Client`'s decline default.

    // G1-5: the server renders at a default 24-row height until told
    // otherwise, so a taller/shorter terminal is clipped or wasted from the
    // very first paint unless the real size is reported before it.
    let (width, height) = crossterm::terminal::size()?;
    if !report_resize(client, width, height) {
        return Ok(());
    }

    let mut applied_cursor_style: Option<CursorStyle> = None;

    loop {
        terminal.draw(|frame| render::draw(frame, client))?;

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
                Event::Mouse(mouse) => {
                    if let Some(direction) = mouse::wheel_direction(mouse.kind) {
                        // G1-4: a wheel scroll is a peek, not a caret motion —
                        // move the focused view's viewport only; the server's
                        // caret-moved gate (G1-1) leaves it alone until the
                        // next caret motion snaps it back. `primary_view`
                        // already resolves through `Client::focused`, which a
                        // `LayoutUpdate` points at the layout's focused view
                        // (G3-6), so this needs no window-awareness of its own.
                        let target = client.primary_view().map(|(view, state)| {
                            (view, mouse::wheel_target(state.top_line, direction))
                        });
                        if let Some((view, top_line)) = target
                            && (client.viewport_moved(view, top_line).is_err()
                                || client.tick().is_err())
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

        // A clipboard write (P4-23) emits an OSC 52 escape straight to stdout
        // from inside the handler above, bypassing ratatui's diffed frame
        // buffer entirely. OSC 52 is invisible on a compliant terminal (no
        // glyph, no cursor move), but force a full repaint anyway so a less
        // compliant one can't leave a visible artifact — the draw at the top
        // of the next iteration then paints over it.
        if clipboard_dirty.take() {
            terminal.clear()?;
        }

        apply_cursor_style(terminal, client, &mut applied_cursor_style)?;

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
    // EnableMouseCapture (G1-4) turns on wheel reporting; it must be undone on
    // every exit path or the shell inherits a terminal still sending mouse
    // escape sequences.
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
        default_hook(info);
    }));

    Terminal::new(CrosstermBackend::new(stdout))
}

fn restore(terminal: &mut Term) -> io::Result<()> {
    disable_raw_mode()?;
    // Restore the terminal's own cursor shape (P4-25) alongside the rest of
    // the teardown — otherwise a session left in `bar` (e.g. mid-insert)
    // would leak that shape into the shell prompt after exit. Undoing mouse
    // capture (G1-4) belongs here too, mirroring the panic-hook path.
    execute!(
        terminal.backend_mut(),
        SetCursorStyle::DefaultUserShape,
        DisableMouseCapture,
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()
}
