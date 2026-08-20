//! Async file I/O primitives for buffers.
//!
//! These run in the background domain (tokio worker threads). The interactive
//! path never calls them directly; they are the job bodies behind the
//! dispatcher's `io` yield effect (`docs/async-loop.org` §8) — a command
//! parks at the yield, the scheduler runs the future, and the completion
//! resumes the coroutine on the main thread.
//!
//! The functions are intentionally narrow: load constructs a `Buffer`, save
//! transcribes one to disk atomically. Higher-level concerns (where to save,
//! when to save, what to do on failure) live in Lua.

use camino::{Utf8Path, Utf8PathBuf};

use crate::buffer::Buffer;
use crate::encoding;
use crate::error::{Error, Result};

/// Load a buffer from a file.
///
/// Detects encoding from the file's BOM (or assumes UTF-8 if no BOM),
/// decodes to UTF-8 internally, and constructs a fresh [`Buffer`] with
/// `file_path` set, `modified = false`, and `lossy_load` set if invalid
/// bytes were replaced.
pub async fn load_buffer(path: &Utf8Path) -> Result<Buffer> {
    let bytes = fs_err::tokio::read(path).await?;
    let encoding = encoding::detect(&bytes);
    let (text, lossy) = encoding::decode(&bytes, encoding);
    Ok(Buffer::from_loaded(
        &text,
        Some(Utf8PathBuf::from(path)),
        encoding,
        lossy,
    ))
}

/// Save a buffer to its associated file via an atomic rename.
///
/// Writes encoded bytes to a temporary file in the same directory, fsyncs,
/// then atomically renames over the target. Refuses to save while
/// `buffer.is_lossy_load()` is true and refuses if the buffer has no
/// `file_path`. On success, clears the buffer's modified flag.
pub async fn save_buffer(buffer: &mut Buffer) -> Result<()> {
    if buffer.is_lossy_load() {
        return Err(Error::LossyLoadNotAcknowledged);
    }
    let path = buffer.file_path().ok_or(Error::NoFilePath)?.to_owned();
    let bytes = encoding::encode(&buffer.text(), buffer.encoding());

    write_atomic(&path, bytes).await?;
    buffer.set_modified(false);
    Ok(())
}

/// Atomic file write: temp file in the same directory, fsync, rename.
///
/// Same-directory rename is atomic on POSIX and equivalent platforms.
/// `tempfile`'s synchronous API is used inside `spawn_blocking`; the cost
/// is identical to tokio::fs (which also delegates to a blocking thread)
/// and the API is cleaner for the temp+persist pattern.
pub async fn write_atomic(target: &Utf8Path, bytes: Vec<u8>) -> Result<()> {
    let target_owned = target.to_owned();
    let join_result = tokio::task::spawn_blocking(move || -> Result<()> {
        let parent = parent_dir_for_temp(&target_owned);
        let mut temp = tempfile::NamedTempFile::new_in(&parent)?;
        std::io::Write::write_all(&mut temp, &bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(&target_owned)
            .map_err(|e| Error::Io(e.error))?;
        Ok(())
    })
    .await;

    match join_result {
        Ok(inner) => inner,
        Err(join_err) => Err(Error::Io(std::io::Error::other(join_err))),
    }
}

/// Pick a directory for the temp file: the parent of `target`, or `.`.
///
/// `Utf8Path::parent` returns `Some("")` for bare filenames; that empty path
/// is not a valid directory for `tempfile::new_in`, so we substitute the
/// current working directory.
fn parent_dir_for_temp(target: &Utf8Path) -> Utf8PathBuf {
    match target.parent() {
        Some(p) if !p.as_str().is_empty() => p.to_owned(),
        _ => Utf8PathBuf::from("."),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::encoding::Encoding;

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn path_in(dir: &tempfile::TempDir, name: &str) -> Utf8PathBuf {
        Utf8PathBuf::from_path_buf(dir.path().join(name)).unwrap()
    }

    #[tokio::test]
    async fn load_utf8_clean() {
        let dir = tempdir();
        let path = path_in(&dir, "hello.txt");
        fs_err::tokio::write(&path, b"hello world").await.unwrap();

        let buf = load_buffer(&path).await.unwrap();
        assert_eq!(buf.text(), "hello world");
        assert_eq!(buf.encoding(), Encoding::Utf8);
        assert!(!buf.is_lossy_load());
        assert!(!buf.is_modified());
        assert_eq!(buf.file_path(), Some(path.as_path()));
    }

    #[tokio::test]
    async fn load_utf8_with_bom() {
        let dir = tempdir();
        let path = path_in(&dir, "bom.txt");
        let mut bytes = encoding::UTF8_BOM.to_vec();
        bytes.extend_from_slice(b"hello");
        fs_err::tokio::write(&path, &bytes).await.unwrap();

        let buf = load_buffer(&path).await.unwrap();
        assert_eq!(buf.text(), "hello");
        assert_eq!(buf.encoding(), Encoding::Utf8Bom);
        assert!(!buf.is_lossy_load());
    }

    #[tokio::test]
    async fn load_invalid_bytes_marks_lossy() {
        let dir = tempdir();
        let path = path_in(&dir, "junk.txt");
        fs_err::tokio::write(&path, b"abc\xFFdef").await.unwrap();

        let buf = load_buffer(&path).await.unwrap();
        assert!(buf.is_lossy_load());
        assert!(buf.text().contains('\u{FFFD}'));
    }

    #[tokio::test]
    async fn load_missing_file_errors() {
        let dir = tempdir();
        let path = path_in(&dir, "does-not-exist.txt");
        let err = load_buffer(&path).await.unwrap_err();
        assert!(matches!(err, Error::Io(_)));
    }

    #[tokio::test]
    async fn load_empty_file_yields_empty_buffer() {
        let dir = tempdir();
        let path = path_in(&dir, "empty.txt");
        fs_err::tokio::write(&path, b"").await.unwrap();

        let buf = load_buffer(&path).await.unwrap();
        assert_eq!(buf.text(), "");
        assert!(buf.is_empty());
    }

    #[tokio::test]
    async fn save_writes_bytes_and_clears_modified() {
        let dir = tempdir();
        let path = path_in(&dir, "out.txt");
        let mut buf = Buffer::from_loaded("initial", Some(path.clone()), Encoding::Utf8, false);
        buf.insert(buf.len_bytes(), " more").unwrap();
        assert!(buf.is_modified());

        save_buffer(&mut buf).await.unwrap();
        assert!(!buf.is_modified());

        let on_disk = fs_err::tokio::read(&path).await.unwrap();
        assert_eq!(on_disk, b"initial more");
    }

    #[tokio::test]
    async fn save_round_trips_utf8_bom() {
        let dir = tempdir();
        let path = path_in(&dir, "bom.txt");
        let mut buf = Buffer::from_loaded("hello", Some(path.clone()), Encoding::Utf8Bom, false);
        buf.insert(0, "x").unwrap();

        save_buffer(&mut buf).await.unwrap();

        let on_disk = fs_err::tokio::read(&path).await.unwrap();
        let mut expected = encoding::UTF8_BOM.to_vec();
        expected.extend_from_slice(b"xhello");
        assert_eq!(on_disk, expected);

        let reloaded = load_buffer(&path).await.unwrap();
        assert_eq!(reloaded.text(), "xhello");
        assert_eq!(reloaded.encoding(), Encoding::Utf8Bom);
    }

    #[tokio::test]
    async fn save_refuses_lossy_load() {
        let dir = tempdir();
        let path = path_in(&dir, "lossy.txt");
        let mut buf = Buffer::from_loaded("text", Some(path.clone()), Encoding::Utf8, true);

        let err = save_buffer(&mut buf).await.unwrap_err();
        assert!(matches!(err, Error::LossyLoadNotAcknowledged));
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn save_after_acknowledging_lossy_load_succeeds() {
        let dir = tempdir();
        let path = path_in(&dir, "ack.txt");
        let mut buf = Buffer::from_loaded("text", Some(path.clone()), Encoding::Utf8, true);
        buf.acknowledge_lossy_load();

        save_buffer(&mut buf).await.unwrap();
        let on_disk = fs_err::tokio::read(&path).await.unwrap();
        assert_eq!(on_disk, b"text");
    }

    #[tokio::test]
    async fn save_without_path_errors() {
        let mut buf = Buffer::from_loaded("text", None, Encoding::Utf8, false);
        let err = save_buffer(&mut buf).await.unwrap_err();
        assert!(matches!(err, Error::NoFilePath));
    }

    #[tokio::test]
    async fn save_overwrites_existing_file_atomically() {
        let dir = tempdir();
        let path = path_in(&dir, "exists.txt");
        fs_err::tokio::write(&path, b"old contents").await.unwrap();

        let mut buf =
            Buffer::from_loaded("new contents", Some(path.clone()), Encoding::Utf8, false);
        buf.insert(0, "X").unwrap();

        save_buffer(&mut buf).await.unwrap();

        let on_disk = fs_err::tokio::read(&path).await.unwrap();
        assert_eq!(on_disk, b"Xnew contents");
    }
}
