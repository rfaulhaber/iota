//! `iota-protocol`: the wire contract between iota clients and the server.
//!
//! This crate is the **only** type surface a client sees:
//!
//! - It must not depend on `iota-core`, and no message may carry an `iota-core`
//!   type. Identifiers here are connection-scoped epoch handles (see [`ids`]),
//!   not slotmap keys; paths are sent as `String`. The server keeps the
//!   translation table. Because of this, running client and server in one
//!   process or in two changes only the transport.
//! - The transport may be an in-process channel or a Unix socket / named pipe;
//!   these types are identical on both (DESIGN §6.1).
//!
//! The protocol is a MessagePack-RPC-style hybrid (DESIGN §6): both directions
//! exchange correlated **requests** (carrying a [`RequestId`]) and
//! fire-and-forget **notifications**. See [`message::FromClient`] and
//! [`message::FromServer`] for the envelopes. The wire format is versioned, and
//! [`PROTOCOL_VERSION`] states what a change to it requires (DESIGN §6.4).

pub mod codec;
pub mod ids;
pub mod input;
pub mod message;
#[cfg(windows)]
mod pipe;
pub mod render;
pub mod socket;
pub mod transport;
pub mod version;

pub use codec::{CodecError, decode, encode};
pub use ids::{BufferId, RequestId, ViewId, WindowId};
pub use input::{KeyCode, KeyEvent, Modifiers, MouseButton, MouseEvent, MouseKind};
pub use message::{
    ClientNotification, ClientRequest, ClientResponse, FromClient, FromServer, HelloResult, Layout,
    ProtocolError, ServerNotification, ServerRequest, ServerResponse, ViewHint, ViewInfo, Window,
};
pub use render::{
    CursorMarker, CursorShape, CursorStyle, LineHint, LineUpdate, Panel, PanelAnchor, PanelRow,
    Place, Rgb, Style, StyleId, StyleTableUpdate, StyledSpan, UnderlineKind, ViewDelta,
    ViewSnapshot,
};
pub use socket::{
    SocketEnd, SocketListener, connect, current_uid, listen, remove_socket_file,
    resolve_socket_path, secure_socket_dir,
};
pub use transport::{ClientTransport, Disconnected, Incoming, ServerTransport, in_process};
pub use version::{PROTOCOL_VERSION, ProtocolVersion};
