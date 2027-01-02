//! The one implementation of the note host surface (ADR-032).
//!
//! Everything a program is allowed to do to the notes folder happens here: the
//! folder walk, the index reads, and the three writes through the guarded
//! facade. Two consumers hold it, the tool surface a connected program calls
//! and the chat pane, and neither reaches past it.
//!
//! Every method opens with its capability check, so a call the consumer's
//! [`jotra_core::notes::host::PermissionSet`] does not cover resolves no path, stats no file and asks
//! the index nothing. That ordering is the whole of the sandbox: a check that
//! ran after the resolution would already have told a caller whether a path
//! outside the folder exists.

use std::cell::LazyCell;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use jotra_core::config::FileExtension;
use jotra_core::hash::{digest_hex, Sha256Digest};
use jotra_core::notes::containment::{resolve_for_containment, resolve_inside};
use jotra_core::notes::extensions::has_text_extension;
use jotra_core::notes::guard::{is_not_downloaded, DiskState};
use jotra_core::notes::host::spelling::may_resolve_otherwise;
use jotra_core::notes::host::{
    Capability, FolderTag, HostError, IndexEntry, LastKnown, NoteBacklink, NoteContent, NoteFacts,
    NoteHit, NoteHost, NoteLink, NoteSummary, PassageReceipt, PermissionSet, RenameReceipt,
    WriteReceipt, MAX_NOTE_BYTES,
};
use jotra_core::notes::passage::{replace_passage, PassageError};
use jotra_core::notes::WriteOrigin;
use jotra_core::text_encoding::{decode_file_in, DecodedText, TextEncoding};
use jotra_core::workspace::is_notes_ignored_name;
use jotra_core::write_review::{
    verdict, Cancelled, ProposedChange, Refused, WriteProposal, WriteReview,
};

use crate::buffer_store::{
    dataless_flags, read_disk_state, read_disk_state_and_bytes, OpenFileEncodings,
};
use crate::database::migrations::binary_schema_version;
use crate::errors::StorageError;
use crate::guarded::{
    create_note_guarded, follow_to_target, history_hook, write_note_guarded, ConflictPolicy,
    CreateNote, DiskRead, GuardedWrite, TakenName, WriteCapture,
};
use crate::note_history::NoteHistoryStore;
use crate::notes_index::{self, NotesIndexStore};
use crate::paths::{relative_slug, strip_verbatim_prefix};
use crate::write_lock::WriteLock;

/// How many times an append or a passage replace reads the note again when it
/// changed between the read and the rename.
pub const APPEND_ATTEMPTS: usize = 3;

/// The notes folder, the index over it, and what one consumer may ask of both.
///
/// The index sits behind an [`Arc`] so a process that serves several approvals
/// opens the database once: [`NoteHostImpl::with_permissions`] hands out a
/// second handle over the same folder and the same connection. What the host
/// has seen each note hold is shared the same way, so a read made through one
/// handle is what a write through the next one compares against
/// ([`LastKnown::LastSeen`]).
pub struct NoteHostImpl<'a> {
    notes_root: PathBuf,
    index: Option<Arc<NotesIndexStore>>,
    permissions: PermissionSet,
    history: Option<&'a NoteHistoryStore>,
    write_lock: Option<WriteLock>,
    default_extension: FileExtension,
    seen: Arc<Mutex<HashMap<String, Sha256Digest>>>,
    review: Option<Reviewer<'a>>,
    encodings: Option<&'a dyn OpenFileEncodings>,
}

/// Who a write made through a handle is held for, and whose write it is.
#[derive(Clone)]
struct Reviewer<'a> {
    review: &'a dyn WriteReview,
    program: String,
    cancelled: Cancelled<'a>,
}

/// A guarded write that landed, and what the version store kept of it.
struct LandedWrite {
    outcome: crate::guarded::WriteOutcome,
    /// The version store holds what the write replaced.
    version_kept: bool,
}

impl std::fmt::Debug for NoteHostImpl<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NoteHostImpl")
            .field("notes_root", &self.notes_root)
            .field("index", &self.index.is_some())
            .field("permissions", &self.permissions)
            .field("history", &self.history.is_some())
            .field("write_lock", &self.write_lock)
            .field("default_extension", &self.default_extension)
            .field("seen", &self.seen().len())
            .field("review", &self.review.is_some())
            .field("encodings", &self.encodings.is_some())
            .finish_non_exhaustive()
    }
}

impl<'a> NoteHostImpl<'a> {
    /// Opens the folder at `notes_root` and, if there is one to open, the index
    /// at `db_path`.
    ///
    /// An index that is absent, unreadable, or written to another schema
    /// version leaves the host without one rather than failing: the methods
    /// that read the folder still answer, and the rest say the index is not
    /// there ([`HostError::IndexUnavailable`]).
    ///
    /// The root is resolved once here so every containment check compares two
    /// paths the filesystem spells the same way.
    ///
    /// `default_extension` is the format [`NoteHost::create_note`] mints in
    /// when the name it is handed spells none.
    /// A consumer reads it from its own config ([`jotra_core::config::FilesConfig`]):
    /// a note a connected program makes is a file Jotra mints and follows the
    /// same rule as the rest (ADR-041 §2).
    pub fn open(
        notes_root: &Path,
        db_path: Option<&Path>,
        permissions: PermissionSet,
        default_extension: FileExtension,
    ) -> Result<Self, HostError> {
        let resolved = resolve_for_containment(notes_root)
            .filter(|root| root.is_dir())
            .ok_or_else(|| HostError::NotFound {
                path: notes_root.display().to_string(),
            })?;
        Ok(Self {
            notes_root: resolved,
            index: db_path.and_then(open_index).map(Arc::new),
            permissions,
            history: None,
            write_lock: None,
            default_extension,
            seen: Arc::default(),
            review: None,
            encodings: None,
        })
    }

    /// A handle over `notes_root`, minting in `default_extension`, with the
    /// index at `db_path` opened again, holding what this one holds.
    ///
    /// What this handle has seen each note hold carries over, so a long-lived
    /// consumer that follows a moved folder or an index that appeared after it
    /// started does not forget what it read: a write compares against the same
    /// text either way ([`LastKnown::LastSeen`]). The folder is resolved and
    /// the index opened as [`NoteHostImpl::open`] does, with the same answers.
    pub fn reopen(
        &self,
        notes_root: &Path,
        db_path: Option<&Path>,
        default_extension: FileExtension,
    ) -> Result<NoteHostImpl<'a>, HostError> {
        let opened = NoteHostImpl::open(
            notes_root,
            db_path,
            self.permissions.clone(),
            default_extension,
        )?;
        Ok(NoteHostImpl {
            history: self.history,
            write_lock: self.write_lock.clone(),
            seen: Arc::clone(&self.seen),
            encodings: self.encodings,
            ..opened
        })
    }

    /// The format a note this handle mints carries when its name spells none.
    pub fn default_extension(&self) -> FileExtension {
        self.default_extension
    }

    /// A second handle over the same folder and index, holding `permissions`.
    ///
    /// It sees what this handle has seen and the other way round: a note read
    /// through either is a note both have read.
    pub fn with_permissions(&self, permissions: PermissionSet) -> NoteHostImpl<'a> {
        NoteHostImpl {
            notes_root: self.notes_root.clone(),
            index: self.index.clone(),
            permissions,
            history: self.history,
            write_lock: self.write_lock.clone(),
            default_extension: self.default_extension,
            seen: Arc::clone(&self.seen),
            review: self.review.clone(),
            encodings: self.encodings,
        }
    }

    /// The same handle, capturing what it replaces into `history`.
    ///
    /// The app passes its store and so does `jotra mcp`, which opens the same
    /// `history.db` (ADR-031 rule 1.3); a caller that keeps no history passes
    /// `None` and the writes are made without one. A minted note has no text to
    /// keep a version of, so [`NoteHost::create_note`] captures nothing either
    /// way.
    pub fn with_history(mut self, history: Option<&'a NoteHistoryStore>) -> Self {
        self.history = history;
        self
    }

    /// The same handle, holding the data folder's write lock across the last
    /// read and the rename of each write it makes ([`crate::write_lock`]).
    ///
    /// The app holds the same lock around its saves, so a write made through
    /// this handle and a save in the app never land between each other's
    /// compare and rename (AM-40). Every handle made from this one holds it.
    pub fn with_write_lock(mut self, lock: Option<WriteLock>) -> Self {
        self.write_lock = lock;
        self
    }

    /// The same handle, holding each write it would make for `review` to
    /// answer, as `program`'s write (ADR-053).
    ///
    /// The bytes are built first and shown with what the file holds; only
    /// [`jotra_core::write_review::ReviewAnswer::Apply`] lands them, still
    /// under the guard and against the bytes the change was built from, so a
    /// file that changed while the person looked is refused rather than
    /// written over, and nothing is set beside it. Nothing is held while the
    /// lock is: it is taken after the answer. A write still waiting once
    /// `cancelled` answers `true` is refused. `None` writes without asking.
    pub fn with_review(
        mut self,
        review: Option<&'a dyn WriteReview>,
        program: &str,
        cancelled: Cancelled<'a>,
    ) -> Self {
        self.review = review.map(|review| Reviewer {
            review,
            program: program.to_string(),
            cancelled,
        });
        self
    }

    /// The same handle, reading and writing a note a tab has open in the
    /// encoding the tab reads it in (ADR-049).
    ///
    /// A note no tab holds is read as an open would read it, and so is every
    /// note through a handle given no tabs to ask, as `jotra mcp` opens it.
    pub fn with_encodings(mut self, encodings: Option<&'a dyn OpenFileEncodings>) -> Self {
        self.encodings = encodings;
        self
    }

    /// The folder every path argument is checked against.
    pub fn notes_root(&self) -> &Path {
        &self.notes_root
    }

    /// Whether the index answered when this handle was opened.
    pub fn has_index(&self) -> bool {
        self.index.is_some()
    }

    /// What this handle may ask for.
    pub fn permissions(&self) -> &PermissionSet {
        &self.permissions
    }

    /// The encoding the note at `path` is read in as it stands, which is the
    /// one a write of it is made in.
    ///
    /// A note past [`MAX_NOTE_BYTES`] has one too: its read is refused and a
    /// write of it is not.
    ///
    /// # Errors
    ///
    /// The refusals of a read of the note, and [`HostError::NotDownloaded`] as
    /// a write of it answers.
    pub fn note_encoding(&self, path: &str) -> Result<TextEncoding, HostError> {
        self.permit(Capability::ReadNote)?;
        let file = self.note_file(path)?;
        // Asked before the read below, because the read is what would pull an
        // evicted file down (ADR-028 section 5).
        if is_not_downloaded(dataless_flags(&file)) {
            return Err(HostError::NotDownloaded {
                path: path.to_string(),
            });
        }
        let read = std::fs::read(&file).map_err(|_| HostError::Unreadable {
            path: path.to_string(),
        })?;
        let text = self
            .text_of(&file, &read)
            .ok_or_else(|| HostError::NotText {
                path: path.to_string(),
            })?;
        Ok(text.encoding)
    }

    /// [`NoteHost::list_notes`], with each listed note's length read through
    /// `length`, so a test can count the files a page asks.
    pub fn list_notes_measured(
        &self,
        prefix: Option<&str>,
        after: Option<&str>,
        limit: usize,
        length: &dyn Fn(&Path) -> u64,
    ) -> Result<Vec<NoteSummary>, HostError> {
        self.permit(Capability::ListNotes)?;
        Ok(self.list_notes_on(&MountedDisks, prefix, after, limit, length))
    }

    /// [`NoteHostImpl::list_notes_measured`] past its check, for a folder on
    /// one of `disks`.
    fn list_notes_on(
        &self,
        disks: &dyn Disks,
        prefix: Option<&str>,
        after: Option<&str>,
        limit: usize,
        length: &dyn Fn(&Path) -> u64,
    ) -> Vec<NoteSummary> {
        // The walk starts at the resolved folder and follows no link, so the
        // folder's own key spells every path under it.
        let root_key = PathBuf::from(notes_index::index_key(&self.notes_root));
        // A prefix taken from a folder's own listing is in the disk's spelling.
        let starts_as_listed = |file: &Path, prefix: &str| {
            relative_slug(&self.notes_root, file).is_some_and(|listed| listed.starts_with(prefix))
        };
        FilesByPath::new(&self.notes_root, after, disks)
            .filter_map(|file| {
                let mut key = root_key.clone();
                key.extend(file.relative.split('/'));
                let key = key.to_string_lossy().into_owned();
                prefix
                    .is_none_or(|prefix| {
                        file.relative.starts_with(prefix)
                            || key.starts_with(prefix)
                            || starts_as_listed(&file.path, prefix)
                    })
                    .then_some((key, file.path))
            })
            .take(limit)
            .map(|(key, file)| NoteSummary {
                name: jotra_core::notes::note_display_name(&key),
                path: key,
                bytes: length(&file),
            })
            .collect()
    }

    /// The first line of every method.
    fn permit(&self, capability: Capability) -> Result<(), HostError> {
        if self.permissions.contains(capability) {
            return Ok(());
        }
        Err(HostError::NotPermitted { capability })
    }

    /// The index, or [`HostError::IndexUnavailable`] when there is none.
    fn index(&self) -> Result<&NotesIndexStore, HostError> {
        self.index.as_deref().ok_or(HostError::IndexUnavailable)
    }

    /// What this host has seen each note hold, by the note's index key.
    fn seen(&self) -> std::sync::MutexGuard<'_, HashMap<String, Sha256Digest>> {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Records that the note at `key` holds the text `digest` names, as this
    /// host last saw it.
    fn saw(&self, key: &str, digest: Sha256Digest) {
        self.seen().insert(key.to_string(), digest);
    }

    /// The file a path argument names, refusing anything the folder does not
    /// hold.
    ///
    /// A path that is not absolute is read from the notes folder. Joining
    /// happens before resolution, so `../` in a relative argument is walked and
    /// refused like any other way out. Resolution happens before the file is
    /// opened, so a symlink out of the folder is refused rather than followed
    /// (ADR-031 rule 3.7).
    fn note_file(&self, path: &str) -> Result<PathBuf, HostError> {
        let given = Path::new(path);
        let candidate = if given.is_absolute() {
            given.to_path_buf()
        } else {
            self.notes_root.join(given)
        };
        let file = resolve_inside(&self.notes_root, &candidate).ok_or_else(|| {
            HostError::OutsideNotesFolder {
                path: path.to_string(),
            }
        })?;
        if !file.is_file() {
            return Err(HostError::NotFound {
                path: path.to_string(),
            });
        }
        Ok(file)
    }

    /// The file a write names, refusing one the notes walk skips as well as
    /// anything [`Self::note_file`] refuses: what `.obsidian` and the other
    /// folders an app keeps for itself hold is that app's, not a note.
    ///
    /// Asked of the resolved path, which the filesystem spells as it stores
    /// it, so `.OBSIDIAN/app.json` on a volume that folds case is refused too.
    fn writable_note_file(&self, path: &str) -> Result<PathBuf, HostError> {
        let file = self.note_file(path)?;
        if jotra_core::workspace::path_has_notes_ignored_name(&self.notes_root, &file) {
            return Err(HostError::SkippedName {
                path: path.to_string(),
            });
        }
        Ok(file)
    }

    /// The index key of the note a path argument names.
    fn note_key(&self, path: &str) -> Result<String, HostError> {
        Ok(notes_index::index_key(&self.note_file(path)?))
    }

    /// Everything the index holds about one note, read once for the two slices
    /// a consumer cuts out of it (ADR-036 section 2).
    fn facts(&self, path: &str) -> Result<crate::notes_index::NoteFactsRow, HostError> {
        let index = self.index()?;
        let key = self.note_key(path)?;
        index.facts(&key).map_err(|_| HostError::IndexUnavailable)
    }

    /// The guarded write every write of this surface ends in: the version of
    /// what it replaces kept first, the data folder's write lock held across
    /// the compare and the rename, and no ignore stamp, so the running app
    /// hears the write through its folder watcher as it hears any other
    /// program's (ADR-033).
    ///
    /// Answers the outcome and whether the version store holds what the
    /// write replaced.
    fn write_guarded(
        &self,
        file: &Path,
        bytes: &[u8],
        last_known: Option<DiskState>,
        on_disk: Option<DiskState>,
        on_conflict: ConflictPolicy,
        origin: WriteOrigin,
    ) -> Result<LandedWrite, StorageError> {
        if let Some(history) = self.history {
            follow_to_target(history, file);
        }
        let replaced_kept = std::cell::Cell::new(false);
        let keep = self.history.map(|store| {
            let replaced_kept = &replaced_kept;
            move |capture: WriteCapture<'_>| {
                replaced_kept.set(history_hook(store, capture).replaced);
            }
        });
        let outcome = write_note_guarded(
            GuardedWrite {
                target: file,
                bytes,
                last_known,
                // Read once by the caller, from the same bytes the digests it
                // passes describe.
                on_disk: DiskRead::Read(on_disk),
                dataless: None,
                origin,
                on_conflict,
                history: keep.as_ref().map(|hook| hook as &dyn Fn(WriteCapture<'_>)),
                lock: self.write_lock.as_ref(),
            },
            None,
        )?;
        Ok(LandedWrite {
            outcome,
            version_kept: replaced_kept.get(),
        })
    }

    /// The digest a write is judged against, settled before the file is asked
    /// anything else, so a note this host has not seen is answered without
    /// being stat'ed for its download state or read.
    fn expected(
        &self,
        path: &str,
        key: &str,
        last_known: LastKnown,
    ) -> Result<Option<Sha256Digest>, HostError> {
        match last_known {
            LastKnown::Hash(hash) => Ok(Some(hash)),
            LastKnown::LastSeen => {
                self.seen()
                    .get(key)
                    .copied()
                    .map(Some)
                    .ok_or_else(|| HostError::HashRequired {
                        path: path.to_string(),
                    })
            }
            LastKnown::Overwrite => Ok(None),
        }
    }

    /// What a whole-file write the guard refuses leaves behind: the caller's
    /// text beside the note, or for a held write nothing, since the person
    /// applied a change to the text they were shown and not a new file.
    fn on_conflict(&self) -> ConflictPolicy {
        if self.review.is_some() {
            ConflictPolicy::RefuseOnly
        } else {
            ConflictPolicy::RefuseWithCopy
        }
    }

    /// The text of the note at `file`, read from its `bytes` as the tab holding
    /// it reads them, or as an open would when none does. `None` for a binary
    /// file.
    fn text_of<'b>(&self, file: &Path, bytes: &'b [u8]) -> Option<DecodedText<'b>> {
        let tab = self
            .open_tabs_by(file)
            .and_then(|(open, file)| open.encoding_of(&file, bytes));
        decode_file_in(bytes, tab)
    }

    /// Tells the tab holding the note at `file`, if one does, what a write left
    /// it holding.
    fn tell_tab(&self, file: &Path, bytes: &[u8], encoding: TextEncoding) {
        if let Some((open, file)) = self.open_tabs_by(file) {
            open.wrote(&file, bytes, encoding);
        }
    }

    /// The open tabs, with the path they know the note at `file` by: a resolved
    /// path has a prefix on Windows that theirs do not.
    fn open_tabs_by(&self, file: &Path) -> Option<(&'a dyn OpenFileEncodings, PathBuf)> {
        let open = self.encodings?;
        Some((open, strip_verbatim_prefix(file.to_path_buf())))
    }

    /// Holds a write for the person, when this handle has a reviewer.
    ///
    /// `Ok(true)` once they applied it, `Ok(false)` for a handle that asks
    /// nobody, and the refusal for anything but Apply.
    fn reviewed(
        &self,
        path: &str,
        file: &Path,
        change: impl FnOnce() -> ProposedChange,
    ) -> Result<bool, HostError> {
        let Some(reviewer) = &self.review else {
            return Ok(false);
        };
        let proposal = WriteProposal {
            program: reviewer.program.clone(),
            path: file.to_string_lossy().into_owned(),
            change: change(),
        };
        match verdict(reviewer.review.review(&proposal, reviewer.cancelled)) {
            Ok(()) => Ok(true),
            Err(Refused::Discarded) => Err(HostError::Discarded {
                path: path.to_string(),
            }),
            Err(Refused::Unavailable(reason)) => Err(HostError::ReviewUnavailable {
                path: path.to_string(),
                reason,
            }),
        }
    }

    /// One try at [`NoteHost::append_note`]: `None` when the note changed
    /// between the read and the rename and is worth reading again.
    fn try_append(
        &self,
        path: &str,
        file: &Path,
        entry: &str,
        origin: &WriteOrigin,
    ) -> Result<Option<WriteReceipt>, HostError> {
        let bytes = std::fs::metadata(file)
            .map_err(|_| HostError::NotFound {
                path: path.to_string(),
            })?
            .len();
        if bytes > MAX_NOTE_BYTES {
            return Err(HostError::TooLarge {
                path: path.to_string(),
                bytes,
            });
        }
        let read = std::fs::read(file).map_err(|_| HostError::Unreadable {
            path: path.to_string(),
        })?;
        let decoded = editable_text(path, self.text_of(file, &read))?;
        let appended = jotra_core::capture::append_entry(&decoded.text, entry);
        let written = encoded(path, &appended, decoded.encoding)?.into_owned();
        // The append is compared against the read it was built from: the
        // entry goes after exactly those bytes or not at all.
        let state = DiskState {
            hash: jotra_core::hash::sha256_bytes(&read),
            size: read.len() as u64,
            mtime: std::fs::metadata(file).ok().and_then(|m| m.modified().ok()),
        };
        let asked = self.reviewed(path, file, || ProposedChange::Edit {
            before: decoded.text.to_string(),
            after: appended.clone(),
        })?;
        match self.write_guarded(
            file,
            &written,
            Some(state),
            Some(state),
            ConflictPolicy::RefuseOnly,
            origin.clone(),
        ) {
            Ok(LandedWrite {
                outcome,
                version_kept,
            }) => {
                let key = notes_index::index_key(file);
                self.saw(&key, outcome.disk_state.hash);
                self.tell_tab(file, &written, decoded.encoding);
                Ok(Some(WriteReceipt {
                    path: key,
                    bytes: outcome.disk_state.size,
                    hash: digest_hex(outcome.disk_state.hash),
                    changed: true,
                    version_kept,
                }))
            }
            // A change the person applied is the change they saw; built again
            // over a file that moved on, it would be one they did not.
            Err(StorageError::SourceChangedOnDisk { .. }) if asked => Err(HostError::Conflict {
                path: path.to_string(),
                conflict_copy: None,
            }),
            Err(StorageError::SourceChangedOnDisk { .. }) => Ok(None),
            Err(error) => Err(write_error(path, error)),
        }
    }

    /// One try at [`NoteHost::replace_in_note`]: `None` when the note changed
    /// between the read and the rename and is worth reading again.
    fn try_replace(
        &self,
        path: &str,
        file: &Path,
        old: &str,
        new: &str,
        origin: &WriteOrigin,
    ) -> Result<Option<PassageReceipt>, HostError> {
        let read = read_whole_note(path, file)?;
        let decoded = editable_text(path, self.text_of(file, &read))?;
        let replaced = replace_passage(&decoded.text, old, new).map_err(|error| match error {
            PassageError::Empty => HostError::PassageEmpty {
                path: path.to_string(),
            },
            PassageError::Absent => HostError::PassageAbsent {
                path: path.to_string(),
            },
            PassageError::Repeated { count } => HostError::PassageRepeated {
                path: path.to_string(),
                count,
            },
        })?;
        let written = encoded(path, &replaced.text, decoded.encoding)?.into_owned();
        // Compared against the read the replacement was made in: the new text
        // goes in place of exactly those bytes or not at all.
        let state = DiskState {
            hash: jotra_core::hash::sha256_bytes(&read),
            size: read.len() as u64,
            mtime: std::fs::metadata(file).ok().and_then(|m| m.modified().ok()),
        };
        let asked = self.reviewed(path, file, || ProposedChange::Edit {
            before: decoded.text.to_string(),
            after: replaced.text.clone(),
        })?;
        match self.write_guarded(
            file,
            &written,
            Some(state),
            Some(state),
            ConflictPolicy::RefuseOnly,
            origin.clone(),
        ) {
            Ok(LandedWrite {
                outcome,
                version_kept,
            }) => {
                let key = notes_index::index_key(file);
                self.saw(&key, outcome.disk_state.hash);
                self.tell_tab(file, &written, decoded.encoding);
                Ok(Some(PassageReceipt {
                    written: WriteReceipt {
                        path: key,
                        bytes: outcome.disk_state.size,
                        hash: digest_hex(outcome.disk_state.hash),
                        changed: outcome.decision
                            != jotra_core::notes::guard::SaveDecision::AlreadyIdentical,
                        version_kept,
                    },
                    line: replaced.line,
                }))
            }
            // A change the person applied is the change they saw; built again
            // over a file that moved on, it would be one they did not.
            Err(StorageError::SourceChangedOnDisk { .. }) if asked => Err(HostError::Conflict {
                path: path.to_string(),
                conflict_copy: None,
            }),
            Err(StorageError::SourceChangedOnDisk { .. }) => Ok(None),
            Err(error) => Err(write_error(path, error)),
        }
    }
}

/// The length of the file at `path` in bytes, and 0 for one that cannot be
/// asked.
fn file_length(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |metadata| metadata.len())
}

/// The disks a notes folder can be on, so a test can stand in for one.
trait Disks {
    /// Whether every path into `folder` resolves to the name the folder lists.
    fn resolve_as_listed(&self, folder: &Path) -> bool;

    /// The name the path `listed` resolves to, when the disk finds it.
    fn resolved_name(&self, listed: &Path) -> Option<String>;
}

/// The disks this computer has mounted.
struct MountedDisks;

#[cfg(target_os = "macos")]
impl Disks for MountedDisks {
    /// True on the kinds a Mac formats for itself, APFS and Mac OS Extended.
    #[allow(unsafe_code)]
    fn resolve_as_listed(&self, folder: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let Ok(folder) = std::ffi::CString::new(folder.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: an all-zero `statfs` is a valid value of the plain C struct the
        // call fills in.
        let mut disk: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: `folder` is NUL-terminated and outlives the call, and `disk` is
        // a valid place for the answer.
        let status = unsafe { libc::statfs(folder.as_ptr(), &mut disk) };
        let kind = disk.f_fstypename.map(|byte| byte as u8);
        status == 0 && (kind.starts_with(b"apfs\0") || kind.starts_with(b"hfs\0"))
    }

    fn resolved_name(&self, listed: &Path) -> Option<String> {
        let resolved = listed.canonicalize().ok()?;
        Some(resolved.file_name()?.to_string_lossy().into_owned())
    }
}

#[cfg(not(target_os = "macos"))]
impl Disks for MountedDisks {
    fn resolve_as_listed(&self, _folder: &Path) -> bool {
        true
    }

    fn resolved_name(&self, _listed: &Path) -> Option<String> {
        None
    }
}

/// The text files of the notes folder that sort after a path, in the order
/// [`NoteHost::list_notes`] answers in.
///
/// They are the ones [`notes_index::build_notes_walk`] reaches: no name it
/// skips, and nothing through a link. A folder is read when its turn comes and
/// not before, so a page costs the folders it passes through.
struct FilesByPath<'a> {
    after: Option<&'a str>,
    disks: &'a dyn Disks,
    upcoming: BinaryHeap<Reverse<Upcoming>>,
}

/// A file or folder a listing has read the name of and not come to.
///
/// `relative` is its path under the notes folder as the index spells it, with
/// `/` between the parts. A folder's ends in `/`, so the folder sorts where the
/// paths in it start. `path` has the names as their folders list them.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Upcoming {
    relative: String,
    path: PathBuf,
}

impl Upcoming {
    fn is_folder(&self) -> bool {
        self.relative.ends_with('/')
    }

    fn name(&self) -> &str {
        let path = self.relative.trim_end_matches('/');
        path.rsplit('/').next().unwrap_or(path)
    }
}

impl<'a> FilesByPath<'a> {
    fn new(root: &Path, after: Option<&'a str>, disks: &'a dyn Disks) -> Self {
        let mut files = Self {
            after,
            disks,
            upcoming: BinaryHeap::new(),
        };
        files.read_folder("", root);
        files
    }

    /// Takes the names in the folder at `path`, whose own relative path is
    /// `folder`. One that cannot be read holds nothing, as in the notes walk.
    fn read_folder(&mut self, folder: &str, path: &Path) {
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        let resolve_as_listed = LazyCell::new(|| self.disks.resolve_as_listed(path));
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let listed = entry.file_name();
            if !kind.is_dir() && !(kind.is_file() && has_text_extension(Path::new(&listed))) {
                continue;
            }
            let path = entry.path();
            let listed = listed.to_string_lossy();
            let resolved = (may_resolve_otherwise(&listed) && !*resolve_as_listed)
                .then(|| self.disks.resolved_name(&path))
                .flatten();
            let mut relative = format!("{folder}{}", resolved.as_deref().unwrap_or(&listed));
            if kind.is_dir() {
                relative.push('/');
            }
            if self.after.is_some_and(|after| is_passed(&relative, after)) {
                continue;
            }
            self.upcoming.push(Reverse(Upcoming { relative, path }));
        }
    }
}

impl Iterator for FilesByPath<'_> {
    type Item = Upcoming;

    fn next(&mut self) -> Option<Upcoming> {
        while let Some(Reverse(next)) = self.upcoming.pop() {
            if is_notes_ignored_name(next.name()) {
                continue;
            }
            if !next.is_folder() {
                return Some(next);
            }
            self.read_folder(&next.relative, &next.path);
        }
        None
    }
}

/// Whether `after` is past the file at `relative`, or for a folder, whose path
/// ends in `/`, past every path in it.
fn is_passed(relative: &str, after: &str) -> bool {
    relative <= after && !(relative.ends_with('/') && after.starts_with(relative))
}

/// What the note at `file` holds, and the state a write is compared with,
/// or `None` when there is no file there.
fn read_held_note(path: &str, file: &Path) -> Result<Option<(DiskState, Vec<u8>)>, HostError> {
    if !file.exists() {
        return Ok(None);
    }
    let read = read_whole_note(path, file)?;
    let state = DiskState {
        hash: jotra_core::hash::sha256_bytes(&read),
        size: read.len() as u64,
        mtime: std::fs::metadata(file).ok().and_then(|m| m.modified().ok()),
    };
    Ok(Some((state, read)))
}

/// The bytes of `content` in `encoding`.
fn encoded<'a>(
    path: &str,
    content: &'a str,
    encoding: TextEncoding,
) -> Result<std::borrow::Cow<'a, [u8]>, HostError> {
    encoding
        .encode(content)
        .map_err(|lossy| HostError::EncodingLossy {
            path: path.to_string(),
            encoding: lossy.encoding.name().to_string(),
            characters: jotra_core::text_encoding::code_points(&lossy.characters),
        })
}

/// A note's text ([`NoteHostImpl::text_of`]) as the one an edit of part of it
/// is made in.
///
/// Text with a replacement character standing in for bytes is refused: an
/// edit written back from it would replace those bytes with it.
fn editable_text<'a>(
    path: &str,
    read: Option<DecodedText<'a>>,
) -> Result<DecodedText<'a>, HostError> {
    let decoded = read.ok_or_else(|| HostError::NotText {
        path: path.to_string(),
    })?;
    if decoded.replaced {
        return Err(HostError::NotInEncoding {
            path: path.to_string(),
            encoding: decoded.encoding.name().to_string(),
        });
    }
    Ok(decoded)
}

/// The bytes of the note at `file`, held to [`MAX_NOTE_BYTES`].
fn read_whole_note(path: &str, file: &Path) -> Result<Vec<u8>, HostError> {
    let bytes = std::fs::metadata(file)
        .map_err(|_| HostError::NotFound {
            path: path.to_string(),
        })?
        .len();
    if bytes > MAX_NOTE_BYTES {
        return Err(HostError::TooLarge {
            path: path.to_string(),
            bytes,
        });
    }
    std::fs::read(file).map_err(|_| HostError::Unreadable {
        path: path.to_string(),
    })
}

impl NoteHost for NoteHostImpl<'_> {
    fn list_notes(
        &self,
        prefix: Option<&str>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<NoteSummary>, HostError> {
        self.list_notes_measured(prefix, after, limit, &file_length)
    }

    fn read_note(&self, path: &str) -> Result<NoteContent, HostError> {
        self.permit(Capability::ReadNote)?;
        let file = self.note_file(path)?;

        let bytes = std::fs::metadata(&file)
            .map_err(|_| HostError::NotFound {
                path: path.to_string(),
            })?
            .len();
        if bytes > MAX_NOTE_BYTES {
            return Err(HostError::TooLarge {
                path: path.to_string(),
                bytes,
            });
        }
        let read = std::fs::read(&file).map_err(|_| HostError::Unreadable {
            path: path.to_string(),
        })?;
        // The digest is of the file's bytes, which is what a write compares it
        // with.
        let text = self
            .text_of(&file, &read)
            .ok_or_else(|| HostError::NotText {
                path: path.to_string(),
            })?
            .text
            .into_owned();
        let key = notes_index::index_key(&file);
        let digest = jotra_core::hash::sha256_bytes(&read);
        self.saw(&key, digest);
        Ok(NoteContent {
            path: key,
            bytes,
            hash: digest_hex(digest),
            text,
        })
    }

    fn heading_line(&self, path: &str, heading: &str) -> Result<Option<u32>, HostError> {
        self.permit(Capability::ReadNote)?;
        let file = self.note_file(path)?;
        let read = read_whole_note(path, &file)?;
        let text = self
            .text_of(&file, &read)
            .ok_or_else(|| HostError::NotText {
                path: path.to_string(),
            })?;
        Ok(jotra_core::open_context::heading_line(&text.text, heading))
    }

    fn note_summary(&self, path: &str) -> Result<NoteSummary, HostError> {
        self.permit(Capability::ReadNote)?;
        let file = self.note_file(path)?;

        let bytes = std::fs::metadata(&file)
            .map_err(|_| HostError::Unreadable {
                path: path.to_string(),
            })?
            .len();
        let key = notes_index::index_key(&file);
        Ok(NoteSummary {
            name: jotra_core::notes::note_display_name(&key),
            path: key,
            bytes,
        })
    }

    fn search_notes(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<NoteHit>, HostError> {
        self.permit(Capability::SearchNotes)?;
        let index = self.index()?;

        let Some(planned) = jotra_core::search::plan_search(query) else {
            return Ok(Vec::new());
        };
        let hits = index
            .search(&planned, offset, limit)
            .map_err(|_| HostError::IndexUnavailable)?;

        Ok(hits
            .into_iter()
            .map(|hit| {
                let path = hit.path.unwrap_or_default();
                NoteHit {
                    name: jotra_core::notes::note_display_name(&path),
                    path,
                    line: hit.line,
                    excerpt: hit
                        .snippet
                        .into_iter()
                        .map(|segment| segment.text)
                        .collect(),
                }
            })
            .collect())
    }

    fn note_links(&self, path: &str) -> Result<Vec<NoteLink>, HostError> {
        self.permit(Capability::ReadIndex)?;
        let index = self.index()?;
        let key = self.note_key(path)?;

        let rows = index
            .links_from(&key)
            .map_err(|_| HostError::IndexUnavailable)?;
        Ok(rows
            .into_iter()
            .map(|row| NoteLink {
                target: row.to_target,
                resolved_path: row.to_path,
                kind: row.kind,
                line: row.line,
                column: row.col,
            })
            .collect())
    }

    fn note_backlinks(&self, path: &str) -> Result<Vec<NoteBacklink>, HostError> {
        self.permit(Capability::ReadIndex)?;
        let index = self.index()?;
        let key = self.note_key(path)?;

        let rows = index
            .backlinks(&key)
            .map_err(|_| HostError::IndexUnavailable)?;
        Ok(rows
            .into_iter()
            .map(|row| NoteBacklink {
                from_path: row.from_path,
                from_name: row.from_name,
                target: row.to_target,
                alias: row.alias,
                kind: row.kind,
                line: row.line,
                column: row.col,
                context: row.context,
                certainty: row.certainty.as_str().to_string(),
                candidates: row.candidates,
            })
            .collect())
    }

    fn note_facts(&self, path: &str) -> Result<NoteFacts, HostError> {
        self.permit(Capability::ReadIndex)?;
        let facts = self.facts(path)?;
        Ok(NoteFacts {
            properties: facts.properties,
            tags: facts.tags,
        })
    }

    fn folder_tags(&self) -> Result<Vec<FolderTag>, HostError> {
        self.permit(Capability::ReadIndex)?;
        let index = self.index()?;
        let rows = index.all_tags().map_err(|_| HostError::IndexUnavailable)?;
        Ok(rows
            .into_iter()
            .map(|(tag, notes)| FolderTag { tag, notes })
            .collect())
    }

    fn folder_index(&self) -> Result<Vec<IndexEntry>, HostError> {
        self.permit(Capability::ReadIndex)?;
        let index = self.index()?;
        let rows = index
            .folder_index()
            .map_err(|_| HostError::IndexUnavailable)?;
        Ok(rows
            .into_iter()
            .map(|row| IndexEntry {
                title: row
                    .title
                    .unwrap_or_else(|| jotra_core::notes::note_display_name(&row.path)),
                path: row.path,
                bytes: row.bytes,
                tags: row.tags,
                links: row.links,
            })
            .collect())
    }

    fn write_note(
        &self,
        path: &str,
        content: &str,
        last_known: LastKnown,
        origin: WriteOrigin,
    ) -> Result<WriteReceipt, HostError> {
        self.permit(Capability::WriteNote)?;
        let file = self.writable_note_file(path)?;
        let key = notes_index::index_key(&file);
        let expected = self.expected(path, &key, last_known)?;
        // Asked before the read below, because the read is what would pull an
        // evicted file down (ADR-028 section 5). The guard asks the same
        // question, and asking it here is what lets the state below be read
        // once and handed over rather than read again inside it.
        if is_not_downloaded(dataless_flags(&file)) {
            return Err(HostError::NotDownloaded {
                path: path.to_string(),
            });
        }
        // The bytes are read once: the state the guard compares is taken from
        // them, the encoding the text is written in is theirs, and a held
        // write shows them.
        let held = if self.review.is_some() {
            read_held_note(path, &file)?
        } else {
            read_disk_state_and_bytes(&file).map_err(|_| HostError::Unreadable {
                path: path.to_string(),
            })?
        };
        let on_disk = held.as_ref().map(|(state, _)| *state);
        let held = held.map(|(_, read)| read);
        let text = held.as_deref().and_then(|read| self.text_of(&file, read));
        // The whole text is replaced, so a new file, one that is binary and a
        // UTF-8 file with damaged sequences take it in UTF-8.
        let encoding = text
            .as_ref()
            .map_or_else(TextEncoding::utf8, |text| text.encoding);
        let written = encoded(path, content, encoding)?;
        // Asked only for a write that would land: one the guard is about to
        // refuse, or one that leaves the file as it is, holds nothing.
        let current = expected.is_none_or(|hash| on_disk.map(|state| state.hash) == Some(hash));
        let unchanged = held.as_deref() == Some(&*written);
        // Refused here rather than by the guard, which writes a missing file
        // and sets refused text beside the note: a held write reaches the
        // folder only as the person applied it.
        if self.review.is_some() && !current && !unchanged {
            return Err(HostError::Conflict {
                path: path.to_string(),
                conflict_copy: None,
            });
        }
        if current && !unchanged {
            self.reviewed(path, &file, || match &held {
                Some(read) => ProposedChange::Edit {
                    before: text.map_or_else(
                        || String::from_utf8_lossy(read).into_owned(),
                        |text| text.text.into_owned(),
                    ),
                    after: content.to_string(),
                },
                None => ProposedChange::Create {
                    after: content.to_string(),
                },
            })?;
        }
        // With a digest, only that is compared: the guard reads neither the
        // length nor the modification time, and a caller that read the note
        // over a wire knows neither about the file it read. For an overwrite,
        // what the file holds now stands in, which is the same thing as having
        // no expectation and also lets a write of the text the note already
        // holds be recognised and skipped.
        let last_known = match expected {
            Some(hash) => Some(DiskState {
                hash,
                size: 0,
                mtime: None,
            }),
            None => on_disk,
        };
        let LandedWrite {
            outcome,
            version_kept,
        } = self
            .write_guarded(
                &file,
                &written,
                last_known,
                on_disk,
                self.on_conflict(),
                origin,
            )
            .map_err(|error| write_error(path, error))?;
        // Landed or already there, the note now holds the caller's text, which
        // is what the next write from this host is compared with.
        self.saw(&key, outcome.disk_state.hash);
        self.tell_tab(&file, &written, encoding);
        Ok(WriteReceipt {
            path: key,
            bytes: outcome.disk_state.size,
            hash: digest_hex(outcome.disk_state.hash),
            // The guard leaves a file that already holds the incoming bytes
            // alone. Reporting that as a write is what lets a caller tell
            // somebody their change landed when nothing happened.
            changed: outcome.decision != jotra_core::notes::guard::SaveDecision::AlreadyIdentical,
            version_kept,
        })
    }

    fn replace_note(
        &self,
        path: &str,
        content: &str,
        last_known: LastKnown,
        origin: WriteOrigin,
    ) -> Result<WriteReceipt, HostError> {
        self.permit(Capability::WriteNote)?;
        let file = self.writable_note_file(path)?;
        let key = notes_index::index_key(&file);
        let expected = self.expected(path, &key, last_known)?;
        // Asked before the read below, because the read is what would pull an
        // evicted file down (ADR-028 section 5).
        if is_not_downloaded(dataless_flags(&file)) {
            return Err(HostError::NotDownloaded {
                path: path.to_string(),
            });
        }
        let bytes = std::fs::metadata(&file)
            .map_err(|_| HostError::NotFound {
                path: path.to_string(),
            })?
            .len();
        if bytes > MAX_NOTE_BYTES {
            return Err(HostError::TooLarge {
                path: path.to_string(),
                bytes,
            });
        }
        let read = std::fs::read(&file).map_err(|_| HostError::Unreadable {
            path: path.to_string(),
        })?;
        let decoded = self
            .text_of(&file, &read)
            .ok_or_else(|| HostError::NotText {
                path: path.to_string(),
            })?;
        let shaped = jotra_core::notes::line_ending::in_shape_of(&decoded.text, content);
        let written = encoded(path, &shaped, decoded.encoding)?.into_owned();
        let on_disk = DiskState {
            hash: jotra_core::hash::sha256_bytes(&read),
            size: read.len() as u64,
            mtime: std::fs::metadata(&file)
                .ok()
                .and_then(|m| m.modified().ok()),
        };
        if expected.is_none_or(|hash| hash == on_disk.hash) && read != written {
            self.reviewed(path, &file, || ProposedChange::Edit {
                before: decoded.text.to_string(),
                after: shaped.to_string(),
            })?;
        }
        // With a digest, only that is compared, as `write_note` compares it.
        let last_known = match expected {
            Some(hash) => DiskState {
                hash,
                size: 0,
                mtime: None,
            },
            None => on_disk,
        };
        let LandedWrite {
            outcome,
            version_kept,
        } = self
            .write_guarded(
                &file,
                &written,
                Some(last_known),
                Some(on_disk),
                self.on_conflict(),
                origin,
            )
            .map_err(|error| write_error(path, error))?;
        self.saw(&key, outcome.disk_state.hash);
        self.tell_tab(&file, &written, decoded.encoding);
        Ok(WriteReceipt {
            path: key,
            bytes: outcome.disk_state.size,
            hash: digest_hex(outcome.disk_state.hash),
            changed: outcome.decision != jotra_core::notes::guard::SaveDecision::AlreadyIdentical,
            version_kept,
        })
    }

    fn append_note(
        &self,
        path: &str,
        text: &str,
        origin: WriteOrigin,
    ) -> Result<WriteReceipt, HostError> {
        self.permit(Capability::WriteNote)?;
        let file = self.writable_note_file(path)?;
        // Asked before the read below, because the read is what would pull an
        // evicted file down (ADR-028 section 5).
        if is_not_downloaded(dataless_flags(&file)) {
            return Err(HostError::NotDownloaded {
                path: path.to_string(),
            });
        }
        let Some(entry) = jotra_core::capture::capture_entry(text) else {
            let state =
                read_disk_state(&file)
                    .ok()
                    .flatten()
                    .ok_or_else(|| HostError::Unreadable {
                        path: path.to_string(),
                    })?;
            return Ok(WriteReceipt {
                path: notes_index::index_key(&file),
                bytes: state.size,
                hash: digest_hex(state.hash),
                changed: false,
                version_kept: false,
            });
        };
        for _ in 0..APPEND_ATTEMPTS {
            if let Some(receipt) = self.try_append(path, &file, &entry, &origin)? {
                return Ok(receipt);
            }
        }
        Err(HostError::Conflict {
            path: path.to_string(),
            conflict_copy: None,
        })
    }

    fn replace_in_note(
        &self,
        path: &str,
        old: &str,
        new: &str,
        origin: WriteOrigin,
    ) -> Result<PassageReceipt, HostError> {
        self.permit(Capability::WriteNote)?;
        let file = self.writable_note_file(path)?;
        if old.is_empty() {
            return Err(HostError::PassageEmpty {
                path: path.to_string(),
            });
        }
        // Asked before the read below, because the read is what would pull an
        // evicted file down (ADR-028 section 5).
        if is_not_downloaded(dataless_flags(&file)) {
            return Err(HostError::NotDownloaded {
                path: path.to_string(),
            });
        }
        for _ in 0..APPEND_ATTEMPTS {
            if let Some(receipt) = self.try_replace(path, &file, old, new, &origin)? {
                return Ok(receipt);
            }
        }
        Err(HostError::Conflict {
            path: path.to_string(),
            conflict_copy: None,
        })
    }

    fn create_note(
        &self,
        name: &str,
        content: &str,
        origin: WriteOrigin,
    ) -> Result<WriteReceipt, HostError> {
        self.permit(Capability::CreateNote)?;
        // A name that spells a text format keeps it, as `jotra new` and the
        // window's own New File do (ADR-041 §2): `Plan.md` is not `Plan.md.txt`.
        let (stem, extension) =
            jotra_core::notes::requested_note_name(name, self.default_extension.as_str())
                .ok_or(HostError::NameEmpty)?;
        self.reviewed(
            name,
            &self.notes_root.join(format!("{stem}.{extension}")),
            || ProposedChange::Create {
                after: content.to_string(),
            },
        )?;
        // The dedupe is what a person who asked for a new note wants and the
        // wrong answer for a program: a caller that asked for `Launch` and got
        // `Launch 2` has put its text in a note it did not name. The facade
        // holds the folding rule for what "taken" means, so it is asked rather
        // than second-guessed: a check here against the exact path would be the
        // filesystem's answer, and a case-sensitive volume folds nothing.
        let minted = create_note_guarded(
            CreateNote {
                notes_root: &self.notes_root,
                stem: &stem,
                extension,
                content,
                origin,
                on_taken_name: TakenName::Refuse,
                // A note that did not exist has no earlier text to keep.
                history: None,
                lock: self.write_lock.as_ref(),
            },
            None,
        )
        .map_err(|error| write_error(name, error))?;
        // Read back rather than hashed here: the facade lands a minted note as
        // LF, so what the caller handed in is not always what the file holds.
        let state =
            read_disk_state(&minted)
                .ok()
                .flatten()
                .ok_or_else(|| HostError::Unwritable {
                    path: name.to_string(),
                })?;
        let key = notes_index::index_key(&minted);
        self.saw(&key, state.hash);
        Ok(WriteReceipt {
            path: key,
            bytes: state.size,
            hash: digest_hex(state.hash),
            // A note that did not exist a moment ago holds new bytes.
            changed: true,
            version_kept: false,
        })
    }

    fn rename_note(
        &self,
        path: &str,
        new_name: &str,
        origin: WriteOrigin,
    ) -> Result<RenameReceipt, HostError> {
        self.permit(Capability::RenameNote)?;
        let file = self.writable_note_file(path)?;
        // Maps a separator to a space, so a new name that spells a path names a
        // file in the folder the note is already in and cannot walk out of it.
        let stem = jotra_core::notes::rename_stem(&file, new_name).ok_or(HostError::NameEmpty)?;
        // Asked before the read below, because the read is what would pull an
        // evicted file down (ADR-028 section 5).
        if is_not_downloaded(dataless_flags(&file)) {
            return Err(HostError::NotDownloaded {
                path: path.to_string(),
            });
        }
        let last_known = read_disk_state(&file).map_err(|_| HostError::Unreadable {
            path: path.to_string(),
        })?;
        let bytes = last_known.map_or(0, |state| state.size);
        self.reviewed(path, &file, || ProposedChange::Rename {
            to: match file.extension() {
                Some(extension) => format!("{stem}.{}", extension.to_string_lossy()),
                None => stem.to_string(),
            },
        })?;
        let moved = crate::note_ops::rename_note(
            &file, &stem, last_known, origin,
            // No ignore stamp, for the reason `write_note` gives.
            None,
        )
        .map_err(|error| write_error(path, error))?;
        let new_key = notes_index::index_key(&moved);
        let previous_key = notes_index::index_key(&file);
        // A rename moves no byte, so what was seen at the old path is what the
        // note holds at the new one.
        {
            let mut seen = self.seen();
            if let Some(digest) = seen.remove(&previous_key) {
                seen.insert(new_key.clone(), digest);
            }
        }
        Ok(RenameReceipt {
            path: new_key,
            previous_path: previous_key,
            bytes,
        })
    }
}

/// A storage refusal as the surface's own, naming the path the caller wrote.
///
/// The digest the guard carries and the folder it names are the app's own
/// spellings of this machine, and neither is in the answer.
fn write_error(path: &str, error: StorageError) -> HostError {
    match error {
        StorageError::SourceChangedOnDisk { conflict_copy, .. } => HostError::Conflict {
            path: path.to_string(),
            conflict_copy,
        },
        StorageError::SourceNotDownloaded { .. } => HostError::NotDownloaded {
            path: path.to_string(),
        },
        StorageError::SourceRemoved { .. } => HostError::NotFound {
            path: path.to_string(),
        },
        StorageError::NoteNameEmpty => HostError::NameEmpty,
        StorageError::NoteNameTaken { name, .. } => HostError::NameTaken { name },
        _ => HostError::Unwritable {
            path: path.to_string(),
        },
    }
}

/// Opens the index read-only, or `None` when there is nothing to open.
///
/// The schema check is `jotra`'s: a database older than this build, or one
/// missing a migration below the highest it records, has columns a read may not
/// find, and a newer one was written by a build that knows more. Each is the
/// same situation to a caller as an absent one, and none is repaired here.
fn open_index(db_path: &Path) -> Option<NotesIndexStore> {
    if !db_path.is_file() {
        return None;
    }
    let store = NotesIndexStore::open_read_only(db_path).ok()?;
    let is_current = store.schema_version().ok()? == binary_schema_version()
        && store.pending_schema_versions().ok()?.is_empty();
    is_current.then_some(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use tempfile::TempDir;

    fn seed(root: &Path, names: &[&str]) {
        for name in names {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().expect("a parent")).expect("a folder");
            std::fs::write(&path, "text").expect("a file");
        }
    }

    /// The folders a listing has the name of and has not read, in order.
    fn unread<'f>(files: &'f FilesByPath<'_>) -> Vec<&'f str> {
        let mut folders: Vec<&str> = files
            .upcoming
            .iter()
            .filter(|Reverse(next)| next.is_folder())
            .map(|Reverse(next)| next.relative.as_str())
            .collect();
        folders.sort_unstable();
        folders
    }

    #[test]
    fn a_page_reads_no_folder_before_its_cursor_and_none_after_its_last_file() {
        let dir = TempDir::new().expect("temp dir");
        seed(
            dir.path(),
            &[
                "Archive/Old.md",
                "Ideas/One.md",
                "Ideas/Past/Two.md",
                "Ideas/Three.md",
                "Projects/Plan.md",
            ],
        );

        let mut files = FilesByPath::new(dir.path(), Some("Ideas/Past/Two.md"), &MountedDisks);
        assert_eq!(unread(&files), ["Ideas/", "Projects/"]);

        let first = files.next().expect("a file after the cursor");
        assert_eq!(first.relative, "Ideas/Three.md");
        assert_eq!(unread(&files), ["Projects/"]);
    }

    /// The index and the listing agree on which notes there are.
    #[test]
    fn a_listing_reaches_the_text_files_the_notes_walk_reaches() {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();
        seed(
            root,
            &[
                ".DS_Store/Note.md",
                ".git/Head.md",
                ".gitignore",
                ".hidden/Note.md",
                ".hidden.md",
                ".jotra-tmp-a1b2c3.md",
                ".obsidian/Workspace.md",
                ".Obsidian copy/Workspace.md",
                ".tmpfolder/Note.md",
                "Draft.MD",
                "Draft.md~",
                "Folder.md/Inside.txt",
                "Folder.md copy.md",
                "Notes/.trash/Old.md",
                "Notes/Plan.markdown",
                "diagram.png",
                "vendor/build/Acme.text",
            ],
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("Notes"), root.join("Linked")).expect("a link");
            std::os::unix::fs::symlink(root.join("Draft.MD"), root.join("Link.md"))
                .expect("a link");
        }
        let mut walked: Vec<String> = notes_index::build_notes_walk(root)
            .build()
            .flatten()
            .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
            .filter(|entry| has_text_extension(entry.path()))
            .filter_map(|entry| relative_slug(root, entry.path()))
            .collect();
        walked.sort_unstable();

        let listed: Vec<String> = FilesByPath::new(root, None, &MountedDisks)
            .map(|file| file.relative)
            .collect();

        assert_eq!(listed, walked);
        assert_eq!(listed.len(), 8, "{listed:?}");
    }

    /// Names as a disk lists them that takes every letter apart.
    const LISTED_APART: &[&str] = &[
        "E\u{301}clair.md",
        "Lost;.md",
        "Re\u{301}union/Plan.md",
        "Re\u{301}union/E\u{301}te\u{301}.md",
        "Rome.md",
        "Zebra.md",
        "\u{627}\u{654}\u{641}\u{643}\u{627}\u{631}.md",
    ];

    /// The paths of [`LISTED_APART`] as that disk resolves them, in order.
    const RESOLVED: &[&str] = &[
        "Lost;.md",
        "Rome.md",
        "R\u{e9}union/Plan.md",
        "R\u{e9}union/\u{c9}t\u{e9}.md",
        "Zebra.md",
        "\u{c9}clair.md",
        "\u{623}\u{641}\u{643}\u{627}\u{631}.md",
    ];

    /// That disk, with the names it was asked about. It does not find the lost
    /// one by the name it lists.
    #[derive(Default)]
    struct ListsApart {
        asked: RefCell<Vec<String>>,
    }

    impl Disks for ListsApart {
        fn resolve_as_listed(&self, _folder: &Path) -> bool {
            false
        }

        fn resolved_name(&self, listed: &Path) -> Option<String> {
            let mut name = listed.file_name()?.to_str()?.to_string();
            self.asked.borrow_mut().push(name.clone());
            if name.starts_with("Lost") {
                return None;
            }
            for (apart, letter) in [
                ("E\u{301}", "\u{c9}"),
                ("e\u{301}", "\u{e9}"),
                ("\u{627}\u{654}", "\u{623}"),
            ] {
                name = name.replace(apart, letter);
            }
            Some(name)
        }
    }

    fn open_folder(dir: &TempDir) -> NoteHostImpl<'static> {
        NoteHostImpl::open(
            dir.path(),
            None,
            [Capability::ListNotes].into_iter().collect(),
            FileExtension::Md,
        )
        .expect("open the host")
    }

    /// The path under the folder of each note listed on that disk.
    fn listed_there(
        host: &NoteHostImpl<'_>,
        prefix: Option<&str>,
        after: Option<&str>,
        limit: usize,
    ) -> Vec<String> {
        host.list_notes_on(&ListsApart::default(), prefix, after, limit, &file_length)
            .into_iter()
            .map(|note| {
                assert_eq!(note.bytes, 4, "{}", note.path);
                relative_slug(host.notes_root(), Path::new(&note.path)).expect("a note")
            })
            .collect()
    }

    #[test]
    fn a_name_listed_apart_is_ordered_and_answered_as_its_path_resolves() {
        let dir = TempDir::new().expect("temp dir");
        seed(dir.path(), LISTED_APART);
        let host = open_folder(&dir);

        assert_eq!(listed_there(&host, None, None, usize::MAX), RESOLVED);
        for (at, after) in RESOLVED.iter().enumerate() {
            for size in [1, 2, usize::MAX] {
                let rest = &RESOLVED[at + 1..];
                assert_eq!(
                    listed_there(&host, None, Some(after), size),
                    rest[..rest.len().min(size)],
                    "{size} after {after}"
                );
            }
        }
    }

    #[test]
    fn a_folder_is_listed_by_its_name_apart_and_as_it_resolves() {
        let dir = TempDir::new().expect("temp dir");
        seed(dir.path(), LISTED_APART);
        let host = open_folder(&dir);

        for prefix in ["R\u{e9}union/", "Re\u{301}union/"] {
            assert_eq!(
                listed_there(&host, Some(prefix), None, usize::MAX),
                RESOLVED[2..4],
                "{prefix}"
            );
        }
    }

    /// Files whose names can be listed apart, and some that cannot.
    const SOME_APART: &[&str] = &[
        "Archive/E\u{301}te\u{301}.md",
        "Notes/Re\u{301}sume\u{301}.md",
        "Re\u{301}sume\u{301}.md",
        "Re\u{301}sume\u{301}.png",
        "Zebra.md",
        "\u{623}\u{641}\u{643}\u{627}\u{631}.md",
        "\u{dc}bung.md",
    ];

    #[test]
    fn only_a_name_that_can_be_listed_apart_is_asked_about() {
        let dir = TempDir::new().expect("temp dir");
        seed(dir.path(), SOME_APART);
        let disk = ListsApart::default();

        let page: Vec<String> = FilesByPath::new(dir.path(), Some("Archive0"), &disk)
            .map(|file| file.relative)
            .take(2)
            .collect();

        assert_eq!(page, ["Notes/R\u{e9}sum\u{e9}.md", "R\u{e9}sum\u{e9}.md"]);
        let asked = disk.asked.into_inner();
        assert_eq!(
            asked, ["Re\u{301}sume\u{301}.md"; 2],
            "one in each folder read"
        );
    }

    /// A disk that resolves a path to the name its folder lists.
    struct ResolvesAsListed;

    impl Disks for ResolvesAsListed {
        fn resolve_as_listed(&self, _folder: &Path) -> bool {
            true
        }

        fn resolved_name(&self, listed: &Path) -> Option<String> {
            panic!("asked about {}", listed.display());
        }
    }

    #[test]
    fn a_disk_that_resolves_names_as_listed_is_asked_about_none() {
        let dir = TempDir::new().expect("temp dir");
        seed(dir.path(), SOME_APART);

        let listed: Vec<String> = FilesByPath::new(dir.path(), None, &ResolvesAsListed)
            .map(|file| file.relative)
            .collect();

        assert_eq!(
            listed,
            [
                "Archive/E\u{301}te\u{301}.md",
                "Notes/Re\u{301}sume\u{301}.md",
                "Re\u{301}sume\u{301}.md",
                "Zebra.md",
                "\u{dc}bung.md",
                "\u{623}\u{641}\u{643}\u{627}\u{631}.md",
            ]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_mac_resolves_names_as_listed_on_the_kinds_of_disk_it_formats_for_itself() {
        assert!(MountedDisks.resolve_as_listed(Path::new("/Users")));
        for other in ["/dev", "/Users/nobody by this name"] {
            assert!(!MountedDisks.resolve_as_listed(Path::new(other)), "{other}");
        }
    }

    #[test]
    fn a_folder_is_passed_once_no_path_in_it_sorts_after_the_cursor() {
        for (relative, after, passed) in [
            ("Ideas/", "Ideas/", false),
            ("Ideas/", "Ideas/Plan.md", false),
            ("Ideas/", "Ideas", false),
            ("Ideas/", "Ideas.md", false),
            ("Ideas/", "Archive/Old.md", false),
            ("Ideas/", "", false),
            ("Ideas/", "Ideas0", true),
            ("Ideas/", "Plan.md", true),
            ("Ideas/", "ideas/Plan.md", true),
            ("Plan.md", "Plan.md", true),
            ("Plan.md", "Plan.md/", true),
            ("Plan.md", "Plan", false),
            ("Plan.md", "Ideas/", false),
        ] {
            assert_eq!(
                is_passed(relative, after),
                passed,
                "{relative} with the cursor at {after:?}"
            );
        }
    }

    /// A folder whose names cannot be read leaves the rest of the listing.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_read_holds_nothing() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().expect("temp dir");
        seed(dir.path(), &["Closed/Note.md", "Ideas/One.md", "Zebra.md"]);
        let closed = dir.path().join("Closed");
        let set_mode = |mode| {
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode))
                .expect("the folder's mode")
        };

        set_mode(0o000);
        let is_closed = std::fs::read_dir(&closed).is_err();
        let listed: Vec<String> = FilesByPath::new(dir.path(), None, &MountedDisks)
            .map(|file| file.relative)
            .collect();
        set_mode(0o755);

        let expected: &[&str] = if is_closed {
            &["Ideas/One.md", "Zebra.md"]
        } else {
            &["Closed/Note.md", "Ideas/One.md", "Zebra.md"]
        };
        assert_eq!(listed, expected);
    }

    /// A tab that reads the one file it holds in `reads_in`, and the bytes it
    /// was told were written there.
    struct TabOn {
        file: PathBuf,
        reads_in: TextEncoding,
        told: Mutex<Vec<Vec<u8>>>,
    }

    impl OpenFileEncodings for TabOn {
        fn encoding_of(&self, file: &Path, _bytes: &[u8]) -> Option<TextEncoding> {
            (file == self.file).then_some(self.reads_in)
        }

        fn wrote(&self, file: &Path, bytes: &[u8], _encoding: TextEncoding) {
            if file == self.file {
                self.told.lock().expect("told").push(bytes.to_vec());
            }
        }
    }

    /// Windows resolves `C:\notes\Call.md` to `\\?\C:\notes\Call.md`, and no tab
    /// holds its file by that.
    #[test]
    fn a_tab_is_asked_and_told_about_its_file_without_the_windows_prefix() {
        let named = |label: &str| TextEncoding::from_label(label).expect("an encoding");
        let dir = TempDir::new().expect("temp dir");
        let tab = TabOn {
            file: PathBuf::from(r"C:\notes\Call.md"),
            reads_in: named("KOI8-R"),
            told: Mutex::default(),
        };
        let host = open_folder(&dir).with_encodings(Some(&tab));
        let resolved = Path::new(r"\\?\C:\notes\Call.md");
        let bytes = named("windows-1251")
            .encode("Привет! Встретимся завтра утром у метро.\n")
            .expect("Windows-1251 text")
            .into_owned();

        let read = host.text_of(resolved, &bytes).expect("text");
        host.tell_tab(resolved, &bytes, read.encoding);

        assert_eq!(read.encoding, tab.reads_in);
        assert_eq!(*tab.told.lock().expect("told"), [bytes]);
    }
}
