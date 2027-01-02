//! Following the folder an open file lives in.
//!
//! Jotra opens files from anywhere: a git repository, `~/Downloads`, a folder
//! a colleague shared. Those files are edited by other programs too, and a tab
//! that has not looked at its file since it was opened is a tab that will
//! overwrite somebody else's work on its next save. The notes folder already
//! has a watcher of its own ([`super::handler::start_notes_watcher`]); this is
//! the rest of it.
//!
//! Two rules shape the whole module.
//!
//! **The parent folder is watched, never the file.** An atomic replace —
//! which is how Jotra, git, and every careful editor write — creates a new file
//! and renames it over the old one, so the inode a file-scoped watch is bound
//! to stops being the file. The watch survives the rename only if it is on the
//! folder (<https://docs.rs/notify/latest/notify/>).
//!
//! **A folder is watched once and released by the last tab in it.** Ten notes
//! from one repository cost one watch, and closing nine of them keeps it. The
//! count is the notes themselves rather than a number, so the same note opened
//! twice cannot leak a reference.
//!
//! Where the native backend cannot watch a folder at all — a network mount, a
//! FileProvider tree, a folder whose contents are not readable — that one
//! folder falls back to polling each entry's size and modification time
//! ([`super::poll::MetadataPollWatcher`]). The choice is per folder: one
//! unwatchable share does not put the rest of the machine on a timer.
//!
//! On macOS the native backend is one FSEvents stream over every folder,
//! rebuilt off the caller's thread, which never waits for it
//! ([`super::fsevents`]); `notify`'s own restarted its stream on the main
//! thread for every open and close and lost what changed during the restart.

use crate::poison::recover_poison;
use jotra_core::events::bus::{EventBus, JotraEvent};
use jotra_core::hash::Sha256Digest;
use jotra_core::notes::containment::lookup;
use jotra_core::notes::guard::DiskState;
use jotra_core::notes::identity::{classify_delete, DeleteVerdict, FileIdentity};
use jotra_core::notes::Writer;
use jotra_core::text_encoding::TextEncoding;
use jotra_core::watcher::change_event::{modification_is_news, ExternalChange};
use jotra_core::watcher::ignore::{SuppressDecision, DEFAULT_IGNORE_TTL};
use jotra_core::watcher::pending::{hold_window, HeldRemoval, HoldAnswer, PendingRemovals};
use jotra_core::watcher::sighting::{LastSeen, DEFAULT_SIGHTING_TTL};
use jotra_core::workspace::is_thrown_away;
use jotra_storage::paths::file_name_only;
use notify::{Config as NotifyConfig, RecursiveMode, Watcher};
use notify_debouncer_mini::{
    new_debouncer_opt, Config as DebounceConfig, DebounceEventResult, DebouncedEvent,
    DebouncedEventBatch, DebouncedEventKind,
};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

use super::handler::{ignore_key_path, IgnoreSet};
use super::moves::{FileTracking, MoveOutcome, NoteFiles};
use super::poll::with_listing_of;
use super::spelling::{is_below, is_same_path};

/// The debounce window both backends coalesce into, matching every other
/// watcher in the app.
pub const DEBOUNCE_WINDOW: Duration = Duration::from_millis(500);

/// How often the fallback backend looks, when it is the one being used.
///
/// Slower than the debounce window on purpose: polling is what a folder gets
/// when nothing better works, and the cost of a pass is a `stat` of every
/// entry in it.
pub const POLL_INTERVAL: Duration = Duration::from_secs(4);

/// The platform's own backend for the folders of open files, with reads
/// dropped before they are debounced.
#[cfg(target_os = "macos")]
type NativeWatcher = super::changes_only::ChangesOnly<super::fsevents::FsEventsWatcher>;

/// The platform's own backend for the folders of open files, with reads
/// dropped before they are debounced.
#[cfg(not(target_os = "macos"))]
type NativeWatcher = super::changes_only::ChangesOnly<notify::RecommendedWatcher>;

/// Which backend is watching a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatcherKind {
    /// The platform's own: FSEvents, inotify, ReadDirectoryChangesW.
    Native,
    /// Timed passes comparing each entry's size and modification time, for a
    /// folder the native backend refused.
    Poll,
}

/// What came of asking for a folder to be watched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchOutcome {
    /// The folder is watched, by this backend.
    Watching(WatcherKind),
    /// Nothing was added: the notes watcher already covers this folder.
    AlreadyCovered,
    /// Another caller is having the folder watched, this file with it.
    Underway,
    /// The note has no file to follow yet.
    NoFile,
    /// Nothing watches the folder: neither backend would, or the last tab in it
    /// closed first. A tab still open there works; it just will not hear about
    /// a change until something asks the file directly.
    Unwatchable,
}

/// Registering and releasing folder watches on one backend.
///
/// This is the seam the fallback is chosen through, and the reason it exists
/// as a trait: whether the native backend refuses a folder depends on the
/// filesystem under it, which a test machine cannot be made to have. A test
/// injects a backend that refuses and asserts which one was selected, rather
/// than asserting that polling works.
///
/// Callers ask at the same time, each about a folder of its own, and one of
/// those can be on a disk that is slow to answer.
pub trait DirWatcher: Send + Sync {
    /// Starts reporting changes to files directly inside `dir`.
    fn watch_dir(&self, dir: &Path) -> Result<(), String>;
    /// Stops reporting them.
    fn unwatch_dir(&self, dir: &Path) -> Result<(), String>;
}

/// A debouncer seen as a folder watcher.
///
/// Non-recursive: the folder holding an open file is the unit, and a recursive
/// watch on, say, a home directory or a repository with a `node_modules` in it
/// would report a flood nothing here can use.
///
/// One folder at a time reaches the debouncer's watcher, so a watcher that
/// lists a folder to watch it is given the listing: one that takes its time
/// then keeps no other folder waiting.
struct DebouncedDirs<W: Watcher> {
    debouncer: Mutex<notify_debouncer_mini::Debouncer<W>>,
}

impl<W: Watcher> DebouncedDirs<W> {
    fn new(debouncer: notify_debouncer_mini::Debouncer<W>) -> Self {
        Self {
            debouncer: Mutex::new(debouncer),
        }
    }

    fn ask(
        &self,
        question: impl FnOnce(&mut dyn Watcher) -> notify::Result<()>,
    ) -> Result<(), String> {
        let mut debouncer = recover_poison(self.debouncer.lock(), "watcher::open_files::backend");
        question(debouncer.watcher()).map_err(|e| e.to_string())
    }
}

impl<W: Watcher> DirWatcher for DebouncedDirs<W>
where
    notify_debouncer_mini::Debouncer<W>: Send,
{
    fn watch_dir(&self, dir: &Path) -> Result<(), String> {
        let watch = || self.ask(|watcher| watcher.watch(dir, RecursiveMode::NonRecursive));
        match W::kind() {
            notify::WatcherKind::Fsevent | notify::WatcherKind::PollWatcher => {
                with_listing_of(dir, watch)
            }
            _ => watch(),
        }
    }

    fn unwatch_dir(&self, dir: &Path) -> Result<(), String> {
        self.ask(|watcher| watcher.unwatch(dir))
    }
}

/// Who reports a folder's changes.
///
/// The registry records the folder of every open file, including folders it
/// does not watch itself. Which file belongs to which tab is a different
/// question from who is watching for changes to it, and the notes watcher
/// needs the first answer for the folders it owns the second half of. Keeping
/// only the folders this registry armed is what left a change inside the notes
/// folder with no way to find the tab holding that file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Coverage {
    /// This registry armed a backend for the folder and has to release it.
    Own(WatcherKind),
    /// One caller is asking the backends to take the folder or to let it go,
    /// and nobody else asks them about it until that caller is done
    /// ([`OpenFileRegistry::settle`]).
    Settling,
    /// Inside the notes tree, which `start_notes_watcher` already reports
    /// recursively. Recorded for the lookup and never armed: a second watch
    /// would report every change in it twice.
    NotesWatcher,
    /// Watched by nothing yet: a tab has just opened in it, or it was in the
    /// notes tree until Jotra used another folder.
    Unwatched {
        /// Whether somebody is about to have it watched: the tab that opened in
        /// it, or whoever [`OpenFileRegistry::take_left_dirs`] gave it to.
        is_taken: bool,
    },
}

/// One folder and the open notes whose files live in it.
#[derive(Debug)]
struct WatchedDir {
    coverage: Coverage,
    /// Note id to the file it was opened from. Its length is the folder's
    /// reference count, which is why it is a map of notes rather than a
    /// number: the same note asking twice cannot count twice.
    notes: HashMap<String, PathBuf>,
}

/// Where every open file lives, which folders are watched, and by which
/// backend.
///
/// Every path stored here has been through [`ignore_key_path`], the same
/// resolution the ignore stamps use, so a path the watcher delivers and a path
/// a save recorded are the same string.
pub struct OpenFileRegistry {
    native: Box<dyn DirWatcher>,
    poll: Box<dyn DirWatcher>,
    record: Mutex<Record>,
}

/// What [`OpenFileRegistry`] holds about the open files.
struct Record {
    notes_root: PathBuf,
    dirs: HashMap<PathBuf, WatchedDir>,
    /// Note id to the folder holding its file, so releasing a note does not
    /// need the path the open used.
    homes: HashMap<String, PathBuf>,
}

/// The record, held by this thread.
///
/// Every opening and closing tab waits for it, so nothing on the thread asks
/// the disk before this is dropped, and a backend, which reads the folder it is
/// given, is asked nothing either ([`lookup::SharedHold`], ADR-047 rule 3).
struct HeldRecord<'a> {
    record: MutexGuard<'a, Record>,
    _held: lookup::SharedHold,
}

impl Deref for HeldRecord<'_> {
    type Target = Record;

    fn deref(&self) -> &Record {
        &self.record
    }
}

impl DerefMut for HeldRecord<'_> {
    fn deref_mut(&mut self) -> &mut Record {
        &mut self.record
    }
}

/// What the caller settling a folder has had from the backends.
#[derive(Debug, Clone, Copy)]
enum Had {
    /// None of them has the folder.
    Nothing,
    /// This one has it.
    Watch(WatcherKind),
    /// None of them will have it.
    Refusal,
}

/// What is left to do to settle a folder.
#[derive(Debug, Clone, Copy)]
enum Next {
    /// Nothing, and this came of it.
    Done(WatchOutcome),
    /// Have it watched.
    Arm,
    /// Have this backend let it go.
    Release(WatcherKind),
}

impl Record {
    /// Records note `note_id` as open on `file`, which is in `dir`.
    fn put_in(&mut self, note_id: &str, dir: &Path, file: &Path) {
        self.dirs
            .entry(dir.to_path_buf())
            .or_insert_with(|| WatchedDir {
                coverage: Coverage::Unwatched { is_taken: true },
                notes: HashMap::new(),
            })
            .notes
            .insert(note_id.to_string(), file.to_path_buf());
        self.homes.insert(note_id.to_string(), dir.to_path_buf());
    }

    /// Takes note `note_id` out of the folder it is in, and names that folder
    /// when nothing is left open in it.
    fn take_out(&mut self, note_id: &str) -> Option<PathBuf> {
        let dir = self.homes.remove(note_id)?;
        let watched = self.dirs.get_mut(&dir)?;
        watched.notes.remove(note_id);
        watched.notes.is_empty().then_some(dir)
    }

    /// Drops `dir`, and with it where the notes in it are.
    fn forget(&mut self, dir: &Path) {
        let Some(watched) = self.dirs.remove(dir) else {
            return;
        };
        for note_id in watched.notes.keys() {
            self.homes.remove(note_id);
        }
    }

    /// Gives the caller `dir` to settle, with what the backends have of it, or
    /// says what came of it where another caller is at it or nobody is open in
    /// it any more.
    fn claim(&mut self, dir: &Path) -> Result<Had, WatchOutcome> {
        let Some(watched) = self.dirs.get_mut(dir) else {
            return Err(WatchOutcome::Unwatchable);
        };
        let had = match watched.coverage {
            Coverage::Settling => return Err(WatchOutcome::Underway),
            Coverage::Own(kind) => Had::Watch(kind),
            Coverage::NotesWatcher | Coverage::Unwatched { .. } => Had::Nothing,
        };
        watched.coverage = Coverage::Settling;
        Ok(had)
    }

    /// What the caller settling `dir` does next, having `had` this much from
    /// the backends, and the end of its settling when that is nothing.
    fn next(&mut self, dir: &Path, had: Had) -> Next {
        let is_in_notes = dir.starts_with(&self.notes_root);
        let Some(watched) = self.dirs.get_mut(dir) else {
            return Next::Done(WatchOutcome::Unwatchable);
        };
        let is_open = !watched.notes.is_empty();
        match had {
            Had::Watch(kind) if is_open && !is_in_notes => {
                watched.coverage = Coverage::Own(kind);
                Next::Done(WatchOutcome::Watching(kind))
            }
            Had::Watch(kind) => Next::Release(kind),
            Had::Nothing | Had::Refusal if is_open && is_in_notes => {
                watched.coverage = Coverage::NotesWatcher;
                Next::Done(WatchOutcome::AlreadyCovered)
            }
            Had::Nothing if is_open => Next::Arm,
            // A folder nothing watches is not recorded as one that is. The
            // notes in it are still open, they just get no events.
            Had::Nothing | Had::Refusal => {
                self.forget(dir);
                Next::Done(WatchOutcome::Unwatchable)
            }
        }
    }

    /// The file note `note_id` is open on.
    fn file_of(&self, note_id: &str) -> Option<&Path> {
        let file = self.dirs.get(self.homes.get(note_id)?)?.notes.get(note_id);
        file.map(PathBuf::as_path)
    }
}

impl OpenFileRegistry {
    /// A registry over two backends, skipping anything already covered by the
    /// notes watcher rooted at `notes_root`.
    pub fn new(native: Box<dyn DirWatcher>, poll: Box<dyn DirWatcher>, notes_root: &Path) -> Self {
        Self {
            native,
            poll,
            record: Mutex::new(Record {
                notes_root: ignore_key_path(notes_root),
                dirs: HashMap::new(),
                homes: HashMap::new(),
            }),
        }
    }

    #[track_caller]
    fn record(&self) -> HeldRecord<'_> {
        HeldRecord {
            record: recover_poison(self.record.lock(), "watcher::open_files::record"),
            _held: lookup::SharedHold::taken_at(Location::caller()),
        }
    }

    /// Points the registry at a new notes folder, moving every folder that
    /// changed sides.
    ///
    /// A folder that has just become part of the notes tree gives up its own
    /// watch, or every change in it is reported twice. One that has just left
    /// it was relying on the notes watcher, which no longer reaches it, and is
    /// only marked here: watching it reads it, and a folder Jotra leaves can be
    /// on a disk that no longer answers ([`Self::arm_left`]).
    pub fn set_notes_root(&self, notes_root: &Path) {
        let root = ignore_key_path(notes_root);
        let mut taken_over = Vec::new();
        {
            let mut record = self.record();
            if root == record.notes_root {
                return;
            }
            for (dir, watched) in &mut record.dirs {
                let is_in_notes = dir.starts_with(&root);
                match watched.coverage {
                    Coverage::Own(_) if is_in_notes => taken_over.push(dir.clone()),
                    Coverage::Unwatched { .. } if is_in_notes => {
                        watched.coverage = Coverage::NotesWatcher;
                    }
                    Coverage::NotesWatcher if !is_in_notes => {
                        watched.coverage = Coverage::Unwatched { is_taken: false };
                    }
                    // Whoever is settling a folder reads the root again.
                    Coverage::Own(_)
                    | Coverage::Settling
                    | Coverage::NotesWatcher
                    | Coverage::Unwatched { .. } => {}
                }
            }
            record.notes_root = root;
        }
        for dir in taken_over {
            self.settle(&dir);
        }
    }

    /// The folders that left the notes tree and are not watched yet.
    ///
    /// Each is given out once. Whoever takes one asks the disk about it, and on
    /// a disk that no longer answers that keeps the one thread, not the next
    /// one to ask for the folders left since.
    pub fn take_left_dirs(&self) -> Vec<PathBuf> {
        let mut left = Vec::new();
        for (dir, watched) in &mut self.record().dirs {
            if watched.coverage == (Coverage::Unwatched { is_taken: false }) {
                watched.coverage = Coverage::Unwatched { is_taken: true };
                left.push(dir.clone());
            }
        }
        left
    }

    /// Watches `dir`, when it is a folder that left the notes tree, and answers
    /// whether it is watched from here on.
    ///
    /// A folder nothing will watch is forgotten. The notes in it are still
    /// open, they just get no events, which is what
    /// [`WatchOutcome::Unwatchable`] means everywhere else here.
    pub fn arm_left(&self, dir: &Path) -> bool {
        let is_left = self
            .record()
            .dirs
            .get(dir)
            .is_some_and(|watched| matches!(watched.coverage, Coverage::Unwatched { .. }));
        is_left && matches!(self.settle(dir), WatchOutcome::Watching(_))
    }

    /// Records the folder `file` lives in as `note_id`'s home, watching it if
    /// nothing else already does. `file` is a path [`ignore_key_path`] has
    /// resolved.
    ///
    /// Asking again for a note already counted is a no-op, so the open path
    /// can call this without knowing whether the tab is new. Asking with a
    /// different file releases the note's previous folder first: a note whose
    /// path moved used to stay counted in the folder it left, holding that
    /// watch open for the life of the process and still answering to its old
    /// path.
    pub fn watch_parent_of(&self, note_id: &str, file: &Path) -> WatchOutcome {
        let Some(dir) = file.parent() else {
            return WatchOutcome::NoFile;
        };
        let left = {
            let mut record = self.record();
            let moves = record.homes.get(note_id).is_some_and(|home| home != dir);
            let left = moves.then(|| record.take_out(note_id)).flatten();
            record.put_in(note_id, dir, file);
            left
        };
        if let Some(left) = left {
            self.settle(&left);
        }
        self.settle(dir)
    }

    /// Releases whatever `note_id` was holding. The folder's watch goes when
    /// the last note in it does.
    pub fn unwatch_parent_of(&self, note_id: &str) {
        let left = self.record().take_out(note_id);
        if let Some(left) = left {
            self.settle(&left);
        }
    }

    /// Brings the backends in line with what the record asks of `dir`: watched
    /// by one of them while a tab is open in it outside the notes tree, and let
    /// go otherwise.
    ///
    /// A backend takes as long to answer as the folder's disk does, so it is
    /// asked with the record let go, and the record can ask for the opposite by
    /// the time it answers: the last tab in the folder closed, another one
    /// opened, the notes folder moved. So the record is read again after every
    /// answer. One caller at a time does this for a folder; the others leave it
    /// the change they made to the record, which is what keeps a folder from
    /// being watched twice, or let go just after somebody else had it watched.
    fn settle(&self, dir: &Path) -> WatchOutcome {
        let mut next = {
            let mut record = self.record();
            match record.claim(dir) {
                Ok(had) => record.next(dir, had),
                Err(outcome) => return outcome,
            }
        };
        loop {
            let had = match next {
                Next::Done(outcome) => return outcome,
                Next::Arm => self.arm(dir).map_or(Had::Refusal, Had::Watch),
                Next::Release(kind) => {
                    self.release(kind, dir);
                    Had::Nothing
                }
            };
            next = self.record().next(dir, had);
        }
    }

    /// Takes `dir` on whichever backend will have it, native first.
    ///
    /// `None` when neither will: the tab still works, it just hears nothing
    /// until something asks the file directly.
    fn arm(&self, dir: &Path) -> Option<WatcherKind> {
        // Asked before a backend is, since each has one folder at a time: a
        // disk that does not answer keeps this caller and no backend. A folder
        // that cannot be looked up cannot be watched either, and a backend
        // would wait for the same disk again.
        if let Err(error) = lookup::metadata(dir) {
            info!(
                dir = %file_name_only(&dir.to_string_lossy()),
                %error,
                "folder cannot be looked up, so it is not watched"
            );
            return None;
        }
        match self.native.watch_dir(dir) {
            Ok(()) => Some(WatcherKind::Native),
            Err(native_error) => match self.poll.watch_dir(dir) {
                Ok(()) => {
                    info!(
                        dir = %file_name_only(&dir.to_string_lossy()),
                        error = %native_error,
                        "folder cannot be watched natively; polling it instead"
                    );
                    Some(WatcherKind::Poll)
                }
                Err(poll_error) => {
                    warn!(
                        dir = %file_name_only(&dir.to_string_lossy()),
                        native_error = %native_error,
                        poll_error = %poll_error,
                        "folder cannot be watched at all"
                    );
                    None
                }
            },
        }
    }

    /// Hands the release to the backend that took the folder.
    fn release(&self, kind: WatcherKind, dir: &Path) {
        let backend = match kind {
            WatcherKind::Native => &self.native,
            WatcherKind::Poll => &self.poll,
        };
        if let Err(e) = backend.unwatch_dir(dir) {
            // The folder being gone is the ordinary way this fails, and the
            // registry has done with it either way.
            info!(
                dir = %file_name_only(&dir.to_string_lossy()),
                error = %e,
                "releasing a folder watch failed"
            );
        }
    }

    /// Which backend is watching `dir`, if this registry is watching it.
    ///
    /// Per folder rather than per watcher: the fallback is chosen one folder
    /// at a time, so there is no single answer for the process. `None` for a
    /// folder inside the notes tree, which is recorded here but watched by
    /// [`super::handler::start_notes_watcher`], and for one that left it and is
    /// not watched yet.
    pub fn kind(&self, dir: &Path) -> Option<WatcherKind> {
        let dir = ignore_key_path(dir);
        match self.record().dirs.get(&dir)?.coverage {
            Coverage::Own(kind) => Some(kind),
            Coverage::Settling | Coverage::NotesWatcher | Coverage::Unwatched { .. } => None,
        }
    }

    /// The note open on `path`, a path [`ignore_key_path`] has resolved.
    ///
    /// This is also the whole filter on the event stream: a folder reports
    /// every file in it, and only the files that are open notes get past here.
    /// The temp file beside every atomic write, an editor's swap file, a sync
    /// client's in-flight copy — none of them is an open note, so none of them
    /// reaches the ignore set or the event bus.
    ///
    /// A rename that changes only the case of a name leaves the note recorded
    /// under the old spelling, so where the platform keeps the two as one file
    /// a recorded path that leads to `path` is that file. One that does not is
    /// another file, on a volume that keeps both names.
    fn open_at(&self, path: &Path) -> Option<String> {
        let dir = path.parent()?;
        let spelled_alike: Vec<OpenNote> = {
            let record = self.record();
            let exact = record
                .dirs
                .get(dir)
                .and_then(|watched| watched.notes.iter().find(|(_, file)| *file == path));
            if let Some((id, _)) = exact {
                return Some(id.clone());
            }
            record
                .dirs
                .iter()
                .filter(|(held, _)| is_same_path(held, dir))
                .flat_map(|(_, watched)| &watched.notes)
                .filter(|(_, file)| is_same_path(file, path))
                .map(|(id, file)| OpenNote::new(id, file))
                .collect()
        };
        // Whether two spellings are one file is the disk's to say.
        spelled_alike
            .into_iter()
            .find(|note| is_respelled(&note.file, path))
            .map(|note| note.id)
    }

    /// Runs `act` while note `note_id` is open on one of `paths`, compared as
    /// [`Self::open_at`] compares them, and answers what it did. The note goes
    /// to no other file meanwhile, and `act` asks nothing of the disk.
    ///
    /// `false`, with nothing run, for a tab that closed and for one that was
    /// taken to another file.
    pub fn while_open_at(
        &self,
        note_id: &str,
        paths: &[&Path],
        act: impl FnOnce() -> bool,
    ) -> bool {
        // The file the disk was asked about: one of `paths`, spelled otherwise.
        let mut respelled: Option<PathBuf> = None;
        loop {
            let file = {
                let record = self.record();
                let Some(file) = record.file_of(note_id) else {
                    return false;
                };
                if paths.contains(&file) || respelled.as_deref() == Some(file) {
                    return act();
                }
                file.to_path_buf()
            };
            if !paths.iter().any(|path| is_respelled(&file, path)) {
                return false;
            }
            respelled = Some(file);
        }
    }

    /// The open notes `is_wanted` accepts, by who reports their folder and the
    /// file they are open on.
    fn notes(&self, is_wanted: impl Fn(Coverage, &Path) -> bool) -> Vec<OpenNote> {
        self.record()
            .dirs
            .values()
            .flat_map(|watched| watched.notes.iter().map(|note| (watched.coverage, note)))
            .filter(|(coverage, (_, file))| is_wanted(*coverage, file))
            .map(|(_, (id, file))| OpenNote::new(id, file))
            .collect()
    }

    /// Every folder this registry has armed a backend for.
    ///
    /// Folders inside the notes tree are recorded but not armed, so they are
    /// not here; [`OpenNotes::note_at`] answers for them all the same.
    pub fn watched_dirs(&self) -> Vec<PathBuf> {
        self.record()
            .dirs
            .iter()
            .filter(|(_, watched)| matches!(watched.coverage, Coverage::Own(_)))
            .map(|(dir, _)| dir.clone())
            .collect()
    }
}

/// An open note and the path its tab holds its file by.
///
/// The path is the one that was resolved when the tab took the file, so after
/// a rename that changed only the case of a name it is the old spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenNote {
    pub id: String,
    pub file: PathBuf,
}

impl OpenNote {
    fn new(id: &str, file: &Path) -> Self {
        Self {
            id: id.to_string(),
            file: file.to_path_buf(),
        }
    }
}

/// Whether a delivered `path` says something about the file recorded at `file`
/// without being that path: the file is somewhere below it, its name changed
/// only in case and `path` is how it is spelled now, or it is gone and `path` is
/// its name as another program typed it.
fn is_reached_by(file: &Path, path: &Path) -> bool {
    is_below(path, file)
        || is_respelled(file, path)
        || (file != path && is_same_path(file, path) && is_gone(file))
}

/// Whether the file recorded at `file` is at `path` now, under a name that
/// changed only in case.
fn is_respelled(file: &Path, path: &Path) -> bool {
    file != path && is_same_path(file, path) && ignore_key_path(file) == path
}

/// Which note a path is open as.
///
/// The seam the notes watcher asks through. It keeps
/// [`super::handler::start_notes_watcher`] independent of the registry, and it
/// is how a test gives that watcher a fixed set of open notes without opening
/// any files.
pub trait OpenNotes: Send + Sync {
    /// The note `path` is open as, if any.
    fn note_at(&self, path: &Path) -> Option<String>;
    /// Every open file, resolved by [`ignore_key_path`].
    fn open_files(&self) -> Vec<PathBuf>;

    /// The notes a delivered `path`, resolved by [`ignore_key_path`], says
    /// something about without being the path their tabs hold: the ones whose
    /// files are below it, one whose file is at it under a name that changed
    /// only in case, and one whose file is gone and had that name in another
    /// spelling.
    fn notes_reached_by(&self, path: &Path) -> Vec<OpenNote> {
        self.open_files()
            .into_iter()
            .filter(|file| is_reached_by(file, path))
            .filter_map(|file| self.note_at(&file).map(|id| OpenNote { id, file }))
            .collect()
    }

    /// The encoding note `note_id`'s tab reads its file in now that the file
    /// holds `bytes` (ADR-049). `None` for a tab that shows a view of its file,
    /// and from a lookup that knows paths alone.
    fn encoding_of(&self, _note_id: &str, _bytes: &[u8]) -> Option<TextEncoding> {
        None
    }

    /// Hears that a write left note `note_id`'s file holding `bytes`, in
    /// `encoding`.
    fn wrote(&self, _note_id: &str, _bytes: &[u8], _encoding: TextEncoding) {}
}

impl OpenNotes for OpenFileRegistry {
    fn note_at(&self, path: &Path) -> Option<String> {
        self.open_at(&ignore_key_path(path))
    }

    fn open_files(&self) -> Vec<PathBuf> {
        self.notes(|_, _| true)
            .into_iter()
            .map(|note| note.file)
            .collect()
    }

    /// In the order of their paths.
    fn notes_reached_by(&self, path: &Path) -> Vec<OpenNote> {
        let mut reached = self.notes(|_, file| is_below(path, file) || is_same_path(file, path));
        // Whether two spellings are one file is the disk's to say.
        reached.retain(|note| is_reached_by(&note.file, path));
        reached.sort_by(|left, right| left.file.cmp(&right.file));
        reached
    }
}

/// The answer when there is no registry to ask, which is what a failed
/// open-file watcher leaves behind. Nothing is open, so nothing is routed.
pub struct NoOpenNotes;

impl OpenNotes for NoOpenNotes {
    fn note_at(&self, _path: &Path) -> Option<String> {
        None
    }

    fn open_files(&self) -> Vec<PathBuf> {
        Vec::new()
    }
}

/// Opaque owner of the open-file watcher.
///
/// Held by `AppState` so the watcher lives as long as the application.
/// Dropping it drops the registry, which drops both debouncers, which closes
/// the channel and ends the handler thread.
#[derive(Clone)]
pub struct OpenFileWatcher {
    registry: Arc<OpenFileRegistry>,
    /// The handler thread's channel, which the debouncers report into as well.
    /// `None` with no thread behind the registry.
    deliveries: Option<mpsc::Sender<DebounceEventResult>>,
}

impl OpenFileWatcher {
    /// A watcher over `registry` with no thread behind it, so a test holding an
    /// [`OpenFileDeliveries`] over the same registry decides what is delivered.
    pub fn over(registry: Arc<OpenFileRegistry>) -> Self {
        Self {
            registry,
            deliveries: None,
        }
    }

    /// Watches every folder that left the notes tree and still has a tab open
    /// in it ([`OpenFileRegistry::set_notes_root`]), then has the open files
    /// looked at once: what changed there before the watch was reported by
    /// nothing.
    ///
    /// A folder on a disk that no longer answers keeps the calling thread and
    /// nothing else waiting.
    pub fn watch_left(&self) {
        let mut is_any_armed = false;
        for dir in self.registry.take_left_dirs() {
            is_any_armed |= self.registry.arm_left(&dir);
        }
        if let Some(deliveries) = self.deliveries.as_ref().filter(|_| is_any_armed) {
            // No thread is left to look when this fails, which is the app going.
            let _ = deliveries.send(Ok(DebouncedEventBatch::Rescan));
        }
    }

    /// The registry, for the open and close paths to add to and take from.
    pub fn registry(&self) -> &Arc<OpenFileRegistry> {
        &self.registry
    }

    /// The same registry seen as a lookup, for the notes watcher to route by.
    pub fn open_notes(&self) -> Arc<dyn OpenNotes> {
        self.registry.clone()
    }
}

/// Starts watching folders on behalf of open files.
///
/// Both backends report into one channel, so a folder that fell back to
/// polling arrives on the same path as every other and nothing downstream
/// knows the difference.
pub fn start_open_file_watcher(
    bus: Arc<EventBus>,
    ignore_set: IgnoreSet,
    notes_root: &Path,
    tracking: FileTracking,
) -> Result<OpenFileWatcher, Box<dyn std::error::Error>> {
    let (tx, rx) = mpsc::channel::<DebounceEventResult>();

    // The interval is the FSEvents backend's, for a folder no stream reports.
    let native: notify_debouncer_mini::Debouncer<NativeWatcher> = new_debouncer_opt(
        DebounceConfig::default()
            .with_timeout(DEBOUNCE_WINDOW)
            .with_notify_config(NotifyConfig::default().with_poll_interval(POLL_INTERVAL)),
        tx.clone(),
    )?;
    // Size and modification time, never contents: a pass that read every file
    // in a folder on a share read the share every few seconds (TS-18).
    let poll: notify_debouncer_mini::Debouncer<super::poll::MetadataPollWatcher> =
        new_debouncer_opt(
            DebounceConfig::default()
                .with_timeout(DEBOUNCE_WINDOW)
                .with_notify_config(NotifyConfig::default().with_poll_interval(POLL_INTERVAL)),
            tx.clone(),
        )?;

    let registry = Arc::new(OpenFileRegistry::new(
        Box::new(DebouncedDirs::new(native)),
        Box::new(DebouncedDirs::new(poll)),
        notes_root,
    ));

    let mut deliveries = OpenFileDeliveries::new(registry.clone(), ignore_set, tracking);
    std::thread::spawn(move || {
        loop {
            let result = match deliveries.deadline() {
                Some(due) => match rx.recv_timeout(due.saturating_duration_since(Instant::now())) {
                    Ok(result) => result,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        for event in deliveries.on_deadline(Instant::now()) {
                            bus.emit(event);
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                },
                None => match rx.recv() {
                    Ok(result) => result,
                    Err(_) => break,
                },
            };
            let messages = match result {
                Ok(DebouncedEventBatch::Events(events)) => {
                    deliveries.deliver(&events, Instant::now())
                }
                Ok(_) => deliveries.rescan(Instant::now()),
                Err(e) => {
                    error!("open file watcher error: {:?}", e);
                    continue;
                }
            };
            for message in messages {
                bus.emit(message);
            }
        }
        info!("open file watcher thread exiting");
    });

    info!("open file watcher started");
    Ok(OpenFileWatcher {
        registry,
        deliveries: Some(tx),
    })
}

/// What the open-file watcher's thread holds between deliveries, and what it
/// makes of each one: the thread feeds it what the debouncer delivers and the
/// moment a held removal comes due, and a test feeds it the same by hand.
pub struct OpenFileDeliveries {
    registry: Arc<OpenFileRegistry>,
    ignore_set: IgnoreSet,
    tracking: FileTracking,
    /// Across deliveries: a change delivered twice arrives in a later batch
    /// the second time, so a record scoped to one batch would never see it.
    seen: LastSeen,
    /// A removal waits for the delivery that might answer it, so the wait for
    /// the next event ends at its deadline rather than whenever the folder
    /// happens to change again.
    pending: RefCell<PendingRemovals>,
}

impl OpenFileDeliveries {
    pub fn new(
        registry: Arc<OpenFileRegistry>,
        ignore_set: IgnoreSet,
        tracking: FileTracking,
    ) -> Self {
        let pending = RefCell::new(PendingRemovals::publishing_to(
            hold_window(DEBOUNCE_WINDOW),
            tracking.holds.clone(),
        ));
        Self {
            registry,
            ignore_set,
            tracking,
            seen: LastSeen::new(),
            pending,
        }
    }

    /// When the oldest held removal has waited long enough to be answered.
    pub fn deadline(&self) -> Option<Instant> {
        self.pending.borrow().deadline()
    }

    /// The removals no delivery answered by `now`.
    pub fn on_deadline(&mut self, now: Instant) -> Vec<JotraEvent> {
        answer_held_removals(&self.pending, &[], &self.tracking, &self.ignore_set, now)
            .into_iter()
            .map(|(_, event)| event)
            .collect()
    }

    /// What a platform that lost changes leaves to tell: every open file in a
    /// folder this registry watches is looked at as if it had been named, except
    /// where its tab has read nothing yet. The notes watcher does the same for
    /// the folders it covers.
    pub fn rescan(&mut self, now: Instant) -> Vec<JotraEvent> {
        let open = self
            .registry
            .notes(|coverage, _| matches!(coverage, Coverage::Own(_)));
        let events: Vec<DebouncedEvent> = open
            .into_iter()
            .filter(|note| is_worth_a_look(self.tracking.files.as_ref(), note))
            .map(|note| DebouncedEvent::new(note.file, DebouncedEventKind::Any))
            .collect();
        self.deliver(&events, now)
    }

    /// What one delivery tells the tabs it names, in order.
    pub fn deliver(&mut self, events: &[DebouncedEvent], now: Instant) -> Vec<JotraEvent> {
        report_delivery(
            events,
            &self.registry,
            &self.ignore_set,
            &mut self.seen,
            &self.pending,
            &self.tracking,
            now,
        )
    }
}

/// Opens a delivery: the paths it names, the removals it answers, and the notes
/// those answers have already spoken for.
///
/// Both watcher threads start a batch this way, and the ordering is the point
/// (decision 14): what a removal this delivery answers becomes is all the batch
/// says to that note, so its id goes into `told` before any of the delivery's
/// own events are read. Written once because it was written twice, and the copy
/// the tests did not reach was the one that could drift.
pub fn open_delivery(
    events: &[DebouncedEvent],
    pending: &RefCell<PendingRemovals>,
    tracking: &FileTracking,
    ignore_set: &IgnoreSet,
    now: Instant,
) -> (Vec<PathBuf>, HashSet<String>, Vec<JotraEvent>) {
    let batch: Vec<PathBuf> = events.iter().map(|event| event.path.clone()).collect();
    let mut told: HashSet<String> = HashSet::new();
    let mut answers: Vec<JotraEvent> = Vec::new();
    for (note_id, event) in answer_held_removals(pending, &batch, tracking, ignore_set, now) {
        told.insert(note_id);
        answers.push(event);
    }
    (batch, told, answers)
}

/// Everything one delivery has to say to the tabs it names, in the order they
/// are told.
///
/// The removals this delivery answers come first, and each one's note goes into
/// the per-delivery `told` set before the delivery's own events are read. That
/// seeding is load-bearing rather than tidy: the delivery carrying the other
/// half of a rename names the old path as well as the new one, and the old path
/// on its own reads as a file that went. Without it one rename costs the tab a
/// move and a contradictory removal behind it.
///
/// `told` is also the per-window cap in its own right. The debouncer coalesces
/// a window into one delivery, so a folder another program is churning through
/// cannot cost more than one look per open tab however many times each file in
/// it was written.
fn report_delivery(
    events: &[DebouncedEvent],
    registry: &OpenFileRegistry,
    ignore_set: &IgnoreSet,
    seen: &mut LastSeen,
    pending: &RefCell<PendingRemovals>,
    tracking: &FileTracking,
    now: Instant,
) -> Vec<JotraEvent> {
    // A rename arrives as the old path leaving and the new one appearing in
    // the same window, so the batch is where a file that moved is found again.
    let (batch, mut told, mut messages) = open_delivery(events, pending, tracking, ignore_set, now);
    let vanished = VanishedContext {
        batch: &batch,
        tracking,
        hold: pending,
    };
    for event in events {
        let resolved = ignore_key_path(&event.path);
        messages.extend(report_indirect_change(
            &resolved, registry, ignore_set, &mut told, now, &vanished,
        ));
        let Some(note_id) = registry.open_at(&resolved) else {
            continue;
        };
        if !told.insert(note_id.clone()) {
            continue;
        }
        let domain_event = report_open_file_event(
            &event.path,
            &note_id,
            ignore_set,
            seen,
            DEFAULT_IGNORE_TTL,
            now,
            &vanished,
        );
        messages.extend(with_the_edit(domain_event, ignore_set, now, &vanished));
    }
    messages
}

/// What a tab is told of its file, and behind a move what the file holds where
/// it is now.
///
/// A file can be renamed and edited in one delivery, which is one look at the
/// tab, and Windows goes on naming the files of a renamed folder by the path the
/// folder had: nothing else may say that the file changed.
pub(super) fn with_the_edit(
    told: Option<JotraEvent>,
    ignore_set: &IgnoreSet,
    now: Instant,
    vanished: &VanishedContext<'_>,
) -> impl Iterator<Item = JotraEvent> {
    let edit = match &told {
        Some(JotraEvent::BufferExternal {
            buffer_id,
            path,
            change: ExternalChange::Moved,
            new_path: Some(new_path),
            ..
        }) if new_path != path && is_news_unnamed(vanished.tracking.files.as_ref(), buffer_id) => {
            classify_open_file_event(
                Path::new(new_path),
                buffer_id,
                ignore_set,
                DEFAULT_IGNORE_TTL,
                now,
                vanished,
            )
        }
        _ => None,
    };
    told.into_iter().chain(edit)
}

/// Whether a file that is there, and that no delivery named, can be news to the
/// tab it is open in.
///
/// A tab nobody has shown since the launch has read nothing of its file, and
/// reads it when it is shown. Until then a report would be a claim about bytes
/// nobody compared, and would take away what was allowed to the document the
/// file holds. What such a tab does wait to hear is that its file is back.
fn is_news_unnamed(files: &dyn NoteFiles, note_id: &str) -> bool {
    files.has_read(note_id) || files.is_marked_removed(note_id)
}

/// Whether an open file has to be looked at when the platform lost changes and
/// names none: one that is gone, and one that is there where that can be news.
pub(super) fn is_worth_a_look(files: &dyn NoteFiles, note: &OpenNote) -> bool {
    is_news_unnamed(files, &note.id) || is_gone(&note.file)
}

/// What a delivered path says to the tabs it does not name by their own path.
///
/// A folder that was renamed, moved, deleted or put back is reported by the
/// folder's path and by nothing inside it, so every open file below a
/// delivered path is looked at as if it had been named. Windows names a folder
/// whenever an entry in it changes, so a file that is where it was is passed
/// over for a tab that has read nothing of it yet. A rename that changes only
/// the case of a name is reported under a spelling the tab does not hold yet:
/// the tab moves to it first, and what the file holds is judged there, as it is
/// after any other move. A file that went is reported by its name as the
/// program that took it away typed it, which need not be how the tab holds it.
///
/// `path` is the delivered one as [`ignore_key_path`] resolves it. Shared by
/// both watchers, and `told` is the delivery's record either way: a tab this
/// speaks to hears nothing further from it. A file that is where it was and as
/// it was leaves no mark there, so the delivery's own event for it is still
/// read, and one that cannot be looked at, behind a folder closed to Jotra,
/// says nothing.
pub fn report_indirect_change(
    path: &Path,
    open_notes: &dyn OpenNotes,
    ignore_set: &IgnoreSet,
    told: &mut HashSet<String>,
    now: Instant,
    vanished: &VanishedContext<'_>,
) -> Vec<JotraEvent> {
    let files = vanished.tracking.files.as_ref();
    let mut messages = Vec::new();
    for OpenNote { id, file } in open_notes.notes_reached_by(path) {
        if told.contains(&id) {
            continue;
        }
        let spelled = ignore_key_path(&file);
        let is_renamed = spelled != file && is_same_path(&spelled, &file);
        if is_renamed && !is_gone(&spelled) {
            let moved = announce_move(vanished.tracking, &id, &file, &spelled);
            messages.extend(with_the_edit(moved, ignore_set, now, vanished));
            told.insert(id);
        } else if is_gone(&file) && !files.is_marked_removed(&id) {
            let named = match is_below(path, &file) {
                true => Named::ByItsFolder,
                false => Named::ByItself,
            };
            let left = open_note_left(&id, &file, named, vanished);
            messages.extend(with_the_edit(left, ignore_set, now, vanished));
            told.insert(id);
        } else if file.is_file() && is_news_unnamed(files, &id) {
            if let Some(event) =
                classify_open_file_event(&file, &id, ignore_set, DEFAULT_IGNORE_TTL, now, vanished)
            {
                messages.push(event);
                told.insert(id);
            }
        }
    }
    messages
}

/// The metadata of the file at `path`, or `None` when no file is there or it
/// cannot be looked at. A folder of the name is no file.
fn file_at(path: &Path) -> Option<std::fs::Metadata> {
    std::fs::metadata(path).ok().filter(|m| m.is_file())
}

/// Whether no file is at `path`. One that cannot be looked at is not known to
/// have gone.
fn is_gone(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(metadata) => !metadata.is_file(),
        Err(error) => is_absence(&error),
    }
}

/// Whether `error` says that nothing is at the path asked about.
pub(super) fn is_absence(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// What one *delivered* event for an open note's file is worth telling its
/// tab, or nothing.
///
/// This, rather than [`classify_open_file_event`], is what the watcher thread
/// calls, and the two are separate so that the record of what has already been
/// looked at cannot be skipped by the caller that matters. An event describing
/// the file exactly as this watcher last found it, with a modification time
/// fine enough to say no write landed since, is dropped before anything opens
/// it ([`jotra_core::watcher::sighting`]).
pub fn report_open_file_event(
    path: &Path,
    note_id: &str,
    ignore_set: &IgnoreSet,
    seen: &mut LastSeen,
    ttl: Duration,
    now: Instant,
    vanished: &VanishedContext<'_>,
) -> Option<JotraEvent> {
    if !seen.is_news(
        path,
        super::handler::look_at(path),
        now,
        DEFAULT_SIGHTING_TTL,
    ) {
        return None;
    }
    classify_open_file_event(path, note_id, ignore_set, ttl, now, vanished)
}

/// Classifies a change to an open note's file into a domain event, or
/// suppresses it.
///
/// A write Jotra itself made is suppressed. The stamp is keyed under the source
/// namespace by the file's resolved path and fingerprints the bytes (W3), so a
/// save of this file cannot swallow somebody else's edit to it, and a save of
/// a file with the same name in another folder cannot swallow anything at all.
///
/// `disk_hash` is the digest the editor compares its document against
/// ([`jotra_core::hash::comparison_digest_hex`]), taken from the same read the
/// fingerprint used. A file whose bytes are not on this machine is reported
/// without one and without being read: reading it would make the sync provider
/// fetch it (ADR-028 §5).
///
/// A file at the path ends a removal this watcher was still holding for the
/// note, whatever it turns out to hold.
pub fn classify_open_file_event(
    path: &Path,
    note_id: &str,
    ignore_set: &IgnoreSet,
    ttl: Duration,
    now: Instant,
    vanished: &VanishedContext<'_>,
) -> Option<JotraEvent> {
    // A path holding a directory holds no note, the same as a path holding
    // nothing. Dropping the event instead left the tab on a dead id, saving
    // into `Is a directory` rather than saying the file is gone.
    let Some(metadata) = file_at(path) else {
        return open_note_vanished(note_id, path, vanished);
    };
    let was_held = vanished.hold.borrow_mut().forget(note_id).is_some();
    let event = judge_file(
        path,
        &metadata,
        note_id,
        ignore_set,
        ttl,
        now,
        vanished.tracking,
    );
    if was_held {
        end_the_wait(note_id, path, vanished.tracking);
    }
    event
}

/// Ends the wait on a removal held for `note_id`, whose path has a file at it.
///
/// Nothing was deleted as far as the tab goes: the file that is there is the
/// one it is on, and what it holds is told like any other change. Asked once
/// that file has been judged, because a save the answer lets go writes over it,
/// and with what the file is on record, which that save asks first.
fn end_the_wait(note_id: &str, path: &Path, tracking: &FileTracking) {
    tracking.files.note_file_returned(note_id, path);
    tracking.holds.answer(note_id, HoldAnswer::Returned);
}

/// [`classify_open_file_event`] for the file that is at `path`, which
/// `metadata` describes.
fn judge_file(
    path: &Path,
    metadata: &std::fs::Metadata,
    note_id: &str,
    ignore_set: &IgnoreSet,
    ttl: Duration,
    now: Instant,
    tracking: &FileTracking,
) -> Option<JotraEvent> {
    // Size and modification time before any read: a file that still matches
    // what Jotra last read or wrote is that file, and a tab on a busy log would
    // otherwise read it whole on every event (TS-11). A file marked deleted
    // is one that came back, which is news whatever it holds.
    let files = tracking.files.as_ref();
    if !files.is_marked_removed(note_id)
        && matches_last_look(files.last_disk_state(note_id).as_ref(), metadata)
    {
        return open_note_as_read(note_id, path, tracking);
    }

    let key = jotra_core::watcher::ignore::source_key(&ignore_key_path(path));
    let current_bytes = if metadata.len() > WATCHER_READ_CAP_BYTES {
        let decision = {
            let mut set = recover_poison(ignore_set.lock(), "watcher::open_files::classify");
            set.decide_unread(&key, now, ttl)
        };
        if decision == SuppressDecision::Suppress {
            return None;
        }
        None
    } else {
        let bytes = readable_bytes(path);
        let decision = {
            let mut set = recover_poison(ignore_set.lock(), "watcher::open_files::classify");
            set.decide(&key, bytes.as_deref(), now, ttl)
        };
        if decision == SuppressDecision::Suppress {
            return None;
        }
        bytes
    };

    let came_back = files.note_file_returned(note_id, path);
    open_note_modification(note_id, path, current_bytes.as_deref(), came_back, tracking)
}

/// The modification event for a tab, when there is one to send.
///
/// A watcher reports what the filesystem told it, and a report can be about a
/// write the tab already read: FSEvents delivers on its own schedule, so the
/// write that seeded a file can arrive after Jotra opened it, and on a loaded
/// runner it does. Handing that to the tab shows the user an external-change
/// notice for the bytes in front of them. Whether it is news is
/// [`modification_is_news`]'s call, on the digest Jotra recorded when it last
/// read or wrote the file.
///
/// A tab with nothing on record gets the report: with no digest to compare
/// against, silence would be a claim about bytes nobody read.
fn open_note_modification(
    note_id: &str,
    path: &Path,
    bytes: Option<&[u8]>,
    came_back: bool,
    tracking: &FileTracking,
) -> Option<JotraEvent> {
    let files = tracking.files.as_ref();
    let last_read = files.last_disk_state(note_id).map(|state| state.hash);
    let on_disk = bytes.map(jotra_core::hash::sha256_bytes);
    if !modification_is_news(last_read, on_disk, came_back) {
        return open_note_as_read(note_id, path, tracking);
    }
    files.note_file_changed(note_id);
    if let Some(read) = last_read {
        tracking.told.record(note_id, read, on_disk);
    }
    let writer = bytes.and_then(|bytes| files.writer_of(path, bytes));
    Some(open_note_modified(
        note_id,
        path,
        bytes,
        encoding_to_read(files, note_id, bytes, on_disk),
        writer,
    ))
}

/// The report that ends a change `note_id`'s tab was told of, for a file that
/// holds again what the tab last read or wrote, or `None` when the tab was told
/// of none.
///
/// It is the report of a move from the path to itself: the file is where it
/// was and the tab's text is still the text it holds. A tab asking about the
/// change has nothing left to ask, and one that took it is measured against
/// what it took. Nothing granted to the file lapses, since these are the bytes
/// it was granted to.
///
/// The bytes are read only for a tab that is waiting to hear, and a file that
/// turns out to hold something else is left to its next report.
fn open_note_as_read(note_id: &str, path: &Path, tracking: &FileTracking) -> Option<JotraEvent> {
    let read = tracking.files.last_disk_state(note_id)?.hash;
    if !tracking.told.is_outstanding(note_id, read) {
        return None;
    }
    let bytes = readable_bytes(path);
    let holds_another_text = bytes
        .as_deref()
        .is_some_and(|bytes| jotra_core::hash::sha256_bytes(bytes) != read);
    if holds_another_text || !tracking.told.take_back(note_id, read) {
        return None;
    }
    Some(moved_event(
        note_id,
        path,
        path,
        bytes.as_deref(),
        tracking.files.encoding_of(note_id),
    ))
}

/// The encoding `note_id`'s tab reads `bytes` in, which is what the digest it
/// is handed is taken over: the note's own for what Jotra last read or wrote,
/// and the one that fits for anything another program left there
/// ([`NoteFiles::encoding_since`]). `digest` is of those bytes.
fn encoding_to_read(
    files: &dyn NoteFiles,
    note_id: &str,
    bytes: Option<&[u8]>,
    digest: Option<Sha256Digest>,
) -> TextEncoding {
    let last_read = files.last_disk_state(note_id).map(|state| state.hash);
    match bytes {
        Some(bytes) if digest != last_read => files.encoding_since(note_id, bytes),
        _ => files.encoding_of(note_id),
    }
}

/// The size past which the open-file watcher reports a change without
/// reading the file: past it the tab opened the file in large-file mode at
/// best, and a server appending to it would otherwise cost a whole read per
/// debounce window.
pub const WATCHER_READ_CAP_BYTES: u64 = jotra_core::file_ops::THRESHOLD_LARGE_BYTES;

/// Whether `metadata` still describes the file as Jotra last read or wrote it.
///
/// Both the size and the modification time have to agree, and a record with
/// no modification time, or a coarse one (FAT, exFAT, HFS+), matches nothing:
/// the caller reads the file instead
/// ([`jotra_core::notes::guard::metadata_matches_record`]).
pub fn matches_last_look(last: Option<&DiskState>, metadata: &std::fs::Metadata) -> bool {
    last.is_some_and(|last| {
        jotra_core::notes::guard::metadata_matches_record(
            last,
            metadata.len(),
            metadata.modified().ok(),
        )
    })
}

/// The file's bytes, or `None` where reading them is the wrong thing to do.
///
/// A file whose bytes are not on this machine is reported without being read:
/// reading it would make the sync provider fetch it (ADR-028 §5). A file past
/// [`WATCHER_READ_CAP_BYTES`] is reported without being read as well.
fn readable_bytes(path: &Path) -> Option<Vec<u8>> {
    if jotra_core::notes::guard::is_not_downloaded(jotra_storage::buffer_store::dataless_flags(
        path,
    )) {
        return None;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > WATCHER_READ_CAP_BYTES) {
        return None;
    }
    std::fs::read(path).ok()
}

/// The event telling `note_id`'s tab its file now holds `bytes`.
///
/// Shared by both watchers so a tab cannot get a different payload depending
/// on which side of the notes folder its file happens to sit
/// ([`super::handler::route_notes_change_to_open_tab`]).
///
/// The digest is taken over the file's text in `encoding`, the one the tab
/// reads those bytes in (ADR-049), since that is what it compares it with.
/// `writer` is what left those bytes there, when the version store says so
/// ([`super::moves::NoteFiles::writer_of`]).
pub fn open_note_modified(
    note_id: &str,
    path: &Path,
    bytes: Option<&[u8]>,
    encoding: TextEncoding,
    writer: Option<Writer>,
) -> JotraEvent {
    JotraEvent::BufferExternal {
        buffer_id: note_id.to_string(),
        path: path.to_string_lossy().into_owned(),
        change: ExternalChange::Modified,
        new_path: None,
        disk_hash: bytes.map(|bytes| encoding.comparison_digest_hex(bytes)),
        writer,
    }
}

/// The event telling `note_id`'s tab its file is gone.
pub fn open_note_removed(note_id: &str, path: &Path) -> JotraEvent {
    JotraEvent::BufferExternal {
        buffer_id: note_id.to_string(),
        path: path.to_string_lossy().into_owned(),
        change: ExternalChange::Removed,
        new_path: None,
        disk_hash: None,
        writer: None,
    }
}

/// The event telling `note_id`'s tab its file was moved onto the one another
/// tab has open.
///
/// A removal, because that is what it is to this tab: the path it holds is
/// empty and the file is the other tab's. `new_path` is the path that tab
/// holds, so this one can be closed onto it.
fn open_note_moved_onto(note_id: &str, from: &Path, open: &Path) -> JotraEvent {
    JotraEvent::BufferExternal {
        buffer_id: note_id.to_string(),
        path: from.to_string_lossy().into_owned(),
        change: ExternalChange::Removed,
        new_path: Some(open.to_string_lossy().into_owned()),
        disk_hash: None,
        writer: None,
    }
}

/// The event telling `note_id`'s tab its file is at `to` now.
///
/// `path` is where the file was, so the tab can recognise the message as
/// being about the file it is holding. The digest is the file's, read at its
/// new home: a move changes no bytes, so this is what the tab already has, and
/// carrying it is what lets the editor confirm that rather than assume it.
fn open_note_moved(files: &dyn NoteFiles, note_id: &str, from: &Path, to: &Path) -> JotraEvent {
    let bytes = readable_bytes(to);
    let digest = bytes.as_deref().map(jotra_core::hash::sha256_bytes);
    let encoding = encoding_to_read(files, note_id, bytes.as_deref(), digest);
    moved_event(note_id, from, to, bytes.as_deref(), encoding)
}

fn moved_event(
    note_id: &str,
    from: &Path,
    to: &Path,
    bytes: Option<&[u8]>,
    encoding: TextEncoding,
) -> JotraEvent {
    JotraEvent::BufferExternal {
        buffer_id: note_id.to_string(),
        path: from.to_string_lossy().into_owned(),
        change: ExternalChange::Moved,
        new_path: Some(to.to_string_lossy().into_owned()),
        disk_hash: bytes.map(|bytes| encoding.comparison_digest_hex(bytes)),
        writer: None,
    }
}

/// Everything needed to decide what a file leaving its path means.
pub struct VanishedContext<'a> {
    /// Every path the watcher delivered in this batch. A rename shows up as
    /// the old path leaving and the new one arriving together, so this is
    /// where a file that moved is found again.
    pub batch: &'a [PathBuf],
    /// The identity probe and the record of what each tab's file is.
    pub tracking: &'a FileTracking,
    /// Where a removal no delivery has answered yet waits for the one that
    /// might ([`jotra_core::watcher::pending`]). A rename whose halves land in
    /// different windows is a deletion to the first of them, and this is what
    /// keeps that answer from being given before the second window has been.
    pub hold: &'a RefCell<PendingRemovals>,
}

/// Longest a folder listing may be when looking for a file that left it.
///
/// The batch is the first place a moved file is looked for and covers a rename
/// that arrives paired with its own deletion, which is the ordinary case. The
/// listing is the second, for a rename whose halves land in different windows,
/// and it costs one metadata read per file in the folder. A folder past this
/// many files is left to the batch alone rather than paying a full listing for
/// each deletion in it. It bounds as well the folders a file is looked for in
/// once its own folder is gone.
const MAX_FOLDER_CANDIDATES: usize = 4096;

/// The paths that could be holding the file that left, and where each came
/// from.
///
/// The two are kept apart because they answer in that order: the batch is the
/// window's own account of what happened, and the folder listing is the
/// fallback for the rename whose halves land in different windows.
pub struct Candidates {
    /// Paths this watcher's own window named. A rename arrives as the old
    /// path leaving and the new one appearing together, so this is where a
    /// file that moved is ordinarily found. For a file whose folder is gone,
    /// its place in each folder the window named as well.
    pub batch: Vec<PathBuf>,
    /// The rest of the folder the file left, for a rename whose halves land in
    /// different windows. For a file whose folder is gone, its place in each
    /// folder beside the one that went.
    pub folder: Vec<PathBuf>,
}

impl Candidates {
    /// Every candidate in the order they are considered: the batch, then the
    /// folder.
    pub fn all(&self) -> impl Iterator<Item = &PathBuf> {
        self.batch.iter().chain(self.folder.iter())
    }
}

/// The folders above a file that are not there any more.
///
/// A folder that is renamed takes what is in it along, so the file is at the
/// same place inside the folder's new name. Which of the missing folders it
/// was that took the new name is not known, so the file's place is kept from
/// each of them.
struct MissingFolders<'a> {
    /// The file's path from each missing folder, the nearest folder's first.
    places: Vec<&'a Path>,
    /// The nearest folder that is there, which held the highest missing one.
    standing: Option<&'a Path>,
}

impl<'a> MissingFolders<'a> {
    /// The missing folders above `path`, or `None` when the file's own folder
    /// is there. A folder that cannot be looked at is not known to be missing.
    fn above(path: &'a Path) -> Option<Self> {
        let mut places = Vec::new();
        for folder in path.ancestors().skip(1) {
            if !is_missing_folder(folder) {
                return (!places.is_empty()).then_some(Self {
                    places,
                    standing: Some(folder),
                });
            }
            places.extend(path.strip_prefix(folder).ok());
        }
        (!places.is_empty()).then_some(Self {
            places,
            standing: None,
        })
    }

    /// The file's place in each folder `batch` names.
    fn in_the_batch(&self, batch: &[PathBuf]) -> Vec<PathBuf> {
        batch
            .iter()
            .filter(|path| path.is_dir())
            .flat_map(|folder| self.places.iter().map(move |place| folder.join(place)))
            .take(MAX_FOLDER_CANDIDATES)
            .collect()
    }

    /// The file's place in each folder beside the highest missing one. A link
    /// to a folder is not that folder, and may lead back above it.
    fn beside(&self) -> Vec<PathBuf> {
        let Some((place, entries)) = self.places.last().zip(
            self.standing
                .and_then(|folder| std::fs::read_dir(folder).ok()),
        ) else {
            return Vec::new();
        };
        entries
            .flatten()
            .take(MAX_FOLDER_CANDIDATES)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path().join(place))
            .collect()
    }
}

/// Whether nothing at `folder` can hold a file.
fn is_missing_folder(folder: &Path) -> bool {
    match std::fs::metadata(folder) {
        Ok(metadata) => !metadata.is_dir(),
        Err(error) => is_absence(&error),
    }
}

/// The paths that could be holding the file that left `path`.
///
/// The batch first, then the folder the file left, and the file's own path is
/// never a candidate for itself. Where that folder is gone as well, it is what
/// was renamed or moved: the platform names the folder and not the file, so
/// the file is looked for at its place in every folder the batch names, and
/// then in every folder beside the one that went.
///
/// Within each of those the candidates are sorted lexically, so the same set
/// of names answers the same way on any volume rather than in `read_dir`
/// order. Order decides the answer where the same file is honestly at more
/// than one path, because a hard link is one file with two names. A path under
/// `notes_root` sorts ahead of the rest, since that is the one Jotra keeps a
/// note in; the test is textual, so where the folder watch and the notes root
/// name one directory differently it does not fire and lexical order alone
/// decides. Past `MAX_FOLDER_CANDIDATES` which names are in the set is the
/// listing's answer.
///
/// A match is safe to follow wherever it is: a note that follows its file is
/// watched in the folder it lands in
/// ([`OpenFileRegistry::watch_parent_of`]), so its changes still reach the tab
/// (ADR-033 §12). A trash is no such place ([`is_thrown_away`]): whoever put the
/// file there deleted it, and a save there goes when the trash is emptied.
pub fn candidates_for(path: &Path, batch: &[PathBuf], notes_root: Option<&Path>) -> Candidates {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut collect = |paths: &mut dyn Iterator<Item = PathBuf>| {
        let mut out: Vec<PathBuf> = Vec::new();
        for candidate in paths {
            if candidate == path
                || is_thrown_away(path, &candidate)
                || !seen.insert(candidate.clone())
            {
                continue;
            }
            out.push(candidate);
        }
        out.sort_by(|left, right| {
            let outside =
                |candidate: &PathBuf| !notes_root.is_some_and(|root| candidate.starts_with(root));
            outside(left)
                .cmp(&outside(right))
                .then_with(|| left.cmp(right))
        });
        out
    };
    let Some(missing) = MissingFolders::above(path) else {
        return Candidates {
            batch: collect(&mut batch.iter().cloned()),
            folder: collect(
                &mut path
                    .parent()
                    .and_then(|dir| std::fs::read_dir(dir).ok())
                    .into_iter()
                    .flat_map(|entries| entries.flatten().take(MAX_FOLDER_CANDIDATES))
                    .map(|entry| entry.path()),
            ),
        };
    };
    Candidates {
        batch: collect(&mut batch.iter().cloned().chain(missing.in_the_batch(batch))),
        folder: collect(&mut missing.beside().into_iter()),
    }
}

/// What the filesystem calls each file that could be the one that left `path`,
/// by the id on record, `before`.
///
/// An identity that cannot recognise its file anywhere else makes the verdict
/// a foregone conclusion, so nothing is probed for it. On the volumes that
/// produce one there is no id to read and a probe describes the file instead:
/// one deletion in a folder of four thousand notes on a share would otherwise
/// ask about every one of them over the network for an answer already known.
fn probe_candidates(
    path: &Path,
    batch: &[PathBuf],
    before: &FileIdentity,
    tracking: &FileTracking,
) -> Vec<(PathBuf, FileIdentity)> {
    if !before.is_durable() {
        return Vec::new();
    }
    candidates_for(path, batch, tracking.files.notes_root().as_deref())
        .all()
        .filter_map(|candidate| {
            let identity = tracking.probe.identity_of(candidate)?;
            Some((candidate.clone(), identity))
        })
        .collect()
}

/// Follows `note_id`'s file to where the rename of a folder above it took it,
/// for a caller about to use the file at `path`.
///
/// Windows reports nothing when a folder being watched is itself renamed, and
/// no platform reports a rename further up, so a tab whose folder is gone finds
/// its file when it asks for it: at its place in a folder beside the one that
/// went, by its id and nothing else (ADR-033 §12). A file gone from a folder
/// that is still there is left to the watcher, which holds the removal for the
/// other half of a rename, and a file found nowhere is left to what the caller
/// makes of a path with nothing at it: the folder may be on a disk that went.
///
/// The row has moved when this answers, and the answer is what the tab has to
/// be told. Asked with the store let go, which moving the row needs.
pub fn follow_renamed_folder(
    tracking: &FileTracking,
    note_id: &str,
    path: &Path,
) -> Option<JotraEvent> {
    if !path.parent().is_some_and(is_missing_folder) || tracking.files.is_marked_removed(note_id) {
        return None;
    }
    let before = tracking.files.identity_of(note_id)?;
    match classify_delete(&before, &probe_candidates(path, &[], &before, tracking)) {
        DeleteVerdict::Moved(to) => announce_move(tracking, note_id, path, &to),
        DeleteVerdict::Removed | DeleteVerdict::ExternalModification => None,
    }
}

/// How a delivery named a file that is not at its path any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Named {
    /// By the path the tab holds, or another spelling of it.
    ByItself,
    /// By a folder above it, which is all a platform reports of a folder that
    /// went, whatever was in it.
    ByItsFolder,
}

/// Whether what took the file's folder away took its volume with it: an
/// ejected disk or a share that disconnected, with the file still on it.
///
/// Nothing above the folder is left, or what is left is on another device than
/// the one the file was recorded on. Windows names a volume by a drive of its
/// own, so there the first is the whole answer.
fn went_with_its_volume(path: &Path, before: Option<&FileIdentity>) -> bool {
    match path
        .ancestors()
        .skip(1)
        .find(|folder| !is_missing_folder(folder))
    {
        Some(standing) => is_on_another_device(standing, before),
        None => true,
    }
}

#[cfg(unix)]
fn is_on_another_device(folder: &Path, file: Option<&FileIdentity>) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(FileIdentity::Inode { dev, .. }) = file else {
        return false;
    };
    std::fs::metadata(folder).is_ok_and(|metadata| metadata.dev() != *dev)
}

#[cfg(not(unix))]
fn is_on_another_device(_folder: &Path, _file: Option<&FileIdentity>) -> bool {
    false
}

/// What `note_id`'s tab is told when its file is no longer at `path`.
///
/// `None` when the tab has already been told — two watchers can see one file
/// leave one folder, and the record is what makes the second one silent.
///
/// A move is applied before it is announced. The row is where the next save
/// reads its destination, so a tab told about a move it has not been given yet
/// would write to the old path in the window between the two.
pub fn open_note_vanished(
    note_id: &str,
    path: &Path,
    vanished: &VanishedContext<'_>,
) -> Option<JotraEvent> {
    open_note_left(note_id, path, Named::ByItself, vanished)
}

/// [`open_note_vanished`], for a file the delivery named as `named` says.
///
/// A folder that is gone and whose file is found nowhere was deleted, unless it
/// went with the volume it was on. That says nothing about the file, so the tab
/// is told nothing and its next save answers for the missing folder.
fn open_note_left(
    note_id: &str,
    path: &Path,
    named: Named,
    vanished: &VanishedContext<'_>,
) -> Option<JotraEvent> {
    let files = vanished.tracking.files.as_ref();
    let Some(before) = files.identity_of(note_id) else {
        if named == Named::ByItsFolder && went_with_its_volume(path, None) {
            return None;
        }
        // Nothing to compare against, so nothing can be claimed about where
        // the file went. That the path is empty is still true and still the
        // tab's business.
        return files
            .note_file_removed(note_id, path)
            .then(|| open_note_removed(note_id, path));
    };
    let probed = probe_candidates(path, vanished.batch, &before, vanished.tracking);

    match classify_delete(&before, &probed) {
        DeleteVerdict::Moved(to) => announce_move(vanished.tracking, note_id, path, &to),
        _ if named == Named::ByItsFolder && went_with_its_volume(path, Some(&before)) => None,
        // Nothing carries the id, and nothing else names the file: a copy, a
        // sibling from the same template and the file itself are all one shape
        // from here (ADR-033 §12). That is not yet an answer, though: the
        // window that would carry the other half of a rename may not have
        // closed. The removal waits, and the record is left alone until it is
        // announced, so a tab is not marked off a file that is about to turn
        // up one folder away ([`answer_held_removals`]). The clock starts here
        // because here is where the delivery is being read.
        DeleteVerdict::Removed => {
            let held = HeldRemoval {
                note_id: note_id.to_string(),
                path: path.to_path_buf(),
                identity: Some(before),
                batch: vanished.batch.to_vec(),
            };
            if vanished.hold.borrow_mut().hold(held, Instant::now()) {
                return None;
            }
            files
                .note_file_removed(note_id, path)
                .then(|| open_note_removed(note_id, path))
        }
        // The volume cannot say whether the file moved or went, so neither is
        // claimed and the write guard governs the next save exactly as it did
        // before identity was read at all.
        DeleteVerdict::ExternalModification => {
            files.note_file_changed(note_id);
            let bytes = readable_bytes(path);
            let digest = bytes.as_deref().map(jotra_core::hash::sha256_bytes);
            let writer = bytes
                .as_deref()
                .and_then(|bytes| files.writer_of(path, bytes));
            Some(open_note_modified(
                note_id,
                path,
                bytes.as_deref(),
                encoding_to_read(files, note_id, bytes.as_deref(), digest),
                writer,
            ))
        }
    }
}

/// The message a move verdict becomes, once the record has been asked to
/// follow it.
///
/// A move that could not be applied is not silence. The tab still names a path
/// its file is not at, so the honest answer is the one a removal gives: the tab
/// keeps its text and stops writing, rather than saving over whatever turns up
/// at the old path later. Failing that way is the poisoned lock, the row that
/// could not be read, the rename the store refused and the destination no
/// string can spell — every one of which leaves the note where it was while
/// its file is somewhere else. Only a tab already on the destination has
/// nothing to hear, which is one move seen by both watchers.
///
/// A file moved onto one another tab has open is a removal too, and names that
/// tab's path: the text of this one is the person's to keep, and the file is
/// the other tab's from here.
fn announce_move(
    tracking: &FileTracking,
    note_id: &str,
    from: &Path,
    to: &Path,
) -> Option<JotraEvent> {
    let files = tracking.files.as_ref();
    // Each answer is published after the record has been asked to agree with
    // it, never before: a save released while the row still names the old path
    // reads that path back out and writes there.
    match files.note_file_moved(note_id, from, to) {
        MoveOutcome::Followed => {
            tracking
                .holds
                .answer(note_id, HoldAnswer::Moved(to.to_path_buf()));
            Some(open_note_moved(files, note_id, from, to))
        }
        MoveOutcome::AlreadyThere => {
            tracking
                .holds
                .answer(note_id, HoldAnswer::Moved(to.to_path_buf()));
            None
        }
        MoveOutcome::OntoOpenNote(open) => record_removal(tracking, note_id, from)
            .then(|| open_note_moved_onto(note_id, from, &open)),
        MoveOutcome::Failed => {
            record_removal(tracking, note_id, from).then(|| open_note_removed(note_id, from))
        }
    }
}

/// Records that the tab's file at `path` is gone, and tells a save that waited
/// to hear so. `true` when the tab has to hear it too.
///
/// The save is told after the mark, so that one let go by this answer is one
/// the record already refuses on its own, and only where there is a mark: a tab
/// on another path by now has none, and its save may be waiting for what became
/// of the file it is on.
fn record_removal(tracking: &FileTracking, note_id: &str, path: &Path) -> bool {
    let is_news = tracking.files.note_file_removed(note_id, path);
    if is_news || tracking.files.is_marked_removed(note_id) {
        tracking.holds.answer(note_id, HoldAnswer::Removed);
    }
    is_news
}

/// What the removals this watcher is holding have to say, now that `batch` has
/// been delivered.
///
/// Each one is looked for once more, by the id on record: in the delivery it
/// vanished in and the one that just arrived, and in the folder it left as it
/// stands now. A hit resolves it to a move. A removal past its deadline is
/// announced as the deletion it looked like all along, and the record is
/// marked at that point rather than when the path first went empty. Where a
/// file is at the path by then nothing was deleted, and what that file holds is
/// told like any other change. Where nothing says what became of the file
/// ([`is_deleted`]) the tab is told nothing, and a save that waited finds out
/// for itself.
///
/// A removal counts only while the tab is on the path that went empty. The
/// other watcher can have followed the file, or a command have given the tab
/// another one, and this watcher hears of neither. The hold is dropped then,
/// and nothing is published for it: a save can be waiting on a later removal
/// by now, which is not this one's to answer.
///
/// Resolving runs before expiry, so a removal this delivery answers is a move
/// however long it waited for the answer. The note ids come back with the
/// events because what is said here is all the batch says to that note: the
/// events that follow it must not add to it (`told`).
///
/// A batch of nothing is how the thread asks on a timeout, when no delivery
/// came at all — the folder listing can still answer, and the deadline is
/// still due.
///
/// Every answer is published to the shared holds as well as returned, and
/// always after the record has been made to agree with it: a save waiting on
/// this note reads the row the moment it is released, and a release that came
/// first would hand it the path the file has left
/// ([`jotra_core::watcher::pending::RemovalHolds`]).
pub fn answer_held_removals(
    pending: &RefCell<PendingRemovals>,
    batch: &[PathBuf],
    tracking: &FileTracking,
    ignore_set: &IgnoreSet,
    now: Instant,
) -> Vec<(String, JotraEvent)> {
    let files = tracking.files.as_ref();
    let vanished = VanishedContext {
        batch,
        tracking,
        hold: pending,
    };
    let mut answers: Vec<(String, JotraEvent)> = Vec::new();
    let held_notes = pending.borrow().note_ids();
    for note_id in held_notes {
        let Some(held) = pending.borrow().held(&note_id).cloned() else {
            continue;
        };
        if !files.is_open_at(&note_id, &held.path) {
            pending.borrow_mut().forget(&note_id);
            continue;
        }
        // The same file back at the path it left never went anywhere, and the
        // delivery that put it back carries its own event for the tab. It is
        // the id that says "the same file": another one at the path is no
        // answer yet, since this delivery can name the tab's own file where it
        // is now, and that is the one to follow.
        let same_file_back = held.identity.as_ref().is_some_and(|before| {
            tracking
                .probe
                .identity_of(&held.path)
                .is_some_and(|now| now.is_same_file(before))
        });
        if same_file_back {
            pending.borrow_mut().forget(&note_id);
            tracking.holds.answer(&note_id, HoldAnswer::Returned);
            continue;
        }
        let probed = held.identity.as_ref().map_or_else(Vec::new, |before| {
            probe_candidates(&held.path, &held.candidates(batch), before, tracking)
        });
        // The hold is forgotten by `resolve`, so a move that could not be
        // applied is told as the removal here and not after a second wait for a
        // delivery that has already answered.
        let found = pending.borrow_mut().resolve(&note_id, &probed);
        if let Some(to) = found {
            let moved = announce_move(tracking, &note_id, &held.path, &to);
            answers.extend(
                with_the_edit(moved, ignore_set, now, &vanished)
                    .map(|event| (note_id.clone(), event)),
            );
        }
    }
    let expired = pending.borrow_mut().expired(now);
    for held in expired {
        let HeldRemoval {
            note_id,
            path,
            identity,
            ..
        } = held;
        if let Some(metadata) = file_at(&path) {
            if is_news_unnamed(files, &note_id) {
                let event = judge_file(
                    &path,
                    &metadata,
                    &note_id,
                    ignore_set,
                    DEFAULT_IGNORE_TTL,
                    now,
                    tracking,
                );
                answers.extend(event.map(|event| (note_id.clone(), event)));
            }
            end_the_wait(&note_id, &path, tracking);
        } else if !is_deleted(&path, identity.as_ref()) {
            tracking.holds.answer(&note_id, HoldAnswer::Returned);
        } else if record_removal(tracking, &note_id, &path) {
            let removed = open_note_removed(&note_id, &path);
            answers.push((note_id, removed));
        }
    }
    answers
}

/// Whether the file that left `path` can be called deleted: nothing is there,
/// and the path did not go with the volume the file, `before`, was on. A path
/// that cannot be looked at says neither.
fn is_deleted(path: &Path, before: Option<&FileIdentity>) -> bool {
    is_gone(path)
        && !(path.parent().is_some_and(is_missing_folder) && went_with_its_volume(path, before))
}

/// The event a change the notes watcher already classified becomes for the tab
/// holding that file.
///
/// The notes watcher has done the filtering by this point — ignored names,
/// other clients' folders, and Jotra's own stamped writes are all gone — so
/// this reads the file for its digest and builds the event, without asking the
/// ignore set a second question it has already answered. A file at the path
/// ends a removal this watcher was still holding for the note, as it does in
/// [`classify_open_file_event`].
pub fn open_note_change(
    note_id: &str,
    path: &Path,
    removed: bool,
    vanished: &VanishedContext<'_>,
) -> Option<JotraEvent> {
    if removed {
        return open_note_vanished(note_id, path, vanished);
    }
    let tracking = vanished.tracking;
    let was_held = vanished.hold.borrow_mut().forget(note_id).is_some();
    let came_back = tracking.files.note_file_returned(note_id, path);
    let bytes = readable_bytes(path);
    let event = open_note_modification(note_id, path, bytes.as_deref(), came_back, tracking);
    if was_held {
        end_the_wait(note_id, path, tracking);
    }
    event
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A watcher holding removals for the window the running one holds them
    /// for, so a test sees the same wait production does.
    fn holding() -> RefCell<PendingRemovals> {
        RefCell::new(PendingRemovals::new(hold_window(DEBOUNCE_WINDOW)))
    }

    /// What a held removal becomes once its window passes with no delivery
    /// having answered it, which is what the watcher thread's own timeout
    /// does.
    fn announced_after_the_wait(
        pending: &RefCell<PendingRemovals>,
        tracking: &FileTracking,
    ) -> Vec<JotraEvent> {
        let deadline = Instant::now() + hold_window(DEBOUNCE_WINDOW);
        answer_held_removals(pending, &[], tracking, &make_set(), deadline)
            .into_iter()
            .map(|(_, event)| event)
            .collect()
    }
    use std::fs;
    use tempfile::tempdir;

    /// A backend that records what it was asked to do, and can be told to
    /// refuse — which is what a network mount or an unreadable folder does,
    /// and what no test machine can be made to do for real.
    #[derive(Default)]
    struct FakeBackend {
        refuse: bool,
        watched: Arc<Mutex<Vec<PathBuf>>>,
        released: Arc<Mutex<Vec<PathBuf>>>,
    }

    impl FakeBackend {
        fn refusing() -> Self {
            Self {
                refuse: true,
                ..Self::default()
            }
        }
    }

    impl DirWatcher for FakeBackend {
        fn watch_dir(&self, dir: &Path) -> Result<(), String> {
            if self.refuse {
                return Err("no watcher for this filesystem".to_string());
            }
            self.watched.lock().unwrap().push(dir.to_path_buf());
            Ok(())
        }

        fn unwatch_dir(&self, dir: &Path) -> Result<(), String> {
            if self.refuse {
                return Err("no watcher for this filesystem".to_string());
            }
            self.released.lock().unwrap().push(dir.to_path_buf());
            Ok(())
        }
    }

    /// A registry over two recording backends, with what each was asked to
    /// watch and to release.
    ///
    /// Both backends' release logs are here on purpose: asserting only the
    /// native one is how the release path for a polled folder went untested
    /// while reading as if it were covered.
    struct Harness {
        registry: OpenFileRegistry,
        native_watched: Arc<Mutex<Vec<PathBuf>>>,
        native_released: Arc<Mutex<Vec<PathBuf>>>,
        poll_watched: Arc<Mutex<Vec<PathBuf>>>,
        poll_released: Arc<Mutex<Vec<PathBuf>>>,
    }

    fn registry_with(native_refuses: bool, poll_refuses: bool, notes_root: &Path) -> Harness {
        let native = if native_refuses {
            FakeBackend::refusing()
        } else {
            FakeBackend::default()
        };
        let poll = if poll_refuses {
            FakeBackend::refusing()
        } else {
            FakeBackend::default()
        };
        let native_watched = native.watched.clone();
        let native_released = native.released.clone();
        let poll_watched = poll.watched.clone();
        let poll_released = poll.released.clone();
        Harness {
            registry: OpenFileRegistry::new(Box::new(native), Box::new(poll), notes_root),
            native_watched,
            native_released,
            poll_watched,
            poll_released,
        }
    }

    fn make_set() -> IgnoreSet {
        super::super::handler::create_ignore_set()
    }

    #[test]
    fn a_file_opened_from_outside_the_notes_folder_puts_a_watch_on_its_folder() {
        let notes = tempdir().unwrap();
        let elsewhere = tempdir().unwrap();
        let file = elsewhere.path().join("README.md");
        fs::write(&file, b"x").unwrap();

        let Harness {
            registry,
            native_watched: native_log,
            poll_watched: poll_log,
            ..
        } = registry_with(false, false, notes.path());

        assert_eq!(
            registry.watch_parent_of("note-1", &ignore_key_path(&file)),
            WatchOutcome::Watching(WatcherKind::Native)
        );
        assert_eq!(native_log.lock().unwrap().len(), 1);
        assert!(poll_log.lock().unwrap().is_empty());
        assert_eq!(
            registry.kind(elsewhere.path()),
            Some(WatcherKind::Native),
            "the folder, not the file, is what gets watched"
        );
    }

    #[test]
    fn a_note_inside_the_notes_folder_adds_no_second_watch() {
        // The notes watcher already covers it. A second watcher over the same
        // tree would report every change twice and cost a second recursive
        // watch on the folder most likely to be large.
        let notes = tempdir().unwrap();
        let note = notes.path().join("today.md");
        fs::write(&note, b"x").unwrap();

        let Harness {
            registry,
            native_watched: native_log,
            poll_watched: poll_log,
            ..
        } = registry_with(false, false, notes.path());

        assert_eq!(
            registry.watch_parent_of("note-1", &ignore_key_path(&note)),
            WatchOutcome::AlreadyCovered
        );
        assert!(registry.watched_dirs().is_empty());
        assert!(native_log.lock().unwrap().is_empty());
        assert!(poll_log.lock().unwrap().is_empty());
    }

    #[test]
    fn a_note_nested_inside_the_notes_folder_adds_no_second_watch() {
        let notes = tempdir().unwrap();
        let nested = notes.path().join("projects").join("jotra");
        fs::create_dir_all(&nested).unwrap();
        let note = nested.join("plan.md");
        fs::write(&note, b"x").unwrap();

        let Harness { registry, .. } = registry_with(false, false, notes.path());

        assert_eq!(
            registry.watch_parent_of("note-1", &ignore_key_path(&note)),
            WatchOutcome::AlreadyCovered
        );
    }

    #[test]
    fn a_folder_the_native_backend_refuses_falls_back_to_polling_alone() {
        // Asserting the selection, not that polling works: whether the native
        // backend refuses depends on the filesystem, which CI cannot provide.
        let notes = tempdir().unwrap();
        let share = tempdir().unwrap();
        let file = share.path().join("shared.md");
        fs::write(&file, b"x").unwrap();

        let Harness {
            registry,
            native_watched: native_log,
            poll_watched: poll_log,
            ..
        } = registry_with(true, false, notes.path());

        assert_eq!(
            registry.watch_parent_of("note-1", &ignore_key_path(&file)),
            WatchOutcome::Watching(WatcherKind::Poll)
        );
        assert_eq!(registry.kind(share.path()), Some(WatcherKind::Poll));
        assert!(native_log.lock().unwrap().is_empty());
        assert_eq!(poll_log.lock().unwrap().len(), 1);
    }

    #[test]
    fn the_fallback_is_chosen_one_folder_at_a_time() {
        // One unwatchable share must not put the rest of the machine on a
        // timer, so the two folders end up on different backends.
        let notes = tempdir().unwrap();
        let ok_dir = tempdir().unwrap();
        let ok_file = ok_dir.path().join("local.md");
        fs::write(&ok_file, b"x").unwrap();

        let native = FakeBackend {
            refuse: false,
            ..FakeBackend::default()
        };
        let native_log = native.watched.clone();
        // A backend that refuses only the share, which is what a mixed machine
        // looks like.
        struct Selective {
            refuse_under: PathBuf,
            inner: FakeBackend,
        }
        impl DirWatcher for Selective {
            fn watch_dir(&self, dir: &Path) -> Result<(), String> {
                if dir.starts_with(&self.refuse_under) {
                    return Err("no watcher for this filesystem".to_string());
                }
                self.inner.watch_dir(dir)
            }
            fn unwatch_dir(&self, dir: &Path) -> Result<(), String> {
                self.inner.unwatch_dir(dir)
            }
        }

        let share = tempdir().unwrap();
        let share_file = share.path().join("shared.md");
        fs::write(&share_file, b"x").unwrap();

        let selective = Selective {
            refuse_under: ignore_key_path(share.path()),
            inner: native,
        };
        let poll = FakeBackend::default();
        let poll_log = poll.watched.clone();
        let registry = OpenFileRegistry::new(Box::new(selective), Box::new(poll), notes.path());

        registry.watch_parent_of("local", &ignore_key_path(&ok_file));
        registry.watch_parent_of("shared", &ignore_key_path(&share_file));

        assert_eq!(registry.kind(ok_dir.path()), Some(WatcherKind::Native));
        assert_eq!(registry.kind(share.path()), Some(WatcherKind::Poll));
        assert_eq!(native_log.lock().unwrap().len(), 1);
        assert_eq!(poll_log.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_folder_that_cannot_be_looked_up_is_asked_of_no_backend() {
        let notes = tempdir().unwrap();
        let gone = ignore_key_path(notes.path()).with_extension("gone");

        let Harness {
            registry,
            native_watched,
            poll_watched,
            ..
        } = registry_with(false, false, notes.path());

        assert_eq!(
            registry.watch_parent_of("note-1", &gone.join("note.md")),
            WatchOutcome::Unwatchable
        );
        assert!(native_watched.lock().unwrap().is_empty());
        assert!(poll_watched.lock().unwrap().is_empty());
    }

    #[test]
    fn a_folder_neither_backend_will_watch_is_reported_rather_than_recorded() {
        let notes = tempdir().unwrap();
        let gone = tempdir().unwrap();
        let file = gone.path().join("nowhere.md");
        fs::write(&file, b"x").unwrap();

        let Harness { registry, .. } = registry_with(true, true, notes.path());

        assert_eq!(
            registry.watch_parent_of("note-1", &ignore_key_path(&file)),
            WatchOutcome::Unwatchable
        );
        assert!(
            registry.watched_dirs().is_empty(),
            "a folder nothing is watching must not be recorded as watched"
        );
    }

    #[test]
    fn one_folder_is_watched_once_however_many_notes_are_open_in_it() {
        let notes = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let one = repo.path().join("one.md");
        let two = repo.path().join("two.md");
        fs::write(&one, b"x").unwrap();
        fs::write(&two, b"x").unwrap();

        let Harness {
            registry,
            native_watched: native_log,
            ..
        } = registry_with(false, false, notes.path());

        registry.watch_parent_of("note-1", &ignore_key_path(&one));
        registry.watch_parent_of("note-2", &ignore_key_path(&two));

        assert_eq!(native_log.lock().unwrap().len(), 1);
        assert_eq!(registry.watched_dirs().len(), 1);
    }

    #[test]
    fn the_folder_is_released_by_the_last_tab_in_it_and_not_before() {
        let notes = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let one = repo.path().join("one.md");
        let two = repo.path().join("two.md");
        fs::write(&one, b"x").unwrap();
        fs::write(&two, b"x").unwrap();

        let Harness {
            registry,
            native_released: released,
            ..
        } = registry_with(false, false, notes.path());

        registry.watch_parent_of("note-1", &ignore_key_path(&one));
        registry.watch_parent_of("note-2", &ignore_key_path(&two));

        registry.unwatch_parent_of("note-1");
        assert_eq!(registry.watched_dirs().len(), 1, "one tab is still open");
        assert!(released.lock().unwrap().is_empty());

        registry.unwatch_parent_of("note-2");
        assert!(registry.watched_dirs().is_empty());
        assert_eq!(released.lock().unwrap().len(), 1);
    }

    #[test]
    fn the_same_note_asking_twice_cannot_leak_a_reference() {
        let notes = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let file = repo.path().join("one.md");
        fs::write(&file, b"x").unwrap();

        let Harness {
            registry,
            native_released: released,
            ..
        } = registry_with(false, false, notes.path());

        registry.watch_parent_of("note-1", &ignore_key_path(&file));
        registry.watch_parent_of("note-1", &ignore_key_path(&file));
        registry.unwatch_parent_of("note-1");

        assert!(
            registry.watched_dirs().is_empty(),
            "a folder one note asked for twice must go when that note closes"
        );
        assert_eq!(released.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_polled_folder_is_released_on_the_backend_that_took_it() {
        // The release has to reach the backend holding the folder. Asserting
        // only the native log left this half reading as covered while nothing
        // checked it, and a poller nobody stops keeps reading every file in a
        // folder no tab is open on for the life of the process.
        let notes = tempdir().unwrap();
        let share = tempdir().unwrap();
        let file = share.path().join("shared.md");
        fs::write(&file, b"x").unwrap();

        let Harness {
            registry,
            native_released,
            poll_released,
            ..
        } = registry_with(true, false, notes.path());

        assert_eq!(
            registry.watch_parent_of("note-1", &ignore_key_path(&file)),
            WatchOutcome::Watching(WatcherKind::Poll)
        );
        registry.unwatch_parent_of("note-1");

        assert_eq!(
            poll_released.lock().unwrap().len(),
            1,
            "the poller must be told to stop"
        );
        assert!(
            native_released.lock().unwrap().is_empty(),
            "the native backend never had it"
        );
        assert!(registry.watched_dirs().is_empty());
    }

    /// A call a backend was made, and the folder it was about.
    type Call = (&'static str, PathBuf);

    /// A backend that answers about `late` only when it is told what to say, as
    /// one on a disk that is slow to answer does, and about every other folder
    /// at once.
    struct LateBackend {
        late: PathBuf,
        asked: mpsc::Sender<&'static str>,
        answers: Mutex<mpsc::Receiver<Result<(), String>>>,
        calls: Arc<Mutex<Vec<Call>>>,
    }

    impl LateBackend {
        fn answer(&self, asked: &'static str, dir: &Path) -> Result<(), String> {
            if dir == self.late {
                self.asked.send(asked).unwrap();
                self.answers.lock().unwrap().recv().unwrap()?;
            }
            self.calls.lock().unwrap().push((asked, dir.to_path_buf()));
            Ok(())
        }
    }

    impl DirWatcher for LateBackend {
        fn watch_dir(&self, dir: &Path) -> Result<(), String> {
            self.answer("watch", dir)
        }

        fn unwatch_dir(&self, dir: &Path) -> Result<(), String> {
            self.answer("unwatch", dir)
        }
    }

    /// A registry over a [`LateBackend`], and the other end of what it is asked
    /// and answers.
    struct LateFolder {
        registry: Arc<OpenFileRegistry>,
        late: PathBuf,
        asked: mpsc::Receiver<&'static str>,
        answers: mpsc::Sender<Result<(), String>>,
        calls: Arc<Mutex<Vec<Call>>>,
        _notes: tempfile::TempDir,
        _late: tempfile::TempDir,
    }

    impl LateFolder {
        fn new() -> Self {
            let (notes, folder) = (tempdir().unwrap(), tempdir().unwrap());
            let late = ignore_key_path(folder.path());
            let (asked, is_asked) = mpsc::channel();
            let (answers, answer) = mpsc::channel();
            let calls = Arc::new(Mutex::new(Vec::new()));
            let backend = LateBackend {
                late: late.clone(),
                asked,
                answers: Mutex::new(answer),
                calls: calls.clone(),
            };
            Self {
                registry: Arc::new(OpenFileRegistry::new(
                    Box::new(backend),
                    Box::new(FakeBackend::refusing()),
                    notes.path(),
                )),
                late,
                asked: is_asked,
                answers,
                calls,
                _notes: notes,
                _late: folder,
            }
        }

        /// Runs `act` on a thread of its own, up to where the backend is asked
        /// to do `asked` about the folder.
        fn until_asked<T: Send + 'static>(
            &self,
            asked: &str,
            act: impl FnOnce(&OpenFileRegistry) -> T + Send + 'static,
        ) -> std::thread::JoinHandle<T> {
            let registry = Arc::clone(&self.registry);
            let acting = std::thread::spawn(move || act(&registry));
            self.expect(asked);
            acting
        }

        fn expect(&self, asked: &str) {
            assert_eq!(self.asked.recv_timeout(Duration::from_secs(10)), Ok(asked));
        }

        fn answer(&self, answer: Result<(), String>) {
            self.answers.send(answer).unwrap();
        }

        /// What the backend was asked to do and did, in order.
        fn calls(&self) -> Vec<&'static str> {
            let calls = self.calls.lock().unwrap();
            calls.iter().map(|(call, _)| *call).collect()
        }

        /// A file in the folder, which nothing here reads.
        fn file(&self, name: &str) -> PathBuf {
            self.late.join(name)
        }
    }

    #[test]
    fn two_tabs_opening_in_one_folder_have_it_watched_once() {
        let folder = LateFolder::new();
        let (one, two) = (folder.file("one.md"), folder.file("two.md"));
        let first = {
            let one = one.clone();
            folder.until_asked("watch", move |registry| {
                registry.watch_parent_of("note-1", &one)
            })
        };

        assert_eq!(
            folder.registry.watch_parent_of("note-2", &two),
            WatchOutcome::Underway,
            "the folder is asked for once"
        );
        assert_eq!(folder.registry.note_at(&two).as_deref(), Some("note-2"));
        folder.answer(Ok(()));

        assert_eq!(
            first.join().unwrap(),
            WatchOutcome::Watching(WatcherKind::Native)
        );
        assert_eq!(folder.calls(), ["watch"]);
        folder.registry.unwatch_parent_of("note-1");
        assert_eq!(
            folder.registry.watched_dirs(),
            vec![folder.late.clone()],
            "the tab that came second keeps it"
        );
        let closing =
            folder.until_asked("unwatch", |registry| registry.unwatch_parent_of("note-2"));
        folder.answer(Ok(()));
        closing.join().unwrap();
        assert_eq!(folder.calls(), ["watch", "unwatch"]);
    }

    #[test]
    fn a_tab_that_closes_before_its_folder_answers_leaves_no_watch_behind() {
        let folder = LateFolder::new();
        let file = folder.file("one.md");
        let opening = folder.until_asked("watch", move |registry| {
            registry.watch_parent_of("note-1", &file)
        });

        folder.registry.unwatch_parent_of("note-1");
        folder.answer(Ok(()));
        folder.expect("unwatch");
        folder.answer(Ok(()));

        assert_eq!(opening.join().unwrap(), WatchOutcome::Unwatchable);
        assert_eq!(folder.calls(), ["watch", "unwatch"]);
        assert!(folder.registry.watched_dirs().is_empty());
        assert!(folder.registry.open_files().is_empty());
    }

    #[test]
    fn a_folder_a_tab_opens_in_while_it_is_let_go_is_watched_again() {
        let folder = LateFolder::new();
        let (one, two) = (folder.file("one.md"), folder.file("two.md"));
        folder.answer(Ok(()));
        assert_eq!(
            folder.registry.watch_parent_of("note-1", &one),
            WatchOutcome::Watching(WatcherKind::Native)
        );
        folder.expect("watch");
        let closing =
            folder.until_asked("unwatch", |registry| registry.unwatch_parent_of("note-1"));

        assert_eq!(
            folder.registry.watch_parent_of("note-2", &two),
            WatchOutcome::Underway
        );
        folder.answer(Ok(()));
        folder.expect("watch");
        folder.answer(Ok(()));
        closing.join().unwrap();

        assert_eq!(folder.calls(), ["watch", "unwatch", "watch"]);
        assert_eq!(
            folder.registry.kind(&folder.late),
            Some(WatcherKind::Native),
            "the folder the second tab is in is watched when all is done"
        );
        assert_eq!(folder.registry.note_at(&two).as_deref(), Some("note-2"));
    }

    #[test]
    fn a_folder_the_notes_moved_onto_before_it_answered_gives_its_watch_up() {
        let folder = LateFolder::new();
        let file = folder.file("one.md");
        let opening = {
            let file = file.clone();
            folder.until_asked("watch", move |registry| {
                registry.watch_parent_of("note-1", &file)
            })
        };

        folder.registry.set_notes_root(&folder.late);
        folder.answer(Ok(()));
        folder.expect("unwatch");
        folder.answer(Ok(()));

        assert_eq!(opening.join().unwrap(), WatchOutcome::AlreadyCovered);
        assert!(folder.registry.watched_dirs().is_empty());
        assert_eq!(
            folder.registry.note_at(&file).as_deref(),
            Some("note-1"),
            "the notes watcher finds the tab"
        );
    }

    #[test]
    fn a_folder_that_is_refused_forgets_every_tab_that_came_meanwhile() {
        let folder = LateFolder::new();
        let (one, two) = (folder.file("one.md"), folder.file("two.md"));
        let opening = folder.until_asked("watch", move |registry| {
            registry.watch_parent_of("note-1", &one)
        });
        folder.registry.watch_parent_of("note-2", &two);

        folder.answer(Err("no watcher for this filesystem".to_string()));
        assert_eq!(opening.join().unwrap(), WatchOutcome::Unwatchable);
        assert!(folder.registry.open_files().is_empty());

        folder.answer(Ok(()));
        assert_eq!(
            folder.registry.watch_parent_of("note-2", &two),
            WatchOutcome::Watching(WatcherKind::Native),
            "the next tab asks again"
        );
    }

    /// The backends have one folder at a time, so what they read of a folder is
    /// read before they are asked for it.
    #[cfg(debug_assertions)]
    #[test]
    fn a_folder_that_does_not_answer_keeps_no_backend_from_the_others() {
        fn is_free_for_others<W>()
        where
            W: Watcher + 'static,
            notify_debouncer_mini::Debouncer<W>: Send,
        {
            let (share, near) = (tempdir().unwrap(), tempdir().unwrap());
            let [share, near] = [&share, &near].map(|dir| ignore_key_path(dir.path()));
            let debouncer: notify_debouncer_mini::Debouncer<W> =
                new_debouncer_opt(DebounceConfig::default(), |_: DebounceEventResult| {}).unwrap();
            let backend = Arc::new(DebouncedDirs::new(debouncer));
            let stopped = lookup::stop_answering(&share);
            let waiting = {
                let (backend, share) = (Arc::clone(&backend), share.clone());
                std::thread::spawn(move || backend.watch_dir(&share))
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            while stopped.waiting() == 0 {
                assert!(Instant::now() < deadline, "nothing asked the share");
                std::thread::sleep(Duration::from_millis(1));
            }

            let (done, answered) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = done.send(backend.watch_dir(&near));
            });
            let near_answered = answered.recv_timeout(Duration::from_secs(5));
            drop(stopped);

            assert_eq!(near_answered, Ok(Ok(())));
            assert_eq!(waiting.join().unwrap(), Ok(()));
        }

        is_free_for_others::<super::super::poll::MetadataPollWatcher>();
        #[cfg(target_os = "macos")]
        is_free_for_others::<NativeWatcher>();
    }

    #[test]
    fn a_note_whose_file_moves_to_another_folder_lets_the_old_one_go() {
        // A note's path changes when its file is renamed or moved. The old
        // folder used to keep the note counted in it, so its watch outlived
        // every tab in it, and a write to the file left behind still resolved
        // to a tab that had stopped editing it.
        let notes = tempdir().unwrap();
        let from = tempdir().unwrap();
        let to = tempdir().unwrap();
        let before = from.path().join("note.md");
        let after = to.path().join("note.md");
        fs::write(&before, b"x").unwrap();
        fs::write(&after, b"x").unwrap();

        let Harness {
            registry,
            native_released: released,
            ..
        } = registry_with(false, false, notes.path());

        registry.watch_parent_of("note-1", &ignore_key_path(&before));
        registry.watch_parent_of("note-1", &ignore_key_path(&after));

        assert_eq!(
            registry.watched_dirs(),
            vec![ignore_key_path(to.path())],
            "only the folder the file is in now is watched"
        );
        assert_eq!(
            released.lock().unwrap().len(),
            1,
            "the old folder was let go"
        );
        assert_eq!(registry.note_at(&after).as_deref(), Some("note-1"));
        assert_eq!(
            registry.note_at(&before),
            None,
            "the file it no longer edits must not resolve to it"
        );

        registry.unwatch_parent_of("note-1");
        assert!(registry.watched_dirs().is_empty());
    }

    #[test]
    fn a_note_is_open_at_the_path_of_its_file_and_at_no_other() {
        let notes = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let root = ignore_key_path(repo.path());
        let (before, after) = (root.join("note.md"), root.join("archive").join("note.md"));
        fs::write(&before, b"x").unwrap();
        fs::create_dir(root.join("archive")).unwrap();
        let Harness { registry, .. } = registry_with(false, false, notes.path());
        let is_open_at =
            |note_id: &str, path: &Path| registry.while_open_at(note_id, &[path], || true);
        assert!(!is_open_at("note-1", &before), "not open yet");

        registry.watch_parent_of("note-1", &before);
        assert!(is_open_at("note-1", &before));
        assert!(!is_open_at("note-1", &after));
        assert!(!is_open_at("note-2", &before));

        let respelled = root.join("Note.md");
        fs::rename(&before, &respelled).unwrap();
        assert_eq!(
            is_open_at("note-1", &respelled),
            before.exists(),
            "the same file where the old spelling still leads to it"
        );

        fs::remove_file(&respelled).unwrap();
        assert!(
            is_open_at("note-1", &before),
            "a tab is on its path whether or not the file is there"
        );

        registry.watch_parent_of("note-1", &after);
        assert!(!is_open_at("note-1", &before), "it moved on");
        assert!(is_open_at("note-1", &after));

        assert!(
            registry.while_open_at("note-1", &[&before, &after], || true),
            "one of the paths is enough"
        );
        assert!(
            !registry.while_open_at("note-1", &[&after], || false),
            "what was done answers for itself"
        );

        registry.unwatch_parent_of("note-1");
        assert!(
            !registry.while_open_at("note-1", &[&after], || unreachable!()),
            "it closed"
        );
    }

    #[test]
    fn releasing_a_note_that_was_never_watched_does_nothing() {
        let notes = tempdir().unwrap();
        let Harness {
            registry,
            native_released: released,
            ..
        } = registry_with(false, false, notes.path());

        registry.unwatch_parent_of("never-opened");

        assert!(released.lock().unwrap().is_empty());
    }

    #[test]
    fn only_a_file_that_is_an_open_note_is_recognised() {
        // The whole filter on the event stream. Everything else a folder
        // reports — the temp file beside every atomic write, an editor's swap
        // file, a sync client's in-flight copy — stops here.
        let notes = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let file = repo.path().join("one.md");
        let sibling = repo.path().join("one.md.tmp");
        fs::write(&file, b"x").unwrap();
        fs::write(&sibling, b"x").unwrap();

        let Harness { registry, .. } = registry_with(false, false, notes.path());
        registry.watch_parent_of("note-1", &ignore_key_path(&file));

        assert_eq!(registry.note_at(&file).as_deref(), Some("note-1"));
        assert_eq!(registry.note_at(&sibling), None);
        assert_eq!(registry.note_at(&repo.path().join("other.md")), None);
    }

    #[test]
    fn a_file_with_the_same_name_in_another_folder_is_not_the_open_note() {
        let notes = tempdir().unwrap();
        let here = tempdir().unwrap();
        let there = tempdir().unwrap();
        let file = here.path().join("notes.md");
        let namesake = there.path().join("notes.md");
        fs::write(&file, b"x").unwrap();
        fs::write(&namesake, b"x").unwrap();

        let Harness { registry, .. } = registry_with(false, false, notes.path());
        registry.watch_parent_of("note-1", &ignore_key_path(&file));

        assert_eq!(registry.note_at(&namesake), None);
    }

    #[test]
    fn a_batch_that_names_another_file_says_nothing_about_an_open_one() {
        // What the watcher thread does with a delivered batch: every event is
        // answered for the path it names, and a note is reached only through
        // the path it is open at. A window in which one file was rewritten
        // names no other note in the folder, however many have tabs.
        let notes = tempdir().unwrap();
        let open = notes.path().join("open.md");
        let closed = notes.path().join("closed.md");
        fs::write(&open, b"x\n").unwrap();
        fs::write(&closed, b"x\n").unwrap();

        let Harness { registry, .. } = registry_with(false, false, notes.path());
        registry.watch_parent_of("note-1", &ignore_key_path(&open));

        let batch = [
            closed.clone(),
            notes.path().join("closed.md.jotra-test-tmp"),
        ];
        let named: Vec<String> = batch
            .iter()
            .filter_map(|path| registry.note_at(path))
            .collect();
        assert!(
            named.is_empty(),
            "a batch naming only another file reaches no tab, named {named:?}"
        );
        assert_eq!(
            registry.note_at(&open).as_deref(),
            Some("note-1"),
            "the note itself is still reachable at its own path"
        );
    }

    /// Nothing recorded about any tab's file, and only the path itself in the
    /// batch: what the classifier is given when the question is about the
    /// change rather than about where a file went.
    fn nothing_tracked(path: &Path) -> (Vec<PathBuf>, FileTracking) {
        (vec![path.to_path_buf()], FileTracking::untracked())
    }

    /// A record of what the watcher decided, standing in for the state.
    #[derive(Default)]
    struct RecordingFiles {
        identity: Option<FileIdentity>,
        last: Option<jotra_core::notes::guard::DiskState>,
        notes_root: Option<PathBuf>,
        moved: Arc<Mutex<Vec<(PathBuf, PathBuf)>>>,
        removed: Arc<Mutex<Vec<PathBuf>>>,
        returned: Arc<Mutex<Vec<PathBuf>>>,
        changed: Arc<Mutex<Vec<String>>>,
        already_told: Arc<Mutex<bool>>,
        /// What the record answers for a file that is at its path again: the
        /// tab was refusing to save to it, so hearing it is back is news
        /// whatever the file holds.
        was_removed: bool,
        /// What a move is answered with. `None` follows `already_told`, which
        /// is the ordinary shape: the first watcher applies the move and the
        /// second is told the row is already there.
        move_outcome: Option<MoveOutcome>,
    }

    impl NoteFiles for RecordingFiles {
        fn identity_of(&self, _note_id: &str) -> Option<FileIdentity> {
            self.identity.clone()
        }

        fn note_file_moved(&self, _note_id: &str, from: &Path, to: &Path) -> MoveOutcome {
            self.moved
                .lock()
                .unwrap()
                .push((from.to_path_buf(), to.to_path_buf()));
            self.move_outcome
                .clone()
                .unwrap_or(if *self.already_told.lock().unwrap() {
                    MoveOutcome::AlreadyThere
                } else {
                    MoveOutcome::Followed
                })
        }

        fn note_file_removed(&self, _note_id: &str, path: &Path) -> bool {
            self.removed.lock().unwrap().push(path.to_path_buf());
            !*self.already_told.lock().unwrap()
        }

        fn note_file_returned(&self, _note_id: &str, path: &Path) -> bool {
            self.returned.lock().unwrap().push(path.to_path_buf());
            self.was_removed
        }

        fn note_file_changed(&self, note_id: &str) {
            self.changed.lock().unwrap().push(note_id.to_string());
        }

        fn last_disk_state(&self, _note_id: &str) -> Option<jotra_core::notes::guard::DiskState> {
            self.last
        }

        fn is_marked_removed(&self, _note_id: &str) -> bool {
            self.was_removed
        }

        fn notes_root(&self) -> Option<PathBuf> {
            self.notes_root.clone()
        }
    }

    /// What Jotra would have recorded after reading or writing `bytes`.
    fn last_read(bytes: &[u8]) -> jotra_core::notes::guard::DiskState {
        jotra_core::notes::guard::DiskState {
            hash: jotra_core::hash::sha256_bytes(bytes),
            size: bytes.len() as u64,
            mtime: None,
        }
    }

    /// A probe that never answers, which is a volume with no file id on it.
    struct BlindProbe;

    impl jotra_core::notes::identity::IdentityProbe for BlindProbe {
        fn identity_of(&self, _path: &Path) -> Option<FileIdentity> {
            None
        }
    }

    /// A probe that counts what it was asked, which is how the cost of a
    /// verdict is measured rather than assumed.
    #[derive(Default)]
    struct CountingProbe {
        asked: Arc<Mutex<Vec<PathBuf>>>,
    }

    impl jotra_core::notes::identity::IdentityProbe for CountingProbe {
        fn identity_of(&self, path: &Path) -> Option<FileIdentity> {
            self.asked.lock().unwrap().push(path.to_path_buf());
            crate::watcher::identity::read_identity(path)
        }
    }

    fn tracking_with(files: RecordingFiles) -> (FileTracking, Arc<RecordingFiles>) {
        let files = Arc::new(files);
        (
            FileTracking {
                probe: Arc::new(crate::watcher::identity::PlatformIdentity),
                files: files.clone(),
                holds: Default::default(),
                told: Default::default(),
            },
            files,
        )
    }

    #[test]
    fn the_delivery_that_answers_a_removal_says_nothing_else_about_that_note() {
        // The delivery carrying the other half of a rename names the old path
        // as well as the new one, and the old path on its own reads as a file
        // that went. The removal is answered first and the note goes into the
        // per-delivery record, so the tab hears the move and nothing behind
        // it. Deleting that seeding costs one rename a move and a removal
        // contradicting it.
        let notes = tempdir().unwrap();
        let sub = notes.path().join("archive");
        fs::create_dir(&sub).unwrap();
        let before = notes.path().join("note.md");
        // A folder deeper than the listing the vanish delivery reads, so the
        // first delivery genuinely has no answer and the removal waits.
        let after = sub.join("moved-by-finder.md");
        fs::write(&before, b"text worth keeping").unwrap();
        let identity = crate::watcher::identity::read_identity(&before);
        fs::rename(&before, &after).unwrap();

        let Harness { registry, .. } = registry_with(false, false, notes.path());
        registry.watch_parent_of("note-1", &ignore_key_path(&before));

        let (tracking, _files) = tracking_with(RecordingFiles {
            identity,
            notes_root: Some(notes.path().to_path_buf()),
            ..RecordingFiles::default()
        });
        let ignore = make_set();
        let mut seen = LastSeen::new();
        let pending = holding();

        // The delivery the file left in: nothing here can answer it, so it
        // waits and the tab hears nothing.
        let vanish = [DebouncedEvent::new(
            before.clone(),
            notify_debouncer_mini::DebouncedEventKind::Any,
        )];
        let at = Instant::now();
        let first = report_delivery(
            &vanish, &registry, &ignore, &mut seen, &pending, &tracking, at,
        );
        assert!(first.is_empty(), "got {first:?}");

        // The delivery that answers it, naming both halves of the rename.
        let rename = [
            DebouncedEvent::new(
                after.clone(),
                notify_debouncer_mini::DebouncedEventKind::Any,
            ),
            DebouncedEvent::new(
                before.clone(),
                notify_debouncer_mini::DebouncedEventKind::Any,
            ),
        ];
        // Past the sighting record's lifetime on purpose. That record would
        // drop the second look at the old path on its own, and this is the
        // per-delivery rule rather than that one: the two guards are separate
        // and each has to hold without the other.
        let later = at + DEFAULT_SIGHTING_TTL + Duration::from_secs(1);
        let second = report_delivery(
            &rename, &registry, &ignore, &mut seen, &pending, &tracking, later,
        );
        match second.as_slice() {
            [JotraEvent::BufferExternal {
                buffer_id,
                change,
                new_path,
                ..
            }] => {
                assert_eq!(buffer_id, "note-1");
                assert_eq!(change, &ExternalChange::Moved);
                assert_eq!(new_path.as_deref(), after.to_str());
            }
            other => panic!("expected one move and nothing else, got {other:?}"),
        }
    }

    /// A watcher with `note-1` open on `file`, recorded as the file it is now.
    fn open_on(
        notes_root: &Path,
        file: &Path,
        files: RecordingFiles,
    ) -> (OpenFileRegistry, FileTracking, Arc<RecordingFiles>) {
        let Harness { registry, .. } = registry_with(false, false, notes_root);
        registry.watch_parent_of("note-1", &ignore_key_path(file));
        let (tracking, files) = tracking_with(RecordingFiles {
            identity: files
                .identity
                .or_else(|| crate::watcher::identity::read_identity(file)),
            ..files
        });
        (registry, tracking, files)
    }

    /// What one delivery naming `paths` says, and the removals it holds.
    fn delivered(
        registry: &OpenFileRegistry,
        tracking: &FileTracking,
        pending: &RefCell<PendingRemovals>,
        paths: &[&Path],
    ) -> Vec<JotraEvent> {
        let events: Vec<DebouncedEvent> = paths
            .iter()
            .map(|path| DebouncedEvent::new(path.to_path_buf(), DebouncedEventKind::Any))
            .collect();
        report_delivery(
            &events,
            registry,
            &make_set(),
            &mut LastSeen::new(),
            pending,
            tracking,
            Instant::now(),
        )
    }

    /// Each message as the change and the two paths it names.
    fn changes(events: &[JotraEvent]) -> Vec<(&ExternalChange, &str, Option<&str>)> {
        events
            .iter()
            .map(|event| match event {
                JotraEvent::BufferExternal {
                    path,
                    change,
                    new_path,
                    ..
                } => (change, path.as_str(), new_path.as_deref()),
                other => panic!("not an external change: {other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_renamed_folder_is_one_move_for_the_file_open_in_it() {
        // Renaming a folder leaves its files where they were inside it, and the
        // platform names the two folders and none of the files.
        let notes = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let root = ignore_key_path(repo.path());
        let (before, after) = (root.join("Projects"), root.join("Work"));
        fs::create_dir(&before).unwrap();
        let (from, to) = (before.join("plan.md"), after.join("plan.md"));
        fs::write(&from, b"the plan").unwrap();
        let (registry, tracking, files) = open_on(notes.path(), &from, RecordingFiles::default());

        fs::rename(&before, &after).unwrap();
        let told = delivered(&registry, &tracking, &holding(), &[&before, &after]);

        assert_eq!(
            changes(&told),
            [(
                &ExternalChange::Moved,
                from.to_str().unwrap(),
                Some(to.to_str().unwrap())
            )]
        );
        assert_eq!(files.moved.lock().unwrap().as_slice(), &[(from, to)]);
        assert!(files.removed.lock().unwrap().is_empty());
    }

    #[test]
    fn a_rename_that_changes_only_case_is_one_move() {
        let notes = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let root = ignore_key_path(repo.path());
        let (from, to) = (root.join("note.md"), root.join("Note.md"));
        fs::write(&from, b"body").unwrap();
        if !to.exists() {
            return;
        }
        let (registry, tracking, files) = open_on(
            notes.path(),
            &from,
            RecordingFiles {
                last: Some(last_read(b"body")),
                ..RecordingFiles::default()
            },
        );

        fs::rename(&from, &to).unwrap();
        assert_eq!(
            registry.note_at(&to).as_deref(),
            Some("note-1"),
            "the note is open on this file, whatever case it was recorded in"
        );
        let told = delivered(&registry, &tracking, &holding(), &[&from, &to]);

        assert_eq!(
            changes(&told),
            [(
                &ExternalChange::Moved,
                from.to_str().unwrap(),
                Some(to.to_str().unwrap())
            )]
        );
        assert_eq!(files.moved.lock().unwrap().as_slice(), &[(from, to)]);
    }

    #[test]
    fn a_name_of_another_case_is_another_file_where_the_volume_keeps_both() {
        let notes = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let root = ignore_key_path(repo.path());
        let (open, beside) = (root.join("note.md"), root.join("Note.md"));
        fs::write(&open, b"body").unwrap();
        if beside.exists() {
            return;
        }
        fs::write(&beside, b"somebody else's").unwrap();
        let (registry, tracking, _files) = open_on(notes.path(), &open, RecordingFiles::default());

        assert_eq!(registry.note_at(&beside), None);
        assert!(delivered(&registry, &tracking, &holding(), &[&beside]).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_went_with_its_volume_says_nothing_about_its_files() {
        // An ejected disk takes the folder away as a deletion does, and the
        // files are still on it. What is left of the path is on another device
        // than the one the file was recorded on.
        use std::os::unix::fs::MetadataExt;
        let notes = tempdir().unwrap();
        let mount = tempdir().unwrap();
        let root = ignore_key_path(mount.path());
        let folder = root.join("Stick");
        fs::create_dir(&folder).unwrap();
        let file = folder.join("plan.md");
        fs::write(&file, b"the plan").unwrap();
        let here = fs::metadata(&root).unwrap().dev();
        let (registry, tracking, files) = open_on(
            notes.path(),
            &file,
            RecordingFiles {
                identity: Some(FileIdentity::Inode {
                    dev: here.wrapping_add(1),
                    ino: 42,
                    birth_ns: None,
                }),
                ..RecordingFiles::default()
            },
        );

        fs::remove_dir_all(&folder).unwrap();
        let pending = holding();
        assert!(delivered(&registry, &tracking, &pending, &[&folder]).is_empty());

        assert!(pending.borrow().is_empty(), "nothing is waiting to be said");
        assert!(files.removed.lock().unwrap().is_empty());
    }

    #[test]
    fn a_file_known_to_be_gone_is_not_looked_for_each_time_its_folder_changes() {
        let notes = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let folder = ignore_key_path(repo.path()).join("Projects");
        fs::create_dir(&folder).unwrap();
        let file = folder.join("plan.md");
        fs::write(&file, b"the plan").unwrap();
        let (registry, tracking, files) = open_on(
            notes.path(),
            &file,
            RecordingFiles {
                was_removed: true,
                ..RecordingFiles::default()
            },
        );

        fs::remove_file(&file).unwrap();
        let pending = holding();
        assert!(delivered(&registry, &tracking, &pending, &[&folder]).is_empty());

        assert!(pending.borrow().is_empty(), "no save has to wait for it");
        assert!(files.removed.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_closed_to_jotra_says_nothing_about_its_files() {
        use std::os::unix::fs::PermissionsExt;
        let notes = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let folder = ignore_key_path(repo.path()).join("Projects");
        fs::create_dir(&folder).unwrap();
        let file = folder.join("plan.md");
        fs::write(&file, b"the plan").unwrap();
        let (registry, tracking, files) = open_on(notes.path(), &file, RecordingFiles::default());
        let pending = holding();

        fs::set_permissions(&folder, fs::Permissions::from_mode(0o000)).unwrap();
        let told = delivered(&registry, &tracking, &pending, &[&folder]);
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();

        assert!(told.is_empty(), "got {told:?}");
        assert!(pending.borrow().is_empty(), "nothing is waiting to be said");
        assert!(files.removed.lock().unwrap().is_empty());
    }

    /// Delivers the deletion of `file` and answers with the removal held for
    /// it, which a save waits on through `tracking`.
    #[cfg(unix)]
    fn held_deletion(
        registry: &OpenFileRegistry,
        tracking: &FileTracking,
        file: &Path,
    ) -> RefCell<PendingRemovals> {
        let pending = RefCell::new(PendingRemovals::publishing_to(
            hold_window(DEBOUNCE_WINDOW),
            tracking.holds.clone(),
        ));
        assert!(delivered(registry, tracking, &pending, &[file]).is_empty());
        assert!(tracking.holds.holds("note-1"), "the removal is held");
        pending
    }

    #[cfg(unix)]
    #[test]
    fn a_removal_is_not_announced_for_a_path_that_cannot_be_looked_at() {
        use std::os::unix::fs::PermissionsExt;
        let notes = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let folder = ignore_key_path(repo.path()).join("Projects");
        fs::create_dir(&folder).unwrap();
        let file = folder.join("plan.md");
        fs::write(&file, b"the plan").unwrap();
        let (registry, tracking, files) = open_on(notes.path(), &file, RecordingFiles::default());
        fs::remove_file(&file).unwrap();
        let pending = held_deletion(&registry, &tracking, &file);

        fs::set_permissions(&folder, fs::Permissions::from_mode(0o000)).unwrap();
        let is_closed = fs::read_dir(&folder).is_err();
        let told = announced_after_the_wait(&pending, &tracking);
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        // No folder is closed to root.
        if !is_closed {
            return;
        }

        assert!(told.is_empty(), "got {told:?}");
        assert!(files.removed.lock().unwrap().is_empty());
        assert!(pending.borrow().is_empty());
        assert!(!tracking.holds.holds("note-1"), "no save waits for it");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_named_as_its_volume_goes_is_not_called_deleted() {
        // Looking at a share that dropped finds an empty folder, which names
        // each file in it as gone.
        use std::os::unix::fs::MetadataExt;
        let notes = tempdir().unwrap();
        let mount = tempdir().unwrap();
        let root = ignore_key_path(mount.path());
        let folder = root.join("Share");
        fs::create_dir(&folder).unwrap();
        let file = folder.join("plan.md");
        fs::write(&file, b"the plan").unwrap();
        let here = fs::metadata(&root).unwrap().dev();
        let (registry, tracking, files) = open_on(
            notes.path(),
            &file,
            RecordingFiles {
                identity: Some(FileIdentity::Inode {
                    dev: here.wrapping_add(1),
                    ino: 42,
                    birth_ns: None,
                }),
                ..RecordingFiles::default()
            },
        );

        fs::remove_dir_all(&folder).unwrap();
        let pending = held_deletion(&registry, &tracking, &file);
        let told = announced_after_the_wait(&pending, &tracking);

        assert!(told.is_empty(), "got {told:?}");
        assert!(files.removed.lock().unwrap().is_empty());
        assert!(!tracking.holds.holds("note-1"), "no save waits for it");
    }

    #[test]
    fn a_file_put_back_as_the_tab_read_it_is_told_once() {
        let notes = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let file = ignore_key_path(repo.path()).join("plan.md");
        fs::write(&file, b"another branch").unwrap();
        let (registry, tracking, files) = open_on(
            notes.path(),
            &file,
            RecordingFiles {
                last: Some(last_read(b"as read")),
                ..RecordingFiles::default()
            },
        );
        let name = file.to_str().unwrap();

        let changed = delivered(&registry, &tracking, &holding(), &[&file]);
        assert_eq!(changes(&changed), [(&ExternalChange::Modified, name, None)]);

        fs::write(&file, b"as read").unwrap();
        let back = delivered(&registry, &tracking, &holding(), &[&file]);
        assert_eq!(
            changes(&back),
            [(&ExternalChange::Moved, name, Some(name))],
            "the file is where it was, holding what the tab read"
        );
        assert!(delivered(&registry, &tracking, &holding(), &[&file]).is_empty());

        assert!(files.moved.lock().unwrap().is_empty(), "no row moved");
        assert_eq!(
            files.changed.lock().unwrap().len(),
            1,
            "bytes the tab read are no change, so nothing granted to them lapses again"
        );
    }

    #[test]
    fn a_file_back_from_the_trash_as_the_tab_read_it_is_told_once() {
        let notes = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let file = ignore_key_path(repo.path()).join("plan.md");
        fs::write(&file, b"as read").unwrap();
        let record = |was_removed| RecordingFiles {
            last: Some(last_read(b"as read")),
            was_removed,
            ..RecordingFiles::default()
        };
        let (registry, tracking, _files) = open_on(notes.path(), &file, record(true));

        let back = delivered(&registry, &tracking, &holding(), &[&file]);
        assert_eq!(
            changes(&back),
            [(&ExternalChange::Modified, file.to_str().unwrap(), None)]
        );

        let tracking = FileTracking {
            files: Arc::new(record(false)),
            ..tracking
        };
        assert!(delivered(&registry, &tracking, &holding(), &[&file]).is_empty());
    }

    #[test]
    fn a_move_the_record_could_not_apply_is_told_as_a_removal() {
        // The row could not follow the file: a poisoned lock, a row that would
        // not read, a rename the store refused. The file is somewhere the tab
        // does not name, and saying nothing leaves the next save writing to a
        // path its file left. What is true either way is that the path is
        // empty, so that is what the tab hears.
        let dir = tempdir().unwrap();
        let from = dir.path().join("before.md");
        let to = dir.path().join("after.md");
        fs::write(&from, b"body").unwrap();
        let identity = crate::watcher::identity::read_identity(&from);
        fs::rename(&from, &to).unwrap();

        let (tracking, files) = tracking_with(RecordingFiles {
            identity,
            move_outcome: Some(MoveOutcome::Failed),
            ..RecordingFiles::default()
        });
        let batch = vec![from.clone(), to.clone()];
        let event = open_note_vanished(
            "note-1",
            &from,
            &VanishedContext {
                hold: &holding(),
                batch: &batch,
                tracking: &tracking,
            },
        );

        match event {
            Some(JotraEvent::BufferExternal { change, .. }) => {
                assert_eq!(change, ExternalChange::Removed)
            }
            other => panic!("expected a removal, got {other:?}"),
        }
        assert_eq!(files.removed.lock().unwrap().as_slice(), &[from]);
    }

    #[test]
    fn a_move_the_tab_is_already_on_is_told_nothing() {
        // The second watcher to see one move. The row is where it belongs and
        // the tab heard the first watcher, so this costs no message and does
        // not mark the note off a file that is there.
        let dir = tempdir().unwrap();
        let from = dir.path().join("before.md");
        let to = dir.path().join("after.md");
        fs::write(&from, b"body").unwrap();
        let identity = crate::watcher::identity::read_identity(&from);
        fs::rename(&from, &to).unwrap();

        let (tracking, files) = tracking_with(RecordingFiles {
            identity,
            move_outcome: Some(MoveOutcome::AlreadyThere),
            ..RecordingFiles::default()
        });
        let batch = vec![from.clone(), to.clone()];
        let event = open_note_vanished(
            "note-1",
            &from,
            &VanishedContext {
                hold: &holding(),
                batch: &batch,
                tracking: &tracking,
            },
        );

        assert!(event.is_none(), "got {event:?}");
        assert!(files.removed.lock().unwrap().is_empty());
    }

    #[test]
    fn a_held_move_the_record_could_not_apply_is_told_as_a_removal() {
        // The same rule one delivery later, where the hold is answered rather
        // than the vanish. `resolve` has already forgotten the hold by then,
        // so a failure here has no second wait to fall back on and the removal
        // is announced in its place.
        let dir = tempdir().unwrap();
        let sub = dir.path().join("archive");
        fs::create_dir(&sub).unwrap();
        let before = dir.path().join("note.md");
        let after = sub.join("moved-by-finder.md");
        fs::write(&before, b"text worth keeping").unwrap();
        let identity = crate::watcher::identity::read_identity(&before);
        fs::rename(&before, &after).unwrap();

        let (tracking, files) = tracking_with(RecordingFiles {
            identity,
            notes_root: Some(dir.path().to_path_buf()),
            move_outcome: Some(MoveOutcome::Failed),
            ..RecordingFiles::default()
        });
        let pending = holding();
        assert!(open_note_vanished(
            "note-1",
            &before,
            &VanishedContext {
                hold: &pending,
                batch: std::slice::from_ref(&before),
                tracking: &tracking,
            },
        )
        .is_none());

        let answers = answer_held_removals(
            &pending,
            std::slice::from_ref(&after),
            &tracking,
            &make_set(),
            Instant::now(),
        );
        match answers.as_slice() {
            [(note_id, JotraEvent::BufferExternal { change, .. })] => {
                assert_eq!(note_id, "note-1");
                assert_eq!(change, &ExternalChange::Removed);
            }
            other => panic!("expected one removal, got {other:?}"),
        }
        assert_eq!(files.removed.lock().unwrap().as_slice(), &[before]);
        assert!(
            pending.borrow().is_empty(),
            "the hold was answered, so nothing may expire behind it"
        );
    }

    #[test]
    fn a_file_found_at_another_path_in_the_batch_is_a_move() {
        let dir = tempdir().unwrap();
        let from = dir.path().join("before.md");
        let to = dir.path().join("after.md");
        fs::write(&from, b"body").unwrap();
        let identity = crate::watcher::identity::read_identity(&from);
        fs::rename(&from, &to).unwrap();

        let (tracking, files) = tracking_with(RecordingFiles {
            identity,
            ..RecordingFiles::default()
        });
        let batch = vec![from.clone(), to.clone()];
        let event = open_note_vanished(
            "note-1",
            &from,
            &VanishedContext {
                hold: &holding(),
                batch: &batch,
                tracking: &tracking,
            },
        );

        match event {
            Some(JotraEvent::BufferExternal {
                buffer_id,
                path,
                change,
                new_path,
                disk_hash,
                ..
            }) => {
                assert_eq!(buffer_id, "note-1");
                assert_eq!(path, from.to_string_lossy());
                assert_eq!(change, ExternalChange::Moved);
                assert_eq!(new_path.as_deref(), Some(to.to_string_lossy().as_ref()));
                assert_eq!(
                    disk_hash,
                    Some(jotra_core::hash::comparison_digest_hex(b"body")),
                    "a move changes no bytes, so the digest is the one the tab already holds"
                );
            }
            other => panic!("expected a move, got {other:?}"),
        }
        assert_eq!(
            files.moved.lock().unwrap().as_slice(),
            &[(from, to)],
            "the row has to move before the tab is told, or the next save writes to the old path"
        );
        assert!(files.removed.lock().unwrap().is_empty());
    }

    #[test]
    fn a_file_found_nowhere_is_a_removal_even_in_a_folder_full_of_notes() {
        let dir = tempdir().unwrap();
        let gone = dir.path().join("gone.md");
        fs::write(&gone, b"body").unwrap();
        // The other notes are written while the file is still there, so no
        // filesystem can hand one of them the inode number this one is using.
        // Which files a folder holds is the question; who allocates inodes is
        // not (the rule itself is covered in `identity`).
        for name in ["other.md", "third.md"] {
            fs::write(dir.path().join(name), b"still here").unwrap();
        }
        let identity = crate::watcher::identity::read_identity(&gone);
        fs::remove_file(&gone).unwrap();

        let (tracking, files) = tracking_with(RecordingFiles {
            identity,
            ..RecordingFiles::default()
        });
        let batch = vec![gone.clone()];
        let pending = holding();
        let event = open_note_vanished(
            "note-1",
            &gone,
            &VanishedContext {
                hold: &pending,
                batch: &batch,
                tracking: &tracking,
            },
        );

        assert!(event.is_none(), "a removal waits before it is announced");
        assert!(pending.borrow().is_holding("note-1"));
        assert!(
            files.removed.lock().unwrap().is_empty(),
            "the tab is not marked off its file while the removal is waiting"
        );

        let announced = announced_after_the_wait(&pending, &tracking);
        match announced.as_slice() {
            [JotraEvent::BufferExternal { change, .. }] => {
                assert_eq!(change, &ExternalChange::Removed);
            }
            other => panic!("expected a removal, got {other:?}"),
        }
        assert_eq!(files.removed.lock().unwrap().as_slice(), &[gone]);
        assert!(files.moved.lock().unwrap().is_empty());
    }

    #[test]
    fn a_rename_whose_halves_land_in_different_deliveries_is_still_a_move() {
        // What the watcher thread sees when a rename straddles a debounce
        // deadline: one delivery saying the path is empty, and the file
        // itself in the next. Answering the first on its own took the tab off
        // a file sitting one folder away.
        let dir = tempdir().unwrap();
        let sub = dir.path().join("archive");
        fs::create_dir(&sub).unwrap();
        let before = dir.path().join("note.md");
        let after = sub.join("moved-by-finder.md");
        fs::write(&before, b"text worth keeping").unwrap();
        let identity = crate::watcher::identity::read_identity(&before);
        fs::rename(&before, &after).unwrap();

        let (tracking, files) = tracking_with(RecordingFiles {
            identity,
            notes_root: Some(dir.path().to_path_buf()),
            ..RecordingFiles::default()
        });
        let pending = holding();
        let first = open_note_vanished(
            "note-1",
            &before,
            &VanishedContext {
                hold: &pending,
                batch: std::slice::from_ref(&before),
                tracking: &tracking,
            },
        );
        assert!(first.is_none(), "nothing in that delivery could answer it");
        assert!(files.removed.lock().unwrap().is_empty());

        let second = vec![after.clone()];
        let answers =
            answer_held_removals(&pending, &second, &tracking, &make_set(), Instant::now());
        match answers.as_slice() {
            [(
                note_id,
                JotraEvent::BufferExternal {
                    change, new_path, ..
                },
            )] => {
                assert_eq!(note_id, "note-1");
                assert_eq!(change, &ExternalChange::Moved);
                assert_eq!(new_path.as_deref(), after.to_str());
            }
            other => panic!("expected one move, got {other:?}"),
        }
        assert_eq!(
            files.moved.lock().unwrap().as_slice(),
            &[(before, after)],
            "and the row is moved before the tab hears about it"
        );
        assert!(files.removed.lock().unwrap().is_empty());
    }

    #[test]
    fn a_file_back_at_its_own_path_is_never_announced_as_a_deletion() {
        // A file that left its path and came back to it never went anywhere,
        // and the delivery that put it back carries its own event for the tab.
        // The removal waiting behind it stops waiting rather than following it
        // with a deletion.
        let dir = tempdir().unwrap();
        let path = dir.path().join("note.md");
        // Deeper than the listing the vanish delivery reads, so the first
        // delivery genuinely has no answer and the removal waits.
        let away = dir.path().join("away");
        fs::create_dir(&away).unwrap();
        let parked = away.join("parked.md");
        fs::write(&path, b"as jotra left it").unwrap();
        let identity = crate::watcher::identity::read_identity(&path);
        // A rename keeps the inode, so what comes back is the file on record.
        fs::rename(&path, &parked).unwrap();

        let (tracking, files) = tracking_with(RecordingFiles {
            identity,
            last: Some(last_read(b"as jotra left it")),
            notes_root: Some(dir.path().to_path_buf()),
            ..RecordingFiles::default()
        });
        let pending = holding();
        assert!(open_note_vanished(
            "note-1",
            &path,
            &VanishedContext {
                hold: &pending,
                batch: std::slice::from_ref(&path),
                tracking: &tracking,
            },
        )
        .is_none());

        fs::rename(&parked, &path).unwrap();
        let answers = answer_held_removals(
            &pending,
            std::slice::from_ref(&path),
            &tracking,
            &make_set(),
            Instant::now() + hold_window(DEBOUNCE_WINDOW),
        );
        assert!(answers.is_empty(), "saw {answers:?}");
        assert!(pending.borrow().is_empty());
        assert!(files.removed.lock().unwrap().is_empty());
        assert!(files.moved.lock().unwrap().is_empty());
    }

    #[test]
    fn another_file_at_the_path_when_the_wait_ends_is_a_change_and_no_deletion() {
        // The file was deleted and written again before the removal was
        // settled: another program's rewrite, or a file put back from a copy.
        // The tab is on a path with a file at it, so it hears what that file
        // holds and its saves go on.
        let dir = tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, b"as jotra left it").unwrap();
        let retired = crate::watcher::identity::read_identity(&path);
        fs::remove_file(&path).unwrap();

        let (tracking, files) = tracking_with(RecordingFiles {
            identity: retired,
            last: Some(last_read(b"as jotra left it")),
            notes_root: Some(dir.path().to_path_buf()),
            ..RecordingFiles::default()
        });
        let pending = holding();
        assert!(open_note_vanished(
            "note-1",
            &path,
            &VanishedContext {
                hold: &pending,
                batch: std::slice::from_ref(&path),
                tracking: &tracking,
            },
        )
        .is_none());

        fs::write(&path, b"somebody else's file").unwrap();
        let told = announced_after_the_wait(&pending, &tracking);

        assert_eq!(
            changes(&told),
            [(&ExternalChange::Modified, path.to_str().unwrap(), None)]
        );
        assert!(files.removed.lock().unwrap().is_empty());
        assert!(files.moved.lock().unwrap().is_empty());
        assert_eq!(
            files.returned.lock().unwrap().last(),
            Some(&path),
            "the file that is there now is the one the tab is on"
        );
        assert_eq!(
            fs::read(&path).unwrap(),
            b"somebody else's file",
            "the file that is there now was written over"
        );
    }

    #[test]
    fn a_file_found_where_it_went_is_followed_past_another_one_at_its_path() {
        // One delivery names both: the tab's own file under its new name, and
        // the file another program put where it was.
        let dir = tempdir().unwrap();
        let archive = dir.path().join("archive");
        fs::create_dir(&archive).unwrap();
        let (path, moved_to) = (dir.path().join("note.md"), archive.join("note.md"));
        fs::write(&path, b"as jotra left it").unwrap();
        let identity = crate::watcher::identity::read_identity(&path);
        fs::rename(&path, &moved_to).unwrap();
        let (tracking, files) = tracking_with(RecordingFiles {
            identity,
            last: Some(last_read(b"as jotra left it")),
            ..RecordingFiles::default()
        });
        let pending = holding();
        assert!(open_note_vanished(
            "note-1",
            &path,
            &VanishedContext {
                hold: &pending,
                batch: std::slice::from_ref(&path),
                tracking: &tracking,
            },
        )
        .is_none());

        fs::write(&path, b"somebody else's file").unwrap();
        let answers = answer_held_removals(
            &pending,
            &[path.clone(), moved_to.clone()],
            &tracking,
            &make_set(),
            Instant::now(),
        );

        let told: Vec<JotraEvent> = answers.into_iter().map(|(_, event)| event).collect();
        assert_eq!(
            changes(&told),
            [(
                &ExternalChange::Moved,
                path.to_str().unwrap(),
                moved_to.to_str()
            )]
        );
        assert!(files.removed.lock().unwrap().is_empty());
        assert!(pending.borrow().is_empty());
    }

    #[test]
    fn a_file_renamed_in_its_own_folder_is_found_without_the_batch() {
        // The halves of a rename can land in different windows, so the folder
        // the file left is looked at as well as the batch.
        let dir = tempdir().unwrap();
        let from = dir.path().join("before.md");
        let to = dir.path().join("after.md");
        fs::write(&from, b"body").unwrap();
        let identity = crate::watcher::identity::read_identity(&from);
        fs::rename(&from, &to).unwrap();

        let (tracking, files) = tracking_with(RecordingFiles {
            identity,
            ..RecordingFiles::default()
        });
        let event = open_note_vanished(
            "note-1",
            &from,
            &VanishedContext {
                hold: &holding(),
                batch: &[],
                tracking: &tracking,
            },
        );

        match event {
            Some(JotraEvent::BufferExternal {
                change, new_path, ..
            }) => {
                assert_eq!(change, ExternalChange::Moved);
                assert_eq!(new_path.as_deref(), Some(to.to_string_lossy().as_ref()));
            }
            other => panic!("expected a move, got {other:?}"),
        }
        assert!(
            files.changed.lock().unwrap().is_empty(),
            "a move changes no bytes, so nothing granted to them goes"
        );
    }

    #[test]
    fn an_identity_the_volume_will_not_give_degrades_to_a_modification() {
        // Selection, not correctness: what is asserted is that the fallback
        // was taken and the verdict stopped claiming anything, which is what
        // spec W4 asks for on a volume with no file id.
        let dir = tempdir().unwrap();
        let gone = dir.path().join("gone.md");

        let (tracking, files) = tracking_with(RecordingFiles {
            identity: Some(FileIdentity::Fallback {
                path: gone.to_string_lossy().into_owned(),
                size: 4,
                mtime_ms: None,
                birth_ns: None,
            }),
            ..RecordingFiles::default()
        });
        let tracking = FileTracking {
            probe: Arc::new(BlindProbe),
            files: tracking.files.clone(),
            holds: Default::default(),
            told: Default::default(),
        };
        let event = open_note_vanished(
            "note-1",
            &gone,
            &VanishedContext {
                hold: &holding(),
                batch: &[],
                tracking: &tracking,
            },
        );

        match event {
            Some(JotraEvent::BufferExternal {
                change, disk_hash, ..
            }) => {
                assert_eq!(change, ExternalChange::Modified);
                assert_eq!(disk_hash, None, "there is nothing at the path to hash");
            }
            other => panic!("expected a modification, got {other:?}"),
        }
        assert!(
            files.removed.lock().unwrap().is_empty(),
            "a tab must not stop writing on a verdict nothing could establish"
        );
        assert!(files.moved.lock().unwrap().is_empty());
        assert_eq!(
            files.changed.lock().unwrap().as_slice(),
            &["note-1".to_string()],
            "a modification the tab is told of reaches the record first"
        );
    }

    #[test]
    fn a_verdict_that_is_already_settled_reads_no_files() {
        // On the volumes that give a fallback there is no id to read, so a
        // probe describes the file instead — which means reading all of it.
        // Probing a folder for a verdict that cannot change is one deletion
        // costing a read of every note beside it, over a network share.
        let dir = tempdir().unwrap();
        let gone = dir.path().join("gone.md");
        for name in ["one.md", "two.md", "three.md"] {
            fs::write(dir.path().join(name), b"body").unwrap();
        }

        let asked: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let (tracking, _files) = tracking_with(RecordingFiles {
            identity: Some(FileIdentity::Fallback {
                path: gone.to_string_lossy().into_owned(),
                size: 4,
                mtime_ms: None,
                birth_ns: None,
            }),
            ..RecordingFiles::default()
        });
        let tracking = FileTracking {
            probe: Arc::new(CountingProbe {
                asked: asked.clone(),
            }),
            files: tracking.files.clone(),
            holds: Default::default(),
            told: Default::default(),
        };
        let event = open_note_vanished(
            "note-1",
            &gone,
            &VanishedContext {
                hold: &holding(),
                batch: &[dir.path().join("one.md")],
                tracking: &tracking,
            },
        );

        assert!(
            asked.lock().unwrap().is_empty(),
            "a settled verdict asked the filesystem anyway: {:?}",
            asked.lock().unwrap()
        );
        assert!(
            matches!(
                event,
                Some(JotraEvent::BufferExternal {
                    change: ExternalChange::Modified,
                    ..
                })
            ),
            "got {event:?}"
        );
    }

    #[test]
    fn a_note_with_nothing_recorded_about_its_file_is_told_it_is_gone() {
        let dir = tempdir().unwrap();
        let gone = dir.path().join("gone.md");

        let (tracking, files) = tracking_with(RecordingFiles::default());
        let event = open_note_vanished(
            "note-1",
            &gone,
            &VanishedContext {
                hold: &holding(),
                batch: &[],
                tracking: &tracking,
            },
        );

        assert!(matches!(
            event,
            Some(JotraEvent::BufferExternal {
                change: ExternalChange::Removed,
                ..
            })
        ));
        assert_eq!(files.removed.lock().unwrap().len(), 1);
    }

    #[test]
    fn news_a_tab_already_has_is_not_sent_twice() {
        // One file leaving one folder can be seen by both watchers. The record
        // is what makes the second one silent.
        let dir = tempdir().unwrap();
        let gone = dir.path().join("gone.md");

        let (tracking, files) = tracking_with(RecordingFiles {
            already_told: Arc::new(Mutex::new(true)),
            ..RecordingFiles::default()
        });
        assert!(open_note_vanished(
            "note-1",
            &gone,
            &VanishedContext {
                hold: &holding(),
                batch: &[],
                tracking: &tracking,
            },
        )
        .is_none());
        assert_eq!(files.removed.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_file_that_is_there_again_tells_the_record_before_the_tab() {
        let dir = tempdir().unwrap();
        let back = dir.path().join("back.md");
        fs::write(&back, b"body").unwrap();

        let (tracking, files) = tracking_with(RecordingFiles::default());
        let batch = vec![back.clone()];
        let event = classify_open_file_event(
            &back,
            "note-1",
            &make_set(),
            DEFAULT_IGNORE_TTL,
            Instant::now(),
            &VanishedContext {
                hold: &holding(),
                batch: &batch,
                tracking: &tracking,
            },
        );

        assert!(matches!(
            event,
            Some(JotraEvent::BufferExternal {
                change: ExternalChange::Modified,
                ..
            })
        ));
        assert_eq!(
            files.returned.lock().unwrap().as_slice(),
            &[back],
            "a file that came back has to clear the mark, or the tab keeps refusing to write"
        );
    }

    /// The event `path`'s file becomes for a tab that last read `loaded` from
    /// it, with the removal mark the record would answer.
    fn modification_for(
        path: &Path,
        loaded: &[u8],
        was_removed: bool,
    ) -> (Option<JotraEvent>, Arc<RecordingFiles>) {
        let (tracking, files) = tracking_with(RecordingFiles {
            last: Some(last_read(loaded)),
            was_removed,
            ..RecordingFiles::default()
        });
        let batch = vec![path.to_path_buf()];
        let event = classify_open_file_event(
            path,
            "note-1",
            &make_set(),
            DEFAULT_IGNORE_TTL,
            Instant::now(),
            &VanishedContext {
                hold: &holding(),
                batch: &batch,
                tracking: &tracking,
            },
        );
        (event, files)
    }

    #[test]
    fn a_report_carrying_the_bytes_the_tab_loaded_is_not_news() {
        // The write that seeded a file can be delivered after Jotra opened and
        // read it: FSEvents coalesces and delivers on its own schedule, and on
        // a loaded machine the seed lands behind the open. Handing it to the
        // tab shows the user an external-change notice for the bytes they are
        // looking at.
        let dir = tempdir().unwrap();
        let path = dir.path().join("seeded.md");
        fs::write(&path, b"as another program left it").unwrap();

        let (event, files) = modification_for(&path, b"as another program left it", false);

        assert!(event.is_none(), "saw {event:?}");
        assert_eq!(
            files.returned.lock().unwrap().as_slice(),
            &[path],
            "the id is re-read whether or not the tab is told, or the next rename reads as a deletion"
        );
        assert!(
            files.changed.lock().unwrap().is_empty(),
            "bytes the tab already read are no change, so nothing granted to them lapses"
        );
    }

    #[test]
    fn a_report_carrying_bytes_the_tab_has_not_read_is_news() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("edited.md");
        fs::write(&path, b"somebody else wrote this").unwrap();

        let (event, files) = modification_for(&path, b"what the tab loaded", false);

        assert!(matches!(
            event,
            Some(JotraEvent::BufferExternal {
                change: ExternalChange::Modified,
                ..
            })
        ));
        assert_eq!(
            files.changed.lock().unwrap().as_slice(),
            &["note-1".to_string()],
            "the record hears of the change before the tab does"
        );
    }

    #[test]
    fn a_file_back_from_the_trash_is_news_holding_the_same_bytes() {
        // The tab is refusing to save while the file is marked gone, so being
        // at its path again is the news, not the bytes.
        let dir = tempdir().unwrap();
        let path = dir.path().join("restored.md");
        fs::write(&path, b"body").unwrap();

        let (event, _files) = modification_for(&path, b"body", true);

        assert!(matches!(
            event,
            Some(JotraEvent::BufferExternal {
                change: ExternalChange::Modified,
                ..
            })
        ));
    }

    #[test]
    fn the_notes_folder_route_swallows_the_same_report() {
        // A file inside the notes folder reaches its tab through the notes
        // watcher instead, and one route staying quiet is no use if the other
        // one talks.
        let dir = tempdir().unwrap();
        let path = dir.path().join("seeded.md");
        fs::write(&path, b"as another program left it").unwrap();

        let (tracking, _files) = tracking_with(RecordingFiles {
            last: Some(last_read(b"as another program left it")),
            ..RecordingFiles::default()
        });
        let batch = vec![path.clone()];
        let event = open_note_change(
            "note-1",
            &path,
            false,
            &VanishedContext {
                hold: &holding(),
                batch: &batch,
                tracking: &tracking,
            },
        );

        assert!(event.is_none(), "saw {event:?}");
    }

    #[test]
    fn a_files_own_path_is_never_a_candidate_for_where_it_went() {
        let dir = tempdir().unwrap();
        let gone = dir.path().join("gone.md");
        let other = dir.path().join("other.md");
        fs::write(&other, b"x").unwrap();

        let candidates = candidates_for(&gone, &[gone.clone(), other.clone()], None);
        assert!(!candidates.all().any(|c| c == &gone));
        assert!(candidates.all().any(|c| c == &other));
        assert_eq!(
            candidates.all().filter(|c| *c == &other).count(),
            1,
            "the batch and the folder listing both name it; it is one candidate"
        );
    }

    /// What `open_note_vanished` decided, as the change and the path it named.
    fn verdict_of(event: &Option<JotraEvent>) -> Option<(&ExternalChange, Option<&str>)> {
        match event {
            Some(JotraEvent::BufferExternal {
                change, new_path, ..
            }) => Some((change, new_path.as_deref())),
            _ => None,
        }
    }

    #[test]
    fn a_deletion_beside_an_unrelated_creation_is_still_a_deletion() {
        // The shape a batch takes when someone deletes one note and creates
        // another, which is also what a branch checkout does. Being in one
        // window is not evidence that the two are one file, whatever the new
        // file holds: pairing them on it would put the tab on a file it has
        // never read and let the next save write over it.
        let dir = tempdir().unwrap();
        let gone = dir.path().join("gone.md");
        let unrelated = dir.path().join("unrelated.md");
        fs::write(&gone, b"text worth keeping").unwrap();
        // Written before the deletion, so the unrelated note cannot inherit
        // the deleted file's inode number on a filesystem that reuses them.
        fs::write(&unrelated, b"somebody else's note").unwrap();
        let retired = crate::watcher::identity::read_identity(&gone);
        fs::remove_file(&gone).unwrap();

        let (tracking, _files) = tracking_with(RecordingFiles {
            identity: retired,
            ..RecordingFiles::default()
        });
        let batch = vec![gone.clone(), unrelated];
        let pending = holding();
        let event = open_note_vanished(
            "note-1",
            &gone,
            &VanishedContext {
                hold: &pending,
                batch: &batch,
                tracking: &tracking,
            },
        );

        assert!(event.is_none(), "a removal waits before it is announced");
        assert_eq!(
            verdict_of(&announced_after_the_wait(&pending, &tracking).pop()),
            Some((&ExternalChange::Removed, None))
        );
    }

    #[test]
    fn a_note_replaced_by_a_folder_of_the_same_name_reads_as_a_file_that_went() {
        // A path holding a directory holds no note. Dropping the event left
        // the tab carrying a dead id and saving into a raw `Is a directory`
        // rather than saying the file is gone.
        let dir = tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, b"body").unwrap();
        let retired = crate::watcher::identity::read_identity(&path);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();

        let (tracking, _files) = tracking_with(RecordingFiles {
            identity: retired,
            ..RecordingFiles::default()
        });
        let batch = vec![path.clone()];
        let pending = holding();
        let event = classify_open_file_event(
            &path,
            "note-1",
            &crate::watcher::handler::create_ignore_set(),
            DEFAULT_IGNORE_TTL,
            Instant::now(),
            &VanishedContext {
                hold: &pending,
                batch: &batch,
                tracking: &tracking,
            },
        );

        assert!(event.is_none(), "a removal waits before it is announced");
        assert_eq!(
            verdict_of(&announced_after_the_wait(&pending, &tracking).pop()),
            Some((&ExternalChange::Removed, None)),
            "a folder standing where the file was is not the file coming back"
        );
    }

    #[test]
    fn candidates_come_in_a_fixed_order_rather_than_the_filesystems() {
        // A hard link is one file with two names, so the order decides which
        // name a tab lands on. Leaving it to `read_dir` leaves it to the
        // filesystem, and two machines holding the same folder could answer
        // differently.
        let notes = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let gone = notes.path().join("gone.md");
        let batch = vec![
            notes.path().join("second.md"),
            outside.path().join("elsewhere.md"),
            notes.path().join("first.md"),
        ];

        let candidates = candidates_for(&gone, &batch, Some(notes.path()));

        assert_eq!(
            candidates.batch,
            vec![
                notes.path().join("first.md"),
                notes.path().join("second.md"),
                outside.path().join("elsewhere.md"),
            ]
        );
    }

    #[test]
    fn the_events_one_write_raises_on_linux_tell_the_tab_once() {
        // Classifying an event opens the file, and on Linux opening a file
        // inside a watched folder raises another event for it. Delivered one
        // per batch, that told the tab the same thing eleven times over.
        let dir = tempdir().unwrap();
        let file = dir.path().join("shared.md");
        fs::write(&file, b"rewritten by another program\n").unwrap();

        let ignore = make_set();
        let now = Instant::now();
        let batch = vec![file.clone()];
        let tracking = FileTracking::untracked();
        let vanished = VanishedContext {
            hold: &holding(),
            batch: &batch,
            tracking: &tracking,
        };
        let ungated = (0..11)
            .filter(|_| {
                classify_open_file_event(
                    &file,
                    "note-1",
                    &make_set(),
                    DEFAULT_IGNORE_TTL,
                    now,
                    &vanished,
                )
                .is_some()
            })
            .count();
        assert_eq!(
            ungated, 11,
            "the burst is what classification alone reports"
        );

        let mut seen = LastSeen::new();
        let told: Vec<JotraEvent> = (0..11)
            .filter_map(|_| {
                report_open_file_event(
                    &file,
                    "note-1",
                    &ignore,
                    &mut seen,
                    DEFAULT_IGNORE_TTL,
                    now,
                    &vanished,
                )
            })
            .collect();

        assert_eq!(told.len(), 1, "the tab must be told once, saw {told:?}");
    }

    #[test]
    fn a_second_write_reaches_the_tab_however_recently_the_first_did() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("shared.md");
        fs::write(&file, b"first\n").unwrap();

        let ignore = make_set();
        let mut seen = LastSeen::new();
        let now = Instant::now();
        let batch = vec![file.clone()];
        let tracking = FileTracking::untracked();
        let vanished = VanishedContext {
            hold: &holding(),
            batch: &batch,
            tracking: &tracking,
        };
        assert!(report_open_file_event(
            &file,
            "note-1",
            &ignore,
            &mut seen,
            DEFAULT_IGNORE_TTL,
            now,
            &vanished
        )
        .is_some());
        assert!(report_open_file_event(
            &file,
            "note-1",
            &ignore,
            &mut seen,
            DEFAULT_IGNORE_TTL,
            now,
            &vanished
        )
        .is_none());

        fs::write(&file, b"second, and longer\n").unwrap();
        assert!(
            report_open_file_event(
                &file,
                "note-1",
                &ignore,
                &mut seen,
                DEFAULT_IGNORE_TTL,
                now,
                &vanished
            )
            .is_some(),
            "a file written again must reach its tab"
        );
    }

    /// What Jotra would have recorded for `file` as it stands: its size and
    /// modification time, and a digest the size-and-time check never needs.
    fn recorded_as_it_stands(file: &Path) -> jotra_core::notes::guard::DiskState {
        let metadata = fs::metadata(file).unwrap();
        jotra_core::notes::guard::DiskState {
            hash: jotra_core::hash::sha256_bytes(b"not read"),
            size: metadata.len(),
            mtime: metadata.modified().ok(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_matching_its_recorded_size_and_time_is_not_read() {
        // Unreadable, so a read would fail and the change would surface: the
        // silence is the size-and-time check answering first (TS-11).
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let file = dir.path().join("server.log");
        fs::write(&file, b"line one\n").unwrap();
        let (tracking, _) = tracking_with(RecordingFiles {
            last: Some(recorded_as_it_stands(&file)),
            ..Default::default()
        });
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        let readable = fs::read(&file).is_ok();

        let event = classify_open_file_event(
            &file,
            "note-1",
            &make_set(),
            DEFAULT_IGNORE_TTL,
            Instant::now(),
            &VanishedContext {
                hold: &holding(),
                batch: std::slice::from_ref(&file),
                tracking: &tracking,
            },
        );
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        if readable {
            return;
        }
        assert!(event.is_none(), "{event:?}");
    }

    #[test]
    fn a_file_that_grew_since_it_was_recorded_is_read_and_reported() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("server.log");
        fs::write(&file, b"line one\n").unwrap();
        let recorded = recorded_as_it_stands(&file);
        fs::write(&file, b"line one\nline two\n").unwrap();
        let (tracking, _) = tracking_with(RecordingFiles {
            last: Some(recorded),
            ..Default::default()
        });

        let event = classify_open_file_event(
            &file,
            "note-1",
            &make_set(),
            DEFAULT_IGNORE_TTL,
            Instant::now(),
            &VanishedContext {
                hold: &holding(),
                batch: std::slice::from_ref(&file),
                tracking: &tracking,
            },
        );
        assert!(
            matches!(
                event,
                Some(JotraEvent::BufferExternal {
                    change: ExternalChange::Modified,
                    disk_hash: Some(_),
                    ..
                })
            ),
            "{event:?}"
        );
    }

    #[test]
    fn a_same_size_edit_inside_one_coarse_tick_is_read_and_reported() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("stick.md");
        let tick = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let stamp = |file: &Path| {
            fs::File::options()
                .write(true)
                .open(file)
                .unwrap()
                .set_modified(tick)
                .unwrap();
        };
        fs::write(&file, b"abcd\n").unwrap();
        stamp(&file);
        let recorded = jotra_core::notes::guard::DiskState {
            hash: jotra_core::hash::sha256_bytes(b"abcd\n"),
            size: 5,
            mtime: Some(tick),
        };
        fs::write(&file, b"wxyz\n").unwrap();
        stamp(&file);
        let (tracking, _) = tracking_with(RecordingFiles {
            last: Some(recorded),
            ..Default::default()
        });

        let event = classify_open_file_event(
            &file,
            "note-1",
            &make_set(),
            DEFAULT_IGNORE_TTL,
            Instant::now(),
            &VanishedContext {
                hold: &holding(),
                batch: std::slice::from_ref(&file),
                tracking: &tracking,
            },
        );
        assert!(
            matches!(
                event,
                Some(JotraEvent::BufferExternal {
                    change: ExternalChange::Modified,
                    disk_hash: Some(_),
                    ..
                })
            ),
            "the same-size edit was not read and reported as a modification"
        );
    }

    #[test]
    fn a_second_same_size_save_inside_one_coarse_tick_is_reported() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("stick.md");
        let tick = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let save = |bytes: &[u8]| {
            fs::write(&file, bytes).unwrap();
            fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(tick)
                .unwrap();
        };
        save(b"abcd\n");
        let (tracking, _) = tracking_with(RecordingFiles {
            last: Some(jotra_core::notes::guard::DiskState {
                hash: jotra_core::hash::sha256_bytes(b"abcd\n"),
                size: 5,
                mtime: Some(tick),
            }),
            ..Default::default()
        });
        let ignore = make_set();
        let mut seen = LastSeen::new();
        let first_look = Instant::now();
        let report = |seen: &mut LastSeen, now: Instant| {
            report_open_file_event(
                &file,
                "note-1",
                &ignore,
                seen,
                DEFAULT_IGNORE_TTL,
                now,
                &VanishedContext {
                    hold: &holding(),
                    batch: std::slice::from_ref(&file),
                    tracking: &tracking,
                },
            )
        };

        save(b"wxyz\n");
        let first = report(&mut seen, first_look);
        save(b"1234\n");
        let second = report(&mut seen, first_look + Duration::from_secs(1));

        let modified = |event: &Option<JotraEvent>, bytes: &[u8]| {
            let expected = jotra_core::hash::comparison_digest_hex(bytes);
            matches!(
                event,
                Some(JotraEvent::BufferExternal {
                    change: ExternalChange::Modified,
                    disk_hash: Some(hash),
                    ..
                }) if *hash == expected
            )
        };
        assert!(
            modified(&first, b"wxyz\n"),
            "the first save was not reported"
        );
        assert!(
            modified(&second, b"1234\n"),
            "the second save inside the same tick was not reported"
        );
    }

    #[test]
    fn a_file_back_from_the_trash_is_news_even_unchanged() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("restored.md");
        fs::write(&file, b"kept text\n").unwrap();
        let (tracking, _) = tracking_with(RecordingFiles {
            last: Some(recorded_as_it_stands(&file)),
            was_removed: true,
            ..Default::default()
        });

        let event = classify_open_file_event(
            &file,
            "note-1",
            &make_set(),
            DEFAULT_IGNORE_TTL,
            Instant::now(),
            &VanishedContext {
                hold: &holding(),
                batch: std::slice::from_ref(&file),
                tracking: &tracking,
            },
        );
        assert!(event.is_some(), "the tab was refusing to save to this file");
    }

    #[test]
    fn a_file_past_the_read_cap_is_reported_without_a_digest() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("huge.log");
        let handle = fs::File::create(&file).unwrap();
        handle.set_len(WATCHER_READ_CAP_BYTES + 1).unwrap();
        drop(handle);
        let (batch, tracking) = nothing_tracked(&file);

        let event = classify_open_file_event(
            &file,
            "note-1",
            &make_set(),
            DEFAULT_IGNORE_TTL,
            Instant::now(),
            &VanishedContext {
                hold: &holding(),
                batch: &batch,
                tracking: &tracking,
            },
        );
        assert!(
            matches!(
                event,
                Some(JotraEvent::BufferExternal {
                    change: ExternalChange::Modified,
                    disk_hash: None,
                    ..
                })
            ),
            "{event:?}"
        );
    }

    #[test]
    fn a_save_jotra_just_made_to_a_file_past_the_read_cap_stays_quiet() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("huge.log");
        let handle = fs::File::create(&file).unwrap();
        handle.set_len(WATCHER_READ_CAP_BYTES + 1).unwrap();
        drop(handle);
        let ignore = make_set();
        let now = Instant::now();
        ignore.lock().unwrap().record(
            jotra_core::watcher::ignore::source_key(&ignore_key_path(&file)),
            b"what jotra wrote",
            now,
        );
        let (batch, tracking) = nothing_tracked(&file);

        let event = classify_open_file_event(
            &file,
            "note-1",
            &ignore,
            DEFAULT_IGNORE_TTL,
            now,
            &VanishedContext {
                hold: &holding(),
                batch: &batch,
                tracking: &tracking,
            },
        );
        assert!(event.is_none(), "{event:?}");
    }

    #[test]
    fn another_program_rewriting_an_open_file_surfaces_with_what_it_now_holds() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("shared.md");
        fs::write(&file, b"written by somebody else\n").unwrap();

        let (batch, tracking) = nothing_tracked(&file);
        match classify_open_file_event(
            &file,
            "note-1",
            &make_set(),
            DEFAULT_IGNORE_TTL,
            Instant::now(),
            &VanishedContext {
                hold: &holding(),
                batch: &batch,
                tracking: &tracking,
            },
        ) {
            Some(JotraEvent::BufferExternal {
                buffer_id,
                path,
                change,
                new_path,
                disk_hash,
                ..
            }) => {
                assert_eq!(buffer_id, "note-1");
                assert_eq!(path, file.to_string_lossy());
                assert_eq!(change, ExternalChange::Modified);
                assert_eq!(new_path, None);
                assert_eq!(
                    disk_hash,
                    Some(jotra_core::hash::comparison_digest_hex(
                        b"written by somebody else\n"
                    ))
                );
            }
            other => panic!("expected BufferExternal, got {other:?}"),
        }
    }

    #[test]
    fn a_save_jotra_just_made_never_comes_back_as_somebody_elses_edit() {
        // The failure this closes looks exactly like data loss from the
        // outside: every save would raise a change on the file it just wrote,
        // and the tab would offer to reload the text it is already showing.
        let dir = tempdir().unwrap();
        let file = dir.path().join("shared.md");
        let bytes = b"# written in jotra\n";
        fs::write(&file, bytes).unwrap();

        let set = make_set();
        let now = Instant::now();
        {
            let mut guard = set.lock().unwrap();
            guard.record(
                jotra_core::watcher::ignore::source_key(&ignore_key_path(&file)),
                bytes,
                now,
            );
        }

        assert!(
            classify_open_file_event(
                &file,
                "note-1",
                &set,
                DEFAULT_IGNORE_TTL,
                now,
                &VanishedContext {
                    hold: &holding(),
                    batch: &nothing_tracked(&file).0,
                    tracking: &FileTracking::untracked(),
                },
            )
            .is_none(),
            "jotra's own write must not arrive back as an external change"
        );
    }

    #[test]
    fn a_stamp_does_not_swallow_the_next_edit_by_another_program() {
        // The stamp fingerprints the bytes, so it stops covering the file the
        // moment the file stops holding those bytes.
        let dir = tempdir().unwrap();
        let file = dir.path().join("shared.md");
        fs::write(&file, b"# written in jotra\n").unwrap();

        let set = make_set();
        let now = Instant::now();
        {
            let mut guard = set.lock().unwrap();
            guard.record(
                jotra_core::watcher::ignore::source_key(&ignore_key_path(&file)),
                b"# written in jotra\n",
                now,
            );
        }
        fs::write(&file, b"# rewritten by another editor\n").unwrap();

        assert!(
            classify_open_file_event(
                &file,
                "note-1",
                &set,
                DEFAULT_IGNORE_TTL,
                now,
                &VanishedContext {
                    hold: &holding(),
                    batch: &nothing_tracked(&file).0,
                    tracking: &FileTracking::untracked(),
                },
            )
            .is_some(),
            "an edit landing right after jotra's own save must still surface"
        );
    }

    #[test]
    fn a_file_that_has_gone_surfaces_as_removed_with_no_digest() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("gone.md");

        let (batch, tracking) = nothing_tracked(&file);
        match classify_open_file_event(
            &file,
            "note-1",
            &make_set(),
            DEFAULT_IGNORE_TTL,
            Instant::now(),
            &VanishedContext {
                hold: &holding(),
                batch: &batch,
                tracking: &tracking,
            },
        ) {
            Some(JotraEvent::BufferExternal {
                change, disk_hash, ..
            }) => {
                assert_eq!(change, ExternalChange::Removed);
                assert_eq!(disk_hash, None);
            }
            other => panic!("expected a removal, got {other:?}"),
        }
    }

    #[test]
    fn moving_the_notes_folder_leaves_the_folders_already_watched_alone() {
        let notes = tempdir().unwrap();
        let moved_to = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let file = repo.path().join("one.md");
        fs::write(&file, b"x").unwrap();

        let Harness { registry, .. } = registry_with(false, false, notes.path());
        registry.watch_parent_of("note-1", &ignore_key_path(&file));
        registry.set_notes_root(moved_to.path());

        assert_eq!(registry.watched_dirs().len(), 1);
        assert_eq!(registry.note_at(&file).as_deref(), Some("note-1"));

        let inside_new_root = moved_to.path().join("today.md");
        fs::write(&inside_new_root, b"x").unwrap();
        assert_eq!(
            registry.watch_parent_of("note-2", &ignore_key_path(&inside_new_root)),
            WatchOutcome::AlreadyCovered
        );
    }

    #[test]
    fn a_folder_the_notes_root_moved_onto_gives_up_its_own_watch() {
        // Two watchers over one folder report every change in it twice. The
        // notes watcher is recursive and arrives with the new root, so this
        // one steps back.
        let notes = tempdir().unwrap();
        let elsewhere = tempdir().unwrap();
        let file = elsewhere.path().join("one.md");
        fs::write(&file, b"x").unwrap();

        let Harness {
            registry,
            native_released: released,
            ..
        } = registry_with(false, false, notes.path());
        registry.watch_parent_of("note-1", &ignore_key_path(&file));
        assert_eq!(registry.watched_dirs().len(), 1);

        registry.set_notes_root(elsewhere.path());

        assert!(
            registry.watched_dirs().is_empty(),
            "the notes watcher covers it now"
        );
        assert_eq!(released.lock().unwrap().len(), 1);
        assert_eq!(
            registry.note_at(&file).as_deref(),
            Some("note-1"),
            "the tab is still open and the notes watcher has to find it"
        );
    }

    #[test]
    fn a_folder_the_notes_root_moved_away_from_takes_a_watch_of_its_own() {
        // The regression this closes: a tab open on a file in the old notes
        // folder was covered by the notes watcher and never registered here.
        // Moving the folder left it watched by nothing, and the tab heard
        // nothing about its file until it was closed and reopened.
        let notes = tempdir().unwrap();
        let moved_to = tempdir().unwrap();
        let note = notes.path().join("today.md");
        fs::write(&note, b"x").unwrap();

        let Harness {
            registry,
            native_watched: native_log,
            ..
        } = registry_with(false, false, notes.path());

        assert_eq!(
            registry.watch_parent_of("note-1", &ignore_key_path(&note)),
            WatchOutcome::AlreadyCovered
        );
        assert!(native_log.lock().unwrap().is_empty());

        registry.set_notes_root(moved_to.path());

        assert!(
            native_log.lock().unwrap().is_empty(),
            "a folder on a disk that no longer answers is not read here"
        );
        assert_eq!(registry.kind(notes.path()), None);
        assert_eq!(registry.note_at(&note).as_deref(), Some("note-1"));

        let left = registry.take_left_dirs();
        assert_eq!(left, vec![ignore_key_path(notes.path())]);
        assert!(
            registry.take_left_dirs().is_empty(),
            "another thread asks about it already"
        );
        assert!(registry.arm_left(&left[0]));

        assert_eq!(
            registry.kind(notes.path()),
            Some(WatcherKind::Native),
            "the folder the notes left needs a watcher of its own"
        );
        assert_eq!(native_log.lock().unwrap().len(), 1);
        assert_eq!(registry.note_at(&note).as_deref(), Some("note-1"));
        assert!(
            !registry.arm_left(&left[0]),
            "a folder already watched is not watched twice"
        );
        assert_eq!(native_log.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_folder_the_notes_root_came_back_to_is_never_watched_twice() {
        let notes = tempdir().unwrap();
        let elsewhere = tempdir().unwrap();
        let note = notes.path().join("today.md");
        fs::write(&note, b"x").unwrap();
        let Harness {
            registry,
            native_watched: native_log,
            native_released: released,
            ..
        } = registry_with(false, false, notes.path());
        registry.watch_parent_of("note-1", &ignore_key_path(&note));

        registry.set_notes_root(elsewhere.path());
        registry.set_notes_root(notes.path());

        assert!(
            registry.take_left_dirs().is_empty(),
            "the notes watcher has it"
        );
        assert!(!registry.arm_left(&ignore_key_path(notes.path())));
        assert!(native_log.lock().unwrap().is_empty());
        assert!(
            released.lock().unwrap().is_empty(),
            "there was no watch to let go"
        );
        assert_eq!(registry.note_at(&note).as_deref(), Some("note-1"));
    }

    #[test]
    fn a_file_opened_in_a_folder_the_notes_root_left_has_it_watched() {
        let notes = tempdir().unwrap();
        let elsewhere = tempdir().unwrap();
        for name in ["one.md", "two.md"] {
            fs::write(notes.path().join(name), b"x").unwrap();
        }
        let Harness { registry, .. } = registry_with(false, false, notes.path());
        registry.watch_parent_of("note-1", &ignore_key_path(&notes.path().join("one.md")));
        registry.set_notes_root(elsewhere.path());

        assert_eq!(
            registry.watch_parent_of("note-2", &ignore_key_path(&notes.path().join("two.md"))),
            WatchOutcome::Watching(WatcherKind::Native)
        );
        assert!(registry.take_left_dirs().is_empty());
        assert_eq!(
            registry.note_at(&notes.path().join("one.md")).as_deref(),
            Some("note-1")
        );
    }

    /// What changed in a folder while nothing watched it is told once it is
    /// watched: the folder's own backend only reports what comes after.
    #[test]
    fn a_file_deleted_before_its_folder_is_watched_again_is_still_told() {
        let notes = tempdir().unwrap();
        let elsewhere = tempdir().unwrap();
        let note = notes.path().join("today.md");
        fs::write(&note, b"x").unwrap();
        let bus = Arc::new(EventBus::new());
        let (heard, told) = mpsc::channel();
        let heard = Mutex::new(heard);
        bus.subscribe(move |event| {
            if let JotraEvent::BufferExternal {
                buffer_id, change, ..
            } = event
            {
                let _ = heard
                    .lock()
                    .unwrap()
                    .send((buffer_id.clone(), change.clone()));
            }
        });
        let watcher =
            start_open_file_watcher(bus, make_set(), notes.path(), FileTracking::untracked())
                .unwrap();
        watcher
            .registry()
            .watch_parent_of("note-1", &ignore_key_path(&note));
        watcher.registry().set_notes_root(elsewhere.path());
        fs::remove_file(&note).unwrap();

        watcher.watch_left();

        assert_eq!(
            told.recv_timeout(Duration::from_secs(10)),
            Ok(("note-1".to_string(), ExternalChange::Removed))
        );
    }

    #[test]
    fn a_folder_the_notes_root_moved_away_from_that_cannot_be_watched_is_dropped() {
        let notes = tempdir().unwrap();
        let moved_to = tempdir().unwrap();
        let note = notes.path().join("today.md");
        fs::write(&note, b"x").unwrap();

        let Harness { registry, .. } = registry_with(true, true, notes.path());
        registry.watch_parent_of("note-1", &ignore_key_path(&note));

        registry.set_notes_root(moved_to.path());
        assert!(!registry.arm_left(&ignore_key_path(notes.path())));

        assert!(registry.watched_dirs().is_empty());
        assert_eq!(
            registry.note_at(&note),
            None,
            "a folder nothing will watch is not recorded as one that is"
        );

        // The drop leaves nothing that claims coverage. Asking again goes back
        // to the backends rather than trusting a record of a folder no longer
        // held, and closing the tab afterwards finds nothing to release.
        assert_eq!(
            registry.watch_parent_of("note-1", &ignore_key_path(&note)),
            WatchOutcome::Unwatchable
        );
        registry.unwatch_parent_of("note-1");
        assert!(registry.watched_dirs().is_empty());
    }

    #[test]
    fn a_note_inside_the_notes_folder_is_still_findable_by_its_path() {
        // The notes watcher owns the watch on this folder and asks the
        // registry which tab a changed file belongs to. Recording only the
        // folders this registry armed is what left a change inside the notes
        // folder with no tab to deliver it to.
        let notes = tempdir().unwrap();
        let note = notes.path().join("today.md");
        let other = notes.path().join("untitled.md");
        fs::write(&note, b"x").unwrap();
        fs::write(&other, b"x").unwrap();

        let Harness { registry, .. } = registry_with(false, false, notes.path());
        registry.watch_parent_of("note-1", &ignore_key_path(&note));

        assert_eq!(registry.note_at(&note).as_deref(), Some("note-1"));
        assert_eq!(
            registry.note_at(&other),
            None,
            "a file in the notes folder that no tab holds is still not an open note"
        );
        assert!(
            registry.watched_dirs().is_empty(),
            "findable is not the same as watched here"
        );

        registry.unwatch_parent_of("note-1");
        assert_eq!(registry.note_at(&note), None);
    }
}
