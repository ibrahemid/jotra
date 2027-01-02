use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use jotra_core::file_ops::{FileOpenMode, THRESHOLD_NORMAL_BYTES};

use chrono::{DateTime, Utc};
use jotra_core::buffer::document::{BufferDocument, BufferStatus, ViewFeature};
use jotra_core::hash::{digest_from_hex, digest_hex, Sha256Digest};
use jotra_core::notes::containment::lookup;
use jotra_core::notes::guard::{is_not_downloaded, DiskState};
use jotra_core::notes::line_ending::LineEnding;
use jotra_core::notes::links::name_key;
use jotra_core::notes::WriteOrigin;
use jotra_core::preview::scripts::{opt_in_carries_over_write, opt_in_standing, OptInStanding};
use jotra_core::recovery::UnsavedText;
use jotra_core::text_encoding::{KnownEncoding, OwnedText, TextEncoding};
use rusqlite::Connection;
use tracing::{info, warn};

use crate::database::queries;
use crate::errors::{StorageError, StorageResult};
use crate::guarded::{
    write_note_guarded, write_recovered_copy, ConflictPolicy, DiskRead, GuardedWrite, WriteCapture,
    WriteOutcome,
};
use crate::maintenance::{self, DatabaseStats, MaintenanceOutcome};
use crate::note_history::NoteHistoryStore;
use crate::notes_index::{self, NoteToIndex};
use crate::paths::file_name_only;
use crate::recovery::dirty_shutdown::check_dirty_shutdown;
use crate::recovery::journal::{text_hash, JournalRead, UnsavedJournal};
use crate::recovery::legacy::{carry_over_legacy_snapshots, LegacyCarryOver};
use crate::recovery::snapshot::SnapshotManager;
use crate::write_lock::WriteLock;

/// Called with a path and the bytes about to land on it, immediately before
/// every write this module performs.
///
/// The adapter passes one so a write of Jotra's own is stamped in the watcher's
/// ignore set before it happens; without it, the folder's watcher reads the
/// write as somebody else's edit. `None` for a caller with no watcher, which
/// is every test and the CLI.
pub type BeforeWrite<'a> = Option<&'a dyn Fn(&Path, &[u8])>;

/// How a path's filesystem flags are read, for the check that keeps Jotra from
/// pulling an evicted file down (`SF_DATALESS`, ADR-028 §5).
///
/// `None` asks the filesystem, which is what the app does. A test passes one
/// so it can exercise the flag on a machine where the flag cannot be set.
pub type DatalessProbe<'a> = Option<&'a dyn Fn(&Path) -> Option<u32>>;

/// What became of the text a relaunch took from the unsaved-text journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveredText {
    /// The file already held this text, or had never been written at all, and
    /// holds it now.
    Restored(DiskState),
    /// The file held something Jotra never saw, or its bytes are not on this
    /// machine, so nothing was written where it was and the recovered text was
    /// written beside it.
    SetAside {
        /// What the note's file holds, which is not the recovered text.
        /// `None` for a file that was never read: an evicted one, or one over
        /// the size Jotra opens without asking.
        on_disk: Option<DiskState>,
        /// Where the recovered text went instead.
        copy: PathBuf,
    },
}

impl RecoveredText {
    /// What the note's file holds, when that was established.
    ///
    /// The caller records this as the tab's disk state, so the first save
    /// after a relaunch is measured against the file. `None` records nothing,
    /// which leaves that first save to read the file itself — the honest
    /// outcome for a file Jotra deliberately did not open.
    pub fn disk_state(&self) -> Option<DiskState> {
        match self {
            Self::Restored(state) => Some(*state),
            Self::SetAside { on_disk, .. } => *on_disk,
        }
    }
}

/// Why a tab was handed the text it is not known to hold yet.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Handed {
    /// The text is back in the tab that typed it.
    Back,
    /// The text is offered to the person ([`UnsavedText::offered`]).
    AsAnOffer,
}

/// Persistence facade over note metadata and the files the notes live in.
///
/// The store owns a SQLite connection plus the retired mirror directory.
/// Metadata lives in the database; the text lives in the file named by
/// `source_path`, and that file is the only copy of it (ADR-028 §1). A row
/// with no `source_path` is a note that has not reached a file yet: it reads
/// as empty and cannot be written until one is attached.
///
/// `buffers_dir` no longer holds note text. It survives so the notes
/// migration can read what 0.3.5 left there and the consistency pass can
/// report anything it failed to clear.
pub struct BufferStore {
    conn: Connection,
    buffers_dir: PathBuf,
    /// The folder whose files the notes index holds (ADR-028 section 7).
    ///
    /// `None` until the adapter names it, which is the case in tests and
    /// one-shot tools that have no notes folder. A save then leaves the index
    /// alone and [`notes_index::reconcile`] owns it outright, so a store with
    /// no notes folder can never index a file that is not a note.
    notes_root: Option<PathBuf>,
    /// Where the text a write replaces, and the text it lands, are kept.
    ///
    /// `None` until the adapter hands one over, which is every test that is
    /// not about versions and every process that is not the app: the command
    /// line and the MCP server write notes without writing any database of
    /// the app's (ADR-031, and §4's one-writer rule for each SQLite file).
    history: Option<Arc<NoteHistoryStore>>,
    /// The data folder's write lock, which `jotra mcp` holds across the same
    /// compare and rename a save does ([`crate::write_lock`]).
    ///
    /// `None` until the adapter hands one over: a test, and a store no other
    /// process writes beside.
    write_lock: Option<WriteLock>,
    /// The notes index the app holds, which every write to the index goes
    /// through (ADR-036 section 7).
    ///
    /// `None` in tests and tools that have no store: the index is then written
    /// through this store's own connection.
    notes_index: Option<Arc<notes_index::NotesIndexStore>>,
    /// Whether this store has recorded its session as running
    /// ([`Self::mark_session_running`]).
    session_marked_running: bool,
    /// Each note's text this session wrote beside the note as a dated copy,
    /// as `(note id, text hash)` ([`Self::remember_text_written_beside`]).
    texts_written_beside: HashSet<(String, String)>,
    /// The hash of the text of each note the person last had copied to another
    /// file this session ([`Self::remember_copied_text`]).
    copied_texts: HashMap<String, String>,
    /// How often the editor handed over or dropped the text of each note's tab
    /// this session ([`Self::handovers`]).
    handovers: HashMap<String, u64>,
    /// The notes whose tab was handed text it is not known to hold yet
    /// ([`Self::hand_back_unsaved_text`], [`Self::offer_unsaved_text`]).
    handed_back: RefCell<HashMap<String, Handed>>,
    /// The digest of the bytes each note's tab was last read from or written
    /// as this session, which its unsaved text is typed over.
    tab_bytes: RefCell<HashMap<String, Sha256Digest>>,
    /// What tells each note's encoding beside its row
    /// ([`Self::encoding_evidence`]).
    encoding_record: Arc<EncodingRecord>,
    /// Whether a thread panicked while it held this store
    /// ([`Self::mark_held_through_a_panic`]).
    held_through_a_panic: bool,
}

impl BufferStore {
    /// Constructs a store over the given connection and mirror directory.
    pub fn new(conn: Connection, buffers_dir: PathBuf) -> Self {
        Self {
            conn,
            buffers_dir,
            notes_root: None,
            history: None,
            write_lock: None,
            notes_index: None,
            session_marked_running: false,
            texts_written_beside: HashSet::new(),
            copied_texts: HashMap::new(),
            handovers: HashMap::new(),
            handed_back: RefCell::default(),
            tab_bytes: RefCell::default(),
            encoding_record: Arc::default(),
            held_through_a_panic: false,
        }
    }

    /// Records that a thread panicked while it held this store. From then on,
    /// for as long as the store lives, [`Self::check_preview_scripts`] answers
    /// off and [`Self::enable_preview_scripts`] fails: a lock a panic poisoned
    /// fails closed where it guards script execution, however its other work
    /// goes on (ADR-045).
    pub fn mark_held_through_a_panic(&mut self) {
        self.held_through_a_panic = true;
    }

    /// Whether [`Self::mark_held_through_a_panic`] was called on this store.
    pub fn was_held_through_a_panic(&self) -> bool {
        self.held_through_a_panic
    }

    /// Names the folder whose files this store keeps in the notes index.
    ///
    /// Jotra's own writes are stamped into the watcher's ignore set before they
    /// land, so the notes watcher never sees them: without this the note a user
    /// just typed would stay unfindable until the next launch reconciled the
    /// folder. Set once, at startup, from the resolved notes folder.
    pub fn set_notes_root(&mut self, root: PathBuf) {
        self.notes_root = Some(root);
    }

    /// The folder whose files this store keeps in the notes index, `None` for
    /// a store that was named none.
    pub fn notes_root(&self) -> Option<&Path> {
        self.notes_root.as_deref()
    }

    /// Names the store that keeps what a note used to hold (spec H1).
    ///
    /// Set once, at startup, by the app. A store without one saves exactly as
    /// it did before and keeps no versions.
    pub fn set_history(&mut self, history: Arc<NoteHistoryStore>) {
        self.history = Some(history);
    }

    /// Names the data folder's write lock, which every save and restore holds
    /// across its last read of the file and its rename (AM-40).
    ///
    /// Set once, at startup, by the app.
    pub fn set_write_lock(&mut self, lock: WriteLock) {
        self.write_lock = Some(lock);
    }

    /// Names the notes index the app holds, so a save's index write goes
    /// through its one writer and keeps the names it holds in memory current.
    ///
    /// Set once, at startup, by the app. A save then holds the index's writer
    /// for that one note, and a walk running at the time lets it in between
    /// two files.
    pub fn set_notes_index(&mut self, index: Arc<notes_index::NotesIndexStore>) {
        self.notes_index = Some(index);
    }

    /// Returns the path to the retired mirror directory.
    pub fn buffers_dir(&self) -> &Path {
        &self.buffers_dir
    }

    /// Borrows the store's connection for the one-time passes that need to
    /// reach the database directly (the notes migration and the rollback
    /// bookkeeping beside it). Crate-internal: outside callers go through the
    /// facade.
    pub(crate) fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Counts one launch against the pre-migration copy of the database and
    /// deletes it once it has survived `keep_launches` of them (ADR-028 §4).
    pub fn age_out_rollback_copy(&self, keep_launches: u32) -> StorageResult<bool> {
        crate::rollback::age_out_rollback_copy(&self.conn, keep_launches)
    }

    /// Inserts a new buffer row into the database.
    ///
    /// The search index is keyed by file path now, not by row (ADR-028
    /// section 7), so a row on its own indexes nothing: a new note enters the
    /// index when its file is written, through [`Self::save_to_source`] or the
    /// reconcile walk.
    ///
    /// An open note's tab goes after the others.
    pub fn insert(&self, doc: &BufferDocument) -> StorageResult<()> {
        queries::insert_buffer(&self.conn, doc)?;
        queries::place_tab_last(&self.conn, &doc.id)
    }

    /// Reads a buffer row by id.
    pub fn get(&self, id: &str) -> StorageResult<BufferDocument> {
        queries::get_buffer(&self.conn, id)
    }

    /// Reads a buffer row by id, answering `None` when there is no row: a
    /// note removed from history, whose unsaved text the journal can still
    /// hold (ADR-044 §3).
    pub fn find(&self, id: &str) -> StorageResult<Option<BufferDocument>> {
        queries::find_buffer(&self.conn, id)
    }

    /// Marks the buffer as history and stamps its `closed_at`.
    pub fn close(&self, id: &str) -> StorageResult<()> {
        queries::close_buffer(&self.conn, id)
    }

    /// Closes every buffer listed in `ids` inside a single transaction.
    ///
    /// Missing or already-closed ids are silently no-ops at the SQL
    /// layer (the UPDATE matches zero rows). Atomicity guarantees that
    /// a mid-loop failure rolls back every prior close in the batch;
    /// the user never observes a partial close.
    pub fn close_many(&self, ids: &[String]) -> StorageResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        for id in ids {
            queries::close_buffer(&tx, id)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Restores a history buffer to active state.
    ///
    /// The note's new tab shows its file, so text the journal kept from the
    /// tab it had before is released first ([`UnsavedJournal::release`]): no
    /// save of the new tab carries that text, so none clears or replaces it,
    /// and the next launch puts it on disk (ADR-044 §3). A note that is
    /// already open keeps its tab's entry.
    ///
    /// # Errors
    ///
    /// [`StorageError::Consistency`] when the note has no row, and
    /// [`StorageError::Database`] when a write fails.
    pub fn restore(&self, id: &str) -> StorageResult<()> {
        if queries::get_buffer(&self.conn, id)?.status == BufferStatus::History {
            UnsavedJournal::new(&self.conn).release(id)?;
            self.handed_back.borrow_mut().remove(id);
            queries::restore_buffer(&self.conn, id)?;
            return queries::place_tab_last(&self.conn, id);
        }
        queries::restore_buffer(&self.conn, id)
    }

    /// Deletes the buffer row and its FTS row.
    ///
    /// **It never unlinks `source_path`.** Closing a tab, reclaiming an
    /// unwritten note and clearing history all reach this method, and none of
    /// them is a request to delete the note: the file on disk is the note
    /// (ADR-028 §1), and deleting a note is an explicit move to the Trash from
    /// the sidebar. The only file touched here is a mirror the notes migration
    /// left behind, cleared best-effort.
    ///
    /// The search index is untouched: closing a tab is not deleting a note, and
    /// the file the index holds is still on disk. A note leaves the index when
    /// its file does, through the notes watcher or the reconcile walk.
    pub fn delete(&self, id: &str) -> StorageResult<()> {
        let doc = queries::get_buffer(&self.conn, id)?;
        let mirror = self.buffers_dir.join(&doc.filename);
        if mirror.exists() {
            let _ = std::fs::remove_file(&mirror);
        }
        queries::delete_buffer(&self.conn, id)?;
        self.encoding_record.notes().remove(id);
        self.tab_bytes.borrow_mut().remove(id);
        Ok(())
    }

    /// Deletes every buffer listed in `ids` as a single all-or-nothing
    /// operation. Like [`Self::delete`], it leaves the search index alone
    /// and never
    /// unlinks a note's `source_path`; it only clears a mirror the notes
    /// migration left behind.
    ///
    /// Filenames are resolved before the transaction opens, so an unknown id
    /// aborts the whole batch before any row is touched. A mid-batch SQL
    /// failure rolls back every prior delete; the caller never observes a
    /// partially cleared set. Mirrors are removed only after the commit
    /// succeeds — filesystem deletes cannot enlist in the transaction.
    pub fn delete_many(&self, ids: &[String]) -> StorageResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut files = Vec::with_capacity(ids.len());
        for id in ids {
            let doc = queries::get_buffer(&self.conn, id)?;
            files.push(self.buffers_dir.join(&doc.filename));
        }
        let tx = self.conn.unchecked_transaction()?;
        for id in ids {
            queries::delete_buffer(&tx, id)?;
        }
        tx.commit()?;
        self.encoding_record
            .notes()
            .retain(|id, _| !ids.contains(id));
        self.tab_bytes
            .borrow_mut()
            .retain(|id, _| !ids.contains(id));
        for file_path in &files {
            if file_path.exists() {
                let _ = std::fs::remove_file(file_path);
            }
        }
        Ok(())
    }

    /// Returns every buffer in the given status: open ones as their tabs stand,
    /// closed ones starting at the one closed last.
    pub fn list_by_status(&self, status: BufferStatus) -> StorageResult<Vec<BufferDocument>> {
        let status_str = match status {
            BufferStatus::Active => "active",
            BufferStatus::History => "history",
        };
        queries::list_buffers_by_status(&self.conn, status_str)
    }

    /// Refreshes the notes index for a single note from the file on disk (the
    /// reindex half of the deferred path, ADR-020).
    ///
    /// Reading the file rather than a captured string means a coalesced
    /// reindex always reflects the latest persisted bytes, so collapsing
    /// several edits into one reindex can never index a stale intermediate
    /// (ADR-028 section 12 keeps that argument and only changes which file is
    /// read). What changed with ADR-028 is the key and nothing else: the
    /// generation counter, the coalescing and the shutdown drain are the
    /// scheduler's, and they are untouched.
    ///
    /// Large-file and binary buffers (`size_bytes > THRESHOLD_NORMAL_BYTES`)
    /// are skipped, matching the write-time policy in [`Self::save_to_source`].
    /// A read-only row indexes nothing: search is over what the user wrote, and
    /// neither a hex view nor a document Jotra generated is that. Neither file
    /// is read ([`Self::reindex_target`]).
    ///
    /// Asks the disk and reads the file, so this is for a caller nobody waits
    /// for the store behind. The app takes the steps apart
    /// ([`Self::reindex_with`]).
    pub fn reindex_buffer(&self, id: &str) -> StorageResult<()> {
        let evidence = self.encoding_evidence(id);
        self.reindex_buffer_reading(id, |doc| read_indexable_text(doc, evidence))
    }

    /// [`Self::reindex_buffer`], reading the file with `read`.
    fn reindex_buffer_reading(
        &self,
        id: &str,
        read: impl FnOnce(&BufferDocument) -> String,
    ) -> StorageResult<()> {
        let Some(doc) = self.reindex_target(id)? else {
            return Ok(());
        };
        let Some(file) = self.note_to_index(&doc) else {
            return Ok(());
        };
        let content = read(&doc);
        self.reindex_with(&doc, &file, &content)
    }

    /// The row a reindex of `id` reads the file of, or `None` when the row
    /// says by itself that the index takes nothing from that file: a read-only
    /// row, one over [`THRESHOLD_NORMAL_BYTES`], one with no file, and any row
    /// of a store with no notes folder. The caller reads nothing for `None`,
    /// so a 300 MB log is never read to find out it is not indexed.
    ///
    /// Nothing is asked of the disk, so a caller lets the store go for the
    /// rest (ADR-047): the row here, [`notes_index::note_to_index`] and
    /// [`read_indexable_text`] outside, and [`Self::reindex_with`] back under
    /// the store.
    pub fn reindex_target(&self, id: &str) -> StorageResult<Option<BufferDocument>> {
        let doc = queries::get_buffer(&self.conn, id)?;
        Ok(self.may_index(&doc).then_some(doc))
    }

    /// Records `content`, the text of `doc`'s file, in the notes index under
    /// what `file` says of it ([`notes_index::note_to_index`]).
    ///
    /// Records nothing for a row the index takes no text of
    /// ([`Self::reindex_target`]), nor for a file looked up in a folder that is
    /// not the notes folder any more. The store is held, so this asks the disk
    /// nothing and never waits for the index's writer: when that is busy, the
    /// write is left for it ([`notes_index::NotesIndexStore::upsert_or_defer`]).
    pub fn reindex_with(
        &self,
        doc: &BufferDocument,
        file: &NoteToIndex,
        content: &str,
    ) -> StorageResult<()> {
        if !self.may_index(doc) {
            return Ok(());
        }
        let Some(note) = self.notes_root().and_then(|root| file.note_in(root)) else {
            return Ok(());
        };
        match &self.notes_index {
            Some(index) => index.upsert_or_defer(note, content),
            None => notes_index::NotesIndex::new(&self.conn).upsert(note, content),
        }
    }

    /// Whether the index can take the text of `doc`'s file, as far as the row
    /// says.
    fn may_index(&self, doc: &BufferDocument) -> bool {
        self.notes_root.is_some() && doc.source_path.is_some() && holds_text(doc)
    }

    /// Records `doc`'s file in the notes index with `content` as its text, when
    /// the index takes it: the two steps of [`Self::reindex_with`] in one, for
    /// a caller nobody waits for the store behind. A file the disk does not
    /// describe is left for the next walk.
    fn index_note(&self, doc: &BufferDocument, content: &str) -> StorageResult<()> {
        if !self.may_index(doc) {
            return Ok(());
        }
        match self.note_to_index(doc) {
            Some(file) => self.reindex_with(doc, &file, content),
            None => Ok(()),
        }
    }

    /// [`notes_index::note_to_index`] of `doc`'s file in this store's folder.
    fn note_to_index(&self, doc: &BufferDocument) -> Option<NoteToIndex> {
        notes_index::note_to_index(self.notes_root()?, Path::new(doc.source_path.as_deref()?))
    }

    /// Reads a note's text from its file ([`Self::read_text`] without the
    /// bytes).
    pub fn read_content(&self, id: &str) -> StorageResult<String> {
        self.read_text(id).map(|read| read.text)
    }

    /// Reads a note's text from its file, with the bytes it was read from.
    ///
    /// A row with no `source_path` has not reached a file yet and reads as
    /// empty: there is nowhere else the text could be (ADR-028 §1). A
    /// read-only row is not always binary — a generated document (ADR-028
    /// §1's minted-nowhere case) is read-only text — so the hex view is only
    /// substituted when the bytes actually sniff as binary, regenerated from
    /// the file on every read rather than stored anywhere. A read-only row
    /// that sniffs as text falls back to a lossy decode rather than failing
    /// the read: nothing can write it back.
    ///
    /// Every other row is read in its encoding (ADR-049), a row from before
    /// the column in UTF-8. Bytes that are not text in it answer
    /// [`StorageError::NotInEncoding`] rather than text with a character
    /// standing in for them, which a save would write back over them.
    ///
    /// The file is measured before anything reads it. A file can grow past
    /// the size Jotra opens after its open measured it, while its tab waits to
    /// be shown or while it is open, and such a file answers
    /// [`StorageError::FileTooLarge`] with the size a stat found, none of it
    /// read (ADR-019).
    pub fn read_text(&self, id: &str) -> StorageResult<ReadText> {
        read_doc_text(&queries::get_buffer(&self.conn, id)?)
    }

    /// Reads the bytes of a note's file.
    ///
    /// Reopening a file that is already open is how the user says "show me
    /// this file", so the caller reloads the editor from what is on disk
    /// rather than from what it read earlier.
    pub fn read_source(&self, id: &str) -> StorageResult<Vec<u8>> {
        let doc = queries::get_buffer(&self.conn, id)?;
        let source_path = doc
            .source_path
            .as_ref()
            .ok_or_else(|| StorageError::Consistency {
                message: format!("file {id} is on disk nowhere"),
            })?;
        Ok(std::fs::read(source_path)?)
    }

    /// Renames a buffer's title and stamps `updated_at`.
    ///
    /// The search index is keyed by path and labelled by file name, so a title
    /// that changes without the file moving changes nothing it holds. The
    /// rename that does move the file is [`Self::rename_to_file`].
    pub fn rename(&self, id: &str, title: &str) -> StorageResult<()> {
        queries::rename_buffer(&self.conn, id, title)
    }

    /// Records a note's new file and the name that matches it, in one write.
    ///
    /// A rename moves the file and the name the tab shows together, so the two
    /// are written in one transaction: two writes leave a window where the row
    /// names one file and points at another, and a crash inside that window is
    /// a note nobody can find.
    ///
    /// `source_path` is where the file is now, so once that transaction commits
    /// the index is re-keyed to it: the row under the old path goes, and the
    /// file is indexed under the new one. Jotra's own rename is stamped into the
    /// watcher's ignore set, so the notes watcher will not do this for it.
    ///
    /// Asks the disk about both paths, so this is for a caller nobody waits for
    /// the store behind. [`Self::move_to_file`] is handed the answers.
    pub fn rename_to_file(
        &self,
        id: &str,
        source_path: &str,
        title: &str,
        text: &str,
    ) -> StorageResult<()> {
        let old_path = queries::get_buffer(&self.conn, id)?.source_path;
        let moved = match self.notes_root() {
            Some(root) => MovedFile::between(
                root,
                old_path.as_deref().map(Path::new),
                Path::new(source_path),
            ),
            None => MovedFile::default(),
        };
        self.move_to_file(id, source_path, title, &moved, text)
    }

    /// [`Self::rename_to_file`] with what the index needs to know of the two
    /// paths in `moved`, so nothing is asked of the disk here.
    ///
    /// `text` is what the index records for the file, read before the store
    /// was taken too ([`indexable_text_of`], [`indexable_text_at`]). Neither is
    /// used for a file that keeps its path, whose entry the index already
    /// holds.
    pub fn move_to_file(
        &self,
        id: &str,
        source_path: &str,
        title: &str,
        moved: &MovedFile,
        text: &str,
    ) -> StorageResult<()> {
        let doc = queries::get_buffer(&self.conn, id)?;
        let stays = doc.source_path.as_deref() == Some(source_path);

        let tx = self.conn.unchecked_transaction()?;
        queries::update_source_path(&tx, id, source_path)?;
        queries::rename_buffer(&tx, id, title)?;
        tx.commit()?;
        if stays {
            return Ok(());
        }

        if let Some(key) = moved.left.as_deref() {
            match &self.notes_index {
                Some(index) => index.forget_key_or_defer(key)?,
                None => notes_index::NotesIndex::new(&self.conn).remove(key)?,
            }
        }
        let renamed = BufferDocument {
            source_path: Some(source_path.to_string()),
            ..doc
        };
        match &moved.now {
            Some(file) => self.reindex_with(&renamed, file, text),
            None => Ok(()),
        }
    }

    /// Keeps the open tabs in the order `ids` gives, all or none.
    ///
    /// An id with no row is skipped: its tab closed while the order was on its
    /// way. Nothing else on the rows changes, `updated_at` included, since
    /// moving a tab is not an edit to its note.
    pub fn reorder_tabs(&self, ids: &[String]) -> StorageResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        for (position, id) in ids.iter().enumerate() {
            queries::update_tab_order(&tx, id, position as u32)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Finds the active buffer whose `source_path` matches, if any.
    pub fn find_active_by_source_path(
        &self,
        source_path: &str,
    ) -> StorageResult<Option<BufferDocument>> {
        queries::find_active_by_source_path(&self.conn, source_path)
    }

    /// Finds the most recently closed history buffer whose `source_path`
    /// matches, if any.
    pub fn find_history_by_source_path(
        &self,
        source_path: &str,
    ) -> StorageResult<Option<BufferDocument>> {
        queries::find_history_by_source_path(&self.conn, source_path)
    }

    /// Finds an active note that has not reached a file yet, suitable for
    /// reuse instead of minting a second one.
    ///
    /// A note acquires its file on the first keystroke (ADR-028 §2), so a note
    /// with none holds nothing the user typed, apart from text kept elsewhere
    /// ([`Self::empty_scratch`]). Callers must still flush any pending frontend
    /// autosave first: the file is attached by that save, so an unflushed
    /// keystroke leaves the row looking reusable.
    pub fn find_empty_scratch_active(&self) -> StorageResult<Option<BufferDocument>> {
        Ok(self
            .empty_scratch()?
            .into_iter()
            .find(|doc| doc.status == BufferStatus::Active))
    }

    /// The notes that hold no text, whatever their status: they have no file,
    /// the journal has nothing of theirs ([`queries::list_unsaved_notes`]), and
    /// neither has a copy the notes migration could not write anywhere else. A
    /// copy the system will not describe may hold some.
    fn empty_scratch(&self) -> StorageResult<Vec<BufferDocument>> {
        let has_text_in_a_copy = |doc: &BufferDocument| {
            let copy = std::fs::metadata(self.buffers_dir.join(&doc.filename));
            match copy {
                Ok(copy) => copy.is_file() && copy.len() > 0,
                Err(error) => error.kind() != std::io::ErrorKind::NotFound,
            }
        };
        let mut notes = queries::list_unsaved_notes(&self.conn)?;
        notes.retain(|doc| !has_text_in_a_copy(doc));
        Ok(notes)
    }

    /// Deletes every note that never reached a file and holds no text
    /// ([`Self::empty_scratch`]), regardless of status, removing its row and
    /// its FTS entry. Returns the number reclaimed.
    ///
    /// Run once at startup to clear accumulated empty rows. Safe only when no
    /// note has unflushed content (true at launch), and only after the notes
    /// migration has run: a row it wrote into the archive keeps a `NULL`
    /// `source_path` and is excluded by its `migrated_path`, and one it could
    /// not write keeps its text in its copy, which a later launch writes.
    pub fn reclaim_empty_scratch(&self) -> StorageResult<usize> {
        let candidates = self.empty_scratch()?;
        let mut reclaimed = 0;
        for doc in candidates {
            self.delete(&doc.id)?;
            reclaimed += 1;
        }
        Ok(reclaimed)
    }

    /// The names of the files the rows put in `folder`, open and closed, as
    /// they are written: whether anything is at them is not asked. A first save
    /// takes its name here before its file is made, so this is what keeps a
    /// second one from taking it too.
    pub fn file_names_in(&self, folder: &Path) -> StorageResult<HashSet<String>> {
        let folder = name_key(&folder.to_string_lossy());
        let paths = queries::list_source_paths(&self.conn)?;
        Ok(paths
            .iter()
            .map(|(_, path)| Path::new(path))
            .filter(|path| {
                path.parent()
                    .is_some_and(|parent| name_key(&parent.to_string_lossy()) == folder)
            })
            .filter_map(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .collect())
    }

    /// Attaches a file to a note that had none, and stamps `updated_at`.
    ///
    /// This is how a new note acquires the file the invariant requires
    /// (ADR-028 §2). Fails with `Consistency` when the row already has one:
    /// moving a note to another path is [`Self::update_source_path`], and
    /// silently repointing a note at a second file is how a note gets lost.
    pub fn attach_source_path(&self, id: &str, source_path: &str) -> StorageResult<()> {
        let doc = queries::get_buffer(&self.conn, id)?;
        if let Some(existing) = doc.source_path {
            return Err(StorageError::Consistency {
                message: format!("file {id} already has a file at {existing}"),
            });
        }
        queries::update_source_path(&self.conn, id, source_path)?;
        queries::update_timestamp(&self.conn, id)
    }

    /// Takes back a file [`Self::attach_source_path`] gave a note when there is
    /// nothing at it, and answers whether it did.
    ///
    /// A path on a row says the note has a file. The first save of a new note
    /// attaches the path it mints before it writes, so a write that makes
    /// nothing there leaves the row naming a file that never existed, which a
    /// relaunch cannot tell from one somebody deleted
    /// ([`jotra_core::recovery::plan_recovery`]). Without the path the note is
    /// one that never had a file, and the next write mints one again.
    ///
    /// Nothing changes when something is at the path or the row names another
    /// one. A path the filesystem will not describe counts as having nothing
    /// at it, which is how the relaunch reads a row's path too. That is asked
    /// here, so this is for a caller nobody waits for the store behind.
    pub fn detach_source_path_with_no_file(
        &self,
        id: &str,
        source_path: &str,
    ) -> StorageResult<bool> {
        if lookup::symlink_metadata(Path::new(source_path)).is_ok() {
            return Ok(false);
        }
        queries::clear_source_path(&self.conn, id, source_path)
    }

    /// Takes back a file [`Self::attach_source_path`] gave a note, whether or
    /// not something is at it, and answers whether it did.
    ///
    /// For a caller that knows the path is not the note's: a write to a place
    /// the person chose for a note with no file, which leaves it with none when
    /// it does not land, even with a file the person meant to replace still
    /// there, and a first save whose path another file took. Nothing changes
    /// when the row names another path.
    pub fn detach_source_path(&self, id: &str, source_path: &str) -> StorageResult<bool> {
        queries::clear_source_path(&self.conn, id, source_path)
    }

    /// Rewrites a note's file path after the file moved or was renamed.
    pub fn update_source_path(&self, id: &str, source_path: &str) -> StorageResult<()> {
        queries::update_source_path(&self.conn, id, source_path)
    }

    /// Opens a note that originated from an external file, inserting its row
    /// and recording its file in the notes index.
    ///
    /// Nothing is written to disk: the file the row points at already holds
    /// `content`, and it is the only copy of it (ADR-028 section 1). A file
    /// outside the notes folder, over [`THRESHOLD_NORMAL_BYTES`], or read-only
    /// is not indexed.
    ///
    /// Asks the disk about the file, so this is for a caller nobody waits for
    /// the store behind. An open of the app's inserts the row
    /// ([`Self::open_from_path_unindexed`]) and records what it looked up
    /// before ([`Self::reindex_with`]).
    pub fn open_from_path(&self, doc: &BufferDocument, content: &str) -> StorageResult<()> {
        self.insert(doc)?;
        self.index_note(doc, content)
    }

    /// [`Self::open_from_path`] without ever indexing the file's text.
    ///
    /// For a generated document (ADR-028 section 1): its text is not the user's
    /// writing, so it must never enter the search index no matter how small the
    /// file is, or where it sits.
    pub fn open_from_path_unindexed(&self, doc: &BufferDocument) -> StorageResult<()> {
        self.insert(doc)
    }

    /// Persists content back to the note's file, refreshing the search index.
    ///
    /// `last_known` is what the caller recorded the last time it read or wrote
    /// this file; the write is refused when the file has changed since
    /// ([`Self::write_source_guarded`]). Returns what the file holds
    /// afterwards, which the caller records for the next save.
    ///
    /// The file is written first, then the `updated_at` stamp, then the index.
    /// Index errors propagate rather than being swallowed; a crash that still
    /// slips the index out of sync is healed at the next launch by
    /// [`notes_index::reconcile`], which compares every row against the file
    /// behind it.
    ///
    /// Buffers with `size_bytes > THRESHOLD_NORMAL_BYTES` (large-file and
    /// binary tiers) are excluded from indexing: the cost of indexing a
    /// 50 MB log degrades search for all of them with no practical benefit.
    /// A read-only row is refused (a binary hex view must never write back
    /// over its file).
    pub fn save_to_source(
        &self,
        id: &str,
        content: &str,
        last_known: Option<DiskState>,
        before_write: BeforeWrite<'_>,
    ) -> StorageResult<DiskState> {
        let (doc, state) = self.write_source_guarded(id, content, last_known, before_write)?;

        queries::update_size_and_timestamp(&self.conn, id, state.size)?;
        self.index_note(&doc, content)?;
        Ok(state)
    }

    /// [`Self::save_to_source`] **without** touching the search index.
    ///
    /// The write half of the deferred-reindex path (ADR-020): autosave writes
    /// through here on every idle window, then schedules one coalesced
    /// [`Self::reindex_buffer`] so the FTS cost leaves the keystroke loop. The
    /// bytes are durable on return; only search freshness lags.
    pub fn save_to_source_without_index(
        &self,
        id: &str,
        content: &str,
        last_known: Option<DiskState>,
        before_write: BeforeWrite<'_>,
    ) -> StorageResult<DiskState> {
        let (_doc, state) = self.write_source_guarded(id, content, last_known, before_write)?;
        queries::update_size_and_timestamp(&self.conn, id, state.size)?;
        Ok(state)
    }

    /// Writes `content` to the note's file unless doing so would lose a change
    /// Jotra never read, returning the row it resolved from and what the file
    /// holds afterwards.
    ///
    /// Every write path in the store funnels through here, so there is one
    /// answer to where a note's text goes, one place the invariant can be
    /// broken, and one guard in front of it. A row with no `source_path` is
    /// rejected rather than written anywhere else: the caller has to attach a
    /// file first ([`Self::attach_source_path`]).
    ///
    /// The guard is [`write_note_guarded`]'s, and so is everything that
    /// follows from it: the dated copy a refusal leaves beside the note, and
    /// the refusal of a file whose bytes are not on this machine. What this
    /// adds is the row — the read-only check, the file the note is attached
    /// to, and the line ending that file keeps.
    ///
    /// # Errors
    ///
    /// [`StorageError::SourceChangedOnDisk`] when the file changed under Jotra
    /// and holds something other than what is being written;
    /// [`StorageError::SourceNotDownloaded`] when the file has not finished
    /// downloading;
    /// [`StorageError::Consistency`] for a read-only row or one with no file;
    /// [`StorageError::Io`] when the file cannot be read or written.
    pub fn write_source_guarded(
        &self,
        id: &str,
        content: &str,
        last_known: Option<DiskState>,
        before_write: BeforeWrite<'_>,
    ) -> StorageResult<(BufferDocument, DiskState)> {
        let planned = self.plan_source_write(id, content)?;
        let outcome = planned.land(last_known, before_write)?;
        self.settle_preview_scripts(id, &outcome);
        Ok((planned.doc, outcome.disk_state))
    }

    /// [`Self::write_source_guarded`] up to the write: the row, the file it
    /// names, and `content` as the bytes that file will hold. Reads no file.
    ///
    /// The write itself is [`SourceWrite::land`], which needs nothing of the
    /// store, so a caller can let the store go while the file is written and
    /// come back for [`Self::settle_source_write`] (ADR-047). What keeps two
    /// writes of one note apart then is the caller's, not the store's.
    ///
    /// # Errors
    ///
    /// [`StorageError::Consistency`] for a read-only row or one with no file,
    /// and the encoding's refusal of text it has no bytes for.
    pub fn plan_source_write<'a>(
        &self,
        id: &str,
        content: &'a str,
    ) -> StorageResult<SourceWrite<'a>> {
        self.plan_source_write_with(id, content, None)
    }

    /// [`Self::plan_source_write`] with `content` encoded in `encoding` rather
    /// than in the encoding the row records. The row is left as it is: the
    /// caller records `encoding` once the write has landed.
    ///
    /// # Errors
    ///
    /// As [`Self::plan_source_write`].
    pub fn plan_source_write_in<'a>(
        &self,
        id: &str,
        content: &'a str,
        encoding: TextEncoding,
    ) -> StorageResult<SourceWrite<'a>> {
        self.plan_source_write_with(id, content, Some(encoding))
    }

    fn plan_source_write_with<'a>(
        &self,
        id: &str,
        content: &'a str,
        encoding: Option<TextEncoding>,
    ) -> StorageResult<SourceWrite<'a>> {
        let doc = queries::get_buffer(&self.conn, id)?;
        if doc.read_only {
            return Err(StorageError::Consistency {
                message: format!("file {id} is read-only and cannot be saved"),
            });
        }
        let source_path = doc
            .source_path
            .as_ref()
            .ok_or_else(|| StorageError::Consistency {
                message: format!("file {id} has no file to save into"),
            })?
            .clone();

        // The file's own line ending and encoding go back on before anything
        // is hashed, so the digest compared against the disk is a digest of
        // the bytes that will land there. Hashing the editor's LF text instead
        // would make every save of an untouched Windows note look like a
        // change. Text the encoding cannot hold is refused here, before the
        // guard reads anything (ADR-049).
        let content = doc.line_ending.apply(content);
        let encoding = encoding.or(doc.encoding).unwrap_or_else(TextEncoding::utf8);
        let bytes = match encoding.encode(&content)? {
            Cow::Owned(bytes) => Cow::Owned(bytes),
            // Text that is already its file's bytes is written as it is, so a
            // file in the large tiers is not held twice.
            Cow::Borrowed(_) => match content {
                Cow::Borrowed(text) => Cow::Borrowed(text.as_bytes()),
                Cow::Owned(text) => Cow::Owned(text.into_bytes()),
            },
        };
        Ok(SourceWrite {
            target: PathBuf::from(source_path),
            bytes,
            encoding,
            doc,
            only_a_new_file: false,
            history: self.history.clone(),
            write_lock: self.write_lock.clone(),
        })
    }

    /// What follows a [`SourceWrite`] that landed: the preview-scripts opt-in
    /// follows the bytes or lapses, and the row's `size_bytes` and
    /// `updated_at` move to the file as written. The size is what the index
    /// and the editor's tiers read, so a note that grew past the normal tier
    /// stops being indexed whole at its next save.
    pub fn settle_source_write(&self, id: &str, outcome: &WriteOutcome) -> StorageResult<()> {
        self.remember_tab_bytes(id, outcome.disk_state.hash);
        self.settle_preview_scripts(id, outcome);
        queries::update_size_and_timestamp(&self.conn, id, outcome.disk_state.size)
    }

    /// Writes text the unsaved-text journal kept into the note's file, unless
    /// the file moved on while Jotra was down (ADR-044).
    ///
    /// The relaunch is the one caller that holds text and no record of the
    /// file it belongs to, so the guard has nothing to compare and would let
    /// it through. It must not: a sync client can deliver a newer version of a
    /// note between the crash and the relaunch, and writing the older text
    /// over it destroys work with nothing left to recover it from.
    ///
    /// A file that already holds the recovered text is left alone and reported
    /// as restored, because it is: rewriting identical bytes only moves the
    /// modification time. A file that holds anything else is left untouched
    /// too, and the recovered text is written beside it as
    /// `<stem> (recovered YYYY-MM-DD HH.MM.SS)`, so both are on disk and the
    /// user chooses.
    ///
    /// A path with no file at it is written. The only caller that reaches
    /// here with one is a note whose path was minted a moment ago, because a
    /// note that had a file and lost it never gets this far
    /// ([`jotra_core::recovery::plan_recovery`]): a relaunch does not undo a
    /// deletion, and it leaves nothing beside the path either.
    ///
    /// A file whose bytes are not on this machine is never opened. Reading one
    /// makes the provider daemon fetch it (ADR-028 §5), and a relaunch that
    /// pulled down every evicted note to compare it against the journal would
    /// be the worst moment to do that. It takes the same route as a file that
    /// moved on: left alone, the text beside it, and nothing recorded about
    /// what it holds, so the first save reads it then. So does a file over the
    /// size Jotra opens without asking, which is measured and not read
    /// ([`jotra_core::recovery::reads_file_to_restore`]): its tab comes up
    /// unread, and nothing reads it before the person says Open.
    ///
    /// The text is written with the note's own line ending, as a save writes
    /// it: the journal holds the editor's text, whose breaks are LF whatever
    /// the file uses.
    ///
    /// The index and the `updated_at` stamp are left alone: the relaunch
    /// reindexes what it restored through the ordinary path, and a note whose
    /// text was set aside has not changed.
    ///
    /// The launch takes the steps apart, so a file that does not answer keeps a
    /// thread of its own and not the launch ([`Self::plan_recovered_write`]).
    ///
    /// # Errors
    ///
    /// [`StorageError::Consistency`] for a read-only row or one with no file,
    /// and [`StorageError::Io`] when the file cannot be read or written.
    pub fn restore_recovered_content(
        &self,
        id: &str,
        content: &str,
        before_write: BeforeWrite<'_>,
        dataless: DatalessProbe<'_>,
    ) -> StorageResult<RecoveredText> {
        let landed = self
            .plan_recovered_write(id, content)?
            .land(before_write, dataless)?;
        self.settle_recovered_write(id, &landed);
        Ok(landed.text)
    }

    /// [`Self::restore_recovered_content`] up to the file: which one it is and
    /// how its text is written, read off the row. Asks the disk nothing;
    /// [`RecoveredWrite::land`] does the rest without the store, and
    /// [`Self::settle_recovered_write`] follows it.
    ///
    /// # Errors
    ///
    /// [`StorageError::Consistency`] for a read-only row or one with no file.
    pub fn plan_recovered_write(&self, id: &str, content: &str) -> StorageResult<RecoveredWrite> {
        let doc = queries::get_buffer(&self.conn, id)?;
        if doc.read_only {
            return Err(StorageError::Consistency {
                message: format!("file {id} is read-only and cannot be saved"),
            });
        }
        let source_path = doc.source_path.ok_or_else(|| StorageError::Consistency {
            message: format!("file {id} has no file to save into"),
        })?;
        Ok(RecoveredWrite {
            target: PathBuf::from(source_path),
            kept: content.to_string(),
            line_ending: doc.line_ending,
            encoding: doc.encoding.unwrap_or_else(TextEncoding::utf8),
            history: self.history.clone(),
            write_lock: self.write_lock.clone(),
        })
    }

    /// What follows a [`RecoveredWrite`] that landed: the preview-scripts
    /// opt-in follows the bytes written or lapses.
    pub fn settle_recovered_write(&self, id: &str, landed: &RecoveredLanding) {
        if let Some(outcome) = &landed.written {
            self.settle_preview_scripts(id, outcome);
        }
    }

    /// Records the line ending read off the note's file.
    ///
    /// Called wherever a note's bytes are read: the open, the reopen of a
    /// closed tab, and the reload of one already open. A file that gained or
    /// lost its carriage returns outside Jotra is followed rather than
    /// overruled, because the next save has to write what the file holds now.
    pub fn set_line_ending(&self, id: &str, ending: LineEnding) -> StorageResult<()> {
        queries::update_line_ending(&self.conn, id, ending)
    }

    /// Records the text encoding the note's file is read and written in: the
    /// one the open detected, the one Reopen with Encoding chose, or the one
    /// another program saved it in since, its byte order mark included
    /// (ADR-049).
    pub fn set_encoding(&self, id: &str, encoding: Option<TextEncoding>) -> StorageResult<()> {
        queries::update_encoding(&self.conn, id, encoding)
    }

    /// Remembers that the bytes whose SHA-256 is `digest`, which this session
    /// read from note `id`'s file or wrote to it, are in `encoding`.
    ///
    /// The row's encoding gives way to a file that says it is in another
    /// ([`TextEncoding::following`]), and the bytes the person chose an
    /// encoding for, or a save wrote in one, can say so by chance. Told apart
    /// by this, they are read in the one they are in. A caller that still holds
    /// the bytes hands them over ([`Self::remember_known_encoding`]), and an
    /// edit beside their characters is told apart too.
    pub fn remember_encoding(&self, id: &str, digest: Sha256Digest, encoding: TextEncoding) {
        self.remember_tab_bytes(id, digest);
        self.remember_known_encoding(id, KnownEncoding::of_digest(digest, encoding));
    }

    /// Remembers that note `id`'s tab shows the bytes whose SHA-256 is
    /// `digest`, which the text typed in it is typed over
    /// ([`UnsavedText::typed_over`]).
    fn remember_tab_bytes(&self, id: &str, digest: Sha256Digest) {
        self.tab_bytes.borrow_mut().insert(id.to_string(), digest);
    }

    /// [`Self::remember_encoding`], for what is known of the bytes themselves.
    pub fn remember_known_encoding(&self, id: &str, known: KnownEncoding) {
        self.encoding_record
            .notes()
            .insert(id.to_string(), EncodingEvidence::Bytes(known));
    }

    /// What tells which encoding note `id`'s file is in, beside its row.
    pub fn encoding_evidence(&self, id: &str) -> EncodingEvidence {
        self.encoding_record.evidence(id)
    }

    /// The record [`Self::encoding_evidence`] answers from, for a reader that
    /// cannot wait for whoever holds this store.
    pub fn encoding_record(&self) -> Arc<EncodingRecord> {
        Arc::clone(&self.encoding_record)
    }

    /// Records whether the note's file may be written back.
    ///
    /// For the open of a file a row already holds: a file that opened as a hex
    /// view before UTF-16 was text (ADR-049) is writable text when it is
    /// opened again.
    pub fn set_read_only(&self, id: &str, read_only: bool) -> StorageResult<()> {
        queries::update_read_only(&self.conn, id, read_only)
    }

    /// The preview-scripts opt-in as recorded on the row, before it is checked
    /// against the bytes Jotra holds for the file. What a render obeys is
    /// [`Self::check_preview_scripts`].
    pub fn preview_scripts(&self, id: &str) -> StorageResult<bool> {
        queries::get_preview_scripts(&self.conn, id)
    }

    /// Whether this document's own scripts may run in its preview: the user
    /// opted the file in, and the bytes Jotra holds for it are ones the opt-in
    /// covers (ADR-043). Off for every document until the user opts the file
    /// in (decision RC-D1/TS-D1).
    ///
    /// `seen` is the digest of the bytes Jotra last read from the file or wrote
    /// to it, which the caller keeps; no file is read here, so the check never
    /// waits on a file that does not answer. The opt-in covers what Jotra held
    /// when it was given and what Jotra has written since. Other bytes were
    /// another program's, read in with the tab open, on a reopen or after a
    /// relaunch, and the opt-in lapses here. With no bytes to compare the
    /// scripts stay off this time and the opt-in is kept. A store a panic was
    /// held through answers off ([`Self::mark_held_through_a_panic`]).
    pub fn check_preview_scripts(
        &self,
        id: &str,
        seen: Option<Sha256Digest>,
    ) -> StorageResult<bool> {
        if self.held_through_a_panic {
            return Ok(false);
        }
        let Some(opt_in) = queries::get_preview_scripts_opt_in(&self.conn, id)? else {
            return Ok(false);
        };
        if !opt_in.enabled {
            return Ok(false);
        }
        let covered = opt_in.recorded_hash.as_deref().and_then(digest_from_hex);
        match opt_in_standing(covered, seen) {
            OptInStanding::Stands => Ok(true),
            OptInStanding::Unchecked => Ok(false),
            OptInStanding::Lapses => {
                queries::disable_preview_scripts(&self.conn, id)?;
                info!(buffer = %id, "the file holds bytes another program wrote; its preview-scripts opt-in lapsed");
                Ok(false)
            }
        }
    }

    /// Opts the file in to running its own scripts in the preview, remembered
    /// on the buffer row so it survives a relaunch. `covers` is the digest of
    /// the bytes Jotra holds for the file, the document the user is looking at;
    /// `None` for a file Jotra holds none of yet, whose first save it follows.
    ///
    /// # Errors
    ///
    /// [`StorageError::BufferMissing`] for an id with no row, and
    /// [`StorageError::HeldThroughAPanic`] once a panic was held through the
    /// store ([`Self::mark_held_through_a_panic`]).
    pub fn enable_preview_scripts(
        &self,
        id: &str,
        covers: Option<Sha256Digest>,
    ) -> StorageResult<()> {
        if self.held_through_a_panic {
            return Err(StorageError::HeldThroughAPanic);
        }
        queries::enable_preview_scripts(&self.conn, id, covers.map(digest_hex).as_deref())
    }

    /// Turns the file's scripts off and forgets the bytes the opt-in covered.
    ///
    /// # Errors
    ///
    /// [`StorageError::BufferMissing`] for an id with no row.
    pub fn disable_preview_scripts(&self, id: &str) -> StorageResult<()> {
        queries::disable_preview_scripts(&self.conn, id)
    }

    /// Carries `id`'s preview-scripts opt-in over the write Jotra just made, or
    /// lets it lapse (ADR-043). It carries only when the file held bytes the
    /// opt-in covers as the write's guard found it, so a save cannot pass
    /// another program's change off as Jotra's, and then it covers the bytes
    /// written. Both digests come from the write itself: no file is read
    /// again. A failure to read or update the row is logged and the write
    /// stands: a save never fails over a preview setting, and an opt-in whose
    /// digest was not moved lapses at its next check.
    fn settle_preview_scripts(&self, id: &str, outcome: &WriteOutcome) {
        let opt_in = match queries::get_preview_scripts_opt_in(&self.conn, id) {
            Ok(Some(opt_in)) if opt_in.enabled => opt_in,
            Ok(_) => return,
            Err(error) => {
                warn!(buffer = %id, %error, "could not read the preview-scripts opt-in after a save");
                return;
            }
        };
        let covered = opt_in.recorded_hash.as_deref().and_then(digest_from_hex);
        let found = outcome.found.map(|state| state.hash);
        if opt_in_carries_over_write(covered, found) {
            if let Err(error) = queries::record_preview_scripts_hash(
                &self.conn,
                id,
                &digest_hex(outcome.disk_state.hash),
            ) {
                warn!(buffer = %id, %error, "could not record the bytes a preview-scripts opt-in covers");
            }
            return;
        }
        match queries::disable_preview_scripts(&self.conn, id) {
            Ok(()) => {
                info!(buffer = %id, "a save landed where the file held bytes the preview-scripts opt-in does not cover, or none; the opt-in lapsed")
            }
            Err(error) => {
                warn!(buffer = %id, %error, "could not clear a lapsed preview-scripts opt-in")
            }
        }
    }

    /// Records the size a stat measured for a buffer's file, so everything
    /// that reads its tier off the row (the editor, the index) sees the file
    /// as it is now. Leaves `updated_at` alone.
    ///
    /// The size the row had was the file's as Jotra last read or wrote it, so
    /// another one says the file has changed since, which the row no longer
    /// does ([`EncodingEvidence::Resized`]).
    pub fn record_size(&self, id: &str, size_bytes: u64) -> StorageResult<()> {
        let resized =
            queries::get_buffer(&self.conn, id).is_ok_and(|doc| doc.size_bytes != size_bytes);
        queries::update_size(&self.conn, id, size_bytes)?;
        if resized {
            self.encoding_record
                .notes()
                .entry(id.to_string())
                .or_insert(EncodingEvidence::Resized);
        }
        Ok(())
    }

    /// Records the language chosen for a buffer, or clears the choice with
    /// `None`. Leaves `updated_at` alone.
    pub fn update_language(&self, id: &str, language: Option<&str>) -> StorageResult<()> {
        queries::update_language(&self.conn, id, language)
    }

    /// Records where the buffer was left: the caret and the top of the view,
    /// as offsets into its document. Leaves `updated_at` alone: moving
    /// through a note is not a change to it.
    pub fn set_view_position(
        &self,
        id: &str,
        cursor_pos: u64,
        scroll_pos: u64,
    ) -> StorageResult<()> {
        queries::update_view_position(&self.conn, id, cursor_pos, scroll_pos)
    }

    /// Keeps whether `feature` is on for a buffer's file, or clears the choice
    /// with `None` (ADR-022).
    pub fn set_view_choice(
        &self,
        id: &str,
        feature: ViewFeature,
        on: Option<bool>,
    ) -> StorageResult<()> {
        queries::update_view_choice(&self.conn, id, feature, on)
    }

    /// Normalizes every buffer's mirror `filename` to `{id}.txt` and then
    /// installs a `UNIQUE` index on `buffers(filename)`.
    ///
    /// Legacy rows minted before audit blocker #53.7 derived their mirror
    /// filename from the file's basename, so two files sharing a basename
    /// could overwrite each other's backing content. This one-time, idempotent
    /// reconciliation renames each legacy backing file to its UUID-derived
    /// name, rewrites the row, and only then creates the uniqueness index —
    /// uniqueness cannot be a SQL migration because the index must be built
    /// *after* the on-disk files are moved, which SQL cannot do.
    ///
    /// A missing backing file is tolerated (the original collision may have
    /// already consumed it); the row is still normalized so no future write
    /// targets the colliding name. Returns the number of rows reconciled.
    pub fn reconcile_buffer_filenames(&self) -> StorageResult<usize> {
        let mut docs = self.list_by_status(BufferStatus::Active)?;
        docs.extend(self.list_by_status(BufferStatus::History)?);

        let mut reconciled = 0;
        for doc in &docs {
            let target = format!("{}.txt", doc.id);
            if doc.filename == target {
                continue;
            }
            let old_path = self.buffers_dir.join(&doc.filename);
            let new_path = self.buffers_dir.join(&target);
            if old_path.exists() && !new_path.exists() {
                std::fs::rename(&old_path, &new_path)?;
            } else if !new_path.exists() {
                // No backing file to move: a prior collision (two rows sharing
                // one mirror filename) already consumed it. Normalize the row
                // anyway so no future write targets the colliding name, but
                // surface the silent content loss.
                warn!(
                    buffer_id = %doc.id,
                    filename = %doc.filename,
                    "reconcile: legacy buffer has no backing file (lost to a prior filename collision)"
                );
            }
            queries::update_filename(&self.conn, &doc.id, &target)?;
            reconciled += 1;
        }

        self.conn.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_buffers_filename ON buffers(filename)",
            [],
        )?;

        Ok(reconciled)
    }

    /// Returns `true` when the most recent session marker was not written
    /// with a clean flag, indicating the previous run crashed or was
    /// force-quit. For the launch's log: nothing is restored on its account.
    pub fn is_dirty_shutdown(&self) -> StorageResult<bool> {
        check_dirty_shutdown(&self.conn)
    }

    /// Records that this session is running, the first time it is asked.
    ///
    /// An unclean marker with no text (ADR-044 §6): written once per store and
    /// never again, so the heartbeat that asks every two minutes costs one
    /// insert per session. Returns whether this call wrote it.
    pub fn mark_session_running(&mut self) -> StorageResult<bool> {
        if self.session_marked_running {
            return Ok(false);
        }
        SnapshotManager::new(&self.conn).mark_running()?;
        self.session_marked_running = true;
        Ok(true)
    }

    /// Records that this session ended cleanly, as the last thing a quit
    /// writes.
    pub fn mark_session_clean(&self) -> StorageResult<()> {
        SnapshotManager::new(&self.conn).mark_clean()
    }

    /// Keeps `text` as what note `id`'s tab holds that its file does not,
    /// until a save of that tab lands (ADR-044). It replaces the tab's earlier
    /// text and leaves released entries alone ([`UnsavedJournal`]).
    ///
    /// The entry names the note's file as the row has it now, and the bytes the
    /// tab was last read from or written as. A read-only note is skipped and
    /// `false` comes back: what its tab shows is not text anybody typed, and
    /// the launch could not write it back anyway
    /// ([`Self::restore_recovered_content`] refuses the row). Text handed back
    /// to the tab is released first when `text` is not it
    /// ([`Self::hand_back_unsaved_text`]).
    ///
    /// # Errors
    ///
    /// [`StorageError::Consistency`] when the note has no row, and
    /// [`StorageError::Database`] when the entry cannot be written.
    pub fn record_unsaved_text(
        &self,
        id: &str,
        text: &str,
        recorded_at: DateTime<Utc>,
    ) -> StorageResult<bool> {
        let doc = queries::get_buffer(&self.conn, id)?;
        if doc.read_only {
            return Ok(false);
        }
        self.settle_hand_back(id, Some(text))?;
        let typed_over = match doc.source_path {
            Some(_) => self.tab_bytes.borrow().get(id).copied(),
            None => None,
        };
        let journal = UnsavedJournal::new(&self.conn);
        let path = doc.source_path.as_deref();
        journal.record_over(id, path, typed_over, text, recorded_at)?;
        if let Some(copied) = self.copied_texts.get(id) {
            if *copied == text_hash(text) {
                journal.mark_offered(id, text)?;
            }
        }
        Ok(true)
    }

    /// [`Self::record_unsaved_text`] for text the editor hands over, which is
    /// counted ([`Self::handovers`]).
    ///
    /// # Errors
    ///
    /// As [`Self::record_unsaved_text`].
    pub fn hand_over_unsaved_text(
        &mut self,
        id: &str,
        text: &str,
        recorded_at: DateTime<Utc>,
    ) -> StorageResult<bool> {
        let recorded = self.record_unsaved_text(id, text, recorded_at)?;
        if recorded {
            self.count_handover(id);
        }
        Ok(recorded)
    }

    /// Keeps `text` under `id`, an id of its own: what was typed in the tab of
    /// note `note_id` before its file opened. The rest of that note's text is not
    /// known yet, so it never stands for the note ([`UnsavedJournal::record_apart`]).
    /// The tab of a new file has no row at first, and its text then names no file.
    ///
    /// # Errors
    ///
    /// [`StorageError::Consistency`] when a note has `id`, and
    /// [`StorageError::Database`] when the entry cannot be written.
    pub fn record_typed_ahead(
        &self,
        id: &str,
        note_id: &str,
        text: &str,
        recorded_at: DateTime<Utc>,
    ) -> StorageResult<()> {
        let path = self.find(note_id)?.and_then(|doc| doc.source_path);
        UnsavedJournal::new(&self.conn).record_apart(id, path.as_deref(), text, recorded_at)
    }

    /// [`Self::clear_unsaved_text`] for text the person chose to lose, which is
    /// counted ([`Self::handovers`]).
    pub fn discard_unsaved_text(&mut self, id: &str) -> StorageResult<bool> {
        let cleared = self.clear_unsaved_text(id)?;
        self.count_handover(id);
        Ok(cleared)
    }

    /// How many times the editor handed over or dropped the text of note `id`'s
    /// tab this session.
    ///
    /// A write reads it when it is asked for. One that ends to find it moved
    /// carried text older than what the editor did since, so the journal is
    /// not its to replace or to clear ([`Self::clear_unsaved_text_holding`],
    /// ADR-044 §3).
    pub fn handovers(&self, id: &str) -> u64 {
        self.handovers.get(id).copied().unwrap_or(0)
    }

    fn count_handover(&mut self, id: &str) {
        *self.handovers.entry(id.to_string()).or_insert(0) += 1;
    }

    /// Drops the entry of note `id`'s tab when it holds `text`, which is in a
    /// file now, returning whether it did. An entry holding any other text
    /// stays.
    pub fn clear_unsaved_text_holding(&self, id: &str, text: &str) -> StorageResult<bool> {
        let cleared = queries::clear_unsaved_text_holding(&self.conn, id, &text_hash(text))?;
        if cleared {
            self.handed_back.borrow_mut().remove(id);
        }
        Ok(cleared)
    }

    /// Remembers that a dated copy beside note `id` holds `text`, the text its
    /// tab held: a save the guard stopped wrote it there, or an answer to a
    /// changed file set it aside. Kept for this session only, by hash.
    pub fn remember_text_written_beside(&mut self, id: &str, text: &str) {
        self.texts_written_beside
            .insert((id.to_string(), text_hash(text)));
    }

    /// Whether a dated copy this session wrote beside note `id` holds `text`
    /// ([`Self::remember_text_written_beside`]), compared by hash.
    ///
    /// What the close and the quit hand to the journal is checked against
    /// this: text already in a file needs no second copy at the next launch
    /// (ADR-033 decision 15).
    pub fn copy_beside_holds(&self, id: &str, text: &str) -> bool {
        self.texts_written_beside
            .contains(&(id.to_string(), text_hash(text)))
    }

    /// Remembers that the person had `text`, which note `id`'s tab holds, copied to
    /// another file. The note's own file can still lack it, so what the journal
    /// keeps of it stays, now or when it is handed over later, and no launch opens
    /// the closed tab again for it ([`UnsavedText::offered`]).
    ///
    /// # Errors
    ///
    /// [`StorageError::Database`] when the entry cannot be marked.
    pub fn remember_copied_text(&mut self, id: &str, text: &str) -> StorageResult<()> {
        self.copied_texts.insert(id.to_string(), text_hash(text));
        UnsavedJournal::new(&self.conn).mark_offered(id, text)?;
        Ok(())
    }

    /// Drops the journal entry of note `id`'s tab, returning whether there was
    /// one. Released entries stay for the launch, and so does text handed back
    /// to the tab that it never held ([`Self::hand_back_unsaved_text`]).
    pub fn clear_unsaved_text(&self, id: &str) -> StorageResult<bool> {
        self.settle_hand_back(id, None)?;
        UnsavedJournal::new(&self.conn).clear(id)
    }

    /// Releases every tab's journal entry, returning how many there were: a
    /// launch's tabs come up showing their files, so no save of theirs
    /// carries any journaled text.
    pub fn release_unsaved_text(&self) -> StorageResult<usize> {
        self.handed_back.borrow_mut().clear();
        UnsavedJournal::new(&self.conn).release_all()
    }

    /// Makes journal entry `entry_id` its note's tab entry again, returning
    /// whether it was there: the launch handed its text to the tab, so the
    /// tab's next landed save settles it.
    ///
    /// # Errors
    ///
    /// [`StorageError::Database`] when the note's tab already has an entry or
    /// the write fails.
    pub fn give_unsaved_text_to_tab(&self, entry_id: i64) -> StorageResult<bool> {
        UnsavedJournal::new(&self.conn).give_to_tab(entry_id)
    }

    /// [`Self::give_unsaved_text_to_tab`] for text a window is asked to put into
    /// the tab, which has not shown it: that of a page loaded again, or of a tab
    /// the person reopens.
    ///
    /// The tab holds the text once the window hands the same text over, or a
    /// save carries it. Until then a save of the tab, and other text kept for
    /// it, come from a tab that shows the file, so they release the entry
    /// instead of clearing or replacing it, and the next launch has the text
    /// (ADR-044 §3).
    ///
    /// # Errors
    ///
    /// As [`Self::give_unsaved_text_to_tab`].
    pub fn hand_back_unsaved_text(&self, entry: &UnsavedText) -> StorageResult<bool> {
        self.hand_unsaved_text(entry, Handed::Back)
    }

    /// [`Self::hand_back_unsaved_text`] for text a launch hands to the tab. Once
    /// the tab holds it, the person has been offered it
    /// ([`UnsavedText::offered`]): a tab that never showed it is no offer.
    ///
    /// # Errors
    ///
    /// As [`Self::give_unsaved_text_to_tab`].
    pub fn offer_unsaved_text(&self, entry: &UnsavedText) -> StorageResult<bool> {
        self.hand_unsaved_text(entry, Handed::AsAnOffer)
    }

    fn hand_unsaved_text(&self, entry: &UnsavedText, handed: Handed) -> StorageResult<bool> {
        let given = self.give_unsaved_text_to_tab(entry.entry_id)?;
        if given {
            // An offer no window has shown yet is still one when the next page
            // is handed the same text.
            self.handed_back
                .borrow_mut()
                .entry(entry.buffer_id.clone())
                .or_insert(handed);
        }
        Ok(given)
    }

    /// Opens `tab`, a new note with no file, for the text of `entry`, which has no
    /// note to go back to, and offers it there ([`Self::offer_unsaved_text`]).
    /// Answers the note's row, or `None` when the entry is not in the journal any
    /// more, and then opens nothing.
    ///
    /// The row and the text are the note's in one transaction, so no launch finds
    /// an empty tab, or the text without one.
    ///
    /// # Errors
    ///
    /// [`StorageError::Database`] when a write fails, which leaves the entry as
    /// it was.
    pub fn open_tab_for_unsaved_text(
        &self,
        entry: &UnsavedText,
        tab: &BufferDocument,
    ) -> StorageResult<Option<BufferDocument>> {
        let tx = self.conn.unchecked_transaction()?;
        if !UnsavedJournal::new(&tx).give_to_new_note(entry.entry_id, &tab.id)? {
            return Ok(None);
        }
        queries::insert_buffer(&tx, tab)?;
        queries::place_tab_last(&tx, &tab.id)?;
        let opened = queries::get_buffer(&tx, &tab.id)?;
        tx.commit()?;
        self.handed_back
            .borrow_mut()
            .insert(tab.id.clone(), Handed::AsAnOffer);
        Ok(Some(opened))
    }

    /// Settles text handed to note `id`'s tab, now that the tab was seen to carry
    /// `carried`: it is the tab's when that is the same text, and released when it
    /// is not.
    fn settle_hand_back(&self, id: &str, carried: Option<&str>) -> StorageResult<()> {
        let Some(handed) = self.handed_back.borrow().get(id).copied() else {
            return Ok(());
        };
        let journal = UnsavedJournal::new(&self.conn);
        let is_held = match (carried, handed) {
            (Some(text), Handed::AsAnOffer) => journal.mark_offered(id, text)?,
            (Some(text), Handed::Back) => journal.tab_entry_holds(id, text)?,
            (None, _) => false,
        };
        if !is_held {
            journal.release(id)?;
        }
        self.handed_back.borrow_mut().remove(id);
        Ok(())
    }

    /// Drops journal entry `entry_id`, whose text the launch has put on disk,
    /// returning whether it was there.
    pub fn remove_unsaved_text_entry(&self, entry_id: i64) -> StorageResult<bool> {
        UnsavedJournal::new(&self.conn).remove(entry_id)
    }

    /// Everything the journal holds. A row that does not decode is logged,
    /// left in the table and reported apart from the rest.
    pub fn unsaved_text(&self) -> StorageResult<JournalRead> {
        UnsavedJournal::new(&self.conn).read()
    }

    /// The newest text the journal holds for note `id`, of those that decode.
    pub fn newest_unsaved_text(&self, id: &str) -> StorageResult<Option<UnsavedText>> {
        UnsavedJournal::new(&self.conn).newest_of(id)
    }

    /// How many notes have an entry in the journal.
    pub fn unsaved_text_count(&self) -> StorageResult<usize> {
        UnsavedJournal::new(&self.conn).count()
    }

    /// Moves what a 0.5 snapshot was holding into the journal and empties the
    /// snapshots of note text ([`carry_over_legacy_snapshots`]).
    pub fn carry_over_legacy_snapshots(&self) -> StorageResult<LegacyCarryOver> {
        carry_over_legacy_snapshots(&self.conn)
    }

    /// Returns page accounting for the underlying database file.
    pub fn database_stats(&self) -> StorageResult<DatabaseStats> {
        maintenance::read_stats(&self.conn)
    }

    /// Checkpoints the write-ahead log and reclaims free pages when they
    /// dominate the database file.
    pub fn run_maintenance(&self) -> StorageResult<MaintenanceOutcome> {
        maintenance::run_maintenance(&self.conn)
    }

    /// The file the store's database lives in; `None` for one held in memory.
    pub fn database_path(&self) -> Option<PathBuf> {
        self.conn
            .path()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    }

    /// Records that a note's file was read into its tab, with the bytes that
    /// were read.
    ///
    /// The row's `updated_at` records when Jotra last learned what the file
    /// holds. A file that changed under an open tab and was reloaded into it
    /// used to leave that stamp where it was, and 0.5's crash snapshot, taken
    /// before the change, then read as newer than the row and was written back
    /// over the file: an applied edit reverted by the next unclean launch.
    /// Reading a file into a tab is Jotra learning what it holds, so it moves
    /// the stamp. The one comparison left that reads it is the carry-over of a
    /// 0.5 snapshot ([`jotra_core::recovery::resolve_recovery`]).
    ///
    /// `read` is what the bytes say of the file, with the modification time
    /// asked before them ([`ReadText::modified`]), and comes back as the state
    /// the file is now known to be in, which the caller records for the write
    /// guard. `None` for a note with no file, which has nothing to be in sync
    /// with.
    ///
    /// # Errors
    ///
    /// [`StorageError`] when the row cannot be read or written.
    pub fn note_synced_from_disk(
        &self,
        id: &str,
        read: DiskState,
    ) -> StorageResult<Option<DiskState>> {
        let doc = queries::get_buffer(&self.conn, id)?;
        self.remember_tab_bytes(id, read.hash);
        queries::update_size_and_timestamp(&self.conn, id, read.size)?;
        Ok(doc.source_path.map(|_| read))
    }
}

/// A note's text as the index wants it: whatever the file holds, or nothing
/// when the note has no file yet or its file has gone missing.
///
/// The index tolerates both. A note with no file holds no text to index, and
/// a file that vanished under an open tab is recreated by the next save, so
/// neither is a reason to fail a reindex.
/// The filesystem flags on `path`, or `None` when the platform has none to
/// report or the file is gone.
///
/// macOS is the only platform with `SF_DATALESS`; everywhere else this is a
/// constant `None` and the check that reads it folds away.
#[cfg(target_os = "macos")]
pub fn dataless_flags(path: &Path) -> Option<u32> {
    use std::os::macos::fs::MetadataExt;
    lookup::metadata(path).ok().map(|m| m.st_flags())
}

/// [`dataless_flags`] on a platform with no such flag.
#[cfg(not(target_os = "macos"))]
pub fn dataless_flags(_path: &Path) -> Option<u32> {
    None
}

/// One save of a note's file, planned under the store
/// ([`BufferStore::plan_source_write`]) and landed without it.
pub struct SourceWrite<'a> {
    target: PathBuf,
    bytes: Cow<'a, [u8]>,
    encoding: TextEncoding,
    doc: BufferDocument,
    only_a_new_file: bool,
    history: Option<Arc<NoteHistoryStore>>,
    write_lock: Option<WriteLock>,
}

impl SourceWrite<'_> {
    /// The row the write was planned from.
    pub fn doc(&self) -> &BufferDocument {
        &self.doc
    }

    /// The encoding the planned bytes are in.
    pub fn encoding(&self) -> TextEncoding {
        self.encoding
    }

    /// The bytes the file holds once the write has landed.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The same write for a path Jotra named for the file it makes there, so
    /// one that is there already belongs to somebody else: it is left alone,
    /// and no copy is set beside it, since the caller names the file again.
    pub fn into_new_file(self) -> Self {
        Self {
            only_a_new_file: true,
            ..self
        }
    }

    /// Writes the planned bytes unless that would lose a change Jotra never
    /// read: [`write_note_guarded`] with the version store and the data
    /// folder's write lock, which `jotra mcp` holds across the same compare
    /// and rename (AM-40).
    ///
    /// # Errors
    ///
    /// [`StorageError::SourceChangedOnDisk`] when the file changed under Jotra
    /// and holds something other than what is being written, or when a write
    /// that makes its file ([`Self::into_new_file`]) finds one there;
    /// [`StorageError::SourceNotDownloaded`] when the file has not finished
    /// downloading; [`StorageError::Io`] when the file cannot be read or
    /// written.
    pub fn land(
        &self,
        last_known: Option<DiskState>,
        before_write: BeforeWrite<'_>,
    ) -> StorageResult<WriteOutcome> {
        let keep = self
            .history
            .as_deref()
            .map(|store| crate::guarded::keep_versions(store, &self.target));
        let (on_disk, on_conflict) = match self.only_a_new_file {
            true => (DiskRead::Read(None), ConflictPolicy::RefuseOnly),
            false => (DiskRead::Fresh, ConflictPolicy::RefuseWithCopy),
        };
        write_note_guarded(
            GuardedWrite {
                target: &self.target,
                bytes: &self.bytes,
                last_known,
                on_disk,
                dataless: None,
                origin: WriteOrigin::Editor,
                on_conflict,
                history: keep.as_ref().map(|hook| hook as &dyn Fn(WriteCapture<'_>)),
                lock: self.write_lock.as_ref(),
            },
            before_write,
        )
    }
}

/// What the index needs to know of a file a row is taken to, asked of the disk
/// before the store is taken ([`BufferStore::move_to_file`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MovedFile {
    /// The key the index keeps the file under at its old path, for one the
    /// notes folder held.
    left: Option<String>,
    /// The file at its new path, for one the index takes.
    now: Option<NoteToIndex>,
}

impl MovedFile {
    /// What the index of the notes folder `notes_root` needs to know of a file
    /// that went from `from`, when it had a path, to `to`.
    pub fn between(notes_root: &Path, from: Option<&Path>, to: &Path) -> Self {
        Self {
            left: from.and_then(|from| notes_index::key_in_folder(notes_root, from)),
            now: notes_index::note_to_index(notes_root, to),
        }
    }
}

/// Text the unsaved-text journal kept, planned onto its note's file
/// ([`BufferStore::plan_recovered_write`]) and landed without the store.
pub struct RecoveredWrite {
    target: PathBuf,
    /// The text as the journal kept it.
    kept: String,
    line_ending: LineEnding,
    encoding: TextEncoding,
    history: Option<Arc<NoteHistoryStore>>,
    write_lock: Option<WriteLock>,
}

/// What [`RecoveredWrite::land`] did.
pub struct RecoveredLanding {
    /// Where the text is now.
    pub text: RecoveredText,
    /// The write that made the note's file, when one did.
    written: Option<WriteOutcome>,
}

impl RecoveredWrite {
    /// The file the note's row names.
    pub fn target(&self) -> &Path {
        &self.target
    }

    /// Writes the text into the note's file, or beside it when the file moved
    /// on ([`BufferStore::restore_recovered_content`]).
    ///
    /// # Errors
    ///
    /// [`StorageError::Io`] when the file cannot be read or written.
    pub fn land(
        &self,
        before_write: BeforeWrite<'_>,
        dataless: DatalessProbe<'_>,
    ) -> StorageResult<RecoveredLanding> {
        self.land_while(&|| true, before_write, dataless)
    }

    /// [`Self::land`] for a caller that gives up on a file that does not
    /// answer, with `is_awaited` saying whether it still waits. Nothing is
    /// written once it does not: the text is still in the journal, and the next
    /// launch would write it a second time.
    ///
    /// # Errors
    ///
    /// As [`Self::land`], and for a write that was not made.
    pub fn land_while(
        &self,
        is_awaited: &dyn Fn() -> bool,
        before_write: BeforeWrite<'_>,
        dataless: DatalessProbe<'_>,
    ) -> StorageResult<RecoveredLanding> {
        let path = self.target.as_path();
        let still_awaited = || match is_awaited() {
            true => Ok(()),
            false => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "nobody waits for the file any more",
            )),
        };

        // The journal holds the editor's text, so the note's own ending goes
        // back on before it is compared or written. An entry carried over
        // from a 0.5 snapshot can instead hold the file's bytes as they were
        // read, mixed endings and all, which re-encoding would settle onto
        // their majority; so the text as kept is compared too, and a file
        // holding either is one nothing happened to.
        let encoded = self.line_ending.apply(&self.kept);
        let set_aside = |on_disk: Option<DiskState>| -> StorageResult<(RecoveredLanding, PathBuf)> {
            still_awaited()?;
            let copy =
                write_recovered_copy(path, encoded.as_bytes(), chrono::Utc::now(), before_write)?;
            let text = RecoveredText::SetAside {
                on_disk,
                copy: copy.clone(),
            };
            let written = None;
            Ok((RecoveredLanding { text, written }, copy))
        };

        let flags = match dataless {
            Some(probe) => probe(path),
            None => dataless_flags(path),
        };
        if is_not_downloaded(flags) {
            let (landing, copy) = set_aside(None)?;
            warn!(
                note = %file_name_only(&path.to_string_lossy()),
                recovered = %file_name_only(&copy.to_string_lossy()),
                "the file has not finished downloading; the recovered text was written beside it"
            );
            return Ok(landing);
        }

        let measured = lookup::metadata(path)
            .ok()
            .filter(|meta| meta.is_file())
            .map(|meta| meta.len());
        if measured.is_some_and(|size| !jotra_core::recovery::reads_file_to_restore(size)) {
            let (landing, copy) = set_aside(None)?;
            warn!(
                note = %file_name_only(&path.to_string_lossy()),
                recovered = %file_name_only(&copy.to_string_lossy()),
                "the file is over the size Jotra opens without asking; the recovered text was written beside it"
            );
            return Ok(landing);
        }

        // The file's encoding cannot hold the text: it goes beside the note,
        // as UTF-8 like every file Jotra creates, and the note is left as it
        // is (ADR-049).
        let file_bytes = match self.encoding.encode(&encoded) {
            Ok(file_bytes) => file_bytes,
            Err(lossy) => {
                let (landing, copy) = set_aside(read_disk_state(path)?)?;
                warn!(
                    note = %file_name_only(&path.to_string_lossy()),
                    recovered = %file_name_only(&copy.to_string_lossy()),
                    error = %lossy,
                    "the file's encoding cannot hold the recovered text; it was written beside it"
                );
                return Ok(landing);
            }
        };
        let incoming = jotra_core::hash::sha256_bytes(&file_bytes);
        let as_kept = jotra_core::hash::sha256_bytes(self.kept.as_bytes());

        if let Some(state) = read_disk_state(path)? {
            if state.hash != incoming && state.hash != as_kept {
                let (landing, copy) = set_aside(Some(state))?;
                warn!(
                    note = %file_name_only(&path.to_string_lossy()),
                    recovered = %file_name_only(&copy.to_string_lossy()),
                    "the file moved on while Jotra was down; the recovered text was written beside it"
                );
                return Ok(landing);
            }
            // The file already holds the recovered text, so there is nothing
            // to restore. Writing it anyway would move the modification time
            // and swap the inode for bytes that did not change, which a sync
            // client reads as an edit and uploads. Same answer the save path
            // gives.
            return Ok(RecoveredLanding {
                text: RecoveredText::Restored(state),
                written: None,
            });
        }

        still_awaited()?;
        let keep = self
            .history
            .as_deref()
            .map(|store| crate::guarded::keep_versions(store, path));
        let outcome = write_note_guarded(
            GuardedWrite {
                target: path,
                bytes: &file_bytes,
                last_known: None,
                // The read above found no file at the path, so there is
                // nothing for the guard to weigh the write against.
                on_disk: DiskRead::Read(None),
                dataless,
                origin: WriteOrigin::Restore,
                on_conflict: ConflictPolicy::RefuseOnly,
                history: keep.as_ref().map(|hook| hook as &dyn Fn(WriteCapture<'_>)),
                lock: self.write_lock.as_ref(),
            },
            before_write,
        )?;
        Ok(RecoveredLanding {
            text: RecoveredText::Restored(outcome.disk_state),
            written: Some(outcome),
        })
    }
}

/// A file read once, answering both questions asked of it.
pub struct NoteFileState {
    /// What the write guard compares: the digest of the bytes as they are,
    /// line endings and all, plus the size and modification time.
    pub disk: DiskState,
    /// What the editor compares its document against: the digest of the
    /// file's text in its encoding
    /// ([`TextEncoding::comparison_digest_hex`]).
    pub comparison_hash: String,
}

/// What `path` holds right now, or `None` when there is no file there, for a
/// note that reads its file in `encoding`.
///
/// One read answers both: a second read to compute the other digest could see
/// a different version of a file being written while this runs, and the two
/// answers would then describe two different files.
pub fn read_note_file_state(
    path: &Path,
    encoding: TextEncoding,
) -> StorageResult<Option<NoteFileState>> {
    Ok(read_note_file(path, |_| encoding)?.map(|(state, _)| state))
}

/// [`read_note_file_state`] with the bytes it was read from, for a caller that
/// keeps them as well, so the file is read once. `encoding_of` answers the
/// encoding the note reads the bytes found in, which they can have a say in
/// ([`EncodingEvidence`]).
pub fn read_note_file(
    path: &Path,
    encoding_of: impl FnOnce(&[u8]) -> TextEncoding,
) -> StorageResult<Option<(NoteFileState, Vec<u8>)>> {
    let Some(bytes) = read_if_there(path)? else {
        return Ok(None);
    };
    let state = NoteFileState {
        comparison_hash: encoding_of(&bytes).comparison_digest_hex(&bytes),
        disk: disk_state_of(path, &bytes),
    };
    Ok(Some((state, bytes)))
}

/// What `path` holds right now, for the write guard alone: the SHA-256 and
/// no comparison digest.
pub fn read_disk_state(path: &Path) -> StorageResult<Option<DiskState>> {
    Ok(read_if_there(path)?.map(|bytes| disk_state_of(path, &bytes)))
}

/// [`read_disk_state`] with the bytes it was taken from, read once.
pub fn read_disk_state_and_bytes(path: &Path) -> StorageResult<Option<(DiskState, Vec<u8>)>> {
    Ok(read_if_there(path)?.map(|bytes| (disk_state_of(path, &bytes), bytes)))
}

/// The bytes at `path`, or `None` when no file is there.
fn read_if_there(path: &Path) -> StorageResult<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The guard's description of `bytes`, just read from `path`.
fn disk_state_of(path: &Path, bytes: &[u8]) -> DiskState {
    let metadata = lookup::metadata(path).ok();
    DiskState {
        hash: jotra_core::hash::sha256_bytes(bytes),
        size: metadata
            .as_ref()
            .map(|m| m.len())
            .unwrap_or(bytes.len() as u64),
        mtime: metadata.as_ref().and_then(|m| m.modified().ok()),
    }
}

/// The names `dir` already holds, lowercased the way the dedupe compares them.
pub(crate) fn taken_names(dir: &Path) -> std::collections::HashSet<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return std::collections::HashSet::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().to_lowercase())
        .collect()
}

/// What tells each note's encoding beside its row, for one session.
///
/// It has a lock of its own, held for one look or one entry at a time, so the
/// watchers read it while a command holds the store.
#[derive(Debug, Default)]
pub struct EncodingRecord(Mutex<HashMap<String, EncodingEvidence>>);

impl EncodingRecord {
    /// What is known of note `id`'s file: nothing for a note with no entry.
    pub fn evidence(&self, id: &str) -> EncodingEvidence {
        self.notes().get(id).copied().unwrap_or_default()
    }

    fn notes(&self) -> MutexGuard<'_, HashMap<String, EncodingEvidence>> {
        self.0.lock().unwrap_or_else(|poisoned| {
            tracing::error!(location = "encoding_record", "recovered poisoned mutex");
            poisoned.into_inner()
        })
    }
}

/// What tells which encoding a note's file is in, beside the row that records
/// one ([`BufferStore::encoding_evidence`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EncodingEvidence {
    /// Nothing this session. The file as the row's size and stamp describe it
    /// was last read or written in the row's encoding.
    #[default]
    Row,
    /// A stat found the file at another size than that, so the row describes
    /// another text.
    Resized,
    /// What this session last read or wrote, and its encoding.
    Bytes(KnownEncoding),
}

impl EncodingEvidence {
    /// The encoding `doc`'s file is read in now that it holds `bytes`.
    /// `changed` is when the file says it was last written, asked before the
    /// bytes were read.
    pub fn encoding_of(
        self,
        doc: &BufferDocument,
        changed: Option<SystemTime>,
        bytes: &[u8],
    ) -> TextEncoding {
        let recorded = doc.encoding.unwrap_or_else(TextEncoding::utf8);
        let on_record = || {
            bytes.len() as u64 == doc.size_bytes
                && changed.is_some_and(|changed| changed <= SystemTime::from(doc.updated_at))
        };
        match self {
            Self::Row if on_record() => recorded.with_bom_of(bytes),
            _ => self.encoding_since(recorded, bytes),
        }
    }

    /// The encoding a file recorded in `recorded` is read in, for `bytes` the
    /// row does not describe.
    pub fn encoding_since(self, recorded: TextEncoding, bytes: &[u8]) -> TextEncoding {
        match self {
            Self::Row | Self::Resized => recorded.following(bytes),
            Self::Bytes(known) => recorded.following_known(bytes, Some(known)),
        }
    }
}

/// The encodings the open tabs read their files in, for what reads and writes
/// those files beside them (ADR-049).
///
/// A file is named by its resolved path without the prefix Windows puts on one
/// ([`crate::paths::strip_verbatim_prefix`]), as the app spells an open file.
pub trait OpenFileEncodings: Sync {
    /// The encoding the tab holding `file` reads it in now that it holds
    /// `bytes`. `None` for a file no tab holds and for one whose tab shows a
    /// view of it.
    fn encoding_of(&self, file: &Path, bytes: &[u8]) -> Option<TextEncoding>;

    /// Hears that a write left `file` holding `bytes`, in `encoding`, so the
    /// tab holding it reads them in the encoding they were written in
    /// ([`BufferStore::remember_encoding`]).
    fn wrote(&self, file: &Path, bytes: &[u8], encoding: TextEncoding);
}

/// Reads the text of `doc`'s file with the bytes it was read from
/// ([`BufferStore::read_text`] for a row already in hand), in the encoding the
/// row records and no other.
///
/// Reads no row, so a caller holding the store can let it go for the read
/// (ADR-047).
pub fn read_doc_text(doc: &BufferDocument) -> StorageResult<ReadText> {
    let recorded = doc.encoding.unwrap_or_else(TextEncoding::utf8);
    read_doc_text_in(doc, |_, bytes| recorded.with_bom_of(bytes))
}

/// [`read_doc_text`] in the encoding the file is in now, which another program
/// can have changed since the row recorded one ([`EncodingEvidence`]). The
/// answer names it ([`ReadText::encoding`]).
pub fn read_doc_text_as_it_is(
    doc: &BufferDocument,
    evidence: EncodingEvidence,
) -> StorageResult<ReadText> {
    read_doc_text_in(doc, |changed, bytes| {
        evidence.encoding_of(doc, changed, bytes)
    })
}

/// The read both make, in the encoding `encoding_of` answers for the file's
/// modification time and its bytes.
fn read_doc_text_in(
    doc: &BufferDocument,
    encoding_of: impl FnOnce(Option<SystemTime>, &[u8]) -> TextEncoding,
) -> StorageResult<ReadText> {
    let Some(source_path) = doc.source_path.as_deref() else {
        return Ok(ReadText {
            text: String::new(),
            encoding: None,
            modified: None,
            bytes: ReadBytes::NoFile,
        });
    };
    let metadata = lookup::metadata(Path::new(source_path))?;
    let modified = metadata.modified().ok();
    let size_bytes = metadata.len();
    if let FileOpenMode::Refused { .. } =
        jotra_core::file_ops::classify_size(size_bytes, doc.read_only)
    {
        return Err(StorageError::FileTooLarge { size_bytes });
    }
    let bytes = std::fs::read(source_path)?;
    if doc.read_only {
        // A NUL alone decides here, as it did when the row was made: a row
        // opened as a hex view before UTF-16 was text (ADR-049) stays one
        // until the file is opened again.
        let prefix = &bytes[..bytes.len().min(jotra_core::file_ops::BINARY_CHECK_BYTES)];
        let text = if prefix.contains(&0) {
            jotra_core::file_ops::generate_hex_dump(&bytes, doc.size_bytes as usize)
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        };
        return Ok(ReadText {
            text,
            encoding: None,
            modified,
            bytes: ReadBytes::Raw(bytes),
        });
    }
    let encoding = encoding_of(modified, &bytes);
    // Bytes that are already the text are handed over as the text rather
    // than copied, so a file in the large tiers is held once.
    Ok(match encoding.decode_owned(bytes)? {
        OwnedText::Bytes(text) => ReadText {
            text,
            encoding: Some(encoding),
            modified,
            bytes: ReadBytes::Text,
        },
        OwnedText::Decoded { text, bytes } => ReadText {
            text,
            encoding: Some(encoding),
            modified,
            bytes: ReadBytes::Raw(bytes),
        },
    })
}

/// A note's text for the index, read in the encoding its file is in now, which
/// another program can have changed since the row recorded one
/// ([`EncodingEvidence`]); empty for a note with no file and for bytes that are
/// not text in it.
///
/// Reads whatever file `doc` names: [`BufferStore::reindex_target`] is what
/// says whether the index takes it.
pub fn read_indexable_text(doc: &BufferDocument, evidence: EncodingEvidence) -> String {
    match doc.source_path.as_deref() {
        Some(path) => read_text_for_index(doc, evidence, Path::new(path)),
        None => String::new(),
    }
}

/// The text the index records for `doc` from `bytes`, its file's bytes, in
/// `encoding`: empty for a read-only row, one over [`THRESHOLD_NORMAL_BYTES`],
/// and bytes that are not text in it.
pub fn indexable_text_of(doc: &BufferDocument, encoding: TextEncoding, bytes: &[u8]) -> String {
    match holds_text(doc) {
        true => decode_indexable(encoding, bytes),
        false => String::new(),
    }
}

/// [`indexable_text_of`] the file at `path`, where it is before its row names
/// it, in the encoding the row and the bytes say it is in; read only for a row
/// whose text the index can hold.
pub fn indexable_text_at(doc: &BufferDocument, path: &Path) -> String {
    match holds_text(doc) {
        true => read_text_for_index(doc, EncodingEvidence::Row, path),
        false => String::new(),
    }
}

/// Whether the index can hold `doc`'s text, wherever its file is.
fn holds_text(doc: &BufferDocument) -> bool {
    !doc.read_only && doc.size_bytes <= THRESHOLD_NORMAL_BYTES
}

fn read_text_for_index(doc: &BufferDocument, evidence: EncodingEvidence, path: &Path) -> String {
    let changed = lookup::metadata(path)
        .ok()
        .and_then(|metadata| metadata.modified().ok());
    std::fs::read(path)
        .map(|bytes| decode_indexable(evidence.encoding_of(doc, changed, &bytes), &bytes))
        .unwrap_or_default()
}

fn decode_indexable(encoding: TextEncoding, bytes: &[u8]) -> String {
    encoding
        .decode(bytes)
        .map(Cow::into_owned)
        .unwrap_or_default()
}

/// A note's text and the bytes of its file, read once.
///
/// The two differ for a file that is not UTF-8, and each has its own reader:
/// the editor takes the text, while the record of what the file holds, the
/// write guard and the version history take the bytes ([`ReadText::bytes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadText {
    /// The text as the editor shows it.
    pub text: String,
    /// The encoding the text was read in. `None` for a note with no file yet
    /// and for a read-only row, whose text is a view of its file.
    pub encoding: Option<TextEncoding>,
    /// When the file said it was last written, asked before its bytes were
    /// read: a file written in between is on record as older than it is, and
    /// is read again. `None` for a note with no file yet and for a file that
    /// does not say.
    pub modified: Option<SystemTime>,
    bytes: ReadBytes,
}

/// Where the file's bytes are: nowhere, in the text itself, or held apart.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReadBytes {
    NoFile,
    Text,
    Raw(Vec<u8>),
}

impl ReadText {
    /// The file's bytes as read, `None` for a note with no file yet.
    pub fn bytes(&self) -> Option<&[u8]> {
        match &self.bytes {
            ReadBytes::NoFile => None,
            ReadBytes::Text => Some(self.text.as_bytes()),
            ReadBytes::Raw(bytes) => Some(bytes),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use jotra_core::buffer::document::BufferDocument;
    use jotra_core::buffer::manager::BufferManager;
    use jotra_core::file_ops::THRESHOLD_NORMAL_BYTES;
    use tempfile::TempDir;

    use super::BufferStore;
    use crate::database::connection::open_database;
    use crate::database::migrations::run_migrations;
    use crate::notes_index::NotesIndexStore;

    /// A store over a notes folder in `dir`, with a row for a file named
    /// `name` in that folder, recorded as `size_bytes` long and `read_only`.
    fn store_with_note(
        dir: &TempDir,
        name: &str,
        size_bytes: u64,
        read_only: bool,
    ) -> (BufferStore, String) {
        let db_path = dir.path().join("jotra.db");
        let conn = open_database(&db_path).expect("open_database");
        run_migrations(&conn).expect("migrations");
        let notes = dir.path().join("Jotra");
        std::fs::create_dir_all(&notes).expect("notes dir");
        let notes = notes.canonicalize().expect("canonical notes");
        let path = notes.join(name);
        std::fs::write(&path, "# Note\n").expect("write the note");
        let mut store = BufferStore::new(conn, dir.path().join("buffers"));
        store.set_notes_root(notes);
        store.set_notes_index(Arc::new(NotesIndexStore::open(&db_path).expect("index")));
        let doc = BufferManager::new()
            .open_external(path.to_string_lossy().into_owned())
            .expect("open");
        let doc = BufferDocument {
            size_bytes,
            read_only,
            ..doc
        };
        store.open_from_path_unindexed(&doc).expect("row");
        (store, doc.id)
    }

    /// Whether a reindex of `id` read its file.
    fn reindex_reads_the_file(store: &BufferStore, id: &str) -> bool {
        let mut read = false;
        store
            .reindex_buffer_reading(id, |_| {
                read = true;
                String::new()
            })
            .expect("reindex");
        read
    }

    #[test]
    fn a_reindex_of_a_note_reads_its_file() {
        let dir = TempDir::new().expect("tempdir");
        let (store, id) = store_with_note(&dir, "Plan.md", 7, false);
        assert!(reindex_reads_the_file(&store, &id));
    }

    // Before the size check moved ahead of the read, the reindex read the whole
    // file and only then found it too large to index.
    #[test]
    fn a_reindex_of_a_row_over_the_normal_tier_reads_nothing() {
        let dir = TempDir::new().expect("tempdir");
        let (store, id) = store_with_note(&dir, "big.log", THRESHOLD_NORMAL_BYTES + 1, false);
        assert!(
            !reindex_reads_the_file(&store, &id),
            "the reindex read a file the index does not take"
        );
    }

    #[test]
    fn a_reindex_of_a_read_only_row_reads_nothing() {
        let dir = TempDir::new().expect("tempdir");
        let (store, id) = store_with_note(&dir, "generated.md", 10, true);
        assert!(
            !reindex_reads_the_file(&store, &id),
            "the reindex read a read-only row's file"
        );
    }
}
