//! Creating, renaming, trashing and copying the files notes live in.
//!
//! A note is managed from inside Jotra and the file follows (ADR-028 §3), so
//! every one of these operations moves a real file in the notes folder. The
//! policy half — what a title becomes, how a collision dedupes — is
//! [`jotra_core::notes`]; this is the half that touches the disk.
//!
//! Two rules hold across the module. A rename goes through the same guard a
//! save does, because a rename that skips it clobbers a file another process
//! created between the check and the move (ADR-028 §5). And a note is never
//! unlinked: [`trash_note`] hands it to the operating system's trash, so a
//! deletion is recoverable by the means the user already knows.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use jotra_core::config::FileExtension;
use jotra_core::hash::Sha256Digest;
use tracing::info;
#[cfg(not(target_os = "macos"))]
use tracing::warn;

use jotra_core::notes::containment::lookup;
use jotra_core::notes::guard::{is_not_downloaded, DiskState};
use jotra_core::notes::identity::FileIdentity;
use jotra_core::notes::links;
use jotra_core::notes::rename::{rewrite_links, Rewrite};
use jotra_core::notes::WriteOrigin;
use jotra_core::text_encoding::decode_file_in;

use crate::atomic::CarriedMetadata;
use crate::buffer_store::{
    dataless_flags, read_disk_state_and_bytes, BeforeWrite, BufferStore, DatalessProbe,
    OpenFileEncodings,
};
use crate::errors::{StorageError, StorageResult, TrashRefusal};
use crate::guarded::{
    check_rename, create_note_guarded, write_note_guarded, ConflictPolicy, CreateNote, DiskRead,
    GuardedWrite, TakenName,
};
use crate::identity::read_identity;
use crate::notes_index::{build_notes_walk, indexes_as_note, names_a_note};
use crate::paths::file_name_only;
use crate::write_lock::WriteLock;

/// Creates an empty note file in `notes_root`, named from `stem` and
/// `extension`.
///
/// `stem` is already sanitised ([`jotra_core::notes::note_file_stem`]); the
/// name is deduped by counter against what the folder holds. `extension` is
/// the caller's configured one ([`jotra_core::config::FilesConfig`]) — this
/// module reads no config, so every mint is told which format it is making
/// (ADR-041 §2). The file exists on return, which is the whole point: a new
/// note is visible in Finder before anything else happens, not on the first
/// keystroke and not at quit (ADR-028 §3).
///
/// # Errors
///
/// [`create_note_guarded`]'s: [`StorageError::NoteNameEmpty`] when `stem`
/// holds nothing, [`StorageError::NoteNameTaken`] when the deduped name is on
/// disk anyway, and [`StorageError::Io`] when the folder cannot be created or
/// the file cannot be written.
pub fn create_note(
    notes_root: &Path,
    stem: &str,
    extension: &str,
    origin: WriteOrigin,
    before_write: BeforeWrite<'_>,
    lock: Option<&WriteLock>,
) -> StorageResult<PathBuf> {
    create_note_guarded(
        CreateNote {
            notes_root,
            stem,
            extension,
            content: "",
            origin,
            on_taken_name: TakenName::Dedupe,
            history: None,
            lock,
        },
        before_write,
    )
}

/// Writes `content` into `notes_root` as a new note named from `stem` and
/// `extension`, leaving the file it came from untouched.
///
/// This is `Save a Copy…`: a note opened from somewhere else earns a place in
/// the notes folder without moving, so the original stays exactly where its
/// owner put it. The copy carries the original's own extension, so a copy of
/// a `.txt` is a `.txt` and the copy reads the way the file it came from did.
///
/// # Errors
///
/// The same as [`create_note`].
pub fn save_copy(
    notes_root: &Path,
    stem: &str,
    extension: &str,
    content: &str,
    origin: WriteOrigin,
    before_write: BeforeWrite<'_>,
    lock: Option<&WriteLock>,
) -> StorageResult<PathBuf> {
    create_note_guarded(
        CreateNote {
            notes_root,
            stem,
            extension,
            content,
            origin,
            on_taken_name: TakenName::Dedupe,
            history: None,
            lock,
        },
        before_write,
    )
}

/// Renames a note to `new_stem`, in its own folder.
///
/// A name that spells its own format takes it: `Groceries.md` on a `.txt`
/// file is `Groceries.md`, because a name ending in a text extension
/// ([`jotra_core::notes::explicit_extension`]) answers the format question the
/// config otherwise answers. Every other name keeps the file's own extension,
/// and a file with no extension keeps none: `Draft.rtf` spells no format Jotra
/// mints, so it is a stem and a `.txt` file renamed to it is `Draft.rtf.txt`.
///
/// `new_stem` is already sanitised. The move is refused rather than performed
/// when the name is empty, when the folder already holds that name, or when
/// the file changed since `last_known` — the same guard a save runs
/// ([`guard_rename`]), because a rename that skips it moves a file whose
/// current contents Jotra has never seen. Unlike a refused save there is no
/// incoming text to set aside, so no dated copy is written and
/// [`StorageError::SourceChangedOnDisk`] carries `conflict_copy: None`.
///
/// `before_write` stamps both the old and the new path before the move. One
/// rename reaches the watcher as a delete of the first plus a create of the
/// second, and an unstamped pair reads as somebody else deleting a note and
/// somebody else adding one.
///
/// The move itself is [`rename_file`]: a rename that refuses to replace a
/// file already at the new name, atomic within one volume. A note inside the
/// notes folder is renamed inside that folder, so the cross-volume case this
/// does not cover cannot arise here; a caller that wants to move a note to
/// another volume needs a copy-then-trash, which is [`save_copy`] plus
/// [`trash_note`].
///
/// A name the disk reads as the file's own is a rename like any other: its name
/// in another case, in another Unicode normalisation or, on a Mac, with `ss`
/// for `ß`. APFS and NTFS hold `Notes.md` and `notes.md` as one file, so the
/// move is made in place rather than refused as a taken name, and the new
/// spelling reaches the disk.
///
/// The stem is [`jotra_core::notes::note_stem_for`] the extension it ends up
/// with, so a Markdown note renamed to `C# notes` is `C notes.md`.
///
/// # Errors
///
/// [`StorageError::NoteNameEmpty`] for a name with nothing in it,
/// [`StorageError::NoteNameTaken`] naming the file already there,
/// [`StorageError::NotAFile`] when a folder is at `from`,
/// [`StorageError::SourceChangedOnDisk`] when the file changed under Jotra,
/// [`StorageError::SourceNotDownloaded`] when its bytes are not on this
/// machine, and [`StorageError::Io`] when the move fails.
pub fn rename_note(
    from: &Path,
    new_stem: &str,
    last_known: Option<DiskState>,
    origin: WriteOrigin,
    before_write: BeforeWrite<'_>,
) -> StorageResult<PathBuf> {
    prepare_rename(from, new_stem, last_known, origin, before_write)?.commit()
}

/// [`rename_note`] up to the move: the name checks, the guard and the stamps,
/// which share one read of the whole file ([`PreparedRename::bytes`]).
///
/// A caller that looks at its rows before the file moves does so between this
/// and [`PreparedRename::commit`], and holds no lock across either: both ask
/// the disk (ADR-047).
///
/// # Errors
///
/// Those of [`rename_note`], except a failed move.
pub fn prepare_rename(
    from: &Path,
    new_stem: &str,
    last_known: Option<DiskState>,
    origin: WriteOrigin,
    before_write: BeforeWrite<'_>,
) -> StorageResult<PreparedRename> {
    prepare_rename_probed(
        from,
        new_stem,
        last_known,
        origin,
        before_write,
        &dataless_flags,
    )
}

/// [`prepare_rename`] for a name that is the whole file name already: the one a
/// person typed for a file outside the notes folder
/// ([`jotra_core::notes::file_name::typed_file_name`]), the one a first line
/// gives, or the one an undone rename puts back.
///
/// Nothing is added to the name and no character of it is changed.
///
/// # Errors
///
/// Those of [`prepare_rename`], and [`StorageError::Io`] of the kind
/// `InvalidInput` for a name that would put the file in another folder.
pub fn prepare_rename_to(
    from: &Path,
    name: &str,
    last_known: Option<DiskState>,
    origin: WriteOrigin,
    before_write: BeforeWrite<'_>,
) -> StorageResult<PreparedRename> {
    prepare_rename_to_probed(
        from,
        name,
        last_known,
        origin,
        before_write,
        &dataless_flags,
    )
}

/// A rename that passed its checks and stamped both names, before the move.
#[must_use = "a prepared rename moves nothing until it is committed"]
pub struct PreparedRename {
    from: PathBuf,
    to: PathBuf,
    /// `false` when the new name is the one the file already has.
    moves: bool,
    /// The file's digest and bytes, when the checks or the stamps read it.
    read: Option<(Sha256Digest, Vec<u8>)>,
    /// Whether both names were stamped with that digest.
    stamped: bool,
}

impl std::fmt::Debug for PreparedRename {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedRename")
            .field("from", &self.from)
            .field("to", &self.to)
            .field("moves", &self.moves)
            .field("stamped", &self.stamped)
            .finish_non_exhaustive()
    }
}

impl PreparedRename {
    /// The path the file has once the rename is committed.
    pub fn to(&self) -> &Path {
        &self.to
    }

    /// What the file held when both names were stamped, or `None` when they
    /// were not: a caller that waits before [`Self::commit`] stamps them again
    /// with it, without reading the file a second time.
    pub fn stamped_digest(&self) -> Option<Sha256Digest> {
        self.read
            .as_ref()
            .filter(|_| self.stamped)
            .map(|(digest, _)| *digest)
    }

    /// The bytes the checks and the stamps read, or `None` when they read
    /// nothing: a file with no record and no stamps, or one whose bytes are not
    /// on this machine.
    pub fn bytes(&self) -> Option<&[u8]> {
        self.read.as_ref().map(|(_, bytes)| bytes.as_slice())
    }

    /// Moves the file and answers where it is now. Only the two names are
    /// touched, never the bytes.
    ///
    /// The move refuses a file that arrived at the new name between the checks
    /// and the move ([`rename_file`]). The answer spells the name as the disk
    /// does, which is how the folder lists the file from now on.
    ///
    /// # Errors
    ///
    /// [`StorageError::NoteNameTaken`] when the new name was taken since the
    /// checks, and [`StorageError::Io`] when the move fails.
    pub fn commit(self) -> StorageResult<PathBuf> {
        if !self.moves {
            return Ok(self.to);
        }
        rename_file(&self.from, &self.to)?;
        Ok(spelled_by_the_disk(self.to))
    }
}

/// Puts the rows of closed tabs that name the file at `from` on `to`, where a
/// rename left it, under the name it has there.
///
/// Recent lists those rows, and the next open of the file brings one back with
/// what it remembers. The row of an open tab is
/// [`BufferStore::rename_to_file`]'s. `updated_at` stays: it records when Jotra
/// last learned what the file holds, and a rename reads nothing into a tab.
///
/// # Errors
///
/// [`StorageError::Database`] when the rows cannot be written, which leaves all
/// of them as they were.
pub fn move_closed_rows(store: &BufferStore, from: &Path, to: &Path) -> StorageResult<()> {
    let name = to.file_name().unwrap_or_default();
    store.connection().execute(
        "UPDATE buffers SET source_path = ?1, title = ?2
         WHERE source_path = ?3 AND status = 'history'",
        rusqlite::params![
            to.to_string_lossy(),
            name.to_string_lossy(),
            from.to_string_lossy()
        ],
    )?;
    Ok(())
}

/// `path` with its name as the disk lists it and its folder as it was given.
///
/// A Mac OS Extended disk stores every name decomposed, so a file renamed to a
/// composed one is listed and resolved under another spelling of it. A link
/// resolves to the name of what it points at, so it keeps the one it was given.
fn spelled_by_the_disk(path: PathBuf) -> PathBuf {
    let is_link = is_symlink(&path);
    let listed = path
        .canonicalize()
        .ok()
        .filter(|_| !is_link)
        .map(|resolved| path.with_file_name(resolved.file_name().unwrap_or_default()));
    match listed {
        Some(listed) if is_same_name(&path, &listed) => listed,
        _ => path,
    }
}

/// [`prepare_rename`], with the filesystem flags read through `dataless`.
fn prepare_rename_probed(
    from: &Path,
    new_stem: &str,
    last_known: Option<DiskState>,
    origin: WriteOrigin,
    before_write: BeforeWrite<'_>,
    dataless: &dyn Fn(&Path) -> Option<u32>,
) -> StorageResult<PreparedRename> {
    let new_stem = new_stem.trim();
    if new_stem.is_empty() {
        return Err(StorageError::NoteNameEmpty);
    }

    let (new_stem, extension) = match jotra_core::notes::explicit_extension(new_stem) {
        Some((stem, extension)) => (stem.trim(), extension.to_string()),
        None => (
            new_stem,
            from.extension()
                .map(|ext| ext.to_string_lossy().into_owned())
                .unwrap_or_default(),
        ),
    };
    let new_stem = jotra_core::notes::note_stem_for(new_stem, &extension)
        .ok_or(StorageError::NoteNameEmpty)?;
    prepare_rename_to_probed(
        from,
        &join_name(&new_stem, &extension),
        last_known,
        origin,
        before_write,
        dataless,
    )
}

/// [`prepare_rename_to`], with the filesystem flags read through `dataless`.
///
/// A file whose bytes are not on this machine is moved unread and unstamped:
/// the stamp fingerprints the bytes, and reading them is the download the move
/// must not cause. The watcher then reports the move as a change it cannot
/// fingerprint, which the index answers without reading either.
fn prepare_rename_to_probed(
    from: &Path,
    name: &str,
    last_known: Option<DiskState>,
    origin: WriteOrigin,
    before_write: BeforeWrite<'_>,
    dataless: &dyn Fn(&Path) -> Option<u32>,
) -> StorageResult<PreparedRename> {
    if name.is_empty() {
        return Err(StorageError::NoteNameEmpty);
    }
    if Path::new(name).file_name() != Some(OsStr::new(name)) {
        return Err(StorageError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "a file name cannot name a folder",
        )));
    }
    let folder = from.parent().ok_or_else(|| StorageError::Consistency {
        message: format!("{} has no folder to be renamed inside", from.display()),
    })?;
    refuse_folder(from)?;
    let to = folder.join(name);

    if is_same_file(from, &to) {
        if from.file_name() == to.file_name() {
            return Ok(PreparedRename {
                from: from.to_path_buf(),
                to,
                moves: false,
                read: None,
                stamped: false,
            });
        }
        // The same file under a name that is not another spelling of its own is
        // a second link to it, which is a taken name.
        if !is_respelling(from, &to) {
            return Err(taken(&to));
        }
    } else {
        refuse_taken(&to)?;
    }

    let not_downloaded = is_not_downloaded(dataless(from));
    let read = match last_known {
        Some(last_known) => {
            if not_downloaded {
                return Err(StorageError::SourceNotDownloaded {
                    path: from.to_string_lossy().into_owned(),
                });
            }
            let read = read_disk_state_and_bytes(from)?;
            check_rename(
                from,
                &last_known,
                read.as_ref().map(|(state, _)| state),
                &origin,
            )?;
            read.map(|(state, bytes)| (state.hash, bytes))
        }
        None if before_write.is_some() && !not_downloaded => std::fs::read(from)
            .ok()
            .map(|bytes| (jotra_core::hash::sha256_bytes(&bytes), bytes)),
        None => None,
    };

    let mut stamped = false;
    if let (Some(stamp), Some((_, bytes))) = (before_write, read.as_ref()) {
        stamp(from, bytes);
        stamp(&to, bytes);
        stamped = true;
    }
    Ok(PreparedRename {
        from: from.to_path_buf(),
        to,
        moves: true,
        read,
        stamped,
    })
}

/// What one file's links did during a rename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkRewrite {
    /// The file was rewritten.
    Written,
    /// Its text reaches the renamed note nowhere, and nothing was written.
    NoLink,
    /// A link reaches the renamed note and the file named here, outside the
    /// candidate list, answers to the same name, so nothing was written.
    NameNotUnique(String),
}

/// Every note under `root` a link naming one of `keys` could reach that the
/// index may not hold.
///
/// The walk is the index's own ([`build_notes_walk`]) under the index's own
/// file test ([`indexes_as_note`]), so the two agree about what a note is and
/// where notes are looked for: a folder the index skips (`.git`, `.obsidian`,
/// `.trash`, `.stfolder`, `.stversions`) holds nothing a link reaches, and a
/// note under `vendor/` or one a `.gitignore` names is as much a note here as
/// it is to the index. A file that is not note text cannot make a name
/// ambiguous — `.git/index` is not a second `index.md`.
///
/// Two gates the index applies are left out, both because they hide a note
/// that is plainly in the folder under the name a link writes. Size: a note
/// over the index's ceiling is still a note on disk. And `is_file`, which is
/// how the index misses a symlinked note rather than a decision it made — so a
/// symlink is followed one step here, though no symlinked folder is descended
/// into. What the target is gets decided from the name alone
/// ([`crate::notes_index::names_a_note`]): the target lies outside the folder
/// this walk was pointed at, and opening it to sniff its bytes is a read of a
/// file nobody named. Whether the symlink is a second note or another name for
/// the renamed one is [`crate::notes_index::index_key`]'s question, which
/// canonicalises.
///
/// `keys` are folded name keys ([`links::candidate_name_keys`]). The name is
/// compared before the note test, which can read a file's bytes, so the walk
/// reads nothing but the folder listing for a file of any other name.
pub fn files_named(root: &Path, keys: &[String]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in build_notes_walk(root).build().flatten() {
        let path = entry.path();
        let names = links::candidate_name_keys(&path.to_string_lossy());
        if !names.iter().any(|name| keys.contains(name)) {
            continue;
        }
        let Some(kind) = entry.file_type() else {
            continue;
        };
        let followed = !kind.is_file();
        if followed && !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let is_note = match followed {
            true => names_a_note(root, path),
            false => indexes_as_note(root, path),
        };
        if is_note {
            found.push(path.to_path_buf());
        }
    }
    found
}

/// Which links a rename counts, and what it writes in their place.
///
/// One value rather than four arguments, because the four are one question:
/// out of everything a link could mean, which of it is the note being renamed.
#[derive(Debug, Clone, Copy)]
pub struct RewriteTarget<'a> {
    /// The renamed note's index key.
    pub target: &'a str,
    /// The name the note is taking.
    pub new_name: &'a str,
    /// Every note a link could reach, as the index spells them.
    pub candidates: &'a [String],
    /// Every file a link could reach that `candidates` does not hold
    /// ([`files_named`]).
    pub unindexed: &'a [String],
}

/// The tab holding a file whose links are rewritten.
#[derive(Clone, Copy)]
pub struct HoldingTab<'a> {
    /// What Jotra last saw the file hold. `None` before the tab's first read,
    /// when "has this changed" has no answer.
    pub last_known: Option<DiskState>,
    /// Says which encoding the tab reads the file in, and hears what was
    /// written to it.
    pub encodings: &'a dyn OpenFileEncodings,
}

/// Rewrites the links in `path` that reach the renamed note, so they name it
/// by its new name.
///
/// [`LinkRewrite::Written`] when the file was written, and the two other
/// answers when nothing was. Every refusal comes
/// back as an error naming this file, because a link left pointing at a name
/// no note has any more is exactly what the caller has to be able to say out
/// loud: a propagation that quietly leaves a file behind is worse than one
/// that says which files it left (spec 627).
///
/// The write goes through [`write_note_guarded`] like every other write this
/// crate makes, so the file is stamped before it is replaced and the watcher
/// does not read Jotra's own edit as somebody else's.
///
/// Three refusals come with it. A file whose bytes are not on this machine is
/// stopped before the read, because the read is what would pull it down
/// (ADR-028 §5). A file that changed since its tab last saw it is stopped by the
/// guard a save runs, and the rewritten text is written beside it as a dated
/// copy, because a propagation that loses a race has to leave its side on disk
/// like every other refusal does (ADR-028 §5). A file the filesystem will not
/// replace — read-only, hard-linked, in a folder that will not take a write —
/// is stopped by the write itself.
///
/// The rewrite is computed before the guard is asked, because the copy a
/// refusal writes is a copy of the rewritten text, and a file no link reaches
/// is answered before either: there is nothing to write and so nothing to
/// lose.
///
/// Which links count is [`rewrite_links`]'s question to answer, note by note,
/// from this file's own key ([`RewriteTarget`]).
///
/// `tab` is the tab holding the file, which is read and written in the encoding
/// the tab reads it in (ADR-049); a file no tab holds (`None`) is read as an
/// open would read it. `dataless` is the eviction probe ([`DatalessProbe`]):
/// `None` asks the filesystem, which is what the app does. `history` is the
/// version store, for the caller that keeps one: a rename propagation rewrites
/// a note nobody has open, so what that note said before is worth keeping.
///
/// # Errors
///
/// [`StorageError::SourceNotDownloaded`], [`StorageError::SourceChangedOnDisk`],
/// [`StorageError::DestinationReadOnly`] and the rest of the write refusals,
/// and [`StorageError::Io`] when the file cannot be read or is not text.
pub fn rewrite_links_in_file(
    path: &Path,
    rename: &RewriteTarget<'_>,
    tab: Option<HoldingTab<'_>>,
    dataless: DatalessProbe<'_>,
    before_write: BeforeWrite<'_>,
    history: Option<&crate::note_history::NoteHistoryStore>,
    lock: Option<&WriteLock>,
) -> StorageResult<LinkRewrite> {
    let flags = match dataless {
        Some(probe) => probe(path),
        None => dataless_flags(path),
    };
    if is_not_downloaded(flags) {
        return Err(StorageError::SourceNotDownloaded {
            path: path.to_string_lossy().into_owned(),
        });
    }

    let bytes = std::fs::read(path)?;
    let reads_in = tab.and_then(|tab| tab.encodings.encoding_of(path, &bytes));
    let decoded = decode_file_in(&bytes, reads_in).ok_or_else(|| {
        StorageError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} is not text", path.display()),
        ))
    })?;
    // A replacement character stands in for bytes the rewrite would write it
    // back over.
    if decoded.replaced {
        return Err(StorageError::NotInEncoding {
            encoding: decoded.encoding,
        });
    }

    let from = crate::notes_index::index_key(path);
    let rewritten = match rewrite_links(
        &decoded.text,
        &from,
        rename.target,
        rename.new_name,
        rename.candidates,
        rename.unindexed,
    ) {
        Rewrite::Rewritten(text) => text,
        Rewrite::NoLink => return Ok(LinkRewrite::NoLink),
        Rewrite::NameNotUnique(other) => return Ok(LinkRewrite::NameNotUnique(other)),
    };
    let written = decoded.encoding.encode(&rewritten)?;

    // The state of the file the rewrite is measured against is read from the
    // bytes the rewrite is built from, not from a second read: two reads of a
    // file something else is writing describe two different files, and the
    // guard would then be answering about the one that was not rewritten.
    let metadata = std::fs::metadata(path).ok();
    let on_disk = DiskState {
        hash: jotra_core::hash::sha256_bytes(&bytes),
        size: metadata
            .as_ref()
            .map(|m| m.len())
            .unwrap_or(bytes.len() as u64),
        mtime: metadata.as_ref().and_then(|m| m.modified().ok()),
    };

    let keep = history.map(|store| crate::guarded::keep_versions(store, path));
    write_note_guarded(
        GuardedWrite {
            target: path,
            bytes: &written,
            last_known: tab.and_then(|tab| tab.last_known),
            on_disk: DiskRead::Read(Some(on_disk)),
            dataless,
            origin: WriteOrigin::RenamePropagation,
            on_conflict: ConflictPolicy::RefuseWithCopy,
            history: keep
                .as_ref()
                .map(|hook| hook as &dyn Fn(crate::guarded::WriteCapture<'_>)),
            lock,
        },
        before_write,
    )?;
    if let Some(tab) = tab {
        tab.encodings.wrote(path, &written, decoded.encoding);
    }
    Ok(LinkRewrite::Written)
}

/// Refuses a path that holds a folder, for an operation aimed at a file.
///
/// A tab goes on naming a path after a folder took the file's place there, and
/// moving that folder would take everything in it along. The entry itself is
/// asked, so a link to a folder is a link.
///
/// # Errors
///
/// [`StorageError::NotAFile`] when `path` is a folder.
pub fn refuse_folder(path: &Path) -> StorageResult<()> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => Err(StorageError::NotAFile {
            path: path.to_path_buf(),
        }),
        _ => Ok(()),
    }
}

/// Moves a note to the operating system's trash.
///
/// Never an unlink: a note the user deleted has to be recoverable the way
/// every other file they delete is, from the Trash, the Recycle Bin or the
/// freedesktop trash folder. The caller deletes the row only after this
/// returns, so a failure here leaves the note both on disk and in Jotra.
///
/// # Errors
///
/// [`StorageError::NoteTrash`] when the platform will not take the file, which
/// a file on a volume with no trash and a file already gone both produce, and
/// [`StorageError::NotAFile`] for a folder.
pub fn trash_note(path: &Path) -> StorageResult<()> {
    match move_to_trash(path, &system_trash) {
        Ok(_) => Ok(()),
        Err(StorageError::TrashRefused { path, message, .. }) => {
            Err(StorageError::NoteTrash { path, message })
        }
        Err(error) => Err(error),
    }
}

/// Hands one file to a trash and answers where it is there, when the trash
/// says. [`system_trash`] is the real one.
pub type HandToTrash<'a> = &'a dyn Fn(&Path) -> StorageResult<Option<PathBuf>>;

/// A file Jotra moved to the trash, and what finds it there again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashedFile {
    /// Where the file was.
    pub path: PathBuf,
    /// Where the trash put it. macOS says; Windows and Linux do not, and are
    /// asked what they hold when the file is wanted back.
    pub place: Option<PathBuf>,
    /// What the filesystem calls the file, which tells it from another one
    /// that took its place in the trash.
    pub identity: Option<FileIdentity>,
}

/// [`trash_note`], answering what finds the file in the trash again
/// ([`put_back`]).
///
/// # Errors
///
/// [`StorageError::NotAFile`] for a folder, [`StorageError::TrashRefused`]
/// when the trash names why it will not take the file and
/// [`StorageError::NoteTrash`] when it does not.
pub fn move_to_trash(path: &Path, hand_over: HandToTrash<'_>) -> StorageResult<TrashedFile> {
    refuse_folder(path)?;
    let before = read_identity(path);
    let place = hand_over(path)?;
    // Read again where it went: a volume with no file ids of its own can give
    // the file another one with the move.
    let identity = place.as_deref().and_then(read_identity).or(before);
    Ok(TrashedFile {
        path: path.to_path_buf(),
        place,
        identity,
    })
}

impl TrashedFile {
    /// Whether the trash still holds the file, and holds the one that went
    /// there.
    pub fn is_in_trash(&self) -> bool {
        self.find().is_some()
    }

    fn find(&self) -> Option<InTrash> {
        let gone = self.identity.as_ref()?;
        let is_this_file =
            |place: &Path| read_identity(place).is_some_and(|identity| identity.is_same_file(gone));
        match &self.place {
            Some(place) => is_this_file(place).then(|| InTrash::at(place.clone())),
            None => find_in_system_trash(&self.path, is_this_file),
        }
    }
}

/// What Jotra kept of a trashed file before it went, to write it again when
/// the trash will not give the file itself back.
#[derive(Clone, Copy)]
pub struct KeptCopy<'a> {
    /// What the file held.
    pub bytes: &'a [u8],
    /// What it carried beside that.
    pub metadata: &'a CarriedMetadata,
}

/// Puts a file Jotra moved to the trash back where it was.
///
/// The file itself is moved back, so it is the same file with everything it
/// carried, and the trash no longer holds it. macOS can refuse to let a file
/// out of the Trash, and the trash can have been emptied: `kept` is then
/// written again ([`restore_trashed`]) and whatever the trash holds stays
/// there. Nothing at the path is ever replaced.
///
/// `before_write` stamps the path with the kept bytes. A file nothing was kept
/// of comes back unstamped, and the watcher reports it as a new one.
///
/// # Errors
///
/// [`StorageError::NoteNameTaken`] when something is at the path now. With
/// nothing kept, [`StorageError::NotInTrash`] when the trash does not hold the
/// file any more and [`StorageError::Io`] when it will not let it go. With
/// something kept, those of [`restore_trashed`].
pub fn put_back(
    trashed: &TrashedFile,
    kept: Option<KeptCopy<'_>>,
    before_write: BeforeWrite<'_>,
    lock: Option<&WriteLock>,
) -> StorageResult<()> {
    let error = match move_back(trashed, kept, before_write) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    let Some(kept) = kept.filter(|_| !matches!(error, StorageError::NoteNameTaken { .. })) else {
        return Err(error);
    };
    info!(
        path = %file_name_only(&trashed.path.to_string_lossy()),
        %error,
        "a trashed file is written again rather than moved back"
    );
    restore_trashed(
        &trashed.path,
        kept.bytes,
        Some(kept.metadata),
        before_write,
        lock,
    )
}

/// Moves a trashed file from the trash to where it was. The move refuses to
/// replace a file, so it needs no lock.
fn move_back(
    trashed: &TrashedFile,
    kept: Option<KeptCopy<'_>>,
    before_write: BeforeWrite<'_>,
) -> StorageResult<()> {
    let path = &trashed.path;
    refuse_taken(path)?;
    let in_trash = trashed.find().ok_or_else(|| StorageError::NotInTrash {
        path: path.to_path_buf(),
    })?;
    std::fs::create_dir_all(folder_of(path)?)?;
    if let (Some(stamp), Some(kept)) = (before_write, kept) {
        stamp(path, kept.bytes);
    }
    in_trash.move_to(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::AlreadyExists => taken(path),
        _ => error.into(),
    })
}

/// Writes a note Jotra moved to the Trash at `path` again, from the bytes the
/// file held when it went.
///
/// The bytes are written as they were, encoding and line endings included, and
/// `metadata` is put on the file once it is there ([`CarriedMetadata::put_on`]);
/// without it the file has what a new file has. Nothing at `path` is ever
/// replaced.
///
/// # Errors
///
/// [`StorageError::NoteNameTaken`] when something is at `path` now, and
/// [`StorageError::Io`] when the folder cannot be created or the file cannot
/// be written.
pub fn restore_trashed(
    path: &Path,
    bytes: &[u8],
    metadata: Option<&CarriedMetadata>,
    before_write: BeforeWrite<'_>,
    lock: Option<&WriteLock>,
) -> StorageResult<()> {
    std::fs::create_dir_all(folder_of(path)?)?;
    refuse_taken(path)?;
    write_note_guarded(
        GuardedWrite {
            target: path,
            bytes,
            last_known: None,
            on_disk: DiskRead::Read(None),
            dataless: None,
            origin: WriteOrigin::Editor,
            on_conflict: ConflictPolicy::RefuseOnly,
            history: None,
            lock,
        },
        before_write,
    )
    .map_err(|error| match error {
        StorageError::SourceChangedOnDisk { .. } => taken(path),
        other => other,
    })?;
    if let Some(metadata) = metadata {
        metadata.put_on(path);
    }
    Ok(())
}

/// The folder a file path is in.
fn folder_of(path: &Path) -> std::io::Result<&Path> {
    path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "a file path with no folder",
        )
    })
}

/// The answer for a path that already holds something.
fn taken(path: &Path) -> StorageError {
    StorageError::NoteNameTaken {
        name: path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        folder: path.parent().map(Path::to_path_buf).unwrap_or_default(),
    }
}

/// Refuses a path that holds anything. `symlink_metadata`, so a link left there
/// counts as taken rather than being followed and written through.
fn refuse_taken(path: &Path) -> StorageResult<()> {
    match path.symlink_metadata() {
        Ok(_) => Err(taken(path)),
        Err(_) => Ok(()),
    }
}

/// A trashed file found in the trash.
struct InTrash {
    place: PathBuf,
    /// The system's record of it, which goes when the file does.
    #[cfg(not(target_os = "macos"))]
    item: Option<trash::TrashItem>,
}

impl InTrash {
    /// A file at `place`, in a trash that keeps no record beside it.
    fn at(place: PathBuf) -> Self {
        Self {
            place,
            #[cfg(not(target_os = "macos"))]
            item: None,
        }
    }

    #[cfg(target_os = "macos")]
    fn move_to(self, to: &Path) -> std::io::Result<()> {
        rename_no_replace(&self.place, to)
    }

    /// `restore_all` is not used: it puts an empty file at `to` first, and
    /// leaves it there when the move fails.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn move_to(self, to: &Path) -> std::io::Result<()> {
        rename_no_replace(&self.place, to)?;
        // The file is out of the trash, so this deletes the record alone.
        if let Some(Err(error)) = self.item.map(|item| trash::os_limited::purge_all([item])) {
            warn!(
                path = %file_name_only(&to.to_string_lossy()),
                %error,
                "the trash kept its record of a file that was put back"
            );
        }
        Ok(())
    }

    /// The Recycle Bin moves the file itself, which also takes its record away.
    /// It replaces a file that arrives at `to` after the caller looked.
    #[cfg(windows)]
    fn move_to(self, to: &Path) -> std::io::Result<()> {
        let Some(item) = self.item else {
            return rename_no_replace(&self.place, to);
        };
        trash::os_limited::restore_all([item]).map_err(|error| match error {
            trash::Error::RestoreCollision { .. } => std::io::ErrorKind::AlreadyExists.into(),
            other => std::io::Error::other(other),
        })?;
        match to.symlink_metadata() {
            Ok(_) => Ok(()),
            Err(_) => Err(std::io::Error::other(
                "the Recycle Bin put the file back somewhere else",
            )),
        }
    }
}

/// The trash of macOS says where it puts a file, and a trash that did not say
/// cannot be searched.
#[cfg(target_os = "macos")]
fn find_in_system_trash(_path: &Path, _is_this_file: impl Fn(&Path) -> bool) -> Option<InTrash> {
    None
}

/// The newest item the system's trash holds under the name of `path` that is
/// the file `is_this_file` knows.
#[cfg(not(target_os = "macos"))]
fn find_in_system_trash(path: &Path, is_this_file: impl Fn(&Path) -> bool) -> Option<InTrash> {
    let name = path.file_name()?;
    let items = trash::os_limited::list()
        .inspect_err(|error| warn!(%error, "the trash could not be listed"))
        .ok()?;
    items
        .into_iter()
        .filter(|item| item.name.eq_ignore_ascii_case(name))
        .filter_map(|item| {
            let place = place_in_trash(&item).filter(|place| is_this_file(place))?;
            Some((item.time_deleted, place, item))
        })
        .max_by_key(|(time_deleted, _, _)| *time_deleted)
        .map(|(_, place, item)| InTrash {
            place,
            item: Some(item),
        })
}

/// Where a Recycle Bin item's file is, which is the name the Recycle Bin knows
/// the item by.
#[cfg(windows)]
fn place_in_trash(item: &trash::TrashItem) -> Option<PathBuf> {
    Some(PathBuf::from(&item.id))
}

/// Where a trash item's file is: `files/NAME` beside the `info/NAME.trashinfo`
/// that is the item's id.
#[cfg(all(unix, not(target_os = "macos")))]
fn place_in_trash(item: &trash::TrashItem) -> Option<PathBuf> {
    let record = Path::new(&item.id);
    let trash = record.parent()?.parent()?;
    Some(trash.join("files").join(record.file_stem()?))
}

/// The operating system's own trash.
///
/// On macOS that is `NSFileManager`, asked directly. Driving Finder over
/// `osascript` sends an Apple Event, and a hardened, notarized build has no
/// `com.apple.security.automation.apple-events` entitlement, so that route
/// either prompts the user for automation permission or fails outright, and
/// the note stays where it is. `NSFileManager` needs no permission and is the
/// only route a shipped build can rely on. The cost is that the Finder's
/// "Put Back" entry may be missing on some systems; the file is in the Trash
/// either way, which is what the promise is.
///
/// # Errors
///
/// [`StorageError::TrashRefused`] when the answer names a cause, and
/// [`StorageError::NoteTrash`] when it does not.
#[cfg(target_os = "macos")]
pub fn system_trash(path: &Path) -> StorageResult<Option<PathBuf>> {
    use objc2_foundation::{NSFileManager, NSURL};

    let target = in_its_real_folder(path).map_err(|error| not_trashed(path, None, &error))?;
    objc2::rc::autoreleasepool(|_| {
        // Foundation reads a path back as text, so one that is not text could
        // name another file.
        let url = target
            .to_str()
            .and_then(NSURL::from_file_path)
            .ok_or_else(|| not_trashed(path, None, &"the path cannot be written as a URL"))?;
        let mut place = None;
        NSFileManager::defaultManager()
            .trashItemAtURL_resultingItemURL_error(&url, Some(&mut place))
            .map_err(|error| {
                let (domain, code) = (error.domain().to_string(), error.code());
                // A locked file is refused with the code a folder's permissions are.
                let is_locked = target
                    .symlink_metadata()
                    .is_ok_and(|metadata| crate::atomic::is_locked(&metadata));
                let refusal = cocoa_refusal(&domain, code).filter(|_| !is_locked);
                let description = error.localizedDescription();
                not_trashed(path, refusal, &format!("{description} ({domain} {code})"))
            })?;
        Ok(place.and_then(|url| url.to_file_path()))
    })
}

/// The operating system's own trash: the Recycle Bin, or the freedesktop trash
/// folder. Neither says where it put the file.
///
/// # Errors
///
/// [`StorageError::TrashRefused`] when the answer names a cause, and
/// [`StorageError::NoteTrash`] when it does not.
#[cfg(not(target_os = "macos"))]
pub fn system_trash(path: &Path) -> StorageResult<Option<PathBuf>> {
    let target = in_its_real_folder(path).map_err(|error| not_trashed(path, None, &error))?;
    match trash::delete(&target) {
        Ok(()) => Ok(None),
        Err(error) => Err(not_trashed(path, refusal_named_by(&error, &target), &error)),
    }
}

/// `path` with its folder resolved and its name as it is, so a link is trashed
/// rather than the file it points at.
fn in_its_real_folder(path: &Path) -> std::io::Result<PathBuf> {
    let name = path.file_name().ok_or(std::io::ErrorKind::InvalidInput)?;
    Ok(folder_of(path)?.canonicalize()?.join(name))
}

/// What a trash that would not take the file at `path` is reported as.
fn not_trashed(
    path: &Path,
    refusal: Option<TrashRefusal>,
    message: &dyn std::fmt::Display,
) -> StorageError {
    let path = path.to_path_buf();
    let message = message.to_string();
    match refusal {
        Some(refusal) => StorageError::TrashRefused {
            path,
            refusal,
            message,
        },
        None => StorageError::NoteTrash { path, message },
    }
}

/// The cause a Foundation error names, by its domain and code.
#[cfg(any(target_os = "macos", test))]
fn cocoa_refusal(domain: &str, code: isize) -> Option<TrashRefusal> {
    // `FoundationErrors.h`.
    const FILE_LOCKING: isize = 255;
    const READ_NO_PERMISSION: isize = 257;
    const WRITE_NO_PERMISSION: isize = 513;
    const WRITE_VOLUME_READ_ONLY: isize = 642;
    const FEATURE_UNSUPPORTED: isize = 3328;

    match (domain, code) {
        ("NSCocoaErrorDomain", FEATURE_UNSUPPORTED) => Some(TrashRefusal::NoTrash),
        ("NSCocoaErrorDomain", FILE_LOCKING) => Some(TrashRefusal::InUse),
        (
            "NSCocoaErrorDomain",
            READ_NO_PERMISSION | WRITE_NO_PERMISSION | WRITE_VOLUME_READ_ONLY,
        ) => Some(TrashRefusal::NotPermitted),
        ("NSPOSIXErrorDomain", code) => {
            let code = i32::try_from(code).ok()?;
            io_refusal(std::io::Error::from_raw_os_error(code).kind())
        }
        _ => None,
    }
}

/// The cause an I/O failure on a file names.
#[cfg(any(unix, test))]
fn io_refusal(kind: std::io::ErrorKind) -> Option<TrashRefusal> {
    use std::io::ErrorKind;
    match kind {
        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => {
            Some(TrashRefusal::NotPermitted)
        }
        ErrorKind::ResourceBusy | ErrorKind::ExecutableFileBusy => Some(TrashRefusal::InUse),
        _ => None,
    }
}

/// The cause the freedesktop trash names. Permission denied on a path other
/// than the file's own is about the trash folder, which is another cause.
#[cfg(all(unix, not(target_os = "macos")))]
fn refusal_named_by(error: &trash::Error, target: &Path) -> Option<TrashRefusal> {
    match error {
        trash::Error::FileSystem { path, source }
            if path == target || source.kind() != std::io::ErrorKind::PermissionDenied =>
        {
            io_refusal(source.kind())
        }
        _ => None,
    }
}

/// The cause the Recycle Bin names.
#[cfg(windows)]
fn refusal_named_by(error: &trash::Error, _target: &Path) -> Option<TrashRefusal> {
    match error {
        trash::Error::Os { code, .. } => shell_refusal(*code),
        _ => None,
    }
}

/// The cause a Windows shell failure names, by its `HRESULT`.
#[cfg(any(windows, test))]
fn shell_refusal(code: i32) -> Option<TrashRefusal> {
    // `sherrors.h`, and the Win32 codes as the shell passes them on.
    const REQUIRES_ELEVATION: u32 = 0x8027_0002;
    const ACCESS_DENIED_SRC: u32 = 0x8027_0021;
    const SHARING_VIOLATION_SRC: u32 = 0x8027_0027;
    const RECYCLE_FORCE_NUKE: u32 = 0x8027_0036;
    const RECYCLE_BIN_NOT_FOUND: u32 = 0x8027_003A;
    const WIN32_ACCESS_DENIED: u32 = 0x8007_0005;
    const WIN32_SHARING_VIOLATION: u32 = 0x8007_0020;
    const WIN32_LOCK_VIOLATION: u32 = 0x8007_0021;

    match code as u32 {
        RECYCLE_FORCE_NUKE | RECYCLE_BIN_NOT_FOUND => Some(TrashRefusal::NoTrash),
        SHARING_VIOLATION_SRC | WIN32_SHARING_VIOLATION | WIN32_LOCK_VIOLATION => {
            Some(TrashRefusal::InUse)
        }
        REQUIRES_ELEVATION | ACCESS_DENIED_SRC | WIN32_ACCESS_DENIED => {
            Some(TrashRefusal::NotPermitted)
        }
        _ => None,
    }
}

/// Moves the file at `from` to `to` without replacing a file already at `to`.
///
/// `renamex_np(RENAME_EXCL)` on macOS, `renameat2(RENAME_NOREPLACE)` on Linux
/// and `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` on Windows: the
/// filesystem itself refuses the move when the name is taken, so a file
/// another process creates there between a check and the move is never
/// replaced. A filesystem that does not support the flag gets a check and a
/// plain rename.
///
/// A `to` that is `from` in another spelling ([`is_respelling`]) names the same
/// file, so the new spelling is written in place: by a plain rename where the
/// filesystem renames a file onto itself, and through a temporary name on
/// Windows.
///
/// # Errors
///
/// [`StorageError::NoteNameTaken`] when `to` holds another file, and
/// [`StorageError::Io`] when the move fails.
pub fn rename_file(from: &Path, to: &Path) -> StorageResult<()> {
    lookup::about_to_ask(from);
    if is_same_file(from, to) && from != to && is_respelling(from, to) {
        return respell(from, to).map_err(StorageError::from);
    }
    match rename_no_replace(from, to) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(taken(to)),
        Err(error) => Err(error.into()),
    }
}

/// Whether the disk finds `from` under the name of `to` in the same folder:
/// its name in another case, in another Unicode normalisation or, on a Mac,
/// with `ss` for `ß`.
///
/// Each link to a file is an entry of its own, and resolves to its own name. A
/// symlink resolves to the name of what it points at, so two are compared by
/// name.
fn is_respelling(from: &Path, to: &Path) -> bool {
    if from.parent() != to.parent() {
        return false;
    }
    if is_symlink(from) || is_symlink(to) {
        return is_same_name(from, to);
    }
    match (from.canonicalize(), to.canonicalize()) {
        (Ok(from), Ok(to)) => from == to,
        _ => false,
    }
}

fn is_symlink(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.is_symlink())
}

/// Whether two file names differ in case or Unicode normalisation alone.
fn is_same_name(a: &Path, b: &Path) -> bool {
    let key = |path: &Path| {
        path.file_name()
            .map(|name| links::name_key(&name.to_string_lossy()))
    };
    key(a) == key(b)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from_c = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to_c = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both arguments are NUL-terminated strings that outlive the call.
    let status = unsafe { libc::renamex_np(from_c.as_ptr(), to_c.as_ptr(), libc::RENAME_EXCL) };
    if status == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    // exFAT, FAT and some network volumes do not take the flag.
    match error.raw_os_error() {
        Some(libc::ENOTSUP | libc::EINVAL) => checked_rename(from, to),
        _ => Err(error),
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from_c = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to_c = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both paths are NUL-terminated strings that outlive the call, and
    // AT_FDCWD resolves them as given.
    let status = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from_c.as_ptr(),
            libc::AT_FDCWD,
            to_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if status == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EINVAL | libc::ENOSYS) => checked_rename(from, to),
        _ => Err(error),
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVE_FILE_FLAGS};
    let wide = |path: &Path| -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let (from, to) = (
        wide(&crate::paths::for_a_direct_call(from)),
        wide(&crate::paths::for_a_direct_call(to)),
    );
    crate::atomic::retry_while_in_use(
        || {
            // SAFETY: both buffers are NUL-terminated UTF-16 that outlive the call.
            unsafe {
                MoveFileExW(
                    PCWSTR(from.as_ptr()),
                    PCWSTR(to.as_ptr()),
                    MOVE_FILE_FLAGS(0),
                )
            }
            .map_err(|error| std::io::Error::from_raw_os_error(error.code().0 & 0xFFFF))
        },
        |attempt| std::thread::sleep(crate::atomic::persist_retry_delay(attempt)),
    )
}

#[cfg(not(any(
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu"),
    windows
)))]
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    checked_rename(from, to)
}

/// A check, then a plain rename, for a filesystem with no exclusive rename.
#[cfg(not(windows))]
fn checked_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    if to.symlink_metadata().is_ok() {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
    }
    std::fs::rename(from, to)
}

/// Writes the new spelling of a file's own name.
#[cfg(not(windows))]
fn respell(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

/// Writes the new spelling of a file's own name through a temporary name, so
/// the directory entry is replaced rather than renamed onto itself.
#[cfg(windows)]
fn respell(from: &Path, to: &Path) -> std::io::Result<()> {
    let folder = to.parent().unwrap_or_else(|| Path::new("."));
    let through = folder.join(format!(".jotra-rename-{}", uuid::Uuid::new_v4().simple()));
    rename_no_replace(from, &through)?;
    if let Err(error) = rename_no_replace(&through, to) {
        let _ = rename_no_replace(&through, from);
        return Err(error);
    }
    Ok(())
}

/// Whether both paths name the same file, which a rename that only changes
/// case does on a case-insensitive filesystem.
///
/// Comparing the canonical forms is what tells `Notes.md` renamed to
/// `notes.md` apart from a genuine collision: APFS and NTFS report the
/// destination as existing in both cases.
#[cfg(unix)]
fn is_same_file(from: &Path, to: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    if from == to {
        return true;
    }
    match (std::fs::metadata(from), std::fs::metadata(to)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// [`is_same_file`] where there is no inode to compare. `canonicalize` returns
/// the name the filesystem holds rather than the one that was asked for, so
/// two spellings of one file resolve to the same string.
#[cfg(not(unix))]
fn is_same_file(from: &Path, to: &Path) -> bool {
    if from == to {
        return true;
    }
    match (std::fs::canonicalize(from), std::fs::canonicalize(to)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn join_name(stem: &str, extension: &str) -> String {
    if extension.is_empty() {
        stem.to_string()
    } else {
        format!("{stem}.{extension}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jotra_core::notes::guard::SF_DATALESS;
    use std::cell::RefCell;

    /// [`rename_note`], with the filesystem flags read through `dataless` so
    /// a test can stand in for a file whose bytes are not on this machine.
    fn rename_note_probed(
        from: &Path,
        new_stem: &str,
        last_known: Option<DiskState>,
        origin: WriteOrigin,
        before_write: BeforeWrite<'_>,
        dataless: &dyn Fn(&Path) -> Option<u32>,
    ) -> StorageResult<PathBuf> {
        prepare_rename_probed(from, new_stem, last_known, origin, before_write, dataless)?.commit()
    }

    #[test]
    fn a_placeholder_is_renamed_without_being_stamped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let from = dir.path().join("Evicted.md");
        std::fs::write(&from, "text the provider holds").expect("seed");
        let stamped = RefCell::new(Vec::new());
        let stamp = |path: &Path, _: &[u8]| stamped.borrow_mut().push(path.to_path_buf());

        let to = rename_note_probed(
            &from,
            "Moved",
            None,
            WriteOrigin::Editor,
            Some(&stamp),
            &|_| Some(SF_DATALESS),
        )
        .expect("rename");

        assert_eq!(to, dir.path().join("Moved.md"));
        assert!(to.exists() && !from.exists());
        assert!(stamped.borrow().is_empty(), "stamping reads the bytes");
    }

    #[test]
    fn a_downloaded_file_is_stamped_at_both_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let from = dir.path().join("Here.md");
        std::fs::write(&from, "local text").expect("seed");
        let stamped = RefCell::new(Vec::new());
        let stamp = |path: &Path, _: &[u8]| stamped.borrow_mut().push(path.to_path_buf());

        let to = rename_note_probed(
            &from,
            "There",
            None,
            WriteOrigin::Editor,
            Some(&stamp),
            &|_| None,
        )
        .expect("rename");

        assert_eq!(*stamped.borrow(), vec![from, to]);
    }

    #[test]
    fn a_guarded_rename_keeps_the_one_read_its_guard_and_stamps_share() {
        let dir = tempfile::tempdir().expect("tempdir");
        let from = dir.path().join("Kept.md");
        std::fs::write(&from, "guarded text").expect("seed");
        let (last_known, _) = read_disk_state_and_bytes(&from)
            .expect("read")
            .expect("the file is there");
        let stamped = RefCell::new(Vec::new());
        let stamp = |path: &Path, bytes: &[u8]| {
            stamped
                .borrow_mut()
                .push((path.to_path_buf(), bytes.to_vec()))
        };

        let prepared = prepare_rename_probed(
            &from,
            "Moved",
            Some(last_known),
            WriteOrigin::Editor,
            Some(&stamp),
            &|_| None,
        )
        .expect("prepare");

        assert_eq!(prepared.bytes(), Some(&b"guarded text"[..]));
        assert_eq!(
            prepared.stamped_digest(),
            Some(jotra_core::hash::sha256_bytes(b"guarded text"))
        );
        let to = prepared.to().to_path_buf();
        assert_eq!(
            *stamped.borrow(),
            vec![
                (from, b"guarded text".to_vec()),
                (to, b"guarded text".to_vec())
            ]
        );
    }

    #[test]
    fn foundation_names_why_a_file_cannot_go_to_the_trash() {
        const COCOA: &str = "NSCocoaErrorDomain";
        for (code, refusal) in [
            (3328, Some(TrashRefusal::NoTrash)),
            (255, Some(TrashRefusal::InUse)),
            (257, Some(TrashRefusal::NotPermitted)),
            (513, Some(TrashRefusal::NotPermitted)),
            (642, Some(TrashRefusal::NotPermitted)),
            // No such file, no room, and anything else are other causes.
            (4, None),
            (640, None),
        ] {
            assert_eq!(cocoa_refusal(COCOA, code), refusal, "Cocoa {code}");
        }
        assert_eq!(cocoa_refusal("NSOSStatusErrorDomain", 513), None);
        assert_eq!(cocoa_refusal("NSPOSIXErrorDomain", isize::MAX), None);
    }

    /// The error numbers of macOS and Linux.
    #[cfg(unix)]
    #[test]
    fn an_error_number_names_why_a_file_cannot_go_to_the_trash() {
        for (code, refusal) in [
            (1, Some(TrashRefusal::NotPermitted)),
            (13, Some(TrashRefusal::NotPermitted)),
            (30, Some(TrashRefusal::NotPermitted)),
            (16, Some(TrashRefusal::InUse)),
            (26, Some(TrashRefusal::InUse)),
            (2, None),
            (28, None),
        ] {
            assert_eq!(
                cocoa_refusal("NSPOSIXErrorDomain", code),
                refusal,
                "errno {code}"
            );
        }
    }

    #[test]
    fn the_windows_shell_names_why_a_file_cannot_go_to_the_recycle_bin() {
        for (code, refusal) in [
            (0x8027_0036, Some(TrashRefusal::NoTrash)),
            (0x8027_003A, Some(TrashRefusal::NoTrash)),
            (0x8027_0027, Some(TrashRefusal::InUse)),
            (0x8007_0020, Some(TrashRefusal::InUse)),
            (0x8007_0021, Some(TrashRefusal::InUse)),
            (0x8027_0002, Some(TrashRefusal::NotPermitted)),
            (0x8027_0021, Some(TrashRefusal::NotPermitted)),
            (0x8007_0005, Some(TrashRefusal::NotPermitted)),
            // Too large for the bin, a read-only file and no such file are
            // other causes.
            (0x8027_0037, None),
            (0x8027_003F, None),
            (0x8007_0002, None),
        ] {
            let code: u32 = code;
            assert_eq!(shell_refusal(code as i32), refusal, "{code:#010x}");
        }
    }

    #[test]
    fn a_rename_that_stamps_nothing_has_no_digest_to_stamp_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let from = dir.path().join("Plain.md");
        std::fs::write(&from, "text").expect("seed");
        let stamp = |_: &Path, _: &[u8]| {};

        let unstamped =
            prepare_rename_probed(&from, "Other", None, WriteOrigin::Editor, None, &|_| None)
                .expect("prepare");
        assert_eq!(unstamped.bytes(), None);
        assert_eq!(unstamped.stamped_digest(), None);

        let evicted = prepare_rename_probed(
            &from,
            "Other",
            None,
            WriteOrigin::Editor,
            Some(&stamp),
            &|_| Some(SF_DATALESS),
        )
        .expect("prepare");
        assert_eq!(evicted.bytes(), None);
        assert_eq!(evicted.stamped_digest(), None);
    }
}

/// Where Today's File is, or where it would be minted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodaysFileAt {
    /// The dated file, in whichever format the day already has it.
    Existing(PathBuf),
    /// No file for the day yet: the path the configured format mints.
    Missing(PathBuf),
}

/// Finds Today's File in `notes_root` without opening or minting it.
///
/// Both formats the dated name may be written in are looked for, the
/// configured one first ([`jotra_core::startup::dated_note_names`]).
///
/// # Errors
///
/// [`StorageError::NoteNameTaken`] when the configured name is already on
/// something that is not a note file: a folder, or a link to one. Minting
/// would dedupe around it and hand back a second file for the same day, one
/// more on every ask, so the name is reported as taken instead. Only the
/// configured name is asked about: the other one is somewhere to read the day
/// from, never somewhere to write, so a folder wearing it blocks nothing.
pub fn find_todays_file(
    notes_root: &Path,
    now: DateTime<Utc>,
    configured: FileExtension,
) -> StorageResult<TodaysFileAt> {
    let names = jotra_core::startup::dated_note_names(now, configured);
    for name in &names {
        let path = notes_root.join(name);
        if path.is_file() {
            return Ok(TodaysFileAt::Existing(path));
        }
    }
    let [minting, _] = names;
    let path = notes_root.join(&minting);
    if path.symlink_metadata().is_ok() {
        return Err(StorageError::NoteNameTaken {
            name: minting,
            folder: notes_root.to_path_buf(),
        });
    }
    Ok(TodaysFileAt::Missing(path))
}
