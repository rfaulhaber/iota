//! `iota-server`: the editor server — the single owner of all state.
//!
//! [`serve`] drives one connection's [`ServerTransport`]: it owns an
//! [`Editor`](iota_core::editor::Editor), interprets client input, and pushes
//! render messages back. It is the *only* place that maps connection-scoped wire
//! ids ([`iota_protocol::ViewId`]) to `iota-core` slotmap keys — clients never
//! see a core type (Protocol Discipline Rule 1).
//!
//! The current loop is synchronous and single-connection: a deliberate walking
//! skeleton, not the final two-domain async server. Input interpretation lives
//! in [`dispatch`] as an explicit placeholder for the Lua dispatcher (D7).

mod dispatch;
mod render;

use std::collections::HashMap;

use iota_core::editor::Editor;
use iota_core::view::ViewId as CoreViewId;
use iota_protocol::{
    ClientNotification, ClientRequest, Disconnected, FromClient, FromServer, HelloResult,
    PROTOCOL_VERSION, ProtocolError, RequestId, ServerNotification, ServerResponse, ServerTransport,
    ViewId as WireViewId,
};

/// Run the server loop for one connection until the client leaves, asks to
/// quit, or the transport disconnects.
pub fn serve(mut editor: Editor, transport: ServerTransport) -> Result<(), Disconnected> {
    let mut conn = Connection::new();
    loop {
        let message = match transport.recv() {
            Ok(message) => message,
            Err(Disconnected) => return Ok(()),
        };
        match message {
            FromClient::Request { id, request } => {
                handle_request(&mut editor, &mut conn, &transport, id, request)?;
            }
            FromClient::Notification(notification) => {
                match handle_notification(&mut editor, &mut conn, &transport, notification)? {
                    Flow::Continue => render_focused(&editor, &conn, &transport)?,
                    Flow::Quit => {
                        transport.send(FromServer::Notification(ServerNotification::Shutdown))?;
                        return Ok(());
                    }
                }
            }
            // The client only answers our requests; the skeleton issues none, so
            // a stray response is ignored.
            FromClient::Response { .. } => {}
        }
    }
}

/// Per-connection wire-id ↔ core-id translation and viewport state.
struct Connection {
    next_wire_view: u64,
    views: HashMap<WireViewId, CoreViewId>,
    focused: Option<WireViewId>,
    /// Viewport height in lines (updated by `Resize`).
    height: u64,
}

impl Connection {
    fn new() -> Self {
        Self {
            next_wire_view: 0,
            views: HashMap::new(),
            focused: None,
            height: 24,
        }
    }

    fn register_view(&mut self, core: CoreViewId) -> WireViewId {
        let id = WireViewId(self.next_wire_view);
        self.next_wire_view += 1;
        self.views.insert(id, core);
        id
    }

    fn focused_core(&self) -> Option<(WireViewId, CoreViewId)> {
        let wire = self.focused?;
        self.views.get(&wire).map(|&core| (wire, core))
    }
}

enum Flow {
    Continue,
    Quit,
}

fn handle_request(
    editor: &mut Editor,
    conn: &mut Connection,
    transport: &ServerTransport,
    id: RequestId,
    request: ClientRequest,
) -> Result<(), Disconnected> {
    match request {
        ClientRequest::Hello {
            client_name,
            version,
        } => {
            if !PROTOCOL_VERSION.is_compatible_with(version) {
                return transport.send(FromServer::Response {
                    id,
                    result: Err(ProtocolError::IncompatibleVersion {
                        server: PROTOCOL_VERSION,
                        client: version,
                    }),
                });
            }
            log::info!("client {client_name:?} connected (protocol {version:?})");

            let buffer = editor.create_buffer_from_text("");
            let core_view = match editor.open_view(buffer) {
                Ok(view) => view,
                Err(err) => {
                    log::error!("failed to open initial view: {err}");
                    return transport.send(FromServer::Response {
                        id,
                        result: Err(ProtocolError::BadRequest("failed to open view".to_owned())),
                    });
                }
            };
            let wire_view = conn.register_view(core_view);
            conn.focused = Some(wire_view);

            transport.send(FromServer::Response {
                id,
                result: Ok(ServerResponse::Hello(HelloResult {
                    server_name: "iota".to_owned(),
                    version: PROTOCOL_VERSION,
                })),
            })?;
            transport.send(FromServer::Notification(ServerNotification::StyleTable(
                render::default_style_table(),
            )))?;
            render_focused(editor, conn, transport)
        }
        ClientRequest::AttachView { .. } => transport.send(FromServer::Response {
            id,
            result: Err(ProtocolError::BadRequest(
                "view attach is not supported by the skeleton server".to_owned(),
            )),
        }),
    }
}

fn handle_notification(
    editor: &mut Editor,
    conn: &mut Connection,
    transport: &ServerTransport,
    notification: ClientNotification,
) -> Result<Flow, Disconnected> {
    let Some((_, core_view)) = conn.focused_core() else {
        // No focused view yet (client misbehaved): nothing to do.
        return Ok(Flow::Continue);
    };

    match notification {
        ClientNotification::Key(key) => dispatch::key(editor, core_view, key),
        ClientNotification::TextInput { text } => dispatch::insert_text(editor, core_view, &text),
        ClientNotification::Resize { height, .. } => conn.height = u64::from(height).max(1),
        ClientNotification::ViewportMoved { view, top_line } => {
            if let Some(&core) = conn.views.get(&view) {
                set_scroll(editor, core, top_line);
            }
        }
        ClientNotification::ExecuteCommand { command, args } => {
            return execute_command(editor, core_view, transport, &command, &args);
        }
        ClientNotification::Goodbye => return Ok(Flow::Quit),
        ClientNotification::Mouse(_) | ClientNotification::DetachView { .. } => {}
    }
    Ok(Flow::Continue)
}

fn execute_command(
    editor: &mut Editor,
    core_view: CoreViewId,
    transport: &ServerTransport,
    command: &str,
    args: &[String],
) -> Result<Flow, Disconnected> {
    match command {
        "quit" | "q" => Ok(Flow::Quit),
        "save" | "w" => {
            let status = dispatch::save(editor, core_view, args);
            transport.send(FromServer::Notification(ServerNotification::StatusUpdate {
                text: status,
            }))?;
            Ok(Flow::Continue)
        }
        other => {
            transport.send(FromServer::Notification(ServerNotification::MessageArea {
                text: format!("unknown command: {other}"),
            }))?;
            Ok(Flow::Continue)
        }
    }
}

fn set_scroll(editor: &mut Editor, core: CoreViewId, top_line: u64) {
    let Some(buffer_id) = editor.view(core).map(|view| view.buffer_id()) else {
        return;
    };
    let Some(offset) = editor
        .buffer(buffer_id)
        .and_then(|buffer| buffer.line_to_byte(top_line as usize).ok())
    else {
        return;
    };
    if let Some(view) = editor.view_mut(core) {
        view.set_scroll_top(offset);
    }
}

fn render_focused(
    editor: &Editor,
    conn: &Connection,
    transport: &ServerTransport,
) -> Result<(), Disconnected> {
    if let Some((wire_view, core_view)) = conn.focused_core()
        && let Some(snapshot) = render::snapshot(editor, core_view, wire_view, conn.height)
    {
        transport.send(FromServer::Notification(ServerNotification::ViewSnapshot(
            snapshot,
        )))?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use iota_protocol::in_process;

    /// Drive the server with a Hello request and assert it opens a view and
    /// returns a snapshot of the (empty) scratch buffer.
    #[test]
    fn hello_opens_a_view_and_snapshots() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || serve(Editor::new(), server));

        client
            .send(FromClient::Request {
                id: RequestId(0),
                request: ClientRequest::Hello {
                    client_name: "test".to_owned(),
                    version: PROTOCOL_VERSION,
                },
            })
            .unwrap();

        // Response, then style table, then the initial snapshot.
        assert!(matches!(
            client.recv().unwrap(),
            FromServer::Response {
                id: RequestId(0),
                result: Ok(ServerResponse::Hello(_))
            }
        ));
        assert!(matches!(
            client.recv().unwrap(),
            FromServer::Notification(ServerNotification::StyleTable(_))
        ));
        match client.recv().unwrap() {
            FromServer::Notification(ServerNotification::ViewSnapshot(snap)) => {
                assert_eq!(snap.view, WireViewId(0));
                assert_eq!(snap.version, 0);
            }
            other => panic!("expected snapshot, got {other:?}"),
        }

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        assert!(matches!(
            client.recv().unwrap(),
            FromServer::Notification(ServerNotification::Shutdown)
        ));
        handle.join().unwrap().unwrap();
    }

    /// Typing text produces a snapshot whose first line reflects the edit.
    #[test]
    fn text_input_is_reflected_in_snapshot() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || serve(Editor::new(), server));

        client
            .send(FromClient::Request {
                id: RequestId(0),
                request: ClientRequest::Hello {
                    client_name: "test".to_owned(),
                    version: PROTOCOL_VERSION,
                },
            })
            .unwrap();
        // Drain Hello response + style table + initial snapshot.
        for _ in 0..3 {
            client.recv().unwrap();
        }

        client
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "hello".to_owned(),
            }))
            .unwrap();

        match client.recv().unwrap() {
            FromServer::Notification(ServerNotification::ViewSnapshot(snap)) => {
                assert_eq!(snap.version, 1);
                let first = &snap.lines[0];
                let text: String = first.spans.iter().map(|s| s.text.as_str()).collect();
                assert_eq!(text, "hello");
                let cursor = snap.cursors.iter().find(|c| c.primary).unwrap();
                assert_eq!((cursor.line, cursor.column), (0, 5));
            }
            other => panic!("expected snapshot, got {other:?}"),
        }

        // Clean shutdown so the server thread exits.
        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }
}
