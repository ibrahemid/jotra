//! Moving the notes folder, and emptying the archive into it.
//!
//! Mechanism only, the way [`crate::notes_migration`] is: every naming and
//! dedupe decision comes from [`jotra_core::notes`], and the policy around a
//! move — which folder was picked, what the config now says — belongs to the
//! caller.
//!
//! Three rules make a move safe to run against a folder holding somebody's
//! notes. Nothing moves at all when the destination already holds a name the
//! notes folder holds, and no rename or copy here replaces a file, so none is
//! ever written over. A move within one volume is a rename per entry, and one
//! that fails part way puts back what it had already moved and names what cannot
//! go. A move to another volume copies everything into a staging folder at the
//! destination, syncs it and renames it into place. The originals stay until the
//! caller has recorded the new folder ([`PlacedMove::clear_out`]), so the folder
//! on record is whole at every moment, whatever ends the process.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::ops::Deref;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use jotra_core::notes;
use jotra_core::notes::containment::lookup;
use jotra_core::notes::links::name_key;
use rusqlite::{params, Transaction, TransactionBehavior};
use tracing::warn;

use crate::buffer_store::BufferStore;
use crate::database::queries;
use crate::errors::{StorageError, StorageResult};
use crate::note_ops::rename_no_replace;
use crate::notes_migration;
use crate::paths::file_name_only;

/// What a move of the notes folder did.
///
/// `collided` and `stay` are non-empty only when the move did not happen. The
/// destination holds the names in `collided`, and the user is told which ones
/// rather than having a note written over.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MoveOutcome {
    /// Entries moved out of the old folder.
    pub moved: usize,
    /// The names of the entries moved, sorted: what a move that has to be
    /// undone takes back, and nothing the destination held before it.
    pub entries: Vec<String>,
    /// Names the destination holds, sorted.
    pub collided: Vec<String>,
    /// Entries the old folder still holds something of, sorted: a second copy
    /// that could not be removed, or what was written there since and has no
    /// place in the new folder. The copy at the destination is whole.
    pub left_behind: Vec<String>,
    /// Entries made in the old folder after the move was recorded, which went
    /// along last. What names a file of one learns of it from the caller.
    pub late: Vec<String>,
    /// Files that went before something stopped the move and that cannot go
    /// back, named from the destination on and sorted ([`put_entries_back`]).
    pub stay: Vec<PathBuf>,
}

impl MoveOutcome {
    /// Nothing moved: the destination holds `collided`.
    fn stopped_by(collided: Vec<String>) -> Self {
        Self {
            collided,
            ..Self::default()
        }
    }

    /// Whether the files are in the new folder now.
    fn has_happened(&self) -> bool {
        self.collided.is_empty() && self.stay.is_empty()
    }
}

/// An entry copied to another disk, and what it was copied from.
struct Copied {
    name: String,
    originals: Vec<Original>,
}

/// A move whose files are whole in the new folder, or the answer of one that did
/// not happen.
///
/// What was copied to another disk is in the old folder as well until
/// [`Self::clear_out`]. A caller records the new folder first: a process that
/// ends in between finds every file in the folder it then uses.
pub struct PlacedMove {
    from: PathBuf,
    to: PathBuf,
    outcome: MoveOutcome,
    copied: Vec<Copied>,
}

impl PlacedMove {
    /// What the move did so far.
    pub fn outcome(&self) -> &MoveOutcome {
        &self.outcome
    }

    /// Empties the old folder of what moved, and answers the finished move.
    ///
    /// The originals of what was copied are removed, unless another program
    /// wrote one since it was copied ([`Original::remove`]). Whatever is left
    /// then was written there meanwhile, and goes along where the new folder has
    /// no file of its name; the rest stays and is named.
    pub fn clear_out(self) -> MoveOutcome {
        self.clear_out_with(&rename_no_replace, &Probes::FILESYSTEM)
    }

    fn clear_out_with(self, rename: Rename<'_>, probes: &Probes<'_>) -> MoveOutcome {
        if !self.outcome.has_happened() {
            return self.outcome;
        }
        remove_copied(&self.copied);
        let left = entries_in(&self.from).unwrap_or_default();
        let stay = put_entries_back_with(&self.from, &self.to, &left, rename, probes);
        let mut left_behind: Vec<String> = stay
            .iter()
            .filter_map(|file| file.components().next())
            .map(|entry| entry.as_os_str().to_string_lossy().into_owned())
            .collect();
        left_behind.dedup();
        let late = left
            .into_iter()
            .filter(|name| !self.outcome.entries.contains(name) && !left_behind.contains(name))
            .collect();
        MoveOutcome {
            left_behind,
            late,
            ..self.outcome
        }
    }

    /// Takes the move back for a caller that could not record the new folder,
    /// and answers the files that stay there, as [`put_entries_back`] does.
    ///
    /// What was renamed goes back. What was copied is still whole in the old
    /// folder, so its copies are removed.
    pub fn take_back(self) -> Vec<PathBuf> {
        let copies: Vec<&String> = self.copied.iter().map(|copied| &copied.name).collect();
        let renamed: Vec<String> = self
            .outcome
            .entries
            .iter()
            .filter(|name| !copies.contains(name))
            .cloned()
            .collect();
        let stay = put_entries_back(&self.to, &self.from, &renamed);
        if !copies.is_empty() {
            match staging_in(&self.to) {
                Ok(staging) => take_back(&self.to, staging.path(), &copies),
                Err(error) => warn!(%error, "the copies of a move that was taken back are left"),
            }
        }
        stay
    }
}

/// How an entry is moved, so the copy-across path can be exercised.
///
/// A seam of the same shape as `commands::notes::RecordRename`: the failure it
/// answers is a rename the filesystem will not make, which on one volume
/// nothing can provoke.
pub type Rename<'a> = &'a dyn Fn(&Path, &Path) -> std::io::Result<()>;

/// The prefix of the folder a move to another volume copies into before
/// anything takes its final name. A dot name, so no walk, watcher or listing
/// of the notes folder treats it as a note.
const STAGING_PREFIX: &str = ".jotra-move-";

/// Room left over on the destination beyond the bytes copied, for the
/// directory entries and blocks a filesystem spends on them.
const SPACE_MARGIN: u64 = 1024 * 1024;

/// How often a move looks again for what was made in the folder while it went.
const CATCH_UP_ROUNDS: usize = 3;

/// Moves every entry of `from` into `to`: [`place_notes_folder`], then
/// [`PlacedMove::clear_out`].
///
/// # Errors
///
/// As [`place_notes_folder`].
pub fn move_notes_folder(from: &Path, to: &Path) -> StorageResult<MoveOutcome> {
    Ok(place_notes_folder(from, to)?.clear_out())
}

/// Puts every entry of `from` into `to`, as far as the files being whole there.
///
/// `to` is created when it does not exist. An entry is moved with a rename that
/// replaces nothing ([`rename_no_replace`]), which is atomic within one volume.
/// A rename refused because the two folders are on different volumes moves the
/// rest by copy ([`copy_across`]); one refused because `to` holds the name by
/// now puts back what had moved and names it; one refused for any other reason
/// puts back what had moved and fails.
///
/// Dotfiles are left where they are, the same filter
/// [`move_archive_into_notes`] applies. `.DS_Store`, `.obsidian` and the rest
/// belong to whatever wrote them, not to Jotra, and a `.DS_Store` at both ends
/// would otherwise refuse a move over a file nobody would miss.
///
/// What is made in `from` meanwhile goes along too.
///
/// # Errors
///
/// [`StorageError::NotesFolderUnreadable`] when `from` cannot be listed;
/// [`StorageError::Io`] when the destination cannot be created, or when an
/// entry can be neither renamed nor copied, in which case every entry already
/// moved is put back first; [`StorageError::FolderNotDownloaded`] and
/// [`StorageError::NotEnoughSpace`] when a copy to another volume is refused
/// before it starts; [`StorageError::NoteNameTaken`] when that volume reads two
/// names of one folder as one. When an entry already moved cannot be put back,
/// the answer is [`MoveOutcome::stay`] in place of the error.
pub fn place_notes_folder(from: &Path, to: &Path) -> StorageResult<PlacedMove> {
    place_with(from, to, &rename_no_replace, &Probes::FILESYSTEM)
}

/// [`move_notes_folder`] with the rename handed in.
pub fn move_notes_folder_renaming(
    from: &Path,
    to: &Path,
    rename: Rename<'_>,
) -> StorageResult<MoveOutcome> {
    move_with(from, to, rename, &Probes::FILESYSTEM)
}

/// Undoes a move: takes its [`MoveOutcome::entries`], the `names` of `from`,
/// back into `to`, every file that can go, and answers the ones that stay in
/// `from`, named from it on and sorted. `to` holds their name by now, or the
/// disk would not take them. Those stay whole.
///
/// A folder that both hold by now is gone through one entry at a time. What was
/// written into it while it was copied to another disk goes along that way.
pub fn put_entries_back(from: &Path, to: &Path, names: &[String]) -> Vec<PathBuf> {
    put_entries_back_with(from, to, names, &rename_no_replace, &Probes::FILESYSTEM)
}

fn put_entries_back_with(
    from: &Path,
    to: &Path,
    names: &[String],
    rename: Rename<'_>,
    probes: &Probes<'_>,
) -> Vec<PathBuf> {
    let is_folder = |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|at| at.is_dir());
    let mut stay = Vec::new();
    for name in entries_that_cannot_go(from, to, names, rename, probes) {
        let (is, was) = (from.join(&name), to.join(&name));
        let inside = (is_folder(&is) && is_folder(&was)).then(|| names_in(&is));
        let Some(Ok(inside)) = inside else {
            stay.push(PathBuf::from(name));
            continue;
        };
        for file in put_entries_back_with(&is, &was, &inside, rename, probes) {
            stay.push(Path::new(&name).join(file));
        }
        // It is refused while the folder holds what stays.
        let _ = std::fs::remove_dir(&is);
    }
    stay.sort();
    stay
}

/// Moves the entries `names` of `from` into `to`, as many as can go, and
/// answers the ones `from` still holds something of.
fn entries_that_cannot_go(
    from: &Path,
    to: &Path,
    names: &[String],
    rename: Rename<'_>,
    probes: &Probes<'_>,
) -> Vec<String> {
    // A folder that cannot be made takes none of them, which each then says.
    let _ = std::fs::create_dir_all(to);
    let mut stopped = Vec::new();
    let mut left = names.to_vec();
    while !left.is_empty() {
        let mut copied = Vec::new();
        let (went, rest) = move_in_turn(from, to, &left, rename, probes, &mut copied);
        left.drain(..went);
        match rest {
            Ok(rest) if rest.collided.is_empty() => {
                stopped.extend(remove_copied(&copied));
                break;
            }
            Ok(rest) => {
                left.retain(|name| !rest.collided.contains(name));
                stopped.extend(rest.collided);
            }
            Err(error) if left.len() == 1 => {
                warn!(%error, "an entry of a folder that did not move could not be put back");
                stopped.append(&mut left);
            }
            // One of them stopped the rest, and the error does not say which.
            Err(_) => {
                for name in std::mem::take(&mut left) {
                    stopped.extend(entries_that_cannot_go(from, to, &[name], rename, probes));
                }
            }
        }
    }
    stopped
}

/// The name of everything directly inside `dir`, dotfiles too.
fn names_in(dir: &Path) -> std::io::Result<Vec<String>> {
    std::fs::read_dir(dir)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect()
}

/// What a copy to another volume asks of the filesystem, handed in so a
/// placeholder, a full disk and a flush that fails can be exercised where none
/// of them happens.
struct Probes<'a> {
    /// Whether the entry at a path has no bytes on this machine.
    is_dataless: &'a dyn Fn(&Path) -> bool,
    /// The bytes the volume holding a folder has free, when it will say.
    available: &'a dyn Fn(&Path) -> Option<u64>,
    /// Flushes a folder's entries to the disk.
    flush_folder: &'a dyn Fn(&Path) -> std::io::Result<()>,
}

impl Probes<'static> {
    const FILESYSTEM: Self = Self {
        is_dataless: &crate::notes_index::is_dataless,
        available: &available_bytes,
        flush_folder: &sync_dir,
    };
}

fn move_with(
    from: &Path,
    to: &Path,
    rename: Rename<'_>,
    probes: &Probes<'_>,
) -> StorageResult<MoveOutcome> {
    Ok(place_with(from, to, rename, probes)?.clear_out_with(rename, probes))
}

fn place_with(
    from: &Path,
    to: &Path,
    rename: Rename<'_>,
    probes: &Probes<'_>,
) -> StorageResult<PlacedMove> {
    let mut copied = Vec::new();
    let outcome = place_entries(from, to, rename, probes, &mut copied)?;
    Ok(PlacedMove {
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        outcome,
        copied,
    })
}

fn place_entries(
    from: &Path,
    to: &Path,
    rename: Rename<'_>,
    probes: &Probes<'_>,
    copied: &mut Vec<Copied>,
) -> StorageResult<MoveOutcome> {
    let mut entries = entries_in(from).map_err(|source| StorageError::NotesFolderUnreadable {
        path: from.to_path_buf(),
        source,
    })?;
    std::fs::create_dir_all(to)?;
    let taken = names_taken(to);
    // The disk is asked too: it can read two names as one that the keys tell
    // apart.
    let collided: Vec<String> = entries
        .iter()
        .filter(|name| {
            taken.contains(&name_key(name)) || lookup::symlink_metadata(&to.join(name)).is_ok()
        })
        .cloned()
        .collect();
    if !collided.is_empty() {
        return Ok(MoveOutcome::stopped_by(collided));
    }

    let (went, rest) = move_in_turn(from, to, &entries, rename, probes, copied);
    let stopped = match rest {
        Ok(rest) if rest.collided.is_empty() => {
            catch_up(from, to, &mut entries, rename, probes, copied);
            return Ok(MoveOutcome {
                moved: entries.len(),
                entries,
                ..rest
            });
        }
        stopped => stopped,
    };
    let stay = put_entries_back_with(to, from, &entries[..went], rename, probes);
    match stopped {
        Ok(stopped) => Ok(MoveOutcome { stay, ..stopped }),
        Err(error) if stay.is_empty() => Err(error),
        Err(error) => {
            warn!(%error, "files of a move that stopped part way could not go back");
            Ok(MoveOutcome {
                stay,
                ..MoveOutcome::default()
            })
        }
    }
}

/// Takes along what was made in `from` while its `entries` went, and adds it to
/// them. What cannot go is left where it is, for [`PlacedMove::clear_out`] to
/// name.
fn catch_up(
    from: &Path,
    to: &Path,
    entries: &mut Vec<String>,
    rename: Rename<'_>,
    probes: &Probes<'_>,
    copied: &mut Vec<Copied>,
) {
    for _ in 0..CATCH_UP_ROUNDS {
        let mut made = entries_in(from).unwrap_or_default();
        made.retain(|name| !entries.contains(name));
        if made.is_empty() {
            break;
        }
        let (went, rest) = move_in_turn(from, to, &made, rename, probes, copied);
        let all_went = rest.is_ok_and(|rest| rest.collided.is_empty());
        if !all_went {
            made.truncate(went);
        }
        entries.append(&mut made);
        if !all_went {
            break;
        }
    }
    entries.sort();
}

/// Moves the entries `names` of `from` into `to` one after the other, up to the
/// first that cannot be renamed. Answers how many were, and what became of the
/// rest: they were copied ([`copy_across`]), which adds them to `copied`, or a
/// name or an error stopped them.
fn move_in_turn(
    from: &Path,
    to: &Path,
    names: &[String],
    rename: Rename<'_>,
    probes: &Probes<'_>,
    copied: &mut Vec<Copied>,
) -> (usize, StorageResult<MoveOutcome>) {
    for (went, name) in names.iter().enumerate() {
        let destination = to.join(name);
        lookup::about_to_ask(&destination);
        let Err(error) = rename(&from.join(name), &destination) else {
            continue;
        };
        let rest = match error.kind() {
            ErrorKind::CrossesDevices => copy_across(from, to, &names[went..], probes, copied),
            ErrorKind::AlreadyExists => Ok(MoveOutcome::stopped_by(vec![name.clone()])),
            _ => Err(error.into()),
        };
        return (went, rest);
    }
    (names.len(), Ok(MoveOutcome::default()))
}

/// Copies the entries `names` of `from` into `to` on another volume, and adds
/// them to `copied`. The originals stay, for the caller to remove
/// ([`remove_copied`]).
///
/// In order: every file is checked to be on this machine and the destination
/// to have room, before anything is written; everything is copied into a
/// staging folder inside `to`, each file and folder synced; each staged entry
/// is renamed to its name; and `to` is synced. A name something took in
/// between, or a failure, the sync of `to` included, takes every placed entry
/// back and clears the staging folder.
///
/// Symlinks are copied as links, never followed.
fn copy_across(
    from: &Path,
    to: &Path,
    names: &[String],
    probes: &Probes<'_>,
    copied: &mut Vec<Copied>,
) -> StorageResult<MoveOutcome> {
    let mut needed: u64 = 0;
    let mut dataless: Vec<String> = Vec::new();
    for name in names {
        survey(&from.join(name), probes, &mut needed, &mut dataless)?;
    }
    if let Some(first) = dataless.first() {
        return Err(StorageError::FolderNotDownloaded {
            count: dataless.len(),
            first: first.clone(),
        });
    }
    let needed = needed
        .saturating_add(needed / 20)
        .saturating_add(SPACE_MARGIN);
    if let Some(available) = (probes.available)(to) {
        if needed > available {
            return Err(StorageError::NotEnoughSpace { needed, available });
        }
    }

    let staging = staging_in(to)?;
    let mut copies = Vec::with_capacity(names.len());
    for name in names {
        let mut originals = Vec::new();
        copy_entry(&from.join(name), &staging.path().join(name), &mut originals)?;
        copies.push(Copied {
            name: name.clone(),
            originals,
        });
    }
    (probes.flush_folder)(staging.path())?;

    let mut placed: Vec<&String> = Vec::new();
    for name in names {
        let staged = staging.path().join(name);
        if let Err(error) = rename_no_replace(&staged, &to.join(name)) {
            take_back(to, staging.path(), &placed);
            return match error.kind() {
                ErrorKind::AlreadyExists => Ok(MoveOutcome::stopped_by(vec![name.clone()])),
                _ => Err(error.into()),
            };
        }
        placed.push(name);
    }
    if let Err(error) = (probes.flush_folder)(to) {
        take_back(to, staging.path(), &placed);
        return Err(error.into());
    }
    copied.append(&mut copies);
    Ok(MoveOutcome {
        moved: names.len(),
        entries: names.to_vec(),
        ..MoveOutcome::default()
    })
}

/// A folder inside `dir` to copy into, which goes with everything in it once it
/// is let go of.
fn staging_in(dir: &Path) -> std::io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .tempdir_in(dir)
}

/// Removes the originals of `copied`, and answers the entries of which some
/// could not be.
fn remove_copied(copied: &[Copied]) -> Vec<String> {
    let mut left_behind = Vec::new();
    for Copied { name, originals } in copied {
        if let Err(error) = remove_originals(originals) {
            warn!(
                path = %file_name_only(name),
                %error,
                "a moved entry's original could not be removed"
            );
            left_behind.push(name.clone());
        }
    }
    left_behind
}

/// Takes every entry a failed copy across had already placed in `to` back
/// into the staging folder, which clears them with it. One that cannot be taken
/// is logged, and the others still are.
fn take_back(to: &Path, staging: &Path, placed: &[&String]) {
    for name in placed.iter().rev() {
        if let Err(error) = rename_no_replace(&to.join(name), &staging.join(name)) {
            warn!(
                path = %file_name_only(name),
                %error,
                "a copied entry could not be taken back after a failed move"
            );
        }
    }
}

/// Adds up what copying `path` would write and names what under it has no
/// bytes on this machine, without following a symlink or reading a file.
fn survey(
    path: &Path,
    probes: &Probes<'_>,
    bytes: &mut u64,
    dataless: &mut Vec<String>,
) -> StorageResult<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if (probes.is_dataless)(path) {
        dataless.push(file_name_only(&path.to_string_lossy()));
        return Ok(());
    }
    if metadata.file_type().is_dir() {
        for entry in std::fs::read_dir(path)? {
            survey(&entry?.path(), probes, bytes, dataless)?;
        }
    } else if metadata.file_type().is_file() {
        *bytes = bytes.saturating_add(metadata.len());
    }
    Ok(())
}

/// Copies `from` to `to`, a folder with everything in it, syncing each file
/// and folder it writes. A symlink is copied as the link it is. What was copied
/// goes into `originals`, a folder after everything in it.
///
/// # Errors
///
/// [`StorageError::NoteNameTaken`] when `to` is there: the disk copied to can
/// read two names of one folder as one, and the second copy would take the
/// place of the first.
fn copy_entry(from: &Path, to: &Path, originals: &mut Vec<Original>) -> StorageResult<()> {
    let original = Original {
        path: from.to_path_buf(),
        metadata: std::fs::symlink_metadata(from)?,
    };
    if lookup::symlink_metadata(to).is_ok() {
        let name = file_name(from);
        // A Mac has copied the attributes of `Name` by now, which it keeps in
        // `._Name` on a disk that has no place for them.
        if cfg!(target_os = "macos") && name.starts_with("._") {
            originals.push(original);
            return Ok(());
        }
        return Err(StorageError::NoteNameTaken {
            name,
            folder: to.parent().unwrap_or(to).to_path_buf(),
        });
    }
    let kind = original.metadata.file_type();
    if kind.is_symlink() {
        copy_link(from, to)?;
    } else if kind.is_dir() {
        std::fs::create_dir(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_entry(&entry.path(), &to.join(entry.file_name()), originals)?;
        }
        sync_dir(to)?;
    } else {
        std::fs::copy(from, to)?;
        sync_file(to)?;
    }
    originals.push(original);
    Ok(())
}

/// A file, a folder or a link, as it was when its copy was begun.
struct Original {
    path: PathBuf,
    metadata: std::fs::Metadata,
}

impl Original {
    /// Removes what was copied. A file written since stays, and so does a
    /// folder that still holds something.
    fn remove(&self) -> std::io::Result<()> {
        if self.metadata.is_dir() {
            return std::fs::remove_dir(&self.path);
        }
        let now = std::fs::symlink_metadata(&self.path)?;
        if now.len() != self.metadata.len() || now.modified()? != self.metadata.modified()? {
            return Err(std::io::Error::other("it was written after it was copied"));
        }
        // Windows removes a link to a folder the way it removes a folder.
        match std::fs::remove_file(&self.path) {
            Err(_) if now.is_symlink() => std::fs::remove_dir(&self.path),
            removed => removed,
        }
    }
}

/// Removes every one of `originals` that can be ([`Original::remove`]), and
/// answers the first reason one could not.
fn remove_originals(originals: &[Original]) -> std::io::Result<()> {
    let mut all = Ok(());
    for original in originals {
        match original.remove() {
            Err(error) if error.kind() != ErrorKind::NotFound => all = all.and(Err(error)),
            _ => {}
        }
    }
    all
}

#[cfg(unix)]
fn copy_link(from: &Path, to: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(std::fs::read_link(from)?, to)
}

#[cfg(windows)]
fn copy_link(from: &Path, to: &Path) -> std::io::Result<()> {
    let target = std::fs::read_link(from)?;
    if std::fs::metadata(from).is_ok_and(|meta| meta.is_dir()) {
        std::os::windows::fs::symlink_dir(target, to)
    } else {
        std::os::windows::fs::symlink_file(target, to)
    }
}

#[cfg(not(any(unix, windows)))]
fn copy_link(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

/// Flushes a copied file to the disk.
#[cfg(unix)]
fn sync_file(path: &Path) -> std::io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}

/// Flushes a copied file to the disk. Windows flushes only a handle open for
/// writing, which a read-only file will not give; its copy is left to the
/// system's own flush.
#[cfg(not(unix))]
fn sync_file(path: &Path) -> std::io::Result<()> {
    match std::fs::OpenOptions::new().write(true).open(path) {
        Ok(file) => file.sync_all(),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(()),
        Err(error) => Err(error),
    }
}

/// Flushes a folder's entries to the disk, so a file synced inside it is
/// also found under its name after a crash.
#[cfg(unix)]
fn sync_dir(path: &Path) -> std::io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}

/// Windows records a folder's entries with the files themselves.
#[cfg(not(unix))]
fn sync_dir(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// The bytes the volume holding `dir` has free for this user, or `None` when
/// the platform will not say.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[allow(unsafe_code, clippy::unnecessary_cast)]
fn available_bytes(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: an all-zero `statvfs` is a valid value of the plain C struct the
    // call fills in.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `path` is NUL-terminated and outlives the call, and `stat` is a
    // valid place for the answer.
    let status = unsafe { libc::statvfs(path.as_ptr(), &mut stat) };
    (status == 0).then(|| (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn available_bytes(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut available: u64 = 0;
    // SAFETY: `wide` is NUL-terminated UTF-16 that outlives the call, and
    // `available` is a valid place for the answer.
    unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut available), None, None) }.ok()?;
    Some(available)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn available_bytes(_dir: &Path) -> Option<u64> {
    None
}

/// Moves one archived file into the notes folder, copying it across when the
/// archive is on another volume.
///
/// The copy is synced beside its destination and renamed into place, so the
/// notes folder never holds part of it. An original that cannot be removed
/// afterwards is logged and the move stands: the file is whole where it went.
/// A file that is at `to` is not replaced.
fn move_archived_file(from: &Path, to: &Path) -> StorageResult<()> {
    lookup::about_to_ask(to);
    match rename_no_replace(from, to) {
        Err(error) if error.kind() == ErrorKind::CrossesDevices => {}
        other => return Ok(other?),
    }
    let folder = to.parent().ok_or_else(|| {
        std::io::Error::new(ErrorKind::InvalidInput, "the destination has no folder")
    })?;
    let staging = staging_in(folder)?;
    let staged = staging.path().join("file");
    let mut originals = Vec::new();
    copy_entry(from, &staged, &mut originals)?;
    rename_no_replace(&staged, to)?;
    sync_dir(folder)?;
    drop(staging);
    if let Err(error) = remove_originals(&originals) {
        warn!(
            path = %file_name_only(&from.to_string_lossy()),
            %error,
            "an archived note's original could not be removed"
        );
    }
    Ok(())
}

/// Every entry directly inside `dir` that is Jotra's to move, sorted so a move
/// is repeatable. Dotfiles are not. A folder that cannot be listed is an error,
/// never a folder that holds nothing.
fn entries_in(dir: &Path) -> std::io::Result<Vec<String>> {
    let mut names = names_in(dir)?;
    names.retain(|name| is_movable(name));
    names.sort();
    Ok(names)
}

/// Whether the entry `name` is Jotra's to move.
pub fn is_movable(name: &str) -> bool {
    !name.starts_with('.')
}

/// The names `dir` already holds, folded the way the dedupe compares them.
fn names_taken(dir: &Path) -> HashSet<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return HashSet::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| name_key(&entry.file_name().to_string_lossy()))
        .collect()
}

/// One row whose file is now somewhere else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repointed {
    /// The note.
    pub id: String,
    /// Where its file was.
    pub from: String,
    /// Where its file is now.
    pub to: String,
}

/// A move of the notes folder that has happened, for whatever names a file of
/// it by path: the tabs' rows, the versions, the stored migration report.
///
/// What names a file of the old folder goes with it, and so does what names a
/// file that is gone: putting that file back puts it beside the others. Three
/// stay as they are: a name no move takes ([`is_movable`]), a file that did not
/// go along and is still in the old folder, and a file that is gone and whose
/// place in the new folder another file already has.
pub struct FolderMove<'a> {
    from: &'a Path,
    to: &'a Path,
    /// The names that moved, folded, so neither case nor normalisation keeps
    /// a path from the entry it is in.
    entries: HashSet<String>,
    /// The places in `to` of files that did not move and that nothing names
    /// there: theirs is still in `from`, or another file has the place.
    kept: HashSet<String>,
}

impl<'a> FolderMove<'a> {
    /// The move of `entries` ([`MoveOutcome::entries`]) from `from` to `to`, for
    /// what names the files in `named`.
    ///
    /// Whatever has to be asked of the disk is asked here, about the files in
    /// `named` that did not move along: what names them is rewritten with a
    /// lock held that every command waits for.
    pub fn new(
        from: &'a Path,
        to: &'a Path,
        entries: &[String],
        named: impl IntoIterator<Item = String>,
    ) -> Self {
        let mut moved = Self {
            from,
            to,
            entries: entries.iter().map(|name| name_key(name)).collect(),
            kept: HashSet::new(),
        };
        let is_there = |path: &str| lookup::symlink_metadata(Path::new(path)).is_ok();
        moved.kept = named
            .into_iter()
            .filter_map(|path| moved.place(&path).map(|place| (path, place)))
            .filter(|(_, place)| !place.is_moved)
            .filter(|(path, place)| is_there(path) || is_there(&place.destination))
            .map(|(_, place)| place.destination)
            .collect();
        moved
    }

    /// Where what named `path` has to look now, or `None` when the move left
    /// it alone.
    pub fn destination(&self, path: &str) -> Option<String> {
        let place = self.place(path)?;
        (place.is_moved || !self.kept.contains(&place.destination)).then_some(place.destination)
    }

    /// The folder that moved, where it was.
    pub fn from(&self) -> &Path {
        self.from
    }

    /// [`Self::destination`] for a path that can also be the folder that moved.
    pub fn now_at(&self, path: &Path) -> Option<PathBuf> {
        if path == self.from {
            return Some(self.to.to_path_buf());
        }
        self.destination(&path_text(path)).map(PathBuf::from)
    }

    /// Whether `path` was in an entry that moved: a file that was gone before is
    /// in none, and neither is one the new folder held.
    pub fn took(&self, path: &Path) -> bool {
        self.place(&path_text(path))
            .is_some_and(|place| place.is_moved)
    }

    /// The place of the file at `path` in the new folder, or `None` when a move
    /// takes nothing of that name.
    fn place(&self, path: &str) -> Option<NewPlace> {
        let inside = Path::new(path).strip_prefix(self.from).ok()?;
        let entry = inside.components().next()?.as_os_str().to_string_lossy();
        is_movable(&entry).then_some(NewPlace {
            is_moved: self.entries.contains(&name_key(&entry)),
            destination: rebase(path, self.from, self.to)?,
        })
    }
}

/// The place a file of the old folder has in the new one.
struct NewPlace {
    destination: String,
    /// Whether the file moved there, and not only what names it.
    is_moved: bool,
}

/// Every file a row names, for [`FolderMove::new`].
pub fn files_named_by_rows(store: &BufferStore) -> StorageResult<Vec<String>> {
    let sources = queries::list_source_paths(store.connection())?;
    let migrated = queries::list_migrated_paths(store.connection())?;
    Ok(sources
        .into_iter()
        .chain(migrated)
        .map(|(_, path)| path)
        .collect())
}

/// Points every row of a file that `moved` took at where that file is now.
///
/// Both the file a row names and the file the notes migration placed for it
/// are rewritten. A row left naming the old folder is a note nobody can open
/// again, and a migration record left naming it makes the next launch read the
/// row as unfinished work and run the whole pass over it. The folder the
/// stored migration report speaks of moves with them.
///
/// Returns the rows whose file moved, so a caller holding a record of what
/// each file last held can move that record with them.
///
/// One transaction: a crash or an error part way leaves every row naming the
/// old folder, never some of each. It takes the write lock before it reads, so
/// it waits for another connection's write; one that reads first and then asks
/// for the lock is refused at once.
pub fn repoint_rows(store: &BufferStore, moved: &FolderMove<'_>) -> StorageResult<Vec<Repointed>> {
    let transaction =
        Transaction::new_unchecked(store.connection(), TransactionBehavior::Immediate)?;
    let mut repointed = Vec::new();

    for (id, path) in queries::list_source_paths(&transaction)? {
        let Some(destination) = moved.destination(&path) else {
            continue;
        };
        queries::update_source_path(&transaction, &id, &destination)?;
        repointed.push(Repointed {
            id,
            from: path,
            to: destination,
        });
    }

    for (id, path) in queries::list_migrated_paths(&transaction)? {
        let Some(destination) = moved.destination(&path) else {
            continue;
        };
        queries::set_migrated_path(&transaction, &id, &destination)?;
    }
    notes_migration::rebase_files_folder(store, |folder| rebase(folder, moved.from, moved.to))?;

    transaction.commit()?;
    Ok(repointed)
}

/// `path` with its `from` prefix replaced by `to`, or `None` when `from` does
/// not contain it.
///
/// Component-wise, so a move out of `~/Jotra` never claims a file in
/// `~/Writing`.
fn rebase(path: &str, from: &Path, to: &Path) -> Option<String> {
    let relative = Path::new(path).strip_prefix(from).ok()?;
    if relative.as_os_str().is_empty() {
        return Some(path_text(to));
    }
    Some(path_text(&to.join(relative)))
}

/// What emptying the archive into the notes folder did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchiveMoveOutcome {
    /// Files moved into the notes folder.
    pub moved: usize,
    /// The names that were already taken, so the file arrived under a deduped
    /// one. Sorted, and reported under the name the user would look for.
    pub collided: Vec<String>,
}

/// Moves every file the notes migration archived into the notes folder.
///
/// The archive is where a history row's text waits until the user asks for it
/// (ADR-028 section 4 step 3), so this is that answer. A name the notes folder
/// already holds is deduped by counter rather than refused: the user asked
/// for these files to arrive, and forty of them stopping on one clash would
/// leave the archive half empty with nothing to do about it.
///
/// Each moved file's row is pointed at it, which is what turns an archived
/// note back into an ordinary one ([`archived_row_follows`]), and the stored
/// report is re-counted so the offer to move them does not come back on the
/// next launch. `store` is taken for one row at a time and with no file under
/// way, because either folder can be on a disk that stopped answering
/// (ADR-047). A row that cannot be written ends the move, with its file back in
/// the archive.
///
/// Refuses outright when the two folders are one, or when either holds the
/// other. Every name in the archive would then already be taken by the file
/// itself, so the dedupe above would rename each note onto a numbered copy of
/// itself and rewrite its row to match.
pub fn move_archive_into_notes<S>(
    store: impl Fn() -> S,
    archive: &Path,
    notes: &Path,
    now: DateTime<Utc>,
) -> StorageResult<ArchiveMoveOutcome>
where
    S: Deref<Target = BufferStore>,
{
    refuse_overlap(archive, notes)?;

    let files = archived_files(archive);
    if files.is_empty() {
        return Ok(ArchiveMoveOutcome::default());
    }
    std::fs::create_dir_all(notes)?;

    let mut taken = names_taken(notes);
    let mut outcome = ArchiveMoveOutcome::default();
    let mut placed: Vec<(String, String)> = Vec::new();
    let mut stopped = Ok(());

    for file in files {
        let was = file_name(&file);
        let stem = notes::sanitize_title_or(&file_stem(&file), &notes::date_stem(now));
        let name = match place_archived_file(&file, notes, &stem, &mut taken) {
            Ok(name) => name,
            Err(error) => {
                warn!(
                    path = %file_name_only(&file.to_string_lossy()),
                    %error,
                    "an archived note could not be moved"
                );
                continue;
            }
        };
        let destination = notes.join(&name);
        let moved = (path_text(&file), path_text(&destination));
        let followed = archived_row_follows(&store(), &moved.0, &moved.1);
        if let Err(error) = followed {
            if let Err(error) = move_archived_file(&destination, &file) {
                warn!(%error, "an archived note could not be put back");
            }
            stopped = Err(error);
            break;
        }
        if name != was {
            outcome.collided.push(was);
        }
        outcome.moved += 1;
        placed.push(moved);
    }

    notes_migration::record_archive_moved(&store(), &placed)?;
    stopped?;
    outcome.collided.sort();
    Ok(outcome)
}

/// Points the row whose text the notes migration archived at `was` at `is`,
/// where that file is now.
///
/// A closed note gets the file as its own. An open tab does not, and neither
/// does a row that has a file by now: the tab shows other text, and its next
/// save would put that in the file's place.
fn archived_row_follows(store: &BufferStore, was: &str, is: &str) -> StorageResult<()> {
    store.connection().execute(
        "UPDATE buffers
         SET migrated_path = ?1,
             source_path = CASE
                 WHEN status = 'history' AND source_path IS NULL THEN ?1
                 ELSE source_path
             END
         WHERE migrated_path = ?2",
        params![is, was],
    )?;
    Ok(())
}

/// Moves the archived `file` into `notes` as `stem`, numbered when the name is
/// taken, and answers the name it has there, which `taken` holds from here on.
///
/// The disk has the last word on what is taken: it can read two names as one
/// that [`name_key`] tells apart.
fn place_archived_file(
    file: &Path,
    notes: &Path,
    stem: &str,
    taken: &mut HashSet<String>,
) -> StorageResult<String> {
    loop {
        let name = notes::dedupe_file_name(stem, &extension(file), taken);
        taken.insert(name_key(&name));
        match move_archived_file(file, &notes.join(&name)) {
            Err(StorageError::Io(error)) if error.kind() == ErrorKind::AlreadyExists => {}
            placed => return placed.map(|()| name),
        }
    }
}

/// Refuses when the archive and the notes folder are not two separate folders.
///
/// Both sides are resolved first, so the answer is about folders rather than
/// spellings and a linked folder cannot hide one inside the other. A side that
/// does not resolve does not exist, and an archive or a notes folder that is
/// not there holds nothing either way, so its own spelling is compared.
fn refuse_overlap(archive: &Path, notes: &Path) -> StorageResult<()> {
    let resolved = |path: &Path| lookup::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let (from, to) = (resolved(archive), resolved(notes));
    if from.starts_with(&to) || to.starts_with(&from) {
        return Err(StorageError::ArchiveHoldsNotes {
            archive: from,
            notes: to,
        });
    }
    Ok(())
}

/// Every regular file directly inside the archive, sorted so a run is
/// repeatable.
///
/// Every file, not only the ones named `.md`: the migration writes `.txt` for
/// a note whose bytes are not text, and leaving those behind would empty the
/// folder of everything but the notes nobody could read.
fn archived_files(archive: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(archive) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| !file_name(path).starts_with('.'))
        .collect();
    files.sort();
    files
}

fn extension(path: &Path) -> String {
    path.extension()
        .map(|ext| ext.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prefix_is_replaced_component_by_component() {
        let from = Path::new("/home/u/Jotra");
        let to = Path::new("/home/u/Notes");
        // Compared as a path: `join` spells the rebased half with the host's
        // separator, so on Windows the string carries a backslash.
        assert_eq!(
            rebase("/home/u/Jotra/a/b.md", from, to).map(PathBuf::from),
            Some(PathBuf::from("/home/u/Notes/a/b.md"))
        );
        assert_eq!(
            rebase("/home/u/Jotra", from, to),
            Some("/home/u/Notes".to_string()),
            "the folder itself, with nothing after its name"
        );
        assert_eq!(rebase("/home/u/Writing/b.md", from, to), None);
        assert_eq!(rebase("/elsewhere/b.md", from, to), None);
    }

    #[test]
    fn a_move_into_a_folder_holding_the_same_name_moves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(from.join("Notes.md"), "mine").unwrap();
        std::fs::write(from.join("Other.md"), "mine").unwrap();
        std::fs::write(to.join("notes.md"), "theirs").unwrap();

        let outcome = move_notes_folder(&from, &to).unwrap();
        assert_eq!(outcome.moved, 0);
        assert_eq!(outcome.collided, vec!["Notes.md".to_string()]);
        assert!(from.join("Other.md").exists());
        assert_eq!(
            std::fs::read_to_string(to.join("notes.md")).unwrap(),
            "theirs"
        );
    }

    /// Two folders with one file in each, called `mine` and `theirs`.
    fn one_file_in_each(dir: &Path, mine: &str, theirs: &str) -> (PathBuf, PathBuf) {
        let (from, to) = (dir.join("from"), dir.join("to"));
        for (folder, name, text) in [(&from, mine, "mine"), (&to, theirs, "theirs")] {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(folder.join(name), text).unwrap();
        }
        (from, to)
    }

    fn text_at(path: PathBuf) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn a_name_normalised_another_way_is_taken() {
        for (mine, theirs) in [
            ("Cafe\u{301}.md", "Caf\u{e9}.md"),
            ("\u{627}\u{654}فكار.md", "\u{623}فكار.md"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = one_file_in_each(dir.path(), mine, theirs);
            std::fs::write(from.join("Other.md"), "other").unwrap();

            let outcome = move_notes_folder(&from, &to).unwrap();

            assert_eq!(outcome.moved, 0);
            assert_eq!(outcome.collided, vec![mine.to_string()]);
            assert_eq!(text_at(from.join(mine)), "mine");
            assert_eq!(text_at(to.join(theirs)), "theirs");
            assert!(from.join("Other.md").exists(), "nothing else moved");
        }
    }

    /// A Mac reads `Straße` and `Strasse` as one name, which [`name_key`] tells
    /// apart.
    #[test]
    fn a_name_only_the_disk_reads_as_taken_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = one_file_in_each(dir.path(), "Straße.md", "Strasse.md");
        let is_one_name = to.join("Straße.md").exists();

        let outcome = move_notes_folder(&from, &to).unwrap();

        assert_eq!(!outcome.collided.is_empty(), is_one_name);
        let stays_in = if is_one_name { &from } else { &to };
        assert_eq!(text_at(stays_in.join("Straße.md")), "mine");
        assert_eq!(text_at(to.join("Strasse.md")), "theirs");
    }

    #[test]
    fn a_name_taken_while_the_files_move_is_named_and_nothing_stays_moved() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = two_notes(dir.path());
        let rename = |was: &Path, is: &Path| {
            if is == to.join("projects") {
                std::fs::write(is, "theirs")?;
            }
            rename_no_replace(was, is)
        };

        let outcome = move_notes_folder_renaming(&from, &to, &rename).unwrap();

        assert_eq!(outcome.collided, vec!["projects".to_string()]);
        assert_eq!(outcome.moved, 0);
        assert_eq!(text_at(from.join("Notes.md")), "one");
        assert_eq!(text_at(from.join("projects").join("Deep.md")), "two");
        assert_eq!(text_at(to.join("projects")), "theirs");
    }

    #[test]
    fn what_cannot_go_back_after_a_move_that_stopped_is_named() {
        for reason in [ErrorKind::AlreadyExists, ErrorKind::PermissionDenied] {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = two_notes(dir.path());
            std::fs::write(from.join("Other.md"), "three").unwrap();
            let rename = |was: &Path, is: &Path| {
                if is == to.join("projects") {
                    std::fs::write(from.join("Notes.md"), "theirs")?;
                    return Err(reason.into());
                }
                rename_no_replace(was, is)
            };

            let outcome = move_notes_folder_renaming(&from, &to, &rename);

            let outcome = outcome.expect("the files that stay are its answer");
            assert_eq!(outcome.stay, [Path::new("Notes.md")]);
            assert_eq!(outcome.moved, 0);
            assert_eq!(text_at(from.join("Notes.md")), "theirs");
            assert_eq!(text_at(to.join("Notes.md")), "one");
            assert_eq!(text_at(from.join("Other.md")), "three");
            assert_eq!(text_at(from.join("projects").join("Deep.md")), "two");
        }
    }

    #[test]
    fn a_name_taken_while_the_files_are_copied_is_named_and_no_copy_stays() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = two_notes(dir.path());
        let flush_folder = |path: &Path| {
            if path == to {
                return Ok(());
            }
            std::fs::write(to.join("projects"), "theirs")
        };
        let probes = Probes {
            is_dataless: &|_: &Path| false,
            available: &|_: &Path| None,
            flush_folder: &flush_folder,
        };

        let outcome = move_with(&from, &to, &refuse_rename, &probes).unwrap();

        assert_eq!(outcome.collided, vec!["projects".to_string()]);
        assert_eq!(outcome.moved, 0);
        assert_eq!(text_at(from.join("Notes.md")), "one");
        assert_eq!(text_at(from.join("projects").join("Deep.md")), "two");
        assert_eq!(text_at(to.join("projects")), "theirs");
        assert_eq!(std::fs::read_dir(&to).unwrap().count(), 1);
    }

    /// The disk copied to can read two names of one folder as one.
    #[test]
    fn a_copy_is_never_written_over_a_file_that_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = one_file_in_each(dir.path(), "Plan.md", "Plan.md");

        let copied = copy_entry(&from.join("Plan.md"), &to.join("Plan.md"), &mut Vec::new());

        assert!(
            matches!(&copied, Err(StorageError::NoteNameTaken { name, .. }) if name == "Plan.md"),
            "{copied:?}"
        );
        assert_eq!(text_at(to.join("Plan.md")), "theirs");
    }

    /// What a Mac wrote beside a file it copied stands, whatever is left of an
    /// earlier one.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_record_of_attributes_stops_no_copy_and_replaces_none() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = one_file_in_each(dir.path(), "._Plan.md", "._Plan.md");

        copy_entry(
            &from.join("._Plan.md"),
            &to.join("._Plan.md"),
            &mut Vec::new(),
        )
        .unwrap();

        assert_eq!(text_at(to.join("._Plan.md")), "theirs");
    }

    #[test]
    fn an_archived_file_never_takes_the_place_of_another() {
        let dir = tempfile::tempdir().unwrap();
        let (archive, notes) = one_file_in_each(dir.path(), "Straße.md", "Strasse.md");
        let store = store_with_rows(dir.path(), &[]);
        let arrives_as = match notes.join("Straße.md").exists() {
            true => "Straße-2.md",
            false => "Straße.md",
        };

        let outcome = move_archive_into_notes(|| &store, &archive, &notes, Utc::now()).unwrap();

        assert_eq!(outcome.moved, 1);
        assert_eq!(text_at(notes.join("Strasse.md")), "theirs");
        assert_eq!(text_at(notes.join(arrives_as)), "mine");
    }

    /// A rename the filesystem will not make, which is what a move across
    /// volumes looks like.
    fn refuse_rename(_: &Path, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices))
    }

    /// A rename the filesystem refused for a reason a copy would not get
    /// around.
    fn deny_rename(_: &Path, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
    }

    #[test]
    fn a_rename_refused_for_another_reason_copies_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("Notes.md"), "one").unwrap();

        let error = move_notes_folder_renaming(&from, &to, &deny_rename).unwrap_err();

        assert!(
            matches!(error, crate::errors::StorageError::Io(_)),
            "{error}"
        );
        assert!(!to.join("Notes.md").exists(), "nothing was copied across");
        assert_eq!(
            std::fs::read_to_string(from.join("Notes.md")).unwrap(),
            "one"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_remove_that_fails_part_way_leaves_every_file_at_the_destination() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        std::fs::create_dir_all(from.join("projects")).unwrap();
        std::fs::write(from.join("Notes.md"), "one").unwrap();
        std::fs::write(from.join("projects").join("a.md"), "two").unwrap();
        std::fs::write(from.join("projects").join("b.md"), "three").unwrap();
        // A folder whose entries cannot be unlinked: the copy reads it, the
        // remove of the original fails inside it.
        let locked = from.join("projects");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();

        let outcome = move_notes_folder_renaming(&from, &to, &refuse_rename);

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let outcome = outcome.expect("every file reached the destination");
        assert_eq!(outcome.moved, 2);
        assert_eq!(outcome.left_behind, vec!["projects".to_string()]);
        assert!(
            !from.join("Notes.md").exists(),
            "a removable original was removed"
        );
        assert_eq!(std::fs::read_to_string(to.join("Notes.md")).unwrap(), "one");
        assert_eq!(
            std::fs::read_to_string(to.join("projects").join("a.md")).unwrap(),
            "two"
        );
        assert_eq!(
            std::fs::read_to_string(to.join("projects").join("b.md")).unwrap(),
            "three"
        );
    }

    #[test]
    fn dotfiles_stay_where_they_are_and_never_refuse_a_move() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(from.join(".DS_Store"), "theirs").unwrap();
        std::fs::write(to.join(".DS_Store"), "theirs too").unwrap();
        std::fs::write(from.join("Notes.md"), "mine").unwrap();

        let outcome = move_notes_folder(&from, &to).unwrap();

        assert!(outcome.collided.is_empty(), "{:?}", outcome.collided);
        assert_eq!(outcome.moved, 1);
        assert_eq!(
            std::fs::read_to_string(to.join("Notes.md")).unwrap(),
            "mine"
        );
        assert!(from.join(".DS_Store").exists(), "the dotfile stayed put");
        assert_eq!(
            std::fs::read_to_string(to.join(".DS_Store")).unwrap(),
            "theirs too"
        );
    }

    #[test]
    fn a_rename_that_cannot_be_made_copies_and_then_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        std::fs::create_dir_all(from.join("projects")).unwrap();
        std::fs::write(from.join("Notes.md"), "one").unwrap();
        std::fs::write(from.join("projects").join("Deep.md"), "two").unwrap();

        let outcome = move_notes_folder_renaming(&from, &to, &refuse_rename).unwrap();

        assert_eq!(outcome.moved, 2);
        assert_eq!(std::fs::read_to_string(to.join("Notes.md")).unwrap(), "one");
        assert_eq!(
            std::fs::read_to_string(to.join("projects").join("Deep.md")).unwrap(),
            "two"
        );
        assert_eq!(entries_in(&from).unwrap(), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_that_fails_part_way_leaves_neither_half_behind() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        std::fs::create_dir_all(from.join("projects")).unwrap();
        // Sorted before "projects", so it is moved before the copy fails.
        std::fs::write(from.join("Notes.md"), "one").unwrap();
        std::fs::write(from.join("projects").join("ok.md"), "two").unwrap();
        let unreadable = from.join("projects").join("locked.md");
        std::fs::write(&unreadable, "three").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();

        let error = move_notes_folder_renaming(&from, &to, &refuse_rename).unwrap_err();

        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            matches!(error, crate::errors::StorageError::Io(_)),
            "{error}"
        );
        assert!(
            !to.join("projects").exists(),
            "the part-copied folder was cleared"
        );
        assert!(
            !to.join("Notes.md").exists(),
            "the entry already copied never took its name"
        );
        assert!(
            std::fs::read_dir(&to).unwrap().next().is_none(),
            "the staging folder was cleared"
        );
        assert_eq!(
            std::fs::read_to_string(from.join("Notes.md")).unwrap(),
            "one"
        );
        assert_eq!(
            std::fs::read_to_string(from.join("projects").join("ok.md")).unwrap(),
            "two"
        );
    }

    /// A folder to move with a note at the top and one in a subfolder.
    fn two_notes(dir: &Path) -> (PathBuf, PathBuf) {
        let from = dir.join("from");
        let to = dir.join("to");
        std::fs::create_dir_all(from.join("projects")).unwrap();
        std::fs::write(from.join("Notes.md"), "one").unwrap();
        std::fs::write(from.join("projects").join("Deep.md"), "two").unwrap();
        (from, to)
    }

    fn untouched(from: &Path, to: &Path) {
        assert_eq!(
            std::fs::read_to_string(from.join("Notes.md")).unwrap(),
            "one"
        );
        assert_eq!(
            std::fs::read_to_string(from.join("projects").join("Deep.md")).unwrap(),
            "two"
        );
        assert!(
            std::fs::read_dir(to).unwrap().next().is_none(),
            "nothing was copied and no staging folder is left"
        );
    }

    #[test]
    fn a_folder_holding_a_placeholder_is_refused_before_anything_is_copied() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = two_notes(dir.path());
        let probes = Probes {
            is_dataless: &|path: &Path| path.ends_with("Deep.md"),
            available: &|_: &Path| None,
            flush_folder: &sync_dir,
        };

        let error = move_with(&from, &to, &refuse_rename, &probes).unwrap_err();

        match error {
            StorageError::FolderNotDownloaded { count, first } => {
                assert_eq!(count, 1);
                assert_eq!(first, "Deep.md");
            }
            other => panic!("expected a refusal, got {other}"),
        }
        untouched(&from, &to);
    }

    #[test]
    fn a_destination_without_room_is_refused_before_anything_is_copied() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = two_notes(dir.path());
        let probes = Probes {
            is_dataless: &|_: &Path| false,
            available: &|_: &Path| Some(1),
            flush_folder: &sync_dir,
        };

        let error = move_with(&from, &to, &refuse_rename, &probes).unwrap_err();

        assert!(
            matches!(error, StorageError::NotEnoughSpace { available: 1, .. }),
            "{error}"
        );
        untouched(&from, &to);
    }

    #[test]
    fn a_destination_that_cannot_be_flushed_once_every_entry_is_placed_keeps_none_of_them() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = two_notes(dir.path());
        std::fs::create_dir_all(&to).unwrap();
        let flush_folder = |path: &Path| {
            if path == to {
                Err(std::io::Error::other("the flush failed"))
            } else {
                Ok(())
            }
        };
        let probes = Probes {
            is_dataless: &|_: &Path| false,
            available: &|_: &Path| None,
            flush_folder: &flush_folder,
        };

        let error = move_with(&from, &to, &refuse_rename, &probes).unwrap_err();

        assert!(matches!(error, StorageError::Io(_)), "{error}");
        untouched(&from, &to);
    }

    #[test]
    fn what_goes_back_leaves_only_what_was_taken_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = two_notes(dir.path());
        let projects = from.join("projects");
        std::fs::create_dir(projects.join("old")).unwrap();
        for name in [".hidden.md", "Plan.md", "old/Kept.md"] {
            std::fs::write(projects.join(name), "mine").unwrap();
        }
        let moved = move_notes_folder(&from, &to).unwrap();
        std::fs::create_dir(&projects).unwrap();
        std::fs::write(projects.join("Plan.md"), "theirs").unwrap();

        let stay = put_entries_back(&to, &from, &moved.entries);

        assert_eq!(stay, [Path::new("projects").join("Plan.md")]);
        assert_eq!(text_at(projects.join("Plan.md")), "theirs");
        assert_eq!(text_at(to.join("projects").join("Plan.md")), "mine");
        assert_eq!(text_at(from.join("Notes.md")), "one");
        assert_eq!(text_at(projects.join("Deep.md")), "two");
        for name in [".hidden.md", "old/Kept.md"] {
            assert_eq!(text_at(projects.join(name)), "mine");
        }
        assert_eq!(names_in(&to).unwrap(), ["projects"]);
        assert_eq!(names_in(&to.join("projects")).unwrap(), ["Plan.md"]);
    }

    #[test]
    fn an_entry_that_cannot_go_back_holds_back_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = two_notes(dir.path());
        let moved = move_notes_folder(&from, &to).unwrap();
        std::fs::remove_dir_all(to.join("projects")).unwrap();

        let stay = put_entries_back(&to, &from, &moved.entries);

        assert_eq!(stay, [Path::new("projects")]);
        assert_eq!(text_at(from.join("Notes.md")), "one");
    }

    /// Linux holds `Plan.md` beside `plan.md`.
    #[test]
    fn a_file_goes_back_wherever_the_disk_takes_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let (is, was) = one_file_in_each(dir.path(), "Plan.md", "plan.md");
        let is_one_name = was.join("Plan.md").exists();

        let stay = put_entries_back(&is, &was, &["Plan.md".to_string()]);

        assert_eq!(!stay.is_empty(), is_one_name);
        let place = if is_one_name { &is } else { &was };
        assert_eq!(text_at(place.join("Plan.md")), "mine");
        assert_eq!(text_at(was.join("plan.md")), "theirs");
    }

    /// The way back is a copy as well when the two folders are on two disks.
    #[test]
    fn what_is_written_while_the_files_are_copied_back_goes_along_or_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let (is, was) = two_notes(dir.path());
        let flush_folder = |path: &Path| {
            if path == was {
                std::fs::write(is.join("Notes.md"), "one, and more")?;
                std::fs::write(is.join("projects").join("New.md"), "new")?;
            }
            Ok(())
        };
        let probes = Probes {
            is_dataless: &|_: &Path| false,
            available: &|_: &Path| None,
            flush_folder: &flush_folder,
        };
        let names = entries_in(&is).unwrap();

        let stay = put_entries_back_with(&is, &was, &names, &refuse_rename, &probes);

        assert_eq!(stay, [Path::new("Notes.md")]);
        assert_eq!(text_at(is.join("Notes.md")), "one, and more");
        assert_eq!(text_at(was.join("Notes.md")), "one");
        for (name, text) in [("Deep.md", "two"), ("New.md", "new")] {
            assert_eq!(text_at(was.join("projects").join(name)), text);
        }
        assert_eq!(names_in(&is).unwrap(), ["Notes.md"]);
    }

    #[test]
    fn a_move_is_undone_by_moving_its_entries_back() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = two_notes(dir.path());
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(to.join("Theirs.md"), "theirs").unwrap();

        let moved = move_notes_folder(&from, &to).unwrap();
        assert_eq!(
            moved.entries,
            vec!["Notes.md".to_string(), "projects".to_string()]
        );
        let stay = put_entries_back(&to, &from, &moved.entries);

        assert!(stay.is_empty(), "{stay:?}");
        assert_eq!(
            std::fs::read_to_string(from.join("projects").join("Deep.md")).unwrap(),
            "two"
        );
        assert_eq!(entries_in(&to).unwrap(), vec!["Theirs.md".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_copied_as_a_link_and_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("big.log"), "not a note").unwrap();
        std::os::unix::fs::symlink(&elsewhere, from.join("linked")).unwrap();

        let outcome = move_notes_folder_renaming(&from, &to, &refuse_rename).unwrap();

        assert_eq!(outcome.moved, 1);
        let moved = to.join("linked");
        assert!(std::fs::symlink_metadata(&moved)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_link(&moved).unwrap(), elsewhere);
        assert!(
            elsewhere.join("big.log").exists(),
            "removing the original link left what it pointed at alone"
        );
    }

    #[test]
    fn what_is_copied_stays_in_the_old_folder_until_it_is_cleared_out() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = two_notes(dir.path());

        let placed = place_with(&from, &to, &refuse_rename, &Probes::FILESYSTEM).unwrap();
        for folder in [&from, &to] {
            assert_eq!(entries_in(folder).unwrap(), placed.outcome().entries);
        }

        let outcome = placed.clear_out();
        assert_eq!(entries_in(&from).unwrap(), Vec::<String>::new());
        assert_eq!(entries_in(&to).unwrap(), outcome.entries);
        assert!(outcome.left_behind.is_empty() && outcome.late.is_empty());
    }

    #[test]
    fn a_copy_that_is_taken_back_leaves_the_old_folder_whole_and_the_new_one_empty() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = two_notes(dir.path());
        let before = entries_in(&from).unwrap();

        let placed = place_with(&from, &to, &refuse_rename, &Probes::FILESYSTEM).unwrap();
        assert_eq!(placed.take_back(), Vec::<PathBuf>::new());

        assert_eq!(entries_in(&from).unwrap(), before);
        assert_eq!(names_in(&to).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn a_file_made_while_the_others_are_copied_goes_along() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = two_notes(dir.path());
        let made = from.join("Made meanwhile.md");
        let is_made = std::cell::Cell::new(false);
        let flush_folder = |_: &Path| match is_made.replace(true) {
            true => Ok(()),
            false => std::fs::write(&made, "typed meanwhile"),
        };
        let probes = Probes {
            flush_folder: &flush_folder,
            ..Probes::FILESYSTEM
        };

        let outcome = move_with(&from, &to, &refuse_rename, &probes).unwrap();

        assert!(outcome.entries.contains(&"Made meanwhile.md".to_string()));
        assert_eq!(outcome.moved, outcome.entries.len());
        assert!(outcome.left_behind.is_empty());
        assert_eq!(entries_in(&from).unwrap(), Vec::<String>::new());
        assert_eq!(
            std::fs::read_to_string(to.join("Made meanwhile.md")).unwrap(),
            "typed meanwhile"
        );
    }

    #[test]
    fn a_file_made_after_the_new_folder_was_recorded_goes_along_or_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = two_notes(dir.path());
        let placed = place_with(&from, &to, &rename_no_replace, &Probes::FILESYSTEM).unwrap();
        for name in ["Late.md", "Taken.md"] {
            std::fs::write(from.join(name), "typed late").unwrap();
        }
        std::fs::write(to.join("Taken.md"), "another file").unwrap();

        let outcome = placed.clear_out();

        assert_eq!(outcome.late, ["Late.md"]);
        assert_eq!(outcome.left_behind, ["Taken.md"]);
        assert!(!outcome.entries.contains(&"Late.md".to_string()));
        assert_eq!(
            std::fs::read_to_string(to.join("Late.md")).unwrap(),
            "typed late"
        );
        assert_eq!(
            std::fs::read_to_string(to.join("Taken.md")).unwrap(),
            "another file"
        );
    }

    #[test]
    fn what_names_a_file_still_in_the_old_folder_stays_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = two_notes(dir.path());
        let (there, gone) = (from.join("Still there.md"), from.join("Gone.md"));
        std::fs::write(&there, "text").unwrap();
        let named = [&there, &gone].map(|path| path_text(path));

        let moved = FolderMove::new(&from, &to, &["Notes.md".to_string()], named.clone());

        assert_eq!(moved.destination(&named[0]), None);
        assert_eq!(
            moved.destination(&named[1]),
            Some(path_text(&to.join("Gone.md")))
        );
    }

    #[test]
    fn a_folder_that_cannot_be_listed_is_not_one_without_files() {
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("to");

        let error = move_notes_folder(&dir.path().join("gone"), &to).unwrap_err();

        assert!(matches!(error, StorageError::NotesFolderUnreadable { .. }));
        assert!(!to.exists());
    }

    /// Another program can write into the old folder until the originals go.
    #[test]
    fn what_is_written_into_the_old_folder_after_the_copy_goes_along_or_stays() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = two_notes(dir.path());
        std::fs::write(from.join("projects").join("Kept.md"), "three").unwrap();
        let flush_folder = |path: &Path| {
            if path == to {
                std::fs::write(from.join("Notes.md"), "one, and more")?;
                std::fs::write(from.join("projects").join("New.md"), "new")?;
            }
            Ok(())
        };
        let probes = Probes {
            is_dataless: &|_: &Path| false,
            available: &|_: &Path| None,
            flush_folder: &flush_folder,
        };

        let outcome = move_with(&from, &to, &refuse_rename, &probes).unwrap();

        assert_eq!(text_at(from.join("Notes.md")), "one, and more");
        assert_eq!(text_at(to.join("Notes.md")), "one");
        assert_eq!(outcome.left_behind, ["Notes.md"]);
        assert_eq!(text_at(to.join("projects").join("New.md")), "new");
        for name in ["Deep.md", "Kept.md", "New.md"] {
            assert!(to.join("projects").join(name).exists());
        }
        assert!(!from.join("projects").exists());
    }

    #[test]
    fn a_copy_across_leaves_no_staging_folder_behind() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        std::fs::create_dir_all(from.join("projects")).unwrap();
        std::fs::write(from.join("Notes.md"), "one").unwrap();
        std::fs::write(from.join("projects").join("Deep.md"), "two").unwrap();

        move_notes_folder_renaming(&from, &to, &refuse_rename).unwrap();

        let mut names: Vec<String> = std::fs::read_dir(&to)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["Notes.md".to_string(), "projects".to_string()]);
    }

    fn store_with_rows(dir: &Path, paths: &[&str]) -> BufferStore {
        let conn = crate::database::connection::open_database(&dir.join("jotra.db")).unwrap();
        crate::database::migrations::run_migrations(&conn).unwrap();
        let buffers = dir.join("buffers");
        std::fs::create_dir_all(&buffers).unwrap();
        let store = BufferStore::new(conn, buffers);
        let mut manager = jotra_core::buffer::manager::BufferManager::new();
        for path in paths {
            let doc = manager.create_buffer(None).unwrap();
            store.insert(&doc).unwrap();
            store.attach_source_path(&doc.id, path).unwrap();
        }
        store
    }

    fn source_paths(store: &BufferStore) -> Vec<String> {
        let mut paths: Vec<String> = queries::list_source_paths(store.connection())
            .unwrap()
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn rows_are_repointed_all_together_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("Jotra");
        let to = dir.path().join("Moved");
        let first = from.join("a.md").to_string_lossy().into_owned();
        let second = from.join("b.md").to_string_lossy().into_owned();
        let store = store_with_rows(dir.path(), &[&first, &second]);
        // The second row refuses its update, the way a disk error part way
        // through would.
        store
            .connection()
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER refuse BEFORE UPDATE OF source_path ON buffers \
                 WHEN OLD.source_path = '{second}' BEGIN SELECT RAISE(ABORT, 'refused'); END;"
            ))
            .unwrap();

        let entries = ["a.md".to_string(), "b.md".to_string()];
        let taken = FolderMove::new(&from, &to, &entries, []);
        assert!(repoint_rows(&store, &taken).is_err());
        assert_eq!(source_paths(&store), vec![first.clone(), second.clone()]);

        store
            .connection()
            .execute_batch("DROP TRIGGER refuse;")
            .unwrap();
        let moved = repoint_rows(&store, &taken).unwrap();
        assert_eq!(moved.len(), 2);
        assert!(source_paths(&store)
            .iter()
            .all(|path| Path::new(path).starts_with(&to)));
    }

    /// The index writes through a connection of its own, and the window's
    /// other stores through theirs.
    #[test]
    fn rows_are_repointed_after_a_write_another_connection_is_making() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("Jotra");
        let to = dir.path().join("Moved");
        let note = from.join("a.md").to_string_lossy().into_owned();
        let store = store_with_rows(dir.path(), &[&note]);
        let other =
            crate::database::connection::open_database(&dir.path().join("jotra.db")).unwrap();
        other
            .execute_batch("BEGIN IMMEDIATE; UPDATE buffers SET cursor_pos = 1;")
            .unwrap();
        let writing = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            other.execute_batch("COMMIT").unwrap();
        });

        let entries = ["a.md".to_string()];
        let moved = repoint_rows(&store, &FolderMove::new(&from, &to, &entries, []));

        writing.join().unwrap();
        assert_eq!(moved.unwrap().len(), 1);
    }

    #[test]
    fn what_names_a_file_goes_where_the_move_took_it() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("Jotra");
        let to = dir.path().join("Moved");
        std::fs::create_dir_all(to.join("theirs")).unwrap();
        std::fs::write(to.join("Plan.md"), "theirs").unwrap();
        std::fs::write(to.join("theirs").join("Deep.md"), "theirs").unwrap();
        let entries = ["Cafe\u{301}.md".to_string(), "projects".to_string()];
        let named = |name: &str| from.join(name).to_string_lossy().into_owned();
        let moved = FolderMove::new(
            &from,
            &to,
            &entries,
            [
                "projects/a.md",
                "Gone.md",
                "theirs/Gone.md",
                "Plan.md",
                "theirs/Deep.md",
            ]
            .map(named),
        );
        let goes = |name: &str| moved.destination(&named(name)).map(PathBuf::from);

        assert_eq!(goes("projects/a.md"), Some(to.join("projects/a.md")));
        assert_eq!(goes("Caf\u{e9}.md"), Some(to.join("Caf\u{e9}.md")));
        assert_eq!(
            goes("Gone.md"),
            Some(to.join("Gone.md")),
            "a file that is gone is put back beside the others"
        );
        assert_eq!(goes("theirs/Gone.md"), Some(to.join("theirs/Gone.md")));

        assert_eq!(goes("Plan.md"), None, "another file has that place");
        assert_eq!(goes("theirs/Deep.md"), None);
        assert_eq!(goes(".hidden.md"), None, "a move leaves it where it is");
        assert_eq!(goes(".obsidian/notes.md"), None);
        assert_eq!(
            moved.destination(&dir.path().join("x.md").to_string_lossy()),
            None
        );
        assert_eq!(moved.destination(&from.to_string_lossy()), None);

        assert_eq!(moved.from(), from);
        assert_eq!(moved.now_at(&from), Some(to.clone()));
        assert_eq!(
            moved.now_at(&from.join("projects")),
            Some(to.join("projects"))
        );
        assert_eq!(moved.now_at(&from.join("Plan.md")), None);
        assert_eq!(moved.now_at(dir.path()), None);

        for (name, is_taken) in [
            ("projects/a.md", true),
            ("Caf\u{e9}.md", true),
            ("Gone.md", false),
            ("theirs/Deep.md", false),
            (".hidden.md", false),
        ] {
            assert_eq!(moved.took(&from.join(name)), is_taken, "{name}");
        }
        assert!(!moved.took(&to.join("projects/a.md")));
    }

    #[test]
    fn a_row_names_its_file_and_the_one_the_migration_placed() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_with_rows(dir.path(), &["/notes/a.md", "/notes/b.md"]);
        let (id, _) = queries::list_source_paths(store.connection())
            .unwrap()
            .remove(0);
        queries::set_migrated_path(store.connection(), &id, "/notes/Recovered/a.md").unwrap();

        let mut named = files_named_by_rows(&store).unwrap();
        named.sort();

        assert_eq!(
            named,
            ["/notes/Recovered/a.md", "/notes/a.md", "/notes/b.md"]
        );
    }

    /// Every command waits for the store while the rows are written.
    #[test]
    fn rows_are_repointed_without_a_look_at_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("Jotra");
        let to = dir.path().join("Moved");
        let path = |name: &str| from.join(name).to_string_lossy().into_owned();
        let (gone, replaced) = (path("Gone.md"), path("Replaced.md"));
        let store = store_with_rows(dir.path(), &[&gone, &replaced]);
        std::fs::create_dir(&to).unwrap();
        std::fs::write(to.join("Replaced.md"), "another file").unwrap();
        let named = files_named_by_rows(&store).unwrap();
        let moved = FolderMove::new(&from, &to, &[], named);

        let held = lookup::SharedHold::taken_at(std::panic::Location::caller());
        let repointed = repoint_rows(&store, &moved);
        drop(held);

        let repointed: Vec<String> = repointed.unwrap().into_iter().map(|row| row.to).collect();
        assert_eq!(repointed, [to.join("Gone.md").to_string_lossy()]);
    }

    #[test]
    fn every_entry_including_a_subfolder_moves() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        std::fs::create_dir_all(from.join("projects")).unwrap();
        std::fs::write(from.join("Notes.md"), "one").unwrap();
        std::fs::write(from.join("projects").join("Deep.md"), "two").unwrap();

        let outcome = move_notes_folder(&from, &to).unwrap();
        assert_eq!(outcome.moved, 2);
        assert!(outcome.collided.is_empty());
        assert_eq!(std::fs::read_to_string(to.join("Notes.md")).unwrap(), "one");
        assert_eq!(
            std::fs::read_to_string(to.join("projects").join("Deep.md")).unwrap(),
            "two"
        );
        assert_eq!(entries_in(&from).unwrap(), Vec::<String>::new());
    }
}
