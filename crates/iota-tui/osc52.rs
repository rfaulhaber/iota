//! OSC 52 clipboard-write escape sequences (P4-23).
//!
//! Over OSC 52 the terminal itself handles the system clipboard, so a clipboard
//! write means emitting an escape sequence on the TUI's own stdout, not calling
//! an OS clipboard API. This needs no new dependency, and it works over SSH.
//! The caller (`lib.rs`) leaves the read handler unregistered: terminals widely
//! disable OSC 52 *read* by default (a remote program could otherwise silently
//! exfiltrate the clipboard), so reads get the client-side `Client` default,
//! which declines.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// RFC 4648 §4 standard base64 with `=` padding, hand-rolled so a single
/// write-only escape sequence doesn't pull in a dependency for it.
pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b1 = chunk.get(1).copied();
        let b2 = chunk.get(2).copied();
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(b1.unwrap_or(0)) << 8)
            | u32::from(b2.unwrap_or(0));

        out.push(ALPHABET[((n >> 18) & 0x3F) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 0x3F) as usize] as char);
        out.push(if b1.is_some() {
            ALPHABET[((n >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if b2.is_some() {
            ALPHABET[(n & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// The OSC 52 sequence that sets the system clipboard (register `c`) to
/// `text`. Terminated with BEL (`\x07`), the widely-supported form.
pub fn clipboard_write_sequence(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_encodes_to_empty_string() {
        assert_eq!(base64_encode(b""), "");
    }

    #[test]
    fn one_byte_remainder_pads_with_two_equals() {
        assert_eq!(base64_encode(b"f"), "Zg==");
    }

    #[test]
    fn two_byte_remainder_pads_with_one_equals() {
        assert_eq!(base64_encode(b"fo"), "Zm8=");
    }

    #[test]
    fn three_byte_chunk_has_no_padding() {
        assert_eq!(base64_encode(b"foo"), "Zm9v");
    }

    #[test]
    fn multi_chunk_known_vector() {
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn known_vector_hello() {
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
    }

    #[test]
    fn wraps_in_the_osc_52_escape_targeting_the_clipboard_register() {
        assert_eq!(clipboard_write_sequence("hi"), "\x1b]52;c;aGk=\x07");
    }
}
