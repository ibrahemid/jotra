//! The data-folder lock, and the requests a second launch leaves for the
//! process holding it.
//!
//! `<data dir>/instance.lock` carries no data: holding an exclusive advisory
//! lock on it is what makes a process the one Jotra for that folder. The kernel
//! drops the lock when the process ends, however it ends, so a crash never
//! leaves the folder claimed. `File::try_lock` has been in std since 1.89,
//! this workspace's minimum, so the lock costs no dependency.
//!
//! A second launch writes an [`OpenRequest`] into `<data dir>/open-requests/`
//! and exits. Files rather than a socket: the folder is one every platform can
//! write, a Unix socket path is capped at 104 bytes on macOS and std has none
//! on Windows, and a request written while the running instance is still
//! starting waits on disk until it looks.
//!
//! `jotra --wait` leaves an empty marker in `<data dir>/waits/` named by its
//! token and names the token in its request. The running instance removes the
//! marker when the last tab the request opened closes, and the waiting command
//! returns when the marker is gone. Nothing listens for the marker at rest: the
//! command looks only while it waits (ADR-017).
//!
//! [`HeldFile`] is the same lock on a file of any name, for two processes that
//! have to know whether the other is still there.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use jotra_core::instance::{is_wait_token, OpenRequest};
use thiserror::Error;

use crate::atomic::{persist_retry_delay, retry_while_in_use, write_atomic};
use crate::errors::StorageResult;

/// The lock file inside the data folder.
const LOCK_FILE: &str = "instance.lock";

/// The folder requests from a second launch land in.
const REQUESTS_DIR: &str = "open-requests";

/// The folder a waiting `jotra` leaves its marker in.
const WAITS_DIR: &str = "waits";

/// Why the data folder could not be claimed.
#[derive(Error, Debug)]
pub enum InstanceLockError {
    /// Another process holds the folder.
    #[error("another Jotra is running on this data folder")]
    Held,
    /// The lock file could not be opened or the filesystem does not lock.
    #[error("the data folder lock is unavailable: {0}")]
    Unavailable(#[source] io::Error),
}

/// The claim on a data folder, released when this is dropped or the process
/// ends.
#[derive(Debug)]
pub struct InstanceLock {
    file: File,
}

/// Unlocks the file rather than only closing it. A process started by this one
/// holds a copy of the handle until it runs its own program, and the lock would
/// stand until that copy closes too.
impl Drop for InstanceLock {
    fn drop(&mut self) {
        if let Err(error) = self.file.unlock() {
            tracing::warn!(%error, "the data folder lock is left to close with its file");
        }
    }
}

/// Where the lock sits inside `jotra_dir`.
pub fn lock_path(jotra_dir: &Path) -> PathBuf {
    jotra_dir.join(LOCK_FILE)
}

/// Where requests from a second launch land inside `jotra_dir`.
pub fn requests_dir(jotra_dir: &Path) -> PathBuf {
    jotra_dir.join(REQUESTS_DIR)
}

/// Claims `jotra_dir` for this process, creating the folder and the lock file
/// when they are not there.
///
/// # Errors
///
/// [`InstanceLockError::Held`] when another process holds the lock, and
/// [`InstanceLockError::Unavailable`] when the file cannot be opened or the
/// filesystem refuses advisory locks (some network mounts).
pub fn acquire(jotra_dir: &Path) -> Result<InstanceLock, InstanceLockError> {
    std::fs::create_dir_all(jotra_dir).map_err(InstanceLockError::Unavailable)?;
    let file = open_lock_file(&lock_path(jotra_dir)).map_err(InstanceLockError::Unavailable)?;
    match file.try_lock() {
        Ok(()) => Ok(InstanceLock { file }),
        Err(TryLockError::WouldBlock) => Err(InstanceLockError::Held),
        Err(TryLockError::Error(error)) => Err(InstanceLockError::Unavailable(error)),
    }
}

/// Whether a running app holds `jotra_dir`.
///
/// Asked with a shared lock taken and let go at once, so two commands asking
/// in the same instant do not read each other's look as a running app. A
/// launch that meets the look waits for it and takes the folder. A folder that
/// cannot be locked at all answers `false`: the app then runs without the lock
/// too, and starting it again only brings it forward.
pub fn is_held(jotra_dir: &Path) -> bool {
    if std::fs::create_dir_all(jotra_dir).is_err() {
        return false;
    }
    let Ok(file) = open_lock_file(&lock_path(jotra_dir)) else {
        return false;
    };
    matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock))
}

/// Opens the file at `path` to lock it, creating it when it is not there.
fn open_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

/// How long [`HeldFile::hold`] waits for a look at the file to end.
const HOLD_WAIT: Duration = Duration::from_secs(1);

/// How long it waits between two tries.
const HOLD_RETRY: Duration = Duration::from_millis(1);

/// An empty file a process holds for as long as it is there or at some work,
/// so another process can tell when that ends, however it ends
/// ([`is_locked`]).
///
/// Dropping it removes the file and lets it go. A process that is killed leaves
/// the file behind with nobody holding it.
#[derive(Debug)]
pub struct HeldFile {
    path: PathBuf,
    file: File,
}

impl HeldFile {
    /// Holds the file at `path`, creating it.
    ///
    /// A look at the file holds it for a moment too, so one met here is waited
    /// out. A holder is not: what it is doing can take minutes.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::WouldBlock`] when somebody else holds the file, and the
    /// system's own error when the file cannot be opened or its disk takes no
    /// locks.
    pub fn hold(path: &Path) -> io::Result<Self> {
        let deadline = Instant::now() + HOLD_WAIT;
        loop {
            let file = retry_while_in_use(
                || open_lock_file(path),
                |attempt| std::thread::sleep(persist_retry_delay(attempt)),
            )?;
            match file.try_lock() {
                Ok(()) if path.exists() => {
                    return Ok(Self {
                        path: path.to_path_buf(),
                        file,
                    })
                }
                // Removed between the open and the lock, so nobody who looks
                // for the name would find it: it is made again.
                Ok(()) | Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error)) => return Err(error),
            }
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            drop(file);
            std::thread::sleep(HOLD_RETRY);
        }
    }
}

/// Removes the file while it is still held, then unlocks it for the reason
/// [`InstanceLock`] does.
impl Drop for HeldFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        if let Err(error) = self.file.unlock() {
            tracing::warn!(%error, "a held file is left to close with its handle");
        }
    }
}

/// Whether somebody holds the file at `path` ([`HeldFile`]).
///
/// Asked as [`is_held`] asks, with a shared lock let go at once. Nobody holds a
/// file that is not there, one this user may not open, or one on a disk that
/// takes no locks. Any other failed look learned nothing and answers `true`, so
/// it never ends what the other side is still doing.
pub fn is_locked(path: &Path) -> bool {
    let look = File::open(path).and_then(|file| match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    });
    look.unwrap_or_else(|error| {
        !matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
        )
    })
}

/// Where a waiting `jotra` leaves its markers inside `jotra_dir`.
pub fn waits_dir(jotra_dir: &Path) -> PathBuf {
    jotra_dir.join(WAITS_DIR)
}

/// A token no other command waiting on this folder holds: this process's id,
/// the clock, and a counter.
pub fn new_wait_token() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("{:x}-{nanos:x}-{sequence:x}", std::process::id())
}

/// Leaves the marker a `jotra --wait` holding `token` watches, returning its
/// path.
///
/// # Errors
///
/// [`crate::errors::StorageError`] when the token could name another file, or
/// the folder or the file cannot be created.
pub fn create_wait_marker(jotra_dir: &Path, token: &str) -> StorageResult<PathBuf> {
    if !is_wait_token(token) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a wait token").into());
    }
    let dir = waits_dir(jotra_dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(token);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    Ok(path)
}

/// Answers the `jotra --wait` holding `token` by removing its marker.
///
/// A token that could name another file is refused, and a marker already gone
/// is answered: the command stopped waiting, or another look removed it.
pub fn release_wait(jotra_dir: &Path, token: &str) {
    if !is_wait_token(token) {
        return;
    }
    match std::fs::remove_file(waits_dir(jotra_dir).join(token)) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(%error, "a waiting command could not be answered"),
    }
}

/// Answers every `jotra --wait` left from an earlier run.
///
/// Called once the folder is claimed: the instance those commands waited on
/// has ended, so the tabs they waited for are closed. A wait named by a
/// request still in `open-requests/` is kept: that request is what started
/// this instance, and its tab has not opened yet.
pub fn clear_waits(jotra_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(waits_dir(jotra_dir)) else {
        return;
    };
    let pending = pending_wait_tokens(jotra_dir);
    for entry in entries.flatten() {
        if let Some(token) = entry.file_name().to_str() {
            if !pending.contains(token) {
                release_wait(jotra_dir, token);
            }
        }
    }
}

/// The wait tokens the requests in `jotra_dir` name, read without taking them.
fn pending_wait_tokens(jotra_dir: &Path) -> std::collections::HashSet<String> {
    let Ok(entries) = std::fs::read_dir(requests_dir(jotra_dir)) else {
        return std::collections::HashSet::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_request_file(path))
        .filter_map(|path| std::fs::read(path).ok())
        .filter_map(|bytes| serde_json::from_slice::<OpenRequest>(&bytes).ok())
        .filter_map(|request| request.wait_token().map(str::to_string))
        .collect()
}

/// Separates two requests one process writes in the same millisecond.
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Leaves `request` for the process holding `jotra_dir`, returning the file it
/// was written to.
///
/// Written whole through [`write_atomic`]: the temp file it renames from is a
/// dot name, which [`take_requests`] never reads, so a reader never sees half
/// a request.
///
/// # Errors
///
/// [`crate::errors::StorageError`] when the folder cannot be created or the
/// file cannot be written.
pub fn send_request(jotra_dir: &Path, request: &OpenRequest) -> StorageResult<PathBuf> {
    let dir = requests_dir(jotra_dir);
    std::fs::create_dir_all(&dir)?;
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let name = format!(
        "{:020}-{}-{sequence}.json",
        request.sent_at_ms.max(0),
        std::process::id()
    );
    let path = dir.join(name);
    write_atomic(&path, &serde_json::to_vec(request)?)?;
    Ok(path)
}

/// Takes every request waiting in `jotra_dir`, oldest first, removing each
/// file as it is read.
///
/// A file that does not parse is removed and skipped: nothing that wrote it
/// is waiting on an answer, and leaving it would make every later look read
/// it again. A file that cannot be removed is still returned, once: the next
/// look finds it again, and opening a file twice costs a tab already open
/// coming forward.
pub fn take_requests(jotra_dir: &Path) -> Vec<OpenRequest> {
    let Ok(entries) = std::fs::read_dir(requests_dir(jotra_dir)) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_request_file(path))
        .collect();
    files.sort();
    let mut requests = Vec::with_capacity(files.len());
    for path in files {
        let parsed = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<OpenRequest>(&bytes).ok());
        if let Err(error) = std::fs::remove_file(&path) {
            if error.kind() == io::ErrorKind::NotFound {
                // Another look took it first.
                continue;
            }
            tracing::warn!(%error, "an open request could not be removed after reading");
        }
        match parsed {
            Some(request) => requests.push(request),
            None => tracing::warn!("an open request did not parse and was dropped"),
        }
    }
    requests
}

/// Whether `path` names a finished request rather than a temp file on its way
/// to becoming one.
fn is_request_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    !name.starts_with('.') && name.ends_with(".json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_claim_frees_the_folder_while_a_copy_of_its_handle_is_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = acquire(dir.path()).expect("claim");
        let _held_by_a_child = lock.file.try_clone().expect("copy");
        drop(lock);
        assert!(!is_held(dir.path()));
        acquire(dir.path()).expect("the folder is free");
    }
}
