//! Protocol version negotiation (DESIGN §6.4).

use serde::{Deserialize, Serialize};

/// The wire protocol version, advertised by the client in `Hello` and agreed by
/// the server in `HelloResult`.
///
/// Compatibility is a shared `major`; a higher `minor` is additive-only
/// (DESIGN §6.4).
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

    /// Whether this version includes the additive features introduced at
    /// `(major, minor)` — the gate a server applies to its *negotiated*
    /// per-connection version before emitting a notification a (major, m<minor)
    /// client has no arm for (minor-gated emission, not decode tolerance).
    pub const fn at_least(self, major: u16, minor: u16) -> bool {
        self.major == major && self.minor >= minor
    }
}

/// The protocol version this build speaks.
///
/// Additive changes bump `minor`; breaking changes bump `major`, regenerate
/// the golden pins (`iota-protocol/tests/golden.rs`), and update
/// [`GOLDEN_CORPUS_DIGEST`]. Until 1.0 is tagged every client is in-tree and
/// updated atomically with the server, so a major bump needs no
/// interoperability period — only the deliberate act above. From the tag on, a
/// major bump also ships a migration (CHANGELOG.org, the 1.x promise).
///
/// Structs encode positionally, so a change to a struct's fields is breaking
/// on the wire. Enum arms are name-keyed, so a new one is additive; the hint
/// lists ([`LineHint`], [`ViewHint`]) exist so that the next visual is one.
///
/// [`LineHint`]: crate::render::LineHint
/// [`ViewHint`]: crate::message::ViewHint
pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::new(3, 0);

/// FNV-1a 64 digest of every golden-corpus pin (`iota-protocol/tests/golden.rs`),
/// in file order.
///
/// Changing any pin — intentionally, for a wire-format change, or by
/// accident — fails the corpus-digest test (`golden.rs`,
/// `corpus_digest_is_pinned_beside_the_version`) until this constant is
/// updated. Updating it here, next to [`PROTOCOL_VERSION`], is the
/// deliberate act a wire change requires: it must bump `PROTOCOL_VERSION`,
/// regenerate the affected pins, and recompute this digest from the new
/// corpus. There is no other way to make the test pass.
pub const GOLDEN_CORPUS_DIGEST: u64 = 0xaa8a7e695cb87dee;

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

    #[test]
    fn a_version_has_what_came_with_its_major_up_to_its_minor() {
        let version = ProtocolVersion::new(3, 1);
        assert!(version.at_least(3, 0));
        assert!(version.at_least(3, 1));
        assert!(!version.at_least(3, 2));
        // Another major is another protocol, not a later stage of this one.
        assert!(!version.at_least(2, 0));
        assert!(!version.at_least(4, 0));
    }

    /// The wire 1.0 ships. A bump is the deliberate act described above, and
    /// updates this test with it.
    #[test]
    fn the_wire_is_3_0() {
        assert_eq!(PROTOCOL_VERSION, ProtocolVersion::new(3, 0));
        assert_eq!(GOLDEN_CORPUS_DIGEST, 0xaa8a7e695cb87dee);
    }
}
