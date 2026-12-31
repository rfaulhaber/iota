//! Text encoding handling for buffer load/save.
//!
//! Iota's internal representation is always UTF-8 (matching `ropey`). Files
//! are detected on load, transcoded to UTF-8 for editing, and transcoded
//! back to the original encoding on save. The original encoding is stored
//! on the [`Buffer`](crate::buffer::Buffer) so a round trip preserves the
//! file's bytes when the content is UTF-8-clean.
//!
//! For Phase 1 the supported set is UTF-8 with optional BOM. Other encodings
//! are reserved as future variants on [`Encoding`]; the `lossy_load`
//! mechanism on [`Buffer`](crate::buffer::Buffer) guards correctness while
//! the encoding set grows: files with invalid bytes are flagged and cannot be
//! saved silently.

/// UTF-8 BOM bytes (EF BB BF).
pub const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// The encoding a buffer was loaded with (and will be saved with by default).
///
/// New variants will be added as the supported codec set grows. The variant
/// list is non-exhaustive; for "save as", callers should use `set_encoding`
/// rather than match on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Encoding {
    /// UTF-8 with no byte-order mark.
    #[default]
    Utf8,
    /// UTF-8 with a leading byte-order mark, preserved across save.
    Utf8Bom,
}

impl Encoding {
    /// The encoding's name in a crash-recovery journal header
    /// (workspaces_sessions.org WS-19). Journals outlive the process that
    /// wrote them, so a name, once shipped, never changes.
    pub fn name(self) -> &'static str {
        match self {
            Encoding::Utf8 => "utf-8",
            Encoding::Utf8Bom => "utf-8-bom",
        }
    }

    /// The encoding whose [`name`](Self::name) is `name`; `None` for a name
    /// this build does not know.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "utf-8" => Some(Encoding::Utf8),
            "utf-8-bom" => Some(Encoding::Utf8Bom),
            _ => None,
        }
    }
}

/// Detect the encoding of a byte slice from its prefix.
///
/// Only BOM-based detection is implemented; the fallback is [`Encoding::Utf8`].
/// The returned encoding describes the *file*, not the slice contents: for
/// `Utf8Bom`, the BOM is part of the file but not part of the decoded text.
pub fn detect(bytes: &[u8]) -> Encoding {
    if bytes.starts_with(&UTF8_BOM) {
        Encoding::Utf8Bom
    } else {
        Encoding::Utf8
    }
}

/// Decode `bytes` to a UTF-8 [`String`] using the given encoding.
///
/// Returns `(text, lossy)` where `lossy` is `true` if invalid byte sequences
/// were replaced with U+FFFD. Callers (typically `io::load_buffer`) propagate
/// `lossy` to the buffer's `lossy_load` flag so save will refuse until the
/// user acknowledges the lossy round-trip.
pub fn decode(bytes: &[u8], encoding: Encoding) -> (String, bool) {
    let payload = match encoding {
        Encoding::Utf8 => bytes,
        Encoding::Utf8Bom => bytes.strip_prefix(&UTF8_BOM).unwrap_or(bytes),
    };

    match std::str::from_utf8(payload) {
        Ok(s) => (s.to_owned(), false),
        Err(_) => (String::from_utf8_lossy(payload).into_owned(), true),
    }
}

/// Encode UTF-8 `text` to bytes for the given encoding.
///
/// For `Utf8Bom` the BOM is prepended. The buffer's text never contains the
/// BOM internally, even when the file's encoding is `Utf8Bom`.
pub fn encode(text: &str, encoding: Encoding) -> Vec<u8> {
    match encoding {
        Encoding::Utf8 => text.as_bytes().to_vec(),
        Encoding::Utf8Bom => {
            let mut out = Vec::with_capacity(UTF8_BOM.len() + text.len());
            out.extend_from_slice(&UTF8_BOM);
            out.extend_from_slice(text.as_bytes());
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_utf8_no_bom() {
        assert_eq!(detect(b"hello world"), Encoding::Utf8);
    }

    #[test]
    fn detect_utf8_with_bom() {
        let mut bytes = UTF8_BOM.to_vec();
        bytes.extend_from_slice(b"hello");
        assert_eq!(detect(&bytes), Encoding::Utf8Bom);
    }

    #[test]
    fn detect_empty_is_utf8() {
        assert_eq!(detect(&[]), Encoding::Utf8);
    }

    #[test]
    fn detect_partial_bom_is_utf8() {
        // Only the first two BOM bytes are present, which is not enough to be
        // a BOM.
        assert_eq!(detect(&[0xEF, 0xBB]), Encoding::Utf8);
    }

    #[test]
    fn decode_utf8_clean() {
        let (text, lossy) = decode(b"hello", Encoding::Utf8);
        assert_eq!(text, "hello");
        assert!(!lossy);
    }

    #[test]
    fn decode_utf8_with_multibyte() {
        let (text, lossy) = decode("café".as_bytes(), Encoding::Utf8);
        assert_eq!(text, "café");
        assert!(!lossy);
    }

    #[test]
    fn decode_utf8_invalid_marks_lossy() {
        // 0xFF is not valid in any UTF-8 sequence.
        let bytes = b"abc\xFFdef";
        let (text, lossy) = decode(bytes, Encoding::Utf8);
        assert!(lossy);
        // Replacement character is inserted.
        assert!(text.contains('\u{FFFD}'));
    }

    #[test]
    fn decode_utf8_bom_strips_prefix() {
        let mut bytes = UTF8_BOM.to_vec();
        bytes.extend_from_slice(b"hello");
        let (text, lossy) = decode(&bytes, Encoding::Utf8Bom);
        assert_eq!(text, "hello");
        assert!(!lossy);
    }

    #[test]
    fn decode_utf8_bom_without_bom_returns_payload() {
        // Tolerate a buffer typed as Utf8Bom whose bytes don't start with
        // the BOM (e.g. user changed encoding then re-encoded).
        let (text, lossy) = decode(b"hello", Encoding::Utf8Bom);
        assert_eq!(text, "hello");
        assert!(!lossy);
    }

    #[test]
    fn encode_utf8_roundtrip() {
        let bytes = encode("hello", Encoding::Utf8);
        assert_eq!(bytes, b"hello");
    }

    #[test]
    fn encode_utf8_bom_prepends_marker() {
        let bytes = encode("hello", Encoding::Utf8Bom);
        assert_eq!(&bytes[..3], &UTF8_BOM);
        assert_eq!(&bytes[3..], b"hello");
    }

    #[test]
    fn names_round_trip_and_unknown_names_are_none() {
        for encoding in [Encoding::Utf8, Encoding::Utf8Bom] {
            assert_eq!(Encoding::from_name(encoding.name()), Some(encoding));
        }
        assert_eq!(Encoding::Utf8.name(), "utf-8");
        assert_eq!(Encoding::Utf8Bom.name(), "utf-8-bom");
        assert_eq!(Encoding::from_name("latin-1"), None);
        assert_eq!(Encoding::from_name("UTF-8"), None);
    }

    #[test]
    fn encode_then_decode_is_identity() {
        for encoding in [Encoding::Utf8, Encoding::Utf8Bom] {
            let bytes = encode("héllo wörld", encoding);
            let (text, lossy) = decode(&bytes, encoding);
            assert_eq!(text, "héllo wörld");
            assert!(!lossy);
        }
    }
}
