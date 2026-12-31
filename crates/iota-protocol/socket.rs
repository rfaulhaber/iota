//! Socket transport: framed MessagePack over `interprocess` local sockets
//! (docs/protocol.org). This is the out-of-process counterpart to the
//! in-process channel transport. It has the same
//! [`ServerTransport`]/[`ClientTransport`] surface, so the server loop and
//! client are the same over either.
//!
//! Each message is a `u32` big-endian length prefix then that many MessagePack
//! bytes (the [`codec`](crate::codec)). A dedicated **reader thread** decodes
//! inbound frames into a crossbeam channel, so `recv`/`recv_deadline`/`try_recv`
//! reduce to channel operations, as in the in-process transport, and the keymap
//! ambiguity timeout (`recv_deadline`) works over sockets with no extra code.
//!
//! Sends are symmetric and equally non-blocking: a **writer thread** owns
//! the send half, and `send` encodes the frame on the caller's thread and hands
//! it to a *bounded* queue. A peer that stops draining therefore cannot stall
//! the caller. For the server that caller is the single Lua thread, so one
//! suspended client would otherwise freeze every other session. Overflowing the
//! queue **evicts** the connection (`Disconnected`). No individual message is
//! ever dropped, because the stream has ordering requirements that a gap would
//! break (`docs/protocol.org`).
//!
//! Dropping a [`SocketEnd`] tears down both threads instead of leaking them:
//! `Drop` closes the outbound queue, waits a bounded window for a healthy peer
//! to receive what is still queued, then on Unix calls
//! `shutdown(2)` on the connection and joins both threads. The `shutdown(2)`
//! unblocks the reader's `read(2)` with EOF and any blocked write, which bounds
//! both joins, *and* signals the peer, whose own reader sees EOF and reports
//! `Disconnected` to its consumers. On non-Unix targets neither thread can be
//! interrupted, so both are detached rather than joined.

use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{
    Receiver, RecvTimeoutError, Sender, TryRecvError, TrySendError, bounded, unbounded,
};
use interprocess::local_socket::traits::{Listener as _, Stream as _};
use interprocess::local_socket::{GenericFilePath, Listener, ListenerOptions, Stream, ToFsName};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::codec::{decode, encode};
use crate::message::{FromClient, FromServer};
#[cfg(windows)]
use crate::pipe;
use crate::transport::{ClientTransport, Disconnected, ServerTransport};

/// Reject a length prefix larger than this rather than allocating for it, so a
/// corrupt or hostile peer cannot make us reserve gigabytes.
const MAX_FRAME: u32 = 64 * 1024 * 1024;

/// Outbound queue depth in frames. Together with [`QUEUE_BYTES`] this
/// is how far a peer may fall behind before it is evicted. The frame count also
/// caps a flood of tiny messages that the byte budget would never catch. 1024
/// is far past anything a peer that is reading can accumulate: a
/// render tick emits a handful of frames per view, and the peer's reader thread
/// drains the socket continuously into its own channel, so a thousand frames
/// still outstanding here means it has stopped reading — not that it is
/// momentarily behind.
pub const QUEUE_FRAMES: usize = 1024;

/// Outbound queue depth in bytes: the memory this end will hold for a
/// peer that is not keeping up. It is derived from what the kernel already
/// buffers. A Unix stream socket absorbs ~176 KiB before the writer blocks
/// (measured on Linux: 180 224 bytes, `SO_SNDBUF` 208 KiB), so 8 MiB is ~47×
/// that. This is far more than a resize storm or a syntax-install repaint sends
/// in a burst, and small enough that a peer which has stopped reading is
/// evicted within a second of ordinary editing instead of growing this process
/// without bound.
pub const QUEUE_BYTES: usize = 8 * 1024 * 1024;

/// How many frames *larger* than the whole byte budget may be queued at once.
/// Such a frame — a snapshot of a pathological long line — cannot be
/// charged against [`QUEUE_BYTES`] without refusing every ordinary frame behind
/// it for as long as it takes to drain through the kernel's ~176 KiB buffer,
/// which would evict a peer that is reading normally. It takes one of these
/// slots and no bytes instead, so what this end will hold for a peer is bounded
/// by `QUEUE_BYTES + OVERSIZED_SLOTS * MAX_FRAME`. The value is two so that a
/// second long line queued behind the first is still deliverable, and the count
/// still limits how much can be queued.
pub const OVERSIZED_SLOTS: usize = 2;

/// How long `Drop` waits for the writer to drain the queue to a *healthy* peer
/// before the `shutdown(2)` that would truncate it. Bounded, because a
/// peer that stopped reading must not be able to delay teardown.
const FLUSH_GRACE: Duration = Duration::from_millis(500);

/// A frame on its way to the writer thread, tagged with which of the two
/// admission budgets let it in so the writer releases the same one.
struct Queued {
    bytes: Vec<u8>,
    /// `true` when the frame was charged to [`WriterState::queued_bytes`];
    /// `false` when it was outsized and took an [`OVERSIZED_SLOTS`] slot.
    counted: bool,
}

/// What a [`SocketEnd`] and its writer thread share: how much of each admission
/// budget is not yet on the socket, whether the connection has been declared
/// dead, and the stream either side shuts down to break the other out of a
/// blocking call.
struct WriterState {
    queued_bytes: AtomicUsize,
    /// Queued frames larger than [`QUEUE_BYTES`], which are admitted against
    /// [`OVERSIZED_SLOTS`] rather than the byte budget.
    oversized: AtomicUsize,
    dead: AtomicBool,
    /// Set when *this* end dropped the connection because the peer stopped
    /// draining, as opposed to the peer hanging up. `iota-protocol` has
    /// no logger, so the distinction reaches the server as a flag it reads at
    /// teardown.
    evicted: AtomicBool,
    /// `shutdown(2)` is the only way to interrupt a blocked `read(2)` or
    /// `write(2)` on the socket. Holding the stream here keeps its descriptor
    /// open for as long as the call can still be made, even after both threads
    /// have exited, so it cannot reach an fd the OS has since recycled.
    #[cfg(unix)]
    stream: Arc<Stream>,
}

impl WriterState {
    /// Declare the connection dead and break both threads out of any blocking
    /// call on it. Idempotent.
    fn kill(&self) {
        self.dead.store(true, Ordering::Release);
        #[cfg(unix)]
        {
            use std::os::unix::io::{AsFd, AsRawFd};

            let fd = match &*self.stream {
                Stream::UdSocket(inner) => inner.as_fd(),
            };
            // SAFETY: `fd` borrows from the stream this state owns a share of,
            // so it is open for the duration of the call. The return value is
            // ignored because the call only fails if the socket is already
            // unconnected, and then there is nothing left to unblock.
            unsafe { libc::shutdown(fd.as_raw_fd(), libc::SHUT_RDWR) };
        }
    }

    /// Give back whatever admitting `frame` took: its bytes, or its oversized
    /// slot.
    fn release(&self, frame: &Queued) {
        if frame.counted {
            self.queued_bytes
                .fetch_sub(frame.bytes.len(), Ordering::AcqRel);
        } else {
            self.oversized.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// One end of a framed socket connection: a bounded outbound queue feeding a
/// writer thread, and a reader-thread-fed channel of decoded `In` messages.
/// Neither direction blocks the caller. A peer that stops draining fills the
/// queue and is evicted, and its consumer sees that as an ordinary
/// `Disconnected`. Both `JoinHandle`s are held so `Drop` can reap them instead
/// of leaking them.
pub struct SocketEnd<In> {
    /// Frames awaiting the writer thread. `None` only from `Drop`, which drops
    /// the sender to make the writer drain the queue and exit.
    frames: Option<Sender<Queued>>,
    /// Signaled once by the writer after it drains a closed queue with no
    /// error. `Drop` waits on it for its bounded flush window.
    drained: Receiver<()>,
    state: Arc<WriterState>,
    writer: Option<JoinHandle<()>>,
    rx: Receiver<In>,
    reader: Option<JoinHandle<()>>,
}

impl<In: DeserializeOwned + Send + 'static> SocketEnd<In> {
    /// Share `stream` between two threads: one that only reads it and one that
    /// only writes it.
    fn new(stream: Stream) -> Self {
        let stream = Arc::new(stream);
        let (tx, rx) = unbounded();
        let reader = {
            let stream = Arc::clone(&stream);
            thread::spawn(move || read_loop(&*stream, &tx))
        };

        let state = Arc::new(WriterState {
            queued_bytes: AtomicUsize::new(0),
            oversized: AtomicUsize::new(0),
            dead: AtomicBool::new(false),
            evicted: AtomicBool::new(false),
            #[cfg(unix)]
            stream: Arc::clone(&stream),
        });
        let (frames, outbound) = bounded::<Queued>(QUEUE_FRAMES);
        let (report_drained, drained) = bounded::<()>(1);
        let writer = {
            let state = Arc::clone(&state);
            thread::spawn(move || write_loop(&*stream, &outbound, &state, &report_drained))
        };

        Self {
            frames: Some(frames),
            drained,
            state,
            writer: Some(writer),
            rx,
            reader: Some(reader),
        }
    }

    /// Encode `msg` and queue it as one length-prefixed frame for the writer
    /// thread. Never blocks: an encode failure, a dead connection, or a
    /// queue the peer has let fill up are all terminal (`Disconnected`).
    fn write_frame<T: Serialize>(&self, msg: &T) -> Result<(), Disconnected> {
        if self.state.dead.load(Ordering::Acquire) {
            return Err(Disconnected);
        }
        // Encoding stays on the caller's thread: encode failures surface
        // synchronously, and the queue budget is counted in bytes of the
        // finished frame. Prefix and payload are concatenated here so the
        // writer emits each frame with a single `write_all`. One thread owns
        // the send half, so framing stays atomic without a lock.
        let bytes = encode(msg).map_err(|_| Disconnected)?;
        let len = u32::try_from(bytes.len()).map_err(|_| Disconnected)?;
        // A frame the peer's reader would not allocate for is already
        // undeliverable, and admitting it would break the queue's memory bound.
        if len > MAX_FRAME {
            return Err(Disconnected);
        }
        let mut frame = Vec::with_capacity(4 + bytes.len());
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(&bytes);
        let size = frame.len();

        let Some(frames) = self.frames.as_ref() else {
            return Err(Disconnected);
        };
        // Two budgets, because a single frame larger than the whole budget — a
        // snapshot of a pathological long line — must stay deliverable without
        // making every ordinary frame behind it unsendable for as long as it
        // takes to drain. An outsized frame takes one of `OVERSIZED_SLOTS` and
        // is charged no bytes; everything else is charged against
        // `QUEUE_BYTES`. Either budget refusing means the peer has stopped
        // draining, and the policy there is eviction, not a wait and not a
        // dropped message.
        let counted = size <= QUEUE_BYTES;
        let admitted = if counted {
            self.state
                .queued_bytes
                .try_update(Ordering::AcqRel, Ordering::Acquire, |queued| {
                    (queued + size <= QUEUE_BYTES).then_some(queued + size)
                })
                .is_ok()
        } else {
            self.state
                .oversized
                .try_update(Ordering::AcqRel, Ordering::Acquire, |slots| {
                    (slots < OVERSIZED_SLOTS).then_some(slots + 1)
                })
                .is_ok()
        };
        if !admitted {
            return Err(self.evict());
        }
        match frames.try_send(Queued {
            bytes: frame,
            counted,
        }) {
            Ok(()) => Ok(()),
            // The frame count applies the same backpressure: a full channel
            // means a peer that is not draining.
            Err(TrySendError::Full(frame)) => {
                self.state.release(&frame);
                Err(self.evict())
            }
            // The writer has already exited after a write error, so the peer
            // hung up on us. That is an ordinary disconnect, not this end's
            // doing.
            Err(TrySendError::Disconnected(frame)) => {
                self.state.release(&frame);
                Err(Disconnected)
            }
        }
    }

    /// Drop this connection because the peer stopped draining: later
    /// sends fail fast, and the socket shuts down so both ends reach their
    /// ordinary disconnect teardown.
    fn evict(&self) -> Disconnected {
        self.state.evicted.store(true, Ordering::Release);
        self.state.kill();
        Disconnected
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
    /// merged channel (multi-client). Crossbeam receivers are MPMC, so the
    /// clone and the original observe the same closed/empty state.
    pub(crate) fn receiver_clone(&self) -> Receiver<In> {
        self.rx.clone()
    }
}

impl<In> SocketEnd<In> {
    /// Whether this end dropped the connection itself because the peer stopped
    /// draining, rather than the peer hanging up. The server reads it
    /// at teardown so an eviction is distinguishable in the log.
    pub(crate) fn evicted(&self) -> bool {
        self.state.evicted.load(Ordering::Acquire)
    }

    /// Bytes queued for the writer thread but not yet on the socket — the
    /// quantity [`QUEUE_BYTES`] bounds.
    #[cfg(test)]
    fn queued_bytes(&self) -> usize {
        self.state.queued_bytes.load(Ordering::Acquire)
    }
}

impl<In> Drop for SocketEnd<In> {
    /// Reaps both threads instead of leaking them. Closing the
    /// outbound queue makes the writer drain and exit; a *healthy* peer then
    /// gets a bounded window to receive what was still queued — a final
    /// `Shutdown` notification or last render — before the `shutdown(2)` that
    /// would truncate it. A connection already declared dead skips that wait,
    /// so tearing an evicted peer down stays prompt. On Unix `shutdown(2)`
    /// unblocks the reader's in-flight `read(2)` with EOF and any blocked write
    /// with an error, so both joins below are bounded. It also signals the
    /// peer, whose own reader sees EOF and reports `Disconnected` to its
    /// consumers. Non-Unix has no equivalent way to interrupt a blocked call,
    /// so both threads are left detached (documented in the module doc).
    fn drop(&mut self) {
        self.frames = None;
        if !self.state.dead.load(Ordering::Acquire) {
            let _ = self.drained.recv_timeout(FLUSH_GRACE);
        }
        #[cfg(unix)]
        {
            self.state.kill();
            if let Some(handle) = self.writer.take() {
                let _ = handle.join();
            }
            if let Some(handle) = self.reader.take() {
                let _ = handle.join();
            }
        }
    }
}

/// Read length-prefixed frames off `recv`, decode each to `In`, and forward it
/// to `tx`. Returns (ending the thread) on EOF, a decode error (protocol
/// desync), an over-long frame, or a dropped receiver. Each of these becomes a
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

/// Write queued frames to `send` until the queue closes or the socket breaks.
/// This is the only thread that writes to the socket, so
/// [`SocketEnd::write_frame`] can be a channel push instead of a blocking
/// write. A frame's budget is released only once it has actually
/// reached the socket, so the budgets measure memory this end is still holding
/// for the peer. A write error kills the connection: the reader then sees EOF
/// and the consumer learns through its ordinary `Disconnected` path.
fn write_loop<W: Write>(
    mut send: W,
    outbound: &Receiver<Queued>,
    state: &WriterState,
    drained: &Sender<()>,
) {
    while let Ok(frame) = outbound.recv() {
        let written = send.write_all(&frame.bytes).and_then(|()| send.flush());
        state.release(&frame);
        if written.is_err() {
            state.kill();
            // Nothing more will reach a peer that has gone: end `Drop`'s flush
            // window now rather than let teardown sit out the whole grace on
            // an acknowledgement that can never come.
            let _ = drained.try_send(());
            return;
        }
    }
    // The queue closed with everything written: release `Drop`'s flush window.
    // `try_send` because nobody may be waiting.
    let _ = drained.try_send(());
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
/// drop so a clean shutdown leaves no stale path behind.
pub struct SocketListener {
    inner: Listener,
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
        remove_socket_file(&self.path);
    }
}

/// Delete the socket file at `path`, for a daemon that is stopping. Only on Unix
/// is there one: a Windows pipe is not a file, and a file at `path` is someone
/// else's.
pub fn remove_socket_file(path: &str) {
    if cfg!(unix) {
        let _ = fs_err::remove_file(path);
    }
}

/// The name actually bound or connected for socket `path`. A Unix socket is a
/// file, so the path is the name. A Windows pipe has a [`pipe_name`] made from it.
#[cfg(not(windows))]
fn socket_name(path: &str) -> io::Result<String> {
    Ok(path.to_owned())
}

#[cfg(windows)]
fn socket_name(path: &str) -> io::Result<String> {
    Ok(pipe_name(path, &pipe::current_user()?))
}

/// The Windows pipe that stands for socket `path` of the user with SID `user`.
/// All pipes of a machine share one flat namespace, so the name says whose it
/// is. A path does not fit into a name: separators are not allowed, and the
/// length is limited. Its hash stands for it. Spellings that Windows takes for
/// one path, by the case or the direction of the slashes, share a name.
#[cfg(any(windows, test))]
fn pipe_name(path: &str, user: &str) -> String {
    let path = path.replace('\\', "/").to_lowercase();
    format!(r"\\.\pipe\iota.{user}.{:016x}", fnv1a(path.as_bytes()))
}

/// 64-bit FNV-1a. Client and daemon can be different builds, and the standard
/// library's hasher may change between them.
#[cfg(any(windows, test))]
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Bind a listener at `path`. Secures the containing directory (per-user,
/// `0o700`, owner-verified), removes any stale socket file left by a
/// crashed daemon, binds, and restricts the socket file to `0o600`. On Windows
/// the pipe itself is restricted to this user.
///
/// Fails with `AddrInUse` when a daemon already answers at `path`: unlinking
/// its socket would leave it running, holding unsaved buffers, with no way for
/// a client to reach it.
pub fn listen(path: &str) -> io::Result<SocketListener> {
    secure_socket_dir(path, current_uid())?;
    clear_stale_socket(path)?;
    let bind_name = socket_name(path)?;
    let name = bind_name.as_str().to_fs_name::<GenericFilePath>()?;
    let inner = create_listener(ListenerOptions::new().name(name), path)?;
    restrict_socket_file(path)?;
    Ok(SocketListener {
        inner,
        path: path.to_owned(),
    })
}

#[cfg(not(windows))]
fn create_listener(options: ListenerOptions<'_>, _path: &str) -> io::Result<Listener> {
    options.create_sync()
}

/// Windows refuses access to a name that is taken, whoever took it.
#[cfg(windows)]
fn create_listener(options: ListenerOptions<'_>, path: &str) -> io::Result<Listener> {
    use interprocess::os::windows::local_socket::ListenerOptionsExt;

    options
        .security_descriptor(pipe::owned_by(&pipe::current_user()?)?)
        .create_sync()
        .map_err(|err| match err.kind() {
            io::ErrorKind::PermissionDenied => io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("another process already has the pipe for {path}"),
            ),
            _ => err,
        })
}

/// Remove the socket file at `path` if nothing answers on it. A file that is
/// not a socket is someone's data named by mistake in `$IOTA_SOCKET`, so it is
/// left in place and an error is returned.
#[cfg(unix)]
fn clear_stale_socket(path: &str) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;

    let metadata = match fs_err::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if !metadata.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{path} exists and is not a socket"),
        ));
    }
    match Stream::connect(path.to_fs_name::<GenericFilePath>()?) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("an iota daemon is already listening on {path}"),
        )),
        Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => fs_err::remove_file(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// A named pipe leaves no file behind and binding over a live one fails.
#[cfg(not(unix))]
fn clear_stale_socket(_path: &str) -> io::Result<()> {
    Ok(())
}

/// Connect to a daemon's socket at `path` and wrap it as a client transport.
/// The containing directory must pass the check [`listen`] makes: the `/tmp`
/// fallback path is predictable, and another user who made that directory
/// first could otherwise serve this client and read what it types. On Windows
/// the pipe must belong to this user, for the same reason.
pub fn connect(path: &str) -> io::Result<ClientTransport> {
    #[cfg(unix)]
    if let Some(dir) = socket_dir(path) {
        match verify_socket_dir(dir, current_uid()) {
            // A missing directory means no daemon, and the connect below
            // reports that better.
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
    }
    let bind_name = socket_name(path)?;
    let name = bind_name.as_str().to_fs_name::<GenericFilePath>()?;
    let stream = Stream::connect(name)?;
    #[cfg(windows)]
    pipe::verify_owner(&stream, &pipe::current_user()?)?;
    Ok(ClientTransport::Socket(SocketEnd::new(stream)))
}

/// Resolve the socket path both ends agree on, from the relevant env
/// values: `$IOTA_SOCKET` (an explicit path) wins, else
/// `$XDG_RUNTIME_DIR/iota/default.sock` (per-user, tmpfs, the normal Linux case),
/// else `/tmp/iota-<uid>/default.sock`. The last is tagged by the real numeric
/// uid (never a spoofable `$USER`), so a shared `/tmp` cannot collide.
/// Kept short because a Unix socket path over ~108 bytes fails to bind
/// (`sockaddr_un.sun_path`). Pure over its arguments, so both the daemon and
/// the connecting client compute the same path.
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

/// The current user's real uid, used as the per-user tag and as the ownership
/// the socket directory must have. `getuid` cannot fail. Non-Unix
/// targets (Windows named pipes have a separate ACL model) report 0.
#[cfg(unix)]
pub fn current_uid() -> u32 {
    // SAFETY: `getuid` is always safe: it reads the caller's real uid and
    // cannot fail or touch memory.
    unsafe { libc::getuid() }
}

#[cfg(not(unix))]
pub fn current_uid() -> u32 {
    0
}

/// Prepare the directory that will hold the socket so no other user can reach
/// it: the containing directory must be a real directory, owned by
/// `uid`, with mode `0o700`. We create it that way if absent; if it already
/// exists we *verify* those properties (using `symlink_metadata`, which does not
/// follow a symlink) and refuse to bind otherwise. A local attacker who
/// pre-creates a predictable path (e.g. under `/tmp`) as a symlink or a
/// world-accessible directory then cannot intercept the socket.
#[cfg(unix)]
pub fn secure_socket_dir(socket_path: &str, uid: u32) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    let Some(dir) = socket_dir(socket_path) else {
        return Ok(());
    };

    // Grandparents (`$XDG_RUNTIME_DIR`, `/tmp`) already exist; an explicit
    // `$IOTA_SOCKET` path with deep parents is the user's own trusted choice.
    if let Some(pslash) = dir.rfind('/') {
        let parent = &dir[..pslash];
        if !parent.is_empty() {
            fs_err::create_dir_all(parent)?;
        }
    }

    // `create` (non-recursive) fails with `AlreadyExists` rather than adopting a
    // pre-existing directory, which is then trusted only if it passes the
    // check.
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => verify_socket_dir(dir, uid),
        Err(err) => Err(err),
    }
}

/// The directory part of `socket_path`, or `None` for a bare name or a path in
/// the root directory.
#[cfg(unix)]
fn socket_dir(socket_path: &str) -> Option<&str> {
    socket_path
        .rfind('/')
        .map(|slash| &socket_path[..slash])
        .filter(|dir| !dir.is_empty())
}

/// Refuse a socket directory another user could have planted or can reach
/// into: it must be a real directory (not a symlink), owned by `uid`, with no
/// group or other access.
#[cfg(unix)]
fn verify_socket_dir(dir: &str, uid: u32) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;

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

/// Restrict the bound socket file to owner-only (`0o600`). This is defense in
/// depth under the `0o700` directory, which is what blocks other users.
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

    #[test]
    fn a_pipe_name_tells_users_and_paths_apart() {
        let name = pipe_name("C:/run/a/b-c.sock", "S-1-5-21-1");
        assert!(name.starts_with(r"\\.\pipe\iota.S-1-5-21-1."), "{name}");
        assert_ne!(name, pipe_name("C:/run/a-b/c.sock", "S-1-5-21-1"));
        assert_ne!(name, pipe_name("C:/run/a/b-c.sock", "S-1-5-21-2"));
        assert_eq!(name, pipe_name(r"c:\Run\a\b-c.sock", "S-1-5-21-1"));

        // The limit is 256 characters, and no SID is longer than 184.
        let long = pipe_name(&"x/".repeat(500), &"9".repeat(184));
        assert!(long.len() <= 256, "{}", long.len());
        // A build must find the daemon of another, so the hash cannot change.
        assert_eq!(fnv1a(b"iota"), 0xfcb7_ffc5_7e1d_1ffa);
    }

    #[cfg(windows)]
    #[test]
    fn a_pipe_belongs_to_the_user_who_made_it() {
        let path = format!("owner-{}.sock", std::process::id());
        let _listener = listen(&path).unwrap();
        let name = socket_name(&path).unwrap();
        let name = name.as_str().to_fs_name::<GenericFilePath>().unwrap();
        let stream = Stream::connect(name).unwrap();
        assert!(pipe::verify_owner(&stream, &pipe::current_user().unwrap()).is_ok());
        let err = pipe::verify_owner(&stream, "S-1-5-18").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    /// The Administrators group stands in for another user. Only an elevated
    /// process, as in CI, can make a pipe that belongs to it, so elsewhere this
    /// checks nothing.
    #[cfg(windows)]
    #[test]
    fn connect_refuses_a_pipe_that_belongs_to_someone_else() {
        use interprocess::os::windows::local_socket::ListenerOptionsExt;

        let path = format!("foreign-{}.sock", std::process::id());
        let name = socket_name(&path).unwrap();
        let name = name.as_str().to_fs_name::<GenericFilePath>().unwrap();
        let options = ListenerOptions::new()
            .name(name)
            .security_descriptor(pipe::owned_by("S-1-5-32-544").unwrap());
        let Ok(_listener) = options.create_sync() else {
            return;
        };
        let err = connect(&path).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(err.to_string().contains("S-1-5-32-544"), "{err}");
    }

    #[cfg(windows)]
    #[test]
    fn a_pipe_that_is_taken_is_not_listened_on_twice() {
        let path = format!("taken-{}.sock", std::process::id());
        let _first = listen(&path).unwrap();
        let err = listen(&path).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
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

    #[cfg(unix)]
    #[test]
    fn a_second_listener_leaves_the_first_reachable() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        let first = listen(&path).unwrap();
        let err = listen(&path).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        let client = connect(&path);
        assert!(client.is_ok(), "the first daemon still answers");
        // The refused probe is the first connection, the client the second.
        drop(first.accept().unwrap());
        drop(first.accept().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_dead_daemons_socket_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        secure_socket_dir(&path, current_uid()).unwrap();
        // std's listener does not unlink on drop, so this leaves the file a
        // crash would leave.
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(listen(&path).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn listen_never_removes_a_file_that_is_not_a_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/notes.txt", dir.path().display());
        secure_socket_dir(&path, current_uid()).unwrap();
        fs_err::write(&path, "notes").unwrap();
        assert!(listen(&path).is_err());
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "notes");
    }

    #[cfg(unix)]
    #[test]
    fn connect_refuses_a_directory_others_can_reach() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        let _listener = listen(&path).unwrap();
        let run = format!("{}/run", dir.path().display());
        fs_err::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = connect(&path).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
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
        // `Disconnected`. Modeled with a bare, unsplit `Stream` that the test
        // drops: that closes the connection on every platform, which dropping a
        // split `SocketEnd` does only on Unix.
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        let listener = listen(&path).unwrap();
        let client_path = path.clone();
        let handle = std::thread::spawn(move || {
            let bind_name = socket_name(&client_path).unwrap();
            let name = bind_name.as_str().to_fs_name::<GenericFilePath>().unwrap();
            Stream::connect(name).unwrap()
        });
        let server = listener.accept().unwrap();
        let peer = handle.join().unwrap();

        drop(peer);
        assert_eq!(server.recv(), Err(Disconnected));
    }

    // Unix-only, matching the mechanism it pins: drop-side teardown uses the
    // shared-fd `shutdown(2)` in `SocketEnd::drop`, and named pipes have no
    // half-close equivalent. On Windows the dropped end's reader keeps the
    // handle open and the peer's blocking `recv` here would hang the suite.
    // The `Drop` doc records that non-Unix gap. (Peers that *exit* still
    // propagate EOF, and that is the path real disconnects take.)
    #[cfg(unix)]
    #[test]
    fn dropping_a_split_end_disconnects_the_peer() {
        // Unlike `peer_close_disconnects_the_transport`, both ends here are
        // real split `SocketEnd`s (server via `accept`, client via `connect`),
        // so it is `Drop`'s shutdown that has to reach the peer.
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

    // ── Non-blocking sends ────────────────────────────────────────────────

    /// A bound listener, the server-side [`SocketEnd`] its `accept` produced,
    /// and a connected peer that *never reads*, so the peer's receive buffer
    /// and the sender's socket buffer fill and stay full. The peer is a bare
    /// `Stream` built the same way `peer_close_disconnects_the_transport`
    /// builds one, because a `SocketEnd` peer would spawn a reader thread that
    /// drains the very buffer these tests need full.
    #[cfg(unix)]
    fn stalled_pair() -> (
        tempfile::TempDir,
        SocketListener,
        SocketEnd<FromClient>,
        Stream,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        let listener = listen(&path).unwrap();
        let handle = std::thread::spawn(move || {
            let bind_name = socket_name(&path).unwrap();
            let name = bind_name.as_str().to_fs_name::<GenericFilePath>().unwrap();
            Stream::connect(name).unwrap()
        });
        let ServerTransport::Socket(server) = listener.accept().unwrap() else {
            panic!("accept yields a socket transport")
        };
        let peer = handle.join().unwrap();
        (dir, listener, server, peer)
    }

    /// One notification carrying `text`, the payload these tests measure in.
    fn status(text: &str) -> FromServer {
        FromServer::Notification(ServerNotification::StatusUpdate {
            text: text.to_owned(),
        })
    }

    /// Run `work` on a *detached* thread and return its value, failing the test
    /// if it does not finish in time. Detached rather than scoped because the
    /// regression these tests guard is an unbounded block: joining would hang
    /// the suite, and the test has to fail instead.
    #[cfg(unix)]
    fn off_thread<T: Send + 'static>(what: &str, work: impl FnOnce() -> T + Send + 'static) -> T {
        let (report, done) = bounded::<T>(1);
        std::thread::spawn(move || {
            let _ = report.send(work());
        });
        done.recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("{what} did not finish within 30s"))
    }

    /// Enough 64 KiB frames to exhaust both queue budgets several times over.
    #[cfg(unix)]
    const FLOOD_FRAMES: usize = 2 * QUEUE_BYTES / (64 * 1024) + QUEUE_FRAMES;

    #[cfg(unix)]
    #[test]
    fn a_stalled_peer_never_blocks_a_send() {
        // The caller of `send` is the server's single Lua thread, so a peer
        // that stops reading must not be able to park it: sends keep returning
        // and one of them evicts. A `write_all` on the caller's thread would
        // block forever once the ~176 KiB kernel buffer filled.
        let (_dir, _listener, server, peer) = stalled_pair();
        let result = off_thread("the send loop against a stalled peer", move || {
            let text = "x".repeat(64 * 1024);
            let mut result = Ok(());
            for _ in 0..FLOOD_FRAMES {
                result = server.send(status(&text));
                if result.is_err() {
                    break;
                }
            }
            drop(peer);
            result
        });
        assert_eq!(
            result,
            Err(Disconnected),
            "a peer that never drains must eventually be evicted",
        );
    }

    #[cfg(unix)]
    #[test]
    fn queued_bytes_stay_bounded_under_a_flood() {
        // A stalled peer costs this process only the queue: flooding it
        // with many times the budget must never accumulate past the budget.
        let (_dir, _listener, server, peer) = stalled_pair();
        let (accepted, peak, evicted) = off_thread("the flood", move || {
            let text = "x".repeat(64 * 1024);
            let (mut accepted, mut peak) = (0usize, 0usize);
            for _ in 0..FLOOD_FRAMES {
                if server.send(status(&text)).is_err() {
                    break;
                }
                accepted += text.len();
                peak = peak.max(server.queued_bytes());
            }
            let evicted = server.evicted();
            drop(peer);
            (accepted, peak, evicted)
        });
        assert!(
            peak <= QUEUE_BYTES,
            "queued {peak} bytes against a {QUEUE_BYTES}-byte budget",
        );
        assert!(evicted, "the flood must have evicted the peer");
        assert!(
            accepted > 1024 * 1024,
            "only {accepted} bytes were accepted — the queue is not absorbing \
             past the ~176 KiB the kernel buffers",
        );
    }

    #[test]
    fn frames_arrive_in_order() {
        // The writer thread is one FIFO doing one `write_all` per frame: a
        // long run must arrive complete and in order, with no interleaving.
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        let listener = listen(&path).unwrap();
        let client_path = path.clone();
        let handle = std::thread::spawn(move || connect(&client_path).unwrap());
        let server = listener.accept().unwrap();
        let client = handle.join().unwrap();

        for i in 0..500u32 {
            server.send(status(&i.to_string())).unwrap();
        }
        for i in 0..500u32 {
            match client.recv().unwrap() {
                FromServer::Notification(ServerNotification::StatusUpdate { text }) => {
                    assert_eq!(text, i.to_string(), "frame {i} arrived out of order");
                }
                other => panic!("expected a status update, got {other:?}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn dropping_an_end_flushes_queued_frames() {
        // `Drop`'s `shutdown(2)` would truncate whatever the writer has not
        // pushed yet, so it first gives a healthy peer a bounded window to
        // receive it. That window is how a final `Shutdown` or last render gets
        // through teardown. 800 KiB queued in a tight loop is well past what
        // the kernel takes, so frames are still in flight at the drop.
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        let listener = listen(&path).unwrap();
        let client_path = path.clone();
        let handle = std::thread::spawn(move || connect(&client_path).unwrap());
        let server = listener.accept().unwrap();
        let client = handle.join().unwrap();

        let filler = "y".repeat(4 * 1024);
        for i in 0..200u32 {
            server.send(status(&format!("{i}:{filler}"))).unwrap();
        }
        drop(server);

        for i in 0..200u32 {
            match client.recv().unwrap() {
                FromServer::Notification(ServerNotification::StatusUpdate { text }) => {
                    assert!(
                        text.starts_with(&format!("{i}:")),
                        "frame {i} was truncated away by teardown",
                    );
                }
                other => panic!("expected a status update, got {other:?}"),
            }
        }
        assert_eq!(client.recv(), Err(Disconnected));
    }

    #[cfg(unix)]
    #[test]
    fn dropping_with_a_stalled_peer_returns_promptly() {
        // Teardown must not join a writer parked in `write_all`: an evicted
        // connection is already dead, so `Drop` skips the flush window, and
        // the `shutdown(2)` precedes both joins.
        let (_dir, _listener, server, peer) = stalled_pair();
        off_thread("teardown against a stalled peer", move || {
            let text = "x".repeat(64 * 1024);
            for _ in 0..FLOOD_FRAMES {
                if server.send(status(&text)).is_err() {
                    break;
                }
            }
            drop(server);
            drop(peer);
        });
    }

    /// A bound listener and a *healthy* peer: a real [`SocketEnd`] whose
    /// reader thread drains the socket continuously. The counterpart to
    /// [`stalled_pair`].
    fn healthy_pair() -> (
        tempfile::TempDir,
        SocketListener,
        ServerTransport,
        ClientTransport,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        let listener = listen(&path).unwrap();
        let client_path = path.clone();
        let handle = std::thread::spawn(move || connect(&client_path).unwrap());
        let server = listener.accept().unwrap();
        let client = handle.join().unwrap();
        (dir, listener, server, client)
    }

    /// A payload past the whole byte budget: the pathological long line the
    /// oversized allowance exists for.
    fn oversized(fill: &str) -> String {
        fill.repeat(QUEUE_BYTES + 64 * 1024)
    }

    #[test]
    fn an_oversized_frame_does_not_poison_the_queue() {
        // An outsized frame takes a slot rather than the byte budget, so the
        // ordinary frames queued behind it — while it is still draining
        // through the ~176 KiB the kernel buffers — are admitted against an
        // empty budget. Charging it would refuse all of them and evict a peer
        // that is reading normally.
        let (_dir, _listener, server, client) = healthy_pair();

        let long_line = oversized("h");
        server.send(status(&long_line)).unwrap();
        for i in 0..200u32 {
            server
                .send(status(&i.to_string()))
                .unwrap_or_else(|_| panic!("frame {i} behind an oversized frame was refused"));
        }
        assert!(
            !server.evicted(),
            "a peer that is reading must not be evicted",
        );

        match client.recv().unwrap() {
            FromServer::Notification(ServerNotification::StatusUpdate { text }) => {
                assert!(
                    text == long_line,
                    "the oversized frame did not arrive intact"
                );
            }
            other => panic!("expected a status update, got {other:?}"),
        }
        for i in 0..200u32 {
            match client.recv().unwrap() {
                FromServer::Notification(ServerNotification::StatusUpdate { text }) => {
                    assert_eq!(text, i.to_string(), "frame {i} arrived out of order");
                }
                other => panic!("expected a status update, got {other:?}"),
            }
        }
    }

    #[test]
    fn two_oversized_frames_are_both_delivered() {
        // The allowance is two slots deep, so an outsized frame queued behind
        // another is still admitted to a reading peer.
        let (_dir, _listener, server, client) = healthy_pair();

        let first = oversized("a");
        let second = oversized("b");
        server.send(status(&first)).unwrap();
        server.send(status(&second)).unwrap();
        assert!(
            !server.evicted(),
            "two oversized frames are within the allowance",
        );

        for expected in [&first, &second] {
            match client.recv().unwrap() {
                FromServer::Notification(ServerNotification::StatusUpdate { text }) => {
                    assert!(
                        &text == expected,
                        "an oversized frame did not arrive intact"
                    );
                }
                other => panic!("expected a status update, got {other:?}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_third_oversized_frame_evicts_a_stalled_peer() {
        // The allowance is a fixed slot count, so it does not permit unbounded
        // queuing: a peer that never drains parks the writer on the first
        // frame, and the third finds both slots still taken.
        let (_dir, _listener, server, peer) = stalled_pair();
        let (results, evicted) = off_thread("three oversized sends", move || {
            let long_line = oversized("h");
            let results = [
                server.send(status(&long_line)),
                server.send(status(&long_line)),
                server.send(status(&long_line)),
            ];
            let evicted = server.evicted();
            drop(peer);
            (results, evicted)
        });
        assert_eq!(results[0], Ok(()), "the first frame fits an empty queue");
        assert_eq!(results[1], Ok(()), "the second fills the allowance");
        assert_eq!(results[2], Err(Disconnected), "the third must be refused");
        assert!(evicted, "exhausting the allowance is an eviction");
    }

    #[cfg(unix)]
    #[test]
    fn dropping_an_end_whose_peer_vanished_returns_promptly() {
        // The flush window exists for a peer that is still reading. When the
        // peer has gone, the writer gets a write error and releases the window
        // as it exits, rather than leaving teardown (on the server, the single
        // Lua thread) to wait out the whole grace period.
        let (_dir, _listener, server, peer) = stalled_pair();
        drop(peer);
        let elapsed = off_thread("teardown against a vanished peer", move || {
            // Queued and torn down without a pause in between, so the writer
            // has typically not discovered the broken pipe yet and `Drop`
            // still sees a live connection worth flushing.
            let _ = server.send(status("orphan"));
            let start = Instant::now();
            drop(server);
            start.elapsed()
        });
        assert!(
            elapsed < FLUSH_GRACE / 2,
            "teardown waited {elapsed:?} on a peer that had already hung up",
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_peer_hangup_is_not_an_eviction() {
        // `evicted()` is the server's cue to log a slow client, so it must be
        // true only for one: a peer that hung up on us is an ordinary
        // disconnect, however the failing send discovers it.
        let (_dir, _listener, server, peer) = stalled_pair();
        drop(peer);
        assert_eq!(
            server.recv(),
            Err(Disconnected),
            "the reader must see the hangup",
        );

        // The reader seeing EOF says nothing about the writer, which is
        // blocked on an empty queue until a frame gives it something to fail
        // on. So queue exactly one (on a fresh pair it is always admitted,
        // so its own result proves nothing yet) and wait for the writer's
        // report instead of spinning. The *next* send observes the death only
        // after that report. A fixed retry count would only race the scheduler.
        let _ = server.send(status("after the hangup"));
        assert_eq!(
            server.drained.recv_timeout(Duration::from_secs(5)),
            Ok(()),
            "the writer must report the failed write",
        );
        assert_eq!(
            server.send(status("again")),
            Err(Disconnected),
            "sends must fail once the peer is gone",
        );
        assert!(!server.evicted(), "an ordinary hangup is not an eviction");
    }
}
