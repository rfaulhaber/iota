//! The transport layer: either an in-process duplex pair of typed channels or a
//! framed socket, behind one enum per direction (DESIGN §6.1,
//! docs/protocol.org).
//!
//! In-process mode is a transport, not a shortcut (Protocol Discipline Rule 3):
//! the server still owns all state and the client still only sends events and
//! receives messages. The sole difference from a socket is that typed protocol
//! values travel through an in-memory channel instead of being MessagePack-framed
//! over a byte stream. The [`Socket`](ServerTransport::Socket) variant (Phase 4,
//! [`socket`](crate::socket)) offers the identical methods over
//! [`encode`](crate::encode)/[`decode`](crate::decode) on each end.

use std::time::Instant;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError, unbounded};

use crate::message::{FromClient, FromServer};
use crate::socket::SocketEnd;

/// The peer hung up; no further messages can be sent or received.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("transport disconnected")]
pub struct Disconnected;

/// The result of a deadline-bounded receive: either a client message arrived,
/// or the deadline passed first. The latter lets a synchronous server loop wake
/// to service its own timers (e.g. the keymap ambiguity timeout) instead of
/// blocking until the next client input.
#[derive(Debug)]
pub enum Incoming {
    Message(FromClient),
    Timeout,
}

/// The client end of a connection: sends [`FromClient`], receives [`FromServer`].
/// Either an in-process channel pair or a framed [`Socket`](Self::Socket).
pub enum ClientTransport {
    InProcess {
        tx: Sender<FromClient>,
        rx: Receiver<FromServer>,
    },
    Socket(SocketEnd<FromServer>),
}

/// The server end of a connection: receives [`FromClient`], sends [`FromServer`].
/// Either an in-process channel pair or a framed [`Socket`](Self::Socket).
pub enum ServerTransport {
    InProcess {
        tx: Sender<FromServer>,
        rx: Receiver<FromClient>,
    },
    Socket(SocketEnd<FromClient>),
}

// Hand-written so a struct holding a transport can still `derive(Debug)`; the
// socket internals (a send half, a reader-thread handle) are not `Debug`, and
// the variant name is all a debug print needs anyway.
impl std::fmt::Debug for ClientTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InProcess { .. } => f.write_str("ClientTransport::InProcess"),
            Self::Socket(_) => f.write_str("ClientTransport::Socket"),
        }
    }
}

impl std::fmt::Debug for ServerTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InProcess { .. } => f.write_str("ServerTransport::InProcess"),
            Self::Socket(_) => f.write_str("ServerTransport::Socket"),
        }
    }
}

/// Create a connected client/server transport pair backed by in-memory channels.
pub fn in_process() -> (ClientTransport, ServerTransport) {
    let (to_server, from_client) = unbounded::<FromClient>();
    let (to_client, from_server) = unbounded::<FromServer>();
    (
        ClientTransport::InProcess {
            tx: to_server,
            rx: from_server,
        },
        ServerTransport::InProcess {
            tx: to_client,
            rx: from_client,
        },
    )
}

impl ClientTransport {
    /// Send a message to the server.
    pub fn send(&self, message: FromClient) -> Result<(), Disconnected> {
        match self {
            Self::InProcess { tx, .. } => tx.send(message).map_err(|_| Disconnected),
            Self::Socket(end) => end.send(message),
        }
    }

    /// Block until a message arrives from the server.
    pub fn recv(&self) -> Result<FromServer, Disconnected> {
        match self {
            Self::InProcess { rx, .. } => rx.recv().map_err(|_| Disconnected),
            Self::Socket(end) => end.recv_msg(),
        }
    }

    /// Take the next message if one is already waiting, without blocking.
    pub fn try_recv(&self) -> Result<Option<FromServer>, Disconnected> {
        match self {
            Self::InProcess { rx, .. } => match rx.try_recv() {
                Ok(message) => Ok(Some(message)),
                Err(TryRecvError::Empty) => Ok(None),
                Err(TryRecvError::Disconnected) => Err(Disconnected),
            },
            Self::Socket(end) => end.try_recv_msg(),
        }
    }

    /// A clone of the inbound `FromServer` receiver, for an event-loop client's
    /// forwarder thread (GU-5): the thread blocks on it and wakes the client's
    /// event loop per message, so server pushes are delivered instead of being
    /// discovered on the next input. Crossbeam receivers are MPMC, so the clone
    /// *competes* with `recv`/`try_recv` on this transport. Once a forwarder
    /// consumes from the clone, all receiving must go through it.
    pub fn receiver_clone(&self) -> Receiver<FromServer> {
        match self {
            Self::InProcess { rx, .. } => rx.clone(),
            Self::Socket(end) => end.receiver_clone(),
        }
    }
}

impl ServerTransport {
    /// Send a message to the client.
    pub fn send(&self, message: FromServer) -> Result<(), Disconnected> {
        match self {
            Self::InProcess { tx, .. } => tx.send(message).map_err(|_| Disconnected),
            Self::Socket(end) => end.send(message),
        }
    }

    /// Block until a message arrives from the client.
    pub fn recv(&self) -> Result<FromClient, Disconnected> {
        match self {
            Self::InProcess { rx, .. } => rx.recv().map_err(|_| Disconnected),
            Self::Socket(end) => end.recv_msg(),
        }
    }

    /// Block for a message until `deadline`, returning [`Incoming::Timeout`] if
    /// none arrives in time. Used by the server loop to honor the keymap
    /// ambiguity timeout without a background timer.
    pub fn recv_deadline(&self, deadline: Instant) -> Result<Incoming, Disconnected> {
        match self {
            Self::InProcess { rx, .. } => match rx.recv_deadline(deadline) {
                Ok(message) => Ok(Incoming::Message(message)),
                Err(RecvTimeoutError::Timeout) => Ok(Incoming::Timeout),
                Err(RecvTimeoutError::Disconnected) => Err(Disconnected),
            },
            Self::Socket(end) => match end.recv_deadline_msg(deadline)? {
                Some(message) => Ok(Incoming::Message(message)),
                None => Ok(Incoming::Timeout),
            },
        }
    }

    /// Take the next message if one is already waiting, without blocking.
    pub fn try_recv(&self) -> Result<Option<FromClient>, Disconnected> {
        match self {
            Self::InProcess { rx, .. } => match rx.try_recv() {
                Ok(message) => Ok(Some(message)),
                Err(TryRecvError::Empty) => Ok(None),
                Err(TryRecvError::Disconnected) => Err(Disconnected),
            },
            Self::Socket(end) => end.try_recv_msg(),
        }
    }

    /// A clone of the inbound `FromClient` receiver, for a forwarder thread that
    /// drains it into a merged multi-client channel (P4-8). The transport itself
    /// stays owned by the loop for sending.
    pub fn receiver_clone(&self) -> Receiver<FromClient> {
        match self {
            Self::InProcess { rx, .. } => rx.clone(),
            Self::Socket(end) => end.receiver_clone(),
        }
    }

    /// Whether this transport dropped the connection itself because the client
    /// stopped draining its socket (F-6, P4-31), rather than the client hanging
    /// up. Always `false` in process: that queue is unbounded by design (the
    /// "peer" is this same process, so no eviction policy could rescue it) and
    /// a send there never blocks.
    pub fn evicted(&self) -> bool {
        match self {
            Self::InProcess { .. } => false,
            Self::Socket(end) => end.evicted(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::message::{ClientNotification, ServerNotification};

    #[test]
    fn round_trips_both_directions() {
        let (client, server) = in_process();
        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        assert_eq!(
            server.recv().unwrap(),
            FromClient::Notification(ClientNotification::Goodbye)
        );

        server
            .send(FromServer::Notification(ServerNotification::Shutdown))
            .unwrap();
        assert_eq!(
            client.recv().unwrap(),
            FromServer::Notification(ServerNotification::Shutdown)
        );
    }

    #[test]
    fn try_recv_is_empty_then_disconnects() {
        let (client, server) = in_process();
        assert_eq!(client.try_recv().unwrap(), None);
        drop(server);
        assert_eq!(client.try_recv(), Err(Disconnected));
    }
}
