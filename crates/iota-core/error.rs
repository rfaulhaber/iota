use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("byte offset {offset} is out of bounds (buffer length: {len} bytes)")]
    OffsetOutOfBounds { offset: usize, len: usize },

    #[error("byte offset {offset} is not on a UTF-8 character boundary")]
    NotCharBoundary { offset: usize },

    #[error("line index {index} is out of bounds (buffer has {count} lines)")]
    LineIndexOutOfBounds { index: usize, count: usize },

    #[error("column {col} is out of bounds on line {line} (line has {line_len} bytes)")]
    ColumnOutOfBounds {
        line: usize,
        col: usize,
        line_len: usize,
    },

    #[error("invalid range: start ({start}) is after end ({end})")]
    InvalidRange { start: usize, end: usize },

    #[error("cursor index {index} is out of bounds ({count} cursors)")]
    CursorIndexOutOfBounds { index: usize, count: usize },

    #[error("cannot remove the last cursor")]
    LastCursor,

    #[error("invalid search pattern: {message}")]
    InvalidPattern { message: String },

    #[error("search matched too many results ({cap}+); narrow the pattern or range")]
    TooManyMatches { cap: usize },

    #[error("no buffer with the given id (it may have been closed)")]
    BufferNotFound,

    #[error("no view with the given id (it may have been closed)")]
    ViewNotFound,

    #[error("buffer has no associated file path; cannot save")]
    NoFilePath,

    #[error(
        "buffer was loaded with lossy decoding; \
         call acknowledge_lossy_load() before saving"
    )]
    LossyLoadNotAcknowledged,

    #[error(transparent)]
    Io(#[from] std::io::Error),
}
