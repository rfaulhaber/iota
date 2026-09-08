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
/// Goes through [`write_atomic`], whose contract governs what the finished
/// file looks like (modes, symlinks, hard links). Refuses to save while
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
///
/// # The save contract (Unix)
///
/// A rename replaces a directory entry, so an atomic write is only safe as a
/// *save* if it reproduces what the entry it replaces described. This function
/// is the single choke point where that is decided — every save in the editor
/// reaches it — and it holds to:
///
/// - **An existing regular file keeps its permission bits** (`mode & 0o777`),
///   set on the temp file before the rename so the mode lands with the
///   content. The setuid, setgid and sticky bits are deliberately dropped: a
///   text editor rewriting a file's contents must not carry privilege
///   annotations onto bytes the user just changed.
/// - **A symlink is followed, never replaced.** The link resolves through
///   `canonicalize`, the temp file is created beside the *referent* (same
///   filesystem, so the rename cannot fail with `EXDEV`), and the referent's
///   mode is preserved. The link itself is untouched. A link that cannot be
///   resolved — dangling, or a loop — is refused and nothing is written.
/// - **A new file is created like any other new file**: mode `0o666` filtered
///   by the process umask, never the `0o600` a bare temp file would carry.
/// - **Anything else is refused**: a directory, fifo, socket or device target
///   errs rather than being renamed over, and a metadata error propagates
///   rather than falling back to a default mode.
/// - **Hard links are not preserved.** The rename detaches the target from any
///   other name sharing its inode, which then keeps the old contents — the
///   same trade vim makes by default. Durability and atomicity are worth more
///   here than link sharing.
/// - **The parent directory is fsynced after the rename**, so the rename
///   itself — not just the bytes — survives a crash. A filesystem that rejects
///   fsync on a directory is logged, not failed: the save has already landed.
///
/// Non-Unix targets keep the plain temp-and-persist behavior; permissions and
/// symlink semantics there are a separate model.
pub async fn write_atomic(target: &Utf8Path, bytes: Vec<u8>) -> Result<()> {
    let target_owned = target.to_owned();
    let join_result =
        tokio::task::spawn_blocking(move || write_atomic_blocking(&target_owned, &bytes)).await;

    match join_result {
        Ok(inner) => inner,
        Err(join_err) => Err(Error::Io(std::io::Error::other(join_err))),
    }
}

/// Mode requested for a file the save creates. The umask filters it, so this
/// is "whatever an ordinary create would produce", not a world-writable file.
#[cfg(unix)]
const NEW_FILE_MODE: u32 = 0o666;

/// A refusal with no dedicated error variant. [`Error::Io`] is transparent, so
/// `message` is what the io-effect job hands Lua under the generic `io_write`
/// code.
#[cfg(unix)]
fn refuse(message: String) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message,
    ))
}

/// Where an atomic write actually lands, and the mode the finished file must
/// carry (`None` for a file that does not exist yet).
#[cfg(unix)]
fn resolve_write_target(target: &Utf8Path) -> Result<(Utf8PathBuf, Option<u32>)> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = match fs_err::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((target.to_owned(), None));
        }
        Err(err) => return Err(Error::Io(err)),
    };

    if metadata.file_type().is_symlink() {
        let resolved = fs_err::canonicalize(target).map_err(|err| {
            refuse(format!(
                "cannot resolve the symlink {target} to a file to write: {err}"
            ))
        })?;
        let resolved = Utf8PathBuf::from_path_buf(resolved).map_err(|path| {
            refuse(format!(
                "the symlink {target} resolves to the non-UTF-8 path {}",
                path.display()
            ))
        })?;
        let referent = fs_err::symlink_metadata(&resolved)?;
        if !referent.is_file() {
            return Err(refuse(format!(
                "refusing to write {target}: it points at {resolved}, which is not a regular file"
            )));
        }
        return Ok((resolved, Some(referent.permissions().mode() & 0o777)));
    }

    if !metadata.is_file() {
        return Err(refuse(format!(
            "refusing to write {target}: it is not a regular file"
        )));
    }
    Ok((
        target.to_owned(),
        Some(metadata.permissions().mode() & 0o777),
    ))
}

/// Flush the directory entry a `persist` just created. Without this the bytes
/// are durable but the rename naming them may not be.
#[cfg(unix)]
fn sync_parent_dir(dir: &Utf8Path) {
    if let Err(err) = fs_err::File::open(dir).and_then(|handle| handle.sync_all()) {
        // The rename is already visible; only its survival across a crash is
        // at stake, and some filesystems simply reject fsync on a directory.
        // Failing a save that landed would be the worse answer.
        log::warn!("could not flush the directory {dir} after an atomic write: {err}");
    }
}

#[cfg(unix)]
fn write_atomic_blocking(target: &Utf8Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let (destination, mode) = resolve_write_target(target)?;
    let parent = parent_dir_for_temp(&destination);
    let mut temp = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(
            mode.unwrap_or(NEW_FILE_MODE),
        ))
        .tempfile_in(&parent)?;
    std::io::Write::write_all(&mut temp, bytes)?;
    if let Some(mode) = mode {
        // `Builder::permissions` is filtered by the umask — right for a file
        // being created, wrong for one whose mode is being reproduced, which
        // must come back verbatim however restrictive this process's umask is.
        fs_err::set_permissions(temp.path(), std::fs::Permissions::from_mode(mode))?;
    }
    temp.as_file().sync_all()?;
    temp.persist(&destination).map_err(|e| Error::Io(e.error))?;
    sync_parent_dir(&parent);
    Ok(())
}

#[cfg(not(unix))]
fn write_atomic_blocking(target: &Utf8Path, bytes: &[u8]) -> Result<()> {
    let parent = parent_dir_for_temp(target);
    let mut temp = tempfile::NamedTempFile::new_in(&parent)?;
    std::io::Write::write_all(&mut temp, bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(target).map_err(|e| Error::Io(e.error))?;
    Ok(())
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

    // ── The save contract on Unix: modes, symlinks, hard links ────────

    #[cfg(unix)]
    fn mode_of(path: &Utf8Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs_err::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    fn chmod(path: &Utf8Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs_err::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn save_preserves_an_executable_mode() {
        let dir = tempdir();
        let path = path_in(&dir, "script.sh");
        fs_err::write(&path, b"#!/bin/sh\n").unwrap();
        chmod(&path, 0o755);

        write_atomic(&path, b"#!/bin/sh\necho hi\n".to_vec())
            .await
            .unwrap();

        assert_eq!(mode_of(&path), 0o755);
        assert_eq!(fs_err::read(&path).unwrap(), b"#!/bin/sh\necho hi\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn save_preserves_a_restricted_mode() {
        let dir = tempdir();
        let path = path_in(&dir, "secrets.txt");
        fs_err::write(&path, b"old").unwrap();
        chmod(&path, 0o640);

        write_atomic(&path, b"new".to_vec()).await.unwrap();

        assert_eq!(mode_of(&path), 0o640);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_file_is_created_like_any_other_file() {
        let dir = tempdir();
        // The control file goes through the ordinary create path, so it
        // carries whatever this process's umask allows — the mode a save
        // must produce too. Never read or set the umask here: the test
        // process is shared with every other concurrently running test.
        let control = path_in(&dir, "control.txt");
        fs_err::write(&control, b"control").unwrap();
        let path = path_in(&dir, "fresh.txt");

        write_atomic(&path, b"fresh".to_vec()).await.unwrap();

        assert_eq!(mode_of(&path), mode_of(&control));
        assert_eq!(fs_err::read(&path).unwrap(), b"fresh");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn save_through_a_symlink_updates_the_referent() {
        let dir = tempdir();
        let referent = path_in(&dir, "real.txt");
        fs_err::write(&referent, b"old").unwrap();
        chmod(&referent, 0o640);
        let link = path_in(&dir, "link.txt");
        std::os::unix::fs::symlink(referent.as_std_path(), link.as_std_path()).unwrap();

        write_atomic(&link, b"new".to_vec()).await.unwrap();

        assert!(
            fs_err::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink itself must survive the save"
        );
        assert_eq!(fs_err::read(&link).unwrap(), b"new");
        assert_eq!(fs_err::read(&referent).unwrap(), b"new");
        assert_eq!(mode_of(&referent), 0o640);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dangling_symlink_is_refused() {
        let dir = tempdir();
        let missing = path_in(&dir, "gone.txt");
        let link = path_in(&dir, "link.txt");
        std::os::unix::fs::symlink(missing.as_std_path(), link.as_std_path()).unwrap();

        let err = write_atomic(&link, b"new".to_vec()).await.unwrap_err();

        assert!(
            err.to_string().contains("symlink"),
            "the refusal must name the unresolvable symlink: {err}"
        );
        assert!(!missing.exists(), "nothing may be created behind the link");
        assert!(
            fs_err::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_directory_target_is_refused() {
        let dir = tempdir();
        let sub = path_in(&dir, "subdir");
        fs_err::create_dir(&sub).unwrap();

        let err = write_atomic(&sub, b"x".to_vec()).await.unwrap_err();

        assert!(
            err.to_string().contains("regular file"),
            "the refusal must say why: {err}"
        );
        assert!(sub.is_dir(), "the directory is untouched");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_write_leaves_the_target_untouched() {
        let dir = tempdir();
        let path = path_in(&dir, "keep.txt");
        fs_err::write(&path, b"original").unwrap();
        chmod(&path, 0o640);
        // A read-only directory denies the temp file, so the write fails
        // before anything can reach the target.
        let dir_path = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        chmod(&dir_path, 0o500);
        let outcome = write_atomic(&path, b"replacement".to_vec()).await;
        chmod(&dir_path, 0o700);

        assert!(
            outcome.is_err(),
            "a read-only directory must deny the write (is this running as root?)"
        );
        assert_eq!(fs_err::read(&path).unwrap(), b"original");
        assert_eq!(mode_of(&path), 0o640);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_atomic_write_breaks_a_hard_link() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempdir();
        let a = path_in(&dir, "a.txt");
        let b = path_in(&dir, "b.txt");
        fs_err::write(&a, b"shared").unwrap();
        fs_err::hard_link(&a, &b).unwrap();
        assert_eq!(fs_err::metadata(&a).unwrap().nlink(), 2);

        write_atomic(&a, b"changed".to_vec()).await.unwrap();

        assert_eq!(fs_err::read(&a).unwrap(), b"changed");
        assert_eq!(
            fs_err::read(&b).unwrap(),
            b"shared",
            "rename detaches the link: the other name keeps the old inode"
        );
        assert_eq!(fs_err::metadata(&a).unwrap().nlink(), 1);
    }
}
