//! `iota-tui`: the interactive terminal client (a Phase 5 pull-forward, design
//! in `docs/tui.md`). It renders the client-side read model and forwards raw key
//! events; all editor semantics live on the server.
//!
//! Per Protocol Discipline (Rule 2) this crate depends only on `iota-client` and
//! `iota-protocol` (plus ratatui/crossterm). The server is wired in-process by
//! the root binary, which hands us a connected [`Client`].

mod key;
mod render;

use std::io::{self, Stdout};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use iota_client::Client;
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
    loop {
        terminal.draw(|frame| render::draw(frame, client))?;

        if event::poll(POLL)? {
            match event::read()? {
                Event::Key(event) => {
                    // Ctrl-Q is the TUI-local quit: there is no server-side quit
                    // command yet, so it is intercepted, not forwarded (tui.md).
                    if event.code == KeyCode::Char('q')
                        && event.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        break;
                    }
                    if let Some(protocol_key) = key::to_protocol(event) {
                        // The server answers each input with exactly one render;
                        // block for it so the next paint reflects the keystroke.
                        if client.send_key(protocol_key).is_err() || client.tick().is_err() {
                            break;
                        }
                    }
                }
                // The next draw re-reads the terminal size; nothing else to do.
                Event::Resize(_, _) => {}
                _ => {}
            }
        } else if client.drain().is_err() {
            break;
        }

        if !client.is_running() {
            break;
        }
    }
    Ok(())
}

/// Enter raw mode + the alternate screen, and install a panic hook that restores
/// the terminal before the default hook prints the message — otherwise a panic
/// would leave the user's terminal unusable.
fn setup() -> io::Result<Term> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        default_hook(info);
    }));

    Terminal::new(CrosstermBackend::new(stdout))
}

fn restore(terminal: &mut Term) -> io::Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()
}
