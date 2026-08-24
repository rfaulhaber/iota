//! `file://` URIs for the language-server wire.
//!
//! LSP identifies documents by URI; iota identifies them by
//! [`Utf8Path`]. The mapping lives here so the encoding rules exist
//! exactly once. Only absolute paths make valid file URIs — callers
//! absolutize first (the ensure path joins relative paths onto the
//! workspace root).

use camino::{Utf8Path, Utf8PathBuf};

/// Percent-encode `path` as a `file://` URI. Unreserved characters and
/// `/` pass through; everything else — spaces, UTF-8 continuation
/// bytes — is percent-encoded byte-wise.
pub fn file_uri(path: &Utf8Path) -> String {
    let raw = path.as_str();
    let mut out = String::with_capacity(raw.len() + "file://".len());
    out.push_str("file://");
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(byte as char);
            }
            _ => {
                out.push('%');
                out.push_str(&format!("{byte:02X}"));
            }
        }
    }
    out
}

/// Decode a `file://` URI back to a path — [`file_uri`]'s inverse, plus
/// tolerance for an authority component (`file://localhost/x`) and for
/// servers that percent-encode more than iota does. `None` for other
/// schemes, malformed percent escapes, or paths that are not UTF-8.
pub fn uri_to_path(uri: &str) -> Option<Utf8PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = if rest.starts_with('/') {
        rest
    } else {
        &rest[rest.find('/')?..]
    };
    let raw = rest.as_bytes();
    let mut bytes = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' {
            let hex = raw.get(i + 1..i + 3)?;
            let hex = std::str::from_utf8(hex).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            bytes.push(raw[i]);
            i += 1;
        }
    }
    String::from_utf8(bytes).ok().map(Utf8PathBuf::from)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn plain_absolute_path_passes_through() {
        assert_eq!(
            file_uri(Utf8Path::new("/home/user/project/src/main.rs")),
            "file:///home/user/project/src/main.rs"
        );
    }

    #[test]
    fn spaces_and_unicode_are_percent_encoded() {
        assert_eq!(
            file_uri(Utf8Path::new("/tmp/my project/naïve.rs")),
            "file:///tmp/my%20project/na%C3%AFve.rs"
        );
    }

    #[test]
    fn decode_round_trips_and_tolerates_an_authority() {
        for path in ["/home/user/src/main.rs", "/tmp/my project/naïve.rs"] {
            assert_eq!(
                uri_to_path(&file_uri(Utf8Path::new(path))).unwrap(),
                Utf8Path::new(path)
            );
        }
        assert_eq!(
            uri_to_path("file://localhost/etc/hosts").unwrap(),
            Utf8Path::new("/etc/hosts")
        );
    }

    #[test]
    fn decode_rejects_other_schemes_and_broken_escapes() {
        assert_eq!(uri_to_path("https://example.com/x"), None);
        assert_eq!(uri_to_path("file:///bad%2"), None);
        assert_eq!(uri_to_path("file:///bad%zz"), None);
    }
}
