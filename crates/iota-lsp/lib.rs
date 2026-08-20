//! LSP client mechanism (`docs/lsp.org`, expanding `DESIGN.org` §13).
//!
//! One crate, actor-per-server (L-1): JSON-RPC `Content-Length` framing
//! ([`codec`]), the message model ([`message`]), the transport abstraction
//! with its in-memory scripted peer ([`transport`]), and the per-server
//! task pair with request correlation, capability storage, and the
//! `starting → ready → dead` lifecycle ([`instance`]).
//!
//! Everything here is mechanism. Policy — which servers exist, when they
//! attach, what a request means — lives in Lua behind `iota-lua`'s shims
//! (L-7); this crate never depends on `iota-lua`, mirroring the
//! `iota-treesitter` relationship. None of it touches `iota-protocol`
//! either: this is a private wire between the editor core and a language
//! server process (L-2).

use thiserror::Error;

pub mod codec;
pub mod instance;
pub mod message;
pub mod transport;
pub mod uri;

pub use instance::{Event, Lifecycle, RequestToken, ServerInstance, ShutdownOutcome, Waker};
pub use message::{Message, RequestId, ResponseError};

/// Failures surfaced to callers of [`ServerInstance`].
#[derive(Debug, Error)]
pub enum Error {
    /// The server is `Dead` (crashed, exited, or shut down). The Lua
    /// layer surfaces this as `nil, {code = "lsp_down"}` (L-10).
    #[error("language server is not running")]
    ServerDown,
}
