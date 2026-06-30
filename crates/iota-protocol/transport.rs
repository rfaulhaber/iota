//! In-process transport: a duplex pair of typed channels (DESIGN §6.1).
//!
//! In-process mode is a transport, not a shortcut (Protocol Discipline Rule 3):
//! the server still owns all state and the client still only sends events and
//! receives messages. The sole difference from a socket is that typed protocol
//! values travel through an in-memory channel instead of being MessagePack-framed
//! over a byte stream. The socket transport (Phase 4) implements the same two
//! methods with [`encode`](crate::encode)/[`decode`](crate::decode) on each end.

use std::time::Instant;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError, unbounded};

use crate::message::{FromClient, FromServer};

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
#[derive(Debug)]
pub struct ClientTransport {
    tx: Sender<FromClient>,
    rx: Receiver<FromServer>,
}

/// The server end of a connection: receives [`FromClient`], sends [`FromServer`].
#[derive(Debug)]
pub struct ServerTransport {
    tx: Sender<FromServer>,
    rx: Receiver<FromClient>,
}

/// Create a connected client/server transport pair backed by in-memory channels.
pub fn in_process() -> (ClientTransport, ServerTransport) {
    let (to_server, from_client) = unbounded::<FromClient>();
    let (to_client, from_server) = unbounded::<FromServer>();
    (
        ClientTransport {
            tx: to_server,
            rx: from_server,
        },
        ServerTransport {
            tx: to_client,
            rx: from_client,
        },
    )
}

impl ClientTransport {
    /// Send a message to the server.
    pub fn send(&self, message: FromClient) -> Result<(), Disconnected> {
        self.tx.send(message).map_err(|_| Disconnected)
    }

    /// Block until a message arrives from the server.
    pub fn recv(&self) -> Result<FromServer, Disconnected> {
        self.rx.recv().map_err(|_| Disconnected)
    }

    /// Take the next message if one is already waiting, without blocking.
    pub fn try_recv(&self) -> Result<Option<FromServer>, Disconnected> {
        match self.rx.try_recv() {
            Ok(message) => Ok(Some(message)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(Disconnected),
        }
    }
}

impl ServerTransport {
    /// Send a message to the client.
    pub fn send(&self, message: FromServer) -> Result<(), Disconnected> {
        self.tx.send(message).map_err(|_| Disconnected)
    }

    /// Block until a message arrives from the client.
    pub fn recv(&self) -> Result<FromClient, Disconnected> {
        self.rx.recv().map_err(|_| Disconnected)
    }

    /// Block for a message until `deadline`, returning [`Incoming::Timeout`] if
    /// none arrives in time. Used by the server loop to honour the keymap
    /// ambiguity timeout without a background timer.
    pub fn recv_deadline(&self, deadline: Instant) -> Result<Incoming, Disconnected> {
        match self.rx.recv_deadline(deadline) {
            Ok(message) => Ok(Incoming::Message(message)),
            Err(RecvTimeoutError::Timeout) => Ok(Incoming::Timeout),
            Err(RecvTimeoutError::Disconnected) => Err(Disconnected),
        }
    }

    /// Take the next message if one is already waiting, without blocking.
    pub fn try_recv(&self) -> Result<Option<FromClient>, Disconnected> {
        match self.rx.try_recv() {
            Ok(message) => Ok(Some(message)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(Disconnected),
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
