//! `iota-tui`: the interactive terminal client (design in `docs/tui.org`). It
//! renders the client-side read model and forwards raw key events; the server
//! implements all editor semantics.
//!
//! This crate depends only on `iota-client` and `iota-protocol` (plus
//! ratatui/crossterm), never on `iota-core`. The root binary hands us a
//! connected [`Client`], to a server in-process or over a socket.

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
use crossterm::style::Print;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use iota_client::layout::Geometry;
use iota_client::{Client, ClientError};
use iota_protocol::{CursorStyle, ViewId};
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::Position;

pub use render::Display;

/// How long to wait for input before draining async server pushes and repainting.
const POLL: Duration = Duration::from_millis(100);

/// How long the loop waits right after an input instead. The server renders
/// each window showing an edited buffer in turn, so the last of them arrives
/// just after the one the input blocked for; a full [`POLL`] would leave that
/// window a keystroke behind for that long.
const SETTLE: Duration = Duration::from_millis(2);

/// How long a non-empty `client.message()` stays on screen before the event
/// loop clears it itself. A message is transient chrome, not a standing
/// status.
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(5);

/// How many answers of the server's a window waits for before it is painted
/// where it is. One or two settle it; a server that has something else to say
/// each time, as while another client types, is not to hold up the screen.
const SETTLE_ROUNDS: usize = 4;

type Term = Terminal<CrosstermBackend<Stdout>>;

/// Client-local presentation knobs: set by flags and never editor state,
/// because the server should not know a terminal's tab stops.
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
/// terminal on every exit path — clean, errored, signaled, or panicking — then
/// tells the server this client is leaving. Losing the server any other way is
/// an error.
pub fn run(client: &mut Client, options: Options) -> io::Result<()> {
    // Caught before the terminal leaves cooked mode, so there is no moment at
    // which a signal's default action would strand it.
    let _caught = signal::catch_termination()?;
    let mut terminal = setup()?;
    let mut display = Display::new(options.tab_width);
    let mut last_message = String::new();
    let outcome = event_loop(&mut terminal, client, &mut display, &mut last_message);
    let restored = restore(&mut terminal);
    if let Some(text) = farewell(client, &last_message, options.tab_width) {
        let _ = writeln!(io::stderr(), "{text}");
    }
    // Best-effort: lets the server reclaim this session immediately instead
    // of waiting on socket EOF to notice the process exited.
    let _ = client.goodbye();
    // Surface the loop's error first, then any restore error.
    outcome.and(restored)
}

/// `last_message` is left holding the message the screen last showed.
fn event_loop(
    terminal: &mut Term,
    client: &mut Client,
    display: &mut Display,
    last_message: &mut String,
) -> io::Result<()> {
    // Set once per run: the handlers are `'static` closures stored inside
    // `client`, not something threaded through the loop by value.
    let overlay_dirty = Rc::new(Cell::new(false));
    install_osc52_clipboard(client, Rc::clone(&overlay_dirty));
    install_prompt(client, Rc::clone(&overlay_dirty), display.tab_width());
    // Clipboard *read* stays unregistered: OSC 52 read is widely disabled by
    // terminals, so `Client`'s decline default stands for it. The modal
    // prompt is registered above, so it does not fall through to that
    // default.

    // The server renders at a default 24-row height until told otherwise, so a
    // taller/shorter terminal is clipped or wasted from the very first paint
    // unless the real size is reported before it.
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
        if painted != Some(client.revision()) && settle_windows(client, display).is_err() {
            break;
        }
        paint(terminal, client, display, &mut painted)?;
        client.message().clone_into(last_message);

        let wait = if std::mem::take(&mut settling) {
            SETTLE
        } else {
            POLL
        };
        if event::poll(wait)? {
            settling = true;
            match event::read()? {
                Event::Key(event) => {
                    // Quit is a server command like everything else: C-q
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
                // Mirror the new size to the server so the layout windows
                // track the terminal instead of staying pinned at whatever was
                // last reported.
                Event::Resize(width, height) => {
                    // The next draw adopts the new size, and it must happen
                    // even when the terminal is too short to report one.
                    painted = None;
                    if !report_resize(client, width, height) {
                        break;
                    }
                }
                // Bracketed paste arrives as one block of text, not a replay
                // of keystrokes. It is sent as a single `TextInput` so the
                // server coalesces it into one undo unit. The `command-line`
                // state's `commit` intercept already routes it into a prompt
                // line instead of the document when relevant.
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
        // frame buffer: a clipboard write emits an invisible OSC 52 escape,
        // and the modal prompt visibly draws on the last row. Either leaves
        // the backend's diffed buffer unaware of what's actually on screen, so
        // force a full repaint. The draw at the top of the next iteration
        // paints over both.
        if overlay_dirty.take() {
            terminal.clear()?;
            painted = None;
        }

        apply_cursor_style(terminal, client, &mut applied_cursor_style)?;

        // A message is transient chrome; clear it once it's shown past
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

/// Fit every window to the text it is about to show (docs/display.org), so that
/// what is painted, clicked and scrolled is at one position. When that is news
/// to the server, wait for the lines around it. The report after the last round
/// is not waited for: its answer comes in with the next messages and settles
/// the window then.
fn settle_windows(client: &mut Client, display: &Display) -> Result<(), ClientError> {
    let windows = client.layout().map(|layout| layout.windows.clone());
    for window in windows.into_iter().flatten() {
        let mut rounds = 0;
        while settle(client, display, window.view)? && rounds < SETTLE_ROUNDS {
            catch_up(client)?;
            rounds += 1;
        }
    }
    Ok(())
}

/// [`Client::settle`] for the window showing `view`.
///
/// In a view that wraps, a move to a line with a wider or narrower gutter
/// changes where the text breaks. Such a move is always reported, so the window
/// is settled once more, with the gutter of its new place. That is the last
/// time: a wider gutter means more rows and leads no less far down, and a window
/// that moves up goes to the caret's line at any width.
fn settle(client: &Client, display: &Display, view: ViewId) -> Result<bool, ClientError> {
    lay_out(client, display, view, |g| client.settle(view, g)).unwrap_or(Ok(false))
}

/// Do `act` with what the window showing `view` looks like laid out where it
/// is; nothing for a view that was never rendered.
fn lay_out<R>(
    client: &Client,
    display: &Display,
    view: ViewId,
    act: impl FnOnce(&Geometry) -> R,
) -> Option<R> {
    let size = client
        .layout()
        .map_or_else(Default::default, |layout| mouse::text_size(layout, view));
    let state = client.view(view)?;
    let first = client.top_row(view).line;
    Some(render::lay_out(view, state, first, size, display, act))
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

/// The result of leaving the event loop. The loop also breaks off on a failed
/// send or receive, and only the server's `Shutdown` clears `is_running`, so a
/// client still running has lost its server.
fn ended(client: &Client) -> io::Result<()> {
    if client.is_running() {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "lost the connection to the server",
        ));
    }
    Ok(())
}

/// What the server said as it ended the session, such as how much unsaved text it
/// kept, for the terminal the user is back in: the screen was gone before it
/// could be painted. `shown` is the message that was painted last.
fn farewell(client: &Client, shown: &str, tab_width: u16) -> Option<String> {
    let text = client.message();
    let unseen = !client.is_running() && !text.is_empty() && text != shown;
    unseen.then(|| width::painted_line(text, tab_width))
}

/// Forward the client's drawable area and block for the resulting render.
/// `height` drops one row for the status line, which is client chrome that
/// the server never lays buffer text into. Guarded at `height >= 2` so a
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
    // Hover routing. The window *under the pointer*, else — no layout cached
    // yet, or the pointer outside every window — the focused view.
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
        if let Some(view) = hovered {
            let turn = |g: &Geometry| client.wheel(view, rows, g);
            if lay_out(client, display, view, turn).unwrap_or(Ok(false))? {
                catch_up(client)?;
            }
        }
    } else if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
        // Click-to-caret, left press only — every other button/kind is
        // client-dropped. Ignored (no send, no tick) when the pointer is
        // outside every window, or the clicked window's view has no cached
        // state yet. Resolved to owned (view, line, col) before sending, so no
        // cached-state borrow outlives the lookup into the
        // `client.click`/`catch_up` calls below.
        let split = client
            .layout()
            .is_some_and(|layout| layout.windows.len() >= 2);
        let click = window.and_then(|window| {
            let view_state = client.view(window.view)?;
            let size = mouse::text_area(&window, split).as_size();
            let rows = render::shown_rows(client, window.view, view_state, size, display);
            mouse::click_position(
                &window,
                split,
                view_state,
                &rows,
                mouse.column,
                mouse.row,
                display,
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

/// Register the OSC 52 clipboard-write handler. The write goes straight to
/// the process's own stdout — not the ratatui backend's buffered writer —
/// since it must reach the terminal immediately as a control sequence, not
/// wait for the next diffed frame.
fn install_osc52_clipboard(client: &mut Client, dirty: Rc<Cell<bool>>) {
    client.on_clipboard_write(move |_register, text| {
        let mut stdout = io::stdout();
        let _ = stdout.write_all(osc52::clipboard_write_sequence(text).as_bytes());
        let _ = stdout.flush();
        dirty.set(true);
    });
}

/// Apply the focused view's cached [`CursorStyle`] via crossterm, re-issuing
/// the escape only when the style actually changed.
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
/// the terminal before the default hook prints the message. Otherwise a panic
/// would leave the user's terminal unusable.
fn setup() -> io::Result<Term> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // EnableMouseCapture turns on wheel reporting; EnableBracketedPaste makes
    // a terminal paste arrive as one `Event::Paste` instead of a replayed
    // keystroke burst. Both must be undone on every exit path or the shell
    // inherits a terminal still sending these escape sequences.
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste,
        Print(key::ALT_SENDS_ESCAPE)
    )?;

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            SetCursorStyle::DefaultUserShape,
            Print(key::RESTORE_ALT),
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
    // Restore the terminal's own cursor shape alongside the rest of the
    // teardown. Otherwise a session left in `bar` (e.g. mid-insert) would
    // leak that shape into the shell prompt after exit. Mouse capture and
    // bracketed paste are undone here too, as in the panic-hook path.
    execute!(
        terminal.backend_mut(),
        SetCursorStyle::DefaultUserShape,
        Print(key::RESTORE_ALT),
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()
}

/// Register the modal-prompt handler: answers `ServerRequest::Prompt` by
/// running the blocking `prompt::modal_prompt` loop, which draws on the
/// terminal's last row directly (bypassing ratatui, like the OSC 52 write
/// above), so its completion also marks `dirty` for the same forced repaint.
/// An I/O failure reading the next event is treated as a canceled prompt,
/// because after a failed terminal read there is nothing reliable to keep
/// waiting for.
fn install_prompt(client: &mut Client, dirty: Rc<Cell<bool>>, tab_width: u16) {
    client.on_prompt(move |message, default| {
        let answer = prompt::modal_prompt(message, default, tab_width).unwrap_or(None);
        dirty.set(true);
        answer
    });
}

/// Normalize a bracketed paste's newlines to `\n`: terminals commonly deliver
/// `\r\n` for real line breaks, and a bare `\r` for `Enter` keystrokes
/// captured inside the paste. The server's line model expects neither.
fn normalize_paste(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Tracks how long the current non-empty `client.message()` has been showing,
/// so the event loop can clear it once `MESSAGE_TIMEOUT` elapses.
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
    use iota_client::gutter::gutter_cells;
    use iota_client::layout::RowRef;
    use iota_client::{ViewState, gallery};
    use iota_protocol::{
        ClientNotification, FromClient, FromServer, HelloResult, KeyCode, KeyEvent, Layout,
        LineUpdate, Modifiers, MouseKind, PROTOCOL_VERSION, Panel, PanelAnchor, PanelRow, Place,
        RequestId, ServerNotification, ServerResponse, ServerTransport, StyleId, StyledSpan,
        ViewDelta, ViewHint, ViewSnapshot, Window, WindowId, in_process,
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
            place: Place {
                lines: texts.len() as u64,
                ..Place::default()
            },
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
            self.answered(|client, display| settle_windows(client, display).unwrap());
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
            self.answered(|client, display| forward_mouse(client, display, event).unwrap())
        }

        /// Do `act` and return what it sent. Every message is answered by one
        /// render, so a wrong one fails the test instead of leaving it waiting.
        /// A layout report is granted; the answer to anything else is a render
        /// from before the server knew of it.
        fn answered(&mut self, act: impl FnOnce(&mut Client, &Display)) -> Vec<ClientNotification> {
            let shown = self.client.layout().into_iter().flat_map(|l| &l.windows);
            let states: Vec<_> = shown
                .filter_map(|w| Some((w.view, self.client.view(w.view)?.clone())))
                .collect();
            let state_of = |view| &states.iter().find(|(id, _)| *id == view).unwrap().1;
            let server = &self.server;
            std::thread::scope(|scope| {
                let answering = scope.spawn(move || {
                    let mut sent = Vec::new();
                    loop {
                        let notification = match server.recv().unwrap() {
                            FromClient::Notification(ClientNotification::Goodbye) => break sent,
                            FromClient::Notification(notification) => notification,
                            other => panic!("unexpected {other:?}"),
                        };
                        let answer = match notification {
                            ClientNotification::ViewportMoved {
                                view,
                                serial,
                                first_line,
                                by_user: false,
                                ..
                            } => granted(view, state_of(view), first_line, serial),
                            _ => nothing_changed(state_of(ViewId(1))),
                        };
                        sent.push(notification);
                        server.send(answer).unwrap();
                    }
                });
                act(&mut self.client, &self.display);
                self.client.goodbye().unwrap();
                answering.join().unwrap()
            })
        }

        fn click(&mut self, column: u16, row: u16) -> Vec<ClientNotification> {
            let left = MouseEventKind::Down(MouseButton::Left);
            self.mouse(left, KeyModifiers::NONE, column, row)
        }
    }

    /// A render that leaves what the client shows of `state` as it was.
    fn nothing_changed(state: &ViewState) -> FromServer {
        FromServer::Notification(ServerNotification::ViewDelta(ViewDelta {
            view: ViewId(1),
            version: 1,
            place: Place {
                lines: state.place.lines,
                ..Place::default()
            },
            lines: vec![],
            cursors: vec![],
        }))
    }

    /// The answer to a layout report the server goes along with.
    fn granted(view: ViewId, state: &ViewState, top_line: u64, report: u64) -> FromServer {
        FromServer::Notification(ServerNotification::ViewDelta(ViewDelta {
            view,
            version: state.version,
            place: Place {
                top_line,
                report,
                ..state.place
            },
            lines: vec![],
            cursors: state.cursors.clone(),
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
    fn the_gallery_has_words_that_are_dim_reversed_or_both() {
        use ratatui::style::Modifier;
        let painted = painted_gallery(80);
        let buffer = painted.terminal.backend().buffer();
        let words = painted.cells(4, 7, 76);
        for (word, modifier) in [
            ("covered", Modifier::empty()),
            ("dim", Modifier::DIM),
            ("reversed", Modifier::REVERSED),
            ("both", Modifier::DIM | Modifier::REVERSED),
        ] {
            let x = 4 + words.find(word).unwrap() as u16;
            for x in x..x + word.len() as u16 {
                assert_eq!(buffer[(x, 7)].modifier, modifier, "{word}, column {x}");
            }
        }
    }

    #[test]
    fn the_galleries_cell_grid_starts_at_the_windows_edge() {
        use ratatui::style::{Color, Modifier};
        let size = (gallery::SIZE.0 as u16, gallery::SIZE.1 as u16 + 1);
        let mut painted = Painted::showing(gallery::grid_messages(), size);
        // The box is closed at one column, whatever is in it.
        for y in 0..4 {
            let sides: Vec<String> = [0, 16, 24].map(|x| painted.cells(x, y, 1)).into();
            let expected = match y {
                0 => ["┌", "┬", "┐"],
                3 => ["└", "┴", "┘"],
                _ => ["│", "│", "│"],
            };
            assert_eq!(sides, expected, "row {y}");
        }
        let caret = painted.terminal.get_cursor_position().unwrap();
        assert_eq!(caret, (6, 1).into());
        assert_eq!(painted.click(6, 1), [text_click(1, 5)]);
        let buffer = painted.terminal.backend().buffer();
        // Without line numbers nothing marks the rows below the text.
        assert_eq!(painted.cells(0, 5, 3), "   ");
        // The fill covers the row from edge to edge, and the word on it has its
        // color where the row's other text has the background's.
        for x in 0..size.0 {
            let cell = &buffer[(x, 4)];
            assert!(cell.modifier.contains(Modifier::REVERSED), "column {x}");
            let on_word = (24..29).contains(&x);
            let text = if on_word {
                color(0xa02020)
            } else {
                Color::Reset
            };
            assert_eq!((cell.fg, cell.bg), (Color::Reset, text), "column {x}");
        }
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
                place: Place {
                    lines: 2,
                    ..Place::default()
                },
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
            place: gallery::PLACE,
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

    // ── Wrapped lines (docs/display.org) ─────────────────────────────────

    /// The gallery without its panel in a window of `columns` by `rows`, with a
    /// row for the status below it.
    fn wrapped_gallery(columns: u16, rows: u16) -> Painted {
        let mut messages = gallery::messages();
        messages.push(ServerNotification::PanelClose {
            view: gallery::VIEW,
        });
        in_window(messages, columns, rows)
    }

    fn in_window(mut messages: Vec<ServerNotification>, columns: u16, rows: u16) -> Painted {
        let size = (columns.into(), rows.into());
        messages.push(ServerNotification::LayoutUpdate(Layout {
            windows: vec![window(1, gallery::VIEW, (0, 0), size)],
            focused: gallery::VIEW,
        }));
        Painted::showing(messages, (columns, rows + 1))
    }

    /// A window that wraps `lines`, beside a one-cell gutter, with the caret at
    /// the line and column `caret`.
    fn wrapped(lines: &[&str], caret: (u64, u64), columns: u16, rows: u16) -> Painted {
        let view = gallery::VIEW;
        let hints = vec![ViewHint::Wrap, ViewHint::NoLineNumbers];
        let mut caret = delta_of(caret_at(caret));
        caret.place.lines = lines.len() as u64;
        let caret = ServerNotification::ViewDelta(caret);
        let messages = vec![info(view, hints), snapshot(view, lines), caret];
        in_window(messages, columns, rows)
    }

    fn info(view: ViewId, hints: Vec<ViewHint>) -> ServerNotification {
        ServerNotification::ViewInfo(iota_protocol::ViewInfo {
            view,
            path: None,
            name: None,
            hints,
        })
    }

    fn caret_at(caret: (u64, u64)) -> ServerNotification {
        gallery_delta(vec![], Some(caret))
    }

    /// The rows of `line` in `width` cells, as the shared module breaks it, each
    /// filled up with blanks.
    fn broken(line: &str, width: u16) -> Vec<String> {
        let starts = iota_client::wrap::break_rows(&width::cells(line, 8), width);
        let ends = starts.iter().skip(1).copied().chain([line.len()]);
        let cells = usize::from(width);
        starts
            .iter()
            .zip(ends)
            .map(|(&start, end)| {
                let row: String = line[start..end].chars().take(cells).collect();
                format!("{row:<cells$}")
            })
            .collect()
    }

    impl Painted {
        /// The text of screen rows `rows`, beside a one-cell gutter.
        fn texts(&self, rows: std::ops::Range<u16>) -> Vec<String> {
            let width = self.terminal.backend().buffer().area.width - 1;
            rows.map(|y| self.cells(1, y, width)).collect()
        }

        fn caret(&mut self) -> (u16, u16) {
            let at = self.terminal.get_cursor_position().unwrap();
            (at.x, at.y)
        }
    }

    #[test]
    fn a_wrapped_line_takes_the_rows_it_breaks_into() {
        let gallery = wrapped_gallery(20, 5);
        let line = gallery.client.view(gallery::VIEW).unwrap().line_text(2);
        let rows = broken(&line, 19);
        assert_eq!(rows.len(), 4);
        assert_eq!(gallery.texts(0..1), broken("The display gallery", 19));
        assert_eq!(gallery.texts(1..2), broken("", 19));
        assert_eq!(gallery.texts(2..5), rows[..3]);

        // Lines and rows past the window's height are not painted over the
        // status row.
        assert_eq!(gallery.texts(5..6), [" ".repeat(19)]);
    }

    #[test]
    fn a_caret_behind_the_blank_a_wrapped_row_breaks_at_is_in_the_last_cell() {
        // Ten cells of text: the first blank hangs from the full row.
        let line = "abcdefghij klm";
        for (column, cell) in [
            (9, (10, 0)),
            (10, (10, 0)),
            (11, (1, 1)),
            (13, (3, 1)),
            (14, (4, 1)),
        ] {
            let mut painted = wrapped(&[line], (0, column), 11, 3);
            assert_eq!(painted.caret(), cell, "column {column}");
        }
        for (line, column) in [("abcdefghij", 10), ("abcdefghij  ", 12)] {
            let mut painted = wrapped(&[line, "below"], (0, column), 11, 3);
            assert_eq!(painted.caret(), (10, 0), "{line:?}");
            assert_eq!(painted.cells(1, 1, 5), "below", "{line:?}");
        }
    }

    #[test]
    fn a_click_on_a_wrapped_row_reaches_its_character() {
        let mut painted = wrapped(&["hello brave new world", "next"], (0, 0), 11, 5);
        assert_eq!(painted.cells(1, 1, 10), "brave new ");
        assert_eq!(painted.click(1, 0), [text_click(0, 0)]);
        assert_eq!(painted.click(3, 1), [text_click(0, 8)]);
        assert_eq!(painted.click(2, 2), [text_click(0, 17)]);
        // Right of the first row is the blank it ends in, right of the last one
        // the end of the line, and the gutter the start of the row beside it.
        assert_eq!(painted.click(9, 0), [text_click(0, 5)]);
        assert_eq!(painted.click(9, 2), [text_click(0, 21)]);
        assert_eq!(painted.click(0, 1), [text_click(0, 6)]);
        assert_eq!(painted.click(2, 3), [text_click(1, 1)]);
        assert_eq!(painted.click(2, 4), [text_click(2, 0)]);
    }

    #[test]
    fn a_fill_covers_every_row_of_a_wrapped_line_and_its_sign_only_the_first() {
        let mut painted = wrapped_gallery(20, 9);
        // The added line, on top.
        let caret = Some((10, 0));
        painted.apply(vec![ServerNotification::ViewDelta(ViewDelta {
            place: Place {
                top_line: 9,
                placement: 1,
                following: false,
                report: 1,
                ..gallery::PLACE
            },
            ..delta_of(gallery_delta(vec![], caret))
        })]);
        painted.repaint();
        let none = ratatui::style::Color::Reset;
        let (added, changed) = (color(0x2c3b2e), color(0x3b3727));
        let line = painted.client.view(gallery::VIEW).unwrap().line_text(9);
        let rows = broken(&line, 19);
        assert_eq!(rows.len(), 3);
        assert_eq!(painted.texts(0..3), rows);
        let word = painted.cells(1, 1, 19).find("new").unwrap() as u16 + 1;
        let buffer = painted.terminal.backend().buffer();
        for (y, fill) in [(0, added), (1, added), (2, added), (3, changed)] {
            for x in 1..20 {
                let bg = if y == 1 && (word..word + 3).contains(&x) {
                    color(0x47694b)
                } else {
                    fill
                };
                assert_eq!(buffer[(x, y)].bg, bg, "cell {x},{y}");
            }
        }
        // The sign has a background of its own.
        assert_eq!(painted.cells(0, 0, 1), "+");
        for y in 1..4 {
            let cell = &buffer[(0, y)];
            assert_eq!((cell.symbol(), cell.bg), (" ", none), "row {y}");
        }
    }

    #[test]
    fn only_the_first_row_of_a_wrapped_line_has_its_number() {
        let view = gallery::VIEW;
        let messages = vec![
            info(view, vec![ViewHint::Wrap]),
            snapshot(view, &["hello brave new world", "next"]),
        ];
        let mut painted = in_window(messages, 14, 5);
        let screen = |painted: &Painted| -> Vec<String> {
            (0..5).map(|y| painted.cells(0, y, 14)).collect()
        };
        assert_eq!(
            screen(&painted),
            [
                "  1 hello     ",
                "    brave new ",
                "    world     ",
                "  2 next      ",
                "~             ",
            ]
        );
        // With its first row scrolled off, the line has none.
        painted.mouse(MouseEventKind::ScrollDown, KeyModifiers::NONE, 5, 1);
        painted.repaint();
        assert_eq!(screen(&painted)[..2], ["  2 next      ", "~             "]);
        painted.mouse(MouseEventKind::ScrollUp, KeyModifiers::NONE, 5, 1);
        painted.repaint();
        assert_eq!(screen(&painted)[0], "  1 hello     ");
        let at = |client: &Client| client.top_row(view);
        let turn = |g: &Geometry| painted.client.wheel(view, 1, g);
        lay_out(&painted.client, &painted.display, view, turn);
        assert_eq!((at(&painted.client).line, at(&painted.client).row), (0, 1));
        painted.repaint();
        assert_eq!(screen(&painted)[0], "    brave new ");
    }

    #[test]
    fn a_panel_opens_under_the_wrapped_row_of_its_word() {
        // "word" is on the second of the line's rows.
        let mut painted = in_window(gallery::messages(), 60, 9);
        let mut anchored = |col, columns: u16| {
            let mut messages = vec![window_of(columns, 9)];
            if let Some(ServerNotification::PanelUpdate(panel)) = gallery::messages().pop() {
                let anchor = PanelAnchor::Text { line: 2, col };
                messages.push(ServerNotification::PanelUpdate(Panel { anchor, ..panel }));
            }
            painted.apply(messages);
            painted.repaint();
            painted.display.panel(gallery::VIEW).unwrap().rect
        };
        assert_eq!(anchored(25, 60), Rect::new(17, 3, 43, 4));
        // "A panel opens below / this word and / covers the text / under it."
        assert_eq!(anchored(25, 20), Rect::new(0, 4, 20, 4));
        assert_eq!(anchored(34, 20), Rect::new(0, 5, 20, 4));
        assert_eq!(painted.cells(1, 4, 19).trim_end(), "covers the text");
    }

    fn window_of(columns: u16, rows: u16) -> ServerNotification {
        let size = (columns.into(), rows.into());
        ServerNotification::LayoutUpdate(Layout {
            windows: vec![window(1, gallery::VIEW, (0, 0), size)],
            focused: gallery::VIEW,
        })
    }

    fn delta_of(message: ServerNotification) -> ViewDelta {
        match message {
            ServerNotification::ViewDelta(delta) => delta,
            other => panic!("no delta: {other:?}"),
        }
    }

    /// Whatever the size, a wrapped window is painted, and a click on its text
    /// puts the caret on the row under the mouse.
    #[test]
    fn no_wrapped_window_is_too_small() {
        let lines = ["日本 a\tb\u{1b}", "", "   ", "e\u{301}\u{200b}x"];
        for columns in 1..=9u16 {
            for rows in 1..=5u16 {
                for hints in [vec![], vec![ViewHint::NoLineNumbers]] {
                    let hints = [hints, vec![ViewHint::Wrap]].concat();
                    let (view, at) = (gallery::VIEW, format!("{columns} by {rows}, {hints:?}"));
                    let mut messages = vec![info(view, hints), snapshot(view, &lines)];
                    messages.push(panel_update(view, 1, 1, vec![panel_row(&["save"])]));
                    let mut painted = in_window(messages, columns, rows);
                    for (line, text) in (0..).zip(lines) {
                        for column in 0..=text.chars().count() as u64 {
                            let mut delta = delta_of(caret_at((line, column)));
                            let place = painted.client.view(view).unwrap().place;
                            delta.place = Place {
                                following: true,
                                ..place
                            };
                            painted.apply(vec![ServerNotification::ViewDelta(delta)]);
                            painted.repaint();
                            let shown = caret_row(&painted.client, &painted.display);
                            assert!(shown.is_some(), "{at}: {line},{column}");
                        }
                    }
                    // First with the panel over some of the rows.
                    for _ in 0..2 {
                        for (x, y) in (0..rows).flat_map(|y| (0..columns).map(move |x| (x, y))) {
                            let at = format!("{at}: a click on {x},{y}");
                            assert_click_lands(&mut painted, (x, y), lines.len() as u64, &at);
                        }
                        painted.apply(vec![ServerNotification::PanelClose { view }]);
                        painted.repaint();
                    }
                }
            }
        }
    }

    /// Click on cell `(x, y)`, move the caret as the server would, and check
    /// that this is the row it is on. The text has `lines` lines.
    fn assert_click_lands(painted: &mut Painted, (x, y): (u16, u16), lines: u64, at: &str) {
        let sent = painted.click(x, y);
        let [ClientNotification::Mouse(click)] = &sent[..] else {
            assert!(
                matches!(sent[..], [ClientNotification::PanelClick { .. }]),
                "{at}: {sent:?}"
            );
            let panel = painted.display.panel(gallery::VIEW).unwrap();
            assert!(panel.rect.contains((x, y).into()), "{at}");
            return;
        };
        let state = painted.client.view(gallery::VIEW).unwrap();
        let mut delta = delta_of(caret_at((click.line, click.col.into())));
        delta.place = Place {
            following: false,
            ..state.place
        };
        if click.line >= lines {
            assert_eq!(click.col, 0, "{at}, past the end");
            return;
        }
        painted.apply(vec![ServerNotification::ViewDelta(delta)]);
        let row = caret_row(&painted.client, &painted.display);
        assert_eq!(row, Some(y.into()), "{at}: {click:?}");
    }

    /// The one position a view has is laid out for the narrower window. In the
    /// wider one its first row can be past the caret's, and which of the two is
    /// painted last must not decide whether there is a caret.
    #[test]
    fn a_caret_that_one_of_two_windows_shows_is_shown() {
        let view = gallery::VIEW;
        let line = "word ".repeat(20);
        let narrow = window(1, view, (0, 0), (11, 5));
        let wide = window(2, view, (0, 5), (26, 5));
        for windows in [vec![narrow, wide], vec![wide, narrow]] {
            let hints = vec![ViewHint::Wrap, ViewHint::NoLineNumbers];
            let messages = vec![
                info(view, hints),
                snapshot(view, &[&line]),
                ServerNotification::LayoutUpdate(Layout {
                    windows: windows.clone(),
                    focused: view,
                }),
            ];
            let mut painted = Painted::showing(messages, (26, 11));
            // To the end of the line, and back up to the narrow window's first
            // row.
            for column in [99, 60] {
                let mut delta = delta_of(caret_at((0, column)));
                delta.place = Place {
                    following: true,
                    ..painted.client.view(view).unwrap().place
                };
                painted.apply(vec![ServerNotification::ViewDelta(delta)]);
                painted.repaint();
            }
            assert_eq!(painted.caret(), (1, 0), "{windows:?}");
        }
    }

    /// The row of the focused window its caret is on.
    fn caret_row(client: &Client, display: &Display) -> Option<usize> {
        let (view, state) = client.primary_view()?;
        let layout = client.layout()?;
        let size = mouse::text_size(layout, view);
        let rows = render::shown_rows(client, view, state, size, display);
        let (line, row) = lay_out(client, display, view, |g| g.caret)??;
        rows.iter()
            .position(|shown| (shown.line, shown.row) == (line, row))
    }

    /// A window whose every report is answered with an edit from elsewhere,
    /// which takes the line it was laid out for out of its place.
    #[test]
    fn a_wrapped_window_is_painted_although_the_server_keeps_moving_it() {
        let view = gallery::VIEW;
        let long = "word ".repeat(9);
        let lines = vec![long.as_str(); 40];
        let mut painted = wrapped(&lines, (0, 0), 11, 6);
        let server = &painted.server;
        let (client, display) = (&mut painted.client, &painted.display);
        let reports = std::thread::scope(|scope| {
            let elsewhere = scope.spawn(move || {
                let mut reports = 0;
                while let FromClient::Notification(sent) = server.recv().unwrap() {
                    let ClientNotification::ViewportMoved { serial, .. } = sent else {
                        break;
                    };
                    reports += 1;
                    let ServerNotification::ViewSnapshot(mut moved) = snapshot(view, &lines) else {
                        panic!("no snapshot");
                    };
                    moved.version = 1 + serial;
                    moved.place = Place {
                        top_line: serial % 7,
                        placement: serial,
                        following: true,
                        report: serial,
                        lines: lines.len() as u64,
                    };
                    moved.cursors = delta_of(caret_at((20 + serial % 9, 3))).cursors;
                    let moved = ServerNotification::ViewSnapshot(moved);
                    server.send(FromServer::Notification(moved)).unwrap();
                }
                reports
            });
            let mut delta = delta_of(caret_at((30, 3)));
            delta.place = Place {
                following: true,
                ..client.view(view).unwrap().place
            };
            client
                .apply_message(FromServer::Notification(ServerNotification::ViewDelta(
                    delta,
                )))
                .unwrap();
            settle_windows(client, display).unwrap();
            client.goodbye().unwrap();
            elsewhere.join().unwrap()
        });
        assert_eq!(reports, SETTLE_ROUNDS + 1);
        // Its caret is in sight nevertheless, and the last answer is settled
        // like any message.
        assert!(caret_row(client, display).is_some());
        let before = client.revision();
        client.drain().unwrap();
        assert_ne!(client.revision(), before);
    }

    /// This client and a server, in one process.
    struct Live {
        client: Client,
        display: Display,
        terminal: Terminal<TestBackend>,
        server: std::thread::JoinHandle<()>,
    }

    impl Live {
        /// A window of `columns` by `rows` on `text`, a Lua expression, with
        /// `config` run first.
        fn new(config: &str, text: &str, (columns, rows): (u16, u16)) -> Self {
            let (client_t, server_t) = in_process();
            let config = format!(
                r#"{config}
                   iota.command.define("fill", function(ctx)
                     ctx.view:buffer():insert(0, {text})
                     ctx.view:set_selections({{ {{ anchor = 0, head = 0 }} }})
                   end)
                   iota.command.define("wrap", function(ctx)
                     iota.settings.set("display.wrap", true)
                   end)
                   iota.command.define("tell-viewport", function(ctx)
                     local v = ctx.view:viewport()
                     iota.message(("%d %d"):format(v.top_line, v.height))
                   end)"#
            );
            let server = std::thread::spawn(move || {
                let server = iota_server::Server::new().unwrap();
                server.load_config(&config).unwrap();
                server.run(server_t).unwrap();
            });
            let mut live = Live {
                client: Client::connect(client_t, "test").unwrap(),
                display: Display::new(8),
                terminal: Terminal::new(TestBackend::new(columns, rows + 1)).unwrap(),
                server,
            };
            live.resize(columns, rows);
            live.run("fill");
            live
        }

        /// What the event loop does before it waits for the next event.
        fn paint(&mut self) {
            self.client.drain().unwrap();
            settle_windows(&mut self.client, &self.display).unwrap();
            paint(
                &mut self.terminal,
                &self.client,
                &mut self.display,
                &mut None,
            )
            .unwrap();
        }

        fn resize(&mut self, columns: u16, rows: u16) {
            self.terminal.backend_mut().resize(columns, rows + 1);
            assert!(report_resize(&mut self.client, columns, rows + 1));
            self.paint();
        }

        fn press(&mut self, code: KeyCode) {
            self.key(KeyEvent::new(code, Modifiers::NONE));
        }

        fn key(&mut self, key: KeyEvent) {
            self.client.send_key(key).unwrap();
            catch_up(&mut self.client).unwrap();
            self.paint();
        }

        fn run(&mut self, command: &str) {
            self.client.execute_command(command, vec![]).unwrap();
            catch_up(&mut self.client).unwrap();
            self.paint();
        }

        fn wheel(&mut self, kind: MouseEventKind) {
            let event = MouseEvent {
                kind,
                column: 5,
                row: 0,
                modifiers: KeyModifiers::NONE,
            };
            forward_mouse(&mut self.client, &self.display, event).unwrap();
            self.paint();
        }

        /// What each row of the window shows.
        fn rows(&self) -> Vec<RowRef> {
            let (view, state) = self.client.primary_view().unwrap();
            let size = mouse::text_size(self.client.layout().unwrap(), view);
            render::shown_rows(&self.client, view, state, size, &self.display)
        }

        /// The caret's row in the window, which has to be painted there.
        fn caret(&mut self) -> usize {
            let row = caret_row(&self.client, &self.display);
            let row = row.unwrap_or_else(|| panic!("no caret in {:?}", self.rows()));
            let at = self.terminal.get_cursor_position().unwrap();
            assert_eq!(usize::from(at.y), row);
            row
        }

        /// The first line and the line count `view:viewport()` answers.
        fn viewport(&mut self) -> (u64, u64) {
            self.run("tell-viewport");
            let (top, height) = self.client.message().split_once(' ').unwrap();
            (top.parse().unwrap(), height.parse().unwrap())
        }

        /// The first line in sight, and how many are.
        fn lines_in_sight(&self) -> (u64, u64) {
            let state = self.client.primary_view().unwrap().1;
            let rows = self.rows();
            let held = |row: &&RowRef| state.lines.contains_key(&row.line);
            let (first, last) = (rows[0].line, rows.iter().rfind(held).unwrap().line);
            (first, last - first + 1)
        }

        /// Go where `pager` has its keys, which vim does not while it types.
        fn leave_insert(&mut self, pager: Pager) {
            if pager.config.contains("vim") {
                self.press(KeyCode::Escape);
            }
        }

        /// How many rows `line` takes, which has to be near the window.
        fn height(&self, line: u64) -> u32 {
            let view = self.client.primary_view().unwrap().0;
            let count = lay_out(&self.client, &self.display, view, |g| (g.row_count)(line));
            count.flatten().unwrap_or(1)
        }

        /// Press the key of `pager` and compare the screen with the one before.
        fn turn_page(&mut self, pager: Pager, down: bool, name: &str) {
            let caret = |live: &Live| live.client.primary_view().unwrap().1.primary_cursor();
            let (was, caret_was) = (self.rows(), caret(self));
            let tall = |live: &Live, line| live.height(line) > was.len() as u32;
            let (first, last) = (was[0], was[was.len() - 1]);
            // The rows on either side of what was shown. Those that a line
            // taller than the window has there may be left out.
            let below = last.row + 1 < self.height(last.line);
            let next = if below && !tall(self, last.line) {
                (last.line, last.row + 1)
            } else {
                (last.line + 1, 0)
            };
            let above = if first.row > 0 && !tall(self, first.line) {
                (first.line, first.row - 1)
            } else if first.line > 0 {
                (first.line - 1, self.height(first.line - 1) - 1)
            } else {
                (0, 0)
            };
            let [above, next] = [above, next].map(|(line, row)| RowRef { line, row });
            // Vim's caret goes back from the empty line at the end.
            let held = |live: &Live, line| {
                let state = live.client.primary_view().unwrap().1;
                state.lines.contains_key(&line)
            };
            let at_end = !held(self, first.line + 1);
            self.key(if down { pager.down } else { pager.up });
            self.caret();
            let is = self.rows();
            let at = format!("{name}, down {down}: {was:?} became {is:?}");
            if down {
                assert!(is[0] <= next && (is[0] >= first || at_end), "{at}");
            } else {
                assert!(is[is.len() - 1] >= above, "{at}");
                assert!(is[0] <= first, "{at}");
            }
            let edge = match down {
                true => !held(self, is[is.len() - 1].line + 2),
                false => is[0] == RowRef::default(),
            };
            assert!(edge || is != was || caret(self) != caret_was, "{at}");
        }

        fn end(self) {
            self.client.goodbye().unwrap();
            self.server.join().unwrap();
        }
    }

    const PARAGRAPHS: &str = r#"(("word "):rep(30) .. "\n"):rep(60)"#;
    const WRAP: &str = r#"iota.settings.set("display.wrap", true)"#;

    #[test]
    fn shrinking_from_40_rows_to_10_keeps_the_caret_on_screen() {
        // Two rows of a paragraph and more in 80 columns.
        let mut live = Live::new(WRAP, PARAGRAPHS, (80, 40));
        for _ in 0..15 {
            live.press(KeyCode::Down);
        }
        assert!(live.caret() > 10);
        live.resize(80, 10);
        assert_eq!(live.rows().len(), 10);
        live.caret();
        live.resize(24, 10);
        live.caret();
        assert_eq!(live.viewport(), live.lines_in_sight());
        live.end();
    }

    #[test]
    fn turning_wrap_on_keeps_the_caret_on_screen() {
        let mut live = Live::new("", PARAGRAPHS, (40, 10));
        for _ in 0..8 {
            live.press(KeyCode::Down);
        }
        live.press(KeyCode::End);
        let (view, _) = live.client.primary_view().unwrap();
        assert_eq!(live.caret(), 8);
        assert_ne!(live.display.left_col(view), 0);
        live.run("wrap");
        assert!(live.rows().iter().any(|row| row.row > 0));
        live.caret();
        assert_eq!(live.display.left_col(view), 0);
        assert_eq!(live.viewport(), live.lines_in_sight());
        live.end();
    }

    #[test]
    fn the_end_of_a_wrapped_line_of_a_megabyte_is_shown() {
        let text = r#"("abcdefgh "):rep(116508) .. "END""#;
        let mut live = Live::new(WRAP, text, (80, 10));
        assert_eq!(live.rows()[0], RowRef { line: 0, row: 0 });
        live.press(KeyCode::End);
        let row = live.caret() as u16;
        let shown: String = (0..80)
            .map(|x| {
                live.terminal.backend().buffer()[(x, row)]
                    .symbol()
                    .to_owned()
            })
            .collect();
        assert!(shown.trim_end().ends_with("END"), "{shown:?}");
        live.end();
    }

    /// The numbers take a cell more from line 1000 on, and the text here a row
    /// more beside them.
    #[test]
    fn a_wrapped_window_settles_where_its_gutter_changes_width() {
        let text = r#"(("a"):rep(36) .. "\n"):rep(1020)"#;
        let mut live = Live::new(WRAP, text, (22, 10));
        for _ in 0..300 {
            live.press(KeyCode::PageDown);
            if live.rows()[0].line > 980 {
                break;
            }
        }
        let mut widths = std::collections::HashSet::new();
        for code in [KeyCode::Down, KeyCode::Up, KeyCode::Down] {
            for _ in 0..40 {
                live.press(code);
                live.caret();
                let (view, state) = live.client.primary_view().unwrap();
                let rows = live.rows();
                let gutter = gutter_cells(state, rows[0].line, 10, 22);
                widths.insert(gutter);
                // A line is in as many rows as it needs beside that gutter.
                let whole = rows.iter().filter(|at| at.line == rows[4].line);
                assert_eq!(whole.count(), if gutter == 4 { 2 } else { 3 });
                // At rest: settling again sends nothing and moves nothing.
                assert!(!settle(&live.client, &live.display, view).unwrap());
                assert_eq!(live.rows(), rows);
            }
        }
        assert_eq!(widths, [4, 5].into());
        live.end();
    }

    #[test]
    fn a_wrapped_window_scrolled_to_its_end_tells_how_many_lines_it_shows() {
        let mut live = Live::new(WRAP, PARAGRAPHS, (40, 10));
        for _ in 0..130 {
            live.wheel(MouseEventKind::ScrollDown);
        }
        let shown = live.lines_in_sight();
        assert_eq!(shown.0 + shown.1, 61, "the end of the text");
        assert_eq!(live.viewport(), shown);
        // The caret comes back into sight, and the count with it.
        live.press(KeyCode::Down);
        live.caret();
        assert!(live.lines_in_sight().1 > shown.1);
        assert_eq!(live.viewport(), live.lines_in_sight());
        live.end();
    }

    /// Two keys that page through a text, and the package that binds them.
    #[derive(Clone, Copy)]
    struct Pager {
        config: &'static str,
        down: KeyEvent,
        up: KeyEvent,
    }

    fn pagers() -> [Pager; 4] {
        let plain = |code| KeyEvent::new(code, Modifiers::NONE);
        let ctrl = |key| {
            let held = Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            };
            KeyEvent::new(KeyCode::Char(key), held)
        };
        let alt = Modifiers {
            alt: true,
            ..Modifiers::NONE
        };
        let pager = |config, down, up| Pager { config, down, up };
        [
            pager("", plain(KeyCode::PageDown), plain(KeyCode::PageUp)),
            pager(r#"require("vim")"#, ctrl('f'), ctrl('b')),
            pager(r#"require("vim")"#, ctrl('d'), ctrl('u')),
            pager(
                r#"require("emacs")"#,
                ctrl('v'),
                KeyEvent::new(KeyCode::Char('v'), alt),
            ),
        ]
    }

    /// Paragraphs of so many words, seven of which fill a row of a window 40
    /// columns wide, with or without a break after the last.
    fn prose(words: &[usize], last_break: bool) -> String {
        let lines: Vec<String> = words
            .iter()
            .map(|words| format!(r#"("word "):rep({words})"#))
            .collect();
        let end = if last_break { r#" .. "\n""# } else { "" };
        format!(r#"table.concat({{ {} }}, "\n"){end}"#, lines.join(", "))
    }

    /// Numbers below the bound asked for, the same ones for the same `seed`.
    fn random(seed: u64) -> impl FnMut(u64) -> usize {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        move |bound| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound) as usize
        }
    }

    /// Texts to page through: paragraphs all of three rows, four or five, short
    /// and long ones mixed, and one of 25 rows among short ones.
    fn texts() -> Vec<(String, Vec<usize>)> {
        let mut texts: Vec<(String, Vec<usize>)> = [3, 4, 5, 10]
            .map(|rows| (format!("{rows} rows each"), vec![rows * 7; 24]))
            .into();
        for seed in 1..=4_u64 {
            let mut below = random(seed);
            let words = (0..40).map(|_| match below(3) {
                0 => below(8),
                1 => below(30),
                _ => below(70),
            });
            texts.push((format!("mixed, seed {seed}"), words.collect()));
        }
        let mut tall = vec![5; 30];
        tall[14] = 25 * 7;
        texts.push(("a tall one".into(), tall));
        texts
    }

    /// What was on screen while a key was pressed over and over.
    #[derive(Default)]
    struct Read {
        rows: std::collections::BTreeSet<RowRef>,
        /// How many rows each line takes.
        heights: std::collections::BTreeMap<u64, u32>,
    }

    impl Read {
        fn look(&mut self, live: &Live) {
            let (view, state) = live.client.primary_view().unwrap();
            let shown = live.rows();
            for row in shown
                .iter()
                .filter(|row| state.lines.contains_key(&row.line))
            {
                let count = lay_out(&live.client, &live.display, view, |g| {
                    (g.row_count)(row.line)
                });
                self.heights.insert(row.line, count.flatten().unwrap());
                self.rows.insert(*row);
            }
        }

        /// The rows of the first `lines` lines that were never on screen, but
        /// for those of a line taller than a window of `rows`.
        fn missed(&self, lines: u64, rows: u32) -> Vec<RowRef> {
            (0..lines)
                .flat_map(|line| {
                    let height = self.heights.get(&line).copied().unwrap_or(1);
                    let all = if height > rows { 0 } else { height };
                    (0..all).map(move |row| RowRef { line, row })
                })
                .filter(|row| !self.rows.contains(row))
                .collect()
        }
    }

    /// Press `key` until that changes nothing, and look at every screen.
    fn read(live: &mut Live, key: KeyEvent, name: &str) -> Read {
        let mut read = Read::default();
        read.look(live);
        let at = |live: &Live| {
            let caret = live.client.primary_view().unwrap().1.primary_cursor();
            (live.rows(), caret)
        };
        for _ in 0..400 {
            let before = at(live);
            live.key(key);
            live.caret();
            read.look(live);
            if at(live) == before {
                return read;
            }
        }
        panic!("{name}: no end");
    }

    /// Page through every text both ways with every pager, and give `check`
    /// the way down or up, when it is at its end.
    fn page_through(down: bool, check: impl Fn(&Live, &Read, u64, &str)) {
        for (index, pager) in pagers().into_iter().enumerate() {
            for (text, words) in texts() {
                for (columns, rows) in [(40, 10), (40, 4)] {
                    let name = format!("pager {index}, {text}, {rows} rows");
                    let config = format!("{WRAP}\n{}", pager.config);
                    let text = prose(&words, index % 2 == 0);
                    let mut live = Live::new(&config, &text, (columns, rows));
                    live.leave_insert(pager);
                    let mut seen = read(&mut live, pager.down, &name);
                    if !down {
                        seen = read(&mut live, pager.up, &name);
                    }
                    // Vim has no caret on an empty line that ends the text.
                    let last = words.iter().rposition(|&words| words > 0).unwrap();
                    check(&live, &seen, last as u64 + 1, &name);
                    live.end();
                }
            }
        }
    }

    #[test]
    fn paging_down_shows_every_row() {
        page_through(true, |live, seen, lines, name| {
            let rows = live.rows().len() as u32;
            assert_eq!(seen.missed(lines, rows), [], "{name}");
            let row = seen.heights[&(lines - 1)] - 1;
            let last = RowRef {
                line: lines - 1,
                row,
            };
            // Or an empty line after it.
            let end = *live.rows().last().unwrap() >= last;
            assert!(end, "{name}: {last:?} is the end");
        });
    }

    #[test]
    fn paging_up_shows_every_row() {
        page_through(false, |live, seen, lines, name| {
            let rows = live.rows().len() as u32;
            assert_eq!(seen.missed(lines, rows), [], "{name}");
            assert_eq!(live.rows()[0], RowRef::default(), "{name}");
        });
    }

    /// A page goes on from what is on screen, however that came to be there: it
    /// leaves out no row, unless of a line taller than the window, and gets
    /// somewhere.
    #[test]
    fn a_page_from_anywhere_goes_on_from_what_was_shown() {
        let pagers = pagers();
        for seed in 1..=20_u64 {
            let mut below = random(seed);
            let words: Vec<usize> = (0..30).map(|_| [3, 25, 80][below(3)]).collect();
            let words: Vec<usize> = words.iter().map(|&most| below(most as u64)).collect();
            let pager = pagers[below(4)];
            let config = format!("{WRAP}\n{}", pager.config);
            let rows = 2 + below(12) as u16;
            let mut live = Live::new(&config, &prose(&words, true), (40, rows));
            live.leave_insert(pager);
            if pager.config.contains("vim") && below(3) == 0 {
                live.press(KeyCode::Char('v'));
            }
            for step in 0..60 {
                let name = format!("seed {seed}, step {step}");
                match below(8) {
                    0 => (0..below(20)).for_each(|_| live.wheel(MouseEventKind::ScrollDown)),
                    1 => (0..below(20)).for_each(|_| live.wheel(MouseEventKind::ScrollUp)),
                    2 => live.press([KeyCode::Up, KeyCode::Down][below(2)]),
                    3 => live.press([KeyCode::Home, KeyCode::End][below(2)]),
                    turn => live.turn_page(pager, turn > 5, &name),
                }
            }
            live.end();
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
    fn a_message_that_comes_with_the_shutdown_is_left_for_the_shell() {
        let (mut client, server) = connected();
        let say = |text: &str| {
            let text = text.to_owned();
            server
                .send(FromServer::Notification(ServerNotification::MessageArea {
                    text,
                }))
                .unwrap();
        };
        say("saved");
        client.drain().unwrap();
        assert_eq!(farewell(&client, "", 8), None, "the session goes on");

        let shown = client.message().to_owned();
        say("1 unsaved \x1b buffer");
        server
            .send(FromServer::Notification(ServerNotification::Shutdown))
            .unwrap();
        client.drain().unwrap();
        assert_eq!(
            farewell(&client, &shown, 8).as_deref(),
            Some("1 unsaved ^[ buffer")
        );
    }

    #[test]
    fn a_message_that_was_on_screen_is_not_repeated_after_the_shutdown() {
        let (mut client, server) = connected();
        server
            .send(FromServer::Notification(ServerNotification::MessageArea {
                text: "saved".to_owned(),
            }))
            .unwrap();
        server
            .send(FromServer::Notification(ServerNotification::Shutdown))
            .unwrap();
        client.drain().unwrap();
        assert_eq!(farewell(&client, "saved", 8), None);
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
