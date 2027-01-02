use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::commands::first_run::name_files_left;
use crate::commands::note_index::{announce_indexed, announce_saved, index_copy};
use crate::commands::notes::{free_minted_stem, note_name};
use crate::commands::offload::{note_ticket, run_blocking, run_in_turn, ERR_COMMAND_STOPPED};
use crate::commands::pending_reindex::reindex_waited_for;
use crate::fts_scheduler::{PollOutcome, FTS_REINDEX_DEBOUNCE};
use crate::poison::recover_poison;
use crate::state::AppState;
use crate::watcher::open_files::OpenNotes;
use jotra_core::buffer::document::{BufferDocument, BufferStatus, ViewFeature};
use jotra_core::buffer::manager::BufferManager;
use jotra_core::events::bus::EventBus;
use jotra_core::notes::containment::lookup;
use jotra_core::notes::guard::{is_not_downloaded, DiskState};
use jotra_core::notes::line_ending::LineEnding;
use jotra_core::notes::links::name_key;
use jotra_core::notes::reload::{apply_choice, Action, ChangeChoice, Side};
use jotra_core::notes::{is_minted_stem, WriteOrigin};
use jotra_core::recovery::{journal_step, JournalStep, SaveLanding};
use jotra_core::serial::{Ticket, Turn};
use jotra_core::text_encoding::{decode_file_in, KnownEncoding, NotInEncoding, TextEncoding};
use jotra_core::watcher::pending::HoldAnswer;
use jotra_storage::buffer_store::{dataless_flags, BufferStore, NoteFileState, SourceWrite};
use jotra_storage::errors::StorageError;
use jotra_storage::guarded::{
    find_conflict_copy, keep_versions, write_conflict_copy, write_conflict_copy_bytes,
    write_note_guarded, ConflictPolicy, DiskRead, GuardedWrite, WriteCapture,
};
use jotra_storage::write_lock::WriteLock;
use serde::Serialize;
use tauri::{AppHandle, Manager, Runtime, State};

/// The one place a change from outside a write reaches the version store.
///
/// A reload is not a write, so it never reaches the facade's hook
/// (`jotra_storage::guarded::history_hook`), and neither does a conflict
/// resolution or a file another program overwrote while Jotra had it open.
/// Those are this seam, and between them the two are the whole set: nothing
/// captures inside the editor, inside a store, or at a third writer.
///
/// What this buys is the case Obsidian's file recovery does not cover
/// (spec 481): the text a note held before something else wrote over it is
/// kept, and it is kept before the tab takes the new one.
///
/// The merge window never applies here. It exists to collapse a run of Jotra's
/// own saves, each of which leaves its text in the file for the next one to
/// replace; every text this seam sees is one Jotra did not write and cannot
/// produce again, and two of them inside ten seconds is two programs writing,
/// not one person typing. There is no storm to collapse either: a text the
/// store already holds is deduped by its digest, so a tab reopened on a file
/// nothing touched costs nothing.
///
/// A note the notes folder does not hold is not versioned, and neither is a
/// row whose text is not the file's — a binary read back as a hex dump is not
/// a version of anything. A failure is logged and swallowed: a reload that
/// could not be recorded is still a reload.
pub(crate) fn keep_what_was_seen(state: &AppState, path: &Path, bytes: &[u8]) {
    let Some(note) = state.note_history.key_for(path) else {
        return;
    };
    let now = std::time::SystemTime::now();
    if let Err(e) = state.note_history.capture_replaced(&note, bytes, now) {
        tracing::warn!(
            note = %jotra_storage::paths::file_name_only(&path.to_string_lossy()),
            error = %e,
            "this version of the note could not be kept"
        );
    }
}

/// Code a save carries when the file changed under Jotra and the write was
/// stopped.
///
/// The frontend reads the code and writes its own sentence, so no wording a
/// person sees is load-bearing across the boundary and the message after the
/// code stays free to say whatever a log needs
/// (`ERR_UNAUTHORIZED_PATH` in [`crate::commands::file`] is the same shape).
pub const ERR_FILE_CHANGED_ON_DISK: &str = "ERR_FILE_CHANGED_ON_DISK";

/// The code in its place when the text the save carried could not be set aside
/// beside the file either, so there is no copy to tell the person of.
pub const ERR_FILE_CHANGED_NO_COPY: &str = "ERR_FILE_CHANGED_NO_COPY";

/// Code a save carries when the file's bytes are not on this machine yet.
pub const ERR_FILE_NOT_DOWNLOADED: &str = "ERR_FILE_NOT_DOWNLOADED";

/// Code a save carries when the file is reachable under more than one name.
pub const ERR_HARD_LINKED: &str = "ERR_HARD_LINKED";

/// Code a save or a rename carries when the file itself is marked read-only.
pub const ERR_READ_ONLY_DESTINATION: &str = "ERR_READ_ONLY_DESTINATION";

/// Code a save carries when the folder holding the file would not take the
/// write.
///
/// Apart from [`ERR_READ_ONLY_DESTINATION`] because the file is fine and the
/// folder is not, and because a folder can be writable again a moment later,
/// which is what makes this one worth pressing again.
pub const ERR_FOLDER_NOT_WRITABLE: &str = "ERR_FOLDER_NOT_WRITABLE";

/// Code a save carries when the note's file was deleted and nothing carrying
/// its identity was found.
///
/// Writing would recreate a file the user threw away, and in a synced folder
/// it would put it back on every device. The text stays in the tab and the
/// person decides where it goes (spec W4).
pub const ERR_FILE_REMOVED_ON_DISK: &str = "ERR_FILE_REMOVED_ON_DISK";

/// Code a save carries when the note itself is not writable, which a
/// generated document and a binary file both are.
pub const ERR_NOTE_READ_ONLY: &str = "ERR_NOTE_READ_ONLY";

/// Code a save carries when the filesystem refused the write.
pub const ERR_PERMISSION_DENIED: &str = "ERR_PERMISSION_DENIED";

/// Code a save carries when another program is holding the file open, which
/// on Windows stops the rename a save ends with.
pub const ERR_FILE_IN_USE: &str = "ERR_FILE_IN_USE";

/// Code a save carries when the file, or the folder above it, is gone.
pub const ERR_FILE_MISSING: &str = "ERR_FILE_MISSING";

/// Code a save carries when the filesystem stopped answering, which is what a
/// disconnected network volume looks like.
pub const ERR_WRITE_TIMED_OUT: &str = "ERR_WRITE_TIMED_OUT";

/// Code a save carries when the disk has no room for the write.
pub const ERR_DISK_FULL: &str = "ERR_DISK_FULL";

/// Code a save carries when the write failed for a reason with no sentence of
/// its own.
///
/// The message after the code is the operating system's, so the editor renders
/// the code and never the message: `Os error 28` and a note's id are the two
/// things a person must not be handed instead of an explanation.
pub const ERR_WRITE_FAILED: &str = "ERR_WRITE_FAILED";

/// Code a save carries when the note's text holds characters its file's
/// encoding has no bytes for, so nothing was written (ADR-049).
///
/// Unlike the other codes, what follows it is read too: the encoding's name,
/// ` has no bytes for `, and the characters as code points separated by
/// spaces (`ERR_ENCODING_LOSSY: windows-1252 has no bytes for U+1F600
/// U+4E2D`). The editor names the characters from them
/// (`src/lib/save-error.ts`).
pub const ERR_ENCODING_LOSSY: &str = "ERR_ENCODING_LOSSY";

/// Renders a failed save for the frontend as a stable code the editor writes
/// its own sentence from, followed by the message a log wants.
///
/// Every arm carries a code. A failure with no code would reach the editor as
/// whatever the layer beneath happened to say, which is where an errno or a
/// note's id gets shown to a person.
pub fn save_failure_message(error: &StorageError) -> String {
    format!("{}: {error}", failure_code(error))
}

/// The stable code alone, for a caller that reports the failure as a code
/// rather than as a sentence.
///
/// A propagated rename names each file it could not rewrite, and the reason
/// has to be a code the editor writes its own sentence from: the message
/// [`save_failure_message`] appends is the operating system's, and `Os error
/// 28` is one of the two things a person must not be handed instead of an
/// explanation.
pub fn failure_code(error: &StorageError) -> &'static str {
    match error {
        StorageError::SourceChangedOnDisk { .. } => ERR_FILE_CHANGED_ON_DISK,
        StorageError::SourceNotDownloaded { .. } => ERR_FILE_NOT_DOWNLOADED,
        StorageError::HardLinkedDestination { .. } => ERR_HARD_LINKED,
        StorageError::DestinationReadOnly { .. } => ERR_READ_ONLY_DESTINATION,
        StorageError::DestinationFolderNotWritable { .. } => ERR_FOLDER_NOT_WRITABLE,
        StorageError::EncodingLossy { .. } => ERR_ENCODING_LOSSY,
        StorageError::Io(io) => io_failure_code(io.kind()),
        StorageError::AtomicWrite(atomic) => match atomic {
            jotra_storage::atomic::AtomicWriteError::HardLinked { .. } => ERR_HARD_LINKED,
            jotra_storage::atomic::AtomicWriteError::ReadOnly => ERR_READ_ONLY_DESTINATION,
            jotra_storage::atomic::AtomicWriteError::FolderNotWritable => ERR_FOLDER_NOT_WRITABLE,
            jotra_storage::atomic::AtomicWriteError::Io(io) => io_failure_code(io.kind()),
        },
        _ => ERR_WRITE_FAILED,
    }
}

/// The code for an `io::ErrorKind` a save can come back with.
///
/// Only kinds with something specific to tell the person get one of their own;
/// the rest share [`ERR_WRITE_FAILED`], whose sentence says what happened
/// without repeating the operating system's wording.
fn io_failure_code(kind: std::io::ErrorKind) -> &'static str {
    match kind {
        std::io::ErrorKind::PermissionDenied => ERR_PERMISSION_DENIED,
        std::io::ErrorKind::ResourceBusy => ERR_FILE_IN_USE,
        std::io::ErrorKind::NotFound => ERR_FILE_MISSING,
        std::io::ErrorKind::TimedOut => ERR_WRITE_TIMED_OUT,
        std::io::ErrorKind::StorageFull => ERR_DISK_FULL,
        _ => ERR_WRITE_FAILED,
    }
}

/// Code a read carries when the file's bytes are not UTF-8 text.
///
/// The read codes are the same contract as the save codes: the editor writes
/// its own sentence from the code, and the message after it is for logs.
pub const ERR_READ_NOT_UTF8: &str = "ERR_READ_NOT_UTF8";

/// Code a read carries when the file's bytes are not text in the encoding
/// other than UTF-8 that the note reads it in (ADR-049).
pub const ERR_READ_NOT_IN_ENCODING: &str = "ERR_READ_NOT_IN_ENCODING";

/// Code a read carries when the filesystem refused it.
pub const ERR_READ_PERMISSION_DENIED: &str = "ERR_READ_PERMISSION_DENIED";

/// Code a read carries when another program is holding the file, which on
/// Windows is a sharing lock that a second attempt can get past.
pub const ERR_READ_FILE_IN_USE: &str = "ERR_READ_FILE_IN_USE";

/// Code a read carries when the file, or the folder above it, is gone.
pub const ERR_READ_FILE_MISSING: &str = "ERR_READ_FILE_MISSING";

/// Code a read carries when the filesystem stopped answering, which is what a
/// disconnected network volume looks like.
pub const ERR_READ_TIMED_OUT: &str = "ERR_READ_TIMED_OUT";

/// Code a read carries when it failed for a reason with no sentence of its own.
pub const ERR_READ_FAILED: &str = "ERR_READ_FAILED";

/// Renders a failed read for the frontend as a stable code followed by the
/// message a log wants ([`save_failure_message`] is the same shape).
pub fn read_failure_message(error: &StorageError) -> String {
    format!("{}: {error}", read_failure_code(error))
}

/// The stable code for a failed read.
///
/// A file read in its encoding that is not text in it carries the code for
/// that (ADR-049): UTF-8's own, or the one for every other encoding.
/// `InvalidData` is what a reader that wanted UTF-8 reports for bytes that
/// are not. A file past the size
/// Jotra opens carries the code an open of it answers with
/// ([`jotra_core::file_ops::ERR_OPEN_TOO_LARGE`]); the size the editor states
/// is on the row, which [`read_buffer_content_inner`] records.
pub fn read_failure_code(error: &StorageError) -> &'static str {
    match error {
        StorageError::NotInEncoding { encoding } if encoding.name() == "UTF-8" => ERR_READ_NOT_UTF8,
        StorageError::NotInEncoding { .. } => ERR_READ_NOT_IN_ENCODING,
        StorageError::Io(io) => io_read_failure_code(io.kind()),
        StorageError::FileTooLarge { .. } => jotra_core::file_ops::ERR_OPEN_TOO_LARGE,
        _ => ERR_READ_FAILED,
    }
}

/// The stable code for a read the filesystem failed, by the kind of failure.
///
/// Shared by the editor's read and the open's: both read the same file, so a
/// person is told the same thing about it from either.
pub fn io_read_failure_code(kind: std::io::ErrorKind) -> &'static str {
    match kind {
        std::io::ErrorKind::InvalidData => ERR_READ_NOT_UTF8,
        std::io::ErrorKind::PermissionDenied => ERR_READ_PERMISSION_DENIED,
        std::io::ErrorKind::ResourceBusy => ERR_READ_FILE_IN_USE,
        std::io::ErrorKind::NotFound => ERR_READ_FILE_MISSING,
        std::io::ErrorKind::TimedOut => ERR_READ_TIMED_OUT,
        _ => ERR_READ_FAILED,
    }
}

/// Outcome of resolving a new-note request: either an existing note that has
/// not reached a file to reuse, or a freshly minted (not yet persisted) one.
pub enum CreateDecision {
    /// Reuse this already-persisted note; no new row, no `updated_at` bump,
    /// no event is emitted.
    Reuse(BufferDocument),
    /// This note was just minted and must be persisted by the caller.
    Create(BufferDocument),
}

/// Decides whether a new-note request reuses an existing note that never
/// reached a file, or mints a new one.
///
/// An untitled request reuses the first active note with no file if one
/// exists, so pressing "new tab" repeatedly does not pile rows up. An explicit
/// title always mints. Callers must flush any pending autosave first: that
/// save is what attaches the file, so an unflushed keystroke leaves the row
/// looking reusable.
///
/// An untitled note is called what its file will be, a minted name no file of
/// the notes folder has on its row and no other tab shows
/// ([`free_minted_stem`]). The dated name is Today's File's alone (ADR-041 §2).
pub fn decide_create_buffer(
    store: &BufferStore,
    mgr: &mut BufferManager,
    title: Option<String>,
) -> Result<CreateDecision, String> {
    if title.is_none() {
        if let Some(existing) = store
            .find_empty_scratch_active()
            .map_err(|e| e.to_string())?
        {
            return Ok(CreateDecision::Reuse(existing));
        }
    }
    let title = match title {
        Some(title) => title,
        None => {
            let in_use = match store.notes_root() {
                Some(folder) => store.file_names_in(folder).map_err(|e| e.to_string())?,
                None => HashSet::new(),
            };
            free_minted_stem(store, in_use)?
        }
    };
    let doc = mgr.create_buffer(Some(title)).map_err(|e| e.to_string())?;
    Ok(CreateDecision::Create(doc))
}

#[tauri::command]
pub fn create_buffer(
    state: State<'_, AppState>,
    title: Option<String>,
) -> Result<BufferDocument, String> {
    let mut mgr = BufferManager::new().with_event_bus(state.event_bus.clone());
    let store = state.lock_store();
    match decide_create_buffer(&store, &mut mgr, title)? {
        CreateDecision::Reuse(doc) => Ok(doc),
        CreateDecision::Create(doc) => {
            // Nothing is written to disk here. A new note reaches a file on
            // its first keystroke and not before (ADR-028 §2), so pressing
            // Cmd+T and changing your mind leaves the notes folder as it was.
            store.insert(&doc).map_err(|e| e.to_string())?;
            Ok(doc)
        }
    }
}

#[tauri::command]
pub fn get_buffer(state: State<'_, AppState>, id: String) -> Result<BufferDocument, String> {
    let store = state.lock_store();
    store.get(&id).map_err(|e| e.to_string())
}

/// Writes `content` for note `id` into the file it lives in, giving it one
/// first when it has none.
///
/// The destination is decided here rather than by the caller: autosave, the
/// flush on closing a tab, and the flush on quitting all arrive through the
/// one IPC command, and every note has to reach its file through every one of
/// them. The frontend never names a path — the row in the database does.
///
/// A note with nothing in it and no file yet writes nothing: a new tab the
/// user opened and has not typed into is not a note, and minting a file for
/// it would fill the folder with blank days.
///
/// Writes and stamps immediately; the FTS reindex is deferred off the
/// keystroke loop (ADR-020). The bytes on disk are durable on return; only
/// search freshness lags, bounded by the idle window and the shutdown flush.
///
/// A write that would land over a change Jotra never read is stopped and the
/// text it was carrying is written beside the note instead
/// ([`jotra_storage::buffer_store::BufferStore::write_source_guarded`]). What
/// it compares against is this process's record for the tab, so a note whose
/// tab was closed and reopened is measured against its file rather than
/// against a record of what the file used to hold. Such a failure comes back
/// under a stable code ([`save_failure_message`]).
///
/// Returns what the file holds once the write has landed, so the tab can stop
/// reading dirty without going back to disk for the answer. A note with
/// nothing in it and no file yet wrote nothing and has no state to report.
///
/// A save that does not land leaves its text in the unsaved-text journal
/// before it returns, and one that lands clears the tab's entry
/// ([`keep_unsaved_text`], ADR-044).
///
/// Waits its turn in the note's queue ([`AppState::buffer_writes`]), so a save
/// never runs beside another write of the same note.
pub fn save_buffer_content_inner(
    state: &AppState,
    id: &str,
    content: &str,
) -> Result<Option<String>, String> {
    let handovers = state.lock_store().handovers(id);
    let turn = state.buffer_writes.turn(id);
    let asked = TabWrite {
        turn: &turn,
        handovers: Some(handovers),
    };
    write_note_source(state, asked, content, RemovedFile::Refuse)
}

/// [`save_buffer_content_inner`] for a caller already holding the note's turn.
pub fn save_in_turn(
    state: &AppState,
    turn: &Turn,
    content: &str,
) -> Result<Option<String>, String> {
    let asked = TabWrite::asked_now(state, turn);
    write_note_source(state, asked, content, RemovedFile::Refuse)
}

/// [`save_in_turn`] for text that did not come from the tab, which a card of the
/// chat puts in its file: text the tab holds unsaved stays in the journal.
pub(crate) fn write_through_tab(
    state: &AppState,
    turn: &Turn,
    content: &str,
) -> Result<Option<String>, String> {
    let asked = TabWrite {
        turn,
        handovers: None,
    };
    write_note_source(state, asked, content, RemovedFile::Refuse)
}

/// One write through a note's tab, made in the note's turn.
#[derive(Clone, Copy)]
struct TabWrite<'a> {
    turn: &'a Turn,
    /// How often the editor had handed over or dropped the tab's text when the
    /// write was asked for ([`BufferStore::handovers`]). Read before the turn
    /// is waited for: text handed over while the write waits, or while its
    /// file takes its time, is newer than the text it carries. `None` for a
    /// write of text that is not the tab's ([`write_through_tab`]).
    handovers: Option<u64>,
}

impl<'a> TabWrite<'a> {
    /// A write asked for by whoever holds `turn`.
    fn asked_now(state: &AppState, turn: &'a Turn) -> Self {
        Self {
            turn,
            handovers: Some(state.lock_store().handovers(turn.key())),
        }
    }

    /// The note it writes.
    fn id(&self) -> &'a str {
        self.turn.key()
    }
}

/// [`run_in_turn`] for a write of a tab's text, counted as asked for when its
/// work reaches the pool and not when its turn comes ([`TabWrite`]).
async fn run_write_in_turn<R, T, F>(app: AppHandle<R>, ticket: Ticket, work: F) -> Result<T, String>
where
    R: Runtime,
    T: Send + 'static,
    F: FnOnce(&AppState, TabWrite<'_>) -> Result<T, String> + Send + 'static,
{
    run_blocking(app, ERR_WRITE_FAILED, move |state| {
        let handovers = state.lock_store().handovers(ticket.key());
        let turn = ticket.wait();
        let asked = TabWrite {
            turn: &turn,
            handovers: Some(handovers),
        };
        work(state, asked)
    })
    .await
}

/// Writes `content` for note `id` in UTF-8, whatever encoding its file is in,
/// and records UTF-8 as the encoding its saves and reads use from then on
/// (ADR-049).
///
/// The way out of a save the file's own encoding refuses
/// (`ERR_ENCODING_LOSSY`), since UTF-8 has bytes for every character. The
/// encoding moves only once the write has landed, so a write the guard stops
/// leaves the note reading its file as it did. Everything else is
/// [`save_buffer_content_inner`]'s: the turn, the guard and the journal.
pub fn save_buffer_as_utf8_inner(
    state: &AppState,
    id: &str,
    content: &str,
) -> Result<Option<String>, String> {
    let handovers = state.lock_store().handovers(id);
    let turn = state.buffer_writes.turn(id);
    let asked = TabWrite {
        turn: &turn,
        handovers: Some(handovers),
    };
    save_as_utf8_in_turn(state, asked, content)
}

fn save_as_utf8_in_turn(
    state: &AppState,
    asked: TabWrite<'_>,
    content: &str,
) -> Result<Option<String>, String> {
    write_note_source_in(
        state,
        asked,
        content,
        RemovedFile::Refuse,
        Some(TextEncoding::utf8()),
    )
}

/// What a write does about a note whose file was deleted outside Jotra.
///
/// A keystroke must not recreate it and an explicit request to put it back
/// must not be refused. Both are the same write with opposite answers to that
/// one question, so they are one function and this is the difference between
/// them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RemovedFile {
    /// Refuse under `ERR_FILE_REMOVED_ON_DISK` (spec W4).
    Refuse,
    /// Write the file back at the path the note names.
    WriteBack,
}

/// Why a write did not land, before it is rendered for the frontend.
struct SaveRefused {
    /// What became of the text the write carried, which decides what the
    /// journal does ([`keep_unsaved_text`]).
    landing: SaveLanding,
    /// The coded message the frontend reads.
    message: String,
    /// The path the write minted for the note's first file, which the journal
    /// step takes back when nothing was made at it ([`keep_unsaved_text`]).
    minted: Option<String>,
}

impl SaveRefused {
    /// A refusal that left the text with the editor alone.
    fn not_landed(message: String) -> Self {
        Self {
            landing: SaveLanding::NotLanded,
            message,
            minted: None,
        }
    }

    /// A refusal from the store, which knows whether the text went beside the
    /// note ([`StorageError::save_landing`]).
    fn storage(error: &StorageError) -> Self {
        let has_no_copy = matches!(
            error,
            StorageError::SourceChangedOnDisk {
                conflict_copy: None,
                ..
            }
        );
        Self {
            landing: error.save_landing(),
            message: match has_no_copy {
                true => format!("{ERR_FILE_CHANGED_NO_COPY}: {error}"),
                false => save_failure_message(error),
            },
            minted: None,
        }
    }

    /// This refusal, from a write that minted `path` for the note's first
    /// file.
    fn with_minted(self, path: String) -> Self {
        Self {
            minted: Some(path),
            ..self
        }
    }
}

/// The write every save lands through, with the removed-file question left to
/// the caller.
fn write_note_source(
    state: &AppState,
    asked: TabWrite<'_>,
    content: &str,
    removed: RemovedFile,
) -> Result<Option<String>, String> {
    write_note_source_in(state, asked, content, removed, None)
}

/// [`write_note_source`] in `encoding` rather than the row's, which the row
/// takes once the write lands. `None` is the row's own.
fn write_note_source_in(
    state: &AppState,
    asked: TabWrite<'_>,
    content: &str,
    removed: RemovedFile,
    encoding: Option<TextEncoding>,
) -> Result<Option<String>, String> {
    let mut set_aside = Vec::new();
    let written =
        write_note_source_unannounced(state, asked, content, removed, encoding, &mut set_aside);
    announce_indexed(&state.event_bus, set_aside);
    written.map_err(|refused| refused.message)
}

/// [`write_note_source`], leaving the announcement to the caller.
///
/// A write the guard stops sets the text aside in a copy, which is indexed
/// here and added to `set_aside` rather than announced, so a caller that wrote
/// more than this note announces all of it as one event (ADR-036 section 4).
///
/// Every way out of it reaches the journal, which is why the write itself is
/// one function and this the only caller: a refusal that returned early and
/// skipped the journal would be text a crash could lose.
///
/// A refusal comes back saying what became of the text, so a caller that
/// journals its own outcome as well (`Keep mine`, [`answer_external_change`])
/// records what this write did with it.
fn write_note_source_unannounced(
    state: &AppState,
    asked: TabWrite<'_>,
    content: &str,
    removed: RemovedFile,
    encoding: Option<TextEncoding>,
    set_aside: &mut Vec<String>,
) -> Result<Option<String>, SaveRefused> {
    let written = land_note_source(state, asked.id(), content, removed, encoding, set_aside);
    let (landing, minted) = match &written {
        Ok(_) => (SaveLanding::Landed, None),
        Err(refused) => (refused.landing, refused.minted.as_deref()),
    };
    keep_unsaved_text(state, asked, content, landing, minted);
    written
}

/// Records or clears the unsaved-text journal entry of note `id`'s tab, as the
/// outcome of a write that carried `content` decides
/// ([`jotra_core::recovery::journal_step`], ADR-044).
///
/// Runs after the write has let go of the store, and a journal that cannot be
/// written is a line in the log rather than a second error for the frontend:
/// the write's own answer is the one the tab acts on, and the editor still
/// holds the text and hands it over itself until the journal takes it.
///
/// Only the tab's own entry is touched. Text an earlier tab of the note handed
/// over, or a launch could not write, was released when the note's tab
/// stopped being that tab, and no save of this one carries it (ADR-044 §3).
/// Within the tab a write can outlast the editor's patience: a close, a quit
/// or a bar hands newer text over while an older write is still on its way to
/// the file, or the person drops the text. `asked` says what the editor had
/// done when the write was asked for ([`BufferStore::handovers`]). When it has
/// done more since, the entry is not this write's to replace, and it is this
/// write's to clear only when it holds the very text that landed.
///
/// `minted` is the path a refused write minted for the note's first file. It
/// comes off the row in the hold that leaves the text with the journal. A path
/// on a row says the note has a file, and a relaunch reads a path with nothing
/// at it as a file somebody deleted: the text would come back to its tab as
/// deleted and no file would be made (ADR-044 §4). Without the path the note is
/// one that never had a file, which the relaunch gives one, and the next save
/// mints again. The journal entry is what keeps such a note from being reused
/// for a new tab or reclaimed at the launch, so a text that could not be
/// recorded leaves the path where it is. So does something at the path, which
/// is looked for before the store is taken. The tab stops following a path
/// that is taken back.
///
/// Text written beside the note is remembered, so a handover of the same text
/// later in the session does not journal a second copy of it
/// ([`record_unsaved_notes_inner`]).
fn keep_unsaved_text(
    state: &AppState,
    asked: TabWrite<'_>,
    content: &str,
    landing: SaveLanding,
    minted: Option<&str>,
) {
    let step = journal_step(landing);
    if step == JournalStep::Leave {
        return;
    }
    let id = asked.id();
    let unmade = minted.filter(|path| lookup::symlink_metadata(Path::new(path)).is_err());
    let settled = {
        let mut store = state.lock_store();
        if landing == SaveLanding::WrittenBeside {
            store.remember_text_written_beside(id, content);
        }
        let is_newest = asked.handovers == Some(store.handovers(id));
        let left_with_the_journal = match step {
            JournalStep::Record if is_newest => {
                store.record_unsaved_text(id, content, chrono::Utc::now())
            }
            JournalStep::Record => Ok(true),
            JournalStep::Clear => store
                .clear_unsaved_text_holding(id, content)
                .and_then(|_| match is_newest {
                    true => store.clear_unsaved_text(id),
                    false => Ok(false),
                })
                .map(|_| false),
            JournalStep::Leave => Ok(false),
        };
        left_with_the_journal.and_then(|is_left| match unmade {
            Some(path) if is_left => store.detach_source_path(id, path),
            _ => Ok(false),
        })
    };
    match settled {
        Ok(true) => {
            forget_source(state, id);
            if let Some(path) = unmade {
                revoke_minted(state, path);
            }
        }
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(buffer_id = %id, error = %e, "the unsaved-text journal could not be updated");
        }
    }
}

/// Takes `path`, which a write named for note `id` and did not get, back off
/// its row, whatever is at it.
fn give_back_path(state: &AppState, id: &str, path: &str) {
    let given_back = state.lock_store().detach_source_path(id, path);
    match given_back {
        Ok(true) => forget_source(state, id),
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(buffer_id = %id, error = %e, "a path could not be taken back off its row");
        }
    }
}

/// Ends what is known of a file note `id` no longer has.
fn forget_source(state: &AppState, id: &str) {
    state.stop_following_note(id);
    state.forget_source_record(id);
}

/// Takes back the permission to write `path` that came with it
/// ([`attach_new_note_file`]), once the note it was minted for has given it
/// back.
fn revoke_minted(state: &AppState, path: &str) {
    let taken = state
        .authorized_paths
        .revoke_blessed_sources(&[path.to_string()]);
    bless_what_is_open(state, taken);
}

/// How many names a new file tries when other programs keep taking the one it
/// chose.
pub(crate) const FIRST_FILE_ATTEMPTS: usize = 16;

/// [`write_note_source_unannounced`]'s write, answering with what became of the
/// text when it did not land.
fn land_note_source(
    state: &AppState,
    id: &str,
    content: &str,
    removed: RemovedFile,
    encoding: Option<TextEncoding>,
    set_aside: &mut Vec<String>,
) -> Result<Option<String>, SaveRefused> {
    wait_out_a_held_removal(state, id, removed).map_err(SaveRefused::not_landed)?;
    follow_renamed_folder(state, id);
    // Read before the store lock, and unconditionally: the config lock is
    // never taken under a held store lock, and finding out whether this write
    // needs the format at all takes the store lock first.
    let default_extension = state.default_extension();
    let stamp = ignore_stamper(state);
    // The names another program's file took between the listing of the folder
    // and the write, which a folder that cannot be listed does not show either.
    let mut lost = HashSet::new();
    let (planned, read, landed) = loop {
        let Some(planned) = plan_note_write(
            state,
            id,
            content,
            removed,
            encoding,
            default_extension,
            &lost,
        )?
        else {
            return Ok(None);
        };
        // The file is written without the store (ADR-047). The note's turn is
        // what keeps every other write and recorded read of it out until the
        // record below describes what landed.
        let read = state.disk_state(id);
        let landed = planned.write.land(read, Some(&stamp));
        if planned.minted && landed.as_ref().is_err_and(is_name_taken) {
            give_back_path(state, id, &planned.source_path);
            revoke_minted(state, &planned.source_path);
            if lost.len() == FIRST_FILE_ATTEMPTS {
                return Err(SaveRefused::not_landed(format!(
                    "{ERR_WRITE_FAILED}: every name tried for the file was taken"
                )));
            }
            let name = Path::new(&planned.source_path).file_name();
            lost.extend(name.map(|name| name.to_string_lossy().into_owned()));
            continue;
        }
        break (planned, read, landed);
    };
    let PlannedNoteWrite {
        write,
        source_path,
        minted,
    } = planned;
    let carry_minted = |refused: SaveRefused| {
        if minted {
            refused.with_minted(source_path.clone())
        } else {
            refused
        }
    };
    let outcome = match landed {
        Ok(outcome) => outcome,
        Err(error) => {
            if let StorageError::SourceChangedOnDisk { conflict_copy, .. } = &error {
                // The refusal tells the tab its file changed, so it has to
                // hear as well when that change is taken back.
                if let Some(read) = read {
                    state.file_tracking().told.record(id, read.hash, None);
                }
                if let Some(copy) = conflict_copy {
                    set_aside.extend(index_copy(state, Path::new(copy)));
                }
            }
            return Err(carry_minted(SaveRefused::storage(&error)));
        }
    };
    let known = KnownEncoding::of(write.bytes(), outcome.disk_state.hash, write.encoding());
    // The tab is called what its file is, and the dedupe may have added to the
    // title the file was minted from.
    let first_name = minted.then(|| note_name(Path::new(&source_path)));
    // The record and the opt-in move under one hold of the store, which a
    // render's scripts check takes too: it never sees the new bytes recorded
    // beside an opt-in that has not followed them yet.
    let settled = {
        let store = state.lock_store();
        let settled = store
            .settle_source_write(id, &outcome)
            .and_then(|()| match encoding {
                Some(encoding) => store.set_encoding(id, Some(encoding)),
                None => Ok(()),
            })
            .and_then(|()| match &first_name {
                Some(name) => store.rename(id, name),
                None => Ok(()),
            });
        store.remember_known_encoding(id, known);
        state.set_disk_state(id, outcome.disk_state);
        settled
    };
    // Every save writes a temporary file and renames it over the note, so the
    // file behind this tab is a new file now. A record taken before the save
    // names one nothing carries any more, and the first delete after it would
    // read a move as a delete.
    state.refresh_source_identity(id, Path::new(&source_path));
    state.file_tracking().told.forget(id);
    settled.map_err(|error| carry_minted(SaveRefused::storage(&error)))?;
    // A name nobody typed is one the file's own first line may replace, once.
    if minted && is_minted_stem(&write.doc().title) {
        state.retitle_watch.watch(Path::new(&source_path));
    }
    // The digest the editor compares its document against, not the guard's
    // raw one: the bytes just written are the document, so this is the answer
    // that makes the tab read clean.
    Ok(Some(jotra_core::hash::comparison_digest_hex(
        content.as_bytes(),
    )))
}

/// Whether a first save failed because something is at the path it named.
fn is_name_taken(error: &StorageError) -> bool {
    matches!(
        error,
        StorageError::SourceChangedOnDisk { .. } | StorageError::SourceNotDownloaded { .. }
    )
}

/// A write of a note's text, planned from its row: what to write, where, and
/// whether that file was minted for it.
struct PlannedNoteWrite<'a> {
    write: SourceWrite<'a>,
    source_path: String,
    minted: bool,
}

/// Everything [`land_note_source`] needs the store for before the file is
/// written: the row's checks, the first file a note with none is given, and
/// the bytes the file will hold.
///
/// The write gate asks the disk where the path leads, so it is asked with the
/// store let go (ADR-047): the row in one hold, its path outside, and the plan
/// in a second hold that still finds the row on that path. A note whose file
/// moved in between starts over on the path it has now.
///
/// `lost` holds the names a first file may not take beside those its folder
/// lists. `None` for a note with no file and no text, which has nothing to
/// write.
fn plan_note_write<'a>(
    state: &AppState,
    id: &str,
    content: &'a str,
    removed: RemovedFile,
    encoding: Option<TextEncoding>,
    default_extension: jotra_core::config::FileExtension,
    lost: &HashSet<String>,
) -> Result<Option<PlannedNoteWrite<'a>>, SaveRefused> {
    let mut first_file = None;
    loop {
        let row = state.lock_store().get(id);
        let doc = row.map_err(|e| SaveRefused::not_landed(e.to_string()))?;
        if doc.read_only {
            return Err(SaveRefused {
                landing: SaveLanding::ReadOnlyNote,
                message: format!("{ERR_NOTE_READ_ONLY}: file {id} is read-only"),
                minted: None,
            });
        }
        let source_path = match doc.source_path.clone() {
            Some(path) => path,
            None if content.is_empty() => return Ok(None),
            None => {
                let path = attach_new_note_file(state, &doc, default_extension, lost)
                    .map_err(SaveRefused::not_landed)?;
                first_file = Some(path.clone());
                path
            }
        };
        let minted = first_file.as_deref() == Some(source_path.as_str());
        let carry_minted = |refused: SaveRefused| {
            if minted {
                refused.with_minted(source_path.clone())
            } else {
                refused
            }
        };
        crate::commands::file::authorize_source_write(state, &source_path)
            .map_err(|message| carry_minted(SaveRefused::not_landed(message)))?;
        // A file the user deleted is not recreated by the next keystroke. The
        // write gate cannot answer this on its own: a path that is not there
        // resolves and passes, which is what lets a new note be minted and is
        // right everywhere except here (spec W4).
        if removed == RemovedFile::Refuse && state.is_removed_on_disk(id) {
            return Err(carry_minted(SaveRefused::not_landed(format!(
                "{ERR_FILE_REMOVED_ON_DISK}: file {id} is on disk nowhere any more"
            ))));
        }

        let store = state.lock_store();
        let write = match encoding {
            Some(encoding) => store.plan_source_write_in(id, content, encoding),
            None => store.plan_source_write(id, content),
        }
        .map_err(|error| carry_minted(SaveRefused::storage(&error)))?;
        if write.doc().source_path.as_deref() != Some(source_path.as_str()) {
            continue;
        }
        let write = match minted {
            true => write.into_new_file(),
            false => write,
        };
        return Ok(Some(PlannedNoteWrite {
            write,
            source_path,
            minted,
        }));
    }
}

/// Waits out a removal a watcher is still holding for this note.
///
/// A hold is the window in which nothing knows yet whether the note still has
/// a file: its path has gone empty, and the delivery that would carry the
/// other half of a rename may not have arrived. The record is left saying what
/// it said before for exactly that window, so there is nothing in it for a
/// write to trip over, and a write that lands in it recreates a file the
/// person deleted or leaves a second one behind a rename the tab never hears
/// about (ADR-033 §14).
///
/// So the write waits, and the answer decides: a move has already moved the
/// row, so the destination read after this is the new path; a removal has
/// already marked the note, so the refusal is word for word the one a save
/// after any announcement gets. A file back at its own path answers too, and
/// the write lands where it always would have.
///
/// [`RemovedFile::WriteBack`] waits the same and is refused by nothing: it is
/// the explicit request to put the file back, and an answer that arrives while
/// it waits is what tells it where to put it.
///
/// Before the store lock, and holding nothing itself: answering a hold moves
/// the note's row, which needs that same lock.
///
/// The wait is bounded by the hold's own deadline, so a watcher that stopped
/// while holding one costs a write that window and no more.
fn wait_out_a_held_removal(state: &AppState, id: &str, removed: RemovedFile) -> Result<(), String> {
    match state.removal_holds.wait_for_answer(id) {
        Some(HoldAnswer::Removed) if removed == RemovedFile::Refuse => Err(format!(
            "{ERR_FILE_REMOVED_ON_DISK}: file {id} is on disk nowhere any more"
        )),
        _ => Ok(()),
    }
}

/// Finds note `id`'s file again when the folder it was in was renamed and no
/// watcher said so, and tells its tab where it is now
/// ([`crate::watcher::open_files::follow_renamed_folder`]).
///
/// Asked before the row is read for the path of anything done to the file, and
/// with the store let go, which moving the row needs. It costs the row and a
/// stat of the folder while the folder is there.
fn follow_renamed_folder(state: &AppState, id: &str) {
    let row = state.lock_store().get(id);
    let Some(path) = row.ok().and_then(|doc| doc.source_path) else {
        return;
    };
    let moved = crate::watcher::open_files::follow_renamed_folder(
        &state.file_tracking(),
        id,
        Path::new(&path),
    );
    if let Some(event) = moved {
        state.event_bus.emit(event);
    }
}

/// The hook the store calls immediately before each of its writes, which
/// stamps the file in the watcher's ignore set.
///
/// One key for the one file a write touches: that file's canonical path under
/// the source namespace. A save used to stamp the bare name as well, which is
/// a global key — a save of `a/index.md` suppressed a real change to
/// `b/index.md` for as long as the stamp lived, and collided with the config
/// watcher, which keyed on the bare `config.toml` (ADR-028 section 6).
///
/// The path is resolved as far as the filesystem knows it, so a file being
/// created is keyed by its canonical folder plus its name and the event that
/// creation produces still finds the stamp. Without a stamp the write comes
/// back as an external change: a config reload, or an arrival that reopens the
/// tab and pulls the window forward, on every keystroke.
///
/// It is handed to the store rather than run before the call because the store
/// writes more than the note: a save that cannot land writes the text it was
/// carrying beside the note, and that file lands in the same watched folder.
pub(crate) fn ignore_stamper(state: &AppState) -> impl Fn(&Path, &[u8]) + '_ {
    move |path: &Path, bytes: &[u8]| {
        let key = jotra_core::watcher::ignore::source_key(
            &crate::watcher::handler::ignore_key_path(path),
        );
        let mut ignore = recover_poison(
            state.watcher_ignore.lock(),
            "commands::buffer::ignore_stamper",
        );
        ignore.record(key, bytes, Instant::now());
    }
}

/// Takes back the mark [`ignore_stamper`] made for a write that did not land,
/// so the watcher reports the file a different writer put under that name.
pub(crate) fn ignore_unstamper(state: &AppState) -> impl Fn(&Path) + '_ {
    move |path: &Path| {
        let key = jotra_core::watcher::ignore::source_key(
            &crate::watcher::handler::ignore_key_path(path),
        );
        recover_poison(
            state.watcher_ignore.lock(),
            "commands::buffer::ignore_unstamper",
        )
        .remove(&key);
    }
}

/// Gives a note with no file the file the invariant requires: one named for
/// its title ([`jotra_core::notes::note_file_stem`]) in the configured format,
/// in the notes folder, deduped by counter.
///
/// The tab may write it from here on, as it may a file it opened. The folder
/// can stop being the notes folder before the file is made, and the gate lets
/// every file of that folder through only while it is.
///
/// The write then falls through to the ordinary path, so exactly one code
/// path writes a note's text.
///
/// The tab starts following the file here rather than in the caller: this is
/// the moment the note gets one, and a note that reached its file this way and
/// was never followed heard nothing about it for the rest of the session.
///
/// The folder is listed before the store is taken and the file is followed
/// after it is let go: both ask the disk. Within the hold the name is held
/// against every row's too, so two notes first saved at once take two names
/// ([`crate::notes::attach_note_file`]).
fn attach_new_note_file(
    state: &AppState,
    doc: &BufferDocument,
    default_extension: jotra_core::config::FileExtension,
    lost: &HashSet<String>,
) -> Result<String, String> {
    let notes_root = state.notes_root();
    let mut taken = crate::notes::taken_names(&notes_root);
    taken.extend(lost.iter().cloned());
    let path = crate::notes::attach_note_file(
        &state.lock_store(),
        &notes_root,
        taken,
        &doc.id,
        &doc.title,
        chrono::Utc::now(),
        default_extension,
    )?;
    state.authorized_paths.record_blessed_source(path.clone());
    state.follow_note_path(&doc.id, Path::new(&path));
    Ok(path)
}

/// The request header a raw-body save names its note in.
pub const NOTE_ID_HEADER: &str = "jotra-note-id";

/// Code a raw-body save carries when the request is not a note's text: no
/// note named, a body that is not bytes, or bytes that are not UTF-8.
pub const ERR_SAVE_BODY: &str = "ERR_SAVE_BODY";

/// Why a raw-body save's request could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SaveBodyError {
    /// The request names no note in [`NOTE_ID_HEADER`].
    #[error("{}: the save names no file", ERR_SAVE_BODY)]
    NoNote,
    /// The body is neither raw bytes nor a JSON array of bytes.
    #[error("{}: the body is not the file's bytes", ERR_SAVE_BODY)]
    NotBytes,
    /// The bytes are not UTF-8 text.
    #[error("{}: the text is not UTF-8", ERR_SAVE_BODY)]
    NotUtf8,
}

/// The note a raw-body save names.
pub fn note_id_of(headers: &tauri::http::HeaderMap) -> Result<String, SaveBodyError> {
    headers
        .get(NOTE_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or(SaveBodyError::NoNote)
}

/// The bytes of a raw-body save.
///
/// A webview that fell back from the IPC protocol to `postMessage` sends them
/// as a JSON array of numbers, which is read as the same bytes.
pub fn body_bytes(body: &tauri::ipc::InvokeBody) -> Result<Vec<u8>, SaveBodyError> {
    match body {
        tauri::ipc::InvokeBody::Raw(bytes) => Ok(bytes.clone()),
        tauri::ipc::InvokeBody::Json(serde_json::Value::Array(items)) => items
            .iter()
            .map(|item| item.as_u64().and_then(|n| u8::try_from(n).ok()))
            .collect::<Option<Vec<u8>>>()
            .ok_or(SaveBodyError::NotBytes),
        tauri::ipc::InvokeBody::Json(_) => Err(SaveBodyError::NotBytes),
    }
}

/// IPC: [`save_buffer_content_inner`], off the main thread and in the note's
/// queue (ADR-047).
///
/// The text is the request's raw body, as UTF-8, and the note is named in the
/// [`NOTE_ID_HEADER`] header, so the document is never written out as JSON on
/// one side and parsed on the other (EP-13). The bytes are copied off the
/// request on the async runtime and checked as UTF-8 on the blocking pool.
#[tauri::command]
pub async fn save_buffer_content<R: Runtime>(
    app: AppHandle<R>,
    request: tauri::ipc::Request<'_>,
) -> Result<Option<String>, String> {
    let id = note_id_of(request.headers()).map_err(|e| e.to_string())?;
    let ticket = note_ticket(&app, &id);
    let bytes = body_bytes(request.body()).map_err(|e| e.to_string())?;
    let reindex = app.clone();
    run_write_in_turn(app, ticket, move |state, asked| {
        let content = String::from_utf8(bytes).map_err(|_| SaveBodyError::NotUtf8.to_string())?;
        let disk_hash = write_note_source(state, asked, &content, RemovedFile::Refuse)?;
        schedule_reindex(&reindex, state, asked.id());
        Ok(disk_hash)
    })
    .await
}

/// IPC: [`save_buffer_as_utf8_inner`], sent the way [`save_buffer_content`]
/// is: the text as the raw body and the note in [`NOTE_ID_HEADER`].
#[tauri::command]
pub async fn save_buffer_as_utf8<R: Runtime>(
    app: AppHandle<R>,
    request: tauri::ipc::Request<'_>,
) -> Result<Option<String>, String> {
    let id = note_id_of(request.headers()).map_err(|e| e.to_string())?;
    let ticket = note_ticket(&app, &id);
    let bytes = body_bytes(request.body()).map_err(|e| e.to_string())?;
    let reindex = app.clone();
    run_write_in_turn(app, ticket, move |state, asked| {
        let content = String::from_utf8(bytes).map_err(|_| SaveBodyError::NotUtf8.to_string())?;
        let disk_hash = save_as_utf8_in_turn(state, asked, &content)?;
        schedule_reindex(&reindex, state, asked.id());
        Ok(disk_hash)
    })
    .await
}

/// Code a change-set save carries when the note's file no longer holds the
/// text the changes were made against, or holds none Jotra can read without
/// asking. The editor sends the whole text instead.
pub const ERR_CHANGES_STALE: &str = "ERR_CHANGES_STALE";

/// Code a change-set save carries when the changes do not fit the text they
/// name as their base, or do not produce the length the editor holds.
pub const ERR_CHANGES_INVALID: &str = "ERR_CHANGES_INVALID";

/// Why a change-set save wrote nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChangesRefused {
    /// The file is not the text the changes were made against.
    #[error(
        "{}: the file no longer holds the text the changes were made against",
        ERR_CHANGES_STALE
    )]
    Stale,
    /// The changes do not apply to that text.
    #[error("{code}: {0}", code = ERR_CHANGES_INVALID)]
    Invalid(String),
}

/// Saves note `id` as `changes` applied to the text its file holds, when that
/// text is the one whose comparison digest is `base`
/// ([`jotra_core::hash::comparison_digest_hex`]), the file's bytes are the ones
/// Jotra last read or wrote of it, and `length` is the length in UTF-16 code
/// units of the document the editor holds after them.
///
/// The editor's large tiers save this way (ADR-022): `base` is the digest
/// their last landed write answered with, or the one [`note_disk_state`]
/// answered their open with. The result goes where [`save_in_turn`] sends a
/// whole text, so it is encoded, given the file's line ending, guarded and
/// journaled exactly as one is.
///
/// Waits its turn in the note's queue, like every write of the note.
pub fn save_buffer_changes_inner(
    state: &AppState,
    id: &str,
    base: &str,
    changes: &jotra_core::buffer::change_set::ChangeSet,
    length: usize,
) -> Result<Option<String>, String> {
    let handovers = state.lock_store().handovers(id);
    let turn = state.buffer_writes.turn(id);
    let asked = TabWrite {
        turn: &turn,
        handovers: Some(handovers),
    };
    save_changes_in_turn(state, asked, base, changes, length)
}

fn save_changes_in_turn(
    state: &AppState,
    asked: TabWrite<'_>,
    base: &str,
    changes: &jotra_core::buffer::change_set::ChangeSet,
    length: usize,
) -> Result<Option<String>, String> {
    let text = base_text_of_file(state, asked.id(), base).map_err(|e| e.to_string())?;
    if changes.result_length() != length {
        return Err(ChangesRefused::Invalid(format!(
            "the changes produce {} code units and the editor holds {length}",
            changes.result_length()
        ))
        .to_string());
    }
    let content = changes
        .apply(&text)
        .map_err(|e| ChangesRefused::Invalid(e.to_string()).to_string())?;
    drop(text);
    write_note_source(state, asked, &content, RemovedFile::Refuse)
}

/// The text the editor would hold for note `id`'s file as it stands, decoded
/// in the note's encoding with its line breaks as `\n`, when that text is the
/// one whose comparison digest is `base` and the file's bytes are the ones
/// Jotra last read or wrote of it.
///
/// The digest alone is not enough. The open's digest comes from a read of its
/// own, after the read the tab's text came from, so a file another program
/// changed in between matches it: the changes would be applied to that
/// program's text, and the guard would set the mix aside as the editor's.
/// The write guard's record names the bytes the tab's text came from.
///
/// Read without the store. A note with no file, a read-only one, a file whose
/// bytes are not on this machine, a file that cannot be read and a file Jotra
/// holds no record of all answer [`ChangesRefused::Stale`]: the whole-text
/// save that follows is the one that says what is wrong with them.
fn base_text_of_file(state: &AppState, id: &str, base: &str) -> Result<String, ChangesRefused> {
    let doc = state
        .lock_store()
        .get(id)
        .map_err(|_| ChangesRefused::Stale)?;
    let Some(path) = doc.source_path.as_deref() else {
        return Err(ChangesRefused::Stale);
    };
    if doc.read_only || is_not_downloaded(dataless_flags(Path::new(path))) {
        return Err(ChangesRefused::Stale);
    }
    let read =
        jotra_storage::buffer_store::read_doc_text(&doc).map_err(|_| ChangesRefused::Stale)?;
    let bytes = read.bytes().ok_or(ChangesRefused::Stale)?;
    let sha256 = jotra_core::hash::sha256_bytes(bytes);
    if state.disk_state(id).map(|known| known.hash) != Some(sha256) {
        return Err(ChangesRefused::Stale);
    }
    let encoding = doc.encoding.unwrap_or_else(TextEncoding::utf8);
    if encoding.comparison_digest_hex_of_hashed(bytes, sha256) != base {
        return Err(ChangesRefused::Stale);
    }
    let text = read.text;
    Ok(
        match jotra_core::hash::normalise_line_endings(text.as_bytes()) {
            Cow::Borrowed(_) => text,
            Cow::Owned(bytes) => String::from_utf8(bytes).map_err(|_| ChangesRefused::Stale)?,
        },
    )
}

/// IPC: [`save_buffer_changes_inner`], off the main thread and in the note's
/// queue (ADR-047).
#[tauri::command]
pub async fn save_buffer_changes<R: Runtime>(
    app: AppHandle<R>,
    id: String,
    base: String,
    changes: jotra_core::buffer::change_set::ChangeSet,
    length: usize,
) -> Result<Option<String>, String> {
    let ticket = note_ticket(&app, &id);
    let reindex = app.clone();
    run_write_in_turn(app, ticket, move |state, asked| {
        let disk_hash = save_changes_in_turn(state, asked, &base, &changes, length)?;
        schedule_reindex(&reindex, state, asked.id());
        Ok(disk_hash)
    })
    .await
}

/// Schedules the deferred reindex of note `id` after a write, unless the
/// index takes nothing from its file: a file over the normal tier, a read-only
/// one, or one outside the notes folder is never read for it (EP-15).
fn schedule_reindex<R: Runtime>(app: &AppHandle<R>, state: &AppState, id: &str) {
    let target = state.lock_store().reindex_target(id);
    let Some(path) = target.ok().flatten().and_then(|doc| doc.source_path) else {
        return;
    };
    if state.note_to_index(Path::new(&path)).is_none() {
        return;
    }
    if let Some(generation) = state.fts_scheduler.on_edit(id) {
        spawn_deferred_reindex(app.clone(), id.to_string(), generation);
    }
}

/// Writes a note whose file was deleted outside Jotra back to the path it
/// names.
///
/// [`save_buffer_content_inner`] refuses that write, and has to: the tab's
/// text is the last copy of the note (ADR-028 §1), so every keystroke would
/// otherwise put back a file the person threw away, on every synced device.
/// Asking for it is the other half of the same rule — the text is the person's
/// and this is where they say it goes back.
///
/// The record is reset from the file only after the write lands. Clearing it
/// first would leave a failed restore unmarked, autosave unblocked, and the
/// next keystroke recreating the file silently. A folder that is gone fails
/// here like any other write and comes back under `ERR_FILE_MISSING`.
pub fn restore_note_file_inner(
    state: &AppState,
    id: &str,
    content: &str,
) -> Result<Option<String>, String> {
    let handovers = state.lock_store().handovers(id);
    let turn = state.buffer_writes.turn(id);
    let asked = TabWrite {
        turn: &turn,
        handovers: Some(handovers),
    };
    restore_in_turn(state, asked, content)
}

/// [`restore_note_file_inner`] for a caller already holding the note's turn.
fn restore_in_turn(
    state: &AppState,
    asked: TabWrite<'_>,
    content: &str,
) -> Result<Option<String>, String> {
    let id = asked.id();
    let disk_hash = write_note_source(state, asked, content, RemovedFile::WriteBack)?;
    let source_path = {
        let store = state.lock_store();
        store.get(id).map_err(|e| e.to_string())?.source_path
    };
    if let Some(path) = source_path {
        state.observe_source_file(id, Path::new(&path));
    }
    Ok(disk_hash)
}

/// IPC: [`restore_note_file_inner`].
#[tauri::command]
pub async fn restore_note_file<R: Runtime>(
    app: AppHandle<R>,
    id: String,
    content: String,
) -> Result<Option<String>, String> {
    let ticket = note_ticket(&app, &id);
    let reindex = app.clone();
    run_write_in_turn(app, ticket, move |state, asked| {
        let disk_hash = restore_in_turn(state, asked, &content)?;
        schedule_reindex(&reindex, state, asked.id());
        Ok(disk_hash)
    })
    .await
}

/// Gives a note with no file its first one at `path`, a place the person
/// chose, and writes the tab's text there: "Save As…" on the bar of a note
/// whose first file could not be made in the notes folder (ADR-044 §4).
///
/// `path` has to be one the write gate allows: inside the notes folder, or
/// one the person picked in the save panel
/// ([`crate::commands::file::pick_note_save_path`]). A note that has a file
/// is refused rather than moved, and so is a file another tab has open: a
/// file is one open note, and two tabs on it would each save over the other.
/// `path` is resolved before anything compares it with a row, so another
/// spelling of a file (a link, `/var` for `/private/var`) is that file, and
/// the row records the resolved spelling.
///
/// A file already at `path` was there when the person chose it, and the save
/// panel asked before replacing it. Jotra holds no record of that file, so the
/// guard lets the write through and keeps the text it replaces as a version,
/// as for any write it lets through against no record
/// ([`jotra_core::notes::guard::decide_save`]). A file whose bytes are not on
/// this machine is refused by the guard without being read.
///
/// The write is the one every save lands through ([`restore_note_file_inner`]),
/// so the tab's journal entry clears when it lands and keeps the text when it
/// does not. A write that does not land takes the path back off the row: the
/// note had no file before, and has none after.
pub fn save_note_to_inner(
    state: &AppState,
    id: &str,
    content: &str,
    path: &str,
) -> Result<Option<String>, String> {
    let handovers = state.lock_store().handovers(id);
    let turn = state.buffer_writes.turn(id);
    let asked = TabWrite {
        turn: &turn,
        handovers: Some(handovers),
    };
    save_note_to_in_turn(state, asked, content, path)
}

/// [`save_note_to_inner`] for a caller already holding the note's turn.
fn save_note_to_in_turn(
    state: &AppState,
    asked: TabWrite<'_>,
    content: &str,
    path: &str,
) -> Result<Option<String>, String> {
    let id = asked.id();
    let resolved = crate::security::resolve_for_containment(Path::new(path))
        .ok_or_else(|| format!("{ERR_WRITE_FAILED}: {path} cannot be written to"))?;
    let path = resolved.as_str();
    crate::commands::file::authorize_source_write(state, path)?;
    {
        let store = state.lock_store();
        let open_elsewhere = store
            .find_active_by_source_path(path)
            .map_err(|e| format!("{ERR_WRITE_FAILED}: {e}"))?
            .is_some_and(|doc| doc.id != id);
        if open_elsewhere {
            return Err(format!("{ERR_WRITE_FAILED}: {path} is open in another tab"));
        }
        store
            .attach_source_path(id, path)
            .map_err(|e| format!("{ERR_WRITE_FAILED}: {e}"))?;
    }
    state.follow_note_path(id, Path::new(path));
    let disk_hash =
        restore_in_turn(state, asked, content).inspect_err(|_| give_back_path(state, id, path))?;
    let named = state.lock_store().rename(id, &note_name(Path::new(path)));
    if let Err(error) = named {
        tracing::warn!(buffer_id = %id, %error, "a tab could not take the name of its first file");
    }
    Ok(disk_hash)
}

/// IPC: [`save_note_to_inner`].
#[tauri::command]
pub async fn save_note_to<R: Runtime>(
    app: AppHandle<R>,
    id: String,
    content: String,
    path: String,
) -> Result<Option<String>, String> {
    let ticket = note_ticket(&app, &id);
    let reindex = app.clone();
    run_write_in_turn(app, ticket, move |state, asked| {
        let disk_hash = save_note_to_in_turn(state, asked, &content, &path)?;
        schedule_reindex(&reindex, state, asked.id());
        Ok(disk_hash)
    })
    .await
}

/// Writes `content`, the text of note `id`, as a file of its own at `picked`,
/// a place the person chose in the save panel, and answers the path written,
/// which may be opened. The note keeps its file, and its text stays where it
/// was kept.
///
/// This is the way out for a note whose file and notes folder both refuse a
/// write. The panel asked before replacing a file, so the guard lets the write
/// through against no record and keeps what it replaces as a version, as for
/// [`save_note_to_inner`]. A file a tab shows is refused, the note's own
/// included: the text would go under that tab unseen.
///
/// The copy takes the line endings and the encoding of the note's file, or
/// UTF-8 for text that encoding cannot hold, which may be what stopped the
/// save (ADR-049).
pub fn save_note_copy_to_inner(
    state: &AppState,
    id: &str,
    content: &str,
    picked: &Path,
) -> Result<String, String> {
    let path = crate::security::resolve_for_containment(picked)
        .ok_or_else(|| format!("{ERR_WRITE_FAILED}: the place picked cannot be written to"))?;
    let target = Path::new(&path);
    let (line_ending, encoding) = {
        let store = state.lock_store();
        let shown = store
            .find_active_by_source_path(&path)
            .map_err(|e| format!("{ERR_WRITE_FAILED}: {e}"))?;
        if shown.is_some() {
            let name = jotra_storage::paths::file_name_only(&path);
            return Err(format!("Pick another name: \"{name}\" is open in a tab."));
        }
        let doc = store
            .get(id)
            .map_err(|e| format!("{ERR_WRITE_FAILED}: {e}"))?;
        (doc.line_ending, doc.encoding)
    };
    let text = line_ending.apply(content);
    let bytes = encoding
        .and_then(|encoding| encoding.encode(&text).ok())
        .unwrap_or_else(|| Cow::Borrowed(text.as_bytes()));

    let keep = keep_versions(&state.note_history, target);
    let lock = WriteLock::in_data_folder(&state.jotra_dir);
    let stamp = ignore_stamper(state);
    write_note_guarded(
        GuardedWrite {
            target,
            bytes: &bytes,
            last_known: None,
            on_disk: DiskRead::Fresh,
            dataless: None,
            origin: WriteOrigin::Editor,
            on_conflict: ConflictPolicy::RefuseOnly,
            history: Some(&keep as &dyn Fn(WriteCapture<'_>)),
            lock: Some(&lock),
        },
        Some(&stamp),
    )
    .map_err(|e| save_failure_message(&e))?;
    announce_indexed(&state.event_bus, index_copy(state, target));
    state.authorized_paths.record_for_open(path.clone());
    remember_copied_text(state, id, content);
    Ok(path)
}

/// Has no launch open the closed tab of note `id` again for `content`, which a copy
/// the person asked for holds ([`BufferStore::remember_copied_text`]). The copy
/// stands when that cannot be recorded.
pub(crate) fn remember_copied_text(state: &AppState, id: &str, content: &str) {
    if let Err(e) = state.lock_store().remember_copied_text(id, content) {
        tracing::warn!(buffer_id = %id, error = %e, "a copy of a tab's text could not be noted in the journal");
    }
}

/// The name the save panel offers for a copy of note `id`: its file's own, or
/// the one its first save would give it.
pub fn suggest_copy_name(state: &AppState, id: &str) -> Result<String, String> {
    let doc = state.lock_store().get(id).map_err(|e| e.to_string())?;
    match doc.source_path.as_deref() {
        Some(path) => Ok(jotra_storage::paths::file_name_only(path)),
        None => crate::commands::file::suggest_note_save_path(state, id).map(|(_, name)| name),
    }
}

/// IPC: asks the person where a copy of a note goes ("Save As…" on the bar of
/// a save that failed) and writes it there ([`save_note_copy_to_inner`]).
/// Answers the path written, or `None` when they cancelled.
///
/// The panel opens where the system last had it: the note's own folder and the
/// notes folder are the places that may have refused the save. The path
/// written is the one the panel answered, so nothing the webview sends decides
/// where a file is made.
#[tauri::command]
pub async fn save_note_copy_as(
    app: AppHandle,
    id: String,
    content: String,
) -> Result<Option<String>, String> {
    let name = suggest_copy_name(&app.state::<AppState>(), &id)?;
    let (tx, rx) = tokio::sync::oneshot::channel::<Option<tauri_plugin_dialog::FilePath>>();
    crate::commands::storage::file_panel(&app)
        .set_title("Save As")
        .set_file_name(name)
        .save_file(move |path| {
            let _ = tx.send(path);
        });
    let Some(picked) = rx.await.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let picked = picked.into_path().map_err(|e| e.to_string())?;
    run_blocking(app, ERR_WRITE_FAILED, move |state| {
        save_note_copy_to_inner(state, &id, &content, &picked).map(Some)
    })
    .await
}

/// Spawns the worker that reindexes a buffer once its edits settle. The worker
/// waits one debounce window, and either reindexes (the buffer stopped
/// changing) or waits again (a newer edit arrived), so an edit burst collapses
/// to a single reindex of the latest on-disk content (ADR-020).
///
/// The worker is a blocking-pool thread, since the reindex reads the file
/// (TS-23).
fn spawn_deferred_reindex<R: Runtime>(app: AppHandle<R>, id: String, first_generation: u64) {
    tauri::async_runtime::spawn_blocking(move || {
        let mut seen = first_generation;
        loop {
            std::thread::sleep(FTS_REINDEX_DEBOUNCE);
            let state = app.state::<AppState>();
            let next = reindex_waited_for(&app, || close_debounce_window(&state, &id, seen));
            match next {
                Some(generation) => seen = generation,
                None => break,
            }
        }
    });
}

/// What the deferred worker does once a debounce window has passed: while
/// newer edits keep arriving it waits again, on the generation returned; once
/// they stop it reindexes the buffer ([`reindex_settled_buffer`]) and returns
/// `None`. The note's turn is taken before the scheduler is asked, so the text
/// it reads never lands over a newer save's.
pub fn close_debounce_window(state: &AppState, id: &str, seen: u64) -> Option<u64> {
    let turn = state.buffer_writes.turn(id);
    match state.fts_scheduler.poll(id, seen) {
        PollOutcome::Wait(generation) => Some(generation),
        PollOutcome::Reindex => {
            let indexed = reindex_buffer_now(state, id);
            drop(turn);
            announce_once_indexed(state, indexed, announce_saved);
            None
        }
        PollOutcome::Taken => None,
    }
}

/// Reindexes a buffer whose edits have settled, in a turn on its note, and
/// returns once its rows are in the index (ADR-020).
///
/// A file the notes index holds is announced ([`announce_saved`]): the
/// watcher drops the save, so this is how the outline, the tags and the graph
/// hear of it. A file anywhere else, or under a name the walk of the notes
/// folder skips, has no rows to change and is not announced.
pub fn reindex_settled_buffer(state: &AppState, id: &str) {
    let indexed = {
        let _turn = state.buffer_writes.turn(id);
        reindex_buffer_now(state, id)
    };
    announce_once_indexed(state, indexed, announce_saved);
}

/// Hands `paths` to `announce` once the index has the rows written for them. A
/// busy index has them left to the write holding it, which is waited for here,
/// so whoever reads the index on the announcement finds them.
fn announce_once_indexed(
    state: &AppState,
    paths: impl IntoIterator<Item = String>,
    announce: fn(&EventBus, Vec<String>),
) {
    let paths: Vec<String> = paths.into_iter().collect();
    if paths.is_empty() {
        return;
    }
    state.notes_index.holding_writes(|| ());
    announce(&state.event_bus, paths);
}

/// Reindexes a buffer's file, and returns the path to announce it under when
/// the notes index holds the file.
///
/// The disk is asked about the file, and the file read, without the store,
/// which is held only to find the row and to write what was read (TS-23). A
/// row the index takes nothing from has no file read at all (EP-15), and one
/// whose file moved while it was read is left to whatever moved it.
pub(crate) fn reindex_buffer_now(state: &AppState, id: &str) -> Option<String> {
    let (target, evidence) = {
        let store = state.lock_store();
        match store.reindex_target(id) {
            Ok(target) => (target?, store.encoding_evidence(id)),
            Err(e) => {
                tracing::debug!(buffer_id = %id, error = %e, "fts reindex failed");
                return None;
            }
        }
    };
    let file = state.note_to_index(Path::new(target.source_path.as_deref()?))?;
    let content = jotra_storage::buffer_store::read_indexable_text(&target, evidence);
    let store = state.lock_store();
    match store.get(id) {
        Ok(now) if now.source_path == target.source_path => {}
        _ => return None,
    }
    match store.reindex_with(&target, &file, &content) {
        Ok(()) => Some(file.key().to_string()),
        Err(e) => {
            tracing::debug!(buffer_id = %id, error = %e, "fts reindex failed");
            None
        }
    }
}

/// Reads a note's text from its file, recording what the file held.
///
/// This read is what the reload of an externally changed note goes through,
/// so it is where the record of the file moves: an event the editor declined
/// must leave the record where it was, or the next reopen has nothing left to
/// tell the user about ([`crate::commands::file::resync_open_buffer`]).
///
/// A read-only row's displayed text is not always the file's bytes — a binary
/// file reads back as a hex dump — so its record comes from hashing the file
/// itself. Skipping it instead is what made a generated document emit a
/// change on its first reopen after a restart, having been read but never
/// recorded.
///
/// A note with no file yet has nothing on disk to record.
///
/// A file past the size Jotra opens is measured and not read
/// ([`BufferStore::read_content`]). The size found goes on the row: the
/// editor states it from there, and the index, which picks files by the row's
/// size, leaves the file alone. The record of what the file held does not
/// move, since nothing was read.
///
/// The file is read without the store, which is held to find the row and again
/// to record what was read (ADR-047); the note's turn keeps a save of it from
/// landing in between. The bytes are hashed once.
///
/// The text is read in the encoding the file is in now, which the row takes
/// when another program changed it (ADR-049).
pub fn read_buffer_content_inner(state: &AppState, id: &str) -> Result<Vec<u8>, String> {
    let turn = state.buffer_writes.turn(id);
    read_in_turn(state, &turn)
}

/// Note `id`'s row and the text of its file, read with the store let go
/// (ADR-047). A file past the size Jotra opens is measured, and the size found
/// goes on the row.
fn read_note_text(
    state: &AppState,
    id: &str,
) -> Result<(BufferDocument, jotra_storage::buffer_store::ReadText), String> {
    let (doc, evidence) = {
        let store = state.lock_store();
        let doc = store.get(id).map_err(|e| read_failure_message(&e))?;
        (doc, store.encoding_evidence(id))
    };
    match jotra_storage::buffer_store::read_doc_text_as_it_is(&doc, evidence) {
        Ok(read) => Ok((doc, read)),
        Err(error) => {
            if let StorageError::FileTooLarge { size_bytes } = error {
                let store = state.lock_store();
                if let Err(e) = store.record_size(id, size_bytes) {
                    tracing::debug!(buffer_id = %id, error = %e, "the measured size was not recorded");
                }
            }
            Err(read_failure_message(&error))
        }
    }
}

/// [`read_buffer_content_inner`] for a caller already holding the note's turn.
pub fn read_in_turn(state: &AppState, turn: &Turn) -> Result<Vec<u8>, String> {
    let id = turn.key();
    follow_renamed_folder(state, id);
    let (doc, read) = match read_note_text(state, id) {
        Ok(found) => found,
        Err(refused) => {
            // The refusal tells the tab its file is not what it last read, so
            // it has to hear as well when the file is that again.
            if let Some(read) = state.disk_state(id) {
                state.file_tracking().told.record(id, read.hash, None);
            }
            return Err(refused);
        }
    };
    if let (Some(source_path), Some(bytes)) = (doc.source_path.as_deref(), read.bytes()) {
        let path = Path::new(source_path);
        let digest = jotra_core::hash::sha256_bytes(bytes);
        match read.encoding {
            Some(encoding) => {
                record_text_read(
                    state,
                    id,
                    path,
                    (doc.line_ending, doc.encoding),
                    &TextRead {
                        text: &read.text,
                        encoding,
                        bytes,
                        digest,
                        modified: read.modified,
                    },
                );
                // The text the tab is about to be given is kept. The text it is
                // replacing was kept when Jotra read or wrote it, which is what
                // puts the pre-overwrite text in the store before the reload
                // lands.
                keep_what_was_seen(state, path, bytes);
            }
            // A read-only row shows a view of its file, which has no ending or
            // encoding of its own to follow.
            None => state.set_disk_state(
                id,
                DiskState {
                    hash: digest,
                    size: bytes.len() as u64,
                    mtime: read.modified,
                },
            ),
        }
    }
    Ok(read.text.into_bytes())
}

/// The text a note's file was found to hold, and the bytes it was read from
/// with their digest.
struct TextRead<'a> {
    text: &'a str,
    encoding: TextEncoding,
    bytes: &'a [u8],
    digest: jotra_core::hash::Sha256Digest,
    /// When the file said it was last written, asked before the bytes were
    /// read.
    modified: Option<SystemTime>,
}

/// Records that note `id`'s tab shows what its file at `path` holds.
///
/// The reload of an externally changed note ends here, and so does an answer
/// that takes the file, so this is where the tab learns what the file holds and
/// where the row learns it too ([`BufferStore::note_synced_from_disk`]). What
/// is recorded is the file's bytes, which for a file that is not UTF-8 are not
/// the text handed to the tab: the next save is guarded against them (ADR-049).
///
/// `recorded` is the line ending and the encoding the row names. A file whose
/// carriage returns or encoding another program changed is followed rather
/// than written back the old way.
fn record_text_read(
    state: &AppState,
    id: &str,
    path: &Path,
    recorded: (LineEnding, Option<TextEncoding>),
    read: &TextRead<'_>,
) {
    let disk = DiskState {
        hash: read.digest,
        size: read.bytes.len() as u64,
        mtime: read.modified,
    };
    let known = KnownEncoding::of(read.bytes, read.digest, read.encoding);
    let store = state.lock_store();
    if let Err(e) = store.note_synced_from_disk(id, disk) {
        tracing::debug!(buffer_id = %id, error = %e, "the read was not recorded on the row");
    }
    state.set_disk_state(id, disk);
    let (recorded_ending, recorded_encoding) = recorded;
    let ending = LineEnding::detect(read.text);
    if ending != recorded_ending {
        if let Err(e) = store.set_line_ending(id, ending) {
            tracing::debug!(buffer_id = %id, error = %e, "the file's line ending could not be recorded");
        }
    }
    if recorded_encoding != Some(read.encoding) {
        if let Err(e) = store.set_encoding(id, Some(read.encoding)) {
            tracing::debug!(buffer_id = %id, error = %e, "the file's encoding could not be recorded");
        }
    }
    store.remember_known_encoding(id, known);
    drop(store);
    // A file that was away when its tab was listed, on a disk that came back
    // since, is there now and followed from here on: nothing reports the disk.
    if state.is_removed_on_disk(id) {
        state.observe_source_file(id, path);
        state.follow_note_path(id, path);
    }
    // A change no watcher reported can be another program's file renamed over
    // the note, so the file's id moves with the record: [`note_file_unchanged`]
    // holds the file against both.
    state.refresh_source_identity(id, path);
    state.file_tracking().told.forget(id);
}

/// Records `bytes`, just read from the file of note `id`'s tab, for a write
/// through the tab of a text made from them: what the guard compares the write
/// with, and the encoding the bytes are in, which another program can have
/// changed since the row recorded one and which the write keeps (ADR-049).
pub(crate) fn record_read_for_write(state: &AppState, id: &str, path: &Path, bytes: &[u8]) {
    let encoding = state.open_tabs().encoding_of(id, bytes);
    let digest = jotra_core::hash::sha256_bytes(bytes);
    state.record_disk_state(id, path, digest, bytes.len() as u64);
    let Some(encoding) = encoding else {
        return;
    };
    let store = state.lock_store();
    if let Err(e) = store.set_encoding(id, Some(encoding)) {
        tracing::debug!(buffer_id = %id, error = %e, "the file's encoding could not be recorded");
    }
    store.remember_known_encoding(id, KnownEncoding::of(bytes, digest, encoding));
}

/// IPC: [`read_buffer_content_inner`] as the frontend sees it.
///
/// Returns `tauri::ipc::Response` so the browser-side `invoke()` yields an
/// `ArrayBuffer` directly, bypassing JSON string-escaping. The caller
/// decodes with `new TextDecoder().decode(bytes)`.
#[tauri::command]
pub async fn read_buffer_content<R: Runtime>(
    app: AppHandle<R>,
    id: String,
) -> Result<tauri::ipc::Response, String> {
    let ticket = note_ticket(&app, &id);
    run_in_turn(app, ticket, ERR_READ_FAILED, |state, turn| {
        read_in_turn(state, turn).map(tauri::ipc::Response::new)
    })
    .await
}

/// Reads a note's text for a caller other than its tab, a copy of the note or
/// a link looked up in it, recording nothing.
///
/// The record of the file, the file's id and the row's ending and encoding
/// stay what the tab last read or wrote. A change the tab has not taken is
/// still found by its next save and by [`note_file_unchanged`] when it is
/// switched back to; [`read_buffer_content_inner`] would move them to bytes
/// the tab never holds.
///
/// A file past the size Jotra opens is measured and refused as that read is.
pub fn peek_buffer_content_inner(state: &AppState, id: &str) -> Result<Vec<u8>, String> {
    let turn = state.buffer_writes.turn(id);
    peek_in_turn(state, &turn)
}

/// [`peek_buffer_content_inner`] for a caller already holding the note's turn.
fn peek_in_turn(state: &AppState, turn: &Turn) -> Result<Vec<u8>, String> {
    read_note_text(state, turn.key()).map(|(_, read)| read.text.into_bytes())
}

/// IPC: [`peek_buffer_content_inner`], answered as raw bytes like
/// [`read_buffer_content`].
#[tauri::command]
pub async fn peek_buffer_content<R: Runtime>(
    app: AppHandle<R>,
    id: String,
) -> Result<tauri::ipc::Response, String> {
    let ticket = note_ticket(&app, &id);
    run_in_turn(app, ticket, ERR_READ_FAILED, |state, turn| {
        peek_in_turn(state, turn).map(tauri::ipc::Response::new)
    })
    .await
}

/// What a note's file holds right now, as the editor reads it.
///
/// `hash` is the only field a decision may rest on; `size` and `mtime_ms` are
/// carried for the same diagnostic reasons [`DiskState`] carries them.
///
/// It is the comparison digest ([`jotra_core::hash::comparison_digest_hex`]),
/// not the write guard's raw one: this is the number the editor holds the
/// document up against, and the document's line endings are CodeMirror's
/// rather than the file's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiskStateDto {
    pub hash: String,
    pub size: u64,
    pub mtime_ms: Option<i64>,
}

impl From<NoteFileState> for DiskStateDto {
    fn from(state: NoteFileState) -> Self {
        Self {
            hash: state.comparison_hash,
            size: state.disk.size,
            mtime_ms: state.disk.mtime.and_then(|mtime| {
                mtime
                    .duration_since(UNIX_EPOCH)
                    .ok()
                    .and_then(|since| i64::try_from(since.as_millis()).ok())
            }),
        }
    }
}

/// What Jotra can say about the file behind a note.
///
/// The three answers are kept apart because the editor acts on them
/// differently and collapsing them loses text. A note with no file yet is a
/// new note: nothing is known to differ, so it reads clean. A note whose row
/// names a file that cannot be described is the same situation as this call
/// failing outright — the editor holds a document with nothing to compare it
/// against — and the dirty predicate has to fail closed for it, or a later
/// reload replaces text no file holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum NoteDiskAnswer {
    /// The file was read, and `disk` describes it.
    Described { disk: DiskStateDto },
    /// The note has no file: nothing has saved it yet.
    NoFile,
    /// The note names a file and nothing could be said about it — it is not
    /// there, or its bytes are not on this machine.
    Undescribed,
}

/// [`note_disk_state`] once the file's path and flags are known.
///
/// A file whose bytes are not on this machine is reported undescribed without
/// being read: reading it makes the provider daemon fetch it over the network
/// (ADR-028 §5), which is the one thing a re-check after a failed save must
/// not set off.
///
/// `encoding_of` answers the encoding the note's tab reads the bytes found in.
///
/// Answers with the bytes it read as well, `None` when nothing was read, so the
/// caller that keeps them does not read the file again.
fn note_file_answer_of(
    path: &Path,
    st_flags: Option<u32>,
    encoding_of: impl FnOnce(&[u8]) -> TextEncoding,
) -> Result<(NoteDiskAnswer, Option<Vec<u8>>), String> {
    if is_not_downloaded(st_flags) {
        return Ok((NoteDiskAnswer::Undescribed, None));
    }
    Ok(
        match jotra_storage::buffer_store::read_note_file(path, encoding_of)
            .map_err(|e| e.to_string())?
        {
            Some((state, bytes)) => (
                NoteDiskAnswer::Described {
                    disk: DiskStateDto::from(state),
                },
                Some(bytes),
            ),
            None => (NoteDiskAnswer::Undescribed, None),
        },
    )
}

/// IPC: what the file behind note `id` holds now.
///
/// The tab whose save was stopped is the caller: the reason it was stopped is
/// a difference between the file and what Jotra last read, and this is how the
/// tab reads that difference again after the person has looked at it. The
/// editor also asks on open, to take the file's digest from the side that
/// read the file.
///
/// The path is resolved from the note's row rather than passed in, for the
/// same reason a save's destination is ([`save_buffer_content_inner`]).
#[tauri::command]
pub async fn note_disk_state<R: Runtime>(
    app: AppHandle<R>,
    id: String,
) -> Result<NoteDiskAnswer, String> {
    let ticket = note_ticket(&app, &id);
    run_in_turn(app, ticket, ERR_READ_FAILED, note_disk_state_in_turn).await
}

/// [`note_disk_state`] as everything but the IPC boundary sees it.
pub fn note_disk_state_inner(state: &AppState, id: &str) -> Result<NoteDiskAnswer, String> {
    let turn = state.buffer_writes.turn(id);
    note_disk_state_in_turn(state, &turn)
}

/// [`note_disk_state_inner`] for a caller already holding the note's turn.
///
/// One read answers the editor and keeps the version: the bytes the state is
/// computed from are the bytes kept.
fn note_disk_state_in_turn(state: &AppState, turn: &Turn) -> Result<NoteDiskAnswer, String> {
    let id = turn.key();
    follow_renamed_folder(state, id);
    let (source_path, read_only) = {
        let store = state.lock_store();
        let doc = store.get(id).map_err(|e| e.to_string())?;
        let Some(source_path) = doc.source_path else {
            return Ok(NoteDiskAnswer::NoFile);
        };
        (source_path, doc.read_only)
    };
    let path = Path::new(&source_path);
    let (answer, bytes) = note_file_answer_of(
        path,
        jotra_storage::buffer_store::dataless_flags(path),
        |bytes| {
            let encoding = state.open_tabs().encoding_of(id, bytes);
            encoding.unwrap_or_else(TextEncoding::utf8)
        },
    )?;
    // This is what a tab asks after it is told its file changed, and the
    // answer decides whether it reloads at all. A tab that leaves the
    // question standing still leaves the text on disk in the store, so a
    // second change over the top of the first does not take the first with
    // it. Nothing is kept for a file the store would refuse anyway.
    if let (NoteDiskAnswer::Described { disk }, Some(bytes)) = (&answer, bytes) {
        if !read_only && jotra_core::note_history::is_versionable(disk.size) {
            keep_what_was_seen(state, path, &bytes);
        }
    }
    Ok(answer)
}

/// IPC: whether note `id`'s file is still the file Jotra last read or wrote,
/// told from its size, modification time and file id without reading it.
///
/// A tab switched back to keeps the editor it left when this answers `true`.
/// It is the net for a change no watcher reported, an overflowed watcher or a
/// network share (ADR-033): such a change moves the size, the modification
/// time or the file, and the tab then reads the file. A note with no file yet
/// answers `true`: it reads as empty, and the first text that lands for it
/// makes its file. No file at the note's path, no record of it, a record with
/// no modification time, a file marked deleted or an id that differs or
/// cannot be read all answer `false`, and so does a coarse modification time,
/// where a same-size edit inside one tick keeps it
/// ([`crate::watcher::open_files::matches_last_look`]). A file whose folder was
/// renamed is looked for first, and the tab told where it is.
#[tauri::command]
pub async fn note_file_unchanged<R: Runtime>(
    app: AppHandle<R>,
    id: String,
) -> Result<bool, String> {
    let ticket = note_ticket(&app, &id);
    run_in_turn(app, ticket, ERR_READ_FAILED, |state, turn| {
        Ok(note_file_unchanged_in_turn(state, turn))
    })
    .await
}

/// [`note_file_unchanged`] as everything but the IPC boundary sees it.
pub fn note_file_unchanged_inner(state: &AppState, id: &str) -> bool {
    let turn = state.buffer_writes.turn(id);
    note_file_unchanged_in_turn(state, &turn)
}

/// [`note_file_unchanged_inner`] for a caller already holding the note's turn,
/// which keeps a save of the note from landing between the two records and
/// the look at the file.
fn note_file_unchanged_in_turn(state: &AppState, turn: &Turn) -> bool {
    let id = turn.key();
    follow_renamed_folder(state, id);
    let source_path = {
        let store = state.lock_store();
        match store.get(id) {
            Ok(doc) if !doc.read_only => doc.source_path,
            _ => return false,
        }
    };
    if state.is_removed_on_disk(id) {
        return false;
    }
    let Some(source_path) = source_path else {
        return true;
    };
    let path = Path::new(&source_path);
    let Some(metadata) = std::fs::metadata(path).ok().filter(|m| m.is_file()) else {
        return false;
    };
    if !crate::watcher::open_files::matches_last_look(state.disk_state(id).as_ref(), &metadata) {
        return false;
    }
    match (
        crate::watcher::identity::read_identity(path),
        state.source_identity(id),
    ) {
        (Some(seen), Some(recorded)) => seen.is_same_file(&recorded),
        _ => false,
    }
}

/// What resolving a change outside Jotra left behind.
///
/// `conflict_copy_path` names the file the losing text is in: the copy this
/// answer wrote, or one beside the note that held exactly that text already.
/// It is `None` only when the two texts turned out to be the same text, which
/// the dirty predicate allows: it fails closed, so a note whose document has
/// not been compared yet asks the question anyway (ADR-033 §6).
///
/// `content` is what the tab must show afterwards, and is `None` when the tab
/// keeps what it is already holding. `disk_hash` is the comparison digest of
/// what the note's file holds once the choice has run, so the tab stops
/// reading dirty without going back to disk for the answer.
///
/// `unsaved` is set when `Keep mine` could not write the tab's text in the
/// note's encoding. The change is answered and its text is in the copy; the
/// file holds it still, and the tab's text waits for a save.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolveOutcome {
    pub conflict_copy_path: Option<String>,
    pub content: Option<String>,
    pub disk_hash: String,
    pub unsaved: bool,
}

/// Carries out the choice a person made about a file that changed under them.
///
/// The text the choice does not keep is written beside the note first, and the
/// note is only touched once that copy is on disk
/// ([`jotra_core::notes::reload::apply_choice`]). A copy that cannot be written
/// stops the whole thing, because the alternative is a write that lands over
/// a text nothing else holds. A copy that is there already, which a save the
/// guard stopped leaves, is the copy.
///
/// The other program may have saved the file in another encoding than the
/// note's. `Keep mine` sets its bytes aside as they are, whatever they are.
/// Taking the file shows its text in the encoding it is in now, which the row
/// takes with it, and is refused under the code a failed read carries
/// ([`read_failure_code`]) when the file holds no text to show.
///
/// The editor's text arrives as an argument. It has to: the file is the only
/// copy of a note (ADR-028 §1), so the one place the unsaved version exists is
/// the document, and Rust reading the note back would read the very change
/// being asked about.
///
/// What the answer wrote is indexed before it returns and announced as one
/// event (ADR-036 section 4): the copy, the note when Keep mine rewrote it,
/// and the copy Keep mine's save set aside when the guard stopped it. The
/// watcher reports none of them, and a bar is answered once, so the deferral
/// that collapses a run of keystroke saves has nothing to collapse.
///
/// `Keep mine` of a text the note's encoding has no bytes for sets the file's
/// text aside all the same and answers the change, leaving the file as it is:
/// the save that follows is refused for the encoding alone, which Save as UTF-8
/// is the way out of ([`ResolveOutcome::unsaved`]).
///
/// An answer is a write of the tab's text, so it reaches the unsaved-text
/// journal like a save does ([`keep_unsaved_text`]). One that leaves the text in
/// a file, the note's own or the copy beside it, clears the tab's entry. One
/// that fails or leaves it unsaved keeps the text, unless its write was stopped
/// by the guard, which left the text in a copy beside the note.
pub fn resolve_external_change_inner(
    state: &AppState,
    id: &str,
    choice: ChangeChoice,
    content: &str,
) -> Result<ResolveOutcome, String> {
    let handovers = state.lock_store().handovers(id);
    let turn = state.buffer_writes.turn(id);
    let asked = TabWrite {
        turn: &turn,
        handovers: Some(handovers),
    };
    resolve_in_turn(state, asked, choice, content)
}

/// [`resolve_external_change_inner`] for a caller already holding the note's
/// turn.
fn resolve_in_turn(
    state: &AppState,
    asked: TabWrite<'_>,
    choice: ChangeChoice,
    content: &str,
) -> Result<ResolveOutcome, String> {
    let answered = answer_external_change(state, asked, choice, content);
    let landing = match &answered {
        Ok(outcome) if outcome.unsaved => SaveLanding::NotLanded,
        Ok(_) => SaveLanding::Landed,
        Err(refused) => refused.landing,
    };
    keep_unsaved_text(state, asked, content, landing, None);
    answered.map_err(|refused| refused.message)
}

/// [`resolve_external_change_inner`]'s answer, saying what became of the
/// tab's text when there was none.
fn answer_external_change(
    state: &AppState,
    asked: TabWrite<'_>,
    choice: ChangeChoice,
    content: &str,
) -> Result<ResolveOutcome, SaveRefused> {
    let id = asked.id();
    // An answer is a write, so it waits out a held removal like any other one
    // and for the same reasons ([`wait_out_a_held_removal`]): the path read
    // below is the one a move has already left the row on, and a file that
    // turned out to be gone is refused rather than written back. Before the
    // store lock, which answering a hold needs.
    wait_out_a_held_removal(state, id, RemovedFile::Refuse).map_err(SaveRefused::not_landed)?;
    follow_renamed_folder(state, id);
    let (source_path, line_ending, encoding) = {
        let store = state.lock_store();
        let doc = store
            .get(id)
            .map_err(|e| SaveRefused::not_landed(e.to_string()))?;
        if doc.read_only {
            return Err(SaveRefused {
                landing: SaveLanding::ReadOnlyNote,
                message: format!("{ERR_NOTE_READ_ONLY}: file {id} is read-only"),
                minted: None,
            });
        }
        let ending = doc.line_ending;
        let encoding = doc.encoding.unwrap_or_else(TextEncoding::utf8);
        let path = doc.source_path.ok_or_else(|| {
            SaveRefused::not_landed(format!("{ERR_FILE_MISSING}: file {id} is on disk nowhere"))
        })?;
        (path, ending, encoding)
    };
    let path = Path::new(&source_path);
    answer_external_change_at(
        state,
        asked,
        path,
        dataless_flags(path),
        line_ending,
        encoding,
        choice,
        content,
    )
}

/// [`resolve_external_change_inner`] once the file's path and flags are known.
///
/// The flags are a parameter for the same reason [`note_file_answer_of`]'s are:
/// a file whose bytes are not on this machine must be refused without being
/// read, and that refusal is only testable where the flags can be supplied.
/// `line_ending` and `encoding` are the note's, read off the same row as the
/// path.
#[allow(clippy::too_many_arguments)]
pub fn resolve_external_change_at(
    state: &AppState,
    id: &str,
    path: &Path,
    st_flags: Option<u32>,
    line_ending: LineEnding,
    encoding: TextEncoding,
    choice: ChangeChoice,
    content: &str,
) -> Result<ResolveOutcome, String> {
    let handovers = state.lock_store().handovers(id);
    let turn = state.buffer_writes.turn(id);
    let asked = TabWrite {
        turn: &turn,
        handovers: Some(handovers),
    };
    answer_external_change_at(
        state,
        asked,
        path,
        st_flags,
        line_ending,
        encoding,
        choice,
        content,
    )
    .map_err(|refused| refused.message)
}

/// [`resolve_external_change_at`]'s answer, saying what became of the tab's
/// text when there was none.
///
/// `Keep mine` writes through [`write_note_source_unannounced`], and that
/// write's refusal comes back as it is: a write the guard stopped left the
/// text in a copy beside the note, and journaling it again would put a second
/// copy there at the next launch.
#[allow(clippy::too_many_arguments)]
fn answer_external_change_at(
    state: &AppState,
    asked: TabWrite<'_>,
    path: &Path,
    st_flags: Option<u32>,
    line_ending: LineEnding,
    encoding: TextEncoding,
    choice: ChangeChoice,
    content: &str,
) -> Result<ResolveOutcome, SaveRefused> {
    let id = asked.id();
    if is_not_downloaded(st_flags) {
        return Err(SaveRefused::not_landed(format!(
            "{ERR_FILE_NOT_DOWNLOADED}: {} has not been downloaded",
            path.display()
        )));
    }
    crate::commands::file::authorize_source_write(state, &path.to_string_lossy())
        .map_err(SaveRefused::not_landed)?;

    // One read. Two would let the copy and the text handed to the tab come
    // from different versions of the file, which is the failure this whole
    // unit is about.
    let modified = modified_time_of(path);
    let disk_bytes = std::fs::read(path).map_err(|e| {
        SaveRefused::not_landed(format!(
            "{}: {} could not be read ({e})",
            io_failure_code(e.kind()),
            path.display()
        ))
    })?;
    let found = DiskState {
        hash: jotra_core::hash::sha256_bytes(&disk_bytes),
        size: disk_bytes.len() as u64,
        mtime: modified,
    };
    let evidence = state.lock_store().encoding_evidence(id);
    let found_in = evidence.encoding_since(encoding, &disk_bytes);
    let on_disk = text_to_take(&disk_bytes, found_in);
    let record_taken = |taken: &TakenText| {
        record_text_read(
            state,
            id,
            path,
            (line_ending, Some(encoding)),
            &TextRead {
                text: &taken.text,
                encoding: taken.encoding,
                bytes: &disk_bytes,
                digest: found.hash,
                modified: found.mtime,
            },
        );
    };
    let mine_hash = jotra_core::hash::comparison_digest_hex(content.as_bytes());

    // The two texts are the same text. Writing a copy would put a duplicate
    // in the notes folder for a difference nobody can see, and writing the
    // note would rewrite its line endings for one.
    if let Some(taken) = on_disk
        .as_ref()
        .ok()
        .filter(|taken| taken.hash == mine_hash)
    {
        record_taken(taken);
        return Ok(ResolveOutcome {
            conflict_copy_path: None,
            content: None,
            disk_hash: mine_hash,
            unsaved: false,
        });
    }
    let file_hash = match &on_disk {
        Ok(taken) => taken.hash.clone(),
        Err(_) => found_in.comparison_digest_hex(&disk_bytes),
    };

    let outcome = apply_choice(choice);
    // Before anything is written: a file with no text to show is one the tab
    // cannot take.
    let taken = match outcome.then {
        Action::WriteMine => None,
        Action::TakeDisk | Action::TakeDiskAndShowCopy => {
            Some(on_disk.map_err(|error| SaveRefused::not_landed(read_failure_message(&error)))?)
        }
    };

    // Both sides, before either is applied (ADR-028 §5, spec 205). The file's
    // text is about to be replaced or the tab's is about to be dropped.
    keep_what_was_seen(state, path, &disk_bytes);
    // The editor's text is LF whatever the file uses, so the note's own ending
    // goes back on, as a save of the note would have written it.
    let mine = line_ending.apply(content);
    let encoded = encoding.encode(&mine);
    let has_bytes_for_mine = encoded.is_ok();
    let mine_as_saved = encoded.unwrap_or(Cow::Borrowed(mine.as_bytes()));
    keep_what_was_seen(state, path, &mine_as_saved);

    let losing = outcome.write_conflict_copy_of;
    let held: Vec<&[u8]> = match losing {
        // A save the guard stopped wrote its copy in the note's encoding, and
        // an answer writes one in UTF-8.
        Side::Mine => vec![mine.as_bytes(), &mine_as_saved[..]],
        Side::Disk => vec![&disk_bytes[..]],
    };
    let (copy, copy_key) = match find_conflict_copy(path, &held) {
        Some(copy) => (copy, None),
        None => {
            let stamp = ignore_stamper(state);
            let now = chrono::Utc::now();
            let copy = match losing {
                Side::Mine => write_conflict_copy(path, &mine, now, Some(&stamp)),
                // The bytes the file was found holding, kept as they were
                // found: the program that just rewrote it is under no
                // obligation to have used the note's line ending or encoding.
                Side::Disk => write_conflict_copy_bytes(path, &disk_bytes, now, Some(&stamp)),
            }
            .map_err(|e| SaveRefused::not_landed(save_failure_message(&e)))?;
            let key = index_copy(state, &copy);
            (copy, key)
        }
    };
    let conflict_copy_path = Some(copy.to_string_lossy().into_owned());
    if losing == Side::Mine {
        state.lock_store().remember_text_written_beside(id, content);
    }

    let mut rewritten = None;
    let mut set_aside = Vec::new();
    let answered = match taken {
        None if !has_bytes_for_mine => {
            // The change is answered, so the guard, the watcher and the file's
            // id start from the file as it is, and only the encoding stands
            // between the tab's text and it.
            state.set_disk_state(id, found);
            state.refresh_source_identity(id, path);
            state.file_tracking().told.forget(id);
            Ok(ResolveOutcome {
                conflict_copy_path,
                content: None,
                disk_hash: file_hash,
                unsaved: true,
            })
        }
        None => {
            // What the file holds is beside the note now, so the write guard
            // has nothing left to protect and the save may land. Recording it
            // is also what makes the record true: Jotra has read this file.
            state.set_disk_state(id, found);
            write_note_source_unannounced(
                state,
                asked,
                content,
                RemovedFile::Refuse,
                None,
                &mut set_aside,
            )
            .map(|written| {
                rewritten = reindex_buffer_now(state, id);
                ResolveOutcome {
                    conflict_copy_path,
                    content: None,
                    disk_hash: written.unwrap_or(mine_hash),
                    unsaved: false,
                }
            })
        }
        Some(taken) => {
            // The file is left exactly as the other program wrote it. The tab
            // takes its text, and the record moves with it.
            record_taken(&taken);
            Ok(ResolveOutcome {
                conflict_copy_path,
                content: Some(taken.text),
                disk_hash: taken.hash,
                unsaved: false,
            })
        }
    };
    announce_once_indexed(
        state,
        rewritten.into_iter().chain(copy_key).chain(set_aside),
        announce_indexed,
    );
    answered
}

/// When the file at `path` says it was last written, `None` when it does not
/// say.
fn modified_time_of(path: &Path) -> Option<SystemTime> {
    lookup::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
}

/// A file's text as an answer hands it to the tab.
struct TakenText {
    encoding: TextEncoding,
    text: String,
    /// What the tab compares its document with
    /// ([`jotra_core::hash::comparison_digest_hex`]).
    hash: String,
}

/// The text `bytes` hold for a tab that takes them, in `expected` or, when they
/// are not text in it, in the encoding an open of the file would find.
///
/// The person asked for this file, so the encoding is worked out as it is for
/// a file they open (ADR-049). One that an open would show as binary, or read
/// with characters standing in for bytes, has no text to hand over: the next
/// save would write it back changed.
fn text_to_take(bytes: &[u8], expected: TextEncoding) -> Result<TakenText, StorageError> {
    let found = decode_file_in(bytes, Some(expected))
        .filter(|found| !found.replaced)
        .ok_or(NotInEncoding { encoding: expected })?;
    Ok(TakenText {
        hash: jotra_core::hash::comparison_digest_hex(found.text.as_bytes()),
        text: found.text.into_owned(),
        encoding: found.encoding,
    })
}

/// IPC: [`resolve_external_change_inner`] as the bar calls it.
#[tauri::command]
pub async fn resolve_external_change<R: Runtime>(
    app: AppHandle<R>,
    buffer_id: String,
    choice: ChangeChoice,
    content: String,
) -> Result<ResolveOutcome, String> {
    let ticket = note_ticket(&app, &buffer_id);
    run_write_in_turn(app, ticket, move |state, asked| {
        resolve_in_turn(state, asked, choice, &content)
    })
    .await
}

/// One note's text as the editor holds it, for a save that could not land.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct UnsavedNote {
    pub id: String,
    pub content: String,
}

/// IPC: keeps text the editor holds that no save could write in the
/// unsaved-text journal (ADR-044; spec S2, the quit-with-a-failed-save case).
///
/// Called on the way out: when a tab closes, when the window closes and when
/// Jotra quits, with whatever the editor holds that is not known to be on disk.
/// Called too for text that waits longer than a few seconds for its write:
/// while a bar holds a note's saves, while a save does not answer, and under a
/// long autosave delay. A save that failed has journaled its text already. The
/// next launch restores all of it ([`crate::state::restore_unsaved_text`]).
///
/// Text a dated copy beside the note already holds is left out, compared by
/// hash: a save the guard stopped wrote it there, and journaling it would put
/// a second copy beside the note at the next launch (ADR-033 decision 15).
///
/// What is kept is counted under the same hold of the store
/// ([`BufferStore::handovers`]), so a save of older text that lands later
/// leaves it where it is.
#[tauri::command]
pub fn record_unsaved_notes(
    state: State<'_, AppState>,
    notes: Vec<UnsavedNote>,
) -> Result<(), String> {
    record_unsaved_notes_inner(&state, notes)
}

/// [`record_unsaved_notes`] as everything but the IPC boundary sees it.
///
/// Every note is tried. A note whose text could not be kept is logged, and
/// the call fails once the rest are written, so the editor keeps its own copy
/// of that text rather than drop it.
pub fn record_unsaved_notes_inner(state: &AppState, notes: Vec<UnsavedNote>) -> Result<(), String> {
    let mut store = state.lock_store();
    let now = chrono::Utc::now();
    let total = notes.len();
    let mut unkept = 0usize;
    for note in notes {
        if store.copy_beside_holds(&note.id, &note.content) {
            continue;
        }
        if let Err(e) = store.hand_over_unsaved_text(&note.id, &note.content, now) {
            tracing::warn!(buffer_id = %note.id, error = %e, "unsaved text could not be journaled");
            unkept += 1;
        }
    }
    if unkept > 0 {
        return Err(format!(
            "{ERR_WRITE_FAILED}: the unsaved text of {unkept} of {total} files could not be kept"
        ));
    }
    Ok(())
}

/// IPC: keeps what was typed for note `note_id` before its file opened, under
/// `id`, an id of its own that the window made
/// ([`BufferStore::record_typed_ahead`], ADR-044 §2). Once the note's text has it,
/// [`discard_unsaved_text`] drops it by that id.
#[tauri::command]
pub fn keep_typed_ahead(
    state: State<'_, AppState>,
    id: String,
    note_id: String,
    content: String,
) -> Result<(), String> {
    keep_typed_ahead_inner(&state, &id, &note_id, &content)
}

/// [`keep_typed_ahead`] as everything but the IPC boundary sees it.
pub fn keep_typed_ahead_inner(
    state: &AppState,
    id: &str,
    note_id: &str,
    content: &str,
) -> Result<(), String> {
    let kept = state
        .lock_store()
        .record_typed_ahead(id, note_id, content, chrono::Utc::now());
    kept.map_err(|e| {
        tracing::warn!(buffer_id = %note_id, error = %e, "text typed for a file that has not opened could not be journaled");
        format!("{ERR_WRITE_FAILED}: text typed for a file that has not opened could not be kept")
    })
}

/// IPC: drops the unsaved-text journal entries of the tabs whose unsaved text
/// the person chose to lose ("Close and lose changes").
///
/// The editor drops its own copy at the same moment. Without this, the text
/// the save that failed left in the journal would come back at the next
/// launch, beside the note, after the person was told it was gone. Text an
/// earlier tab of the note handed over was never in the closing tab, so it is
/// not what the person chose to lose, and it stays (ADR-044 §3). The drop is
/// counted as a handover is, so a save still on its way that fails does not
/// put the text back.
#[tauri::command]
pub fn discard_unsaved_text(state: State<'_, AppState>, ids: Vec<String>) -> Result<(), String> {
    discard_unsaved_text_inner(&state, &ids)
}

/// [`discard_unsaved_text`] as everything but the IPC boundary sees it.
pub fn discard_unsaved_text_inner(state: &AppState, ids: &[String]) -> Result<(), String> {
    let mut store = state.lock_store();
    for id in ids {
        store.discard_unsaved_text(id).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// How long the listing of the tabs waits for their files. The window shows no
/// tab before it ends.
const TAB_FILES_LIMIT: Duration = Duration::from_secs(1);

/// How long the files that did not answer in [`TAB_FILES_LIMIT`] are waited for
/// behind the window.
const SILENT_FILES_LIMIT: Duration = Duration::from_secs(60 * 60);

/// IPC: [`list_active_buffers_inner`], off the main thread: it measures every
/// restored file and starts following each one. A file that did not answer is
/// followed once it does, behind the answer.
#[tauri::command]
pub async fn list_active_buffers<R: Runtime>(
    app: AppHandle<R>,
) -> Result<Vec<BufferDocument>, String> {
    let (docs, silent) = run_blocking(app.clone(), ERR_READ_FAILED, list_open_tabs).await?;
    if !silent.is_empty() {
        std::thread::spawn(move || {
            lookup::ask_each(silent, Instant::now() + SILENT_FILES_LIMIT, move |id| {
                follow_once_it_answers(&app.state::<AppState>(), &id)
            });
        });
    }
    Ok(docs)
}

/// The tabs the last session left open, each file measured before anything
/// reads it.
///
/// A file can change size while Jotra is closed, and the row is where the
/// editor and the index read its tier from. Each file is measured with a
/// stat, outside the store's lock and never with a read, and a size that
/// moved is recorded on the row without the stamp a read leaves.
/// A path with no file behind it is listed at the size on record, so a tab
/// whose file was over the size Jotra opens without asking stays unread until
/// its file is measured again, and is asked about when it comes back. So is
/// one on a share that does not answer: the other tabs do not wait for it.
///
/// A file renamed only in case while Jotra was closed is still found by its old
/// name on a disk that ignores case, and every open asks for it by the name on
/// disk. The row takes that name here, or the next open would find no tab on the
/// file and make a second one.
///
/// The launch lets a tab write the path its row names
/// ([`crate::state::bless_persisted_sources`]). The path that leads to is
/// recorded here, where the disk is asked.
///
/// This is also where a restored tab starts being followed. A tab nobody has
/// brought to the front is the one most likely to be sitting on a file that
/// moved on, so waiting for the user to click it would leave the whole
/// restored session unwatched.
pub fn list_active_buffers_inner(state: &AppState) -> Result<Vec<BufferDocument>, String> {
    list_open_tabs(state).map(|(docs, _)| docs)
}

/// [`list_active_buffers_inner`], with the ids of the tabs whose files did not
/// answer.
fn list_open_tabs(state: &AppState) -> Result<(Vec<BufferDocument>, Vec<String>), String> {
    let mut docs = state
        .lock_store()
        .list_by_status(BufferStatus::Active)
        .map_err(|e| e.to_string())?;
    let paths: Vec<Option<String>> = docs.iter().map(|doc| doc.source_path.clone()).collect();
    let found = lookup::ask_each(paths, Instant::now() + TAB_FILES_LIMIT, |path| {
        path.as_deref().map(TabFile::at)
    });

    let mut silent = Vec::new();
    let mut answered = Vec::new();
    {
        let store = state.lock_store();
        for (doc, file) in docs.iter_mut().zip(found) {
            match file {
                None => silent.push(doc.id.clone()),
                Some(None) => {}
                Some(Some(file)) => {
                    take_what_is_on_disk(&store, doc, &file);
                    answered.push((doc.clone(), file));
                }
            }
        }
    }
    for (doc, file) in answered {
        follow_tab_file(state, &doc, file);
    }
    Ok((docs, silent))
}

/// Follows the file of note `id`'s tab, which did not answer while the tabs
/// were listed. Waits for it for as long as it takes, on a thread nobody waits
/// for. A tab that closed meanwhile, or whose file moved, is followed by
/// whatever did that.
fn follow_once_it_answers(state: &AppState, id: &str) {
    let row = |store: &BufferStore| {
        let doc = store.get(id).ok()?;
        (doc.status == BufferStatus::Active).then_some(doc)
    };
    let Some(seen) = row(&state.lock_store()) else {
        return;
    };
    let Some(path) = seen.source_path.as_deref() else {
        return;
    };
    let file = TabFile::at(path);
    let doc = {
        let store = state.lock_store();
        let Some(mut doc) = row(&store).filter(|doc| doc.source_path == seen.source_path) else {
            return;
        };
        take_what_is_on_disk(&store, &mut doc, &file);
        doc
    };
    follow_tab_file(state, &doc, file);
}

/// Puts what a look at the file of `doc`'s tab found on its row: the size it
/// has now, and the name it has on disk.
fn take_what_is_on_disk(store: &BufferStore, doc: &mut BufferDocument, file: &TabFile) {
    let Some(size) = file.size else {
        return;
    };
    if size != doc.size_bytes {
        doc.size_bytes = size;
        if let Err(e) = store.record_size(&doc.id, size) {
            tracing::debug!(buffer_id = %doc.id, error = %e, "the measured size was not recorded");
        }
    }
    if let Some(path) = file.name_on_disk(doc) {
        if let Err(e) = take_name_on_disk(store, doc, path) {
            tracing::debug!(buffer_id = %doc.id, error = %e, "the name on disk was not kept");
        }
    }
}

/// Starts following the file of `doc`'s tab, which may be written under the
/// path it leads to as well.
fn follow_tab_file(state: &AppState, doc: &BufferDocument, file: TabFile) {
    if let Some(leads_to) = file.leads_to {
        state.authorized_paths.record_blessed_source(leads_to);
    }
    state.follow_note_file(doc);
}

/// What a look at the path of a tab's file found, asked of the disk with the
/// store let go.
pub(crate) struct TabFile {
    /// The file's size, from a stat: `None` for a path that holds no file.
    pub size: Option<u64>,
    /// Whether nothing is at the path, which is not the same as a path the
    /// disk will not describe.
    pub is_missing: bool,
    /// Where the path leads, as the filesystem spells it.
    leads_to: Option<String>,
}

impl TabFile {
    pub(crate) fn at(path: &str) -> Self {
        let path = Path::new(path);
        let metadata = lookup::metadata(path);
        Self {
            is_missing: metadata
                .as_ref()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
            size: metadata
                .ok()
                .filter(std::fs::Metadata::is_file)
                .map(|metadata| metadata.len()),
            leads_to: crate::security::canonicalize_for_authorization(path).ok(),
        }
    }

    /// The path the file has on disk, when `doc`'s row has the same path in
    /// another case or another Unicode form.
    ///
    /// `None` for a path that leads anywhere else, which is a link: the tab
    /// stays on the path the person opened.
    pub(crate) fn name_on_disk(&self, doc: &BufferDocument) -> Option<String> {
        let recorded = doc.source_path.as_deref()?;
        self.leads_to
            .clone()
            .filter(|leads_to| leads_to != recorded && name_key(leads_to) == name_key(recorded))
    }
}

/// Puts the tab on `path`, the name its file has on disk, unless another tab
/// has that path already: no two tabs hold one.
///
/// A title that is the file's own name goes with it, and is written first: a
/// row cut off between the two still has the old path, and the next launch
/// does both again.
pub(crate) fn take_name_on_disk(
    store: &BufferStore,
    doc: &mut BufferDocument,
    path: String,
) -> Result<(), StorageError> {
    if store.find_active_by_source_path(&path)?.is_some() {
        return Ok(());
    }
    let name = crate::commands::notes::note_name(Path::new(&path));
    if doc.title != name && name_key(&doc.title) == name_key(&name) {
        store.rename(&doc.id, &name)?;
        doc.title = name;
    }
    store.update_source_path(&doc.id, &path)?;
    doc.source_path = Some(path);
    Ok(())
}

/// How long a closing tab waits for its file to say where its path leads. The
/// stamp of a save ages out by itself.
const STAMP_LIMIT: Duration = Duration::from_millis(250);

/// Drops the stamp the note's last save left, so a stamp cannot outlive the
/// tab that made it.
///
/// A note that never reached a file has nothing stamped. The stamp is keyed by
/// where the path leads, which the disk is asked with the store let go.
fn forget_ignore_stamp(state: &AppState, source_path: Option<&str>, context: &'static str) {
    let Some(path) = source_path.map(PathBuf::from) else {
        return;
    };
    let Some(resolved) = lookup::ask(Instant::now() + STAMP_LIMIT, move || {
        crate::watcher::handler::ignore_key_path(&path)
    }) else {
        return;
    };
    let key = jotra_core::watcher::ignore::source_key(&resolved);
    let mut ignore = recover_poison(state.watcher_ignore.lock(), context);
    ignore.remove(&key);
}

/// The file a row that just stopped being an open tab named, when no other
/// open tab shows it: the one whose write permission goes with the tab.
///
/// Asked under the store lock, after the row has moved; the blessing itself is
/// taken away once the lock is let go, since resolving the path asks the disk.
pub(crate) fn released_source(store: &BufferStore, source_path: Option<String>) -> Option<String> {
    let path = source_path?;
    match store.find_active_by_source_path(&path) {
        Ok(None) => Some(path),
        Ok(Some(_)) => None,
        Err(error) => {
            tracing::warn!(%error, "could not tell whether another tab shows a closed file");
            Some(path)
        }
    }
}

/// Takes away the write permission of every file in `released`, and answers
/// every `jotra --wait` that waited on them.
///
/// A closed tab's file is one the person has put away, and only an open tab
/// may write a file from outside the notes folder; reopening it blesses it
/// again.
pub(crate) fn revoke_released(state: &AppState, released: &[String]) {
    let taken = state.authorized_paths.revoke_blessed_sources(released);
    bless_what_is_open(state, taken);
    // A file put away is one a waiting `jotra --wait` is answered for.
    crate::instance::tabs_closed(state, released);
}

/// Blesses each of `paths` that an open tab shows: a file opened since the store
/// was let go, or one a closed row named by a path that now leads to it.
fn bless_what_is_open(state: &AppState, paths: Vec<String>) {
    let store = state.lock_store();
    for path in paths {
        if let Ok(Some(_)) = store.find_active_by_source_path(&path) {
            state.authorized_paths.record_blessed_source(path);
        }
    }
}

/// Takes the earlier versions of the file that went from `from` to `to` along
/// ([`jotra_storage::note_history::NoteHistoryStore::follow_move`]).
pub(crate) fn versions_follow(state: &AppState, from: &Path, to: &Path) {
    if let Err(error) = state.note_history.follow_move(from, to) {
        tracing::warn!(
            note = %jotra_storage::paths::file_name_only(&to.to_string_lossy()),
            %error,
            "the earlier versions of a file could not follow it to its new name"
        );
    }
}

/// Takes back the permission to write `from`, which a note's file has left for
/// another name: what stands there next is not the file the person opened. The
/// path may be held as it is spelled and as its folder leads to it.
pub(crate) fn release_left_path(state: &AppState, from: &Path) {
    let mut left = vec![from.to_string_lossy().into_owned()];
    if let (Some(folder), Some(name)) = (from.parent(), from.file_name()) {
        if let Ok(folder) = crate::security::canonicalize_root(folder) {
            left.push(folder.join(name).to_string_lossy().into_owned());
        }
    }
    let taken = state.authorized_paths.revoke_blessed_sources(&left);
    bless_what_is_open(state, taken);
}

/// IPC: closes one tab.
///
/// What the file held is forgotten with the tab. The record exists to answer
/// "did this change since Jotra last looked", and after a close Jotra has not
/// looked; keeping it would let a note edited elsewhere while its tab was
/// closed reopen without a word. So is the permission to write the file.
///
/// Waits for the note's turn, so a write still landing finishes before the
/// record of it is forgotten. What the close asks the disk comes last, with the
/// store and the turn let go. A file nobody named takes its name before all of
/// it, in a turn of its own ([`name_files_left`]).
pub fn close_buffer_inner(state: &AppState, id: &str) -> Result<(), String> {
    name_files_left(state, &[id.to_string()]);
    let turn = state.buffer_writes.turn(id);
    let (source_path, released) = {
        let store = state.lock_store();
        let doc = store.get(id).map_err(|e| e.to_string())?;
        // A note whose tab has been closed is one the person has already put
        // away, so its first line no longer renames its file unasked.
        if let Some(path) = doc.source_path.as_deref() {
            state.retitle_watch.closed(std::path::Path::new(path));
        }
        store.close(id).map_err(|e| e.to_string())?;
        let released = released_source(&store, doc.source_path.clone());
        (doc.source_path, released)
    };
    forget_open_file(state, id);
    drop(turn);
    revoke_released(state, released.as_slice());
    forget_ignore_stamp(
        state,
        source_path.as_deref(),
        "commands::buffer::close_buffer",
    );
    Ok(())
}

/// Drops what this process knows of the file behind note `id`, whose tab is
/// gone.
fn forget_open_file(state: &AppState, id: &str) {
    state.forget_disk_state(id);
    state.forget_source_record(id);
    state.file_tracking().told.forget(id);
    state.stop_following_note(id);
    state.preview_render_cache.release_buffer(id);
}

#[tauri::command]
pub async fn close_buffer<R: Runtime>(app: AppHandle<R>, id: String) -> Result<(), String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        close_buffer_inner(state, &id)
    })
    .await
}

/// [`close_buffer_inner`] for several tabs at once, each closed after its
/// note's turn.
pub fn close_buffers_inner(state: &AppState, ids: &[String]) -> Result<(), String> {
    name_files_left(state, ids);
    // One turn per note, taken in one order, so two closes of overlapping
    // sets cannot each hold a turn the other is waiting for.
    let mut order: Vec<&String> = ids.iter().collect();
    order.sort();
    order.dedup();
    let turns: Vec<Turn> = order
        .into_iter()
        .map(|id| state.buffer_writes.turn(id))
        .collect();
    let released: Vec<String> = {
        let store = state.lock_store();
        let mut sources = Vec::new();
        for id in ids {
            if let Ok(doc) = store.get(id) {
                if let Some(path) = doc.source_path.as_deref() {
                    state.retitle_watch.closed(std::path::Path::new(path));
                }
                sources.push(doc.source_path);
            }
        }
        store.close_many(ids).map_err(|e| e.to_string())?;
        sources
            .into_iter()
            .filter_map(|source| released_source(&store, source))
            .collect()
    };
    for id in ids {
        forget_open_file(state, id);
    }
    drop(turns);
    revoke_released(state, &released);
    Ok(())
}

#[tauri::command]
pub async fn close_buffers<R: Runtime>(app: AppHandle<R>, ids: Vec<String>) -> Result<(), String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        close_buffers_inner(state, &ids)
    })
    .await
}

pub fn delete_buffer_inner(state: &AppState, id: &str) -> Result<(), String> {
    let turn = state.buffer_writes.turn(id);
    delete_buffer_in_turn(state, &turn)
}

/// [`delete_buffer_inner`] for a caller already holding the note's turn.
pub(crate) fn delete_buffer_in_turn(state: &AppState, turn: &Turn) -> Result<(), String> {
    let id = turn.key();
    let (source_path, released) = {
        let store = state.lock_store();
        let source_path = store.get(id).ok().and_then(|doc| doc.source_path);
        store.delete(id).map_err(|e| e.to_string())?;
        let released = released_source(&store, source_path.clone());
        (source_path, released)
    };
    forget_open_file(state, id);
    revoke_released(state, released.as_slice());
    forget_ignore_stamp(
        state,
        source_path.as_deref(),
        "commands::buffer::delete_buffer",
    );
    Ok(())
}

#[tauri::command]
pub async fn delete_buffer<R: Runtime>(app: AppHandle<R>, id: String) -> Result<(), String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        delete_buffer_inner(state, &id)
    })
    .await
}

/// Deletes the rows of the closed tabs among `ids`, and with them any permission
/// to write the files they named that no open tab still holds. Answers the rows
/// that went.
///
/// A file that is open again keeps its row, which its tab saves through. The
/// store is held from the look at the rows until they have gone, so a file opened
/// at the same moment has the row it had or one of its own.
pub fn delete_closed_buffers_inner(
    state: &AppState,
    ids: &[String],
) -> Result<Vec<String>, String> {
    let named: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
    let (deleted, released) = {
        let store = state.lock_store();
        let mut closed = store
            .list_by_status(BufferStatus::History)
            .map_err(|e| e.to_string())?;
        closed.retain(|doc| named.contains(doc.id.as_str()));
        let deleted: Vec<String> = closed.iter().map(|doc| doc.id.clone()).collect();
        store.delete_many(&deleted).map_err(|e| e.to_string())?;
        let released: Vec<String> = closed
            .into_iter()
            .filter_map(|doc| released_source(&store, doc.source_path))
            .collect();
        (deleted, released)
    };
    revoke_released(state, &released);
    Ok(deleted)
}

/// IPC: [`delete_closed_buffers_inner`].
#[tauri::command]
pub async fn delete_closed_buffers<R: Runtime>(
    app: AppHandle<R>,
    ids: Vec<String>,
) -> Result<Vec<String>, String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        delete_closed_buffers_inner(state, &ids)
    })
    .await
}

#[tauri::command]
pub fn rename_buffer(state: State<'_, AppState>, id: String, title: String) -> Result<(), String> {
    let store = state.lock_store();
    store.rename(&id, &title).map_err(|e| e.to_string())
}

/// Records the language chosen for a buffer with Change Language, or clears
/// the choice with `None`, and answers the buffer as it now stands.
pub fn set_buffer_language_inner(
    state: &AppState,
    id: &str,
    language: Option<&str>,
) -> Result<BufferDocument, String> {
    jotra_core::buffer::language::validate_language_choice(language).map_err(|e| e.to_string())?;
    let store = state.lock_store();
    store
        .update_language(id, language)
        .map_err(|e| e.to_string())?;
    store.get(id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_buffer_language(
    state: State<'_, AppState>,
    id: String,
    language: Option<String>,
) -> Result<BufferDocument, String> {
    set_buffer_language_inner(&state, &id, language.as_deref())
}

/// Records where note `id` was left: the caret at `cursor_pos` and the line
/// at the top of the view starting at `scroll_pos`, both as offsets into the
/// document. A tab opened on the note again starts there.
pub fn set_buffer_view_position_inner(
    state: &AppState,
    id: &str,
    cursor_pos: u64,
    scroll_pos: u64,
) -> Result<(), String> {
    let store = state.lock_store();
    store
        .set_view_position(id, cursor_pos, scroll_pos)
        .map_err(|e| e.to_string())
}

/// IPC: [`set_buffer_view_position_inner`], on the blocking pool so a store
/// held by other work never holds the window.
#[tauri::command]
pub async fn set_buffer_view_position<R: Runtime>(
    app: AppHandle<R>,
    id: String,
    cursor_pos: u64,
    scroll_pos: u64,
) -> Result<(), String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        set_buffer_view_position_inner(state, &id, cursor_pos, scroll_pos)
    })
    .await
}

/// Keeps whether wrapping or highlighting is on for note `id`'s file, or clears
/// the choice with `None`: the file then does what it does by itself.
pub fn set_buffer_view_choice_inner(
    state: &AppState,
    id: &str,
    feature: ViewFeature,
    on: Option<bool>,
) -> Result<(), String> {
    state
        .lock_store()
        .set_view_choice(id, feature, on)
        .map_err(|e| e.to_string())
}

/// IPC: [`set_buffer_view_choice_inner`], on the blocking pool so a store held
/// by other work never holds the window.
#[tauri::command]
pub async fn set_buffer_view_choice<R: Runtime>(
    app: AppHandle<R>,
    id: String,
    feature: ViewFeature,
    on: Option<bool>,
) -> Result<(), String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        set_buffer_view_choice_inner(state, &id, feature, on)
    })
    .await
}

/// Keeps the open tabs in the order `ids` gives.
pub fn reorder_tabs_inner(state: &AppState, ids: &[String]) -> Result<(), String> {
    state
        .lock_store()
        .reorder_tabs(ids)
        .map_err(|e| e.to_string())
}

/// IPC: [`reorder_tabs_inner`], on the blocking pool so a store held by other
/// work never holds the window.
#[tauri::command]
pub async fn reorder_tabs<R: Runtime>(app: AppHandle<R>, ids: Vec<String>) -> Result<(), String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        reorder_tabs_inner(state, &ids)
    })
    .await
}

/// Code a reopen carries when the encoding asked for is not one Jotra reads.
pub const ERR_UNKNOWN_ENCODING: &str = "ERR_UNKNOWN_ENCODING";

/// Reads note `id`'s file in `encoding` and keeps that encoding for it: Reopen
/// with Encoding (ADR-049).
///
/// Only the row changes here. The tab then reloads through
/// [`read_buffer_content`], which reads the file in the encoding just
/// recorded, so the text, the record of what the file holds and the version
/// kept all come from that one read path. The byte order mark and the line
/// ending are taken from the bytes, as an open takes them.
///
/// The file is read before anything is recorded and outside the store lock.
/// An encoding the file is not text in is refused with the read code a tab
/// gets for that ([`read_failure_code`]), and the note keeps the encoding it
/// had.
pub fn reopen_with_encoding_inner(
    state: &AppState,
    id: &str,
    encoding: &str,
) -> Result<BufferDocument, String> {
    let _turn = state.buffer_writes.turn(id);
    let chosen = TextEncoding::from_label(encoding)
        .ok_or_else(|| format!("{ERR_UNKNOWN_ENCODING}: {encoding:?} is not an encoding"))?;
    let source_path = {
        let store = state.lock_store();
        let doc = store.get(id).map_err(|e| read_failure_message(&e))?;
        if doc.read_only {
            return Err(format!("{ERR_NOTE_READ_ONLY}: file {id} is read-only"));
        }
        doc.source_path
            .ok_or_else(|| format!("{ERR_READ_FILE_MISSING}: file {id} is on disk nowhere"))?
    };
    let size_bytes = std::fs::metadata(&source_path)
        .map_err(|e| format!("{}: {e}", io_read_failure_code(e.kind())))?
        .len();
    if let jotra_core::file_ops::FileOpenMode::Refused { .. } =
        jotra_core::file_ops::classify_size(size_bytes, false)
    {
        return Err(read_failure_message(&StorageError::FileTooLarge {
            size_bytes,
        }));
    }
    let bytes = std::fs::read(&source_path)
        .map_err(|e| format!("{}: {e}", io_read_failure_code(e.kind())))?;
    let chosen = chosen.with_bom_of(&bytes);
    let text = chosen
        .decode(&bytes)
        .map_err(|e| read_failure_message(&StorageError::from(e)))?;
    let ending = LineEnding::detect(&text);
    let known = KnownEncoding::of(&bytes, jotra_core::hash::sha256_bytes(&bytes), chosen);

    let store = state.lock_store();
    store
        .set_encoding(id, Some(chosen))
        .map_err(|e| read_failure_message(&e))?;
    store
        .set_line_ending(id, ending)
        .map_err(|e| read_failure_message(&e))?;
    // The choice is about these bytes, whatever they look like, and the reload
    // that follows reads them by it.
    store.remember_known_encoding(id, known);
    store.get(id).map_err(|e| read_failure_message(&e))
}

/// IPC: [`reopen_with_encoding_inner`].
#[tauri::command]
pub async fn reopen_with_encoding<R: Runtime>(
    app: AppHandle<R>,
    buffer_id: String,
    encoding: String,
) -> Result<BufferDocument, String> {
    run_blocking(app, ERR_READ_FAILED, move |state| {
        reopen_with_encoding_inner(state, &buffer_id, &encoding)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use jotra_core::notes::guard::{DiskState, SF_DATALESS};
    use std::time::SystemTime;

    fn io(kind: std::io::ErrorKind) -> StorageError {
        StorageError::Io(std::io::Error::new(kind, "from the filesystem"))
    }

    #[test]
    fn every_read_failure_carries_a_code() {
        use std::io::ErrorKind;
        let cases = [
            (io(ErrorKind::InvalidData), ERR_READ_NOT_UTF8),
            (io(ErrorKind::PermissionDenied), ERR_READ_PERMISSION_DENIED),
            (io(ErrorKind::ResourceBusy), ERR_READ_FILE_IN_USE),
            (io(ErrorKind::NotFound), ERR_READ_FILE_MISSING),
            (io(ErrorKind::TimedOut), ERR_READ_TIMED_OUT),
            (io(ErrorKind::Interrupted), ERR_READ_FAILED),
            (
                StorageError::FileTooLarge {
                    size_bytes: 600_000_000,
                },
                jotra_core::file_ops::ERR_OPEN_TOO_LARGE,
            ),
            (
                StorageError::Consistency {
                    message: "row and disk disagree".to_string(),
                },
                ERR_READ_FAILED,
            ),
        ];
        for (error, code) in cases {
            assert_eq!(read_failure_code(&error), code, "{error}");
            let message = read_failure_message(&error);
            assert!(
                message.starts_with(&format!("{code}: ")),
                "the code is not in front of the message: {message}"
            );
        }
    }

    #[test]
    fn the_utf8_failure_of_read_to_string_is_the_not_utf8_code() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("latin1.txt");
        std::fs::write(&file, b"caf\xe9").unwrap();
        let error = StorageError::from(std::fs::read_to_string(&file).unwrap_err());

        assert_eq!(read_failure_code(&error), ERR_READ_NOT_UTF8);
    }

    /// The description in a `Described` answer, or a panic naming what came
    /// back instead.
    fn described(answer: NoteDiskAnswer) -> DiskStateDto {
        match answer {
            NoteDiskAnswer::Described { disk } => disk,
            other => panic!("expected a described file, got {other:?}"),
        }
    }

    #[test]
    fn a_file_that_is_not_there_is_undescribed_rather_than_fileless() {
        // Undescribed, not `NoFile`: the note names a file and Jotra cannot
        // say what it holds, which is the answer the editor has to fail
        // closed on. `NoFile` means a new note, and reads clean.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone.md");
        assert_eq!(
            note_file_answer_of(&missing, None, |_| TextEncoding::utf8())
                .unwrap()
                .0,
            NoteDiskAnswer::Undescribed
        );
    }

    #[test]
    fn a_normal_file_reports_the_digest_and_the_length_of_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, b"one line\n").unwrap();

        let state = described(
            note_file_answer_of(&path, None, |_| TextEncoding::utf8())
                .unwrap()
                .0,
        );
        assert_eq!(state.hash, jotra_core::hash::sha256_hex(b"one line\n"));
        assert_eq!(state.size, 9);
        assert!(state.mtime_ms.is_some());
    }

    #[test]
    fn a_file_that_is_not_downloaded_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("evicted.md");
        std::fs::write(&path, b"placeholder").unwrap();

        assert_eq!(
            note_file_answer_of(&path, Some(SF_DATALESS), |_| TextEncoding::utf8())
                .unwrap()
                .0,
            NoteDiskAnswer::Undescribed
        );
    }

    #[test]
    fn a_crlf_file_reports_the_digest_its_writes_report() {
        // CodeMirror converts the line endings on load, so every write of the
        // document is the LF form and reports the LF digest. Reporting the raw
        // digest here would make every CRLF file read as changed on disk for
        // ever.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("windows.md");
        std::fs::write(&path, b"one\r\ntwo\r\n").unwrap();

        let state = described(
            note_file_answer_of(&path, None, |_| TextEncoding::utf8())
                .unwrap()
                .0,
        );
        assert_eq!(state.hash, jotra_core::hash::sha256_hex(b"one\ntwo\n"));
        assert_ne!(state.hash, jotra_core::hash::sha256_hex(b"one\r\ntwo\r\n"));
        // The length is the file's, not the normalised text's.
        assert_eq!(state.size, 10);
    }

    #[test]
    fn the_three_answers_carry_a_state_the_frontend_can_branch_on() {
        // The editor's fail-closed rule rests on telling a new note apart
        // from a file nobody could read, so the tag has to survive
        // serialisation and the two undescribable cases must not share a
        // name with the fileless one.
        let described = serde_json::to_value(NoteDiskAnswer::Described {
            disk: DiskStateDto {
                hash: "abc".to_string(),
                size: 3,
                mtime_ms: None,
            },
        })
        .unwrap();
        assert_eq!(described["state"], "described");
        assert_eq!(described["disk"]["hash"], "abc");

        assert_eq!(
            serde_json::to_value(NoteDiskAnswer::NoFile).unwrap()["state"],
            "no_file"
        );
        assert_eq!(
            serde_json::to_value(NoteDiskAnswer::Undescribed).unwrap()["state"],
            "undescribed"
        );
    }

    fn file_state(
        hash: jotra_core::hash::Sha256Digest,
        size: u64,
        mtime: Option<SystemTime>,
    ) -> NoteFileState {
        NoteFileState {
            comparison_hash: jotra_core::hash::digest_hex(hash),
            disk: DiskState { hash, size, mtime },
        }
    }

    #[test]
    fn the_dto_renders_the_digest_as_hex_and_the_time_in_milliseconds() {
        let dto = DiskStateDto::from(file_state(
            jotra_core::hash::sha256_bytes(b"jotra"),
            4,
            Some(UNIX_EPOCH + std::time::Duration::from_millis(1_500)),
        ));
        assert_eq!(dto.hash, jotra_core::hash::sha256_hex(b"jotra"));
        assert_eq!(dto.size, 4);
        assert_eq!(dto.mtime_ms, Some(1_500));
    }

    #[test]
    fn the_resolve_outcome_reaches_the_editor_with_the_names_it_reads() {
        let resolved = serde_json::to_value(ResolveOutcome {
            conflict_copy_path: Some("/notes/a (conflict 2026-09-05 10.00.00).md".to_string()),
            content: Some("what the file holds".to_string()),
            disk_hash: "abc".to_string(),
            unsaved: false,
        })
        .unwrap();
        assert_eq!(
            resolved["conflict_copy_path"],
            "/notes/a (conflict 2026-09-05 10.00.00).md"
        );
        assert_eq!(resolved["content"], "what the file holds");
        assert_eq!(resolved["disk_hash"], "abc");
        assert_eq!(resolved["unsaved"], false);

        // A tab that keeps its own text is told so by a null rather than by a
        // field that is not there: the editor branches on the value.
        let kept = serde_json::to_value(ResolveOutcome {
            conflict_copy_path: None,
            content: None,
            disk_hash: "abc".to_string(),
            unsaved: true,
        })
        .unwrap();
        assert!(kept["content"].is_null());
        assert!(kept["conflict_copy_path"].is_null());
        assert_eq!(kept["disk_hash"], "abc");
        assert_eq!(kept["unsaved"], true);
    }

    #[test]
    fn the_three_choices_deserialise_from_the_words_the_bar_sends() {
        for (word, expected) in [
            ("keep_mine", ChangeChoice::KeepMine),
            ("use_disk", ChangeChoice::UseDisk),
            ("keep_both", ChangeChoice::KeepBoth),
        ] {
            assert_eq!(
                serde_json::from_value::<ChangeChoice>(serde_json::Value::String(word.to_string()))
                    .unwrap(),
                expected
            );
        }
        assert!(
            serde_json::from_value::<ChangeChoice>(serde_json::Value::String(
                "keepMine".to_string()
            ))
            .is_err()
        );
    }

    #[test]
    fn a_time_the_filesystem_could_not_report_is_carried_as_none() {
        let dto = DiskStateDto::from(file_state(jotra_core::hash::sha256_bytes(b""), 0, None));
        assert_eq!(dto.mtime_ms, None);
    }
}
