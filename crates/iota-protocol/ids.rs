//! Connection-scoped identifiers used on the wire.
//!
//! These are **not** `iota-core` slotmap keys (Protocol Discipline Rule 1). The
//! server allocates per-connection epoch handles and maps them to its internal
//! ids, so a client never holds a core type. They are opaque integers: clients
//! compare and echo them but never interpret them.

use serde::{Deserialize, Serialize};

/// Identifies a view within one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ViewId(pub u64);

/// Identifies a buffer within one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BufferId(pub u64);

/// Identifies a window in the client's layout tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WindowId(pub u64);

/// Correlates a request with its response (DESIGN §6.1). Unique per connection;
/// the issuer chooses the value and matches it on the reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RequestId(pub u64);

macro_rules! id_accessors {
    ($($t:ty),+ $(,)?) => {$(
        impl $t {
            pub const fn new(raw: u64) -> Self {
                Self(raw)
            }

            /// The underlying integer.
            pub const fn get(self) -> u64 {
                self.0
            }
        }
    )+};
}

id_accessors!(ViewId, BufferId, WindowId, RequestId);
