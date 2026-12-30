//! `file://` URIs for the language-server wire.
//!
//! LSP identifies documents by URI; iota identifies them by
//! [`Utf8Path`]. The mapping lives here so the encoding rules exist
//! exactly once. Only absolute paths make valid file URIs — callers
//! resolve a relative path first. Servers escape more or less of a path than
//! [`file_uri`] does, so an incoming URI is compared by the path it decodes
//! to, never as a string.
//!
//! A `file://` URI is POSIX-shaped, so Windows paths need their own rules
//! to match what rust-analyzer and VS Code put on the wire: backslashes
//! become `/` (and back), the drive colon is left literal rather than
//! percent-encoded (`C:`, not `C%3A`), and a UNC path
//! (`\\server\share\...`, or its `\\?\UNC\server\share\...` verbatim form)
//! becomes a URI authority — `file://server/share/...` — instead of living
//! in the path. The `\\?\` verbatim prefix itself is just Windows's own
//! escape from `MAX_PATH` and path normalization; it is stripped, not
//! reproduced. [`encode`]/[`decode`] take the platform as a `windows` flag
//! rather than reading `cfg!` themselves, so both branches type-check and
//! are unit-tested on every host — the same reason `iota-protocol`'s
//! `platform_socket_name` takes a `cfg!` result rather than checking it
//! internally; [`file_uri`]/[`uri_to_path`] pass `cfg!(windows)` for real
//! use.

use camino::{Utf8Path, Utf8PathBuf};

/// Percent-encode `path` as a `file://` URI (`cfg!(windows)` selects the
/// encoding rules — see the module doc).
pub fn file_uri(path: &Utf8Path) -> String {
    encode(path.as_str(), cfg!(windows))
}

/// Decode a `file://` URI back to a path — [`file_uri`]'s inverse
/// (`cfg!(windows)` selects the decoding rules — see the module doc), plus
/// tolerance for an authority component (`file://localhost/x`) and for
/// servers that percent-encode more than iota does. `None` for other
/// schemes, malformed percent escapes, or paths that are not UTF-8.
pub fn uri_to_path(uri: &str) -> Option<Utf8PathBuf> {
    decode(uri, cfg!(windows)).map(Utf8PathBuf::from)
}

/// Encode `raw` as a `file://` URI. On Unix, unreserved characters and `/`
/// pass through and everything else is percent-encoded byte-wise. On
/// Windows, `raw` is first split into a UNC authority (empty for an
/// ordinary drive or rootless path) and the path that follows it; the path
/// then has its backslashes turned to `/`, gains a leading `/` if it
/// doesn't already have the authority to anchor it, and is percent-encoded
/// with the drive colon added to the pass-through set.
fn encode(raw: &str, windows: bool) -> String {
    if windows {
        let (authority, remainder) = windows_split(raw);
        let mut path: String = remainder
            .chars()
            .map(|c| if c == '\\' { '/' } else { c })
            .collect();
        if !path.starts_with('/') {
            path.insert(0, '/');
        }
        format!(
            "file://{}{}",
            percent_encode(&authority, true),
            percent_encode(&path, true)
        )
    } else {
        format!("file://{}", percent_encode(raw, false))
    }
}

/// Decode `uri` back to a path string — [`encode`]'s inverse. `None` for
/// anything but a `file://` URI or a broken percent escape.
fn decode(uri: &str, windows: bool) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let (authority, remainder) = if rest.starts_with('/') {
        ("", rest)
    } else {
        let slash = rest.find('/')?;
        (&rest[..slash], &rest[slash..])
    };
    if windows {
        windows_path_from_uri(authority, remainder)
    } else {
        percent_decode(remainder)
    }
}

/// Split a Windows path into a UNC server authority (empty for an ordinary
/// drive or rootless path) and the remainder that follows it, unwrapping
/// the `\\?\` verbatim prefix and its `\\?\UNC\` form first — both turn up
/// in paths iota gets back from canonicalization and from rust-analyzer.
fn windows_split(raw: &str) -> (String, String) {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        split_unc_remainder(rest)
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        (String::new(), rest.to_owned())
    } else if let Some(rest) = raw.strip_prefix(r"\\") {
        split_unc_remainder(rest)
    } else {
        (String::new(), raw.to_owned())
    }
}

/// Split `rest` — a UNC path with its leading `\\` already removed — at its
/// first separator into the server name and the `\share\...` that follows.
fn split_unc_remainder(rest: &str) -> (String, String) {
    match rest.find(['\\', '/']) {
        Some(idx) => (rest[..idx].to_owned(), rest[idx..].to_owned()),
        None => (rest.to_owned(), String::new()),
    }
}

/// Rebuild a Windows path from a decoded URI's authority and path parts. A
/// non-`localhost` authority is a UNC server name, reassembled as
/// `\\server\...`. Otherwise the leading `/` before a drive letter
/// (`/C:/...`) is a URI-path artifact, not part of the Windows path, and is
/// dropped; without a drive letter the path is drive-relative and the `/`
/// stays. Either way every remaining `/` becomes `\`, since `/` can never
/// be part of a Windows file name.
fn windows_path_from_uri(authority: &str, remainder: &str) -> Option<String> {
    let decoded = percent_decode(remainder)?;
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        let authority = percent_decode(authority)?;
        return Some(format!(r"\\{authority}{}", decoded.replace('/', r"\")));
    }
    let after_slash = &decoded[1..];
    let has_drive = after_slash.len() >= 2
        && after_slash.as_bytes()[0].is_ascii_alphabetic()
        && after_slash.as_bytes()[1] == b':';
    let windows_path = if has_drive {
        after_slash
    } else {
        decoded.as_str()
    };
    Some(windows_path.replace('/', r"\"))
}

/// Percent-encode `s` byte-wise: unreserved characters and `/` pass
/// through unchanged. On Windows the drive colon joins that set — `C:`
/// survives literally, matching what rust-analyzer and VS Code send.
/// Everything else becomes `%XX`.
fn percent_encode(s: &str, windows: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(byte as char);
            }
            b':' if windows => out.push(':'),
            _ => {
                out.push('%');
                out.push_str(&format!("{byte:02X}"));
            }
        }
    }
    out
}

/// Percent-decode `s`, validating each escape and requiring valid UTF-8 —
/// [`percent_encode`]'s inverse. `None` on a malformed escape or non-UTF-8
/// output.
fn percent_decode(s: &str) -> Option<String> {
    let raw = s.as_bytes();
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
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    // The Unix rules are exercised through the platform-parametrised
    // helpers so they hold on every host, Windows CI included; the
    // public functions are covered by the platform-neutral cases below.

    #[test]
    fn unix_plain_absolute_path_passes_through() {
        assert_eq!(
            encode("/home/user/project/src/main.rs", false),
            "file:///home/user/project/src/main.rs"
        );
    }

    #[test]
    fn unix_spaces_and_unicode_are_percent_encoded() {
        assert_eq!(
            encode("/tmp/my project/naïve.rs", false),
            "file:///tmp/my%20project/na%C3%AFve.rs"
        );
    }

    #[test]
    fn unix_decode_round_trips_and_tolerates_an_authority() {
        for path in ["/home/user/src/main.rs", "/tmp/my project/naïve.rs"] {
            assert_eq!(decode(&encode(path, false), false).unwrap(), path);
        }
        assert_eq!(
            decode("file://localhost/etc/hosts", false).unwrap(),
            "/etc/hosts"
        );
    }

    #[test]
    fn unix_authority_other_than_localhost_is_still_just_discarded() {
        // Unlike Windows, a non-`localhost` authority names no UNC share on
        // Unix — it is tolerated the same way `localhost` is, kept only for
        // servers slightly looser than iota's own encoder.
        assert_eq!(decode("file://server/share/x", false).unwrap(), "/share/x");
    }

    #[test]
    fn unix_backslash_in_a_filename_round_trips() {
        let path = r"/tmp/back\slash.rs";
        let uri = encode(path, false);
        assert_eq!(uri, "file:///tmp/back%5Cslash.rs");
        assert_eq!(decode(&uri, false).unwrap(), path);
    }

    #[test]
    fn decode_rejects_other_schemes_and_broken_escapes() {
        for windows in [false, true] {
            assert_eq!(decode("https://example.com/x", windows), None);
            assert_eq!(decode("file:///bad%2", windows), None);
            assert_eq!(decode("file:///bad%zz", windows), None);
        }
        assert_eq!(uri_to_path("https://example.com/x"), None);
    }

    #[test]
    fn public_api_round_trips_the_host_platform() {
        // Paths compare by components, so this holds whichever separator
        // the host's decoder emits.
        let path = Utf8Path::new("/home/user/src/main.rs");
        assert_eq!(uri_to_path(&file_uri(path)).unwrap(), path);
    }

    #[test]
    fn windows_backslash_path_gets_forward_slashes_and_a_literal_drive_colon() {
        assert_eq!(
            encode(r"C:\Users\x\a b.rs", true),
            "file:///C:/Users/x/a%20b.rs"
        );
    }

    #[test]
    fn windows_forward_slash_drive_path_passes_through() {
        assert_eq!(
            encode("C:/already/forward", true),
            "file:///C:/already/forward"
        );
    }

    #[test]
    fn windows_verbatim_drive_prefix_is_unwrapped() {
        assert_eq!(encode(r"\\?\C:\x\y", true), "file:///C:/x/y");
    }

    #[test]
    fn windows_unc_path_becomes_a_uri_authority() {
        assert_eq!(encode(r"\\server\share\x", true), "file://server/share/x");
    }

    #[test]
    fn windows_verbatim_unc_prefix_is_unwrapped() {
        assert_eq!(
            encode(r"\\?\UNC\server\share\x", true),
            "file://server/share/x"
        );
    }

    #[test]
    fn windows_decode_restores_backslashes_and_drive_colon() {
        assert_eq!(
            decode("file:///C:/Users/x/a%20b.rs", true).unwrap(),
            r"C:\Users\x\a b.rs"
        );
    }

    #[test]
    fn windows_decode_tolerates_a_percent_encoded_drive_colon() {
        // VS Code encodes the drive colon; rust-analyzer does not. Both must
        // decode to the same path.
        assert_eq!(decode("file:///c%3A/x", true).unwrap(), r"c:\x");
    }

    #[test]
    fn windows_decode_tolerates_a_localhost_authority() {
        assert_eq!(decode("file://localhost/C:/x", true).unwrap(), r"C:\x");
    }

    #[test]
    fn windows_decode_unc_authority_becomes_a_share_path() {
        assert_eq!(
            decode("file://server/share/x", true).unwrap(),
            r"\\server\share\x"
        );
    }

    #[test]
    fn windows_decode_with_no_drive_keeps_a_rooted_backslash_path() {
        assert_eq!(decode("file:///x/y", true).unwrap(), r"\x\y");
    }

    #[test]
    fn windows_decode_rejects_other_schemes_and_broken_escapes() {
        assert_eq!(decode("https://example.com/x", true), None);
        assert_eq!(decode("file:///bad%2", true), None);
        assert_eq!(decode("file:///bad%zz", true), None);
    }

    #[test]
    fn windows_round_trips_a_drive_path_and_a_unc_path() {
        for path in [r"C:\Users\x\src\main.rs", r"\\server\share\x"] {
            assert_eq!(decode(&encode(path, true), true).unwrap(), path);
        }
    }
}
