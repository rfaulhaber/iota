//! `file://` URIs for the language-server wire.
//!
//! LSP identifies documents by URI; iota identifies them by
//! [`Utf8Path`]. The mapping lives here so the encoding rules exist
//! exactly once. Only absolute paths make valid file URIs — callers
//! absolutize first (the ensure path joins relative paths onto the
//! workspace root).

use camino::Utf8Path;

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
}
