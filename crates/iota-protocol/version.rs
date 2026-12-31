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
/// The *beta* qualifier is a compatibility-window waiver, not a stability
/// waiver: until the first release every client is in-tree and updated
/// atomically with the server, so a major bump needs no interoperability
/// period — only the deliberate act above. The waiver ends when 1.0 is
/// tagged: from the tag on, a major bump also ships a migration
/// (CHANGELOG.org, the 1.x promise).
///
/// Bumped to (2, 0) 2026-08-11 (GC-P): the GU-1 [`Style`] widening —
/// `underline` kind enum, `underline_color`, `strikethrough`. Structs encode
/// positionally, so the widening is breaking on the wire.
///
/// Bumped to (2, 1) 2026-08-25 (CS-1): the anchored-panel addition —
/// [`ServerNotification::PanelUpdate`]/[`PanelClose`] and the [`Panel`] /
/// [`PanelAnchor`] / [`PanelRow`] vocabulary (docs/completion.org CP-1).
/// Enum arms are name-keyed on the wire, so the addition is additive: the
/// first exercise of the minor path since the freeze.
///
/// Bumped to (3, 0) 2026-12-30 (DS-1): the display vocabulary
/// (docs/display.org DV-2). [`LineHint`] on lines and panel rows and
/// [`ViewHint`] on [`ViewInfo`] say how text may be drawn, and a view may
/// carry a `name`; [`Style`] gains the `attrs` bits; [`Place`] replaces
/// `ViewSnapshot`'s `top_line` and `ViewDelta`'s `scroll` and `truncate`; a
/// mouse event names a line instead of a window row; `AttachView` and
/// `DetachView` lose a `view` the server ignored; [`ViewportMoved`] carries
/// what tells a scroll from a layout report; [`PanelClick`] and `Panel`'s
/// `serial` let a panel answer the mouse. Most of these are struct fields, so
/// the bump is breaking. The hint lists exist so that the next visual is an
/// enum arm.
///
/// [`Style`]: crate::render::Style
/// [`ServerNotification::PanelUpdate`]: crate::message::ServerNotification::PanelUpdate
/// [`PanelClose`]: crate::message::ServerNotification::PanelClose
/// [`Panel`]: crate::render::Panel
/// [`PanelAnchor`]: crate::render::PanelAnchor
/// [`PanelRow`]: crate::render::PanelRow
/// [`LineHint`]: crate::render::LineHint
/// [`ViewHint`]: crate::message::ViewHint
/// [`ViewInfo`]: crate::message::ViewInfo
/// [`Place`]: crate::render::Place
/// [`ViewportMoved`]: crate::message::ClientNotification::ViewportMoved
/// [`PanelClick`]: crate::message::ClientNotification::PanelClick
pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::new(3, 0);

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
