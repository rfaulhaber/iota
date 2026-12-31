use thiserror::Error;

use crate::io::FileIdentity;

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

    #[error("no workspace with the given id (it may have been closed)")]
    WorkspaceNotFound,

    #[error("the default workspace cannot be closed")]
    DefaultWorkspace,

    #[error("workspace still has {buffers} buffer(s); close them first")]
    WorkspaceNotEmpty { buffers: usize },

    #[error("buffer has no associated file path; cannot save")]
    NoFilePath,

    #[error(
        "buffer was loaded with lossy decoding; \
         call acknowledge_lossy_load() before saving"
    )]
    LossyLoadNotAcknowledged,

    #[error("{path} {}", if *appeared {
        "exists on disk but the buffer was not read from it"
    } else {
        "changed on disk since the buffer read it"
    })]
    ChangedOnDisk {
        path: camino::Utf8PathBuf,
        /// A file exists where none was expected (a new-file open, a save-as),
        /// as opposed to a known file whose identity changed.
        appeared: bool,
        /// The file the write found; `None` when the target vanished again.
        found: Option<FileIdentity>,
    },

    /// An existing file the process may not write. A rename would replace it
    /// all the same, so a save has to be forced to do that.
    #[error("{path} is read-only")]
    ReadOnly {
        path: camino::Utf8PathBuf,
        /// The file the write found.
        found: FileIdentity,
    },

    #[error("journal {path}: {reason}")]
    MalformedJournal {
        path: camino::Utf8PathBuf,
        /// What is wrong with it: a header this build cannot read (another
        /// format, a newer version, a bad field), a file over the size cap,
        /// or text that is not UTF-8.
        reason: String,
    },

    #[error(transparent)]
    Io(#[from] std::io::Error),
}
