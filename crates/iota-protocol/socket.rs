//! Socket transport: framed MessagePack over `interprocess` local sockets
//! (docs/protocol.md §F-1). The out-of-process counterpart to the in-process
//! channel transport — same [`ServerTransport`]/[`ClientTransport`] surface, so
//! the server loop and client are unchanged (Protocol Discipline Rule 3: the
//! socket is a transport, not a new architecture).
//!
//! Each message is a `u32` big-endian length prefix then that many MessagePack
//! bytes (the [`codec`](crate::codec)). A dedicated **reader thread** decodes
//! inbound frames into a crossbeam channel, so `recv`/`recv_deadline`/`try_recv`
//! reduce to channel operations — identical to the in-process transport, and the
//! keymap ambiguity timeout (`recv_deadline`) works over sockets for free
//! (P4-2). Writes go straight to a locked send half.

use std::io::{self, Read, Write};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError, unbounded};
use interprocess::local_socket::traits::{Listener as _, Stream as _};
use interprocess::local_socket::{GenericFilePath, ListenerOptions, Stream, ToFsName};
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::codec::{decode, encode};
use crate::message::{FromClient, FromServer};
use crate::transport::{ClientTransport, Disconnected, ServerTransport};

/// Reject a length prefix larger than this rather than allocating for it — a
/// corrupt or hostile peer cannot make us reserve gigabytes (P4-3).
const MAX_FRAME: u32 = 64 * 1024 * 1024;

/// One end of a framed socket connection: a locked send half for writes and a
/// reader-thread-fed channel of decoded `In` messages for reads. The reader
/// thread's `JoinHandle` is held so it lives as long as the connection.
pub struct SocketEnd<In> {
    send: Mutex<SendHalf>,
    rx: Receiver<In>,
    _reader: JoinHandle<()>,
}

/// The write half of a split [`Stream`]. Named once here so [`SocketEnd`] does
/// not have to spell the `interprocess` associated type everywhere.
type SendHalf = <Stream as interprocess::local_socket::traits::Stream>::SendHalf;

impl<In: DeserializeOwned + Send + 'static> SocketEnd<In> {
    /// Split `stream`, spawn the reader thread over the recv half, and keep the
    /// send half for framed writes.
    fn new(stream: Stream) -> Self {
        let (recv, send) = stream.split();
        let (tx, rx) = unbounded();
        let reader = thread::spawn(move || read_loop(recv, &tx));
        Self {
            send: Mutex::new(send),
            rx,
            _reader: reader,
        }
    }

    /// Encode `msg` and write it as one length-prefixed frame. Any I/O or encode
    /// failure is terminal for the connection (`Disconnected`).
    fn write_frame<T: Serialize>(&self, msg: &T) -> Result<(), Disconnected> {
        let bytes = encode(msg).map_err(|_| Disconnected)?;
        let len = u32::try_from(bytes.len()).map_err(|_| Disconnected)?;
        let mut send = self.send.lock();
        send.write_all(&len.to_be_bytes())
            .map_err(|_| Disconnected)?;
        send.write_all(&bytes).map_err(|_| Disconnected)?;
        send.flush().map_err(|_| Disconnected)?;
        Ok(())
    }

    fn recv(&self) -> Result<In, Disconnected> {
        self.rx.recv().map_err(|_| Disconnected)
    }

    /// `Ok(Some)` on a message, `Ok(None)` on timeout, `Err` on disconnect.
    fn recv_deadline(&self, deadline: Instant) -> Result<Option<In>, Disconnected> {
        match self.rx.recv_deadline(deadline) {
            Ok(message) => Ok(Some(message)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(Disconnected),
        }
    }

    fn try_recv(&self) -> Result<Option<In>, Disconnected> {
        match self.rx.try_recv() {
            Ok(message) => Ok(Some(message)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(Disconnected),
        }
    }
}

/// Read length-prefixed frames off `recv`, decode each to `In`, and forward it
/// to `tx`. Returns (ending the thread) on EOF, a decode error (protocol
/// desync), an over-long frame, or a dropped receiver — each of which becomes a
/// `Disconnected` for the consumer when the channel closes.
fn read_loop<In: DeserializeOwned, R: Read>(mut recv: R, tx: &Sender<In>) {
    loop {
        let mut len_buf = [0u8; 4];
        if recv.read_exact(&mut len_buf).is_err() {
            return;
        }
        let len = u32::from_be_bytes(len_buf);
        if len > MAX_FRAME {
            return;
        }
        let mut buf = vec![0u8; len as usize];
        if recv.read_exact(&mut buf).is_err() {
            return;
        }
        match decode::<In>(&buf) {
            Ok(message) => {
                if tx.send(message).is_err() {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

// ── Transport method plumbing (called by the enum in `transport.rs`) ────────

impl SocketEnd<FromClient> {
    pub(crate) fn send(&self, message: FromServer) -> Result<(), Disconnected> {
        self.write_frame(&message)
    }
    pub(crate) fn recv_msg(&self) -> Result<FromClient, Disconnected> {
        self.recv()
    }
    pub(crate) fn recv_deadline_msg(
        &self,
        deadline: Instant,
    ) -> Result<Option<FromClient>, Disconnected> {
        self.recv_deadline(deadline)
    }
    pub(crate) fn try_recv_msg(&self) -> Result<Option<FromClient>, Disconnected> {
        self.try_recv()
    }
}

impl SocketEnd<FromServer> {
    pub(crate) fn send(&self, message: FromClient) -> Result<(), Disconnected> {
        self.write_frame(&message)
    }
    pub(crate) fn recv_msg(&self) -> Result<FromServer, Disconnected> {
        self.recv()
    }
    pub(crate) fn try_recv_msg(&self) -> Result<Option<FromServer>, Disconnected> {
        self.try_recv()
    }
}

// ── Bind / connect ──────────────────────────────────────────────────────────

/// A bound socket a daemon accepts connections on. Removes its socket file on
/// drop so a clean shutdown leaves no stale path behind (P4-5).
pub struct SocketListener {
    inner: interprocess::local_socket::Listener,
    path: String,
}

impl SocketListener {
    /// Block for the next client and wrap it as a server-side transport.
    pub fn accept(&self) -> io::Result<ServerTransport> {
        let stream = self.inner.accept()?;
        Ok(ServerTransport::Socket(SocketEnd::new(stream)))
    }
}

impl Drop for SocketListener {
    fn drop(&mut self) {
        let _ = fs_err::remove_file(&self.path);
    }
}

/// Bind a listener at `path`, first removing any stale socket file left by a
/// previous daemon (a crashed daemon does not clean up after itself).
pub fn listen(path: &str) -> io::Result<SocketListener> {
    let _ = fs_err::remove_file(path);
    let name = path.to_fs_name::<GenericFilePath>()?;
    let inner = ListenerOptions::new().name(name).create_sync()?;
    Ok(SocketListener {
        inner,
        path: path.to_owned(),
    })
}

/// Connect to a daemon's socket at `path` and wrap it as a client transport.
pub fn connect(path: &str) -> io::Result<ClientTransport> {
    let name = path.to_fs_name::<GenericFilePath>()?;
    let stream = Stream::connect(name)?;
    Ok(ClientTransport::Socket(SocketEnd::new(stream)))
}

/// Resolve the socket path both ends agree on (P4-4), from the relevant env
/// values: `$IOTA_SOCKET` (an explicit path) wins, else
/// `$XDG_RUNTIME_DIR/iota/default.sock` (per-user, tmpfs, the normal Linux case),
/// else `/tmp/iota-<id>/default.sock` where `id` is a per-user tag (e.g. `$USER`)
/// so a shared `/tmp` does not collide. Kept short because a Unix socket path
/// over ~108 bytes fails to bind (`sockaddr_un.sun_path`). Pure over its
/// arguments, so both the daemon and the connecting client compute the same path.
pub fn resolve_socket_path(
    iota_socket: Option<&str>,
    xdg_runtime_dir: Option<&str>,
    id: &str,
) -> String {
    if let Some(explicit) = iota_socket.filter(|s| !s.is_empty()) {
        return explicit.to_owned();
    }
    if let Some(runtime) = xdg_runtime_dir.filter(|s| !s.is_empty()) {
        return format!("{}/iota/default.sock", runtime.trim_end_matches('/'));
    }
    format!("/tmp/iota-{id}/default.sock")
}

/// Create the parent directory of a socket path (e.g. `$XDG_RUNTIME_DIR/iota`)
/// so `listen` can bind there. A no-op when the path has no directory component.
pub fn ensure_socket_dir(path: &str) -> io::Result<()> {
    if let Some(slash) = path.rfind('/') {
        let parent = &path[..slash];
        if !parent.is_empty() {
            fs_err::create_dir_all(parent)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::input::{KeyCode, KeyEvent, Modifiers};
    use crate::message::{ClientNotification, ServerNotification};

    #[test]
    fn resolve_socket_path_precedence() {
        assert_eq!(
            resolve_socket_path(Some("/x/y.sock"), Some("/run/u"), "ryan"),
            "/x/y.sock",
        );
        assert_eq!(
            resolve_socket_path(None, Some("/run/user/1000/"), "ryan"),
            "/run/user/1000/iota/default.sock",
        );
        assert_eq!(
            resolve_socket_path(None, None, "ryan"),
            "/tmp/iota-ryan/default.sock",
        );
    }

    #[test]
    fn socket_round_trips_both_directions() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/s.sock", dir.path().display());

        let listener = listen(&path).unwrap();
        let client_path = path.clone();
        let handle = std::thread::spawn(move || connect(&client_path).unwrap());
        let server = listener.accept().unwrap();
        let client = handle.join().unwrap();

        // client → server
        client
            .send(FromClient::Notification(ClientNotification::Key(
                KeyEvent::new(KeyCode::Char('z'), Modifiers::NONE),
            )))
            .unwrap();
        assert_eq!(
            server.recv().unwrap(),
            FromClient::Notification(ClientNotification::Key(KeyEvent::new(
                KeyCode::Char('z'),
                Modifiers::NONE
            ))),
        );

        // server → client
        server
            .send(FromServer::Notification(ServerNotification::Shutdown))
            .unwrap();
        assert_eq!(
            client.recv().unwrap(),
            FromServer::Notification(ServerNotification::Shutdown),
        );
    }

    #[test]
    fn peer_close_disconnects_the_transport() {
        // A peer fully closing (a client *process* exiting closes both fds) makes
        // the reader thread see EOF and close the channel, so `recv` reports
        // `Disconnected`. Modeled with a bare, unsplit `Stream` the test drops
        // outright — the F-1 disconnect path is always peer-initiated this way
        // (a `SocketEnd` dropped in-process leaves its reader thread blocked until
        // process exit; clean local teardown is an F-4 lifecycle concern).
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/s.sock", dir.path().display());
        let listener = listen(&path).unwrap();
        let client_path = path.clone();
        let handle = std::thread::spawn(move || {
            let name = client_path
                .as_str()
                .to_fs_name::<GenericFilePath>()
                .unwrap();
            Stream::connect(name).unwrap()
        });
        let server = listener.accept().unwrap();
        let peer = handle.join().unwrap();

        drop(peer);
        assert_eq!(server.recv(), Err(Disconnected));
    }
}
