//! The files a held write travels in between `jotra mcp` and the app
//! (ADR-053).
//!
//! `jotra mcp` leaves the proposal in `<data dir>/write-reviews/<token>.json`
//! and an `OpenRequest` carrying a `ReviewAsk` in `open-requests/`. The app
//! reads the proposal, shows it, and leaves the person's answer in
//! `review-answers/<token>.json`, which the server takes. Both are written
//! whole under names nothing else holds and readable by their owner only.
//!
//! The server removes the proposal when it stops waiting, and holds an empty
//! file beside it until then ([`HeldFile`]), which the system frees however the
//! server ends. So the app can tell whether an answer still has a reader
//! ([`is_waited_on`]). What a server that was killed leaves is removed at the
//! app's next start ([`clear_reviews`]).

use std::io;
use std::path::{Path, PathBuf};

use jotra_core::instance::is_wait_token;
use jotra_core::write_review::{ReviewAnswer, WriteProposal};

use crate::atomic::{persist_retry_delay, retry_while_in_use, write_new_private};
use crate::errors::StorageResult;
use crate::instance::{is_locked, HeldFile};

/// The folder proposals wait in.
const PROPOSALS_DIR: &str = "write-reviews";

/// The folder answers land in.
const ANSWERS_DIR: &str = "review-answers";

/// What the name of a proposal or an answer ends in.
const TEXT: &str = "json";

/// What the name of the file the server holds ends in.
const SERVER: &str = "server";

/// Where proposals wait inside `jotra_dir`.
pub fn proposals_dir(jotra_dir: &Path) -> PathBuf {
    jotra_dir.join(PROPOSALS_DIR)
}

/// Where answers land inside `jotra_dir`.
pub fn answers_dir(jotra_dir: &Path) -> PathBuf {
    jotra_dir.join(ANSWERS_DIR)
}

fn named(dir: PathBuf, token: &str, kind: &str) -> Option<PathBuf> {
    is_wait_token(token).then(|| dir.join(format!("{token}.{kind}")))
}

fn not_a_token() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "not a review token")
}

/// Holds the file that says the server waiting on `token` is there. Taken
/// before the proposal is left, and let go of last.
///
/// # Errors
///
/// [`crate::errors::StorageError`] when the token could name another file, or
/// the file cannot be created and held.
pub fn hold_server(jotra_dir: &Path, token: &str) -> StorageResult<HeldFile> {
    let path = named(proposals_dir(jotra_dir), token, SERVER).ok_or_else(not_a_token)?;
    std::fs::create_dir_all(proposals_dir(jotra_dir))?;
    Ok(HeldFile::hold(&path)?)
}

/// Whether a server still waits for the answer to the proposal under `token`.
pub fn is_waited_on(jotra_dir: &Path, token: &str) -> bool {
    let (Some(server), Some(proposal)) = (
        named(proposals_dir(jotra_dir), token, SERVER),
        named(proposals_dir(jotra_dir), token, TEXT),
    ) else {
        return false;
    };
    // A server started before an update holds no file, so a missing one says
    // nothing. The proposal is looked for last, as a server removes it first.
    (is_locked(&server) || !server.exists()) && proposal.exists()
}

/// Leaves `proposal` for the app under `token`.
///
/// # Errors
///
/// [`crate::errors::StorageError`] when the token could name another file, or
/// the folder or the file cannot be written.
pub fn write_proposal(
    jotra_dir: &Path,
    token: &str,
    proposal: &WriteProposal,
) -> StorageResult<()> {
    let path = named(proposals_dir(jotra_dir), token, TEXT).ok_or_else(not_a_token)?;
    std::fs::create_dir_all(proposals_dir(jotra_dir))?;
    write_new_private(&path, &serde_json::to_vec(proposal)?)?;
    Ok(())
}

/// The proposal waiting under `token`, or `None` when there is none or it
/// does not parse.
pub fn read_proposal(jotra_dir: &Path, token: &str) -> Option<WriteProposal> {
    let path = named(proposals_dir(jotra_dir), token, TEXT)?;
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Leaves the person's answer for the write holding `token`.
///
/// # Errors
///
/// [`crate::errors::StorageError`] when the token could name another file, or
/// the folder or the file cannot be written.
pub fn write_answer(jotra_dir: &Path, token: &str, answer: ReviewAnswer) -> StorageResult<()> {
    let path = named(answers_dir(jotra_dir), token, TEXT).ok_or_else(not_a_token)?;
    std::fs::create_dir_all(answers_dir(jotra_dir))?;
    write_new_private(&path, &serde_json::to_vec(&answer)?)?;
    Ok(())
}

/// Takes the answer for `token`, removing it and the proposal, or `None`
/// while there is none.
///
/// An answer that does not parse is read as a discard: only a clear Apply
/// lets a held write through.
pub fn take_answer(jotra_dir: &Path, token: &str) -> Option<ReviewAnswer> {
    let path = named(answers_dir(jotra_dir), token, TEXT)?;
    let bytes = std::fs::read(&path).ok()?;
    withdraw(jotra_dir, token);
    Some(serde_json::from_slice(&bytes).unwrap_or(ReviewAnswer::Discard))
}

/// Removes the proposal and any answer for `token`, for a write that stopped
/// waiting or was answered.
pub fn withdraw(jotra_dir: &Path, token: &str) {
    for dir in [proposals_dir(jotra_dir), answers_dir(jotra_dir)] {
        if let Some(path) = named(dir, token, TEXT) {
            remove(&path);
        }
    }
}

/// Removes the file at `path` if there is one, trying again for a moment while
/// Windows says another program has it open.
fn remove(path: &Path) {
    let removed = retry_while_in_use(
        || std::fs::remove_file(path),
        |attempt| std::thread::sleep(persist_retry_delay(attempt)),
    );
    if let Err(error) = removed {
        if error.kind() != io::ErrorKind::NotFound {
            tracing::warn!(%error, "a held write's file could not be removed");
        }
    }
}

/// Removes every proposal and answer left from an earlier run.
///
/// Called once the app holds the data folder: the writes they were for gave
/// up waiting when the app before this one ended.
pub fn clear_reviews(jotra_dir: &Path) {
    for dir in [proposals_dir(jotra_dir), answers_dir(jotra_dir)] {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Err(error) = std::fs::remove_file(entry.path()) {
                tracing::warn!(%error, "an old held write could not be removed");
            }
        }
    }
}
