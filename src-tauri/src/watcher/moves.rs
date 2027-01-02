//! What a watcher does about the file behind a tab moving or going away.
//!
//! The verdict is [`jotra_core::notes::identity::classify_delete`]'s; this is
//! the half that acts on it. A move has to reach the note's row before
//! anything else happens, because the row is where the next save reads its
//! destination from: a tab still pointing at the old path recreates a file the
//! user moved, which in a synced folder puts a duplicate on every device
//! (spec W4).
//!
//! It is a trait rather than a direct call because the watcher threads run
//! with a channel and a registry, not with the application. The production
//! implementation reaches the state through the app handle; the tests supply
//! one that records what it was told.

use jotra_core::text_encoding::TextEncoding;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use jotra_core::buffer::document::BufferStatus;
use jotra_core::hash::Sha256Digest;
use jotra_core::note_history::VersionKey;
use jotra_core::notes::guard::DiskState;
use jotra_core::notes::identity::{FileIdentity, IdentityProbe};
use jotra_core::notes::Writer;
use jotra_core::watcher::pending::RemovalHolds;
use jotra_storage::buffer_store::{EncodingRecord, MovedFile};
use jotra_storage::paths::file_name_only;
use jotra_storage::write_lock::WriteLock;
use tauri::{AppHandle, Manager};

use crate::poison::recover_poison;
use crate::state::AppState;

use super::handler::ignore_key_path;
use super::identity::PlatformIdentity;
use super::spelling::is_same_path;

/// The record of a tab's file, and what to do when it moves or goes.
///
/// Every method answers whether the news is new, so the same move seen by both
/// watchers costs the tab one message. A file inside the notes folder that was
/// opened from outside it is watched by both, and the batch deduplication each
/// watcher does is per watcher.
pub trait NoteFiles: Send + Sync {
    /// What the filesystem last called `note_id`'s file.
    fn identity_of(&self, note_id: &str) -> Option<FileIdentity>;

    /// Whether the note is open in a tab that is still on the file `path` was
    /// the path of.
    ///
    /// A watcher holding a removal is not told when the other one, or a
    /// command, takes the tab to another path, and the removal says nothing
    /// about the file the tab is on then. `true` with no record to ask.
    fn is_open_at(&self, _note_id: &str, _path: &Path) -> bool {
        true
    }

    /// Points the note at `to`, where its file is now.
    fn note_file_moved(&self, note_id: &str, from: &Path, to: &Path) -> MoveOutcome;

    /// Records that the note's file at `path` was deleted. `true` when this is
    /// news, which it is not for a tab that is on another file by now
    /// ([`Self::is_open_at`]).
    fn note_file_removed(&self, note_id: &str, path: &Path) -> bool;

    /// Records what the note's file is now, which is asked every time the tab
    /// hears its file changed: a write another program made replaced the file
    /// under the path, and the tab has to hold the new one's identity or its
    /// own next rename reads as a deletion. `true` when the file had been
    /// marked removed, which is a file that came back from the Trash.
    fn note_file_returned(&self, note_id: &str, path: &Path) -> bool;

    /// Records that another program changed the note's file, before the tab
    /// is told. What was granted to the document the file held goes with it:
    /// its preview-scripts opt-in lapses (ADR-043). Asked only for a change
    /// that is news to the tab, never for a write of Jotra's own.
    fn note_file_changed(&self, note_id: &str);

    /// The digest of what the note's file held the last time Jotra read or
    /// wrote it.
    ///
    /// What a modification report is measured against: a watcher can deliver
    /// the write a tab has already read, and the recorded digest is what says
    /// so ([`jotra_core::watcher::change_event::modification_is_news`]). It is
    /// not evidence of where a file went — a move is followed on the id and
    /// nothing else (ADR-033 §12).
    fn last_disk_state(&self, note_id: &str) -> Option<DiskState>;

    /// Whether Jotra has read the note's file or written it this session.
    ///
    /// A tab nobody has shown since the launch has nothing of its file yet and
    /// reads it when it is shown, so there is nothing a change could be told
    /// against.
    fn has_read(&self, note_id: &str) -> bool {
        self.last_disk_state(note_id).is_some()
    }

    /// The text encoding the note reads its file in (ADR-049), which is what
    /// the digest a tab is handed is taken over. UTF-8 when there is no row
    /// to ask.
    fn encoding_of(&self, _note_id: &str) -> TextEncoding {
        TextEncoding::utf8()
    }

    /// The text encoding the note reads `bytes` in, which another program left
    /// in its file ([`TextEncoding::following`]).
    fn encoding_since(&self, note_id: &str, bytes: &[u8]) -> TextEncoding {
        self.encoding_of(note_id).following(bytes)
    }

    /// Whether the note's file is marked as deleted, so a file at its path is
    /// one that came back and has to be read rather than recognised by its
    /// size and modification time.
    fn is_marked_removed(&self, _note_id: &str) -> bool {
        false
    }

    /// What wrote `bytes` into the file at `path`, when the version store's
    /// newest entry for that note holds exactly those bytes and names its
    /// writer. `None` with no application behind the record.
    ///
    /// A connected program's write keeps the text it landed as the note's
    /// newest version before the watcher reports the change, which is how a
    /// tab learns a program wrote what it is about to show (ADR-053).
    fn writer_of(&self, _path: &Path, _bytes: &[u8]) -> Option<Writer> {
        None
    }

    /// The notes folder as it is now, or `None` when there is no application
    /// behind this record.
    ///
    /// Read live rather than captured, because the folder can move under a
    /// session. It orders the candidates for a vanished file: with hard links
    /// the same file is honestly at more than one path, and the one inside the
    /// notes folder is the one to land on.
    fn notes_root(&self) -> Option<PathBuf>;
}

/// The probe and the record, which every watcher needs together.
#[derive(Clone)]
pub struct FileTracking {
    /// Reads what the filesystem calls a file.
    pub probe: Arc<dyn IdentityProbe>,
    /// Holds what Jotra knows about each tab's file.
    pub files: Arc<dyn NoteFiles>,
    /// Where the removals being held are published, so a save can wait for one
    /// rather than write to a path whose file may have moved.
    ///
    /// Shared with the application, which is the other end of the wait. A
    /// watcher with a registry of its own answers nobody, which is what
    /// [`FileTracking::untracked`] is.
    pub holds: Arc<RemovalHolds>,
    /// The changes the tabs have been told of, which every watcher and every
    /// command that tells a tab of one shares.
    pub told: Arc<ToldChanges>,
}

/// The changes to their files the tabs have been told of and have not taken.
///
/// Each is kept as the digest its tab last read or wrote, which is what the
/// file holds again when the other program takes the change back. A tab that
/// was told of nothing has nothing to hear then, and one that took the change
/// is measured against what it took.
#[derive(Debug, Default)]
pub struct ToldChanges(Mutex<HashMap<String, Sha256Digest>>);

impl ToldChanges {
    /// Records that `note_id`'s tab, which last read or wrote `read`, was told
    /// its file holds `on_disk`, or something that was not read.
    ///
    /// A file that is back from the Trash as its tab read it is told as a
    /// change too, and leaves none to take back.
    pub fn record(&self, note_id: &str, read: Sha256Digest, on_disk: Option<Sha256Digest>) {
        let mut told = recover_poison(self.0.lock(), "watcher::moves::ToldChanges::record");
        if on_disk == Some(read) {
            told.remove(note_id);
        } else {
            told.insert(note_id.to_string(), read);
        }
    }

    /// Whether the tab was told of a change away from `read` and not of the
    /// file holding it again.
    pub fn is_outstanding(&self, note_id: &str, read: Sha256Digest) -> bool {
        recover_poison(self.0.lock(), "watcher::moves::ToldChanges::is_outstanding").get(note_id)
            == Some(&read)
    }

    /// Ends the change away from `read`, and answers whether there was one to
    /// end: the caller that is told `true` is the one that tells the tab.
    pub fn take_back(&self, note_id: &str, read: Sha256Digest) -> bool {
        let mut told = recover_poison(self.0.lock(), "watcher::moves::ToldChanges::take_back");
        if told.get(note_id) != Some(&read) {
            return false;
        }
        told.remove(note_id);
        true
    }

    /// Drops what was recorded for `note_id`, whose tab took the change, wrote
    /// over it or closed.
    pub fn forget(&self, note_id: &str) {
        recover_poison(self.0.lock(), "watcher::moves::ToldChanges::forget").remove(note_id);
    }
}

impl FileTracking {
    /// The real probe with nothing behind it: a watcher that classifies moves
    /// but has nowhere to record them. What a test gets, and what production
    /// falls back to if the state is unreachable.
    pub fn untracked() -> Self {
        Self {
            probe: Arc::new(PlatformIdentity),
            files: Arc::new(NoNoteFiles),
            holds: Arc::new(RemovalHolds::new()),
            told: Arc::default(),
        }
    }

    /// Tracking backed by the running application.
    pub fn of_app(app: AppHandle) -> Self {
        let (holds, encodings) = {
            let state = app.state::<AppState>();
            let encodings = state.lock_store().encoding_record();
            (state.removal_holds.clone(), encodings)
        };
        Self {
            probe: Arc::new(PlatformIdentity),
            files: Arc::new(AppNoteFiles { app, encodings }),
            holds,
            told: Arc::default(),
        }
    }

    /// Tracking backed by a state held directly, which is how a test drives
    /// the watchers without an application around them.
    ///
    /// The reference is weak: the state owns the tracking, and a strong one
    /// would keep it alive forever.
    pub fn of_state(state: &Arc<AppState>) -> Self {
        Self {
            probe: Arc::new(PlatformIdentity),
            files: Arc::new(SharedNoteFiles {
                state: Arc::downgrade(state),
                encodings: state.lock_store().encoding_record(),
            }),
            holds: state.removal_holds.clone(),
            told: Arc::default(),
        }
    }
}

/// Nothing recorded and nothing applied. Every verdict is news, so a watcher
/// with no state behind it still tells the tab what it saw. A file that
/// returned is the exception: with nothing recorded there was no removal mark
/// to clear and no identity to re-read, so the answer is `false`.
pub struct NoNoteFiles;

impl NoteFiles for NoNoteFiles {
    fn identity_of(&self, _note_id: &str) -> Option<FileIdentity> {
        None
    }

    fn note_file_moved(&self, _note_id: &str, _from: &Path, _to: &Path) -> MoveOutcome {
        MoveOutcome::Followed
    }

    fn note_file_removed(&self, _note_id: &str, _path: &Path) -> bool {
        true
    }

    fn note_file_returned(&self, _note_id: &str, _path: &Path) -> bool {
        false
    }

    fn note_file_changed(&self, _note_id: &str) {}

    fn last_disk_state(&self, _note_id: &str) -> Option<DiskState> {
        None
    }

    /// Nothing says what a tab has read, and every verdict is news.
    fn has_read(&self, _note_id: &str) -> bool {
        true
    }

    fn notes_root(&self) -> Option<PathBuf> {
        None
    }
}

/// The records the running application keeps.
struct AppNoteFiles {
    app: AppHandle,
    encodings: Arc<EncodingRecord>,
}

impl NoteFiles for AppNoteFiles {
    fn identity_of(&self, note_id: &str) -> Option<FileIdentity> {
        identity_of_note(&self.app.state::<AppState>(), note_id)
    }

    fn is_open_at(&self, note_id: &str, path: &Path) -> bool {
        while_open_at(&self.app.state::<AppState>(), note_id, path, || true)
    }

    fn note_file_moved(&self, note_id: &str, from: &Path, to: &Path) -> MoveOutcome {
        apply_move(&self.app.state::<AppState>(), note_id, from, to)
    }

    fn note_file_removed(&self, note_id: &str, path: &Path) -> bool {
        apply_removal(&self.app.state::<AppState>(), note_id, path)
    }

    fn note_file_returned(&self, note_id: &str, path: &Path) -> bool {
        apply_return(&self.app.state::<AppState>(), note_id, path)
    }

    fn note_file_changed(&self, note_id: &str) {
        crate::commands::preview::lapse_scripts_opt_in_now(&self.app.state::<AppState>(), note_id);
    }

    fn last_disk_state(&self, note_id: &str) -> Option<DiskState> {
        self.app.state::<AppState>().disk_state(note_id)
    }

    fn encoding_of(&self, note_id: &str) -> TextEncoding {
        encoding_of_note(&self.app.state::<AppState>(), note_id)
    }

    fn encoding_since(&self, note_id: &str, bytes: &[u8]) -> TextEncoding {
        let recorded = self.encoding_of(note_id);
        self.encodings
            .evidence(note_id)
            .encoding_since(recorded, bytes)
    }

    fn is_marked_removed(&self, note_id: &str) -> bool {
        self.app.state::<AppState>().is_removed_on_disk(note_id)
    }

    fn writer_of(&self, path: &Path, bytes: &[u8]) -> Option<Writer> {
        writer_of_file(&self.app.state::<AppState>(), path, bytes)
    }

    fn notes_root(&self) -> Option<PathBuf> {
        Some(self.app.state::<AppState>().notes_root())
    }
}

/// The same records reached through a state held directly rather than through
/// an application, which is what a test drives the watchers with.
///
/// Weak, so the state owning the tracking is still droppable. A state that has
/// gone answers nothing, which reads the same as no tab being open.
struct SharedNoteFiles {
    state: std::sync::Weak<AppState>,
    encodings: Arc<EncodingRecord>,
}

impl NoteFiles for SharedNoteFiles {
    fn identity_of(&self, note_id: &str) -> Option<FileIdentity> {
        let state = self.state.upgrade()?;
        identity_of_note(&state, note_id)
    }

    fn is_open_at(&self, note_id: &str, path: &Path) -> bool {
        self.state
            .upgrade()
            .is_some_and(|state| while_open_at(&state, note_id, path, || true))
    }

    fn note_file_moved(&self, note_id: &str, from: &Path, to: &Path) -> MoveOutcome {
        match self.state.upgrade() {
            Some(state) => apply_move(&state, note_id, from, to),
            // Nothing is left to move the note in, and nothing is left to tell
            // either, so the failure answer costs no message.
            None => MoveOutcome::Failed,
        }
    }

    fn note_file_removed(&self, note_id: &str, path: &Path) -> bool {
        match self.state.upgrade() {
            Some(state) => apply_removal(&state, note_id, path),
            None => false,
        }
    }

    fn note_file_returned(&self, note_id: &str, path: &Path) -> bool {
        match self.state.upgrade() {
            Some(state) => apply_return(&state, note_id, path),
            None => false,
        }
    }

    fn note_file_changed(&self, note_id: &str) {
        if let Some(state) = self.state.upgrade() {
            crate::commands::preview::lapse_scripts_opt_in_now(&state, note_id);
        }
    }

    fn last_disk_state(&self, note_id: &str) -> Option<DiskState> {
        self.state.upgrade()?.disk_state(note_id)
    }

    fn encoding_of(&self, note_id: &str) -> TextEncoding {
        self.state
            .upgrade()
            .map_or_else(TextEncoding::utf8, |state| {
                encoding_of_note(&state, note_id)
            })
    }

    fn encoding_since(&self, note_id: &str, bytes: &[u8]) -> TextEncoding {
        let recorded = self.encoding_of(note_id);
        self.encodings
            .evidence(note_id)
            .encoding_since(recorded, bytes)
    }

    fn is_marked_removed(&self, note_id: &str) -> bool {
        self.state
            .upgrade()
            .is_some_and(|state| state.is_removed_on_disk(note_id))
    }

    fn writer_of(&self, path: &Path, bytes: &[u8]) -> Option<Writer> {
        let state = self.state.upgrade()?;
        writer_of_file(&state, path, bytes)
    }

    fn notes_root(&self) -> Option<PathBuf> {
        Some(self.state.upgrade()?.notes_root())
    }
}

/// What wrote `bytes` into the note at `path`, as the version store records
/// it. Reads the store only; never the buffer store, and never the file.
///
/// A writer keeps the version of what it landed before it lets go of the data
/// folder's write lock. Bytes with no version yet are asked about again once
/// the lock is had, so a version kept slower than the watcher's window still
/// names its writer, and bytes nobody versions cost one more read.
pub(crate) fn writer_of_file(state: &AppState, path: &Path, bytes: &[u8]) -> Option<Writer> {
    let key = state.note_history.key_for(path)?;
    let digest = jotra_core::hash::sha256_bytes(bytes);
    stored_writer(state, &key, digest, path).or_else(|| {
        let _held = WriteLock::in_data_folder(&state.jotra_dir).hold()?;
        stored_writer(state, &key, digest, path)
    })
}

/// The writer the version store records for `digest` as the note's newest
/// version, or `None` when it records none or could not be read.
fn stored_writer(
    state: &AppState,
    key: &VersionKey,
    digest: Sha256Digest,
    path: &Path,
) -> Option<Writer> {
    match state.note_history.writer_of(key, digest) {
        Ok(stored) => stored.as_deref().and_then(Writer::from_stored),
        Err(error) => {
            tracing::warn!(
                note = %file_name_only(&path.to_string_lossy()),
                %error,
                "who changed the note could not be read"
            );
            None
        }
    }
}

/// What the filesystem last called the note's file.
fn identity_of_note(state: &AppState, note_id: &str) -> Option<FileIdentity> {
    state.source_identity(note_id)
}

/// Runs `act` while `note_id`'s tab is on the file `path` was the path of.
/// `false`, with nothing run, for a tab that is not.
///
/// The folders the open files are followed in say where a tab is
/// ([`super::open_files::OpenFileRegistry::while_open_at`]): a move, a rename
/// and a closing tab all reach them, asking them waits for no store, and nothing
/// takes the tab to another file while `act` runs. With none followed there is
/// nothing to ask, and the tab is taken to be where it was.
fn while_open_at(state: &AppState, note_id: &str, path: &Path, act: impl FnOnce() -> bool) -> bool {
    let Some(registry) = state.open_file_registry() else {
        return act();
    };
    // As it was delivered too: a folder on it can have become a link since.
    registry.while_open_at(note_id, &[&ignore_key_path(path), path], act)
}

/// The text encoding the note's row reads its file in, UTF-8 for a row that
/// names none or cannot be read. Read through [`AppState::tab_rows`], never
/// the store's lock.
pub(crate) fn encoding_of_note(state: &AppState, note_id: &str) -> TextEncoding {
    match state.tab_rows.encoding(note_id) {
        Ok(encoding) => encoding.unwrap_or_else(TextEncoding::utf8),
        Err(error) => {
            tracing::warn!(note = %note_id, %error, "a tab's encoding could not be read");
            TextEncoding::utf8()
        }
    }
}

/// What became of a note whose file was found at another path.
///
/// The answers are different messages for the tab, which is why a bare `false`
/// was not enough: it read the same for a tab already on the destination,
/// which needs no message, and for a move that could not be applied, where
/// saying nothing leaves the tab writing to a path its file left.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum MoveOutcome {
    /// The note is on the new path now and the tab has not heard it yet.
    Followed,
    /// The note was already on the new path, which is one move seen by both
    /// watchers. The tab heard it the first time.
    AlreadyThere,
    /// Another tab has a file open at the new path, this one by now, so the
    /// note was left where it was: a file is one open note, and two tabs on it
    /// would each save over the other. The path is the one that tab holds.
    OntoOpenNote(PathBuf),
    /// The move could not be applied. The tab still names a path its file is
    /// not at.
    Failed,
}

/// Moves the note onto `to`: the row, its name, the index entry, the record of
/// what the file held, the write blessing and the folder watch.
///
/// The store lock is released before the folder watch is taken. The save path
/// takes them in that order — a first save attaches a file and then follows it
/// — so taking them the other way round here is how a watcher thread and a
/// keystroke deadlock. The text the index records for the file is read before
/// the store is taken, and so is everything else the index needs to know of the
/// two paths (ADR-047). A row that is on a third path by the time the store is
/// taken is looked at again.
///
/// The bytes did not move, so the record of what Jotra last read or wrote
/// stays as it is, size and modification time with it. Reading again would
/// fetch the whole file in a sync folder for an answer already in hand, and
/// taking the size and time from the file now would vouch for a change another
/// program made before the move that no watcher reported.
///
/// [`MoveOutcome::AlreadyThere`] when the row was already there, which is what
/// keeps one move seen by two watchers from telling the tab twice.
/// [`MoveOutcome::OntoOpenNote`] when another tab has the destination open,
/// which is asked again under the hold of the store the row moves in: a tab
/// can open on it while the text is read.
fn apply_move(state: &AppState, note_id: &str, from: &Path, to: &Path) -> MoveOutcome {
    let Some(destination) = to.to_str() else {
        tracing::warn!(
            path = %file_name_only(&to.to_string_lossy()),
            "a file moved to a path that cannot be recorded"
        );
        return MoveOutcome::Failed;
    };
    let left = loop {
        let (doc, notes_root) = {
            let store = state.lock_store();
            let Ok(doc) = store.get(note_id) else {
                return MoveOutcome::Failed;
            };
            (doc, store.notes_root().map(Path::to_path_buf))
        };
        if doc.source_path.as_deref() == Some(destination) {
            return MoveOutcome::AlreadyThere;
        }
        if let Some(open) = other_note_open_at(state, note_id, to) {
            return left_to_the_open_note(note_id, to, open);
        }
        let old_path = doc.source_path.as_deref().map(Path::new);
        let moved = notes_root
            .map(|root| MovedFile::between(&root, old_path, to))
            .unwrap_or_default();
        let text = jotra_storage::buffer_store::indexable_text_at(&doc, to);

        let store = state.lock_store();
        let Ok(now) = store.get(note_id) else {
            return MoveOutcome::Failed;
        };
        if now.source_path.as_deref() == Some(destination) {
            return MoveOutcome::AlreadyThere;
        }
        if now.source_path != doc.source_path {
            continue;
        }
        match store.find_active_by_source_path(destination) {
            Ok(Some(open)) if open.id != note_id => {
                return left_to_the_open_note(note_id, to, to.to_path_buf());
            }
            _ => {}
        }
        if let Err(e) = store.move_to_file(
            note_id,
            destination,
            &crate::commands::notes::note_name(to),
            &moved,
            &text,
        ) {
            tracing::warn!(note = %note_id, error = %e, "a note's row could not follow its file");
            return MoveOutcome::Failed;
        }
        break doc.source_path;
    };
    if let Some(before) = left.as_deref() {
        forget_old_spelling(state, before);
        state.retitle_watch.moved(Path::new(before), to);
        state.retitle_watch.changed_outside(to);
    }
    crate::commands::buffer::versions_follow(state, from, to);
    crate::commands::buffer::release_left_path(state, from);
    if let Ok(canonical) = crate::security::canonicalize_for_authorization(to) {
        state.authorized_paths.record_blessed_source(canonical);
    }
    state.follow_note_path(note_id, to);
    state.observe_source_file(note_id, to);
    crate::instance::tab_moved(state, from, to);
    tracing::info!(
        note = %note_id,
        from = %file_name_only(&from.to_string_lossy()),
        to = %file_name_only(&to.to_string_lossy()),
        "a tab's file moved and the tab followed it"
    );
    MoveOutcome::Followed
}

/// The path another open note than `note_id` holds `path` by, when one does.
///
/// A path that differs from it only in case is that file where it leads to it,
/// which is asked of the filesystem with the store let go.
fn other_note_open_at(state: &AppState, note_id: &str, path: &Path) -> Option<PathBuf> {
    let open = match state.lock_store().list_by_status(BufferStatus::Active) {
        Ok(open) => open,
        Err(error) => {
            tracing::warn!(note = %note_id, %error, "the open files could not be listed");
            return None;
        }
    };
    open.into_iter()
        .filter(|doc| doc.id != note_id)
        .filter_map(|doc| doc.source_path.map(PathBuf::from))
        .find(|held| {
            held == path
                || (is_same_path(held, path) && ignore_key_path(held) == ignore_key_path(path))
        })
}

/// [`MoveOutcome::OntoOpenNote`], said in the log with what it means for the
/// tab that stays behind.
fn left_to_the_open_note(note_id: &str, to: &Path, open: PathBuf) -> MoveOutcome {
    tracing::info!(
        note = %note_id,
        to = %file_name_only(&to.to_string_lossy()),
        "a tab's file was moved onto one another tab has open"
    );
    MoveOutcome::OntoOpenNote(open)
}

/// Drops the index entry under a name that changed only in case.
///
/// The old spelling still leads to the file there, so the index looks it up
/// under the new one and never meets the entry the old one was kept under.
/// Outside any hold of the store: this waits for the index's writer.
fn forget_old_spelling(state: &AppState, before: &str) {
    if !state.is_within_notes(before)
        || jotra_storage::notes_index::index_key(Path::new(before)) == before
    {
        return;
    }
    if let Err(error) = state.notes_index.forget_key(before) {
        tracing::warn!(
            note = %file_name_only(before),
            %error,
            "a note's old name could not be taken out of the index"
        );
    }
}

/// Records that the note's file was deleted. `false` when it was already
/// marked, so one delete costs the tab one message, and when no tab is on the
/// file that `path` was the path of any more, which marks nothing.
///
/// A tab is taken to another path before the file there is looked at
/// ([`apply_move`]), so a mark made on the old one while the other watcher
/// follows the file comes off with that look.
fn apply_removal(state: &AppState, note_id: &str, path: &Path) -> bool {
    let news = while_open_at(state, note_id, path, || state.mark_removed_on_disk(note_id));
    if news {
        tracing::info!(
            note = %note_id,
            path = %file_name_only(&path.to_string_lossy()),
            "a tab's file was deleted; the tab keeps its text and writes nothing"
        );
    }
    news
}

/// Records what the note's file is now, every time the tab hears its file
/// changed. `true` only when it had been marked removed, which is a file that
/// came back from the Trash.
///
/// The reading happens whatever the answer to that second question is, and
/// that is the point of it. Somebody else's write is a rename over the target
/// on nearly every editor and every sync client, so the file behind the tab is
/// a different file afterwards while the path is unchanged. A tab still
/// holding the id of the replaced file reads its own next rename as a
/// deletion, marks itself removed, and refuses every later save over a file
/// that is sitting at its new path.
fn apply_return(state: &AppState, note_id: &str, path: &Path) -> bool {
    let was_removed = state.is_removed_on_disk(note_id);
    state.observe_source_file(note_id, path);
    if was_removed {
        tracing::info!(
            note = %note_id,
            path = %file_name_only(&path.to_string_lossy()),
            "a tab's file is back; the tab is writing to it again"
        );
    }
    was_removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use jotra_core::hash::sha256_bytes;

    #[test]
    fn a_change_is_taken_back_once_and_by_the_bytes_its_tab_read() {
        let told = ToldChanges::default();
        let (read, taken) = (sha256_bytes(b"as read"), sha256_bytes(b"another branch"));
        assert!(!told.take_back("note-1", read), "told of nothing yet");

        told.record("note-1", read, Some(taken));
        assert!(told.is_outstanding("note-1", read));
        assert!(!told.is_outstanding("note-2", read));
        assert!(
            !told.take_back("note-1", taken),
            "a tab that took the change is measured against what it took"
        );

        assert!(told.take_back("note-1", read));
        assert!(!told.is_outstanding("note-1", read));
        assert!(!told.take_back("note-1", read), "told once");
    }

    #[test]
    fn a_file_back_as_its_tab_read_it_leaves_no_change_to_take_back() {
        let told = ToldChanges::default();
        let read = sha256_bytes(b"as read");
        told.record("note-1", read, None);
        assert!(told.is_outstanding("note-1", read), "nobody read the file");

        told.record("note-1", read, Some(read));

        assert!(!told.is_outstanding("note-1", read));
    }

    #[test]
    fn a_closed_tab_has_no_change_to_take_back() {
        let told = ToldChanges::default();
        let read = sha256_bytes(b"as read");
        told.record("note-1", read, None);

        told.forget("note-1");

        assert!(!told.take_back("note-1", read));
    }
}
