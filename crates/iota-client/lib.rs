//! `iota-client`: the shared client-side transport wrapper and state cache.
//!
//! A [`Client`] owns one connection's [`ClientTransport`], performs the `Hello`
//! handshake, and maintains a read model of what the server has rendered — a
//! per-view [`ViewState`] updated from `ViewSnapshot`/`ViewDelta` notifications.
//! Concrete clients (the debug client, the TUI) drive input and render the
//! cache; they never interpret editor semantics, which live on the server.
//!
//! Per Protocol Discipline (Rule 2), this crate depends only on `iota-protocol`.

use std::collections::{BTreeMap, HashMap};

use iota_protocol::{
    ClientNotification, ClientRequest, ClientResponse, ClientTransport, CursorMarker, Disconnected,
    FromClient, FromServer, KeyEvent, PROTOCOL_VERSION, ProtocolError, ProtocolVersion, RequestId,
    ServerNotification, ServerRequest, ServerResponse, Style, StyleId, StyledSpan, ViewDelta,
    ViewId, ViewSnapshot,
};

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

/// The client's read model of one view, rebuilt from server render messages.
#[derive(Debug, Clone, Default)]
pub struct ViewState {
    /// The buffer version this state reflects.
    pub version: u64,
    /// Logical index of the topmost visible line.
    pub top_line: u64,
    /// Visible lines by logical index (a sparse map; deltas patch individual
    /// entries, snapshots replace the set).
    pub lines: BTreeMap<u64, Vec<StyledSpan>>,
    /// The view's cursor set as of the last render.
    pub cursors: Vec<CursorMarker>,
}

impl ViewState {
    fn apply_snapshot(&mut self, snapshot: ViewSnapshot) {
        self.version = snapshot.version;
        self.top_line = snapshot.top_line;
        self.lines = snapshot
            .lines
            .into_iter()
            .map(|line| (line.line, line.spans))
            .collect();
        self.cursors = snapshot.cursors;
    }

    fn apply_delta(&mut self, delta: ViewDelta) {
        self.version = delta.version;
        if let Some(scroll) = delta.scroll {
            self.top_line = self.top_line.saturating_add_signed(scroll);
        }
        if let Some(truncate) = delta.truncate {
            // The buffer shrank: drop cached lines past its new end.
            self.lines.split_off(&truncate);
        }
        for line in delta.lines {
            self.lines.insert(line.line, line.spans);
        }
        self.cursors = delta.cursors;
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
#[derive(Debug)]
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
    /// rather than waiting for the server to confirm.
    pub fn detach(&mut self) -> Result<(), ClientError> {
        // `view` is advisory (like AttachView's, F-3): detach always means
        // "back to own view," so the server doesn't need it to resolve the
        // target. Send the currently focused view for symmetry with mirror.
        let view = self.primary_view().map(|(id, _)| id).unwrap_or(ViewId(0));
        self.notify(ClientNotification::DetachView { view })?;
        // The first view ever announced is this connection's own (from
        // Hello); subsequent views (e.g. a mirrored one) were appended after.
        self.focused = self.view_order.first().copied();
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

    fn process(&mut self, message: FromServer) -> Result<(), ClientError> {
        match message {
            FromServer::Notification(notification) => self.apply(notification),
            FromServer::Request { id, request } => self.answer(id, request)?,
            // The skeleton issues only Hello as a request; a stray late response
            // is ignored rather than treated as fatal.
            FromServer::Response { .. } => {}
        }
        Ok(())
    }

    fn apply(&mut self, notification: ServerNotification) {
        match notification {
            ServerNotification::ViewSnapshot(snapshot) => {
                let view = snapshot.view;
                self.focused = Some(view);
                self.view_state_mut(view).apply_snapshot(snapshot);
            }
            ServerNotification::ViewDelta(delta) => {
                let view = delta.view;
                self.focused = Some(view);
                self.view_state_mut(view).apply_delta(delta);
            }
            ServerNotification::StatusUpdate { text } => self.status = text,
            ServerNotification::MessageArea { text } => self.message = text,
            ServerNotification::Shutdown => self.running = false,
            // Extends the palette; entries not listed are unchanged.
            ServerNotification::StyleTable(update) => self.styles.extend(update.entries),
            // Modes, cursor shape, and layout are not yet rendered by the
            // crude client; they are accepted and ignored.
            ServerNotification::ModeChanged { .. }
            | ServerNotification::CursorStyle { .. }
            | ServerNotification::LayoutUpdate(_) => {}
        }
    }

    /// Auto-answer a server request. The crude client owns no clipboard or modal
    /// UI, so it declines cleanly rather than leaving the server waiting.
    fn answer(&self, id: RequestId, request: ServerRequest) -> Result<(), ClientError> {
        let response = match request {
            ServerRequest::ClipboardRead { .. } => ClientResponse::Clipboard { text: None },
            ServerRequest::Prompt { .. } => ClientResponse::Prompt { answer: None },
            ServerRequest::ClipboardWrite { .. } => ClientResponse::Ack,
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

    /// Whether the server is still up (cleared by a `Shutdown` notification).
    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn view(&self, view: ViewId) -> Option<&ViewState> {
        self.views.get(&view)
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
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use iota_protocol::{HelloResult, LineUpdate, StyleId, in_process};

    #[test]
    fn delta_patches_cached_lines() {
        let mut state = ViewState::default();
        state.apply_snapshot(ViewSnapshot {
            view: ViewId(1),
            version: 1,
            top_line: 0,
            lines: vec![LineUpdate {
                line: 0,
                spans: vec![StyledSpan {
                    text: "hello".to_owned(),
                    style: StyleId(0),
                }],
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
            scroll: None,
            truncate: None,
            lines: vec![LineUpdate {
                line: 0,
                spans: vec![StyledSpan {
                    text: "hello world".to_owned(),
                    style: StyleId(0),
                }],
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
        };
        state.apply_snapshot(ViewSnapshot {
            view: ViewId(1),
            version: 1,
            top_line: 0,
            lines: vec![line(0, "one"), line(1, "two"), line(2, "three")],
            cursors: vec![],
        });

        // A structural delete joined lines 0 and 1: the buffer now has two
        // lines, and the stale cached line 2 must go.
        state.apply_delta(ViewDelta {
            view: ViewId(1),
            version: 2,
            scroll: None,
            truncate: Some(2),
            lines: vec![line(0, "onetwo"), line(1, "three")],
            cursors: vec![],
        });
        assert_eq!(state.line_text(0), "onetwo");
        assert_eq!(state.line_text(1), "three");
        assert!(!state.lines.contains_key(&2));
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
            top_line: 0,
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
}
