//! The byte pipe to a language server (L-1).
//!
//! [`Transport`] abstracts where the bytes go so lifecycle logic tests
//! headless: production speaks to a child process's stdio (the LS-2
//! transport), tests speak to the in-memory [`ScriptedPeer`] — the far
//! end of the wire, driven move by move from the test body. No mock
//! binary on any CI platform.

use std::io::{Error as IoError, ErrorKind};
use std::process::Stdio;

use camino::Utf8Path;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::codec::{self, FrameDecoder};
use crate::message::Message;

/// The IO halves and kill switch a [`Transport`] resolves into.
pub struct TransportParts {
    pub reader: Box<dyn AsyncRead + Send + Unpin>,
    pub writer: Box<dyn AsyncWrite + Send + Unpin>,
    /// Hard-stop escalation for a server that outlives the bounded
    /// shutdown wait (L-10): SIGKILL for a child process, a no-op for
    /// the in-memory peer (its tasks are aborted instead). Must
    /// tolerate an already-exited server.
    pub kill: Box<dyn FnOnce() + Send>,
}

/// Where a server's bytes come from and go to. Implementations carry no
/// protocol logic — framing and correlation live above.
pub trait Transport: Send {
    fn into_parts(self: Box<Self>) -> TransportParts;
}

/// A language server as a child process speaking LSP over stdio — the
/// production transport (L-1).
pub struct ChildTransport {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl ChildTransport {
    /// Spawn `cmd args…` with `root` as its working directory. stderr is
    /// discarded: draining it would need a task this layer cannot spawn,
    /// and an undrained pipe would eventually block the server; capture
    /// is a deferred nicety (`docs/lsp.org` §14). Must be called within a
    /// tokio runtime context — the child's pipes register with its
    /// reactor.
    pub fn spawn(cmd: &str, args: &[String], root: &Utf8Path) -> std::io::Result<ChildTransport> {
        let mut child = Command::new(cmd)
            .args(args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| IoError::other("child spawned without stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| IoError::other("child spawned without stdout"))?;
        Ok(ChildTransport {
            child,
            stdin,
            stdout,
        })
    }
}

impl Transport for ChildTransport {
    fn into_parts(self: Box<Self>) -> TransportParts {
        let mut child = self.child;
        TransportParts {
            reader: Box::new(self.stdout),
            writer: Box::new(self.stdin),
            // SIGKILL; harmless on a server that already exited. The
            // dropped `Child` is reaped by tokio's orphan queue.
            kill: Box::new(move || {
                let _ = child.start_kill();
            }),
        }
    }
}

/// In-memory transport backed by [`tokio::io::duplex`]; the matching
/// [`ScriptedPeer`] holds the far end.
pub struct MemoryTransport {
    io: DuplexStream,
}

impl Transport for MemoryTransport {
    fn into_parts(self: Box<Self>) -> TransportParts {
        let (reader, writer) = tokio::io::split(self.io);
        TransportParts {
            reader: Box::new(reader),
            writer: Box::new(writer),
            kill: Box::new(|| {}),
        }
    }
}

/// Create a connected in-memory wire: the [`MemoryTransport`] goes to
/// [`ServerInstance::start`](crate::ServerInstance::start), the
/// [`ScriptedPeer`] stays with the test.
pub fn scripted_pair() -> (MemoryTransport, ScriptedPeer) {
    let (near, far) = tokio::io::duplex(1024 * 1024);
    (
        MemoryTransport { io: near },
        ScriptedPeer {
            io: far,
            decoder: FrameDecoder::new(),
        },
    )
}

/// A fake language server: reads what the editor sent, answers exactly
/// as scripted — including not at all, or with garbage bytes.
pub struct ScriptedPeer {
    io: DuplexStream,
    decoder: FrameDecoder,
}

impl ScriptedPeer {
    /// The next message the editor sent; `None` once the editor closes
    /// its writer (shutdown). Traffic that fails to frame or parse is
    /// skipped with a warning — the editor sending garbage is a bug the
    /// asserting test will surface as a missing message.
    pub async fn recv(&mut self) -> Option<Message> {
        loop {
            loop {
                match self.decoder.next_frame() {
                    Ok(Some(payload)) => match serde_json::from_slice(&payload) {
                        Ok(value) => match Message::from_json(value) {
                            Ok(message) => return Some(message),
                            Err(err) => log::warn!("scripted peer: unclassifiable message: {err}"),
                        },
                        Err(err) => log::warn!("scripted peer: invalid JSON: {err}"),
                    },
                    Ok(None) => break,
                    Err(err) => log::warn!("scripted peer: malformed frame: {err}"),
                }
            }
            let mut chunk = [0u8; 4096];
            match self.io.read(&mut chunk).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => self.decoder.feed(&chunk[..n]),
            }
        }
    }

    /// Send a message to the editor, framed and serialized.
    pub async fn send(&mut self, message: Message) -> std::io::Result<()> {
        let payload = serde_json::to_vec(&message.into_json())
            .map_err(|err| IoError::new(ErrorKind::InvalidData, err))?;
        self.io.write_all(&codec::encode(&payload)).await
    }

    /// Send raw bytes — garbage injection for the recovery tests.
    pub async fn send_raw(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.io.write_all(bytes).await
    }

    /// Hang up: the editor's reader sees EOF — the crash/exit shape.
    pub fn close(self) {}
}
