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

    /// Whether this version includes the additive features introduced at
    /// `(major, minor)` — the gate a server applies to its *negotiated*
    /// per-connection version before emitting a notification a (major, m<minor)
    /// client has no arm for (P4-20: minor-gated emission, not decode
    /// tolerance).
    pub const fn at_least(self, major: u16, minor: u16) -> bool {
        self.major == major && self.minor >= minor
    }
}

/// The protocol version this build speaks.
///
/// Frozen 2026-07-09 at **1.0-beta** (Slice G-5, CLAUDE.md Protocol
/// Discipline Rule 5): the TUI has now been built against the protocol and
/// survived contact with real rendering, so this is no longer a design
/// surface that moves for free. From here, additive changes bump `minor`;
/// breaking changes bump `major`, regenerate the golden pins
/// (`iota-protocol/tests/golden.rs`), and update [`GOLDEN_CORPUS_DIGEST`].
/// The *beta* qualifier was a compatibility-window waiver, not a stability
/// waiver: before the first release both clients were in-tree and updated
/// atomically with the server, so a major bump needed no interoperability
/// period — only the deliberate act above. 1.0 ended the waiver: from it, a
/// major bump also ships a migration (CHANGELOG.org, the 1.x promise).
///
/// Bumped to (2, 0) 2026-08-11 (GC-P): the GU-1 [`Style`] widening —
/// `underline` kind enum, `underline_color`, `strikethrough`. Structs encode
/// positionally, so the widening is breaking on the wire; done under the
/// beta waiver, before 1.0-final makes it a migration.
///
/// Bumped to (2, 1) 2026-08-25 (CS-1): the anchored-panel addition —
/// [`ServerNotification::PanelUpdate`]/[`PanelClose`] and the [`Panel`] /
/// [`PanelAnchor`] / [`PanelRow`] vocabulary (docs/completion.org CP-1).
/// Enum arms are name-keyed on the wire, so the addition is additive: the
/// first exercise of the minor path since the freeze. The server suppresses
/// panel messages on connections that negotiated (2, 0).
///
/// [`Style`]: crate::render::Style
/// [`ServerNotification::PanelUpdate`]: crate::message::ServerNotification::PanelUpdate
/// [`PanelClose`]: crate::message::ServerNotification::PanelClose
/// [`Panel`]: crate::render::Panel
/// [`PanelAnchor`]: crate::render::PanelAnchor
/// [`PanelRow`]: crate::render::PanelRow
pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::new(2, 1);

/// FNV-1a 64 digest of every golden-corpus pin (`iota-protocol/tests/golden.rs`),
/// in file order.
///
/// Changing any pin — intentionally, for a wire-format change, or by
/// accident — fails the corpus-digest test (`golden.rs`,
/// `corpus_digest_is_pinned_beside_the_version`) until this constant is
/// updated. Updating it here, next to [`PROTOCOL_VERSION`], is the
/// deliberate act the freeze requires: a post-freeze wire change must bump
/// `PROTOCOL_VERSION`, regenerate the affected pins, and recompute this
/// digest from the new corpus. There is no other way to make the test pass.
pub const GOLDEN_CORPUS_DIGEST: u64 = 0x0baffdf3f491c02d;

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

    /// Phase 11 — workspaces, sessions, the file watcher, the crash-recovery
    /// journal and the workspace-edit preview — shipped with no wire change
    /// (docs/workspaces_sessions.org §11): the version is where CS-1 left
    /// it. A bump is the deliberate act described above, and updates this
    /// line with it.
    #[test]
    fn phase_11_left_the_wire_at_2_1() {
        assert_eq!(PROTOCOL_VERSION, ProtocolVersion::new(2, 1));
    }

    /// Phase 12 — help, the panel seam, tabs and horizontal scroll, the
    /// manual and the release — shipped with no wire change either
    /// (docs/documentation_and_polish.org §11), so 1.0 is (2, 1) with the
    /// corpus CS-1 pinned. A bump is the deliberate act described above,
    /// and updates this test with it.
    #[test]
    fn phase_12_left_the_wire_at_2_1() {
        assert_eq!(PROTOCOL_VERSION, ProtocolVersion::new(2, 1));
        assert_eq!(GOLDEN_CORPUS_DIGEST, 0x0baffdf3f491c02d);
    }
}
