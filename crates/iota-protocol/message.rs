//! The message catalog and request/notification envelopes (DESIGN §6.1–6.2).
//!
//! Messages are grouped by direction and kind:
//!
//! - [`ClientRequest`] / [`ServerRequest`] expect a correlated response.
//! - [`ClientNotification`] / [`ServerNotification`] are fire-and-forget.
//! - [`ClientResponse`] / [`ServerResponse`] answer the *other* side's requests.
//!
//! Both sides issue requests: the client for the handshake and view attach, the
//! server for clipboard access and modal prompts it cannot render itself. The
//! [`FromClient`] / [`FromServer`] envelopes carry the [`RequestId`] correlation
//! for the request/response arms.

use serde::{Deserialize, Serialize};

use crate::ids::{RequestId, ViewId, WindowId};
use crate::input::{KeyEvent, Modifiers, MouseEvent, MouseKind};
use crate::render::{CursorStyle, Panel, StyleTableUpdate, ViewDelta, ViewSnapshot};
use crate::version::ProtocolVersion;

// ── Client → Server ──────────────────────────────────────────────

/// A client-initiated request expecting a [`ServerResponse`] (DESIGN §6.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientRequest {
    /// Handshake and version negotiation; first message on a connection.
    Hello {
        client_name: String,
        version: ProtocolVersion,
    },
    /// Attach a window to an existing view for mirroring (shared view, §3.2).
    AttachView { view: ViewId },
}

/// A fire-and-forget client notification (DESIGN §6.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientNotification {
    Key(KeyEvent),
    Mouse(MouseEvent),
    /// Committed text from an IME or paste (bracketed paste arrives whole).
    TextInput {
        text: String,
    },
    /// The client's drawable area changed, in cells.
    Resize {
        width: u32,
        height: u32,
    },
    /// Where a window is, as the client laid it out (docs/display.org DV-15).
    /// The render that answers it carries `serial` in its
    /// [`Place::report`](crate::render::Place::report).
    ViewportMoved {
        view: ViewId,
        /// Counts up from 1, per view.
        serial: u64,
        /// The buffer version the client laid out.
        version: u64,
        /// The [`Place::placement`](crate::render::Place::placement) it laid
        /// out.
        placement: u64,
        /// The topmost visible logical line.
        first_line: u64,
        /// How many logical lines the window shows.
        line_count: u64,
        /// A wheel turn, as opposed to a report of the layout.
        by_user: bool,
    },
    /// A mouse event on a row of a view's panel (docs/display.org DV-12).
    PanelClick {
        view: ViewId,
        /// The [`Panel::serial`] of the panel that was on screen.
        serial: u64,
        /// 0-based index into that panel's rows.
        row: u32,
        /// Char-scalar column in the row's text; its length past the end.
        col: u32,
        kind: MouseKind,
        modifiers: Modifiers,
    },
    /// Invoke a named command; meaning is resolved server-side.
    ExecuteCommand {
        command: String,
        args: Vec<String>,
    },
    /// Release a window's attachment to a view.
    DetachView {
        view: ViewId,
    },
    /// The client is going away cleanly.
    Goodbye,
}

/// A client's reply to a [`ServerRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientResponse {
    /// Answer to [`ServerRequest::ClipboardRead`]; `None` if unavailable.
    Clipboard { text: Option<String> },
    /// Answer to [`ServerRequest::Prompt`]; `None` if the user cancelled.
    Prompt { answer: Option<String> },
    /// Acknowledgement for a request with no return payload (e.g. a write).
    Ack,
}

// ── Server → Client ──────────────────────────────────────────────

/// A fire-and-forget server notification (DESIGN §6.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerNotification {
    /// Incremental render update — the steady-state hot path (DESIGN §6.3).
    ViewDelta(ViewDelta),
    /// Full-viewport content, for attach/resize/recovery.
    ViewSnapshot(ViewSnapshot),
    /// Palette entries referenced by subsequent deltas.
    StyleTable(StyleTableUpdate),
    /// Status line content (e.g. file, position, mode summary).
    StatusUpdate { text: String },
    /// Transient message-area line (echo area).
    MessageArea { text: String },
    /// A view's editing state changed (e.g. `normal` → `insert`).
    ModeChanged { view: ViewId, mode: String },
    /// Caret appearance for a view.
    CursorStyle { view: ViewId, style: CursorStyle },
    /// The window layout changed.
    LayoutUpdate(Layout),
    /// A view's buffer identity (G5-3): emitted immediately before the next
    /// render message whenever it differs from what this connection was last
    /// told for that view — including the very first render.
    ViewInfo(ViewInfo),
    /// Show or refresh a view's server-painted panel (docs/completion.org
    /// CP-1). One panel per view: an update replaces the previous.
    PanelUpdate(Panel),
    /// Remove a view's panel.
    PanelClose { view: ViewId },
    /// The server is shutting the session down.
    Shutdown,
}

/// A server-initiated request expecting a [`ClientResponse`] (DESIGN §6.2).
///
/// Used for affordances only the client owns: system clipboard access and modal
/// prompts when the client renders the modal UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerRequest {
    /// Read the system clipboard / a named register from the focused client.
    ClipboardRead { register: Option<String> },
    /// Write to the system clipboard / a named register.
    ClipboardWrite {
        register: Option<String>,
        text: String,
    },
    /// Ask the user a question through the client's modal UI.
    Prompt {
        message: String,
        default: Option<String>,
    },
}

/// A server's reply to a [`ClientRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerResponse {
    /// Answer to [`ClientRequest::Hello`].
    Hello(HelloResult),
    /// Answer to [`ClientRequest::AttachView`]; echoes the attached view.
    AttachView { view: ViewId },
}

/// The negotiated result of a successful handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResult {
    pub server_name: String,
    /// The version the server agreed to speak (≤ the client's, same major).
    pub version: ProtocolVersion,
}

/// A flat description of the client's window layout (DESIGN §2.1).
///
/// A list of rectangular windows, each showing one view, plus which view holds
/// focus (G3-3) — a multi-window client places its hardware cursor there. The
/// split-*tree* stays server-side Lua policy; the wire carries only rectangles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layout {
    pub windows: Vec<Window>,
    pub focused: ViewId,
}

/// One window in the layout: a view shown in a viewport rectangle, in cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub id: WindowId,
    pub view: ViewId,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// A view's buffer identity (G5-3): the buffer's full path, or `None` for a
/// scratch buffer. How to display it (basename, full path, a title bar, …)
/// is client policy — the wire only carries the fact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewInfo {
    pub view: ViewId,
    pub path: Option<String>,
    /// The label for a view whose content is not simply a file
    /// (docs/display.org DV-10); it goes before `path` when present.
    pub name: Option<String>,
    pub hints: Vec<ViewHint>,
}

/// How a whole view may be drawn; the [`LineHint`](crate::render::LineHint)
/// of views (docs/display.org DV-1), ignorable and extensible the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewHint {
    /// Leave the line numbers out and keep the gutter's sign cell.
    NoLineNumbers,
    /// Break a line wider than the window onto further rows.
    Wrap,
    /// Place each grapheme cluster at the cell the clusters before it add up
    /// to, with no gutter.
    CellGrid,
}

// ── Envelopes ────────────────────────────────────────────────────

/// A message traveling client → server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromClient {
    Request {
        id: RequestId,
        request: ClientRequest,
    },
    Notification(ClientNotification),
    Response {
        id: RequestId,
        response: ClientResponse,
    },
}

/// A message traveling server → client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromServer {
    Notification(ServerNotification),
    Request {
        id: RequestId,
        request: ServerRequest,
    },
    Response {
        id: RequestId,
        result: Result<ServerResponse, ProtocolError>,
    },
}

/// An error returned in place of a successful response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum ProtocolError {
    #[error("incompatible protocol version: server speaks {server:?}, client requested {client:?}")]
    IncompatibleVersion {
        server: ProtocolVersion,
        client: ProtocolVersion,
    },
    #[error("no such view")]
    UnknownView,
    #[error("request not understood: {0}")]
    BadRequest(String),
}
