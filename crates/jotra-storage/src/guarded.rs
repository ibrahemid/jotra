//! The one way a note's file is written.
//!
//! The file is the only copy of a note's text (ADR-028 §1), so a write that
//! lands on a change Jotra never read loses that change with nothing left to
//! recover it from. The decision is [`decide_save`]'s and it is asked here,
//! once: every writer in the crate — a save, a new note, a link rewritten
//! after a rename, text a relaunch recovered — comes through
//! [`write_note_guarded`] or [`create_note_guarded`], and the step that lands
//! what the guard let through (`land`) is private to this module. A writer
//! that inlined the guard instead would be a second answer to the same
//! question, and the copies would drift.
//!
//! Four things travel with a write. Its origin ([`WriteOrigin`]), so the
//! record of what happened to a note says which surface made it. Its conflict
//! policy ([`ConflictPolicy`]), because a refusal that carries text writes it
//! beside the note (ADR-028 §5) and a refusal that carries none has nothing
//! to set aside. Its capture ([`HistoryHook`]), which is where the version
//! store is filled in. And the data folder's [`WriteLock`], which each Jotra
//! process writing the same notes holds across its last read of the note and
//! its rename, so neither lands between the other's compare and its rename
//! (AM-40).

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, NaiveDateTime, Utc};
use jotra_core::hash::Sha256Digest;
use jotra_core::note_history::is_versionable;
use jotra_core::notes::guard::{
    decide_save, is_not_downloaded, metadata_matches_record, DiskState, SaveDecision,
};
use jotra_core::notes::line_ending::LineEnding;
use jotra_core::notes::WriteOrigin;
use tracing::warn;

use crate::atomic::{
    persist_retry_delay, prepare_replacement, write_new, AtomicWriteError, PlaceFailure,
    PlacedReplacement, PreparedReplacement,
};
use crate::buffer_store::{
    dataless_flags, read_disk_state, taken_names, BeforeWrite, DatalessProbe,
};
use crate::errors::{StorageError, StorageResult};
use crate::note_history::NoteHistoryStore;
use crate::paths::file_name_only;
use crate::write_lock::WriteLock;

/// What a refusal does with the text it was handed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictPolicy {
    /// Write the incoming text beside the note as a dated copy, and name it
    /// in the error. A refused save never ends with the user's text nowhere
    /// (ADR-028 §5).
    RefuseWithCopy,
    /// Refuse and write nothing. For a write that carries no text of its own:
    /// a rename has nothing to set aside.
    RefuseOnly,
}

/// What minting does about a name the folder already holds.
///
/// Both readings of "that name is taken" are right, for different callers, so
/// the caller says which one it means rather than the folder deciding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakenName {
    /// Mint `Launch-2.md` beside `Launch.md`. What a person who asked for a
    /// new note wants: the note appears, and the note already there is left
    /// alone.
    Dedupe,
    /// Answer [`StorageError::NoteNameTaken`] and mint nothing. What a program
    /// that asked for a name needs: text put in `Launch 2` by a caller that
    /// asked for `Launch` is in a note that caller did not name.
    Refuse,
}

/// How the guard learns what the file holds now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskRead {
    /// Read the file. What a caller that has not read it passes.
    Fresh,
    /// What the caller read, from the same bytes it built the write from.
    /// A second read of a file something else is writing describes a
    /// different file, and the guard would then be answering about the one
    /// that is not being written.
    Read(Option<DiskState>),
}

/// What a write that landed hands whatever is keeping versions.
pub struct WriteCapture<'a> {
    /// The file that was written.
    pub target: &'a Path,
    /// What asked for the write.
    pub origin: &'a WriteOrigin,
    /// What the file held immediately before, or `None` when there was no
    /// file at the path.
    pub before: Option<&'a [u8]>,
    /// The bytes that landed.
    ///
    /// Not read back off the disk: a second read describes whatever was
    /// written after this one, and the version a person restores has to be
    /// the text this write put there.
    pub bytes: &'a [u8],
    /// What the file holds now, whose digest is the digest of `bytes`.
    pub after: &'a DiskState,
    /// The digest of `before`, from the read that found it.
    pub before_hash: Option<Sha256Digest>,
}

/// The seam a version store is hung on: called once per write that landed,
/// never for a write that was refused and never for one that was not needed.
///
/// `None` for a caller keeping no versions: the command line, which runs in
/// its own process and writes no database of the app's, and every test that is
/// not about versions. The MCP server keeps them, in the app's own store
/// (ADR-031 rule 1.3).
pub type HistoryHook<'a> = Option<&'a dyn Fn(WriteCapture<'_>)>;

/// What a write hands the version store.
///
/// Two texts, in the order they existed. What the file held before this write
/// is offered first, and it earns an entry only when the store does not
/// already hold it — after a save it is the entry that save made, so the
/// common case costs a digest and nothing else. What it earns an entry for is
/// the text nothing else can get back: the note as it was before the first
/// save of a session, and, where the guard let a write through against no
/// record, whatever the file was holding.
///
/// Then the text that landed, under the merge window
/// ([`jotra_core::note_history::should_capture`]): a run of autosaves is one
/// version of the note, holding the last text the run wrote.
///
/// A failure is logged and swallowed. A save that landed has landed, and a
/// version store that could not keep a copy of it is not a reason to tell the
/// user their text did not reach the disk.
///
/// Answers what the store kept of the write ([`HistoryKept`]).
pub fn history_hook(store: &NoteHistoryStore, capture: WriteCapture<'_>) -> HistoryKept {
    let Some(note) = store.key_for(capture.target) else {
        return HistoryKept::default();
    };
    let now = SystemTime::now();
    let mut replaced_kept = false;
    if let Some(before) = capture.before {
        // A moment earlier, so the two read in the order they happened.
        let earlier = now
            .checked_sub(std::time::Duration::from_millis(1))
            .unwrap_or(now);
        let digest = capture
            .before_hash
            .unwrap_or_else(|| jotra_core::hash::sha256_bytes(before));
        match store.capture_replaced_hashed(&note, before, digest, earlier) {
            // Within the ceiling, keeping nothing means the newest version
            // already is this text.
            Ok(_) => replaced_kept = is_versionable(before.len() as u64),
            Err(e) => warn!(
                note = %file_name_only(&capture.target.to_string_lossy()),
                error = %e,
                "what the file held before this write could not be kept"
            ),
        }
    }
    if let Err(e) = store.capture_hashed(
        &note,
        capture.bytes,
        capture.after.hash,
        now,
        capture.origin,
    ) {
        warn!(
            note = %file_name_only(&capture.target.to_string_lossy()),
            error = %e,
            "this version of the note could not be kept"
        );
    }
    HistoryKept {
        replaced: replaced_kept,
    }
}

/// What [`history_hook`] kept of one write.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoryKept {
    /// The store holds what the file held before the write, as a version of
    /// its own or as the version it already had: false for a file that was
    /// not there, a note the store does not key, a text over the size ceiling
    /// and a capture that failed.
    pub replaced: bool,
}

/// Binds [`history_hook`] to a store, for a caller about to write `target` that
/// keeps versions, once the store knows the file by that path
/// ([`follow_to_target`]).
///
/// The two lines a caller writes are
/// `let keep = versions.map(|store| keep_versions(store, target));` and
/// `keep.as_ref().map(|hook| hook as &dyn Fn(WriteCapture<'_>))`: the closure
/// has to be owned by the caller for the write to borrow it.
pub fn keep_versions<'a>(
    store: &'a NoteHistoryStore,
    target: &Path,
) -> impl Fn(WriteCapture<'_>) + 'a {
    follow_to_target(store, target);
    move |capture| {
        history_hook(store, capture);
    }
}

/// Moves what the store holds of the file at `target` under a name it had before
/// to that path, for a write about to replace the file.
///
/// The write puts a new file at the path, so the capture after it finds the note
/// by the path alone; until then the file still has the identity the store
/// knows.
pub(crate) fn follow_to_target(store: &NoteHistoryStore, target: &Path) {
    if let Err(error) = store.follow_rename(target) {
        warn!(
            note = %file_name_only(&target.to_string_lossy()),
            %error,
            "the versions this note kept under another name could not be moved to it"
        );
    }
}

/// One write of a note's file, and everything the guard needs to judge it.
pub struct GuardedWrite<'a> {
    /// The file to write.
    pub target: &'a Path,
    /// The bytes to write, line endings and all: what is hashed is what will
    /// land.
    pub bytes: &'a [u8],
    /// What Jotra last saw the file hold, or `None` for a file it has not
    /// looked at, whose "has this changed" has no answer.
    pub last_known: Option<DiskState>,
    /// What the file holds now, read here or handed over.
    pub on_disk: DiskRead,
    /// The eviction probe: `None` asks the filesystem, which is what the app
    /// does.
    pub dataless: DatalessProbe<'a>,
    /// What asked for this write.
    pub origin: WriteOrigin,
    /// What a refusal does with `bytes`.
    pub on_conflict: ConflictPolicy,
    /// Where the write is captured, if anywhere.
    pub history: HistoryHook<'a>,
    /// The data folder's write lock, held across the last read of the file,
    /// the rename and the version the write keeps, so a reader that waits for
    /// the lock finds the version of the bytes it read. `None` writes without
    /// it: the last read still decides, and nothing holds another process off
    /// between that read and the rename.
    pub lock: Option<&'a WriteLock>,
}

/// One new note, minted into the notes folder.
pub struct CreateNote<'a> {
    /// The folder the note is minted in.
    pub notes_root: &'a Path,
    /// The sanitised filename stem
    /// ([`jotra_core::notes::note_file_stem`]), before the dedupe. The mint
    /// runs it through [`jotra_core::notes::note_stem_for`] its extension.
    pub stem: &'a str,
    /// The extension the file carries, without the dot: the caller's
    /// configured one ([`jotra_core::config::FilesConfig`]), or the extension
    /// the file being copied already had.
    pub extension: &'a str,
    /// The text the note starts with, empty for a blank one.
    pub content: &'a str,
    /// What asked for the note.
    pub origin: WriteOrigin,
    /// What a name the folder already holds does.
    pub on_taken_name: TakenName,
    /// Where the write is captured, if anywhere.
    pub history: HistoryHook<'a>,
    /// The data folder's write lock ([`GuardedWrite::lock`]).
    pub lock: Option<&'a WriteLock>,
}

/// What became of a write the guard let through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOutcome {
    /// What the file holds afterwards.
    pub disk_state: DiskState,
    /// What the guard found at the path before the write, from the read it
    /// decided on, or `None` when no file was there. A caller weighing what
    /// the write replaced asks this rather than reading the file again.
    pub found: Option<DiskState>,
    /// What the guard decided.
    pub decision: SaveDecision,
    /// The dated copy written beside the note, for a resolution that wrote
    /// one. A refusal reports its copy in
    /// [`StorageError::SourceChangedOnDisk`] instead, because a refusal is
    /// not an outcome.
    pub conflict_copy: Option<PathBuf>,
}

/// Writes `req.bytes` to `req.target` unless doing so would lose a change
/// Jotra never read.
///
/// The guard is [`decide_save`], called only from this module (here and in
/// [`guard_rename`]). A file that
/// already holds the incoming bytes is left alone and reported as written:
/// rewriting identical bytes only moves the modification time and swaps the
/// inode, which a sync client reads as an edit and uploads.
///
/// A file whose bytes are not on this machine is stopped before the compare
/// read, because that read is what would pull it down (ADR-028 §5).
///
/// A write the guard lets through is written beside the note and synced
/// first. Then, holding `req.lock` when there is one, the file is read once
/// more and the replacement renamed over it only while it still holds what
/// the decision was made on. The lock covers that read and the
/// rename and nothing else, so a save waits on another process's write for
/// as long as one read and one rename take.
///
/// # Errors
///
/// [`StorageError::SourceChangedOnDisk`] when the file changed under Jotra and
/// holds something other than what is being written, naming the dated copy
/// under [`ConflictPolicy::RefuseWithCopy`];
/// [`StorageError::SourceNotDownloaded`] when the file has not finished
/// downloading; [`StorageError::DestinationReadOnly`] and the rest of the
/// write refusals for a destination the filesystem will not replace; and
/// [`StorageError::Io`] when the file cannot be read or written.
pub fn write_note_guarded(
    req: GuardedWrite<'_>,
    before_write: BeforeWrite<'_>,
) -> StorageResult<WriteOutcome> {
    let target = req.target;

    let flags = match req.dataless {
        Some(probe) => probe(target),
        None => dataless_flags(target),
    };
    if is_not_downloaded(flags) {
        return Err(StorageError::SourceNotDownloaded {
            path: target.to_string_lossy().into_owned(),
        });
    }

    let incoming = jotra_core::hash::sha256_bytes(req.bytes);
    let on_disk = match req.on_disk {
        DiskRead::Fresh => match record_that_stands(target, req.last_known, incoming) {
            Some(record) => Some(record),
            None => read_current(target)?.map(|(_, state)| state),
        },
        DiskRead::Read(state) => state,
    };
    let decision = decide_save(req.last_known.as_ref(), on_disk.as_ref(), incoming);

    // The two decisions that stop a write can only come from a file that is
    // there, so the arms that read one are the only ones that need it. A
    // `None` alongside either could only mean the file went missing between
    // the two reads, which proceeds.
    match (decision, on_disk) {
        (SaveDecision::AlreadyIdentical, Some(state)) => Ok(WriteOutcome {
            disk_state: state,
            found: on_disk,
            decision,
            conflict_copy: None,
        }),
        (SaveDecision::Refuse, Some(state)) => Err(refuse(
            target,
            &state,
            req.bytes,
            req.on_conflict,
            &req.origin,
            before_write,
        )),
        _ => land(req, on_disk, incoming, before_write),
    }
}

/// What Jotra last saw `target` hold, while a stat of the file agrees that it
/// still does ([`metadata_matches_record`]).
///
/// The decision is then made on the record and the file is read once, under
/// the lock, where its bytes decide ([`land`]). `None` for a write of the
/// recorded text itself, which the first read answers without preparing one.
fn record_that_stands(
    target: &Path,
    last_known: Option<DiskState>,
    incoming: Sha256Digest,
) -> Option<DiskState> {
    let record = last_known.filter(|record| record.hash != incoming)?;
    let metadata = std::fs::metadata(target)
        .ok()
        .filter(|metadata| metadata.is_file())?;
    metadata_matches_record(&record, metadata.len(), metadata.modified().ok()).then_some(record)
}

/// Lands a write the guard let through, unless the file moved on after the
/// read the decision was made on.
///
/// Everything slow happens before the lock is taken: the replacement is
/// written and synced beside the note. Under the lock the file is read once
/// more, and that read decides. Still the text the decision was made on, the
/// replacement is renamed over it. Moved on, the decision is made again on
/// what it holds now ([`decide_again`]), so a write another process landed in
/// between is compared, refused with a copy or kept as a version, and never
/// renamed over unseen. The lock is let go after the rename; the folder sync
/// and the version capture follow it.
///
/// The bytes read under the lock are what the version store keeps as the text
/// this write replaced, so the version is the text that was there, not the
/// text an earlier read found.
///
/// A rename Windows refuses because another program has the file open lets
/// the lock go before it waits, and the next attempt takes it again and reads
/// the file again: a writer in another process is never held behind the wait.
fn land(
    req: GuardedWrite<'_>,
    decided_on: Option<DiskState>,
    incoming: Sha256Digest,
    before_write: BeforeWrite<'_>,
) -> StorageResult<WriteOutcome> {
    land_with(
        req,
        decided_on,
        incoming,
        before_write,
        PreparedReplacement::try_place,
        |attempt| std::thread::sleep(persist_retry_delay(attempt)),
    )
}

/// [`land`], with the rename and the wait between its attempts handed in.
fn land_with(
    req: GuardedWrite<'_>,
    decided_on: Option<DiskState>,
    incoming: Sha256Digest,
    before_write: BeforeWrite<'_>,
    mut try_place: impl FnMut(
        PreparedReplacement,
        &Path,
        u32,
    ) -> Result<PlacedReplacement, PlaceFailure>,
    mut wait: impl FnMut(u32),
) -> StorageResult<WriteOutcome> {
    let target = req.target;
    let mut prepared = prepare_replacement(target, req.bytes)
        .map_err(|error| refusal_as_storage_error(target, error))?;
    let mut attempt = 0;
    loop {
        let held = req.lock.and_then(WriteLock::hold);
        let current = read_current(target)?;
        let found = current.as_ref().map(|(_, state)| *state);
        let decision = if same_text(decided_on, found) {
            SaveDecision::Proceed
        } else {
            decide_again(&req, found, incoming)
        };
        match (decision, found) {
            (SaveDecision::AlreadyIdentical, Some(state)) => {
                return Ok(WriteOutcome {
                    disk_state: state,
                    found,
                    decision,
                    conflict_copy: None,
                })
            }
            (SaveDecision::Refuse, Some(state)) => {
                drop(held);
                drop(prepared);
                return Err(refuse(
                    target,
                    &state,
                    req.bytes,
                    req.on_conflict,
                    &req.origin,
                    before_write,
                ));
            }
            (SaveDecision::Refuse, None) => {
                drop(held);
                drop(prepared);
                return Err(StorageError::SourceRemoved {
                    path: target.to_string_lossy().into_owned(),
                });
            }
            _ => {}
        }
        crate::atomic::refuse_unreplaceable_destination(target)
            .map_err(|error| refusal_as_storage_error(target, error))?;
        if let Some(stamp) = before_write {
            stamp(target, req.bytes);
        }
        let placed = match try_place(prepared, target, attempt) {
            Ok(placed) => placed,
            Err(PlaceFailure::Failed(error)) => {
                return Err(refusal_as_storage_error(target, error))
            }
            Err(PlaceFailure::InUse(back)) => {
                drop(held);
                wait(attempt);
                prepared = back;
                attempt += 1;
                continue;
            }
        };
        placed.finish();
        let after = written_state(target, incoming, req.bytes.len() as u64);
        if let Some(hook) = req.history {
            hook(WriteCapture {
                target,
                origin: &req.origin,
                before: current.as_ref().map(|(bytes, _)| bytes.as_slice()),
                bytes: req.bytes,
                after: &after,
                before_hash: found.map(|state| state.hash),
            });
        }
        drop(held);
        return Ok(WriteOutcome {
            disk_state: after,
            found,
            decision,
            conflict_copy: None,
        });
    }
}

/// The decision for a file that holds something other than what the first
/// read found.
///
/// One that already holds the incoming bytes needs no write. Otherwise it
/// depends on what the write was built from. A caller that handed over its own
/// read ([`DiskRead::Read`]) built its bytes from that text, and the file no
/// longer holds it, so the write is refused: a link rewrite of old text, a
/// program's write against the text it read (or one the person applied after
/// reviewing it), or a new note where a file has since appeared would each
/// replace text nobody read. The same holds for a file read and then removed,
/// which the write would bring back. A caller whose bytes owe nothing to the
/// disk ([`DiskRead::Fresh`]) writes a file that went away, as a write to a
/// missing file always does, and is judged again by the guard against what a
/// file that is there holds now.
fn decide_again(
    req: &GuardedWrite<'_>,
    found: Option<DiskState>,
    incoming: Sha256Digest,
) -> SaveDecision {
    match found {
        None => match req.on_disk {
            DiskRead::Read(Some(_)) => SaveDecision::Refuse,
            DiskRead::Read(None) | DiskRead::Fresh => SaveDecision::Proceed,
        },
        Some(state) if state.hash == incoming => SaveDecision::AlreadyIdentical,
        Some(state) => match req.on_disk {
            DiskRead::Read(_) => SaveDecision::Refuse,
            DiskRead::Fresh => decide_save(req.last_known.as_ref(), Some(&state), incoming),
        },
    }
}

/// Whether two reads of a file found the same text, or both found no file.
fn same_text(first: Option<DiskState>, second: Option<DiskState>) -> bool {
    match (first, second) {
        (None, None) => true,
        (Some(first), Some(second)) => first.hash == second.hash,
        _ => false,
    }
}

/// The bytes `path` holds now and their state, or `None` for no file.
fn read_current(path: &Path) -> StorageResult<Option<(Vec<u8>, DiskState)>> {
    #[cfg(test)]
    tests::TARGET_READS.with(|reads| reads.set(reads.get() + 1));
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = std::fs::metadata(path).ok();
    let state = DiskState {
        hash: jotra_core::hash::sha256_bytes(&bytes),
        size: metadata
            .as_ref()
            .map_or(bytes.len() as u64, |meta| meta.len()),
        mtime: metadata.and_then(|meta| meta.modified().ok()),
    };
    Ok(Some((bytes, state)))
}

/// Mints a new note file in `req.notes_root` and returns where it landed.
///
/// The name the dedupe picks is checked against the disk before the write.
/// The dedupe reads the folder to learn which names are taken, and a folder it
/// cannot list reads as empty — a folder without read permission, one on a
/// share that answered nothing, a file another process created in between. The
/// write that follows replaces whatever is at the path, so without this check
/// a blind dedupe silently empties a note that was already there. Minting is
/// the one operation that knows its file must not exist yet, so it is the one
/// that can say so.
///
/// [`TakenName::Refuse`] is answered from the same reading of the folder the
/// dedupe uses, which folds a name to NFC and lowercase
/// ([`jotra_core::notes::dedupe_file_name`]). A caller that compares the exact
/// path itself gets the filesystem's answer instead of this one, and the two
/// part company on a case-sensitive volume and on a decomposed name.
///
/// # Errors
///
/// [`StorageError::NoteNameEmpty`] when `req.stem` holds nothing,
/// [`StorageError::NoteNameTaken`] when the name asked for is taken and
/// `req.on_taken_name` is [`TakenName::Refuse`], or when the deduped name is
/// on disk anyway, and [`StorageError::Io`] when the folder cannot be created
/// or the file cannot be written.
pub fn create_note_guarded(
    req: CreateNote<'_>,
    before_write: BeforeWrite<'_>,
) -> StorageResult<PathBuf> {
    mint_note_file(req, before_write, Some(LineEnding::Lf))
}

/// Mints a note as [`create_note_guarded`] does, keeping the line endings
/// `req.content` carries: piped text brings the convention of whatever
/// produced it.
///
/// # Errors
///
/// [`create_note_guarded`]'s.
pub fn create_piped_note_guarded(
    req: CreateNote<'_>,
    before_write: BeforeWrite<'_>,
) -> StorageResult<PathBuf> {
    mint_note_file(req, before_write, None)
}

/// Mints a note, writing its text with `line_ending`, or as given for `None`.
fn mint_note_file(
    req: CreateNote<'_>,
    before_write: BeforeWrite<'_>,
    line_ending: Option<LineEnding>,
) -> StorageResult<PathBuf> {
    let stem = jotra_core::notes::note_stem_for(req.stem.trim(), req.extension)
        .ok_or(StorageError::NoteNameEmpty)?;
    std::fs::create_dir_all(req.notes_root)?;
    let asked_for = format!("{stem}.{}", req.extension);
    let name =
        jotra_core::notes::dedupe_file_name(&stem, req.extension, &taken_names(req.notes_root));
    // The name in the error is the one the caller asked for, not the one the
    // dedupe would have picked: a caller told `Launch-2.md` is taken is being
    // told about a name it never mentioned.
    if req.on_taken_name == TakenName::Refuse && name != asked_for {
        return Err(StorageError::NoteNameTaken {
            name: asked_for,
            folder: req.notes_root.to_path_buf(),
        });
    }
    let path = req.notes_root.join(&name);
    // `symlink_metadata`, so a link left behind by something else counts as
    // taken rather than being followed and written through.
    if path.symlink_metadata().is_ok() {
        return Err(StorageError::NoteNameTaken {
            name,
            folder: req.notes_root.to_path_buf(),
        });
    }
    let content = match line_ending {
        Some(ending) => ending.apply(req.content),
        None => std::borrow::Cow::Borrowed(req.content),
    };
    let outcome = write_note_guarded(
        GuardedWrite {
            target: &path,
            bytes: content.as_bytes(),
            last_known: None,
            // The path was just established to hold no file, so there is
            // nothing to read. A file that appears there before the rename is
            // refused under the lock and answered as a taken name below.
            on_disk: DiskRead::Read(None),
            dataless: None,
            origin: req.origin,
            on_conflict: ConflictPolicy::RefuseOnly,
            history: req.history,
            lock: req.lock,
        },
        before_write,
    )
    .map_err(|error| match error {
        StorageError::SourceChangedOnDisk { .. } => StorageError::NoteNameTaken {
            name: name.clone(),
            folder: req.notes_root.to_path_buf(),
        },
        other => other,
    })?;
    // Another writer minted the same bytes under this name first. That file
    // is theirs, so this note still needs a name of its own.
    if outcome.decision == SaveDecision::AlreadyIdentical {
        return Err(StorageError::NoteNameTaken {
            name,
            folder: req.notes_root.to_path_buf(),
        });
    }
    Ok(path)
}

/// Asks the guard whether `from` may be renamed.
///
/// A rename goes through the same guard a save does, because a rename that
/// skips it moves a file whose current contents Jotra has never seen
/// (ADR-028 §5). It carries no text of its own, so the last known digest
/// stands in for the incoming one and a refusal writes nothing beside the
/// note.
///
/// A caller holding no record proceeds without reading anything: "has this
/// changed since Jotra last looked" has no answer for a file Jotra has not
/// looked at, and the read would download a file whose bytes are not on this
/// machine (RC-21). With a record, such a file is stopped before the compare
/// read, because that read is what would pull it down.
///
/// # Errors
///
/// [`StorageError::SourceChangedOnDisk`] with no copy beside the note when the
/// file changed under Jotra, [`StorageError::SourceNotDownloaded`] when its
/// bytes are not on this machine, and [`StorageError::Io`] when the file
/// cannot be read.
pub fn guard_rename(
    from: &Path,
    last_known: Option<DiskState>,
    origin: WriteOrigin,
) -> StorageResult<()> {
    let Some(last_known) = last_known else {
        return Ok(());
    };
    if is_not_downloaded(dataless_flags(from)) {
        return Err(StorageError::SourceNotDownloaded {
            path: from.to_string_lossy().into_owned(),
        });
    }

    let on_disk = read_disk_state(from)?;
    check_rename(from, &last_known, on_disk.as_ref(), &origin)
}

/// [`guard_rename`]'s verdict on a file the caller already read: `on_disk` is
/// what `from` holds, or `None` when nothing is there.
///
/// # Errors
///
/// [`StorageError::SourceChangedOnDisk`] with no copy beside the note when the
/// file changed under Jotra.
pub(crate) fn check_rename(
    from: &Path,
    last_known: &DiskState,
    on_disk: Option<&DiskState>,
    origin: &WriteOrigin,
) -> StorageResult<()> {
    // Only one answer is read here — whether the guard refuses — so it does
    // not matter which of the two permissive answers a file Jotra last saw
    // unchanged comes back with.
    if let Some(state) = on_disk {
        if decide_save(Some(last_known), Some(state), last_known.hash) == SaveDecision::Refuse {
            return Err(refuse(
                from,
                state,
                &[],
                ConflictPolicy::RefuseOnly,
                origin,
                None,
            ));
        }
    }
    Ok(())
}

/// The error a refused write comes back as, and the copy it leaves behind.
///
/// Under [`ConflictPolicy::RefuseWithCopy`] the incoming text is written
/// beside the note first, so a refusal never ends with it nowhere, and the
/// error names where it went. A copy that could not be written is logged
/// rather than swallowing the refusal: the user still has to be told the save
/// did not land.
fn refuse(
    target: &Path,
    state: &DiskState,
    incoming: &[u8],
    policy: ConflictPolicy,
    origin: &WriteOrigin,
    before_write: BeforeWrite<'_>,
) -> StorageError {
    let conflict_copy = match policy {
        ConflictPolicy::RefuseOnly => None,
        ConflictPolicy::RefuseWithCopy => {
            match write_beside(
                target,
                incoming,
                before_write,
                |stem, now| jotra_core::notes::conflict_file_name(stem, "", now),
                Utc::now(),
            ) {
                Ok(written) => Some(written.to_string_lossy().into_owned()),
                Err(e) => {
                    warn!(
                        path = %file_name_only(&target.to_string_lossy()),
                        origin = %origin,
                        error = %e,
                        "the copy beside the note could not be written"
                    );
                    None
                }
            }
        }
    };
    StorageError::SourceChangedOnDisk {
        path: target.to_string_lossy().into_owned(),
        disk_hash: jotra_core::hash::digest_hex(state.hash),
        conflict_copy,
    }
}

/// Writes `content` beside `note_path` as a dated copy and returns the path
/// written.
///
/// This is what keeps a refused save from ending with the user's text nowhere
/// (ADR-028 §5). The name comes from [`jotra_core::notes::conflict_file_name`]
/// and dedupes by counter, so two refusals inside the same second produce
/// two files rather than one overwriting the other.
///
/// # Errors
///
/// [`StorageError::Consistency`] when the note has no folder to be written
/// beside, and [`StorageError::Io`] when the copy cannot be written.
pub fn write_conflict_copy(
    note_path: &Path,
    content: &str,
    now: DateTime<Utc>,
    before_write: BeforeWrite<'_>,
) -> StorageResult<PathBuf> {
    write_conflict_copy_bytes(note_path, content.as_bytes(), now, before_write)
}

/// [`write_conflict_copy`] of a file's bytes as they are, in whatever encoding
/// the program that wrote them used, and whether or not they are text.
///
/// # Errors
///
/// [`write_conflict_copy`]'s.
pub fn write_conflict_copy_bytes(
    note_path: &Path,
    bytes: &[u8],
    now: DateTime<Utc>,
    before_write: BeforeWrite<'_>,
) -> StorageResult<PathBuf> {
    write_beside(
        note_path,
        bytes,
        before_write,
        |stem, now| jotra_core::notes::conflict_file_name(stem, "", now),
        now,
    )
}

/// The dated conflict copy beside `note_path` holding exactly one of `texts`,
/// when one is there.
///
/// A save the guard stopped and an answer to a changed file both set a text
/// aside this way, so the copy the second would write can be the one the first
/// wrote. Only a copy of this note is looked at, and only one as long as one
/// of `texts` is read. A copy whose bytes are not on this machine is passed
/// over unread (ADR-028 §5).
pub fn find_conflict_copy(note_path: &Path, texts: &[&[u8]]) -> Option<PathBuf> {
    let note_name = note_path.file_name()?.to_string_lossy();
    let (stem, extension) = jotra_core::notes::copy_name_parts(&note_name);
    let mut copies: Vec<PathBuf> = std::fs::read_dir(note_path.parent()?)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| is_conflict_copy_of(&entry.file_name().to_string_lossy(), stem, extension))
        .map(|entry| entry.path())
        .collect();
    copies.sort();
    copies.into_iter().rev().find(|copy| {
        std::fs::symlink_metadata(copy).is_ok_and(|metadata| {
            metadata.is_file() && texts.iter().any(|text| text.len() as u64 == metadata.len())
        }) && !is_not_downloaded(dataless_flags(copy))
            && std::fs::read(copy).is_ok_and(|bytes| texts.contains(&bytes.as_slice()))
    })
}

/// Whether `name` is one [`write_conflict_copy`] gives a copy of the note
/// named `stem` and `extension`: the dated name, with the counter that keeps
/// two copies of one second apart.
fn is_conflict_copy_of(name: &str, stem: &str, extension: &str) -> bool {
    let Some((stamp, after)) = name
        .strip_prefix(stem)
        .and_then(|rest| rest.strip_prefix(" (conflict "))
        .and_then(|rest| rest.split_once(')'))
    else {
        return false;
    };
    let counter = if extension.is_empty() {
        Some(after)
    } else {
        after
            .strip_suffix(extension)
            .and_then(|after| after.strip_suffix('.'))
    };
    NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d %H.%M.%S").is_ok()
        && counter.is_some_and(|counter| {
            counter.is_empty()
                || counter
                    .strip_prefix('-')
                    .is_some_and(|number| number.parse::<u64>().is_ok())
        })
}

/// Writes `bytes` beside `note_path` as a dated copy of a text the note once
/// held, and returns the path written: one the unsaved-text journal was
/// holding, or a version, whose bytes stay in the encoding they were kept in.
///
/// The relaunch counterpart of [`write_conflict_copy_bytes`]: same folder, same
/// dedupe, a name that says where the text came from
/// ([`jotra_core::notes::recovered_file_name`]).
///
/// # Errors
///
/// [`StorageError::Consistency`] when the note has no folder to be written
/// beside, and [`StorageError::Io`] when the copy cannot be written.
pub fn write_recovered_copy(
    note_path: &Path,
    bytes: &[u8],
    now: DateTime<Utc>,
    before_write: BeforeWrite<'_>,
) -> StorageResult<PathBuf> {
    write_beside(
        note_path,
        bytes,
        before_write,
        |stem, now| jotra_core::notes::recovered_file_name(stem, "", now),
        now,
    )
}

/// The shared half of both dated copies: name from `name_stem`, dedupe against
/// the folder, stamp, write.
fn write_beside(
    note_path: &Path,
    bytes: &[u8],
    before_write: BeforeWrite<'_>,
    name_stem: impl Fn(&str, DateTime<Utc>) -> String,
    now: DateTime<Utc>,
) -> StorageResult<PathBuf> {
    let dir = note_path
        .parent()
        .ok_or_else(|| StorageError::Consistency {
            message: format!("{} has no folder to be written beside", note_path.display()),
        })?;
    let note_name = note_path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let (stem, extension) = jotra_core::notes::copy_name_parts(&note_name);

    let name_stem = name_stem(stem, now);
    let mut taken = taken_names(dir);
    // A name taken between the listing and the write is listed and the next
    // one tried; the bound is for a folder something keeps filling.
    for _ in 0..BESIDE_ATTEMPTS {
        let name = jotra_core::notes::dedupe_file_name(&name_stem, extension, &taken);
        let target = dir.join(&name);
        match write_guarded_by_stamp(&target, bytes, before_write) {
            Ok(()) => return Ok(target),
            Err(StorageError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                taken.insert(name.to_lowercase());
            }
            Err(error) => return Err(error),
        }
    }
    Err(StorageError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "every name tried for the copy was taken while it was written",
    )))
}

/// How many names a dated copy tries before it gives up.
const BESIDE_ATTEMPTS: usize = 16;

/// Refuses, stamps, then writes a new file, in that order, for a write with
/// no file of its own to compare: a dated copy beside a note, or a file the
/// notes migration moves.
///
/// Every write this crate performs is stamped before it lands, because a
/// write the caller has not been told about first is a write its watcher
/// reads as somebody else's edit. A note's own write lands through [`land`],
/// which stamps just before the rename it holds the write lock across; every
/// other write comes through here, so that no future write can skip the stamp
/// by reaching past it.
///
/// Both callers chose a name the folder did not hold, and the write keeps it
/// that way ([`write_new`]): a file that took the name in between is never
/// replaced, and the write answers [`StorageError::Io`] carrying
/// [`std::io::ErrorKind::AlreadyExists`].
pub(crate) fn write_guarded_by_stamp(
    target: &Path,
    bytes: &[u8],
    before_write: BeforeWrite<'_>,
) -> StorageResult<()> {
    crate::atomic::refuse_unreplaceable_destination(target)
        .map_err(|e| refusal_as_storage_error(target, e))?;
    if let Some(stamp) = before_write {
        stamp(target, bytes);
    }
    write_new(target, bytes).map_err(|e| refusal_as_storage_error(target, e))
}

/// The state of a file just written, without reading it back.
///
/// The digest and the length are what was written; only the modification time
/// has to come from the filesystem, and a file whose metadata cannot be read
/// records none rather than failing a save that already landed.
fn written_state(path: &Path, hash: Sha256Digest, size: u64) -> DiskState {
    DiskState {
        hash,
        size,
        mtime: std::fs::metadata(path).ok().and_then(|m| m.modified().ok()),
    }
}

/// Names the file a refused write was aimed at.
///
/// [`AtomicWriteError`] knows what it found and nothing about where; the
/// error the editor reads has to carry the path, because it is what the
/// message names.
fn refusal_as_storage_error(target: &Path, error: AtomicWriteError) -> StorageError {
    match error {
        AtomicWriteError::HardLinked { links } => StorageError::HardLinkedDestination {
            path: target.display().to_string(),
            links,
        },
        AtomicWriteError::ReadOnly => StorageError::DestinationReadOnly {
            path: target.display().to_string(),
        },
        AtomicWriteError::FolderNotWritable => StorageError::DestinationFolderNotWritable {
            path: target.display().to_string(),
        },
        AtomicWriteError::Io(e) => StorageError::Io(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Duration;

    thread_local! {
        /// How often this thread read the file a write is about.
        pub(super) static TARGET_READS: Cell<usize> = const { Cell::new(0) };
    }

    fn write_to<'a>(target: &'a Path, bytes: &'a [u8], lock: &'a WriteLock) -> GuardedWrite<'a> {
        let state = read_disk_state(target).expect("read");
        GuardedWrite {
            target,
            bytes,
            last_known: state,
            on_disk: DiskRead::Read(state),
            dataless: None,
            origin: WriteOrigin::Editor,
            on_conflict: ConflictPolicy::RefuseOnly,
            history: None,
            lock: Some(lock),
        }
    }

    #[test]
    fn a_rename_refused_as_in_use_lets_the_lock_go_while_it_waits() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let target = dir.path().join("Plan.md");
        std::fs::write(&target, b"before\n").expect("seed");
        let lock = WriteLock::in_data_folder(dir.path());
        let bytes = b"after\n";
        let req = write_to(&target, bytes, &lock);
        let decided_on = req.last_known;
        let mut free_while_waiting = Vec::new();
        let outcome = land_with(
            req,
            decided_on,
            jotra_core::hash::sha256_bytes(bytes),
            None,
            |prepared, target, attempt| {
                if attempt < 2 {
                    Err(PlaceFailure::InUse(prepared))
                } else {
                    prepared.try_place(target, attempt)
                }
            },
            |_| free_while_waiting.push(lock.hold_within(Duration::ZERO).is_some()),
        )
        .expect("lands");
        assert_eq!(free_while_waiting, [true, true]);
        assert_eq!(outcome.decision, SaveDecision::Proceed);
        assert_eq!(std::fs::read(&target).expect("read"), bytes);
    }

    #[test]
    fn a_write_landed_while_a_rename_waits_is_read_before_the_next_attempt() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let target = dir.path().join("Plan.md");
        std::fs::write(&target, b"before\n").expect("seed");
        let lock = WriteLock::in_data_folder(dir.path());
        let bytes = b"after\n";
        let req = write_to(&target, bytes, &lock);
        let decided_on = req.last_known;
        let error = land_with(
            req,
            decided_on,
            jotra_core::hash::sha256_bytes(bytes),
            None,
            |prepared, target, attempt| {
                if attempt == 0 {
                    Err(PlaceFailure::InUse(prepared))
                } else {
                    prepared.try_place(target, attempt)
                }
            },
            |_| std::fs::write(&target, b"another program\n").expect("write"),
        )
        .expect_err("refused");
        assert!(
            matches!(error, StorageError::SourceChangedOnDisk { .. }),
            "{error}"
        );
        assert_eq!(std::fs::read(&target).expect("read"), b"another program\n");
    }

    /// Writes `bytes` to `target`, last changed at a time of one fine-grained
    /// stamp, and answers what a look at the file records.
    fn seed(target: &Path, bytes: &[u8]) -> DiskState {
        std::fs::write(target, bytes).expect("seed");
        std::fs::File::options()
            .write(true)
            .open(target)
            .expect("open")
            .set_modified(SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_700))
            .expect("set the time");
        read_disk_state(target).expect("read").expect("a file")
    }

    /// A save of `bytes` over `target`, last seen as `last_known`, and how often
    /// it read the file.
    fn save_over(
        target: &Path,
        bytes: &[u8],
        last_known: DiskState,
    ) -> (StorageResult<WriteOutcome>, usize) {
        TARGET_READS.set(0);
        let outcome = write_note_guarded(
            GuardedWrite {
                target,
                bytes,
                last_known: Some(last_known),
                on_disk: DiskRead::Fresh,
                dataless: None,
                origin: WriteOrigin::Editor,
                on_conflict: ConflictPolicy::RefuseOnly,
                history: None,
                lock: None,
            },
            None,
        );
        (outcome, TARGET_READS.get())
    }

    #[test]
    fn a_save_over_an_unchanged_file_reads_it_once() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let target = dir.path().join("Plan.md");
        let last_known = seed(&target, b"before\n");

        let (outcome, reads) = save_over(&target, b"after\n", last_known);

        let found = outcome.expect("lands").found.expect("a file");
        assert_eq!(found.hash, last_known.hash);
        assert_eq!(reads, 1);
        assert_eq!(std::fs::read(&target).expect("read"), b"after\n");
    }

    #[test]
    fn a_change_a_stat_cannot_see_still_stops_the_save() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let target = dir.path().join("Plan.md");
        let last_known = seed(&target, b"before\n");
        let theirs = seed(&target, b"theirs\n");
        assert_eq!(
            (theirs.size, theirs.mtime),
            (last_known.size, last_known.mtime)
        );

        let (outcome, _) = save_over(&target, b"after\n", last_known);

        let error = outcome.expect_err("refused");
        assert!(
            matches!(error, StorageError::SourceChangedOnDisk { .. }),
            "{error}"
        );
        assert_eq!(std::fs::read(&target).expect("read"), b"theirs\n");
    }
}
