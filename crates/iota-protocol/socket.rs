//! Socket transport: framed MessagePack over `interprocess` local sockets
//! (docs/protocol.org §F-1). The out-of-process counterpart to the in-process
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
//!
//! Dropping a [`SocketEnd`] tears down its reader thread instead of leaking it
//! (P4-18): on Unix, `Drop` `shutdown(2)`s the fd shared by both split
//! halves, which unblocks the reader's `read(2)` with EOF *and* signals the
//! peer — whose own reader sees EOF and reports `Disconnected` to its
//! consumers — then joins the now-bounded reader thread. Non-Unix targets
//! keep the pre-P4-18 status quo: the reader thread cannot be interrupted, so
//! it is simply detached rather than joined.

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
/// thread's `JoinHandle` is held so `Drop` can reap it (P4-18) instead of
/// leaking it.
pub struct SocketEnd<In> {
    send: Mutex<SendHalf>,
    rx: Receiver<In>,
    reader: Option<JoinHandle<()>>,
    /// The stream's raw fd, captured before `split()`. Both split halves
    /// share one underlying fd and keep it open until they both drop, so this
    /// stays valid for the lifetime of `self`. `Drop` uses it to
    /// `shutdown(2)` the socket directly, since neither split half exposes a
    /// way to interrupt a peer's in-flight `read(2)`.
    #[cfg(unix)]
    fd: std::os::unix::io::RawFd,
}

/// The write half of a split [`Stream`]. Named once here so [`SocketEnd`] does
/// not have to spell the `interprocess` associated type everywhere.
type SendHalf = <Stream as interprocess::local_socket::traits::Stream>::SendHalf;

impl<In: DeserializeOwned + Send + 'static> SocketEnd<In> {
    /// Split `stream`, spawn the reader thread over the recv half, and keep the
    /// send half for framed writes.
    fn new(stream: Stream) -> Self {
        // Captured before `split()` consumes `stream`: both halves are backed
        // by the same fd (see the `fd` field doc), so grabbing it now is the
        // only chance to do so without an extra `AsRawFd` seam on the split
        // halves themselves.
        #[cfg(unix)]
        let fd = {
            use std::os::unix::io::{AsFd, AsRawFd};
            match &stream {
                Stream::UdSocket(inner) => inner.as_fd().as_raw_fd(),
            }
        };
        let (recv, send) = stream.split();
        let (tx, rx) = unbounded();
        let reader = thread::spawn(move || read_loop(recv, &tx));
        Self {
            send: Mutex::new(send),
            rx,
            reader: Some(reader),
            #[cfg(unix)]
            fd,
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

    /// A clone of the inbound receiver, for a forwarder thread to drain into a
    /// merged channel (multi-client, P4-8). Crossbeam receivers are MPMC, so the
    /// clone and the original observe the same closed/empty state.
    pub(crate) fn receiver_clone(&self) -> Receiver<In> {
        self.rx.clone()
    }
}

impl<In> Drop for SocketEnd<In> {
    /// Reaps the reader thread instead of leaking it (P4-18). On Unix,
    /// `shutdown(2)` on the shared fd unblocks the reader's in-flight
    /// `read(2)` with EOF — the thread then exits on its next syscall, so the
    /// join below is bounded — and simultaneously signals the peer, whose own
    /// reader sees EOF and reports `Disconnected` to its consumers. Non-Unix
    /// has no equivalent way to interrupt the blocked read, so the thread is
    /// left detached (the pre-P4-18 status quo, documented in the module
    /// doc).
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            // SAFETY: `self.fd` was captured from the live `Stream` before
            // `split()`, and the send half held by `self.send` keeps the
            // underlying fd open until this struct drops — so it is still a
            // valid, open socket fd here. The return value is ignored:
            // `shutdown` only fails if the fd is already unconnected, which
            // just means there is nothing left to unblock.
            unsafe { libc::shutdown(self.fd, libc::SHUT_RDWR) };
            if let Some(handle) = self.reader.take() {
                let _ = handle.join();
            }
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

/// The name actually bound or connected for socket `path`. Unix local
/// sockets are filesystem objects, so the path *is* the name. Windows named
/// pipes live in a flat `\\.\pipe\` namespace with no directories, so the
/// path is flattened into a pipe name instead — separators and the drive
/// colon replaced, keeping distinct paths distinct. `cfg!` rather than an
/// attribute so both branches compile on every host. The Windows security
/// model differs too (pipe ACLs, not directory modes — P4-7's hardening is
/// Unix-only) and `resolve_socket_path`'s uid-0 fallback makes the mapped
/// name machine-global there; both are recorded open items for any real
/// Windows release, not test blockers (tests bind under unique tempdirs).
fn platform_socket_name(path: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) {
        std::borrow::Cow::Owned(format!(
            r"\\.\pipe\iota.{}",
            path.replace(['\\', '/', ':'], "-")
        ))
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

/// Bind a listener at `path`. Secures the containing directory (per-user,
/// `0o700`, owner-verified — P4-7), removes any stale socket file left by a
/// crashed daemon, binds, and restricts the socket file to `0o600`.
pub fn listen(path: &str) -> io::Result<SocketListener> {
    secure_socket_dir(path, current_uid())?;
    let _ = fs_err::remove_file(path);
    let bind_name = platform_socket_name(path);
    let name = bind_name.as_ref().to_fs_name::<GenericFilePath>()?;
    let inner = ListenerOptions::new().name(name).create_sync()?;
    restrict_socket_file(path)?;
    Ok(SocketListener {
        inner,
        path: path.to_owned(),
    })
}

/// Connect to a daemon's socket at `path` and wrap it as a client transport.
pub fn connect(path: &str) -> io::Result<ClientTransport> {
    let bind_name = platform_socket_name(path);
    let name = bind_name.as_ref().to_fs_name::<GenericFilePath>()?;
    let stream = Stream::connect(name)?;
    Ok(ClientTransport::Socket(SocketEnd::new(stream)))
}

/// Resolve the socket path both ends agree on (P4-4), from the relevant env
/// values: `$IOTA_SOCKET` (an explicit path) wins, else
/// `$XDG_RUNTIME_DIR/iota/default.sock` (per-user, tmpfs, the normal Linux case),
/// else `/tmp/iota-<uid>/default.sock` — tagged by the real numeric uid (never a
/// spoofable `$USER`), so a shared `/tmp` cannot collide (P4-7). Kept short
/// because a Unix socket path over ~108 bytes fails to bind
/// (`sockaddr_un.sun_path`). Pure over its arguments, so both the daemon and the
/// connecting client compute the same path.
pub fn resolve_socket_path(
    iota_socket: Option<&str>,
    xdg_runtime_dir: Option<&str>,
    uid: u32,
) -> String {
    if let Some(explicit) = iota_socket.filter(|s| !s.is_empty()) {
        return explicit.to_owned();
    }
    if let Some(runtime) = xdg_runtime_dir.filter(|s| !s.is_empty()) {
        return format!("{}/iota/default.sock", runtime.trim_end_matches('/'));
    }
    format!("/tmp/iota-{uid}/default.sock")
}

/// The current user's real uid — the per-user tag and the ownership the socket
/// directory must have (P4-7). `getuid` cannot fail. Non-Unix targets (Windows
/// named pipes have a separate ACL model) report 0.
#[cfg(unix)]
pub fn current_uid() -> u32 {
    // SAFETY: `getuid` is always safe — it reads the caller's real uid and
    // cannot fail or touch memory.
    unsafe { libc::getuid() }
}

#[cfg(not(unix))]
pub fn current_uid() -> u32 {
    0
}

/// Prepare the directory that will hold the socket so no other user can reach
/// it (P4-7): the containing directory must be a real directory, owned by
/// `uid`, with mode `0o700`. We create it that way if absent; if it already
/// exists we *verify* those properties (using `symlink_metadata`, which does not
/// follow a symlink) and refuse to bind otherwise — a local attacker who
/// pre-creates a predictable path (e.g. under `/tmp`) as a symlink or a
/// world-accessible directory cannot then intercept the socket.
#[cfg(unix)]
pub fn secure_socket_dir(socket_path: &str, uid: u32) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    let Some(slash) = socket_path.rfind('/') else {
        return Ok(());
    };
    let dir = &socket_path[..slash];
    if dir.is_empty() {
        return Ok(());
    }

    // Grandparents (`$XDG_RUNTIME_DIR`, `/tmp`) already exist; an explicit
    // `$IOTA_SOCKET` path with deep parents is the user's own trusted choice.
    if let Some(pslash) = dir.rfind('/') {
        let parent = &dir[..pslash];
        if !parent.is_empty() {
            fs_err::create_dir_all(parent)?;
        }
    }

    // `create` (non-recursive) fails with `AlreadyExists` rather than adopting a
    // pre-existing directory — so we only trust a directory we just made 0o700.
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let md = fs_err::symlink_metadata(dir)?;
            let hijack = |what: &str| {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing to use socket dir {dir}: {what} (possible path hijack)"),
                ))
            };
            if !md.is_dir() {
                return hijack("not a directory");
            }
            if md.uid() != uid {
                return hijack("not owned by this user");
            }
            if md.mode() & 0o077 != 0 {
                return hijack("group/other-accessible");
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
}

#[cfg(not(unix))]
pub fn secure_socket_dir(socket_path: &str, _uid: u32) -> io::Result<()> {
    if let Some(slash) = socket_path.rfind('/') {
        let parent = &socket_path[..slash];
        if !parent.is_empty() {
            fs_err::create_dir_all(parent)?;
        }
    }
    Ok(())
}

/// Restrict the bound socket file to owner-only (`0o600`) — defense in depth
/// beneath the `0o700` directory, which is what actually blocks other users.
#[cfg(unix)]
fn restrict_socket_file(path: &str) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs_err::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn restrict_socket_file(_path: &str) -> io::Result<()> {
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
            resolve_socket_path(Some("/x/y.sock"), Some("/run/u"), 1000),
            "/x/y.sock",
        );
        assert_eq!(
            resolve_socket_path(None, Some("/run/user/1000/"), 1000),
            "/run/user/1000/iota/default.sock",
        );
        assert_eq!(
            resolve_socket_path(None, None, 1000),
            "/tmp/iota-1000/default.sock",
        );
    }

    #[cfg(unix)]
    #[test]
    fn secure_socket_dir_refuses_a_world_accessible_directory() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        // A group/other-accessible directory a local attacker could have made.
        let bad = format!("{}/bad", dir.path().display());
        std::fs::DirBuilder::new().mode(0o755).create(&bad).unwrap();
        let socket = format!("{bad}/s.sock");
        let err = secure_socket_dir(&socket, current_uid()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        // Tightening it to 0o700 makes it acceptable.
        fs_err::set_permissions(&bad, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(secure_socket_dir(&socket, current_uid()).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn listen_creates_an_owner_only_socket() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        let _listener = listen(&path).unwrap();
        let md = fs_err::symlink_metadata(&path).unwrap();
        assert_eq!(md.mode() & 0o777, 0o600, "socket must be owner-only");
    }

    #[test]
    fn socket_round_trips_both_directions() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());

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
        let path = format!("{}/run/s.sock", dir.path().display());
        let listener = listen(&path).unwrap();
        let client_path = path.clone();
        let handle = std::thread::spawn(move || {
            let bind_name = platform_socket_name(&client_path);
            let name = bind_name.as_ref().to_fs_name::<GenericFilePath>().unwrap();
            Stream::connect(name).unwrap()
        });
        let server = listener.accept().unwrap();
        let peer = handle.join().unwrap();

        drop(peer);
        assert_eq!(server.recv(), Err(Disconnected));
    }

    // Unix-only, matching the mechanism it pins: drop-side teardown rides the
    // shared-fd `shutdown(2)` in `SocketEnd::drop`, and named pipes have no
    // half-close equivalent — on Windows the dropped end's reader keeps the
    // handle open and the peer's blocking `recv` here would hang the suite.
    // The `Drop` doc records that as the documented non-Unix gap; closing it
    // is part of the open Windows-transport item (peers that *exit* still
    // propagate EOF, which is the path real disconnects take).
    #[cfg(unix)]
    #[test]
    fn dropping_a_split_end_disconnects_the_peer() {
        // Unlike `peer_close_disconnects_the_transport`, both ends here are
        // real split `SocketEnd`s (server via `accept`, client via `connect`)
        // — the case F-1 could not cover locally and P4-18 exists for.
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        let listener = listen(&path).unwrap();

        // Drop the server's end; the client's reader thread must observe EOF
        // via the shared-fd shutdown and report `Disconnected`.
        let client_path = path.clone();
        let handle = std::thread::spawn(move || connect(&client_path).unwrap());
        let server = listener.accept().unwrap();
        let client = handle.join().unwrap();
        drop(server);
        assert_eq!(client.recv(), Err(Disconnected));

        // And the reverse: drop the client's end, server observes EOF.
        let client_path = path.clone();
        let handle = std::thread::spawn(move || connect(&client_path).unwrap());
        let server = listener.accept().unwrap();
        let client = handle.join().unwrap();
        drop(client);
        assert_eq!(server.recv(), Err(Disconnected));
    }
}
