//! Protocol version negotiation (DESIGN §6.4).

use serde::{Deserialize, Serialize};

/// The wire protocol version, advertised by the client in `Hello` and agreed by
/// the server in `HelloResult`.
///
/// Compatibility is a shared `major`; a higher `minor` is additive-only. Until
/// the end of Phase 5 the protocol is unstable and `major` stays `0` (DESIGN
/// §6.4): breaking changes are expected and the in-tree clients are updated
/// atomically with the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

impl ProtocolVersion {
    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }

    /// Whether a peer speaking `self` can talk to one speaking `other`.
    ///
    /// Same `major` ⇒ compatible; minor differences are additive and tolerated.
    pub const fn is_compatible_with(self, other: ProtocolVersion) -> bool {
        self.major == other.major
    }
}

/// The protocol version this build speaks.
pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::new(0, 1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_major_is_compatible() {
        assert!(ProtocolVersion::new(0, 1).is_compatible_with(ProtocolVersion::new(0, 7)));
    }

    #[test]
    fn different_major_is_incompatible() {
        assert!(!ProtocolVersion::new(0, 1).is_compatible_with(ProtocolVersion::new(1, 0)));
    }
}
