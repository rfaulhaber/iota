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
mod signal;
mod width;

use std::cell::Cell;
use std::io::{self, Stdout, Write};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crossterm::cursor::{SetCursorStyle, Show};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use iota_client::layout::{Geometry, unwrapped};
use iota_client::{Client, ClientError};
use iota_protocol::{CursorStyle, ViewId};
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::Position;

pub use render::Display;

/// How long to wait for input before draining async server pushes and repainting.
const POLL: Duration = Duration::from_millis(100);

/// How long the loop waits right after an input instead. The server renders
/// each window showing an edited buffer in turn, so the last of them lands
/// just after the one the input blocked for; a full [`POLL`] would leave that
/// window a keystroke behind for as long.
const SETTLE: Duration = Duration::from_millis(2);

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

/// Run the interactive TUI against `client` until the user quits (`Ctrl-Q`),
/// the server shuts down, or a termination signal arrives. Restores the
/// terminal on every exit path — clean, errored, signalled, or panicking — then
/// tells the server this client is leaving. Losing the server any other way is
/// an error.
pub fn run(client: &mut Client, options: Options) -> io::Result<()> {
    // Caught before the terminal leaves cooked mode, so there is no moment at
    // which a signal's default action would strand it.
    let _caught = signal::catch_termination()?;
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
    install_prompt(client, Rc::clone(&overlay_dirty), display.tab_width());
    // Clipboard *read* stays unregistered (P4-23): OSC 52 read is widely
    // disabled by terminals, so `Client`'s decline default stands for it.
    // The modal prompt (G4-7) is registered above — it no longer falls
    // through to that default.

    // G1-5: the server renders at a default 24-row height until told
    // otherwise, so a taller/shorter terminal is clipped or wasted from the
    // very first paint unless the real size is reported before it.
    let (width, height) = crossterm::terminal::size()?;
    if !report_resize(client, width, height) {
        return ended(client);
    }

    let mut applied_cursor_style: Option<CursorStyle> = None;
    let mut message_timer = MessageTimer::new();
    // The client revision on screen; `None` when the screen itself is stale.
    let mut painted: Option<u64> = None;
    // An input was just answered, and more of its renders may be on the way.
    let mut settling = false;

    loop {
        if signal::terminate_requested() {
            return Ok(());
        }
        if painted != Some(client.revision()) && settle_windows(client).is_err() {
            break;
        }
        paint(terminal, client, display, &mut painted)?;

        let wait = if std::mem::take(&mut settling) {
            SETTLE
        } else {
            POLL
        };
        if event::poll(wait)? {
            settling = true;
            match event::read()? {
                Event::Key(event) => {
                    // Quit is a server command like everything else (G2-5): C-q
                    // reaches the package keymap, the server replies `Shutdown`,
                    // and `is_running()` ends the loop below. No local intercept.
                    if let Some(protocol_key) = key::to_protocol(event) {
                        // The server answers each input with a render; block for
                        // it so the next paint reflects the keystroke.
                        if client.send_key(protocol_key).is_err() || catch_up(client).is_err() {
                            break;
                        }
                    }
                }
                // G1-5: mirror the new size to the server so the F-5 layout
                // windows track the terminal instead of staying pinned at
                // whatever was last reported.
                Event::Resize(width, height) => {
                    // The next draw adopts the new size, and is owed even when
                    // the terminal is too short to report one.
                    painted = None;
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
                    if client.send_text(normalized).is_err() || catch_up(client).is_err() {
                        break;
                    }
                }
                Event::Mouse(mouse) => {
                    if forward_mouse(client, display, mouse).is_err() {
                        break;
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
            painted = None;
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
    ended(client)
}

/// Fit every window to the text it is about to show (docs/display.org DV-14),
/// so that what is painted, clicked and scrolled is at one position. When that
/// is news to the server, wait for the lines around it.
fn settle_windows(client: &mut Client) -> Result<(), ClientError> {
    let windows = client.layout().map(|layout| layout.windows.clone());
    for window in windows.into_iter().flatten() {
        while settle(client, window.view)? {
            catch_up(client)?;
        }
    }
    Ok(())
}

/// [`Client::settle`] for the window showing `view`.
fn settle(client: &Client, view: ViewId) -> Result<bool, ClientError> {
    lay_out(client, view, |g| client.settle(view, g))
}

/// Do `act` with what the window showing `view` looks like laid out; false for
/// a view that was never rendered.
fn lay_out(
    client: &Client,
    view: ViewId,
    act: impl FnOnce(&Geometry) -> Result<bool, ClientError>,
) -> Result<bool, ClientError> {
    let rows = client
        .layout()
        .map_or(0, |layout| mouse::text_rows(layout, view));
    let state = client.view(view);
    state.map_or(Ok(false), |state| unwrapped(state, rows, act))
}

/// Paint the cached state unless the screen already shows it: a frame costs as
/// much as its lines are long, too much to repeat on every idle poll.
/// `painted` is the client revision on screen, `None` forcing a paint.
fn paint<B: Backend>(
    terminal: &mut Terminal<B>,
    client: &Client,
    display: &mut Display,
    painted: &mut Option<u64>,
) -> io::Result<()> {
    if *painted != Some(client.revision()) {
        terminal.draw(|frame| render::draw(frame, client, display))?;
        *painted = Some(client.revision());
    }
    Ok(())
}

/// Block for the render answering the last input, then apply whatever is queued
/// behind it. The server renders every window showing an edited buffer; one
/// left in the queue would be taken for the answer to the next input, and the
/// screen would fall further behind with each keystroke.
fn catch_up(client: &mut Client) -> Result<(), ClientError> {
    client.tick()?;
    client.drain()
}

/// How leaving the event loop reads. It also breaks off on a failed send or
/// receive, and only the server's `Shutdown` clears `is_running`, so a client
/// still running has lost its server.
fn ended(client: &Client) -> io::Result<()> {
    if client.is_running() {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "lost the connection to the server",
        ));
    }
    Ok(())
}

/// Forward the client's drawable area and block for the resulting render
/// (G1-5). `height` drops one row for the status line — client chrome the
/// server never lays buffer text into. Guarded at `height >= 2` so a
/// terminal too short for a text row plus a status row sends nothing rather
/// than an underflowed size; in that case there is no notification and thus
/// no render coming, so the paired `catch_up()` is skipped too (it would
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
        && catch_up(client).is_ok()
}

/// Forward a wheel turn or a click to the server and block for the render
/// answering it. An event that means nothing sends nothing.
fn forward_mouse(
    client: &mut Client,
    display: &Display,
    mouse: MouseEvent,
) -> Result<(), ClientError> {
    let window = client
        .layout()
        .and_then(|layout| mouse::window_at(layout, mouse.column, mouse.row))
        .copied();
    // G4-6: hover routing. The window *under the pointer*, else — no layout
    // cached yet, or the pointer outside every window — the focused view.
    let hovered = window
        .map(|window| window.view)
        .or_else(|| client.primary_view().map(|(view, _)| view));

    // A panel paints over the text, so neither a click on it nor the wheel
    // reaches what is beneath.
    if let Some(view) = hovered
        && let Some(painted) = display.panel(view)
        && painted
            .rect
            .contains(Position::new(mouse.column, mouse.row))
    {
        let index = mouse.row - painted.rect.y;
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            && mouse.modifiers.is_empty()
            && let Some(row) = client
                .panel(view)
                .and_then(|panel| panel.rows.get(usize::from(index)))
        {
            let col = mouse::panel_column(row, mouse.column - painted.rect.x, display.tab_width());
            client.panel_click(view, painted.serial, u32::from(index), col)?;
            catch_up(client)?;
        }
        return Ok(());
    }

    if let Some(rows) = mouse::wheel_rows(mouse.kind) {
        // Focus itself never changes here (hover ≠ click), nor does the caret:
        // the window stays where it is scrolled to until the caret moves.
        if let Some(view) = hovered
            && lay_out(client, view, |g| client.wheel(view, rows, g))?
        {
            catch_up(client)?;
        }
    } else if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
        // G4-4: click-to-caret, left press only — every other button/kind is
        // client-dropped in v1. Ignored (no send, no tick) when the pointer is
        // outside every window, or the clicked window's view has no cached
        // state yet. Resolved to owned (view, line, col) before sending, so no
        // cached-state borrow outlives the lookup into the
        // `client.click`/`catch_up` calls below.
        let split = client
            .layout()
            .is_some_and(|layout| layout.windows.len() >= 2);
        let click = window.and_then(|window| {
            let view_state = client.view(window.view)?;
            mouse::click_position(
                &window,
                split,
                view_state,
                client.top_line(window.view),
                mouse.column,
                mouse.row,
                display.tab_width(),
                display.left_col(window.view),
            )
            .map(|(line, col)| (window.view, line, col))
        });
        if let Some((view, line, col)) = click {
            client.click(view, line, col)?;
            catch_up(client)?;
        }
    }
    Ok(())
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
            SetCursorStyle::DefaultUserShape,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen,
            Show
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
fn install_prompt(client: &mut Client, dirty: Rc<Cell<bool>>, tab_width: u16) {
    client.on_prompt(move |message, default| {
        let answer = prompt::modal_prompt(message, default, tab_width).unwrap_or(None);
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
    use crossterm::event::KeyModifiers;
    use iota_client::gallery;
    use iota_protocol::{
        ClientNotification, FromClient, FromServer, HelloResult, Layout, LineUpdate, Modifiers,
        MouseKind, PROTOCOL_VERSION, Panel, PanelAnchor, PanelRow, Place, RequestId,
        ServerNotification, ServerResponse, ServerTransport, StyleId, StyledSpan, ViewDelta,
        ViewSnapshot, Window, WindowId, in_process,
    };
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;

    fn span(text: &str) -> StyledSpan {
        StyledSpan {
            text: text.to_owned(),
            style: StyleId(0),
        }
    }

    fn render_of(view: ViewId, text: &str) -> FromServer {
        render_of_lines(view, &[text])
    }

    fn render_of_lines(view: ViewId, texts: &[&str]) -> FromServer {
        FromServer::Notification(snapshot(view, texts))
    }

    fn snapshot(view: ViewId, texts: &[&str]) -> ServerNotification {
        ServerNotification::ViewSnapshot(ViewSnapshot {
            view,
            version: 1,
            place: Place::default(),
            lines: (0..)
                .zip(texts)
                .map(|(line, text)| LineUpdate {
                    line,
                    spans: vec![span(text)],
                    hints: vec![],
                })
                .collect(),
            cursors: vec![],
        })
    }

    /// A client past its handshake and first render, and the server end it
    /// talks to. The server's replies are queued up front, so no thread is
    /// needed.
    fn connected() -> (Client, ServerTransport) {
        let (client_t, server_t) = in_process();
        server_t
            .send(FromServer::Response {
                id: RequestId(0),
                result: Ok(ServerResponse::Hello(HelloResult {
                    server_name: "test".to_owned(),
                    version: PROTOCOL_VERSION,
                })),
            })
            .unwrap();
        server_t.send(render_of(ViewId(1), "")).unwrap();
        (Client::connect(client_t, "test").unwrap(), server_t)
    }

    fn panel_row(spans: &[&str]) -> PanelRow {
        PanelRow {
            spans: spans.iter().map(|text| span(text)).collect(),
            hints: vec![],
        }
    }

    /// The window of `view` in a layout.
    fn window(id: u64, view: ViewId, (x, y): (u32, u32), (width, height): (u32, u32)) -> Window {
        Window {
            id: WindowId(id),
            view,
            x,
            y,
            width,
            height,
        }
    }

    /// `view`'s panel of `rows`, anchored at the start of line `line`.
    fn panel_update(
        view: ViewId,
        serial: u64,
        line: u64,
        rows: Vec<PanelRow>,
    ) -> ServerNotification {
        ServerNotification::PanelUpdate(Panel {
            view,
            serial,
            anchor: PanelAnchor::Text { line, col: 0 },
            rows,
            selected: None,
        })
    }

    /// A client that has been told `messages` and painted once. The server
    /// end holds nothing the client has sent since.
    struct Painted {
        client: Client,
        server: ServerTransport,
        terminal: Terminal<TestBackend>,
        display: Display,
    }

    impl Painted {
        /// One 30 by 4 window over `lines` and a panel of `rows` with serial
        /// 7, anchored at the start of line `line`.
        fn new(lines: &[&str], line: u64, rows: Vec<PanelRow>) -> Self {
            let view = ViewId(1);
            let messages = vec![
                snapshot(view, lines),
                ServerNotification::LayoutUpdate(Layout {
                    windows: vec![window(1, view, (0, 0), (30, 4))],
                    focused: view,
                }),
                panel_update(view, 7, line, rows),
            ];
            Painted::showing(messages, (30, 5))
        }

        fn showing(messages: Vec<ServerNotification>, (columns, rows): (u16, u16)) -> Self {
            let (client, server) = connected();
            // The handshake's `Hello`.
            server.try_recv().unwrap();
            let mut painted = Painted {
                client,
                server,
                terminal: Terminal::new(TestBackend::new(columns, rows)).unwrap(),
                display: Display::new(8),
            };
            painted.apply(messages);
            painted.repaint();
            painted
        }

        /// Apply `messages` without painting what they change.
        fn apply(&mut self, messages: Vec<ServerNotification>) {
            for message in messages {
                self.server.send(FromServer::Notification(message)).unwrap();
            }
            self.client.drain().unwrap();
        }

        fn repaint(&mut self) {
            settle_windows(&mut self.client).unwrap();
            paint(
                &mut self.terminal,
                &self.client,
                &mut self.display,
                &mut None,
            )
            .unwrap();
        }

        /// The `cells` cells of screen row `y` from column `x`.
        fn cells(&self, x: u16, y: u16, cells: u16) -> String {
            let buffer = self.terminal.backend().buffer();
            (x..x + cells).map(|x| buffer[(x, y)].symbol()).collect()
        }

        /// Forward a mouse event as the loop does and return what it sent.
        fn mouse(
            &mut self,
            kind: MouseEventKind,
            modifiers: KeyModifiers,
            column: u16,
            row: u16,
        ) -> Vec<ClientNotification> {
            let event = MouseEvent {
                kind,
                column,
                row,
                modifiers,
            };
            let server = &self.server;
            std::thread::scope(|scope| {
                // Every send is answered, so a wrong one fails the test
                // instead of leaving it waiting for a render.
                let answering = scope.spawn(move || {
                    let mut sent = Vec::new();
                    loop {
                        match server.recv().unwrap() {
                            FromClient::Notification(ClientNotification::Goodbye) => break sent,
                            FromClient::Notification(notification) => {
                                sent.push(notification);
                                server.send(nothing_changed()).unwrap();
                            }
                            other => panic!("unexpected {other:?}"),
                        }
                    }
                });
                forward_mouse(&mut self.client, &self.display, event).unwrap();
                self.client.goodbye().unwrap();
                answering.join().unwrap()
            })
        }

        fn click(&mut self, column: u16, row: u16) -> Vec<ClientNotification> {
            let left = MouseEventKind::Down(MouseButton::Left);
            self.mouse(left, KeyModifiers::NONE, column, row)
        }
    }

    /// A render that leaves what the client shows as it was.
    fn nothing_changed() -> FromServer {
        FromServer::Notification(ServerNotification::ViewDelta(ViewDelta {
            view: ViewId(1),
            version: 1,
            place: Place::default(),
            truncate: None,
            lines: vec![],
            cursors: vec![],
        }))
    }

    fn panel_click(row: u32, col: u32) -> ClientNotification {
        panel_click_in(ViewId(1), row, col)
    }

    fn panel_click_in(view: ViewId, row: u32, col: u32) -> ClientNotification {
        ClientNotification::PanelClick {
            view,
            serial: 7,
            row,
            col,
            kind: MouseKind::Press(iota_protocol::MouseButton::Left),
            modifiers: Modifiers::NONE,
        }
    }

    /// Where a click on the buffer's text goes: not to the panel.
    fn text_click(line: u64, col: u32) -> ClientNotification {
        ClientNotification::Mouse(iota_protocol::MouseEvent {
            kind: MouseKind::Press(iota_protocol::MouseButton::Left),
            view: ViewId(1),
            line,
            col,
            modifiers: Modifiers::NONE,
        })
    }

    // The window's gutter is 4 cells, so a panel anchored at the start of a
    // line begins at column 4, on the row below it.

    #[test]
    fn a_click_on_a_wide_first_column_reports_the_second() {
        let rows = vec![panel_row(&["漢字  ", "save"])];
        let mut painted = Painted::new(&["abc"], 0, rows);
        let s = (0..30).find(|&x| painted.cells(x, 1, 1) == "s").unwrap();
        assert_eq!(painted.click(s, 1), [panel_click(0, 4)]);
    }

    #[test]
    fn a_click_in_the_padding_reports_the_text_length() {
        let rows = vec![panel_row(&["hi"]), panel_row(&["longer row"])];
        let mut painted = Painted::new(&["abc"], 0, rows);
        assert_eq!(painted.click(9, 1), [panel_click(0, 2)]);
        assert_eq!(painted.click(13, 2), [panel_click(1, 9)]);
    }

    #[test]
    fn the_wheel_over_a_panel_scrolls_nothing() {
        let mut painted = Painted::new(&["abc"], 0, vec![panel_row(&["save"])]);
        for kind in [MouseEventKind::ScrollDown, MouseEventKind::ScrollUp] {
            assert_eq!(painted.mouse(kind, KeyModifiers::NONE, 5, 1), []);
        }
        // Beside the panel the wheel still scrolls the window.
        let sent = painted.mouse(MouseEventKind::ScrollDown, KeyModifiers::NONE, 20, 1);
        assert!(
            matches!(sent[..], [ClientNotification::ViewportMoved { .. }]),
            "{sent:?}"
        );
    }

    /// The render of another change can come before the answer to a turn of the
    /// wheel. It is of the place the window had, and so are the clicks on it.
    #[test]
    fn a_turn_not_yet_answered_leaves_the_text_and_its_lines_in_place() {
        let view = ViewId(1);
        let messages = vec![
            snapshot(view, &["abc", "def"]),
            ServerNotification::LayoutUpdate(Layout {
                windows: vec![window(1, view, (0, 0), (30, 4))],
                focused: view,
            }),
        ];
        let mut painted = Painted::showing(messages, (30, 5));
        painted.mouse(MouseEventKind::ScrollDown, KeyModifiers::NONE, 5, 1);
        painted.repaint();
        assert_eq!(painted.cells(4, 0, 3), "abc");
        assert_eq!(painted.click(4, 1), [text_click(1, 0)]);

        let mut answer = snapshot(view, &["abc", "def"]);
        if let ServerNotification::ViewSnapshot(answer) = &mut answer {
            answer.lines.remove(0);
            (answer.place.top_line, answer.place.report) = (1, 1);
        }
        painted.apply(vec![answer]);
        painted.repaint();
        assert_eq!(painted.cells(4, 0, 3), "def");
        assert_eq!(painted.click(4, 0), [text_click(1, 0)]);
    }

    #[test]
    fn a_click_under_a_panel_does_not_move_the_caret() {
        let rows = vec![panel_row(&["save"]), panel_row(&["quit"])];
        let mut painted = Painted::new(&["abc", "def", "ghijklm"], 0, rows);
        assert_eq!(painted.click(5, 1), [panel_click(0, 1)]);
        // Only a plain left press means anything on a panel; no other reaches
        // the text either.
        let left = MouseEventKind::Down(MouseButton::Left);
        for modifiers in [
            KeyModifiers::CONTROL,
            KeyModifiers::ALT,
            KeyModifiers::SHIFT,
        ] {
            assert_eq!(painted.mouse(left, modifiers, 5, 1), [], "{modifiers:?}");
        }
        for button in [MouseButton::Right, MouseButton::Middle] {
            let press = MouseEventKind::Down(button);
            assert_eq!(painted.mouse(press, KeyModifiers::NONE, 5, 1), []);
        }
        assert_eq!(painted.click(9, 2), [text_click(2, 5)]);
    }

    #[test]
    fn a_panel_row_with_an_escape_and_a_newline_stays_on_one_row() {
        let rows = vec![panel_row(&["a\nb\u{1b}[2J"]), panel_row(&["next"])];
        let mut painted = Painted::new(&["abc"], 0, rows);
        assert_eq!(painted.cells(4, 1, 8), "a b^[[2J");
        assert_eq!(painted.cells(4, 2, 8), "next    ");
        // The column counts the row's own characters: the escape is one,
        // painted as two cells.
        for (cell, col) in [(2, 2), (3, 3), (4, 3), (5, 4)] {
            assert_eq!(
                painted.click(4 + cell, 1),
                [panel_click(0, col)],
                "cell {cell}"
            );
        }
    }

    #[test]
    fn a_panel_cut_short_reports_only_the_rows_it_shows() {
        let rows = (0..8).map(|n| panel_row(&[&format!("r{n}")])).collect();
        // Anchored on the window's last row, the panel opens upward into the
        // three rows above it.
        let mut painted = Painted::new(&["a", "b", "c", "d"], 3, rows);
        assert_eq!(painted.cells(4, 0, 2), "r0");
        assert_eq!(painted.cells(4, 2, 2), "r2");
        for row in 0..3u16 {
            assert_eq!(painted.click(4, row), [panel_click(row.into(), 0)]);
        }
        assert_eq!(painted.click(4, 3), [text_click(3, 0)]);
    }

    #[test]
    fn a_closed_panel_gives_its_cells_back() {
        let mut painted = Painted::new(&["abc", "def"], 0, vec![panel_row(&["save"])]);
        painted.apply(vec![ServerNotification::PanelClose { view: ViewId(1) }]);
        painted.repaint();
        assert_eq!(painted.display.panel(ViewId(1)), None);
        assert_eq!(painted.click(5, 1), [text_click(1, 1)]);
    }

    #[test]
    fn a_click_names_the_panel_that_was_painted_not_its_replacement() {
        let mut painted = Painted::new(&["abc"], 0, vec![panel_row(&["save"])]);
        painted.apply(vec![panel_update(
            ViewId(1),
            8,
            0,
            vec![panel_row(&["quit"])],
        )]);
        // `panel_click` carries serial 7, which the server no longer accepts.
        assert_eq!(painted.click(4, 1), [panel_click(0, 0)]);
    }

    #[test]
    fn a_panel_in_an_unfocused_window_paints_and_answers_there() {
        let (focused, other) = (ViewId(1), ViewId(2));
        let messages = vec![
            ServerNotification::LayoutUpdate(Layout {
                windows: vec![
                    window(1, focused, (0, 0), (20, 5)),
                    window(2, other, (20, 5), (20, 5)),
                ],
                focused,
            }),
            snapshot(focused, &["one", "two"]),
            snapshot(other, &["three", "four", "five"]),
            panel_update(
                other,
                7,
                1,
                vec![panel_row(&["save"]), panel_row(&["quit"])],
            ),
        ];
        let mut painted = Painted::showing(messages, (40, 11));
        // The window starts at cell 20,5 and its gutter is 4 cells; line 1
        // is on its second row, so the panel begins on its third.
        assert_eq!(
            painted.display.panel(other).unwrap().rect,
            Rect::new(24, 7, 4, 2)
        );
        assert_eq!(painted.display.panel(focused), None);
        assert_eq!(painted.cells(24, 7, 4), "save");
        assert_eq!(painted.cells(24, 8, 4), "quit");
        assert_eq!(painted.click(26, 8), [panel_click_in(other, 1, 2)]);
        // The same cells of the focused window are its text's.
        assert_eq!(painted.click(6, 2), [text_click(2, 0)]);
    }

    #[test]
    fn the_gallery_panel_covers_the_text_below_its_word() {
        let (columns, rows) = gallery::SIZE;
        let size = (columns as u16, rows as u16 + 1);
        let painted = Painted::showing(gallery::numbered_messages(), size);
        let rect = painted.display.panel(gallery::VIEW).unwrap().rect;
        // The gutter's 4 cells, then column 25; on the rows below line 2.
        assert_eq!(rect, Rect::new(29, 3, 43, 4));
        assert_eq!(painted.cells(29, 2, 4), "word");
        assert_eq!(painted.cells(22, 3, 20), "vered c<cr>  A key a");
        assert_eq!(
            painted.cells(29, 5, 43).trim_end(),
            "<esc> An escape ^[[2J and a newline"
        );
        // The theme's selected row, to the panel's right edge. It starts after
        // the wide key, whose trailing cells ratatui keeps no style for.
        let selected = ratatui::style::Color::Rgb(0x61, 0xaf, 0xef);
        for x in rect.left() + 4..rect.right() {
            let cell = &painted.terminal.backend().buffer()[(x, 4)];
            assert_eq!(cell.bg, selected, "column {x}");
        }
        assert_eq!(painted.cells(4, 7, 25), "This line is not covered.");
    }

    /// The gallery with line numbers in a terminal `columns` wide.
    fn painted_gallery(columns: u16) -> Painted {
        let rows = gallery::SIZE.1 as u16 + 1;
        Painted::showing(gallery::numbered_messages(), (columns, rows))
    }

    #[test]
    fn the_gallery_has_signs_and_no_line_numbers() {
        let (columns, rows) = gallery::SIZE;
        let size = (columns as u16, rows as u16 + 1);
        let painted = Painted::showing(gallery::messages(), size);
        assert_eq!(painted.cells(0, 0, 5), " The ");
        assert_eq!(painted.cells(0, 8, 5), "-A re");
        assert_eq!(painted.cells(0, 9, 5), "+An a");
        assert_eq!(painted.cells(0, 11, 5), "~The ");
        // The text, its fill and the panel start after that one cell.
        let buffer = painted.terminal.backend().buffer();
        assert_eq!(buffer[(0, 10)].bg, ratatui::style::Color::Reset);
        assert_eq!(buffer[(1, 10)].bg, color(0x3b3727));
        let rect = painted.display.panel(gallery::VIEW).unwrap().rect;
        assert_eq!(rect, Rect::new(26, 3, 43, 4));
    }

    #[test]
    fn an_unnumbered_buffer_marks_no_row_past_its_end() {
        let mut painted = Painted::new(&["one", "two"], 0, vec![]);
        assert_eq!(painted.cells(0, 2, 5), "~    ");
        painted.apply(vec![
            ServerNotification::ViewInfo(iota_protocol::ViewInfo {
                view: ViewId(1),
                path: None,
                name: None,
                hints: vec![iota_protocol::ViewHint::NoLineNumbers],
            }),
            ServerNotification::ViewDelta(ViewDelta {
                view: ViewId(1),
                version: 1,
                place: Place::default(),
                truncate: None,
                lines: vec![LineUpdate {
                    line: 1,
                    spans: vec![span("two")],
                    hints: vec![iota_protocol::LineHint::Sign(span("+"))],
                }],
                cursors: vec![],
            }),
        ]);
        painted.repaint();
        assert_eq!(painted.cells(0, 0, 5), " one ");
        assert_eq!(painted.cells(0, 1, 5), "+two ");
        assert_eq!(painted.cells(0, 2, 5), "     ");
    }

    /// A change to the gallery's lines and its caret's line and column.
    fn gallery_delta(lines: Vec<LineUpdate>, caret: Option<(u64, u64)>) -> ServerNotification {
        let cursor = |(line, column)| iota_protocol::CursorMarker {
            line,
            column,
            primary: true,
        };
        ServerNotification::ViewDelta(ViewDelta {
            view: gallery::VIEW,
            version: 1,
            place: Place::default(),
            truncate: None,
            lines,
            cursors: caret.map(cursor).into_iter().collect(),
        })
    }

    fn color(hex: u32) -> ratatui::style::Color {
        let [_, r, g, b] = hex.to_be_bytes();
        ratatui::style::Color::Rgb(r, g, b)
    }

    #[test]
    fn a_filled_line_is_covered_from_the_gutter_to_the_right_edge() {
        let (removed, added, changed) = (color(0x43292e), color(0x2c3b2e), color(0x3b3727));
        let (removed_word, added_word) = (color(0x7a3b43), color(0x47694b));
        let none = ratatui::style::Color::Reset;
        let check = |painted: &Painted, columns: u16, scrolled: u16| {
            let buffer = painted.terminal.backend().buffer();
            for (y, fill, word, at) in [
                (8, removed, removed_word, 26..29),
                (9, added, added_word, 25..28),
                (10, changed, changed, 0..0),
            ] {
                // The digits; the cell after them is the sign's.
                for x in 0..3 {
                    assert_eq!(buffer[(x, y)].bg, none, "cell {x},{y}");
                }
                for x in 4..columns {
                    let bg = if at.contains(&(x - 4 + scrolled)) {
                        word
                    } else {
                        fill
                    };
                    assert_eq!(buffer[(x, y)].bg, bg, "cell {x},{y}");
                }
            }
            // A line without a sign fills none of the gutter, and a sign
            // without a fill none of the text.
            assert_eq!(buffer[(3, 10)].bg, none);
            assert_eq!(buffer[(4, 11)].bg, none);
        };
        check(&painted_gallery(80), 80, 0);

        // 36 cells of text, and a caret past them.
        let mut narrow = painted_gallery(40);
        narrow.apply(vec![gallery_delta(vec![], Some((8, 40)))]);
        narrow.repaint();
        assert_eq!(narrow.display.left_col(gallery::VIEW), 22);
        check(&narrow, 40, 22);
    }

    #[test]
    fn a_sign_is_one_cell_beside_the_text() {
        let mut painted = painted_gallery(80);
        assert_eq!(painted.cells(0, 8, 5), "  9-A");
        assert_eq!(painted.cells(0, 9, 5), " 10+A");
        assert_eq!(painted.cells(0, 11, 5), " 12~T");
        let sign = &painted.terminal.backend().buffer()[(3, 11)];
        assert_eq!((sign.fg, sign.bg), (color(0xe5c07b), color(0x3b3727)));

        // What a sign's text may do to the terminal, and what fits no cell.
        for (text, shown) in [
            ("\u{1b}[", "^"),
            ("\n", " "),
            ("\t", " "),
            ("", " "),
            ("漢", " "),
            ("e\u{301}x", "e\u{301}"),
        ] {
            let line = LineUpdate {
                line: 0,
                spans: vec![span("text")],
                hints: vec![iota_protocol::LineHint::Sign(span(text))],
            };
            painted.apply(vec![gallery_delta(vec![line], None)]);
            painted.repaint();
            assert_eq!(
                painted.cells(0, 0, 8),
                format!("  1{shown}text"),
                "{text:?}"
            );
        }
    }

    #[test]
    fn catching_up_applies_every_window_s_render_of_one_input() {
        let (mut client, server) = connected();
        server.send(render_of(ViewId(1), "left")).unwrap();
        server.send(render_of(ViewId(2), "right")).unwrap();
        catch_up(&mut client).unwrap();
        assert_eq!(client.view(ViewId(2)).unwrap().line_text(0), "right");
    }

    #[test]
    fn leaving_while_the_server_still_runs_is_an_error() {
        let (mut client, server) = connected();
        drop(server);
        assert!(client.drain().is_err());
        assert!(ended(&client).is_err());
    }

    #[test]
    fn a_shutdown_ends_the_session_cleanly() {
        let (mut client, server) = connected();
        server
            .send(FromServer::Notification(ServerNotification::Shutdown))
            .unwrap();
        drop(server);
        // The hang-up behind the goodbye is not an error.
        assert!(client.drain().is_err());
        assert!(ended(&client).is_ok());
    }

    #[test]
    fn an_unchanged_client_is_not_painted_again() {
        let (mut client, server) = connected();
        let mut terminal = Terminal::new(TestBackend::new(20, 3)).unwrap();
        let mut display = Display::new(8);
        let mut painted = None;
        let mut frames_after = |client: &Client, painted: &mut Option<u64>| {
            paint(&mut terminal, client, &mut display, painted).unwrap();
            terminal.get_frame().count()
        };
        assert_eq!(frames_after(&client, &mut painted), 1);
        client.drain().unwrap();
        assert_eq!(frames_after(&client, &mut painted), 1, "idle");

        server
            .send(FromServer::Notification(ServerNotification::MessageArea {
                text: "saved".to_owned(),
            }))
            .unwrap();
        client.drain().unwrap();
        assert_eq!(frames_after(&client, &mut painted), 2, "a drained update");
        client.clear_message();
        assert_eq!(
            frames_after(&client, &mut painted),
            3,
            "a message timing out"
        );
        painted = None;
        assert_eq!(frames_after(&client, &mut painted), 4, "a forced repaint");
    }

    #[cfg(unix)]
    #[test]
    fn termination_signals_raise_the_flag_and_are_given_back_after() {
        fn handler(signal: libc::c_int) -> libc::sighandler_t {
            // SAFETY: a null new action only reads the current one into a
            // zeroed, writable `sigaction`.
            unsafe {
                let mut current: libc::sigaction = std::mem::zeroed();
                assert_eq!(libc::sigaction(signal, std::ptr::null(), &mut current), 0);
                current.sa_sigaction
            }
        }
        let hang_up = handler(libc::SIGHUP);
        for signal in [libc::SIGTERM, libc::SIGINT] {
            let before = handler(signal);
            let caught = signal::catch_termination().unwrap();
            assert!(!signal::terminate_requested());
            assert_eq!(handler(libc::SIGHUP), hang_up, "a hang-up ends the process");
            // SAFETY: `raise` has no preconditions; the handler just installed
            // takes the signal.
            assert_eq!(unsafe { libc::raise(signal) }, 0);
            assert!(signal::terminate_requested(), "signal {signal}");
            drop(caught);
            assert_eq!(handler(signal), before, "signal {signal}");
        }
    }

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
