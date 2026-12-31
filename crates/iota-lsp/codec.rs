//! `Content-Length` framing over a language server's wire (L-1).
//!
//! [`encode`] frames an outbound payload; [`FrameDecoder`] incrementally
//! extracts inbound payloads from an arbitrary chunking of the byte
//! stream. Decode errors are recoverable: the decoder discards the bytes it
//! knows to be bad and resynchronizes on the next plausible header start, so
//! the reader loop can log the error and keep calling. A misbehaving server
//! therefore garbles one frame, and the session continues.

use thiserror::Error;

/// Ceiling on the header block. Real LSP headers are two short ASCII
/// lines; a terminator that hasn't appeared within this many bytes means
/// the stream is garbage, not a slow frame.
const MAX_HEADER_BYTES: usize = 8 * 1024;

/// Ceiling on a declared payload size. Multi-megabyte responses do occur
/// (`textDocument/references` on a large workspace), but a length beyond
/// this is far more likely to be a corrupt header. Honoring it would
/// buffer without bound while waiting for a body that never comes.
const MAX_FRAME_BYTES: usize = 128 * 1024 * 1024;

const HEADER_TERMINATOR: &[u8] = b"\r\n\r\n";
const CONTENT_LENGTH: &[u8] = b"Content-Length";

/// A malformed frame. By the time the caller sees one of these the
/// decoder has already discarded the offending bytes and resynchronized;
/// calling [`FrameDecoder::next_frame`] again is always valid.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DecodeError {
    #[error("header block exceeds {MAX_HEADER_BYTES} bytes with no terminator")]
    HeaderTooLong,
    #[error("header block has no Content-Length field")]
    MissingContentLength,
    #[error("unparsable Content-Length value `{0}`")]
    BadContentLength(String),
    #[error("declared payload of {0} bytes exceeds the {MAX_FRAME_BYTES}-byte cap")]
    FrameTooLarge(usize),
}

/// Frame `payload` for the wire: `Content-Length` header plus body.
pub fn encode(payload: &[u8]) -> Vec<u8> {
    let header = format!("Content-Length: {}\r\n\r\n", payload.len());
    let mut out = Vec::with_capacity(header.len() + payload.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(payload);
    out
}

/// Incremental decoder for the inbound byte stream.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append raw bytes read from the transport.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Extract the next complete payload. `Ok(None)` means more bytes
    /// are needed; an `Err` reports a discarded malformed frame. Every
    /// error path consumes at least one byte, so a loop of
    /// `feed`/`next_frame` always terminates.
    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, DecodeError> {
        let Some(header_end) = find(&self.buf, HEADER_TERMINATOR) else {
            if self.buf.len() > MAX_HEADER_BYTES {
                // Skip one byte first so a giant block that itself
                // starts with `Content-Length` cannot resync in place
                // and stall forever.
                self.buf.drain(..1);
                self.resync();
                return Err(DecodeError::HeaderTooLong);
            }
            return Ok(None);
        };
        let body_start = header_end + HEADER_TERMINATOR.len();
        let len = match content_length(&self.buf[..header_end]) {
            Ok(len) if len > MAX_FRAME_BYTES => {
                self.buf.drain(..body_start);
                self.resync();
                return Err(DecodeError::FrameTooLarge(len));
            }
            Ok(len) => len,
            Err(err) => {
                self.buf.drain(..body_start);
                self.resync();
                return Err(err);
            }
        };
        let total = body_start + len;
        if self.buf.len() < total {
            return Ok(None);
        }
        let payload = self.buf[body_start..total].to_vec();
        self.buf.drain(..total);
        Ok(Some(payload))
    }

    /// Drop everything ahead of the next plausible header start: a full
    /// `Content-Length` occurrence, or a buffer-final prefix of one that
    /// the next `feed` may complete. Best-effort: garbage that happens
    /// to contain the marker yields another decode error, never a hang.
    fn resync(&mut self) {
        if let Some(pos) = find_ci(&self.buf, CONTENT_LENGTH) {
            self.buf.drain(..pos);
            return;
        }
        let max = CONTENT_LENGTH.len().min(self.buf.len());
        for keep in (1..=max).rev() {
            let tail = &self.buf[self.buf.len() - keep..];
            if tail.eq_ignore_ascii_case(&CONTENT_LENGTH[..keep]) {
                self.buf.drain(..self.buf.len() - keep);
                return;
            }
        }
        self.buf.clear();
    }
}

/// Parse the `Content-Length` value out of a header block. Header names
/// are matched case-insensitively and unknown headers (`Content-Type`)
/// are ignored, per the protocol's HTTP heritage.
fn content_length(header: &[u8]) -> Result<usize, DecodeError> {
    let text = String::from_utf8_lossy(header);
    for line in text.split("\r\n") {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            let value = value.trim();
            return value
                .parse()
                .map_err(|_| DecodeError::BadContentLength(value.to_string()));
        }
    }
    Err(DecodeError::MissingContentLength)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_ci(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn decode_all(decoder: &mut FrameDecoder) -> (Vec<Vec<u8>>, Vec<DecodeError>) {
        let mut frames = Vec::new();
        let mut errors = Vec::new();
        loop {
            match decoder.next_frame() {
                Ok(Some(frame)) => frames.push(frame),
                Ok(None) => return (frames, errors),
                Err(err) => errors.push(err),
            }
        }
    }

    #[test]
    fn round_trip_single_frame() {
        let mut decoder = FrameDecoder::new();
        decoder.feed(&encode(b"{\"x\":1}"));
        let (frames, errors) = decode_all(&mut decoder);
        assert_eq!(frames, vec![b"{\"x\":1}".to_vec()]);
        assert!(errors.is_empty());
    }

    #[test]
    fn round_trip_survives_byte_at_a_time_chunking() {
        let mut decoder = FrameDecoder::new();
        let wire = encode(b"hello frame");
        let mut frames = Vec::new();
        for byte in wire {
            decoder.feed(&[byte]);
            if let Some(frame) = decoder.next_frame().unwrap() {
                frames.push(frame);
            }
        }
        assert_eq!(frames, vec![b"hello frame".to_vec()]);
    }

    #[test]
    fn two_frames_in_one_feed() {
        let mut decoder = FrameDecoder::new();
        let mut wire = encode(b"one");
        wire.extend_from_slice(&encode(b"two"));
        decoder.feed(&wire);
        let (frames, errors) = decode_all(&mut decoder);
        assert_eq!(frames, vec![b"one".to_vec(), b"two".to_vec()]);
        assert!(errors.is_empty());
    }

    #[test]
    fn header_names_are_case_insensitive_and_extra_headers_ignored() {
        let mut decoder = FrameDecoder::new();
        decoder.feed(b"content-type: application/json\r\ncontent-length: 2\r\n\r\nok");
        let (frames, errors) = decode_all(&mut decoder);
        assert_eq!(frames, vec![b"ok".to_vec()]);
        assert!(errors.is_empty());
    }

    #[test]
    fn missing_content_length_recovers_to_next_frame() {
        let mut decoder = FrameDecoder::new();
        decoder.feed(b"Garbage: yes\r\n\r\n");
        decoder.feed(&encode(b"good"));
        let (frames, errors) = decode_all(&mut decoder);
        assert_eq!(errors, vec![DecodeError::MissingContentLength]);
        assert_eq!(frames, vec![b"good".to_vec()]);
    }

    #[test]
    fn bad_content_length_value_recovers() {
        let mut decoder = FrameDecoder::new();
        decoder.feed(b"Content-Length: banana\r\n\r\n");
        decoder.feed(&encode(b"after"));
        let (frames, errors) = decode_all(&mut decoder);
        assert_eq!(
            errors,
            vec![DecodeError::BadContentLength("banana".to_string())]
        );
        assert_eq!(frames, vec![b"after".to_vec()]);
    }

    #[test]
    fn oversized_declared_length_recovers() {
        let mut decoder = FrameDecoder::new();
        decoder.feed(b"Content-Length: 999999999999\r\n\r\n");
        decoder.feed(&encode(b"after"));
        let (frames, errors) = decode_all(&mut decoder);
        assert_eq!(errors, vec![DecodeError::FrameTooLarge(999_999_999_999)]);
        assert_eq!(frames, vec![b"after".to_vec()]);
    }

    #[test]
    fn unterminated_garbage_past_the_cap_recovers() {
        let mut decoder = FrameDecoder::new();
        decoder.feed(&vec![b'x'; MAX_HEADER_BYTES + 1]);
        let (frames, errors) = decode_all(&mut decoder);
        assert!(frames.is_empty());
        assert_eq!(errors, vec![DecodeError::HeaderTooLong]);
        decoder.feed(&encode(b"clean"));
        let (frames, errors) = decode_all(&mut decoder);
        assert_eq!(frames, vec![b"clean".to_vec()]);
        assert!(errors.is_empty());
    }

    #[test]
    fn resync_keeps_a_partial_header_tail() {
        let mut decoder = FrameDecoder::new();
        // Bad frame, then the first half of a real header; the rest of
        // the header arrives in the next feed.
        decoder.feed(b"Nope: x\r\n\r\nContent-Le");
        assert_eq!(decoder.next_frame(), Err(DecodeError::MissingContentLength));
        decoder.feed(b"ngth: 4\r\n\r\nbody");
        let (frames, errors) = decode_all(&mut decoder);
        assert_eq!(frames, vec![b"body".to_vec()]);
        assert!(errors.is_empty());
    }
}
