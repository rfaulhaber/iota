//! Async file I/O primitives for buffers.
//!
//! These run in the background domain (tokio worker threads). The interactive
//! path never calls them directly; they are the job bodies behind the
//! dispatcher's `io` yield effect (`docs/async-loop.org`): a command
//! parks at the yield, the scheduler runs the future, and the completion
//! resumes the coroutine on the main thread.
//!
//! The functions are narrow: load constructs a `Buffer`, and save transcribes
//! one to disk atomically. Unless forced, save refuses a file that changed on
//! disk since the buffer recorded it (`docs/async-loop.org`).
//! Higher-level concerns (where to save, when to save, what to do on failure)
//! are handled in Lua.

use std::time::{Duration, Instant, SystemTime};

use camino::{Utf8Path, Utf8PathBuf};

use crate::buffer::Buffer;
use crate::encoding;
use crate::error::{Error, Result};

/// What a buffer recorded about the file it was read from or last written
/// to (docs/async-loop.org): enough of the metadata to notice that another
/// program has written the file since. Recorded by [`load_buffer`] before the
/// read and by [`write_atomic`] from the temp file it renames into place;
/// compared by the write before it replaces the target.
///
/// Mtime alone misses a rewrite within one timestamp tick. The size catches
/// one that changes the length and, on Unix, the device/inode pair one that
/// renamed a new file over the old, which closes most of that gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl FileIdentity {
    pub fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            modified: metadata.modified().ok(),
            len: metadata.len(),
            #[cfg(unix)]
            dev: metadata.dev(),
            #[cfg(unix)]
            ino: metadata.ino(),
        }
    }

    /// The identity as one field of a crash-recovery journal's header
    /// (docs/workspaces_sessions.org): the modification time, the length
    /// and, on Unix, the device and inode, comma-separated. The time is
    /// `none` when the platform reported none, else seconds and nanoseconds
    /// from the epoch, with a leading `-` for a time before it. Never holds a
    /// tab or a newline.
    pub fn to_header(&self) -> String {
        let modified = match self.modified {
            None => "none".to_owned(),
            Some(time) => match time.duration_since(SystemTime::UNIX_EPOCH) {
                Ok(after) => format!("{}.{:09}", after.as_secs(), after.subsec_nanos()),
                Err(before) => {
                    let before = before.duration();
                    format!("-{}.{:09}", before.as_secs(), before.subsec_nanos())
                }
            },
        };
        #[cfg(unix)]
        let field = format!("{modified},{},{},{}", self.len, self.dev, self.ino);
        #[cfg(not(unix))]
        let field = format!("{modified},{}", self.len);
        field
    }

    /// Parse [`to_header`](Self::to_header)'s form; `None` for anything else.
    /// A Unix build needs the device and inode, because without them the
    /// identity could never compare equal to a stat's. Any other build
    /// writes neither and rejects a header that has them.
    pub fn from_header(field: &str) -> Option<Self> {
        let mut parts = field.split(',');
        let modified = match parts.next()? {
            "none" => None,
            time => Some(parse_header_time(time)?),
        };
        let len = parts.next()?.parse().ok()?;
        #[cfg(unix)]
        {
            let dev = parts.next()?.parse().ok()?;
            let ino = parts.next()?.parse().ok()?;
            if parts.next().is_some() {
                return None;
            }
            Some(Self {
                modified,
                len,
                dev,
                ino,
            })
        }
        #[cfg(not(unix))]
        {
            if parts.next().is_some() {
                return None;
            }
            Some(Self { modified, len })
        }
    }
}

/// `secs.nanos` after the epoch, or `-secs.nanos` before it. The nanoseconds
/// are always nine digits ([`FileIdentity::to_header`]), so a shorter
/// fraction is malformed rather than read as a count: `1.5` is not half a
/// second.
fn parse_header_time(text: &str) -> Option<SystemTime> {
    let (before, magnitude) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (secs, nanos) = magnitude.split_once('.')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(secs) || nanos.len() != 9 || !digits(nanos) {
        return None;
    }
    let nanos: u32 = nanos.parse().ok()?;
    let offset = std::time::Duration::new(secs.parse().ok()?, nanos);
    if before {
        SystemTime::UNIX_EPOCH.checked_sub(offset)
    } else {
        SystemTime::UNIX_EPOCH.checked_add(offset)
    }
}

/// What a save expects to find at its target before replacing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expected {
    /// Replace whatever is there: a forced save.
    Any,
    /// This file, which an earlier attempt was refused over and the user then
    /// agreed to replace, read-only or not. The answer is about the file they
    /// were asked about: one that differs from it is a conflict again.
    Agreed(FileIdentity),
    /// Nothing: a new-file open or a save-as onto a fresh path. A file that
    /// appeared there since is a conflict.
    NoFile,
    /// This file, as recorded at the load or the last save. A target that
    /// differs is a conflict; one that has gone missing since is not, since
    /// recreating a deleted file loses nothing.
    File(FileIdentity),
}

impl Expected {
    /// What an unforced save expects: the recorded file, or none.
    pub fn of(recorded: Option<FileIdentity>) -> Self {
        match recorded {
            Some(identity) => Expected::File(identity),
            None => Expected::NoFile,
        }
    }
}

/// The conflict check: `current` is what the write found at `target` (`None`
/// for nothing).
fn check_expected(
    target: &Utf8Path,
    expected: Expected,
    current: Option<FileIdentity>,
) -> Result<()> {
    let appeared = match (expected, current) {
        (Expected::Any, _) | (_, None) => return Ok(()),
        (Expected::File(known) | Expected::Agreed(known), Some(found)) if known == found => {
            return Ok(());
        }
        (Expected::File(_) | Expected::Agreed(_), Some(_)) => false,
        (Expected::NoFile, Some(_)) => true,
    };
    Err(Error::ChangedOnDisk {
        path: target.to_owned(),
        appeared,
        found: current,
    })
}

/// Load a buffer from a file.
///
/// Detects encoding from the file's BOM (or assumes UTF-8 if no BOM),
/// decodes to UTF-8 internally, and constructs a fresh [`Buffer`] with
/// `file_path` set, `modified = false`, and `lossy_load` set if invalid
/// bytes were replaced.
///
/// Only a regular file (or a link to one) is read: a FIFO blocks until some
/// writer appears and a device may never end, so anything else is refused on
/// its metadata, without being opened.
pub async fn load_buffer(path: &Utf8Path) -> Result<Buffer> {
    // The identity is taken *before* the bytes: a foreign write landing
    // between the two calls then pairs new bytes with an old identity, which
    // causes a spurious conflict on the next save but never a silent
    // overwrite. Symlinks are followed, since the referent is what a save's
    // rename replaces.
    let metadata = fs_err::tokio::metadata(path).await?;
    if metadata.is_dir() {
        return Err(refuse(format!("{path} is a directory")));
    }
    if !metadata.is_file() {
        return Err(refuse(format!("{path} is not a regular file")));
    }
    let identity = FileIdentity::from_metadata(&metadata);
    let bytes = fs_err::tokio::read(path).await?;
    let encoding = encoding::detect(&bytes);
    let (text, lossy) = encoding::decode(&bytes, encoding);
    let mut buffer = Buffer::from_loaded(&text, Some(Utf8PathBuf::from(path)), encoding, lossy);
    buffer.set_disk_identity(Some(identity));
    Ok(buffer)
}

/// Save a buffer to its associated file via an atomic rename.
///
/// Goes through [`write_atomic`], whose contract governs what the finished
/// file looks like (modes, symlinks, hard links). Refuses to save while
/// `buffer.is_lossy_load()` is true and refuses if the buffer has no
/// `file_path`. Unless `force`, refuses a file that changed on disk since
/// the buffer recorded it (`Error::ChangedOnDisk`, docs/async-loop.org) and
/// one the process may not write (`Error::ReadOnly`). On success,
/// clears the buffer's modified flag and records the written file's identity.
pub async fn save_buffer(buffer: &mut Buffer, force: bool) -> Result<()> {
    if buffer.is_lossy_load() {
        return Err(Error::LossyLoadNotAcknowledged);
    }
    let path = buffer.file_path().ok_or(Error::NoFilePath)?.to_owned();
    let bytes = encoding::encode(&buffer.text(), buffer.encoding());
    let expected = if force {
        Expected::Any
    } else {
        Expected::of(buffer.disk_identity())
    };

    let landed = write_atomic(&path, bytes, expected).await?;
    buffer.set_disk_identity(Some(landed));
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
/// *save* if it reproduces what the entry it replaces described. Every save
/// in the editor goes through this function, so it is the one place where that
/// is decided. The rules:
///
/// - **An existing regular file keeps its permission bits** (`mode & 0o777`),
///   set on the temp file before the rename, so the mode takes effect
///   together with the content. The setuid, setgid and sticky bits are
///   deliberately dropped: a text editor rewriting a file's contents must not
///   carry privilege annotations onto bytes the user just changed.
/// - **An existing regular file keeps its owner and group** as far as the
///   process may set them. The group decides who the middle digit of the mode
///   admits: `0o640` under another group hands the file to different readers.
///   So when the group cannot be kept its permission bits are cleared rather
///   than granted to whichever group the new file got. The temp file is
///   `0o600` until its ownership and mode are settled, so the content is never
///   readable by more people than the finished file is.
/// - **ACLs and extended attributes are not carried over**: they belong to
///   the inode the rename replaces.
/// - **A file the process may not write is refused** (`Error::ReadOnly`)
///   unless the write is forced (`Expected::Any`) or the user agreed to
///   replace that very file (`Expected::Agreed`). The rename itself needs
///   only the directory, so without the check a read-only file would be
///   replaced unasked. The check asks the kernel, by opening the file for
///   writing, because the mode bits say nothing about ACLs, immutable flags
///   or root. A forced write keeps the read-only mode.
/// - **A symlink is followed, never replaced.** The link resolves through
///   `canonicalize`, the temp file is created beside the *referent* (same
///   filesystem, so the rename cannot fail with `EXDEV`), and the referent's
///   mode is preserved. The link itself is untouched. A link that cannot be
///   resolved — dangling, or a loop — is refused and nothing is written.
/// - **A new file is created like any other new file**: mode `0o666` filtered
///   by the process umask, never the `0o600` a bare temp file would carry.
/// - **Anything else is refused**: a directory, fifo, socket or device target
///   returns an error rather than being renamed over, and a metadata error
///   propagates rather than falling back to a default mode.
/// - **Hard links are not preserved.** The rename detaches the target from any
///   other name sharing its inode, which then keeps the old contents. Vim
///   makes the same trade by default. Durability and atomicity are worth more
///   here than link sharing.
/// - **The parent directory is fsynced after the rename**, so that the rename
///   itself survives a crash, not just the bytes. A filesystem that rejects
///   fsync on a directory is logged and does not fail the save, because the
///   new file is already in place.
///
/// Non-Unix targets keep the plain temp-and-persist behavior; ownership,
/// permissions and symlink semantics there are a separate model, and a
/// read-only file there fails the rename itself. On Windows an open file does
/// too, and the write waits up to two seconds for it to be closed.
///
/// On every platform the write checks the target against `expected`
/// before it writes anything and again right before the rename, since the
/// fsync between them can take long enough for another program to write the
/// file. A mismatch is `Error::ChangedOnDisk` with the target untouched. A
/// conflict takes precedence over a read-only file: agreeing to replace a
/// read-only file must not also overwrite a change the user was not told
/// about.
///
/// Returns the identity of the file it renamed into place, read off the temp
/// file before the rename so it cannot describe another program's write.
pub async fn write_atomic(
    target: &Utf8Path,
    bytes: Vec<u8>,
    expected: Expected,
) -> Result<FileIdentity> {
    let target_owned = target.to_owned();
    let join_result = tokio::task::spawn_blocking(move || {
        write_atomic_blocking(&target_owned, &bytes, expected, None, || {})
    })
    .await;

    match join_result {
        Ok(inner) => inner,
        Err(join_err) => Err(Error::Io(std::io::Error::other(join_err))),
    }
}

/// [`write_atomic`] for the editor's own state files: there is no recorded
/// identity to check against (`Expected::Any`), and on Unix the file is
/// written owner-only (`0o600`) whether it is new or replaces one, since it
/// holds the user's history and text.
pub async fn write_atomic_private(target: &Utf8Path, bytes: Vec<u8>) -> Result<FileIdentity> {
    let target_owned = target.to_owned();
    let join_result = tokio::task::spawn_blocking(move || {
        write_atomic_blocking(
            &target_owned,
            &bytes,
            Expected::Any,
            Some(PRIVATE_FILE_MODE),
            || {},
        )
    })
    .await;

    match join_result {
        Ok(inner) => inner,
        Err(join_err) => Err(Error::Io(std::io::Error::other(join_err))),
    }
}

/// Owner-only, for state files.
const PRIVATE_FILE_MODE: u32 = 0o600;

/// Mode requested for a file the save creates. The umask filters it, so this
/// is "whatever an ordinary create would produce", not a world-writable file.
#[cfg(unix)]
const NEW_FILE_MODE: u32 = 0o666;

/// A refusal with no dedicated error variant. [`Error::Io`] is transparent, so
/// `message` is what the io-effect job hands Lua under the generic `io_write`
/// code.
fn refuse(message: String) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message,
    ))
}

/// The path an atomic write renames onto, and what is there now.
#[cfg(unix)]
struct WriteTarget {
    destination: Utf8PathBuf,
    /// The file currently at the destination (the referent, behind a
    /// symlink); `None` when there is none.
    existing: Option<Existing>,
}

/// What a save compares with, and reproduces of, the file it replaces.
#[cfg(unix)]
struct Existing {
    identity: FileIdentity,
    mode: u32,
    uid: u32,
    gid: u32,
}

#[cfg(unix)]
impl Existing {
    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            identity: FileIdentity::from_metadata(metadata),
            mode: metadata.mode() & 0o777,
            uid: metadata.uid(),
            gid: metadata.gid(),
        }
    }
}

#[cfg(unix)]
fn resolve_write_target(target: &Utf8Path) -> Result<WriteTarget> {
    let metadata = match fs_err::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(WriteTarget {
                destination: target.to_owned(),
                existing: None,
            });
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
        return Ok(WriteTarget {
            destination: resolved,
            existing: Some(Existing::from_metadata(&referent)),
        });
    }

    if !metadata.is_file() {
        return Err(refuse(format!(
            "refusing to write {target}: it is not a regular file"
        )));
    }
    Ok(WriteTarget {
        destination: target.to_owned(),
        existing: Some(Existing::from_metadata(&metadata)),
    })
}

/// Flush the directory entry a `persist` just created. Without this the bytes
/// are durable but the rename naming them may not be.
#[cfg(unix)]
fn sync_parent_dir(dir: &Utf8Path) {
    if let Err(err) = fs_err::File::open(dir).and_then(|handle| handle.sync_all()) {
        // The rename is already visible, so only its survival across a crash
        // is at stake, and some filesystems reject fsync on a directory.
        // Reporting failure for a save that succeeded would be worse.
        log::warn!("could not flush the directory {dir} after an atomic write: {err}");
    }
}

/// Refuse `destination`, a regular file, when the process may not write it.
/// Any other failure to open it (a running executable is `ETXTBSY`) says
/// nothing about permission, and the rename does not need the file open.
#[cfg(unix)]
fn check_writable(target: &Utf8Path, destination: &Utf8Path, found: FileIdentity) -> Result<()> {
    match fs_err::OpenOptions::new().write(true).open(destination) {
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => Err(Error::ReadOnly {
            path: target.to_owned(),
            found,
        }),
        _ => Ok(()),
    }
}

/// Give `file` the owner and group of the file it replaces, and return the
/// mode it may carry: `mode`, or `mode` without its group bits when the group
/// could not be kept, since they would admit a different group. Must run
/// before the mode is set, because a chown may clear bits.
#[cfg(unix)]
fn keep_ownership(
    file: &std::fs::File,
    (uid, gid): (u32, u32),
    mode: u32,
    target: &Utf8Path,
) -> Result<u32> {
    use std::os::unix::fs::{MetadataExt, fchown};

    let made = file.metadata()?;
    if (made.uid(), made.gid()) == (uid, gid)
        || fchown(file, Some(uid), Some(gid)).is_ok()
        || made.gid() == gid
    {
        return Ok(mode);
    }
    match fchown(file, None, Some(gid)) {
        Ok(()) => Ok(mode),
        Err(err) => {
            log::warn!(
                "cannot keep group {gid} on {target} ({err}); saved without group permissions"
            );
            Ok(mode & !0o070)
        }
    }
}

/// The body of [`write_atomic`]. `synced` runs between the fsync and the last
/// check of the target, so a test can act in that window.
#[cfg(unix)]
fn write_atomic_blocking(
    target: &Utf8Path,
    bytes: &[u8],
    expected: Expected,
    mode_override: Option<u32>,
    synced: impl FnOnce(),
) -> Result<FileIdentity> {
    use std::os::unix::fs::PermissionsExt;

    let WriteTarget {
        destination,
        existing,
    } = resolve_write_target(target)?;
    check_expected(
        target,
        expected,
        existing.as_ref().map(|file| file.identity),
    )?;
    if let Some(file) = &existing
        && !matches!(expected, Expected::Any | Expected::Agreed(_))
    {
        check_writable(target, &destination, file.identity)?;
    }
    let parent = parent_dir_for_temp(&destination);
    let new_file = existing.is_none() && mode_override.is_none();
    let mut temp = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(if new_file {
            NEW_FILE_MODE
        } else {
            PRIVATE_FILE_MODE
        }))
        .tempfile_in(&parent)?;
    std::io::Write::write_all(&mut temp, bytes)?;
    // A private write pins the mode, and the process's own ownership with it,
    // instead of reproducing the target's.
    let mode = match (mode_override, &existing) {
        (Some(mode), _) => Some(mode),
        (None, Some(file)) => Some(keep_ownership(
            temp.as_file(),
            (file.uid, file.gid),
            file.mode,
            target,
        )?),
        (None, None) => None,
    };
    if let Some(mode) = mode {
        // `Builder::permissions` is filtered by the umask. That is right for a
        // file being created and wrong for one whose mode is being
        // reproduced, which must come back verbatim however restrictive this
        // process's umask is.
        fs_err::set_permissions(temp.path(), std::fs::Permissions::from_mode(mode))?;
    }
    temp.as_file().sync_all()?;
    let landed = FileIdentity::from_metadata(&temp.as_file().metadata()?);
    synced();
    if expected != Expected::Any {
        let now = resolve_write_target(target)?;
        let found = now.existing.map(|file| file.identity);
        check_expected(target, expected, found)?;
        // If the symlink was pointed elsewhere meanwhile, the temp file is
        // beside a file that `target` no longer names.
        if now.destination != destination {
            return Err(Error::ChangedOnDisk {
                path: target.to_owned(),
                appeared: false,
                found,
            });
        }
    }
    temp.persist(&destination).map_err(|e| Error::Io(e.error))?;
    sync_parent_dir(&parent);
    Ok(landed)
}

#[cfg(not(unix))]
fn write_atomic_blocking(
    target: &Utf8Path,
    bytes: &[u8],
    expected: Expected,
    _mode_override: Option<u32>,
    synced: impl FnOnce(),
) -> Result<FileIdentity> {
    let check = || -> Result<()> {
        let current = match fs_err::metadata(target) {
            Ok(metadata) => Some(FileIdentity::from_metadata(&metadata)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(Error::Io(err)),
        };
        check_expected(target, expected, current)
    };
    check()?;
    let parent = parent_dir_for_temp(target);
    let mut temp = tempfile::NamedTempFile::new_in(&parent)?;
    std::io::Write::write_all(&mut temp, bytes)?;
    temp.as_file().sync_all()?;
    let landed = FileIdentity::from_metadata(&temp.as_file().metadata()?);
    synced();
    replace(temp, target, check)?;
    Ok(landed)
}

/// How long a write waits for other programs to close the file it replaces.
const IN_USE_LIMIT: Duration = Duration::from_secs(2);

/// Rename `temp` to `target` if `check` allows it. Windows replaces no file that
/// is open, and a virus scanner or an indexer can have any file open for a
/// moment, so there this tries again for a while. Whoever has the file open may
/// be writing it, which is why every try is checked. Blocks the thread.
fn replace(
    mut temp: tempfile::NamedTempFile,
    target: &Utf8Path,
    check: impl Fn() -> Result<()>,
) -> Result<()> {
    let deadline = Instant::now() + IN_USE_LIMIT;
    loop {
        check()?;
        match temp.persist(target) {
            Ok(_) => return Ok(()),
            Err(err) if may_be_in_use(&err.error, target) && Instant::now() < deadline => {
                temp = err.file;
                std::thread::park_timeout(Duration::from_millis(20));
            }
            Err(err) => return Err(Error::Io(err.error)),
        }
    }
}

/// Whether `err`, from replacing `target`, can mean that the file is open. The
/// same error stands for what no wait changes: a read-only file, a directory.
fn may_be_in_use(err: &std::io::Error, target: &Utf8Path) -> bool {
    const ACCESS_DENIED: i32 = 5;
    const SHARING_VIOLATION: i32 = 32;
    cfg!(windows)
        && matches!(err.raw_os_error(), Some(ACCESS_DENIED | SHARING_VIOLATION))
        && fs_err::metadata(target)
            .is_ok_and(|found| found.is_file() && !found.permissions().readonly())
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

/// Create `dir` and any missing parents. A state directory holds the user's
/// history and text, so on Unix each directory made is `0o700` (the XDG rule
/// for a state home); directories already there keep their mode.
#[cfg(unix)]
pub fn create_private_dirs(dir: &Utf8Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir.as_std_path())
}

#[cfg(not(unix))]
pub fn create_private_dirs(dir: &Utf8Path) -> std::io::Result<()> {
    fs_err::create_dir_all(dir.as_std_path())
}

/// Whether a file can be created in the state directory `dir`, making the
/// directory if it is missing. This tries the creation instead of inspecting
/// metadata, so that permissions, a read-only filesystem and a file in the way
/// all give the same answer. Synchronous, for the one caller that needs the
/// answer before going on (a quit).
pub fn can_write_private(dir: &Utf8Path) -> bool {
    create_private_dirs(dir).is_ok() && tempfile::NamedTempFile::new_in(dir).is_ok()
}

/// Rename the file at `path` to the first free name among `<path>.bak`,
/// `<path>.bak2`, `<path>.bak3` and so on, so it survives the one about to be
/// written in its place. A missing file is nothing to set aside.
pub async fn set_aside(path: &Utf8Path) -> Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let exists = |path: &Utf8Path| match fs_err::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        };
        if !exists(&path)? {
            return Ok(());
        }
        let mut aside = Utf8PathBuf::from(format!("{path}.bak"));
        let mut n = 1u32;
        while exists(&aside)? {
            n += 1;
            aside = Utf8PathBuf::from(format!("{path}.bak{n}"));
        }
        Ok(fs_err::rename(&path, &aside)?)
    })
    .await
    .map_err(|join_err| Error::Io(std::io::Error::other(join_err)))?
}

// ── Crash-recovery journals (docs/workspaces_sessions.org) ───────────

/// The most buffer text a journal holds: a larger buffer is not journaled,
/// and a larger journal is not read.
pub const JOURNAL_TEXT_CAP: usize = 16 * 1024 * 1024;

/// How much of a journal is read for its header, and the allowance for the
/// header beside [`JOURNAL_TEXT_CAP`] when the whole file is read.
const JOURNAL_HEADER_LIMIT: usize = 64 * 1024;

const JOURNAL_MAGIC: &str = "iota-journal";

/// The header format this build writes and the newest it reads.
const JOURNAL_VERSION: u32 = 1;

/// What a journal is a snapshot of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalKind {
    /// A buffer bound to this file, by its resolved path.
    File(Utf8PathBuf),
    /// A pathless buffer of the workspace with this resolved root, or of one
    /// with no root.
    Scratch { root: Option<Utf8PathBuf> },
}

/// A journal's first line: what the buffer was and what it had recorded about
/// its file, so a recovery restores the metadata as well as the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalHeader {
    pub kind: JournalKind,
    pub encoding: encoding::Encoding,
    pub lossy: bool,
    /// The file the buffer last read or wrote, as it recorded it.
    pub identity: Option<FileIdentity>,
}

/// A whole journal: its header and the buffer's text as it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Journal {
    pub header: JournalHeader,
    pub text: String,
}

impl JournalHeader {
    /// The header line, newline included: tab-separated magic, format
    /// version, kind, encoding name, lossy flag, identity (or `-`), and the
    /// path, the root, or nothing.
    pub fn to_line(&self) -> String {
        let (kind, place) = match &self.kind {
            JournalKind::File(path) => ("file", path.as_str()),
            JournalKind::Scratch { root } => {
                ("scratch", root.as_deref().map_or("", Utf8Path::as_str))
            }
        };
        let identity = self
            .identity
            .map_or_else(|| "-".to_owned(), |identity| identity.to_header());
        format!(
            "{JOURNAL_MAGIC}\t{JOURNAL_VERSION}\t{kind}\t{}\t{}\t{identity}\t{place}\n",
            self.encoding.name(),
            u8::from(self.lossy),
        )
    }

    /// Parse a header line without its newline; the error is why it is not
    /// one this build reads.
    fn parse(line: &str) -> std::result::Result<Self, String> {
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.first() != Some(&JOURNAL_MAGIC) {
            return Err("not a journal".to_owned());
        }
        let version: u32 = fields
            .get(1)
            .and_then(|field| field.parse().ok())
            .ok_or_else(|| "no format version".to_owned())?;
        if version > JOURNAL_VERSION {
            return Err(format!(
                "format version {version} is newer than this editor's {JOURNAL_VERSION}"
            ));
        }
        let &[_, _, kind, encoding, lossy, identity, place] = fields.as_slice() else {
            return Err(format!("{} header fields, not 7", fields.len()));
        };
        let kind = match (kind, place) {
            ("file", "") => return Err("a file journal with no path".to_owned()),
            ("file", path) => JournalKind::File(Utf8PathBuf::from(path)),
            ("scratch", "") => JournalKind::Scratch { root: None },
            ("scratch", root) => JournalKind::Scratch {
                root: Some(Utf8PathBuf::from(root)),
            },
            (other, _) => return Err(format!("unknown kind {other:?}")),
        };
        let encoding = encoding::Encoding::from_name(encoding)
            .ok_or_else(|| format!("unknown encoding {encoding:?}"))?;
        let lossy = match lossy {
            "0" => false,
            "1" => true,
            other => return Err(format!("bad lossy flag {other:?}")),
        };
        // An identity this build cannot compare (another platform's, say)
        // only loses the disk check. The journal's text is unaffected.
        let identity = match identity {
            "-" => None,
            field => FileIdentity::from_header(field),
        };
        Ok(Self {
            kind,
            encoding,
            lossy,
            identity,
        })
    }
}

fn malformed(path: &Utf8Path, reason: String) -> Error {
    Error::MalformedJournal {
        path: path.to_owned(),
        reason,
    }
}

/// Write a journal atomically: a temp file in the same directory, the
/// header and the text, an fsync of the file, a rename. The directory is
/// created (owner-only) if missing and the file is written owner-only, since
/// it holds the user's text. Unlike [`write_atomic`] the directory is not
/// fsynced after the rename, because losing the last few seconds of a journal
/// on power loss is acceptable. A path or root holding a tab or a newline
/// cannot be written into the one-line header and is an error.
pub async fn write_journal(
    path: &Utf8Path,
    header: &JournalHeader,
    text: impl Into<String>,
) -> Result<()> {
    let place = match &header.kind {
        JournalKind::File(path) => Some(path),
        JournalKind::Scratch { root } => root.as_ref(),
    };
    if place.is_some_and(|place| place.as_str().contains(['\t', '\n'])) {
        return Err(malformed(
            path,
            "a path holding a tab or a newline cannot be journaled".to_owned(),
        ));
    }
    let line = header.to_line();
    let text = text.into();
    let target = path.to_owned();
    tokio::task::spawn_blocking(move || write_journal_blocking(&target, &line, &text))
        .await
        .map_err(|join_err| Error::Io(std::io::Error::other(join_err)))?
}

fn write_journal_blocking(target: &Utf8Path, line: &str, text: &str) -> Result<()> {
    let parent = parent_dir_for_temp(target);
    create_private_dirs(&parent)?;
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(PRIVATE_FILE_MODE));
    }
    let mut temp = builder.tempfile_in(&parent)?;
    std::io::Write::write_all(&mut temp, line.as_bytes())?;
    std::io::Write::write_all(&mut temp, text.as_bytes())?;
    temp.as_file().sync_all()?;
    replace(temp, target, || Ok(()))
}

/// Read a whole journal. A file past the size cap, or one that is not a
/// regular file, is refused rather than read.
pub async fn read_journal(path: &Utf8Path) -> Result<Journal> {
    read_journal_within(path, JOURNAL_TEXT_CAP + JOURNAL_HEADER_LIMIT).await
}

async fn read_journal_within(path: &Utf8Path, limit: usize) -> Result<Journal> {
    let bytes = read_prefix(path, limit + 1).await?;
    if bytes.len() > limit {
        return Err(malformed(path, format!("over the {limit}-byte size cap")));
    }
    let Some(newline) = bytes.iter().position(|&byte| byte == b'\n') else {
        return Err(malformed(path, "no header line".to_owned()));
    };
    let header = parse_header_bytes(path, &bytes[..newline])?;
    let mut bytes = bytes;
    let text = String::from_utf8(bytes.split_off(newline + 1))
        .map_err(|_| malformed(path, "the text is not UTF-8".to_owned()))?;
    Ok(Journal { header, text })
}

/// Read a journal's header alone, from at most its first 64 KiB.
pub async fn read_journal_header(path: &Utf8Path) -> Result<JournalHeader> {
    let bytes = read_prefix(path, JOURNAL_HEADER_LIMIT).await?;
    let Some(newline) = bytes.iter().position(|&byte| byte == b'\n') else {
        return Err(malformed(path, "no header line".to_owned()));
    };
    parse_header_bytes(path, &bytes[..newline])
}

fn parse_header_bytes(path: &Utf8Path, line: &[u8]) -> Result<JournalHeader> {
    let line = std::str::from_utf8(line)
        .map_err(|_| malformed(path, "the header is not UTF-8".to_owned()))?;
    JournalHeader::parse(line).map_err(|reason| malformed(path, reason))
}

/// The first `limit` bytes of the regular file at `path`. A FIFO or a device
/// would block or never end, so anything else is refused.
async fn read_prefix(path: &Utf8Path, limit: usize) -> Result<Vec<u8>> {
    let owned = path.to_owned();
    tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        use std::io::Read;
        let file = fs_err::File::open(owned.as_std_path())?;
        if !file.metadata()?.is_file() {
            return Err(malformed(&owned, "not a regular file".to_owned()));
        }
        let mut bytes = Vec::new();
        file.take(limit as u64).read_to_end(&mut bytes)?;
        Ok(bytes)
    })
    .await
    .map_err(|join_err| Error::Io(std::io::Error::other(join_err)))?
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

        save_buffer(&mut buf, false).await.unwrap();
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

        save_buffer(&mut buf, false).await.unwrap();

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

        let err = save_buffer(&mut buf, false).await.unwrap_err();
        assert!(matches!(err, Error::LossyLoadNotAcknowledged));
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn save_after_acknowledging_lossy_load_succeeds() {
        let dir = tempdir();
        let path = path_in(&dir, "ack.txt");
        let mut buf = Buffer::from_loaded("text", Some(path.clone()), Encoding::Utf8, true);
        buf.acknowledge_lossy_load();

        save_buffer(&mut buf, false).await.unwrap();
        let on_disk = fs_err::tokio::read(&path).await.unwrap();
        assert_eq!(on_disk, b"text");
    }

    #[tokio::test]
    async fn save_without_path_errors() {
        let mut buf = Buffer::from_loaded("text", None, Encoding::Utf8, false);
        let err = save_buffer(&mut buf, false).await.unwrap_err();
        assert!(matches!(err, Error::NoFilePath));
    }

    #[tokio::test]
    async fn save_overwrites_existing_file_atomically() {
        let dir = tempdir();
        let path = path_in(&dir, "exists.txt");
        fs_err::tokio::write(&path, b"old contents").await.unwrap();

        let mut buf = load_buffer(&path).await.unwrap();
        buf.insert(0, "X").unwrap();

        save_buffer(&mut buf, false).await.unwrap();

        let on_disk = fs_err::tokio::read(&path).await.unwrap();
        assert_eq!(on_disk, b"Xold contents");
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

        write_atomic(&path, b"#!/bin/sh\necho hi\n".to_vec(), Expected::Any)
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

        write_atomic(&path, b"new".to_vec(), Expected::Any)
            .await
            .unwrap();

        assert_eq!(mode_of(&path), 0o640);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_file_is_created_like_any_other_file() {
        let dir = tempdir();
        // The control file goes through the ordinary create path, so it has
        // whatever mode this process's umask allows, which is the mode a save
        // must produce too. Never read or set the umask here: the test
        // process is shared with every other concurrently running test.
        let control = path_in(&dir, "control.txt");
        fs_err::write(&control, b"control").unwrap();
        let path = path_in(&dir, "fresh.txt");

        write_atomic(&path, b"fresh".to_vec(), Expected::Any)
            .await
            .unwrap();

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

        write_atomic(&link, b"new".to_vec(), Expected::Any)
            .await
            .unwrap();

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

        let err = write_atomic(&link, b"new".to_vec(), Expected::Any)
            .await
            .unwrap_err();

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

        let err = write_atomic(&sub, b"x".to_vec(), Expected::Any)
            .await
            .unwrap_err();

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
        let outcome = write_atomic(&path, b"replacement".to_vec(), Expected::Any).await;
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

        write_atomic(&a, b"changed".to_vec(), Expected::Any)
            .await
            .unwrap();

        assert_eq!(fs_err::read(&a).unwrap(), b"changed");
        assert_eq!(
            fs_err::read(&b).unwrap(),
            b"shared",
            "rename detaches the link: the other name keeps the old inode"
        );
        assert_eq!(fs_err::metadata(&a).unwrap().nlink(), 1);
    }

    // ── Save-time conflict detection (docs/async-loop.org) ─────────────

    fn identity_of(path: &Utf8Path) -> FileIdentity {
        FileIdentity::from_metadata(&fs_err::metadata(path).unwrap())
    }

    #[tokio::test]
    async fn load_records_the_file_identity() {
        let dir = tempdir();
        let path = path_in(&dir, "id.txt");
        fs_err::write(&path, b"hello").unwrap();

        let buf = load_buffer(&path).await.unwrap();

        assert_eq!(buf.disk_identity(), Some(identity_of(&path)));
    }

    #[tokio::test]
    async fn save_refuses_a_file_changed_since_it_was_read() {
        let dir = tempdir();
        let path = path_in(&dir, "shared.txt");
        fs_err::write(&path, b"original").unwrap();
        let mut buf = load_buffer(&path).await.unwrap();
        buf.insert(0, "mine: ").unwrap();
        // Another program rewrites the file with a different length, so the
        // detection cannot hinge on a timestamp tick.
        fs_err::write(&path, b"theirs, longer than before").unwrap();

        let err = save_buffer(&mut buf, false).await.unwrap_err();

        assert!(matches!(err, Error::ChangedOnDisk { .. }), "{err}");
        assert_eq!(fs_err::read(&path).unwrap(), b"theirs, longer than before");
        assert!(buf.is_modified(), "a refused save leaves the buffer dirty");
    }

    #[tokio::test]
    async fn a_forced_save_overwrites_a_changed_file() {
        let dir = tempdir();
        let path = path_in(&dir, "shared.txt");
        fs_err::write(&path, b"original").unwrap();
        let mut buf = load_buffer(&path).await.unwrap();
        buf.insert(0, "mine: ").unwrap();
        fs_err::write(&path, b"theirs, longer than before").unwrap();

        save_buffer(&mut buf, true).await.unwrap();

        assert_eq!(fs_err::read(&path).unwrap(), b"mine: original");
        assert!(!buf.is_modified());
    }

    #[tokio::test]
    async fn a_save_records_the_identity_so_the_next_save_is_not_a_conflict() {
        let dir = tempdir();
        let path = path_in(&dir, "twice.txt");
        fs_err::write(&path, b"one").unwrap();
        let mut buf = load_buffer(&path).await.unwrap();
        buf.insert(3, " two").unwrap();
        save_buffer(&mut buf, false).await.unwrap();
        assert_eq!(buf.disk_identity(), Some(identity_of(&path)));

        buf.insert(7, " three").unwrap();
        save_buffer(&mut buf, false).await.unwrap();

        assert_eq!(fs_err::read(&path).unwrap(), b"one two three");
    }

    #[tokio::test]
    async fn a_save_expecting_no_file_refuses_one_that_appeared() {
        let dir = tempdir();
        let path = path_in(&dir, "appeared.txt");
        fs_err::write(&path, b"appeared").unwrap();

        let err = write_atomic(&path, b"mine".to_vec(), Expected::NoFile)
            .await
            .unwrap_err();

        assert!(
            matches!(err, Error::ChangedOnDisk { appeared: true, .. }),
            "{err}"
        );
        assert_eq!(fs_err::read(&path).unwrap(), b"appeared");
    }

    #[tokio::test]
    async fn a_save_recreates_a_file_deleted_since_it_was_read() {
        let dir = tempdir();
        let path = path_in(&dir, "deleted.txt");
        fs_err::write(&path, b"was here").unwrap();
        let id = identity_of(&path);
        fs_err::remove_file(&path).unwrap();

        write_atomic(&path, b"back".to_vec(), Expected::File(id))
            .await
            .unwrap();

        assert_eq!(fs_err::read(&path).unwrap(), b"back");
    }

    #[tokio::test]
    async fn write_atomic_returns_the_identity_of_the_file_it_wrote() {
        let dir = tempdir();
        let path = path_in(&dir, "landed.txt");

        let landed = write_atomic(&path, b"x".to_vec(), Expected::Any)
            .await
            .unwrap();

        assert_eq!(landed, identity_of(&path));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_change_behind_a_symlink_is_detected_on_the_referent() {
        let dir = tempdir();
        let referent = path_in(&dir, "real.txt");
        fs_err::write(&referent, b"old").unwrap();
        let link = path_in(&dir, "link.txt");
        std::os::unix::fs::symlink(referent.as_std_path(), link.as_std_path()).unwrap();
        let mut buf = load_buffer(&link).await.unwrap();
        buf.insert(0, "mine ").unwrap();
        fs_err::write(&referent, b"changed behind the link").unwrap();

        let err = save_buffer(&mut buf, false).await.unwrap_err();

        assert!(matches!(err, Error::ChangedOnDisk { .. }), "{err}");
        assert_eq!(fs_err::read(&referent).unwrap(), b"changed behind the link");
    }

    /// A write landing during the save's fsync is a conflict like any earlier
    /// one: it survives, and no temp file is left behind.
    #[test]
    fn a_write_landing_during_the_fsync_is_a_conflict() {
        let dir = tempdir();
        let path = path_in(&dir, "a.txt");
        fs_err::write(&path, b"original").unwrap();
        let expected = Expected::File(identity_of(&path));

        let err = write_atomic_blocking(&path, b"mine", expected, None, || {
            fs_err::write(&path, b"theirs, meanwhile").unwrap();
        })
        .unwrap_err();

        assert!(
            matches!(
                err,
                Error::ChangedOnDisk {
                    appeared: false,
                    ..
                }
            ),
            "{err}"
        );
        assert_eq!(fs_err::read(&path).unwrap(), b"theirs, meanwhile");
        assert_eq!(fs_err::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_file_appearing_during_the_fsync_is_a_conflict() {
        let dir = tempdir();
        let path = path_in(&dir, "new.txt");

        let err = write_atomic_blocking(&path, b"mine", Expected::NoFile, None, || {
            fs_err::write(&path, b"theirs").unwrap();
        })
        .unwrap_err();

        assert!(
            matches!(err, Error::ChangedOnDisk { appeared: true, .. }),
            "{err}"
        );
        assert_eq!(fs_err::read(&path).unwrap(), b"theirs");
    }

    /// The second check allows what the first does: a file deleted
    /// meanwhile, and anything at all for a forced write.
    #[test]
    fn a_deletion_or_a_forced_write_passes_the_second_look() {
        let dir = tempdir();
        let path = path_in(&dir, "a.txt");
        fs_err::write(&path, b"original").unwrap();
        let expected = Expected::File(identity_of(&path));

        write_atomic_blocking(&path, b"recreated", expected, None, || {
            fs_err::remove_file(&path).unwrap();
        })
        .unwrap();
        assert_eq!(fs_err::read(&path).unwrap(), b"recreated");

        write_atomic_blocking(&path, b"forced", Expected::Any, None, || {
            fs_err::write(&path, b"theirs, meanwhile").unwrap();
        })
        .unwrap();
        assert_eq!(fs_err::read(&path).unwrap(), b"forced");
    }

    /// Windows replaces no file that is open.
    #[cfg(windows)]
    mod in_use {
        use std::io::Write;

        use super::*;

        const A_MOMENT: Duration = Duration::from_millis(150);

        /// Run `then` after a moment, on a thread of its own.
        fn in_a_moment(then: impl FnOnce() + Send + 'static) {
            std::thread::spawn(move || {
                std::thread::park_timeout(A_MOMENT);
                then();
            });
        }

        #[test]
        fn a_save_waits_for_another_program_to_close_the_file() {
            let dir = tempdir();
            let path = path_in(&dir, "a.txt");
            fs_err::write(&path, b"original").unwrap();
            let expected = Expected::File(identity_of(&path));
            write_atomic_blocking(&path, b"mine", expected, None, || {
                let reader = fs_err::File::open(&path).unwrap();
                in_a_moment(move || drop(reader));
            })
            .unwrap();
            assert_eq!(fs_err::read(&path).unwrap(), b"mine");
        }

        #[test]
        fn a_journal_waits_too() {
            let dir = tempdir();
            let path = path_in(&dir, "a.journal");
            fs_err::write(&path, b"original").unwrap();
            let reader = fs_err::File::open(&path).unwrap();
            in_a_moment(move || drop(reader));
            write_journal_blocking(&path, "header\n", "text").unwrap();
            assert_eq!(fs_err::read(&path).unwrap(), b"header\ntext");
        }

        #[test]
        fn what_is_written_during_the_wait_is_a_conflict() {
            let dir = tempdir();
            let path = path_in(&dir, "a.txt");
            fs_err::write(&path, b"original").unwrap();
            let expected = Expected::File(identity_of(&path));
            let err = write_atomic_blocking(&path, b"mine", expected, None, || {
                let mut file = fs_err::OpenOptions::new().append(true).open(&path).unwrap();
                in_a_moment(move || {
                    file.write_all(b", and theirs").unwrap();
                    in_a_moment(move || drop(file));
                });
            })
            .unwrap_err();
            assert!(matches!(err, Error::ChangedOnDisk { .. }), "{err}");
        }

        #[test]
        fn a_file_that_stays_open_is_an_error_and_keeps_its_text() {
            let dir = tempdir();
            let path = path_in(&dir, "a.txt");
            fs_err::write(&path, b"original").unwrap();
            let reader = fs_err::File::open(&path).unwrap();
            let err = write_atomic_blocking(&path, b"mine", Expected::Any, None, || {});
            assert!(matches!(err, Err(Error::Io(_))), "{err:?}");
            drop(reader);
            assert_eq!(fs_err::read(&path).unwrap(), b"original");
            assert_eq!(fs_err::read_dir(dir.path()).unwrap().count(), 1);
        }

        #[test]
        fn a_read_only_file_is_refused_at_once() {
            let dir = tempdir();
            let path = path_in(&dir, "a.txt");
            fs_err::write(&path, b"original").unwrap();
            let set = |read_only| {
                let mut permissions = fs_err::metadata(&path).unwrap().permissions();
                permissions.set_readonly(read_only);
                fs_err::set_permissions(&path, permissions).unwrap();
            };
            set(true);
            let begun = Instant::now();
            let err = write_atomic_blocking(&path, b"mine", Expected::Any, None, || {});
            let took = begun.elapsed();
            // The directory of the test cannot be removed with it.
            set(false);
            assert!(matches!(err, Err(Error::Io(_))), "{err:?}");
            assert!(took < Duration::from_secs(1), "{took:?}");
        }
    }

    /// Agreeing to replace a file covers that file and no later one, at both
    /// checks.
    #[tokio::test]
    async fn an_agreed_write_replaces_only_the_file_agreed_to() {
        let dir = tempdir();
        let path = path_in(&dir, "a.txt");
        fs_err::write(&path, b"theirs").unwrap();
        let agreed = Expected::Agreed(identity_of(&path));

        let err = write_atomic_blocking(&path, b"mine", agreed, None, || {
            fs_err::write(&path, b"theirs, meanwhile").unwrap();
        })
        .unwrap_err();
        assert!(matches!(err, Error::ChangedOnDisk { .. }), "{err}");

        let err = write_atomic(&path, b"mine".to_vec(), agreed)
            .await
            .unwrap_err();
        let now = identity_of(&path);
        assert!(
            matches!(&err, Error::ChangedOnDisk { found: Some(found), .. } if *found == now),
            "{err} names what to agree to next"
        );
        assert_eq!(fs_err::read(&path).unwrap(), b"theirs, meanwhile");

        write_atomic(&path, b"mine".to_vec(), Expected::Agreed(now))
            .await
            .unwrap();
        assert_eq!(fs_err::read(&path).unwrap(), b"mine");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_agreed_write_replaces_a_read_only_file() {
        let dir = tempdir();
        if is_root(&dir) {
            return;
        }
        let path = path_in(&dir, "ro.txt");
        fs_err::write(&path, b"original").unwrap();
        chmod(&path, 0o444);
        let known = identity_of(&path);

        let err = write_atomic(&path, b"mine".to_vec(), Expected::File(known))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, Error::ReadOnly { found, .. } if *found == known),
            "{err}"
        );
        write_atomic(&path, b"mine".to_vec(), Expected::Agreed(known))
            .await
            .unwrap();

        assert_eq!(fs_err::read(&path).unwrap(), b"mine");
        assert_eq!(mode_of(&path), 0o444);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_pointed_elsewhere_during_the_fsync_is_a_conflict() {
        let dir = tempdir();
        let referent = path_in(&dir, "real.txt");
        let link = path_in(&dir, "link.txt");
        fs_err::write(&referent, b"original").unwrap();
        std::os::unix::fs::symlink(&referent, &link).unwrap();
        let expected = Expected::File(identity_of(&referent));

        let err = write_atomic_blocking(&link, b"mine", expected, None, || {
            fs_err::remove_file(&link).unwrap();
        })
        .unwrap_err();

        assert!(matches!(err, Error::ChangedOnDisk { .. }), "{err}");
        assert_eq!(fs_err::read(&referent).unwrap(), b"original");
        assert!(!link.exists());
    }

    /// Whether this process bypasses permission checks, which would make a
    /// refusal test meaningless.
    #[cfg(unix)]
    fn is_root(dir: &tempfile::TempDir) -> bool {
        use std::os::unix::fs::MetadataExt;
        fs_err::metadata(dir.path()).unwrap().uid() == 0
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_read_only_file_is_refused_unless_forced_and_keeps_its_mode() {
        let dir = tempdir();
        if is_root(&dir) {
            return;
        }
        let path = path_in(&dir, "ro.txt");
        fs_err::write(&path, b"original").unwrap();
        chmod(&path, 0o444);
        let mut buf = load_buffer(&path).await.unwrap();
        buf.insert(0, "my ").unwrap();

        let err = save_buffer(&mut buf, false).await.unwrap_err();
        assert!(matches!(err, Error::ReadOnly { .. }), "{err}");
        assert_eq!(err.to_string(), format!("{path} is read-only"));
        assert_eq!(fs_err::read(&path).unwrap(), b"original");
        assert!(buf.is_modified());

        save_buffer(&mut buf, true).await.unwrap();
        assert_eq!(fs_err::read(&path).unwrap(), b"my original");
        assert_eq!(mode_of(&path), 0o444);
        assert!(!buf.is_modified());
    }

    /// A single confirmation covers both reasons for refusing the save, so the
    /// user is asked about the one that would lose text.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_conflict_outranks_a_read_only_file() {
        let dir = tempdir();
        let path = path_in(&dir, "ro.txt");
        fs_err::write(&path, b"original").unwrap();
        let mut buf = load_buffer(&path).await.unwrap();
        fs_err::write(&path, b"theirs, meanwhile").unwrap();
        chmod(&path, 0o444);

        let err = save_buffer(&mut buf, false).await.unwrap_err();

        assert!(matches!(err, Error::ChangedOnDisk { .. }), "{err}");
    }

    /// A supplementary group of this process other than the one its files
    /// get, if it has one.
    #[cfg(unix)]
    fn another_group(own: u32) -> Option<u32> {
        let out = std::process::Command::new("id").arg("-G").output().ok()?;
        String::from_utf8(out.stdout)
            .ok()?
            .split_whitespace()
            .filter_map(|gid| gid.parse().ok())
            .find(|gid| *gid != own)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn save_keeps_the_group_of_the_file_it_replaces() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempdir();
        let path = path_in(&dir, "shared.txt");
        fs_err::write(&path, b"original").unwrap();
        let own = fs_err::metadata(&path).unwrap().gid();
        let Some(group) = another_group(own) else {
            return;
        };
        // A group outside this user namespace is listed but cannot be set.
        if std::os::unix::fs::chown(&path, None, Some(group)).is_err() {
            return;
        }
        chmod(&path, 0o640);

        let mut buf = load_buffer(&path).await.unwrap();
        buf.insert(0, "my ").unwrap();
        save_buffer(&mut buf, false).await.unwrap();

        let saved = fs_err::metadata(&path).unwrap();
        assert_eq!(saved.gid(), group);
        assert_eq!(mode_of(&path), 0o640);
        assert_eq!(fs_err::read(&path).unwrap(), b"my original");
    }

    /// When the process may not set the group, that group's permission bits
    /// are dropped as well.
    #[cfg(unix)]
    #[test]
    fn a_group_that_cannot_be_kept_loses_its_permissions() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempdir();
        let path = path_in(&dir, "f.txt");
        let file = std::fs::File::from(fs_err::File::create(&path).unwrap());
        let (uid, gid) = {
            let made = file.metadata().unwrap();
            (made.uid(), made.gid())
        };
        let keep = |uid, gid| keep_ownership(&file, (uid, gid), 0o664, &path).unwrap();

        assert_eq!(keep(uid, gid), 0o664, "nothing to change");
        if is_root(&dir) || gid == 0 {
            return;
        }
        assert_eq!(keep(0, gid), 0o664, "only the owner is lost");
        assert_eq!(keep(uid, 0), 0o604);
        assert_eq!(keep(0, 0), 0o604);
        assert_eq!(file.metadata().unwrap().gid(), gid);
    }

    #[tokio::test]
    async fn loading_a_directory_says_so() {
        let dir = tempdir();
        let sub = path_in(&dir, "sub");
        fs_err::create_dir(&sub).unwrap();

        let err = load_buffer(&sub).await.unwrap_err();

        assert_eq!(err.to_string(), format!("{sub} is a directory"));
    }

    /// A FIFO blocks its reader until a writer opens it, so it is refused
    /// unopened, directly and behind a symlink.
    #[cfg(unix)]
    #[tokio::test]
    async fn loading_a_fifo_is_refused_without_opening_it() {
        let dir = tempdir();
        let fifo = path_in(&dir, "pipe");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.unwrap().success());
        let link = path_in(&dir, "link");
        std::os::unix::fs::symlink(&fifo, &link).unwrap();

        for path in [&fifo, &link] {
            let outcome =
                tokio::time::timeout(std::time::Duration::from_secs(2), load_buffer(path)).await;
            if outcome.is_err() {
                // Release the blocked reader so the failure can be reported.
                let _ = fs_err::OpenOptions::new().write(true).open(&fifo);
            }
            let err = outcome.unwrap().unwrap_err();
            assert_eq!(err.to_string(), format!("{path} is not a regular file"));
        }
    }

    #[tokio::test]
    async fn setting_a_file_aside_never_replaces_an_earlier_one() {
        let dir = tempdir();
        let path = path_in(&dir, "s.lua");
        set_aside(&path).await.unwrap();
        assert_eq!(fs_err::read_dir(dir.path()).unwrap().count(), 0);

        for text in ["first", "second", "third"] {
            fs_err::write(&path, text).unwrap();
            set_aside(&path).await.unwrap();
            assert!(!path.exists());
        }

        let read = |name| fs_err::read_to_string(path_in(&dir, name)).unwrap();
        assert_eq!(read("s.lua.bak"), "first");
        assert_eq!(read("s.lua.bak2"), "second");
        assert_eq!(read("s.lua.bak3"), "third");
    }

    #[test]
    fn a_state_directory_is_writable_when_a_file_can_be_made_in_it() {
        let dir = tempdir();
        let state = path_in(&dir, "a/b");
        assert!(can_write_private(&state));
        assert_eq!(fs_err::read_dir(&state).unwrap().count(), 0);

        let file = path_in(&dir, "in-the-way");
        fs_err::write(&file, b"").unwrap();
        assert!(!can_write_private(&file));
        #[cfg(unix)]
        if !is_root(&dir) {
            chmod(&state, 0o500);
            assert!(!can_write_private(&state));
            chmod(&state, 0o700);
        }
    }

    // ── Journals (docs/workspaces_sessions.org) ──────────────────────

    #[test]
    fn an_identity_round_trips_through_its_header_field() {
        let dir = tempdir();
        let path = path_in(&dir, "a.txt");
        fs_err::write(&path, b"abc").unwrap();
        let identity = identity_of(&path);

        let field = identity.to_header();

        assert!(!field.contains(['\t', '\n']), "{field}");
        assert_eq!(FileIdentity::from_header(&field), Some(identity));
    }

    #[test]
    fn a_missing_and_a_pre_epoch_mtime_round_trip() {
        let dir = tempdir();
        let path = path_in(&dir, "a.txt");
        fs_err::write(&path, b"abc").unwrap();
        let base = identity_of(&path);
        let before_epoch = SystemTime::UNIX_EPOCH - std::time::Duration::new(5, 500);
        for modified in [None, Some(before_epoch), Some(SystemTime::UNIX_EPOCH)] {
            let identity = FileIdentity { modified, ..base };
            let field = identity.to_header();
            assert_eq!(FileIdentity::from_header(&field), Some(identity), "{field}");
        }
        assert!(
            FileIdentity {
                modified: Some(before_epoch),
                ..base
            }
            .to_header()
            .starts_with("-5.000000500,"),
        );
        assert!(
            FileIdentity {
                modified: None,
                ..base
            }
            .to_header()
            .starts_with("none,"),
        );
    }

    #[test]
    fn a_malformed_identity_field_reads_as_none() {
        for field in [
            "",
            "-",
            "none",
            "1.5,3",
            "1.5,3,1,2",
            "+1.000000000,3,1,2",
            "1.+00000000,3,1,2",
            "x,3,1,2",
            "1.1000000000,3,1,2",
            "1.000000000,3,1,2,9",
        ] {
            assert_eq!(FileIdentity::from_header(field), None, "{field:?}");
        }
        #[cfg(not(unix))]
        assert_eq!(
            FileIdentity::from_header("1.000000000,3,1"),
            None,
            "a field past the length is malformed off Unix too"
        );
        #[cfg(unix)]
        assert_eq!(
            FileIdentity::from_header("1.000000000,3"),
            None,
            "a Unix build needs the device and inode"
        );
    }

    fn file_header(path: &str, identity: Option<FileIdentity>) -> JournalHeader {
        JournalHeader {
            kind: JournalKind::File(Utf8PathBuf::from(path)),
            encoding: Encoding::Utf8Bom,
            lossy: true,
            identity,
        }
    }

    #[tokio::test]
    async fn a_journal_round_trips_its_header_and_text() {
        let dir = tempdir();
        let target = path_in(&dir, "a.txt");
        fs_err::write(&target, b"on disk").unwrap();
        let journal = path_in(&dir, "journal/k-i.journal");
        let text = "caf\u{e9}\n\ttabbed\nno newline at the end";
        let headers = [
            file_header(target.as_str(), Some(identity_of(&target))),
            JournalHeader {
                kind: JournalKind::Scratch { root: None },
                encoding: Encoding::Utf8,
                lossy: false,
                identity: None,
            },
            JournalHeader {
                kind: JournalKind::Scratch {
                    root: Some(Utf8PathBuf::from("/some root")),
                },
                encoding: Encoding::Utf8,
                lossy: false,
                identity: None,
            },
        ];
        for header in headers {
            write_journal(&journal, &header, text).await.unwrap();

            let read = read_journal(&journal).await.unwrap();
            assert_eq!(read.header, header);
            assert_eq!(read.text, text);
            assert_eq!(read_journal_header(&journal).await.unwrap(), header);
            assert_eq!(
                fs_err::metadata(&journal).unwrap().len() as usize,
                header.to_line().len() + text.len()
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_journal_and_its_new_directory_are_owner_only() {
        let dir = tempdir();
        let journal = path_in(&dir, "state/journal/k-i.journal");

        write_journal(&journal, &file_header("/a", None), "x")
            .await
            .unwrap();

        assert_eq!(mode_of(&journal), 0o600);
        assert_eq!(mode_of(&path_in(&dir, "state/journal")), 0o700);
        assert_eq!(mode_of(&path_in(&dir, "state")), 0o700);
    }

    #[tokio::test]
    async fn a_journal_path_holding_a_tab_or_a_newline_is_refused() {
        let dir = tempdir();
        let journal = path_in(&dir, "k-i.journal");
        for path in ["/a\tb", "/a\nb"] {
            let err = write_journal(&journal, &file_header(path, None), "x")
                .await
                .unwrap_err();
            assert!(matches!(err, Error::MalformedJournal { .. }), "{err}");
        }
        let scratch = JournalHeader {
            kind: JournalKind::Scratch {
                root: Some(Utf8PathBuf::from("/r\too")),
            },
            encoding: Encoding::Utf8,
            lossy: false,
            identity: None,
        };
        assert!(write_journal(&journal, &scratch, "x").await.is_err());
        assert!(!journal.exists(), "nothing was written");
    }

    #[tokio::test]
    async fn a_journal_over_the_size_cap_is_refused() {
        let dir = tempdir();
        let journal = path_in(&dir, "k-i.journal");
        let header = file_header("/a", None);
        let limit = header.to_line().len() + 4;
        write_journal(&journal, &header, "1234").await.unwrap();
        assert_eq!(
            read_journal_within(&journal, limit).await.unwrap().text,
            "1234"
        );

        write_journal(&journal, &header, "12345").await.unwrap();
        let err = read_journal_within(&journal, limit).await.unwrap_err();

        assert!(matches!(err, Error::MalformedJournal { .. }), "{err}");
    }

    /// The identity is metadata about the disk, not the journal's content:
    /// one this build cannot read is dropped, and the journal still reads.
    #[tokio::test]
    async fn an_identity_this_build_cannot_read_is_none() {
        let dir = tempdir();
        let journal = path_in(&dir, "k-i-1.journal");
        let good = file_header("/a", None).to_line();
        let mut fields = vec!["not an identity"];
        if cfg!(unix) {
            // Another platform's identity: no device or inode.
            fields.push("1.000000000,3");
        }
        for field in fields {
            let line = good.replacen("\t-\t", &format!("\t{field}\t"), 1);
            fs_err::write(&journal, format!("{line}text")).unwrap();

            let read = read_journal(&journal).await.unwrap();

            assert_eq!(read.header.identity, None, "{field:?}");
            assert_eq!(read.header.kind, JournalKind::File(Utf8PathBuf::from("/a")));
            assert_eq!(read.text, "text");
            assert_eq!(read_journal_header(&journal).await.unwrap(), read.header);
        }
    }

    #[tokio::test]
    async fn malformed_and_newer_journals_are_refused() {
        let dir = tempdir();
        let journal = path_in(&dir, "k-i.journal");
        let good = file_header("/a", None).to_line();
        let newer = good.replacen("\t1\t", "\t2\t", 1);
        let cases = [
            "no header line at all".to_owned(),
            "iota-journal\t1\tfile\n".to_owned(),
            good.replacen("iota-journal", "vim-swap", 1),
            good.replacen("utf-8-bom", "latin-1", 1),
            good.replacen("\tfile\t", "\tfolder\t", 1),
            good.replacen("\t/a\n", "\t\n", 1),
            good.replacen("\t1\t", "\tone\t", 1),
            newer.clone(),
        ];
        for case in &cases {
            fs_err::write(&journal, format!("{case}text")).unwrap();
            let err = read_journal(&journal).await.unwrap_err();
            assert!(
                matches!(err, Error::MalformedJournal { .. }),
                "{case:?}: {err}"
            );
            assert!(read_journal_header(&journal).await.is_err(), "{case:?}");
        }
        fs_err::write(&journal, format!("{newer}text")).unwrap();
        let err = read_journal_header(&journal).await.unwrap_err().to_string();
        assert!(err.contains("newer"), "{err}");

        let mut bytes = good.into_bytes();
        bytes.extend_from_slice(b"\xff not UTF-8");
        fs_err::write(&journal, bytes).unwrap();
        assert!(read_journal(&journal).await.is_err());
    }
}
