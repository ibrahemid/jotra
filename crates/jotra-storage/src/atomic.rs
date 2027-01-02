//! Crash-safe file writes via temp-file + fsync + rename.
//!
//! Editors must never present a truncated or partially-written file
//! after a crash, power loss, or process kill. `std::fs::write`
//! truncates the destination before writing, so a crash between
//! truncate and `write_all` leaves the user with corrupted content and
//! no recourse.
//!
//! [`write_atomic`] writes the new bytes to a sibling temp file in the
//! same directory, fsyncs the file's contents, then renames it into
//! place. On POSIX, `rename(2)` over an existing destination is atomic.
//! On Windows, [`tempfile::NamedTempFile::persist`] renames it over the
//! destination with `MoveFileExW` and `MOVEFILE_REPLACE_EXISTING`. The parent
//! directory is fsynced on Unix so the rename itself survives a crash. Windows
//! can refuse that rename while another program holds the destination open, so
//! it is retried for a fraction of a second before the save is reported as
//! failed.
//!
//! Replacing a file rather than writing through it means everything the
//! filesystem knows about the destination has to be carried across by hand:
//! its permission bits, its extended attributes (Finder tags, colour labels,
//! whatever a tool has hung on the file) and, on macOS, the date it was
//! created. Two destinations cannot be replaced safely at all — one the user
//! has under a second name, and one they have marked unwritable — and both
//! are refused before a temp file is created. A folder that will not take a
//! new file is a third refusal, and it names the folder rather than the file,
//! because that is what the person has to change.

use std::fs::{File, FileTimes, Permissions};
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, SystemTime};

use jotra_core::workspace::TEMP_FILE_PREFIX;
use tempfile::{Builder, NamedTempFile};
use thiserror::Error;
use tracing::{debug, warn};

use crate::paths::for_a_direct_call;

/// Why [`write_atomic`] would not replace the file it was aimed at.
///
/// The refusals are separate from an I/O failure because they are answers
/// rather than accidents: nothing about the machine went wrong. The caller
/// turns them into the message the editor shows
/// ([`crate::errors::StorageError`]).
///
/// The two about the file itself stand until the file changes, so writing the
/// same bytes again produces the same result. The one about its folder does
/// not: a sync client, a mount, or the `chmod` that took the folder away can
/// hand it back a moment later.
#[derive(Debug, Error)]
pub enum AtomicWriteError {
    /// The destination is one of several names for the same file.
    ///
    /// Replacing it by rename would leave the other names pointing at the old
    /// content, which is the opposite of what somebody who linked a file
    /// asked for.
    #[error("the file is reachable under {links} names")]
    HardLinked {
        /// How many names point at the file, as the filesystem counts them.
        links: u64,
    },

    /// The destination itself is marked unwritable: a mode with no owner
    /// write bit, a macOS `uchg` lock, or the Windows read-only attribute.
    ///
    /// The folder holding it is [`AtomicWriteError::FolderNotWritable`]
    /// instead. Telling somebody their file is read-only when the folder is
    /// sends them to change the wrong thing.
    #[error("the file cannot be written")]
    ReadOnly,

    /// The folder holding the destination would not take the temp file a save
    /// writes before it renames.
    ///
    /// The file itself may be perfectly writable. Read from the refusal to
    /// create the temp file rather than from the folder's mode, because a
    /// directory's permission bits are not the whole answer everywhere.
    #[error("the folder holding the file cannot be written")]
    FolderNotWritable,

    /// Anything the filesystem reported that is not one of the three above.
    #[error("io error: {0}")]
    Io(#[from] io::Error),
}

/// `ERROR_ACCESS_DENIED`, one of the codes a Windows rename over a file
/// another handle holds open comes back as.
const ERROR_ACCESS_DENIED: i32 = 5;

/// `ERROR_SHARING_VIOLATION`, the other code that refusal can carry.
const ERROR_SHARING_VIOLATION: i32 = 32;

/// How many times a save asks Windows to move the replacement into place
/// before it gives up.
///
/// Windows can refuse a rename over a file that another program, such as a
/// watcher, a sync client, or a virus scanner, holds open. Those handles are
/// held for a few milliseconds at a time, so a save that would be lost lands
/// on a later attempt.
pub const PERSIST_ATTEMPTS: u32 = 10;

/// Longest a single wait between two attempts grows to.
const PERSIST_BACKOFF_CAP: Duration = Duration::from_millis(50);

/// Whether a rename that failed with `raw_os_error` on `attempt` is worth
/// another try.
///
/// Only the two Windows codes for a file somebody else has open retry, and
/// only while attempts remain: a refusal that is really a refusal has to reach
/// the caller rather than be waited out.
pub fn should_retry_persist(raw_os_error: Option<i32>, attempt: u32) -> bool {
    if attempt + 1 >= PERSIST_ATTEMPTS {
        return false;
    }
    is_file_in_use(raw_os_error)
}

/// How long to wait before the attempt after `attempt`.
///
/// One millisecond, doubling, capped at [`PERSIST_BACKOFF_CAP`]. The whole
/// schedule adds up to well under half a second, so a save that cannot land
/// still fails while the person is looking at it.
pub fn persist_retry_delay(attempt: u32) -> Duration {
    let millis = 1u64.checked_shl(attempt).unwrap_or(u64::MAX);
    Duration::from_millis(millis).min(PERSIST_BACKOFF_CAP)
}

/// Re-reads a rename failure that outlived the retry budget.
///
/// The codes read here are Windows raw codes. `ERROR_ACCESS_DENIED` reaches
/// `std::io` as [`io::ErrorKind::PermissionDenied`], which the editor renders
/// as a file the person is not allowed to change. Once the whole budget has
/// gone by, the likelier reading is that another program is holding the file,
/// so the failure comes back as [`io::ErrorKind::ResourceBusy`] carrying the
/// operating system's own wording as its source.
pub fn classify_persist_failure(error: io::Error) -> io::Error {
    if is_file_in_use(error.raw_os_error()) {
        return io::Error::new(io::ErrorKind::ResourceBusy, error);
    }
    error
}

/// Runs `op` until it succeeds, fails with something other than Windows's
/// in-use codes, or [`PERSIST_ATTEMPTS`] are gone, calling `wait` with the
/// attempt's number between two attempts.
///
/// The schedule [`should_retry_persist`] and [`classify_persist_failure`] set
/// for a save's rename, for the Windows moves that replace nothing.
///
/// # Errors
///
/// The last attempt's error, read by [`classify_persist_failure`].
pub fn retry_while_in_use<T>(
    mut op: impl FnMut() -> io::Result<T>,
    mut wait: impl FnMut(u32),
) -> io::Result<T> {
    let mut attempt = 0;
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(error) if should_retry_persist(error.raw_os_error(), attempt) => {
                wait(attempt);
                attempt += 1;
            }
            Err(error) => return Err(classify_persist_failure(error)),
        }
    }
}

fn is_file_in_use(raw_os_error: Option<i32>) -> bool {
    matches!(
        raw_os_error,
        Some(ERROR_ACCESS_DENIED) | Some(ERROR_SHARING_VIOLATION)
    )
}

/// Why one try at moving a replacement onto its destination did not land.
pub(crate) enum PlaceFailure {
    /// Windows says another program has the destination open, and attempts
    /// remain. The replacement is handed back for the next one.
    InUse(PreparedReplacement),
    /// The rename failed for good.
    Failed(AtomicWriteError),
}

/// What the filesystem keeps about a file beside its bytes: its permissions,
/// its dates and, on macOS and Linux, its extended attributes, which hold
/// Finder tags, colour labels and whatever else a tool has hung on the file.
///
/// Replacing a file, or writing a trashed one again, makes a new file, so all
/// of it has to be carried across by hand. Best effort throughout: what cannot
/// be read is left out and what the volume will not take is logged, because
/// losing a colour label is not a reason to lose a save.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CarriedMetadata {
    permissions: Option<Permissions>,
    modified: Option<SystemTime>,
    #[cfg(any(target_os = "macos", windows))]
    created: Option<SystemTime>,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    attributes: Vec<metadata::Attribute>,
}

impl std::fmt::Debug for CarriedMetadata {
    /// Leaves the attributes out: one of them is the address a file was
    /// downloaded from.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CarriedMetadata")
            .field("permissions", &self.permissions)
            .field("modified", &self.modified)
            .field("attribute_bytes", &self.attribute_bytes())
            .finish_non_exhaustive()
    }
}

impl CarriedMetadata {
    /// What the file at `path` carries now, or nothing when there is no file.
    pub fn of(path: &Path) -> Self {
        let Ok(metadata) = std::fs::metadata(path) else {
            return Self::default();
        };
        Self {
            permissions: Some(permission_bits(&metadata)),
            modified: metadata.modified().ok(),
            #[cfg(any(target_os = "macos", windows))]
            created: metadata.created().ok(),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            attributes: metadata::attributes_of(path),
        }
    }

    /// Puts it on the file at `path`: the attributes, then the dates, then the
    /// permissions, so a read-only file still takes the first two. A link at
    /// `path` is not followed.
    pub fn put_on(&self, path: &Path) {
        match open_itself(path) {
            Ok(file) => self.put_on_file(&file, |what, error| {
                warn!(file = %path.display(), what, %error, "a file was written without all it carried");
            }),
            Err(error) => {
                warn!(file = %path.display(), %error, "a file was written without what it carried");
            }
        }
    }

    /// How many bytes the attributes hold, for a caller that keeps them in
    /// memory.
    pub fn attribute_bytes(&self) -> usize {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            self.attributes.iter().map(metadata::Attribute::len).sum()
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        0
    }

    /// What a save carries onto the bytes that replace this file.
    ///
    /// Not the date it was changed, which is the save's own. Not the records of
    /// where the file came from rather than what it holds: carried forward, the
    /// quarantine one would have Gatekeeper keep asking about a file the user
    /// has been editing all along. Nothing on Windows, where the replacement
    /// inherits the folder's access list and the read-only attribute would make
    /// the rename fail.
    fn for_replacement(self) -> Self {
        if cfg!(windows) {
            return Self::default();
        }
        Self {
            modified: None,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            attributes: self
                .attributes
                .into_iter()
                .filter(|attribute| !attribute.says_where_from())
                .collect(),
            ..self
        }
    }

    /// [`Self::put_on`] for a file already open, naming to `missed` what the
    /// volume would not take.
    fn put_on_file(&self, file: &File, missed: impl Fn(&str, io::Error)) {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        for attribute in &self.attributes {
            if let Err(error) = attribute.put_on(file) {
                missed(&attribute.name(), error);
            }
        }
        if let Some(times) = self.times() {
            if let Err(error) = file.set_times(times) {
                missed("dates", error);
            }
        }
        if let Some(permissions) = &self.permissions {
            if let Err(error) = file.set_permissions(permissions.clone()) {
                missed("permissions", error);
            }
        }
    }

    /// The dates as one change: on macOS an earlier modified date set by itself
    /// takes the created one back with it.
    fn times(&self) -> Option<FileTimes> {
        #[cfg(target_os = "macos")]
        use std::os::macos::fs::FileTimesExt;
        #[cfg(windows)]
        use std::os::windows::fs::FileTimesExt;

        let times = self
            .modified
            .map(|modified| FileTimes::new().set_modified(modified));
        #[cfg(any(target_os = "macos", windows))]
        if let Some(created) = self.created {
            return Some(times.unwrap_or_default().set_created(created));
        }
        times
    }
}

/// A file's permissions as a file of its own can be given them.
fn permission_bits(metadata: &std::fs::Metadata) -> Permissions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // The mode carries the kind of file in its upper bits.
        Permissions::from_mode(metadata.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    metadata.permissions()
}

/// Opens the file at `path` itself, so what is set through it lands on no file
/// a link there points at.
fn open_itself(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.write(true);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    options.open(path)
}

/// Answers whether the file at `target` may be replaced at all.
///
/// Called before the temp file is created, so a refusal costs nothing and
/// leaves no sibling behind. A missing destination is writable by definition:
/// the save creates it, and the folder's own refusal comes from the temp file
/// failing to be created.
///
/// The check reads the entry at `target` itself rather than what it points at.
/// A symlink is replaced by the save rather than written through
/// ([`write_atomic`]), so the link, not its target, is the file at risk.
///
/// # Errors
///
/// [`AtomicWriteError::HardLinked`] when more than one name points at the
/// file, and [`AtomicWriteError::ReadOnly`] when the file itself is marked
/// unwritable. The folder is not read here: it answers by refusing the temp
/// file ([`write_atomic`]).
pub fn refuse_unreplaceable_destination(target: &Path) -> Result<(), AtomicWriteError> {
    let Ok(metadata) = std::fs::symlink_metadata(target) else {
        return Ok(());
    };
    if !metadata.is_file() {
        return Ok(());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let links = metadata.nlink();
        if links > 1 {
            return Err(AtomicWriteError::HardLinked { links });
        }
        // The owner's write bit, not `readonly()`: `chmod 444` is what a user
        // reaches for, and a POSIX rename over a 0444 file succeeds, so the
        // destination has to be asked about rather than the failure waited
        // for.
        if metadata.permissions().mode() & 0o200 == 0 {
            return Err(AtomicWriteError::ReadOnly);
        }
    }

    // A rename over a locked file fails with EPERM, which would otherwise
    // reach the editor as a bare I/O error.
    #[cfg(target_os = "macos")]
    if is_locked(&metadata) {
        return Err(AtomicWriteError::ReadOnly);
    }

    // Windows has no stable way to read a file's link count from safe std —
    // `MetadataExt::number_of_links` is unstable — so a hard-linked
    // destination there is replaced rather than refused. The read-only
    // attribute is checked, and it is the one users actually set.
    #[cfg(windows)]
    {
        if metadata.permissions().readonly() {
            return Err(AtomicWriteError::ReadOnly);
        }
    }

    Ok(())
}

/// Whether a file carries `uchg`, the macOS flag Finder shows as "Locked".
#[cfg(target_os = "macos")]
pub(crate) fn is_locked(metadata: &std::fs::Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;

    const UF_IMMUTABLE: u32 = 0x0000_0002;
    metadata.st_flags() & UF_IMMUTABLE != 0
}

/// The platform calls that read and write a file's extended attributes.
///
/// They reach past safe Rust because `std` has no API for them, and the
/// alternative is losing a user's Finder tags with every save.
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod metadata {
    #![allow(unsafe_code)]

    use std::ffi::CString;
    use std::fs::File;
    use std::io;
    use std::path::Path;

    /// One extended attribute: its name and its value.
    #[derive(Clone, PartialEq, Eq)]
    pub(super) struct Attribute {
        name: CString,
        value: Vec<u8>,
    }

    impl Attribute {
        /// The name, as a log line shows it.
        pub(super) fn name(&self) -> std::borrow::Cow<'_, str> {
            self.name.to_string_lossy()
        }

        /// How many bytes it holds, its name included.
        pub(super) fn len(&self) -> usize {
            self.name.as_bytes().len() + self.value.len()
        }

        /// Whether it records where the file came from rather than what it
        /// holds.
        pub(super) fn says_where_from(&self) -> bool {
            matches!(
                self.name.as_bytes(),
                b"com.apple.quarantine" | b"com.apple.provenance"
            )
        }

        /// Hangs it on an open file.
        pub(super) fn put_on(&self, file: &File) -> io::Result<()> {
            use std::os::unix::io::AsRawFd;

            match write_xattr(file.as_raw_fd(), &self.name, &self.value) {
                true => Ok(()),
                false => Err(io::Error::last_os_error()),
            }
        }
    }

    /// Every extended attribute of the file at `path`. One that cannot be read
    /// is logged and left out.
    pub(super) fn attributes_of(path: &Path) -> Vec<Attribute> {
        use std::os::unix::ffi::OsStrExt;

        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return Vec::new();
        };
        let names = list_xattr_names(&c_path).unwrap_or_default();
        names
            .into_iter()
            .filter_map(|name| match read_xattr(&c_path, &name) {
                Some(value) => Some(Attribute { name, value }),
                None => {
                    tracing::debug!(
                        file = %path.display(),
                        attribute = ?name,
                        "an extended attribute could not be read"
                    );
                    None
                }
            })
            .collect()
    }

    /// Every extended attribute name on `path`, or `None` when the file has none
    /// and when the platform refused to say.
    ///
    /// A refusal is logged, because it costs the file every attribute it has
    /// and nothing else in the save would say so. An empty list is not: a file
    /// with no attributes is the ordinary case.
    fn list_xattr_names(path: &CString) -> Option<Vec<CString>> {
        // SAFETY: `path` is a valid NUL-terminated C string, and the size probe
        // passes a null buffer with length 0, which is how both platforms are
        // asked how much room the answer needs.
        let size = unsafe { list_xattr(path.as_ptr(), std::ptr::null_mut(), 0) };
        if size < 0 {
            tracing::debug!(
                file = %path.to_string_lossy(),
                error = %std::io::Error::last_os_error(),
                "the file's extended attributes could not be listed"
            );
            return None;
        }
        if size == 0 {
            return None;
        }

        let mut buffer = vec![0u8; size as usize];
        // SAFETY: `buffer` has exactly the length just reported.
        let written =
            unsafe { list_xattr(path.as_ptr(), buffer.as_mut_ptr().cast(), buffer.len()) };
        if written < 0 {
            tracing::debug!(
                file = %path.to_string_lossy(),
                error = %std::io::Error::last_os_error(),
                "the file's extended attributes could not be read back"
            );
            return None;
        }
        if written == 0 {
            return None;
        }

        Some(
            buffer[..written as usize]
                .split(|byte| *byte == 0)
                .filter(|name| !name.is_empty())
                .filter_map(|name| CString::new(name).ok())
                .collect(),
        )
    }

    /// One extended attribute's value.
    pub(super) fn read_xattr(path: &CString, name: &CString) -> Option<Vec<u8>> {
        // SAFETY: both strings are valid and NUL-terminated; the size probe passes
        // a null buffer with length 0.
        let size = unsafe { get_xattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
        if size < 0 {
            return None;
        }

        let mut value = vec![0u8; size as usize];
        // SAFETY: `value` has exactly the length just reported.
        let written = unsafe {
            get_xattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        if written < 0 {
            return None;
        }
        value.truncate(written as usize);
        Some(value)
    }

    /// Hangs one extended attribute on an open file. `true` when it landed.
    pub(super) fn write_xattr(fd: std::os::unix::io::RawFd, name: &CString, value: &[u8]) -> bool {
        // SAFETY: `fd` is the file this function was handed, still open; `name`
        // is NUL-terminated and `value` is read for exactly its length.
        unsafe { set_xattr(fd, name.as_ptr(), value.as_ptr().cast(), value.len()) == 0 }
    }

    // The three calls differ between the two platforms only in the trailing
    // arguments macOS adds, so each is wrapped once here and the copying code
    // above is written against one shape.

    #[cfg(target_os = "macos")]
    unsafe fn list_xattr(path: *const libc::c_char, list: *mut libc::c_char, size: usize) -> isize {
        libc::listxattr(path, list, size, 0)
    }

    #[cfg(target_os = "linux")]
    unsafe fn list_xattr(path: *const libc::c_char, list: *mut libc::c_char, size: usize) -> isize {
        libc::listxattr(path, list, size)
    }

    #[cfg(target_os = "macos")]
    unsafe fn get_xattr(
        path: *const libc::c_char,
        name: *const libc::c_char,
        value: *mut libc::c_void,
        size: usize,
    ) -> isize {
        libc::getxattr(path, name, value, size, 0, 0)
    }

    #[cfg(target_os = "linux")]
    unsafe fn get_xattr(
        path: *const libc::c_char,
        name: *const libc::c_char,
        value: *mut libc::c_void,
        size: usize,
    ) -> isize {
        libc::getxattr(path, name, value, size)
    }

    #[cfg(target_os = "macos")]
    unsafe fn set_xattr(
        fd: libc::c_int,
        name: *const libc::c_char,
        value: *const libc::c_void,
        size: usize,
    ) -> libc::c_int {
        libc::fsetxattr(fd, name, value, size, 0, 0)
    }

    #[cfg(target_os = "linux")]
    unsafe fn set_xattr(
        fd: libc::c_int,
        name: *const libc::c_char,
        value: *const libc::c_void,
        size: usize,
    ) -> libc::c_int {
        libc::fsetxattr(fd, name, value, size, 0)
    }
}

/// Creates the temp file a save is written to before it is renamed into place.
///
/// The one place Jotra names a temp file, and the reason the name is not left
/// to `tempfile`'s default: the sibling appears and disappears in the user's
/// notes folder on every save, where a sync client uploads it and the watcher
/// sees it. Both can skip a name they can match, so it starts with
/// [`TEMP_FILE_PREFIX`], which [`jotra_core::workspace::is_ignored_name`]
/// answers for.
pub fn temp_sibling(dir: &Path) -> io::Result<NamedTempFile> {
    Builder::new()
        .prefix(TEMP_FILE_PREFIX)
        .tempfile_in(for_a_direct_call(dir))
}

/// Writes `bytes` to `target` such that observers see either the old
/// content or the new content, never a partial write.
///
/// The function fsyncs the temp file before rename and best-effort
/// fsyncs the parent directory afterward on Unix targets. What the
/// destination carried comes across with it: its permission bits, its
/// extended attributes on macOS and Linux, and its creation date on macOS.
/// Attributes are best effort — one that will not copy is logged and the save
/// still lands.
///
/// `target` is taken literally: a symlink at that path is replaced by a
/// regular file rather than written through. Callers that mean the linked
/// file resolve the path first — the external-file open path canonicalizes
/// before it records `source_path`, so saves land on the real file.
///
/// # Errors
///
/// [`AtomicWriteError::HardLinked`] when the destination is one of several
/// names for the same file, [`AtomicWriteError::ReadOnly`] when the
/// destination itself is not writable, and
/// [`AtomicWriteError::FolderNotWritable`] when the folder holding it would
/// not take the temp file; none of the three leaves a temp file behind.
/// [`AtomicWriteError::Io`] when the parent directory cannot be resolved, the
/// temp file cannot be written, the fsync fails, or the rename fails. On any
/// failure the destination at `target` is left untouched.
///
/// On Windows the rename is retried while the destination is held open by
/// another program ([`should_retry_persist`]); a failure that outlives the
/// budget reaches the caller as [`AtomicWriteError::Io`] carrying
/// [`io::ErrorKind::ResourceBusy`].
pub fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), AtomicWriteError> {
    prepare_replacement(target, bytes)?.place(target)?.finish();
    Ok(())
}

/// Writes `bytes` to a new file at `target`, synced before it takes the name.
///
/// The name is taken with an exclusive rename
/// (`crate::note_ops::rename_no_replace`), so a file another process puts at
/// `target` after the caller chose the name is never replaced: the write
/// fails instead and the caller picks another name.
///
/// # Errors
///
/// [`AtomicWriteError::Io`] carrying [`io::ErrorKind::AlreadyExists`] when
/// `target` is taken, [`AtomicWriteError::FolderNotWritable`] when the folder
/// will not take the temp file, and [`AtomicWriteError::Io`] when the write,
/// the sync or the rename fails. No temp file is left behind.
pub fn write_new(target: &Path, bytes: &[u8]) -> Result<(), AtomicWriteError> {
    write_new_file(target, bytes, false)
}

/// [`write_new`] for a file only the current user may open, on every platform.
///
/// The temp file is created readable by its owner alone on macOS and Linux,
/// and the name keeps that. On Windows it is created with an access list of
/// one entry, for the current user, and nothing inherited from the folder.
///
/// # Errors
///
/// As [`write_new`], and [`AtomicWriteError::Io`] when the access list cannot
/// be built. No temp file is left behind.
pub fn write_new_private(target: &Path, bytes: &[u8]) -> Result<(), AtomicWriteError> {
    write_new_file(target, bytes, true)
}

fn write_new_file(target: &Path, bytes: &[u8], private: bool) -> Result<(), AtomicWriteError> {
    let dir = target.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("target path has no parent directory: {}", target.display()),
        )
    })?;
    let mut tmp = match new_temp_sibling(dir, private) {
        Ok(tmp) => tmp,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            return Err(AtomicWriteError::FolderNotWritable)
        }
        Err(e) => return Err(AtomicWriteError::Io(e)),
    };
    tmp.as_file_mut().write_all(bytes)?;
    tmp.as_file_mut().sync_all()?;
    let path = tmp.into_temp_path();
    crate::note_ops::rename_no_replace(&path, target)?;
    // The temp name is the new file's now; dropping the path would delete
    // whatever holds that name.
    let _ = path.keep();
    #[cfg(unix)]
    if let Ok(dir_handle) = std::fs::File::open(dir) {
        let _ = dir_handle.sync_all();
    }
    Ok(())
}

/// A temp file in `dir`; with `private`, one only the current user may open
/// from the moment it exists (mode 0600 on macOS and Linux, as every temp file
/// is there).
fn new_temp_sibling(dir: &Path, private: bool) -> io::Result<NamedTempFile> {
    #[cfg(windows)]
    if private {
        return Builder::new()
            .prefix(TEMP_FILE_PREFIX)
            .make_in(for_a_direct_call(dir), owner_only::create_new);
    }
    let _ = private;
    temp_sibling(dir)
}

/// Files only the current user may open, on Windows.
#[cfg(windows)]
mod owner_only {
    use std::io;
    use std::path::Path;

    /// Creates a file at `path`, failing when one is there, whose access list
    /// holds one entry granting the current user everything and nothing
    /// inherited from the folder, so no other account can open it at any point.
    #[allow(unsafe_code)]
    pub(super) fn create_new(path: &Path) -> io::Result<std::fs::File> {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::io::FromRawHandle;
        use windows::core::{PCWSTR, PWSTR};
        use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
        use windows::Win32::Security::Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        };
        use windows::Win32::Security::{
            GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
            TOKEN_USER,
        };
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        let mut token = HANDLE::default();
        // SAFETY: the pseudo handle of this process needs no closing, and `token`
        // is written by the call.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .map_err(os_error)?;
        let mut length = 0u32;
        // SAFETY: a null buffer of length 0 asks only for the size needed.
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut length) };
        let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
        // SAFETY: `buffer` holds at least `length` bytes, aligned for TOKEN_USER.
        let read = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buffer.as_mut_ptr().cast()),
                length,
                &mut length,
            )
        };
        // SAFETY: `token` was opened above and is closed once.
        let _ = unsafe { CloseHandle(token) };
        read.map_err(os_error)?;
        // SAFETY: the call filled `buffer` with a TOKEN_USER and the SID it points at.
        let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        let mut sid_text = PWSTR::null();
        // SAFETY: the SID lives in `buffer`; the string is allocated by the call
        // and freed below.
        unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid_text) }.map_err(os_error)?;
        // SAFETY: the call returned a NUL-terminated string.
        let sid = unsafe { sid_text.to_string() };
        // SAFETY: `sid_text` came from ConvertSidToStringSidW and is freed once.
        unsafe { LocalFree(Some(HLOCAL(sid_text.0.cast()))) };
        let sid = sid.map_err(io::Error::other)?;

        let rule: Vec<u16> = format!("D:P(A;;FA;;;{sid})")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `rule` is NUL-terminated; `descriptor` is allocated by the
        // call and freed below.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(rule.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .map_err(os_error)?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: `name` is NUL-terminated and `attributes` points at a
        // descriptor that outlives the call.
        let created = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                Some(&attributes),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        };
        // SAFETY: `descriptor` came from the conversion above and is freed once.
        unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
        let handle = created.map_err(os_error)?;
        // SAFETY: the handle was just opened and nothing else owns it.
        Ok(unsafe { std::fs::File::from_raw_handle(handle.0) })
    }

    /// The error a failed call reports, as the Windows error code it carries,
    /// so a taken name reads as [`io::ErrorKind::AlreadyExists`].
    fn os_error(error: windows::core::Error) -> io::Error {
        let code = error.code().0 as u32;
        if code & 0xFFFF_0000 == 0x8007_0000 {
            io::Error::from_raw_os_error((code & 0xFFFF) as i32)
        } else {
            io::Error::other(error)
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn a_name_that_is_taken_reads_as_taken() {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let path = dir.path().join("taken");
            drop(super::create_new(&path).expect("a free name"));

            let error = super::create_new(&path).expect_err("the name is taken");

            assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        }
    }
}

/// A replacement for `target`, written and synced beside it and not yet moved
/// onto it.
///
/// [`write_atomic`] in three steps, for the guarded write, which holds the
/// data folder's write lock across the move alone ([`crate::write_lock`]):
/// [`prepare_replacement`] does everything that takes time, [`Self::place`]
/// is the rename, and [`PlacedReplacement::finish`] what can follow it. A
/// replacement dropped without being placed deletes its temp file and leaves
/// the destination as it was.
pub(crate) struct PreparedReplacement {
    tmp: NamedTempFile,
    #[cfg(unix)]
    dir: std::path::PathBuf,
}

/// A replacement in place, with its folder still to sync.
pub(crate) struct PlacedReplacement {
    #[cfg(unix)]
    dir: std::path::PathBuf,
}

/// Writes `bytes` to a temp file beside `target`, syncs it and carries the
/// destination's metadata onto it, refusing as [`write_atomic`] refuses.
pub(crate) fn prepare_replacement(
    target: &Path,
    bytes: &[u8],
) -> Result<PreparedReplacement, AtomicWriteError> {
    prepare_replacement_synced_by(target, bytes, std::fs::File::sync_all)
}

/// [`prepare_replacement`], with the sync that puts the replacement on the
/// disk handed in.
fn prepare_replacement_synced_by(
    target: &Path,
    bytes: &[u8],
    sync: impl FnOnce(&std::fs::File) -> io::Result<()>,
) -> Result<PreparedReplacement, AtomicWriteError> {
    let dir = target.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("target path has no parent directory: {}", target.display()),
        )
    })?;

    refuse_unreplaceable_destination(target)?;

    // A folder the user cannot write is where the temp file fails, and it
    // fails before anything has been created. Reading the folder's mode
    // instead would answer for the wrong thing wherever a directory's
    // permission bits are not the whole story.
    let mut tmp = match temp_sibling(dir) {
        Ok(tmp) => tmp,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            return Err(AtomicWriteError::FolderNotWritable)
        }
        Err(e) => return Err(AtomicWriteError::Io(e)),
    };

    tmp.as_file_mut().write_all(bytes)?;

    // Before the sync, so what the destination carried is on the disk with the
    // bytes: a crash right after the rename otherwise leaves the file with the
    // temp file's defaults.
    CarriedMetadata::of(target)
        .for_replacement()
        .put_on_file(tmp.as_file(), |what, error| {
            debug!(file = %target.display(), what, %error, "a save left out part of what the file carried");
        });

    sync(tmp.as_file())?;

    Ok(PreparedReplacement {
        tmp,
        #[cfg(unix)]
        dir: dir.to_path_buf(),
    })
}

impl PreparedReplacement {
    /// Renames the replacement over `target`, the one step a reader can see,
    /// waiting and trying again while Windows says the destination is in use.
    pub(crate) fn place(self, target: &Path) -> Result<PlacedReplacement, AtomicWriteError> {
        let mut prepared = self;
        let mut attempt = 0;
        loop {
            match prepared.try_place(target, attempt) {
                Ok(placed) => return Ok(placed),
                Err(PlaceFailure::Failed(error)) => return Err(error),
                Err(PlaceFailure::InUse(back)) => {
                    std::thread::sleep(persist_retry_delay(attempt));
                    prepared = back;
                    attempt += 1;
                }
            }
        }
    }

    /// One try at [`Self::place`], numbered `attempt` from zero.
    ///
    /// `persist` hands the temp file back with every failure, so the written
    /// bytes stay on disk across the waits and are dropped, which deletes them,
    /// only once the last attempt is gone.
    pub(crate) fn try_place(
        self,
        target: &Path,
        attempt: u32,
    ) -> Result<PlacedReplacement, PlaceFailure> {
        let Self {
            tmp,
            #[cfg(unix)]
            dir,
        } = self;
        match tmp.persist(for_a_direct_call(target)) {
            Ok(_) => Ok(PlacedReplacement {
                #[cfg(unix)]
                dir,
            }),
            Err(refused) => {
                let error = refused.error;
                if cfg!(windows) && should_retry_persist(error.raw_os_error(), attempt) {
                    return Err(PlaceFailure::InUse(Self {
                        tmp: refused.file,
                        #[cfg(unix)]
                        dir,
                    }));
                }
                let error = if cfg!(windows) {
                    classify_persist_failure(error)
                } else {
                    error
                };
                Err(PlaceFailure::Failed(AtomicWriteError::Io(error)))
            }
        }
    }
}

impl PlacedReplacement {
    /// Syncs the folder, so the rename itself survives a crash.
    pub(crate) fn finish(self) {
        #[cfg(unix)]
        if let Ok(dir_handle) = std::fs::File::open(&self.dir) {
            let _ = dir_handle.sync_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the replacement carried when its sync was called.
    #[derive(Debug, PartialEq)]
    struct AtSync {
        mode: Option<u32>,
        tag: Option<Vec<u8>>,
    }

    #[cfg(target_os = "macos")]
    const TAG: &str = "com.apple.metadata:_kMDItemUserTags";
    #[cfg(target_os = "linux")]
    const TAG: &str = "user.jotra.tag";

    /// Gives the destination a mode a new temp file does not have, and answers
    /// with it.
    fn give_mode(target: &Path) -> Option<u32> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o640))
                .expect("set the destination's mode");
            Some(0o640)
        }
        #[cfg(not(unix))]
        {
            let _ = target;
            None
        }
    }

    fn mode_of(file: &std::fs::File) -> Option<u32> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            Some(file.metadata().expect("stat").permissions().mode() & 0o7777)
        }
        #[cfg(not(unix))]
        {
            let _ = file;
            None
        }
    }

    /// Tags the destination, and answers with the tag's value.
    fn give_tag(target: &Path) -> Option<Vec<u8>> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            use std::os::unix::io::AsRawFd;

            let name = std::ffi::CString::new(TAG).expect("attribute name");
            let file = std::fs::File::open(target).expect("open the destination");
            assert!(
                metadata::write_xattr(file.as_raw_fd(), &name, b"Red\n"),
                "tag the destination: {}",
                io::Error::last_os_error()
            );
            Some(b"Red\n".to_vec())
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = target;
            None
        }
    }

    /// The tag on the replacement being written in `dir`.
    fn tag_in(dir: &Path) -> Option<Vec<u8>> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            use std::os::unix::ffi::OsStrExt;

            let path = std::ffi::CString::new(replacement_in(dir).as_os_str().as_bytes())
                .expect("replacement path");
            let name = std::ffi::CString::new(TAG).expect("attribute name");
            metadata::read_xattr(&path, &name)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = dir;
            None
        }
    }

    /// The temp file a save is being written to, the one entry in `dir` named
    /// with [`TEMP_FILE_PREFIX`].
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn replacement_in(dir: &Path) -> std::path::PathBuf {
        let mut found = std::fs::read_dir(dir)
            .expect("read the folder")
            .map(|entry| entry.expect("a folder entry").path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(TEMP_FILE_PREFIX))
            })
            .collect::<Vec<_>>();
        assert_eq!(found.len(), 1, "one replacement in {}", dir.display());
        found.remove(0)
    }

    #[test]
    fn a_replacement_has_the_destinations_mode_and_attributes_before_it_is_synced() {
        let dir = tempfile::TempDir::new().expect("a temp folder");
        let target = dir.path().join("note.md");
        std::fs::write(&target, "the old words").expect("write the destination");
        let expected = AtSync {
            mode: give_mode(&target),
            tag: give_tag(&target),
        };

        let mut at_sync = None;
        let prepared = prepare_replacement_synced_by(&target, b"the new words", |file| {
            at_sync = Some(AtSync {
                mode: mode_of(file),
                tag: tag_in(dir.path()),
            });
            file.sync_all()
        })
        .expect("prepare the replacement");
        drop(prepared);

        assert_eq!(at_sync, Some(expected));
        assert_eq!(
            std::fs::read_to_string(&target).expect("read the destination"),
            "the old words",
            "a prepared replacement left the destination alone"
        );
    }
}
