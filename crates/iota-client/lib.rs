//! `iota-client`: the shared client-side transport wrapper and state cache.
//!
//! A [`Client`] owns one connection's [`ClientTransport`], performs the `Hello`
//! handshake, and maintains a read model of what the server has rendered — a
//! per-view [`ViewState`] updated from `ViewSnapshot`/`ViewDelta` notifications.
//! Concrete clients (the debug client, the TUI) drive input and render the
//! cache; they never interpret editor semantics, which live on the server.
//!
//! Per Protocol Discipline (Rule 2), this crate depends only on `iota-protocol`.

#[cfg(feature = "test-support")]
pub mod gallery;
pub mod gutter;
pub mod layout;
pub mod panel;
pub mod width;
pub mod wrap;

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};

use crossbeam_channel::Receiver;
use iota_protocol::{
    ClientNotification, ClientRequest, ClientResponse, ClientTransport, CursorMarker, CursorStyle,
    Disconnected, FromClient, FromServer, KeyEvent, Layout, LineHint, LineUpdate, Modifiers,
    MouseButton, MouseEvent, MouseKind, PROTOCOL_VERSION, Panel, Place, ProtocolError,
    ProtocolVersion, RequestId, ServerNotification, ServerRequest, ServerResponse, Style, StyleId,
    StyledSpan, ViewDelta, ViewHint, ViewId, ViewInfo, ViewSnapshot,
};

use crate::layout::{Geometry, Report, RowRef, WindowLayout, wraps};

/// Answers a [`ServerRequest::Prompt`]: the question and an optional default,
/// returning the user's answer (`None` = cancelled). See P4-23.
type PromptHandler = Box<dyn FnMut(&str, Option<&str>) -> Option<String>>;
/// Answers a [`ServerRequest::ClipboardRead`]: the register name, returning the
/// clipboard text if available. See P4-23.
type ClipboardReadHandler = Box<dyn FnMut(Option<&str>) -> Option<String>>;
/// Handles a [`ServerRequest::ClipboardWrite`]: the register name and the text
/// to store. See P4-23.
type ClipboardWriteHandler = Box<dyn FnMut(Option<&str>, &str)>;

/// Something went wrong talking to the server.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("transport disconnected")]
    Disconnected,
    #[error("server rejected the handshake: {0}")]
    Rejected(ProtocolError),
    #[error("protocol violation: {0}")]
    Protocol(&'static str),
}

impl From<Disconnected> for ClientError {
    fn from(_: Disconnected) -> Self {
        ClientError::Disconnected
    }
}

/// `text` as a terminal may be handed it: every control character it would act
/// on is spelled out — C0 and DEL in caret notation (`^[`, `^?`), C1 as
/// `<9b>` — so a file's contents, its name or a server's message cannot drive
/// the terminal. Tabs and line endings (`\n`, `\r\n`) pass through; laying
/// them out is the caller's job.
pub fn printable(text: &str) -> Cow<'_, str> {
    let acts = |c: char| c.is_control() && c != '\t' && c != '\n';
    if !text.chars().any(acts) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' if chars.peek() == Some(&'\n') => out.push(c),
            c if !acts(c) => out.push(c),
            '\0'..='\x1f' => {
                out.push('^');
                out.push(char::from(c as u8 + b'@'));
            }
            '\x7f' => out.push_str("^?"),
            c => out.push_str(&format!("<{:02x}>", u32::from(c))),
        }
    }
    Cow::Owned(out)
}

/// `text` on one line, for a place that has only one: [`printable`], with a
/// blank for every line break and tab.
pub fn printable_line(text: &str) -> Cow<'_, str> {
    let lays_out = |c: char| matches!(c, '\n' | '\t' | '\u{2028}' | '\u{2029}');
    if !text.contains(lays_out) {
        return printable(text);
    }
    let joined = text.replace("\r\n", "\n").replace(lays_out, " ");
    Cow::Owned(printable(&joined).into_owned())
}

/// The client's read model of one view, rebuilt from server render messages.
#[derive(Debug, Clone, Default)]
pub struct ViewState {
    /// The buffer version this state reflects.
    pub version: u64,
    /// Where the server says this window is, as of the last render.
    pub place: Place,
    /// The lines held, by logical index (a sparse map; deltas patch individual
    /// entries, snapshots replace the set). In a view that wraps they reach
    /// beyond the window on both sides, so what is on screen is counted from
    /// the window's first line and not from the first one here.
    pub lines: BTreeMap<u64, Vec<StyledSpan>>,
    /// The hints of the lines that have any, by logical index.
    pub line_hints: BTreeMap<u64, Vec<LineHint>>,
    /// The view's cursor set as of the last render.
    pub cursors: Vec<CursorMarker>,
    /// The buffer's full path, `None` for scratch — a read model over
    /// `ViewInfo` (G5-3), which the server sends ahead of the render message
    /// whenever it changes. How to display it is client policy.
    pub path: Option<String>,
    /// The label for a view whose content is not simply a file, from
    /// `ViewInfo` like `path`.
    pub name: Option<String>,
    /// How the whole view may be drawn, from `ViewInfo` like `path`.
    pub hints: Vec<ViewHint>,
}

impl ViewState {
    fn apply_snapshot(&mut self, snapshot: ViewSnapshot) {
        self.version = snapshot.version;
        self.place = snapshot.place;
        self.lines.clear();
        self.line_hints.clear();
        for line in snapshot.lines {
            self.set_line(line);
        }
        self.cursors = snapshot.cursors;
    }

    fn apply_delta(&mut self, delta: ViewDelta) {
        self.version = delta.version;
        self.place = delta.place;
        if let Some(truncate) = delta.truncate {
            // The buffer shrank: drop cached lines past its new end.
            self.lines.split_off(&truncate);
            self.line_hints.split_off(&truncate);
        }
        for line in delta.lines {
            self.set_line(line);
        }
        self.cursors = delta.cursors;
    }

    fn set_line(&mut self, update: LineUpdate) {
        self.lines.insert(update.line, update.spans);
        if update.hints.is_empty() {
            self.line_hints.remove(&update.line);
        } else {
            self.line_hints.insert(update.line, update.hints);
        }
    }

    /// The plain text of a line (its span texts concatenated), or empty.
    pub fn line_text(&self, line: u64) -> String {
        self.lines
            .get(&line)
            .map(|spans| spans.iter().map(|span| span.text.as_str()).collect())
            .unwrap_or_default()
    }

    /// The primary cursor, if the view has one.
    pub fn primary_cursor(&self) -> Option<CursorMarker> {
        self.cursors
            .iter()
            .find(|cursor| cursor.primary)
            .or_else(|| self.cursors.first())
            .copied()
    }
}

/// A connection to an iota server, with a cached view of rendered state.
pub struct Client {
    transport: ClientTransport,
    next_request_id: u64,
    server_name: String,
    negotiated: ProtocolVersion,
    views: BTreeMap<ViewId, ViewState>,
    view_order: Vec<ViewId>,
    /// The view the server most recently rendered — the one a single-window
    /// client shows. Tracks focus changes (e.g. a mirror attach, F-3) that
    /// announce a different view than the initial one.
    focused: Option<ViewId>,
    /// The server-pushed style palette; spans reference entries by id.
    styles: HashMap<StyleId, Style>,
    status: String,
    message: String,
    running: bool,
    /// Advances with everything that may have changed the read model.
    revision: Cell<u64>,
    /// Per-view mode string, read model over `ModeChanged` (P4-24).
    modes: HashMap<ViewId, String>,
    /// Per-view caret appearance, read model over `CursorStyle` (P4-25).
    cursor_styles: HashMap<ViewId, CursorStyle>,
    /// Per-view server-painted panel, read model over `PanelUpdate`/
    /// `PanelClose` (CP-1). At most one panel per view.
    panels: HashMap<ViewId, Panel>,
    /// The last `LayoutUpdate`, read model (P4-26).
    layout: Option<Layout>,
    /// Where each view's window is scrolled to. In cells, because what lays a
    /// window out reads this client's lines while the position moves.
    layouts: HashMap<ViewId, Cell<WindowLayout>>,
    on_prompt: Option<PromptHandler>,
    on_clipboard_read: Option<ClipboardReadHandler>,
    on_clipboard_write: Option<ClipboardWriteHandler>,
}

// Hand-written because the boxed handler closures (P4-23) have no `Debug`
// impl; presence is shown instead of contents, mirroring `ClientTransport`'s
// manual impl for the same reason.
impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("transport", &self.transport)
            .field("next_request_id", &self.next_request_id)
            .field("server_name", &self.server_name)
            .field("negotiated", &self.negotiated)
            .field("views", &self.views)
            .field("view_order", &self.view_order)
            .field("focused", &self.focused)
            .field("styles", &self.styles)
            .field("status", &self.status)
            .field("message", &self.message)
            .field("running", &self.running)
            .field("revision", &self.revision.get())
            .field("modes", &self.modes)
            .field("cursor_styles", &self.cursor_styles)
            .field("layout", &self.layout)
            .field("layouts", &self.layouts)
            .field("on_prompt", &self.on_prompt.is_some())
            .field("on_clipboard_read", &self.on_clipboard_read.is_some())
            .field("on_clipboard_write", &self.on_clipboard_write.is_some())
            .finish()
    }
}

impl Client {
    /// Connect over `transport`, performing the `Hello` handshake.
    ///
    /// Blocks until the server's `HelloResult` arrives, applying any render
    /// notifications received in the meantime, then drains whatever initial
    /// state is already waiting so the first render shows content.
    pub fn connect(transport: ClientTransport, client_name: &str) -> Result<Self, ClientError> {
        let mut client = Client {
            transport,
            next_request_id: 0,
            server_name: String::new(),
            negotiated: PROTOCOL_VERSION,
            views: BTreeMap::new(),
            view_order: Vec::new(),
            focused: None,
            styles: HashMap::new(),
            status: String::new(),
            message: String::new(),
            running: true,
            revision: Cell::new(0),
            modes: HashMap::new(),
            cursor_styles: HashMap::new(),
            panels: HashMap::new(),
            layout: None,
            layouts: HashMap::new(),
            on_prompt: None,
            on_clipboard_read: None,
            on_clipboard_write: None,
        };

        let id = client.alloc_request_id();
        client.transport.send(FromClient::Request {
            id,
            request: ClientRequest::Hello {
                client_name: client_name.to_owned(),
                version: PROTOCOL_VERSION,
            },
        })?;

        loop {
            match client.transport.recv()? {
                FromServer::Response { id: rid, result } if rid == id => match result {
                    Ok(ServerResponse::Hello(hello)) => {
                        client.server_name = hello.server_name;
                        client.negotiated = hello.version;
                        break;
                    }
                    Ok(_) => return Err(ClientError::Protocol("expected Hello response")),
                    Err(err) => return Err(ClientError::Rejected(err)),
                },
                other => client.process(other)?,
            }
        }

        // Consume through the server's initial render so the channel is empty
        // and the first paint shows content.
        client.pump_until_render()?;
        Ok(client)
    }

    fn alloc_request_id(&mut self) -> RequestId {
        let id = RequestId(self.next_request_id);
        self.next_request_id += 1;
        id
    }

    // ── Outbound input ───────────────────────────────────────────────

    /// Send a key event for the server to interpret.
    pub fn send_key(&self, key: KeyEvent) -> Result<(), ClientError> {
        self.notify(ClientNotification::Key(key))
    }

    /// Send committed text (paste / IME / a typed line).
    pub fn send_text(&self, text: impl Into<String>) -> Result<(), ClientError> {
        self.notify(ClientNotification::TextInput { text: text.into() })
    }

    /// Invoke a named command server-side.
    pub fn execute_command(
        &self,
        command: impl Into<String>,
        args: Vec<String>,
    ) -> Result<(), ClientError> {
        self.notify(ClientNotification::ExecuteCommand {
            command: command.into(),
            args,
        })
    }

    /// Report the client's drawable area, in cells (G1-5). The server goes by
    /// whatever size was last reported here for the F-5 layout windows, and with
    /// them for how many lines each is sent and when it scrolls to its caret, so
    /// a client must send its real size at least once — the server's own default
    /// otherwise stands.
    pub fn resize(&self, width: u32, height: u32) -> Result<(), ClientError> {
        self.notify(ClientNotification::Resize { width, height })
    }

    /// Fit `view`'s position to its lines as they are laid out, and report it
    /// to the server if that is due (docs/display.org DV-14, DV-15). To be
    /// called before painting. True when a report went out: one render will
    /// answer it, after which the view is to be settled again. `g.row_count` may
    /// only read from this client: a move it made of the same view would be
    /// lost.
    pub fn settle(&self, view: ViewId, g: &Geometry) -> Result<bool, ClientError> {
        let report = self.move_layout(view, |layout| layout.settle(g)).flatten();
        self.send_report(view, report)
    }

    /// Scroll `view` by `rows`, down when positive, and report it. The caret
    /// stays where it is, and out of sight until it moves. True when a report
    /// went out, which is always for a view the server has rendered.
    pub fn wheel(&self, view: ViewId, rows: i64, g: &Geometry) -> Result<bool, ClientError> {
        let report = self.move_layout(view, |layout| layout.wheel(rows, g));
        self.send_report(view, report)
    }

    /// Let `change` move `view`'s position; `None` if it has none.
    fn move_layout<R>(
        &self,
        view: ViewId,
        change: impl FnOnce(&mut WindowLayout) -> R,
    ) -> Option<R> {
        let cell = self.layouts.get(&view)?;
        let mut layout = cell.get();
        let before = layout.first();
        let result = change(&mut layout);
        cell.set(layout);
        if layout.first() != before {
            self.revise();
        }
        Some(result)
    }

    fn send_report(&self, view: ViewId, report: Option<Report>) -> Result<bool, ClientError> {
        let Some(report) = report else {
            return Ok(false);
        };
        self.notify(ClientNotification::ViewportMoved {
            view,
            serial: report.serial,
            version: self.views.get(&view).map_or(0, |state| state.version),
            placement: report.placement,
            first_line: report.first_line,
            line_count: report.line_count,
            by_user: report.by_user,
        })?;
        Ok(true)
    }

    /// Click-to-caret (G4-4): report a left mouse press at `(line, col)` in
    /// `view` — `line` a logical line of the buffer, `col` a char-scalar
    /// column. The server resolves focus and caret placement through the
    /// ordinary `mouse-click` command; release/drag/middle/right stay
    /// client-dropped in v1.
    pub fn click(&self, view: ViewId, line: u64, col: u32) -> Result<(), ClientError> {
        self.notify(ClientNotification::Mouse(MouseEvent {
            kind: MouseKind::Press(MouseButton::Left),
            view,
            line,
            col,
            modifiers: Modifiers::NONE,
        }))
    }

    /// Report a left press on row `row` of `view`'s panel, at char column
    /// `col` of the row's text (docs/display.org DV-12). `serial` is that of
    /// the panel that was painted, which the caller keeps from its last frame:
    /// a message may have replaced the cached panel since, and only the
    /// painted one says which row the pointer was over. The server drops the
    /// click when the serial is no longer current, and answers either way.
    pub fn panel_click(
        &self,
        view: ViewId,
        serial: u64,
        row: u32,
        col: u32,
    ) -> Result<(), ClientError> {
        self.notify(ClientNotification::PanelClick {
            view,
            serial,
            row,
            col,
            kind: MouseKind::Press(MouseButton::Left),
            modifiers: Modifiers::NONE,
        })
    }

    /// Mirror the session's primary shared view (F-3, DESIGN §3.2): the client's
    /// focus re-points to the shared view, so it then sees the same cursors and
    /// scroll as the client that owns it (tmux-style). Blocks for the attach
    /// response and the initial render, and returns the mirrored view's id.
    pub fn mirror(&mut self) -> Result<ViewId, ClientError> {
        // The `view` field is advisory for the single primary (F-3): the server
        // attaches to its primary regardless.
        let target = self.primary_view().map(|(id, _)| id).unwrap_or(ViewId(0));
        let id = self.alloc_request_id();
        self.transport.send(FromClient::Request {
            id,
            request: ClientRequest::AttachView { view: target },
        })?;
        let attached = loop {
            match self.transport.recv()? {
                FromServer::Response { id: rid, result } if rid == id => match result {
                    Ok(ServerResponse::AttachView { view }) => break view,
                    Ok(_) => return Err(ClientError::Protocol("expected AttachView response")),
                    Err(err) => return Err(ClientError::Rejected(err)),
                },
                other => self.process(other)?,
            }
        };
        self.pump_until_render()?;
        Ok(attached)
    }

    /// Detach from a mirrored view (F-3) and return focus to this connection's
    /// own view — the one its `Hello` opened (P4-17).
    ///
    /// Fire-and-forget: no reply is awaited. No round trip is needed because
    /// the client's cached state for its own view is provably current —
    /// nobody drove that view while this client mirrored elsewhere, so its
    /// cursors/scroll are exactly as cached, and if the *buffer* changed
    /// underneath, the server's ordinary version-gated render (P4-10) sends
    /// the snapshot/delta unprompted. The client flips its focus locally
    /// rather than waiting for the server to confirm; the one-window layout
    /// that follows, ahead of the next render, names the same view and gives
    /// it back the rows a split had taken. When the own view is gone, the
    /// layout brings the focus back to where it was.
    pub fn detach(&mut self) -> Result<(), ClientError> {
        // `view` is advisory (like AttachView's, F-3): detach always means
        // "back to own view," so the server doesn't need it to resolve the
        // target. Send the currently focused view for symmetry with mirror.
        let view = self.primary_view().map(|(id, _)| id).unwrap_or(ViewId(0));
        self.notify(ClientNotification::DetachView { view })?;
        // The first view ever announced is this connection's own (from
        // Hello); subsequent views (e.g. a mirrored one) were appended after.
        self.focused = self.view_order.first().copied();
        self.revise();
        Ok(())
    }

    /// Tell the server this client is leaving.
    pub fn goodbye(&self) -> Result<(), ClientError> {
        self.notify(ClientNotification::Goodbye)
    }

    fn notify(&self, notification: ClientNotification) -> Result<(), ClientError> {
        self.transport
            .send(FromClient::Notification(notification))?;
        Ok(())
    }

    // ── Server-request handlers (P4-23) ─────────────────────────────────
    //
    // `Client` auto-declines every server-initiated request (`None`/`Ack`) by
    // default so it stays behavior-identical until a concrete client opts in.
    // Registering a handler here is what "opting in" means.

    /// Answer `ServerRequest::Prompt`: called with the question and an
    /// optional default, returning the user's answer (`None` = cancelled).
    /// Unregistered, every prompt is declined — unchanged from pre-F-5
    /// behavior.
    pub fn on_prompt(&mut self, f: impl FnMut(&str, Option<&str>) -> Option<String> + 'static) {
        self.on_prompt = Some(Box::new(f));
    }

    /// Answer `ServerRequest::ClipboardRead`: called with the register name,
    /// returning the clipboard text if available. Unregistered, every read
    /// reports unavailable (`None`) — unchanged from pre-F-5 behavior.
    pub fn on_clipboard_read(&mut self, f: impl FnMut(Option<&str>) -> Option<String> + 'static) {
        self.on_clipboard_read = Some(Box::new(f));
    }

    /// Handle `ServerRequest::ClipboardWrite`: called with the register name
    /// and the text to store. Always `Ack`s the server regardless of whether
    /// a handler is registered — a write has no answer to withhold.
    pub fn on_clipboard_write(&mut self, f: impl FnMut(Option<&str>, &str) + 'static) {
        self.on_clipboard_write = Some(Box::new(f));
    }

    // ── Inbound pump ─────────────────────────────────────────────────

    /// Block until the server's terminal render for the last input arrives,
    /// processing any messages (status, style table) ahead of it.
    ///
    /// The skeleton server ends every handled input with exactly one render
    /// message — a `ViewSnapshot` or a `ViewDelta` (or a `Shutdown`) — so
    /// blocking for that signal is a deterministic sync point across the
    /// thread boundary, unlike counting messages, which races the server's
    /// enqueue.
    pub fn tick(&mut self) -> Result<(), ClientError> {
        self.pump_until_render()
    }

    fn pump_until_render(&mut self) -> Result<(), ClientError> {
        loop {
            let message = self.transport.recv()?;
            let terminal = matches!(
                &message,
                FromServer::Notification(
                    ServerNotification::ViewSnapshot(_)
                        | ServerNotification::ViewDelta(_)
                        | ServerNotification::Shutdown
                )
            );
            self.process(message)?;
            if terminal {
                return Ok(());
            }
        }
    }

    /// Apply every server message currently waiting, without blocking.
    pub fn drain(&mut self) -> Result<(), ClientError> {
        while let Some(message) = self.transport.try_recv()? {
            self.process(message)?;
        }
        Ok(())
    }

    // ── Event-loop integration (GU-5) ────────────────────────────────

    /// A clone of the transport's inbound receiver, for an event-loop client
    /// whose loop must be *woken* by server pushes rather than poll for them
    /// (GU-5): spawn a forwarder thread that blocks on the clone and posts each
    /// message to the event loop, then apply it on the loop's own thread via
    /// [`apply_message`](Self::apply_message).
    ///
    /// This is a handoff, not an observation tap: crossbeam receivers are
    /// MPMC, so each message arrives at exactly one receiver. Once the
    /// forwarder starts consuming, this client's own receiving paths —
    /// [`tick`](Self::tick), [`drain`](Self::drain), and the blocking
    /// [`mirror`](Self::mirror) — must no longer be called; do all blocking
    /// setup (connect, mirror, initial commands) before the forwarder starts.
    pub fn inbound_receiver(&self) -> Receiver<FromServer> {
        self.transport.receiver_clone()
    }

    /// Apply one server message to the cached read model — the event-loop
    /// counterpart of [`drain`](Self::drain), for messages delivered by a
    /// forwarder thread (GU-5). Server-initiated requests are answered through
    /// the registered handlers exactly as the blocking paths answer them.
    pub fn apply_message(&mut self, message: FromServer) -> Result<(), ClientError> {
        self.process(message)
    }

    /// Send the response to a server request the embedding client kept for
    /// itself instead of passing to [`apply_message`](Self::apply_message)
    /// (GU-12). The synchronous handler hooks fit a client that can block
    /// inside the callback (the TUI's modal prompt nests its own event loop);
    /// a callback-driven event loop cannot — the input that would answer the
    /// request arrives through the very loop the handler would block — so
    /// such a client intercepts `FromServer::Request`, presents its UI, and
    /// answers here when the user does. The correlation `id` is the
    /// intercepted request's; the server waits indefinitely either way.
    pub fn respond(&mut self, id: RequestId, response: ClientResponse) -> Result<(), ClientError> {
        self.transport.send(FromClient::Response { id, response })?;
        Ok(())
    }

    fn process(&mut self, message: FromServer) -> Result<(), ClientError> {
        self.revise();
        match message {
            FromServer::Notification(notification) => self.apply(notification),
            FromServer::Request { id, request } => self.answer(id, request)?,
            // The skeleton issues only Hello as a request; a stray late response
            // is ignored rather than treated as fatal.
            FromServer::Response { .. } => {}
        }
        Ok(())
    }

    /// Render-inferred focus: a render of a view the announced layout does
    /// not show means the server switched what this client displays (a
    /// mirror attach, F-3) — follow it. A render of a laid-out view is just
    /// a window refresh — a background segment re-rendering every window
    /// must not drag focus along — so the layout's focused view (G3-3,
    /// authoritative) stands.
    fn infer_focus(&mut self, view: ViewId) {
        let laid_out = self
            .layout
            .as_ref()
            .is_some_and(|layout| layout.windows.iter().any(|window| window.view == view));
        if !laid_out {
            self.focused = Some(view);
        }
    }

    fn apply(&mut self, notification: ServerNotification) {
        match notification {
            ServerNotification::ViewSnapshot(snapshot) => {
                let view = snapshot.view;
                self.infer_focus(view);
                self.layout_mut(view)
                    .on_render(snapshot.version, &snapshot.place);
                self.view_state_mut(view).apply_snapshot(snapshot);
            }
            ServerNotification::ViewDelta(delta) => {
                let view = delta.view;
                self.infer_focus(view);
                self.layout_mut(view).on_render(delta.version, &delta.place);
                self.view_state_mut(view).apply_delta(delta);
            }
            ServerNotification::StatusUpdate { text } => self.status = text,
            ServerNotification::MessageArea { text } => self.message = text,
            ServerNotification::Shutdown => self.running = false,
            // Extends the palette; entries not listed are unchanged.
            ServerNotification::StyleTable(update) => self.styles.extend(update.entries),
            // Read models only (P4-24/25/26): rendering policy (e.g. vim's
            // `-- INSERT --` status text) belongs to Lua, not this cache.
            ServerNotification::ModeChanged { view, mode } => {
                self.modes.insert(view, mode);
            }
            ServerNotification::CursorStyle { view, style } => {
                self.cursor_styles.insert(view, style);
            }
            // A panel replaces the view's previous one (CP-1: one panel per
            // view; the wire needs no id until something can show two).
            ServerNotification::PanelUpdate(panel) => {
                self.panels.insert(panel.view, panel);
            }
            ServerNotification::PanelClose { view } => {
                self.panels.remove(&view);
            }
            // The layout names the focused view (G3-3) — authoritative over the
            // render-inferred focus, so a multi-window client tracks it even
            // when the next render targets a non-focused window.
            ServerNotification::LayoutUpdate(layout) => {
                self.focused = Some(layout.focused);
                self.layout = Some(layout);
            }
            // G5-3: arrives before the render message it precedes, so
            // `tick()` (which pumps until a render) always picks up both.
            ServerNotification::ViewInfo(ViewInfo {
                view,
                path,
                name,
                hints,
            }) => {
                let state = self.view_state_mut(view);
                state.path = path;
                state.name = name;
                state.hints = hints;
            }
        }
    }

    /// Answer a server request through the registered handler, or the P4-23
    /// decline default (`None`/`Ack`) when none is registered — the concrete
    /// client (debug client, TUI) opts in via `on_prompt`/`on_clipboard_read`/
    /// `on_clipboard_write`; every other client stays behavior-identical.
    fn answer(&mut self, id: RequestId, request: ServerRequest) -> Result<(), ClientError> {
        let response = match request {
            ServerRequest::ClipboardRead { register } => {
                let text = match &mut self.on_clipboard_read {
                    Some(handler) => handler(register.as_deref()),
                    None => None,
                };
                ClientResponse::Clipboard { text }
            }
            ServerRequest::Prompt { message, default } => {
                let answer = match &mut self.on_prompt {
                    Some(handler) => handler(&message, default.as_deref()),
                    None => None,
                };
                ClientResponse::Prompt { answer }
            }
            ServerRequest::ClipboardWrite { register, text } => {
                if let Some(handler) = &mut self.on_clipboard_write {
                    handler(register.as_deref(), &text);
                }
                ClientResponse::Ack
            }
        };
        self.transport.send(FromClient::Response { id, response })?;
        Ok(())
    }

    fn view_state_mut(&mut self, view: ViewId) -> &mut ViewState {
        if !self.views.contains_key(&view) {
            self.view_order.push(view);
        }
        self.views.entry(view).or_default()
    }

    fn layout_mut(&mut self, view: ViewId) -> &mut WindowLayout {
        self.layouts.entry(view).or_default().get_mut()
    }

    // ── Read model ───────────────────────────────────────────────────

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub fn protocol_version(&self) -> ProtocolVersion {
        self.negotiated
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// Clear the cached message locally (G4-8). A timed clear is client
    /// policy — no wire traffic — and any later `MessageArea` overwrites
    /// this regardless, so there is nothing to reconcile with the server.
    pub fn clear_message(&mut self) {
        self.message.clear();
        self.revise();
    }

    /// A count that advances whenever the read model may have changed, so a
    /// client can tell whether what it last painted is still current.
    pub fn revision(&self) -> u64 {
        self.revision.get()
    }

    fn revise(&self) {
        self.revision.set(self.revision.get() + 1);
    }

    /// Whether the server is still up (cleared by a `Shutdown` notification).
    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn view(&self, view: ViewId) -> Option<&ViewState> {
        self.views.get(&view)
    }

    /// Where `view`'s window is scrolled to; `None` until its first render.
    pub fn layout_of(&self, view: ViewId) -> Option<WindowLayout> {
        self.layouts.get(&view).map(Cell::get)
    }

    /// The first line to paint of an unwrapped `view`, and the one answer for
    /// the text, its caret, the mouse and what is anchored to it.
    pub fn top_line(&self, view: ViewId) -> u64 {
        match (self.views.get(&view), self.layout_of(view)) {
            (Some(state), Some(layout)) => layout.unwrapped_top(state),
            _ => 0,
        }
    }

    /// The first row to paint of `view`. A view that wraps is painted where it
    /// was last scrolled to, answered or not, because it holds lines beyond its
    /// window; any other one from the start of [`top_line`](Self::top_line).
    pub fn top_row(&self, view: ViewId) -> RowRef {
        match (self.views.get(&view), self.layout_of(view)) {
            (Some(state), Some(layout)) if wraps(state) => layout.first(),
            _ => RowRef {
                line: self.top_line(view),
                row: 0,
            },
        }
    }

    /// The palette entry for `id`, defaulting for ids the server never
    /// announced (renders unstyled rather than failing).
    pub fn style(&self, id: StyleId) -> Style {
        self.styles.get(&id).copied().unwrap_or_default()
    }

    /// The view a single-window client shows: the one the server most recently
    /// rendered (so a mirror attach, F-3, is reflected), falling back to the
    /// first announced view.
    pub fn primary_view(&self) -> Option<(ViewId, &ViewState)> {
        let id = self.focused.or_else(|| self.view_order.first().copied())?;
        self.views.get(&id).map(|state| (id, state))
    }

    /// `view`'s current mode string, as last announced by `ModeChanged`
    /// (P4-24). Read model only: the status-line text (e.g. vim's
    /// `-- INSERT --`) remains the keymap package's own policy, not this
    /// cache's concern.
    pub fn mode(&self, view: ViewId) -> Option<&str> {
        self.modes.get(&view).map(String::as_str)
    }

    /// `view`'s current caret appearance, as last announced by `CursorStyle`
    /// (P4-25) — Lua policy over a view-tagged effect, cached here read-only.
    pub fn cursor_style(&self, view: ViewId) -> Option<CursorStyle> {
        self.cursor_styles.get(&view).copied()
    }

    /// The most recently announced window layout (P4-26). `None` until the
    /// server's first `LayoutUpdate` (sent on `Hello`, so any connected
    /// client has one after its initial render).
    pub fn layout(&self) -> Option<&Layout> {
        self.layout.as_ref()
    }

    /// `view`'s server-painted panel (CP-1), if one is currently shown —
    /// read model over `PanelUpdate`/`PanelClose`. Placement (above/below
    /// flip, clamping) is the caller's concern; rows arrive pre-styled.
    pub fn panel(&self, view: ViewId) -> Option<&Panel> {
        self.panels.get(&view)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::layout::unwrapped;
    use iota_protocol::{CursorShape, HelloResult, ServerTransport, Window, WindowId, in_process};

    #[test]
    fn printable_spells_out_control_characters() {
        assert_eq!(printable("\x1b]52;c;aGk=\x07"), "^[]52;c;aGk=^G");
        assert_eq!(printable("a\0b\x1fc\x7fd"), "a^@b^_c^?d");
        assert_eq!(printable("\u{80}\u{9b}31m\u{9f}"), "<80><9b>31m<9f>");
        // A lone carriage return rewrites the line; part of a CR LF it only
        // ends it.
        assert_eq!(printable("abc\rXYZ\r"), "abc^MXYZ^M");
        assert_eq!(printable("one\r\ntwo\n\tthree"), "one\r\ntwo\n\tthree");
    }

    #[test]
    fn printable_leaves_no_control_character_that_acts() {
        for c in ('\0'..='\u{9f}').filter(|c| c.is_control()) {
            let out = printable(&c.to_string()).into_owned();
            let passes = c == '\t' || c == '\n';
            assert_eq!(out.chars().any(char::is_control), passes, "{c:?}");
        }
        assert!(matches!(printable("日本 text\t\n"), Cow::Borrowed(_)));
    }

    #[test]
    fn printable_line_is_one_line_of_what_printable_leaves() {
        assert_eq!(
            printable_line("one\r\ntwo\n\tthree\u{1b}\r"),
            "one two  three^[^M"
        );
        assert_eq!(printable_line("a\u{2028}b\u{2029}c\u{85}"), "a b c<85>");
        assert!(matches!(printable_line("日本 text"), Cow::Borrowed(_)));
    }

    #[test]
    fn revision_advances_only_when_the_read_model_may_have_changed() {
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
        server_t
            .send(FromServer::Notification(snapshot_for(ViewId(1))))
            .unwrap();
        let mut client = Client::connect(client_t, "test").unwrap();

        let painted = client.revision();
        client.drain().unwrap();
        assert_eq!(client.revision(), painted, "nothing was waiting");

        server_t
            .send(FromServer::Notification(ServerNotification::MessageArea {
                text: "saved".to_owned(),
            }))
            .unwrap();
        client.drain().unwrap();
        let announced = client.revision();
        assert_ne!(announced, painted);

        client.clear_message();
        assert_ne!(client.revision(), announced);
    }

    #[test]
    fn delta_patches_cached_lines() {
        let mut state = ViewState::default();
        state.apply_snapshot(ViewSnapshot {
            view: ViewId(1),
            version: 1,
            place: Place::default(),
            lines: vec![LineUpdate {
                line: 0,
                spans: vec![StyledSpan {
                    text: "hello".to_owned(),
                    style: StyleId(0),
                }],
                hints: vec![],
            }],
            cursors: vec![CursorMarker {
                line: 0,
                column: 5,
                primary: true,
            }],
        });
        assert_eq!(state.line_text(0), "hello");

        state.apply_delta(ViewDelta {
            view: ViewId(1),
            version: 2,
            place: Place::default(),
            truncate: None,
            lines: vec![LineUpdate {
                line: 0,
                spans: vec![StyledSpan {
                    text: "hello world".to_owned(),
                    style: StyleId(0),
                }],
                hints: vec![],
            }],
            cursors: vec![CursorMarker {
                line: 0,
                column: 11,
                primary: true,
            }],
        });
        assert_eq!(state.version, 2);
        assert_eq!(state.line_text(0), "hello world");
        assert_eq!(state.primary_cursor().unwrap().column, 11);
    }

    #[test]
    fn truncate_evicts_cached_tail_lines() {
        let mut state = ViewState::default();
        let line = |i: u64, s: &str| LineUpdate {
            line: i,
            spans: vec![StyledSpan {
                text: s.to_owned(),
                style: StyleId(0),
            }],
            hints: vec![],
        };
        state.apply_snapshot(ViewSnapshot {
            view: ViewId(1),
            version: 1,
            place: Place::default(),
            lines: vec![line(0, "one"), line(1, "two"), line(2, "three")],
            cursors: vec![],
        });

        // A structural delete joined lines 0 and 1: the buffer now has two
        // lines, and the stale cached line 2 must go.
        state.apply_delta(ViewDelta {
            view: ViewId(1),
            version: 2,
            place: Place::default(),
            truncate: Some(2),
            lines: vec![line(0, "onetwo"), line(1, "three")],
            cursors: vec![],
        });
        assert_eq!(state.line_text(0), "onetwo");
        assert_eq!(state.line_text(1), "three");
        assert!(!state.lines.contains_key(&2));
    }

    #[test]
    fn a_delta_replaces_a_lines_hints_and_truncation_drops_them() {
        let line = |i: u64, hints: Vec<LineHint>| LineUpdate {
            line: i,
            spans: vec![],
            hints,
        };
        let place = Place {
            top_line: 0,
            placement: 3,
            following: true,
            report: 0,
            lines: 3,
        };
        let mut state = ViewState::default();
        state.apply_snapshot(ViewSnapshot {
            view: ViewId(1),
            version: 1,
            place,
            lines: vec![
                line(0, vec![LineHint::Fill(StyleId(7))]),
                line(1, vec![LineHint::Fill(StyleId(8))]),
                line(2, vec![]),
            ],
            cursors: vec![],
        });
        assert_eq!(state.place, place);
        assert_eq!(
            state.line_hints,
            BTreeMap::from([
                (0, vec![LineHint::Fill(StyleId(7))]),
                (1, vec![LineHint::Fill(StyleId(8))]),
            ]),
            "a line without hints has no entry"
        );

        state.apply_delta(ViewDelta {
            view: ViewId(1),
            version: 2,
            place,
            truncate: Some(1),
            lines: vec![line(0, vec![])],
            cursors: vec![],
        });
        assert!(state.line_hints.is_empty(), "{:?}", state.line_hints);
    }

    #[test]
    fn handshake_failure_surfaces_disconnect() {
        let (client_t, server_t) = in_process();
        // Drop the server end: the Hello send or recv fails as Disconnected.
        drop(server_t);
        let err = Client::connect(client_t, "test").unwrap_err();
        assert!(matches!(err, ClientError::Disconnected));
    }

    fn snapshot_for(view: ViewId) -> ServerNotification {
        ServerNotification::ViewSnapshot(ViewSnapshot {
            view,
            version: 1,
            place: Place {
                lines: 100,
                ..Place::default()
            },
            lines: vec![],
            cursors: vec![],
        })
    }

    #[test]
    fn detach_flips_focus_back_to_own_view() {
        let (client_t, server_t) = in_process();
        // A fake server driving just enough of the handshake/mirror/detach
        // sequence to exercise `Client::detach` end to end within this crate
        // (a real detach round trip through `iota-server` is out of scope here).
        let fake_server = std::thread::spawn(move || {
            let FromClient::Request {
                id,
                request: ClientRequest::Hello { .. },
            } = server_t.recv().unwrap()
            else {
                unreachable!("expected Hello");
            };
            server_t
                .send(FromServer::Response {
                    id,
                    result: Ok(ServerResponse::Hello(HelloResult {
                        server_name: "test".to_owned(),
                        version: PROTOCOL_VERSION,
                    })),
                })
                .unwrap();
            server_t
                .send(FromServer::Notification(snapshot_for(ViewId(1))))
                .unwrap();

            let FromClient::Request {
                id,
                request: ClientRequest::AttachView { .. },
            } = server_t.recv().unwrap()
            else {
                unreachable!("expected AttachView");
            };
            server_t
                .send(FromServer::Response {
                    id,
                    result: Ok(ServerResponse::AttachView { view: ViewId(2) }),
                })
                .unwrap();
            server_t
                .send(FromServer::Notification(snapshot_for(ViewId(2))))
                .unwrap();

            // Detach is fire-and-forget (P4-17): only a notification arrives,
            // no response is expected or sent.
            let FromClient::Notification(ClientNotification::DetachView { view }) =
                server_t.recv().unwrap()
            else {
                unreachable!("expected DetachView");
            };
            view
        });

        let mut client = Client::connect(client_t, "test").unwrap();
        assert_eq!(client.primary_view().unwrap().0, ViewId(1));

        client.mirror().unwrap();
        assert_eq!(client.primary_view().unwrap().0, ViewId(2));

        client.detach().unwrap();
        // No round trip: focus flips immediately, before the server ever sees
        // the notification the assertion below waits on.
        assert_eq!(client.primary_view().unwrap().0, ViewId(1));

        // The advisory `view` field names the view being left (the mirror).
        assert_eq!(fake_server.join().unwrap(), ViewId(2));
    }

    #[test]
    fn resize_and_wheel_emit_expected_notifications() {
        let (client_t, server_t) = in_process();
        let fake_server = std::thread::spawn(move || {
            let FromClient::Request {
                id,
                request: ClientRequest::Hello { .. },
            } = server_t.recv().unwrap()
            else {
                unreachable!("expected Hello");
            };
            server_t
                .send(FromServer::Response {
                    id,
                    result: Ok(ServerResponse::Hello(HelloResult {
                        server_name: "test".to_owned(),
                        version: PROTOCOL_VERSION,
                    })),
                })
                .unwrap();
            server_t
                .send(FromServer::Notification(snapshot_for(ViewId(1))))
                .unwrap();

            let FromClient::Notification(ClientNotification::Resize { width, height }) =
                server_t.recv().unwrap()
            else {
                unreachable!("expected Resize");
            };
            assert_eq!((width, height), (80, 23));

            // The first scroll goes out against the handshake's snapshot, the
            // second after a render that moved the version and the placement.
            assert_eq!(
                server_t.recv().unwrap(),
                FromClient::Notification(ClientNotification::ViewportMoved {
                    view: ViewId(1),
                    serial: 1,
                    version: 1,
                    placement: 0,
                    first_line: 5,
                    line_count: 23,
                    by_user: true,
                })
            );
            server_t
                .send(FromServer::Notification(ServerNotification::ViewDelta(
                    ViewDelta {
                        view: ViewId(1),
                        version: 2,
                        place: Place {
                            top_line: 5,
                            placement: 4,
                            following: false,
                            report: 1,
                            lines: 100,
                        },
                        truncate: None,
                        lines: vec![],
                        cursors: vec![],
                    },
                )))
                .unwrap();
            assert_eq!(
                server_t.recv().unwrap(),
                FromClient::Notification(ClientNotification::ViewportMoved {
                    view: ViewId(1),
                    serial: 2,
                    version: 2,
                    placement: 4,
                    first_line: 8,
                    line_count: 23,
                    by_user: true,
                })
            );
            server_t
                .send(FromServer::Notification(snapshot_for(ViewId(2))))
                .unwrap();
            // Serials count per view.
            let FromClient::Notification(ClientNotification::ViewportMoved {
                view, serial, ..
            }) = server_t.recv().unwrap()
            else {
                unreachable!("expected ViewportMoved");
            };
            assert_eq!((view, serial), (ViewId(2), 1));
        });

        let mut client = Client::connect(client_t, "test").unwrap();
        client.resize(80, 23).unwrap();
        let wheel = |client: &Client, view, rows| {
            let turned = unwrapped(client.view(view).unwrap(), 23, |g| {
                client.wheel(view, rows, g)
            });
            assert!(turned.unwrap());
        };
        wheel(&client, ViewId(1), 5);
        client.tick().unwrap();
        assert_eq!(client.top_line(ViewId(1)), 5);
        wheel(&client, ViewId(1), 3);
        client.tick().unwrap();
        wheel(&client, ViewId(2), 0);

        fake_server.join().unwrap();
    }

    /// A client whose view 1 was rendered with `lines` at version 3, the caret
    /// at the start of line `caret` and the window following it from line 0.
    fn connect_following(lines: &[&str], caret: u64) -> (Client, ServerTransport) {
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
        let count = lines.len() as u64;
        let lines = (0..).zip(lines).map(|(line, text)| LineUpdate {
            line,
            spans: vec![StyledSpan {
                text: (*text).to_owned(),
                style: StyleId(0),
            }],
            hints: vec![],
        });
        server_t
            .send(FromServer::Notification(ServerNotification::ViewSnapshot(
                ViewSnapshot {
                    view: ViewId(1),
                    version: 3,
                    place: Place {
                        top_line: 0,
                        placement: 1,
                        following: true,
                        report: 0,
                        lines: count,
                    },
                    lines: lines.collect(),
                    cursors: vec![CursorMarker {
                        line: caret,
                        column: 0,
                        primary: true,
                    }],
                },
            )))
            .unwrap();
        let client = Client::connect(client_t, "test").unwrap();
        assert!(matches!(
            server_t.recv().unwrap(),
            FromClient::Request { .. }
        ));
        (client, server_t)
    }

    /// The answer to report `report`: view 1 at `top_line`, no longer following.
    fn answer_at(top_line: u64, report: u64) -> FromServer {
        FromServer::Notification(ServerNotification::ViewDelta(ViewDelta {
            view: ViewId(1),
            version: 3,
            place: Place {
                top_line,
                placement: 1,
                following: false,
                report,
                lines: 4,
            },
            truncate: None,
            lines: vec![],
            cursors: vec![],
        }))
    }

    #[test]
    fn a_window_is_laid_out_from_the_clients_own_lines() {
        // At four cells a row: 1, 3, 2 and 1 rows.
        let (mut client, server_t) = connect_following(&["a", "abcdefghij", "abcdef", "b"], 3);
        let view = ViewId(1);
        // The rows and the caret are read from the client that is being moved.
        let on = |client: &Client, act: &dyn Fn(&Geometry) -> bool| {
            let row_count = |line| {
                let state = client.view(view)?;
                state.lines.get(&line)?;
                let cells = state.line_text(line).chars().count() as u32;
                Some(cells.div_ceil(4).max(1))
            };
            let caret = client.view(view).and_then(ViewState::primary_cursor);
            act(&Geometry {
                rows: 4,
                row_count: &row_count,
                caret: caret.map(|caret| (caret.line, 0)),
                reports: true,
            })
        };
        let first = |client: &Client| client.layout_of(view).unwrap().first();
        let at = |line, row| RowRef { line, row };
        let moved = |serial, first_line, line_count, by_user| {
            FromClient::Notification(ClientNotification::ViewportMoved {
                view,
                serial,
                version: 3,
                placement: 1,
                first_line,
                line_count,
                by_user,
            })
        };

        let painted = client.revision();
        assert!(on(&client, &|g| client.settle(view, g).unwrap()));
        assert_eq!(first(&client), at(1, 2));
        assert_ne!(client.revision(), painted, "the position moved");
        assert_eq!(server_t.recv().unwrap(), moved(1, 1, 3, false));

        let painted = client.revision();
        assert!(!on(&client, &|g| client.settle(view, g).unwrap()));
        assert_eq!(client.revision(), painted, "nothing moved");

        assert!(on(&client, &|g| client.wheel(view, -2, g).unwrap()));
        assert_eq!(first(&client), at(1, 0));
        assert_ne!(client.revision(), painted);
        assert_eq!(server_t.recv().unwrap(), moved(2, 1, 2, true));

        // A turn at the top is reported, though there is nothing to repaint.
        assert!(on(&client, &|g| client.wheel(view, -9, g).unwrap()));
        assert_eq!(server_t.recv().unwrap(), moved(3, 0, 2, true));
        let painted = client.revision();
        assert!(on(&client, &|g| client.wheel(view, -9, g).unwrap()));
        assert_eq!(server_t.recv().unwrap(), moved(4, 0, 2, true));
        assert_eq!(client.revision(), painted);

        server_t.send(answer_at(1, 2)).unwrap();
        client.tick().unwrap();
        assert_eq!(first(&client), at(0, 0), "a later turn is unanswered");
        server_t.send(answer_at(1, 4)).unwrap();
        client.tick().unwrap();
        assert_eq!(first(&client), at(1, 0));
    }

    /// A file of 100 lines as the server shows it unwrapped: a window's height
    /// of lines from its place, and no other.
    struct UnwrappedFile {
        client: Client,
        server_t: ServerTransport,
        height: u32,
    }

    impl UnwrappedFile {
        const LINES: u64 = 100;

        fn open(height: u32, top_line: u64) -> Self {
            let (client, server_t) = connect_following(&["a"], 0);
            let mut file = UnwrappedFile {
                client,
                server_t,
                height,
            };
            file.render(top_line, 0);
            file
        }

        fn render(&mut self, top_line: u64, report: u64) {
            let end = (top_line + u64::from(self.height)).min(Self::LINES);
            let lines = (top_line..end).map(|line| LineUpdate {
                line,
                spans: vec![],
                hints: vec![],
            });
            let snapshot = ViewSnapshot {
                view: ViewId(1),
                version: 3,
                place: Place {
                    top_line,
                    placement: 1,
                    following: false,
                    report,
                    lines: Self::LINES,
                },
                lines: lines.collect(),
                cursors: vec![],
            };
            self.server_t
                .send(FromServer::Notification(ServerNotification::ViewSnapshot(
                    snapshot,
                )))
                .unwrap();
            self.client.tick().unwrap();
        }

        /// Turn the wheel, and return the first line it leads to.
        fn wheel(&self, rows: i64) -> u64 {
            let view = self.client.view(ViewId(1)).unwrap();
            let turned = unwrapped(view, self.height, |g| self.client.wheel(ViewId(1), rows, g));
            assert!(turned.unwrap());
            self.first()
        }

        fn first(&self) -> u64 {
            self.client.layout_of(ViewId(1)).unwrap().first().line
        }

        /// Handle the oldest turn not yet answered, as the server does.
        fn answer(&mut self) {
            let FromClient::Notification(ClientNotification::ViewportMoved {
                serial,
                first_line,
                ..
            }) = self.server_t.recv().unwrap()
            else {
                unreachable!("expected ViewportMoved");
            };
            self.render(first_line.min(Self::LINES - 1), serial);
        }
    }

    /// A view that wraps has lines to show at once; any other waits for them.
    #[test]
    fn only_a_wrapped_view_is_painted_where_an_unanswered_wheel_left_it() {
        let top = |line| RowRef { line, row: 0 };
        for (hints, shown) in [(vec![], 50), (vec![ViewHint::Wrap], 53)] {
            let mut file = UnwrappedFile::open(24, 50);
            file.client.views.get_mut(&ViewId(1)).unwrap().hints = hints;
            assert_eq!(file.client.top_row(ViewId(1)), top(50));
            file.wheel(3);
            assert_eq!(file.client.top_row(ViewId(1)), top(shown));
            file.answer();
            assert_eq!(file.client.top_row(ViewId(1)), top(53));
        }
    }

    #[test]
    fn an_unwrapped_window_scrolls_up_past_the_lines_it_holds() {
        for height in [1, 24] {
            let mut file = UnwrappedFile::open(height, 50);
            assert_eq!(file.wheel(-3), 47, "{height} rows");
            file.answer();
            assert_eq!(file.first(), 47);
            assert_eq!(file.wheel(-90), 0);
            file.answer();
            assert_eq!(file.first(), 0);
        }
    }

    #[test]
    fn turns_of_the_wheel_add_up_before_the_first_is_answered() {
        for height in [1, 24] {
            let mut file = UnwrappedFile::open(height, 50);
            file.wheel(3);
            assert_eq!(file.wheel(3), 56, "{height} rows");
            file.answer();
            assert_eq!(file.first(), 56);
            file.answer();
            assert_eq!(file.first(), 56);
        }
    }

    /// The lines of the new place come with the answer. Until then the window is
    /// painted with the ones it has.
    #[test]
    fn a_turn_is_painted_when_its_lines_arrive() {
        let mut file = UnwrappedFile::open(24, 50);
        let painted = |file: &UnwrappedFile| file.client.top_line(ViewId(1));
        file.wheel(30);
        file.wheel(30);
        assert_eq!((painted(&file), file.first()), (50, 99));
        file.answer();
        assert_eq!(painted(&file), 80);
        file.answer();
        assert_eq!(painted(&file), 99);
    }

    #[test]
    fn the_wheel_brings_the_last_line_to_the_top_and_no_further() {
        let mut file = UnwrappedFile::open(24, 76);
        assert_eq!(file.wheel(3), 79);
        file.answer();
        for expected in [87, 95, 99, 99] {
            assert_eq!(file.wheel(8), expected);
        }
        for _ in 0..4 {
            file.answer();
            assert_eq!(file.first(), 99);
        }
        assert_eq!(file.wheel(8), 99);
        assert_eq!(file.wheel(-3), 96);
    }

    /// A window that is full has nothing to show where the text ends, even when
    /// its last row is the last line.
    #[test]
    fn turns_past_the_end_do_not_use_up_a_turn_back() {
        for top_line in [50, 76] {
            let mut file = UnwrappedFile::open(24, top_line);
            for _ in 0..9 {
                file.wheel(8);
            }
            assert_eq!(file.first(), 99, "from {top_line}");
            assert_eq!(file.wheel(-3), 96, "from {top_line}");
            for _ in 0..10 {
                file.answer();
                assert_eq!(file.first(), 96, "from {top_line}");
            }
        }
    }

    #[test]
    fn every_report_of_a_view_counts_up_from_the_last() {
        let (mut client, server_t) = connect_following(&["a", "b", "c"], 0);
        let g = Geometry {
            rows: 2,
            row_count: &|line| (line < 3).then_some(1),
            caret: Some((0, 0)),
            reports: true,
        };
        let serial = || match server_t.recv().unwrap() {
            FromClient::Notification(ClientNotification::ViewportMoved { serial, .. }) => serial,
            other => unreachable!("expected ViewportMoved, got {other:?}"),
        };
        client.settle(ViewId(1), &g).unwrap();
        assert_eq!(serial(), 1);
        client.wheel(ViewId(1), 1, &g).unwrap();
        assert_eq!(serial(), 2);
        // An answer does not start the count over.
        server_t.send(answer_at(1, 2)).unwrap();
        client.tick().unwrap();
        client.wheel(ViewId(1), 1, &g).unwrap();
        assert_eq!(serial(), 3);
    }

    #[test]
    fn a_view_never_rendered_has_no_position() {
        let (client, _server_t) = connect_following(&["a"], 0);
        let g = Geometry {
            rows: 2,
            row_count: &|_| Some(1),
            caret: None,
            reports: true,
        };
        assert!(client.layout_of(ViewId(9)).is_none());
        assert!(!client.settle(ViewId(9), &g).unwrap());
        assert!(!client.wheel(ViewId(9), 3, &g).unwrap());
    }

    /// Handshakes a fake server that then issues one `ServerRequest::Prompt`
    /// and expects an answer, sending a terminal render afterward so the
    /// caller's `tick()` returns.
    fn connect_and_prompt(
        message: &'static str,
        default: Option<&'static str>,
        expected: ClientResponse,
    ) -> (Client, std::thread::JoinHandle<()>) {
        let (client_t, server_t) = in_process();
        let fake_server = std::thread::spawn(move || {
            let FromClient::Request {
                id,
                request: ClientRequest::Hello { .. },
            } = server_t.recv().unwrap()
            else {
                unreachable!("expected Hello");
            };
            server_t
                .send(FromServer::Response {
                    id,
                    result: Ok(ServerResponse::Hello(HelloResult {
                        server_name: "test".to_owned(),
                        version: PROTOCOL_VERSION,
                    })),
                })
                .unwrap();
            server_t
                .send(FromServer::Notification(snapshot_for(ViewId(1))))
                .unwrap();

            let req_id = RequestId(100);
            server_t
                .send(FromServer::Request {
                    id: req_id,
                    request: ServerRequest::Prompt {
                        message: message.to_owned(),
                        default: default.map(str::to_owned),
                    },
                })
                .unwrap();
            let FromClient::Response { id, response } = server_t.recv().unwrap() else {
                unreachable!("expected a Response to the Prompt request");
            };
            assert_eq!(id, req_id);
            assert_eq!(response, expected);

            // Terminal render so the caller's `tick()` (blocked processing the
            // Prompt request above) returns.
            server_t
                .send(FromServer::Notification(snapshot_for(ViewId(1))))
                .unwrap();
        });

        (Client::connect(client_t, "test").unwrap(), fake_server)
    }

    #[test]
    fn registered_prompt_handler_answers() {
        let (mut client, fake_server) = connect_and_prompt(
            "path?",
            None,
            ClientResponse::Prompt {
                answer: Some("answer.txt".to_owned()),
            },
        );
        client.on_prompt(|message, default| {
            assert_eq!(message, "path?");
            assert_eq!(default, None);
            Some("answer.txt".to_owned())
        });
        client.tick().unwrap();
        fake_server.join().unwrap();
    }

    #[test]
    fn unregistered_prompt_still_declines() {
        // No handler registered (P4-23 default): behavior-identical to
        // pre-F-5 auto-decline.
        let (mut client, fake_server) =
            connect_and_prompt("path?", None, ClientResponse::Prompt { answer: None });
        client.tick().unwrap();
        fake_server.join().unwrap();
    }

    #[test]
    fn mode_cursor_style_layout_and_view_info_notifications_populate_caches() {
        let (client_t, server_t) = in_process();
        let fake_server = std::thread::spawn(move || {
            let FromClient::Request {
                id,
                request: ClientRequest::Hello { .. },
            } = server_t.recv().unwrap()
            else {
                unreachable!("expected Hello");
            };
            server_t
                .send(FromServer::Response {
                    id,
                    result: Ok(ServerResponse::Hello(HelloResult {
                        server_name: "test".to_owned(),
                        version: PROTOCOL_VERSION,
                    })),
                })
                .unwrap();
            server_t
                .send(FromServer::Notification(snapshot_for(ViewId(1))))
                .unwrap();

            server_t
                .send(FromServer::Notification(ServerNotification::ModeChanged {
                    view: ViewId(1),
                    mode: "insert".to_owned(),
                }))
                .unwrap();
            server_t
                .send(FromServer::Notification(ServerNotification::CursorStyle {
                    view: ViewId(1),
                    style: CursorStyle {
                        shape: CursorShape::Bar,
                        blink: true,
                    },
                }))
                .unwrap();
            server_t
                .send(FromServer::Notification(ServerNotification::LayoutUpdate(
                    Layout {
                        windows: vec![Window {
                            id: WindowId(0),
                            view: ViewId(1),
                            x: 0,
                            y: 0,
                            width: 80,
                            height: 24,
                        }],
                        focused: ViewId(1),
                    },
                )))
                .unwrap();
            server_t
                .send(FromServer::Notification(ServerNotification::ViewInfo(
                    ViewInfo {
                        view: ViewId(1),
                        path: Some("/tmp/example.txt".to_owned()),
                        name: Some("example".to_owned()),
                        hints: vec![ViewHint::Wrap],
                    },
                )))
                .unwrap();

            // Terminal render so the caller's `tick()` returns.
            server_t
                .send(FromServer::Notification(snapshot_for(ViewId(1))))
                .unwrap();
        });

        let mut client = Client::connect(client_t, "test").unwrap();
        client.tick().unwrap();

        assert_eq!(client.mode(ViewId(1)), Some("insert"));
        assert_eq!(
            client.cursor_style(ViewId(1)),
            Some(CursorStyle {
                shape: CursorShape::Bar,
                blink: true,
            })
        );
        assert_eq!(client.layout().unwrap().windows.len(), 1);
        assert_eq!(client.layout().unwrap().windows[0].view, ViewId(1));
        assert_eq!(
            client.view(ViewId(1)).unwrap().path.as_deref(),
            Some("/tmp/example.txt"),
            "ViewInfo populates the view's cached path"
        );
        assert_eq!(
            client.view(ViewId(1)).unwrap().name.as_deref(),
            Some("example")
        );
        assert_eq!(client.view(ViewId(1)).unwrap().hints, vec![ViewHint::Wrap]);

        fake_server.join().unwrap();
    }

    #[test]
    fn click_emits_expected_mouse_notification() {
        let (client_t, server_t) = in_process();
        let fake_server = std::thread::spawn(move || {
            let FromClient::Request {
                id,
                request: ClientRequest::Hello { .. },
            } = server_t.recv().unwrap()
            else {
                unreachable!("expected Hello");
            };
            server_t
                .send(FromServer::Response {
                    id,
                    result: Ok(ServerResponse::Hello(HelloResult {
                        server_name: "test".to_owned(),
                        version: PROTOCOL_VERSION,
                    })),
                })
                .unwrap();
            server_t
                .send(FromServer::Notification(snapshot_for(ViewId(1))))
                .unwrap();

            let FromClient::Notification(ClientNotification::Mouse(mouse)) =
                server_t.recv().unwrap()
            else {
                unreachable!("expected Mouse");
            };
            assert_eq!(mouse.kind, MouseKind::Press(MouseButton::Left));
            assert_eq!(mouse.view, ViewId(1));
            assert_eq!((mouse.line, mouse.col), (70_000, 7));
            assert_eq!(mouse.modifiers, Modifiers::NONE);
        });

        let client = Client::connect(client_t, "test").unwrap();
        client.click(ViewId(1), 70_000, 7).unwrap();

        fake_server.join().unwrap();
    }

    #[test]
    fn a_panel_click_carries_the_serial_that_was_painted() {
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
        server_t
            .send(FromServer::Notification(snapshot_for(ViewId(1))))
            .unwrap();
        let mut client = Client::connect(client_t, "test").unwrap();
        // The handshake's `Hello`.
        server_t.try_recv().unwrap();

        server_t
            .send(FromServer::Notification(ServerNotification::PanelUpdate(
                Panel {
                    view: ViewId(1),
                    serial: 6,
                    anchor: iota_protocol::PanelAnchor::EchoArea,
                    rows: vec![],
                    selected: None,
                },
            )))
            .unwrap();
        client.drain().unwrap();
        // The panel with serial 5 is still on screen.
        client.panel_click(ViewId(1), 5, 2, 3).unwrap();
        assert_eq!(
            server_t.try_recv().unwrap(),
            Some(FromClient::Notification(ClientNotification::PanelClick {
                view: ViewId(1),
                serial: 5,
                row: 2,
                col: 3,
                kind: MouseKind::Press(MouseButton::Left),
                modifiers: Modifiers::NONE,
            }))
        );
    }

    #[test]
    fn forwarded_messages_apply_like_a_drain() {
        let (client_t, server_t) = in_process();
        let fake_server = std::thread::spawn(move || {
            let FromClient::Request {
                id,
                request: ClientRequest::Hello { .. },
            } = server_t.recv().unwrap()
            else {
                unreachable!("expected Hello");
            };
            server_t
                .send(FromServer::Response {
                    id,
                    result: Ok(ServerResponse::Hello(HelloResult {
                        server_name: "test".to_owned(),
                        version: PROTOCOL_VERSION,
                    })),
                })
                .unwrap();
            server_t
                .send(FromServer::Notification(snapshot_for(ViewId(1))))
                .unwrap();

            // Pushed after the handshake render: what a background task (an
            // async highlight, a status change) would emit unprompted. The
            // GU-5 forwarder path must deliver these without a `tick`.
            server_t
                .send(FromServer::Notification(ServerNotification::StatusUpdate {
                    text: "ready".to_owned(),
                }))
                .unwrap();
            server_t
                .send(FromServer::Notification(ServerNotification::Shutdown))
                .unwrap();
        });

        let mut client = Client::connect(client_t, "test").unwrap();
        fake_server.join().unwrap();

        // The forwarder role: consume from the clone, apply on "the loop
        // thread". `Client::connect` already pumped through the handshake
        // render, so the clone sees exactly the two later pushes, in order.
        let rx = client.inbound_receiver();
        let first = rx.recv().unwrap();
        let second = rx.recv().unwrap();
        client.apply_message(first).unwrap();
        assert_eq!(client.status(), "ready");
        assert!(client.is_running());
        client.apply_message(second).unwrap();
        assert!(
            !client.is_running(),
            "Shutdown applies through apply_message"
        );
    }

    #[test]
    fn clear_message_empties_cache() {
        let (client_t, server_t) = in_process();
        let fake_server = std::thread::spawn(move || {
            let FromClient::Request {
                id,
                request: ClientRequest::Hello { .. },
            } = server_t.recv().unwrap()
            else {
                unreachable!("expected Hello");
            };
            server_t
                .send(FromServer::Response {
                    id,
                    result: Ok(ServerResponse::Hello(HelloResult {
                        server_name: "test".to_owned(),
                        version: PROTOCOL_VERSION,
                    })),
                })
                .unwrap();
            server_t
                .send(FromServer::Notification(snapshot_for(ViewId(1))))
                .unwrap();
            server_t
                .send(FromServer::Notification(ServerNotification::MessageArea {
                    text: "saved".to_owned(),
                }))
                .unwrap();
            // Terminal render so the caller's `tick()` returns.
            server_t
                .send(FromServer::Notification(snapshot_for(ViewId(1))))
                .unwrap();
        });

        let mut client = Client::connect(client_t, "test").unwrap();
        client.tick().unwrap();
        assert_eq!(client.message(), "saved");

        // No wire traffic (G4-8): a local cache reset only.
        client.clear_message();
        assert_eq!(client.message(), "");

        fake_server.join().unwrap();
    }
}
