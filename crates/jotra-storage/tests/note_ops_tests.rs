//! Creating, renaming, trashing and copying the files notes live in
//! (ADR-028 §3).

use std::path::{Path, PathBuf};

use jotra_core::buffer::document::{BufferDocument, BufferStatus};
use jotra_core::buffer::manager::BufferManager;
use jotra_core::hash::sha256_bytes;
use jotra_core::notes::guard::DiskState;
use jotra_core::notes::WriteOrigin;
use jotra_storage::atomic::CarriedMetadata;
use jotra_storage::buffer_store::BufferStore;
use jotra_storage::database::connection::open_database;
use jotra_storage::database::migrations::run_migrations;
use jotra_storage::errors::{StorageError, StorageResult};
use jotra_storage::identity::read_identity;
use jotra_storage::note_ops::{self, KeptCopy, TrashedFile};
use tempfile::TempDir;

#[cfg(target_os = "macos")]
#[path = "support/disk_image.rs"]
mod disk_image;

/// A stem of the shape `jotra_core::notes::minted_stem` mints, fixed so the
/// expectations can be read.
const MINTED: &str = "jotra-260921-0748";

/// What the file holds right now, as the adapter records it after a read.
fn recorded(path: &Path) -> DiskState {
    let bytes = std::fs::read(path).expect("read");
    let metadata = std::fs::metadata(path).expect("metadata");
    DiskState {
        hash: sha256_bytes(&bytes),
        size: metadata.len(),
        mtime: metadata.modified().ok(),
    }
}

#[test]
fn create_note_writes_a_file_immediately() {
    let root = TempDir::new().expect("temp dir");

    let path = note_ops::create_note(
        root.path(),
        "2026-08-29",
        "md",
        WriteOrigin::Editor,
        None,
        None,
    )
    .expect("create");

    assert!(path.exists(), "{} was not created", path.display());
    assert_eq!(path, root.path().join("2026-08-29.md"));
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "");
}

#[cfg(unix)]
#[test]
fn create_note_refuses_rather_than_writing_over_a_note_the_dedupe_could_not_see() {
    use std::os::unix::fs::PermissionsExt;

    // The dedupe learns which names are taken by listing the folder. A folder
    // it cannot list reads as empty, and the write that follows replaces
    // whatever is at the path, so a note that was already there loses its text.
    let root = TempDir::new().expect("temp dir");
    let existing = root.path().join("Notes.md");
    std::fs::write(&existing, "first").expect("seed");
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o300)).expect("chmod");

    let outcome =
        note_ops::create_note(root.path(), "Notes", "md", WriteOrigin::Editor, None, None);

    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).expect("chmod");
    assert!(
        matches!(outcome, Err(StorageError::NoteNameTaken { .. })),
        "expected the name to be refused, got {outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&existing).expect("read"),
        "first",
        "the note that was already there was written over"
    );
}

#[test]
fn create_note_refuses_a_name_a_dangling_link_already_holds() {
    let root = TempDir::new().expect("temp dir");
    let link = root.path().join("Notes.md");
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.path().join("gone"), &link).expect("link");
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(root.path().join("gone"), &link).expect("link");

    // The dedupe sees the name and picks `Notes-2.md`, so this only proves the
    // link is not followed and written through when the listing is what fails.
    let path = note_ops::create_note(root.path(), "Notes", "md", WriteOrigin::Editor, None, None)
        .expect("create");
    assert_eq!(path, root.path().join("Notes-2.md"));
    assert!(
        link.symlink_metadata().is_ok(),
        "the link was replaced by a file"
    );
}

#[test]
fn create_note_makes_a_second_note_beside_a_decomposed_name() {
    // APFS stores the name decomposed and answers to both spellings. A dedupe
    // comparing bytes reads "Café.md" as free, picks it, and the write is
    // refused because the filesystem says that file is already there. Nothing
    // the user can do changes the outcome, so the note is uncreatable.
    let root = TempDir::new().expect("temp dir");
    let decomposed = root.path().join("Cafe\u{301}.md");
    std::fs::write(&decomposed, "first").expect("seed");

    let path = note_ops::create_note(
        root.path(),
        "Caf\u{e9}",
        "md",
        WriteOrigin::Editor,
        None,
        None,
    )
    .expect("create");

    assert_eq!(path, root.path().join("Café-2.md"));
    assert_eq!(
        std::fs::read_to_string(&decomposed).expect("read"),
        "first",
        "the note that was already there was written over"
    );
}

#[test]
fn create_note_dedupes_against_an_existing_name() {
    let root = TempDir::new().expect("temp dir");
    std::fs::write(root.path().join("Notes.md"), "first").expect("seed");

    let path = note_ops::create_note(root.path(), "Notes", "md", WriteOrigin::Editor, None, None)
        .expect("create");

    assert_eq!(path, root.path().join("Notes-2.md"));
    assert_eq!(
        std::fs::read_to_string(root.path().join("Notes.md")).expect("read"),
        "first",
        "the note that was already there was written over"
    );
}

#[test]
fn rename_note_moves_the_file_and_the_old_name_is_gone() {
    let root = TempDir::new().expect("temp dir");
    let from = root.path().join("2026-08-29.md");
    std::fs::write(&from, "the text").expect("seed");
    let last_known = recorded(&from);

    let to = note_ops::rename_note(
        &from,
        "Grocery list",
        Some(last_known),
        WriteOrigin::Editor,
        None,
    )
    .expect("rename");

    assert_eq!(to, root.path().join("Grocery list.md"));
    assert!(!from.exists(), "the old name is still there");
    assert_eq!(std::fs::read_to_string(&to).expect("read"), "the text");
}

#[test]
fn a_prepared_rename_moves_nothing_until_it_is_committed() {
    let root = TempDir::new().expect("temp dir");
    let from = root.path().join("2026-08-29.md");
    std::fs::write(&from, "the text").expect("seed");
    let last_known = recorded(&from);

    let prepared = note_ops::prepare_rename(
        &from,
        "Grocery list",
        Some(last_known),
        WriteOrigin::Editor,
        None,
    )
    .expect("prepare");
    assert_eq!(prepared.to(), root.path().join("Grocery list.md"));
    assert!(
        from.exists() && !prepared.to().exists(),
        "the file moved early"
    );

    let to = prepared.commit().expect("commit");
    assert!(!from.exists(), "the old name is still there");
    assert_eq!(std::fs::read_to_string(&to).expect("read"), "the text");
}

#[test]
fn a_name_taken_after_the_checks_stops_the_move() {
    let root = TempDir::new().expect("temp dir");
    let from = root.path().join("2026-08-29.md");
    std::fs::write(&from, "the text").expect("seed");
    let last_known = recorded(&from);

    let prepared = note_ops::prepare_rename(
        &from,
        "Grocery list",
        Some(last_known),
        WriteOrigin::Editor,
        None,
    )
    .expect("prepare");
    let taken = root.path().join("Grocery list.md");
    std::fs::write(&taken, "somebody else's").expect("seed");

    match prepared.commit().expect_err("the move should stop") {
        StorageError::NoteNameTaken { name, folder } => {
            assert_eq!(name, "Grocery list.md");
            assert_eq!(folder, root.path());
        }
        other => panic!("expected a taken name, got {other:?}"),
    }
    assert_eq!(std::fs::read_to_string(&from).expect("read"), "the text");
    assert_eq!(
        std::fs::read_to_string(&taken).expect("read"),
        "somebody else's",
        "the file that took the name was written over"
    );
}

#[test]
fn rename_to_a_colliding_name_refuses_and_names_the_collision() {
    let root = TempDir::new().expect("temp dir");
    let from = root.path().join("2026-08-29.md");
    std::fs::write(&from, "the text").expect("seed");
    let taken = root.path().join("Grocery list.md");
    std::fs::write(&taken, "somebody else's").expect("seed");
    let last_known = recorded(&from);

    let error = note_ops::rename_note(
        &from,
        "Grocery list",
        Some(last_known),
        WriteOrigin::Editor,
        None,
    )
    .expect_err("the rename should stop");

    match error {
        StorageError::NoteNameTaken { name, folder } => {
            assert_eq!(name, "Grocery list.md");
            assert_eq!(folder, root.path());
        }
        other => panic!("expected a taken name, got {other:?}"),
    }
    assert!(from.exists(), "the note being renamed was moved anyway");
    assert_eq!(
        std::fs::read_to_string(&taken).expect("read"),
        "somebody else's",
        "the file already there was written over"
    );
}

#[test]
fn rename_to_an_empty_name_refuses() {
    let root = TempDir::new().expect("temp dir");
    let from = root.path().join("2026-08-29.md");
    std::fs::write(&from, "the text").expect("seed");

    let error = note_ops::rename_note(
        &from,
        "   ",
        Some(recorded(&from)),
        WriteOrigin::Editor,
        None,
    )
    .expect_err("no name");

    assert!(matches!(error, StorageError::NoteNameEmpty), "{error:?}");
    assert!(from.exists());
}

#[test]
fn rename_goes_through_the_disk_state_guard() {
    let root = TempDir::new().expect("temp dir");
    let from = root.path().join("2026-08-29.md");
    std::fs::write(&from, "what Jotra read").expect("seed");
    let last_known = recorded(&from);
    std::fs::write(&from, "what somebody else wrote").expect("write");

    let error = note_ops::rename_note(
        &from,
        "Grocery list",
        Some(last_known),
        WriteOrigin::Editor,
        None,
    )
    .expect_err("the rename should stop");

    match error {
        StorageError::SourceChangedOnDisk {
            path,
            conflict_copy,
            ..
        } => {
            assert_eq!(path, from.to_string_lossy());
            assert!(
                conflict_copy.is_none(),
                "a rename carries no text, so it writes no copy"
            );
        }
        other => panic!("expected a changed file, got {other:?}"),
    }
    assert!(
        from.exists(),
        "the file was moved out from under the change"
    );
    assert_eq!(
        std::fs::read_to_string(&from).expect("read"),
        "what somebody else wrote"
    );
    assert!(!root.path().join("Grocery list.md").exists());
}

#[test]
fn restore_trashed_puts_the_bytes_back_as_they_were() {
    let root = TempDir::new().expect("temp dir");
    let path = root.path().join("gone").join("Plan.txt");
    // CRLF and a byte that is not UTF-8: the restore writes what the file held.
    let bytes = b"line one\r\nl\xe9gume\r\n".to_vec();
    let stamped = std::cell::RefCell::new(Vec::new());
    let hook = |at: &Path, written: &[u8]| {
        stamped
            .borrow_mut()
            .push((at.to_path_buf(), written.to_vec()))
    };

    note_ops::restore_trashed(&path, &bytes, None, Some(&hook), None).expect("restore");

    assert_eq!(std::fs::read(&path).expect("read back"), bytes);
    assert_eq!(
        stamped.borrow().first().map(|(at, _)| at.clone()),
        Some(path.clone())
    );
}

#[test]
fn restore_trashed_never_replaces_a_file_at_the_path() {
    let root = TempDir::new().expect("temp dir");
    let path = root.path().join("Plan.md");
    std::fs::write(&path, "written since").expect("seed");

    let error =
        note_ops::restore_trashed(&path, b"the old text", None, None, None).expect_err("taken");

    assert!(matches!(error, StorageError::NoteNameTaken { ref name, .. } if name == "Plan.md"));
    assert_eq!(
        std::fs::read_to_string(&path).expect("read"),
        "written since"
    );
}

/// A folder standing in for the system's trash, which says where it puts a
/// file as the one on macOS does.
struct StandInTrash {
    folder: TempDir,
}

impl StandInTrash {
    fn new() -> Self {
        Self {
            folder: TempDir::new().expect("temp dir"),
        }
    }

    fn take(&self, path: &Path) -> StorageResult<Option<PathBuf>> {
        let place = self
            .folder
            .path()
            .join(path.file_name().expect("a file name"));
        std::fs::rename(path, &place)?;
        Ok(Some(place))
    }

    fn holds(&self, name: &str) -> bool {
        self.folder.path().join(name).exists()
    }
}

/// Trashes the file at `path` into `trash`, keeping what an Undo keeps.
fn trash_into(trash: &StandInTrash, path: &Path) -> (TrashedFile, Vec<u8>, CarriedMetadata) {
    let bytes = std::fs::read(path).expect("read");
    let metadata = CarriedMetadata::of(path);
    let trashed = note_ops::move_to_trash(path, &|path| trash.take(path)).expect("trash");
    (trashed, bytes, metadata)
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).expect("stat").permissions().mode() & 0o777
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

#[test]
fn trash_note_does_not_unlink() {
    // On a disk of its own, whose Trash is not the user's.
    #[cfg(target_os = "macos")]
    let root = disk_image::DiskImage::mounted();
    #[cfg(target_os = "macos")]
    let root = root.root();
    #[cfg(not(target_os = "macos"))]
    let root = TempDir::new().expect("temp dir");
    #[cfg(not(target_os = "macos"))]
    let root = root.path();
    let path = root.join("2026-08-29.md");
    std::fs::write(&path, "the text").expect("seed");

    note_ops::trash_note(&path).expect("trash");

    assert!(!path.exists(), "the note is still at its path");

    // A real Trash cannot be asserted from a test, so the guarantee that the
    // note went there rather than being unlinked is enforced on the source:
    // nothing in the module may reach `remove_file`.
    let code = module_source();
    assert!(
        !code.contains("remove_file"),
        "note_ops reaches remove_file; a deleted note has to be recoverable"
    );
    assert!(!code.contains("remove_dir"), "note_ops reaches remove_dir");
}

#[test]
fn the_trash_never_goes_through_finder() {
    // Driving Finder sends an Apple Event, which a hardened, notarized build
    // has no entitlement for: the delete would prompt or fail and the note
    // would stay where it is. The route has to be NSFileManager, and no future
    // edit may quietly put Finder back.
    let source = module_source();
    assert!(
        !source.contains("DeleteMethod") && !source.contains("NSAppleScript"),
        "note_ops selects a delete route that can go through Finder, which a shipped build cannot use"
    );
    assert!(
        source.contains("trashItemAtURL_resultingItemURL_error"),
        "note_ops no longer asks NSFileManager for the move to the Trash"
    );
}

#[test]
fn a_folder_where_the_file_was_is_neither_trashed_nor_renamed() {
    let root = TempDir::new().expect("temp dir");
    let path = root.path().join("config");
    std::fs::create_dir(&path).expect("mkdir");
    std::fs::write(path.join("inner.txt"), "in the folder").expect("seed");
    let trash = StandInTrash::new();

    let trashing = note_ops::move_to_trash(&path, &|path| trash.take(path));
    let renaming = note_ops::prepare_rename_to(&path, "other", None, WriteOrigin::Editor, None);
    let renaming_a_note = note_ops::rename_note(&path, "other", None, WriteOrigin::Editor, None);

    for error in [
        trashing.expect_err("a folder went to the trash"),
        renaming.expect_err("a folder passed the checks"),
        renaming_a_note.expect_err("a folder was renamed"),
    ] {
        assert!(
            matches!(error, StorageError::NotAFile { path: ref at } if *at == path),
            "{error:?}"
        );
    }
    assert!(!trash.holds("config"));
    assert_eq!(
        std::fs::read_to_string(path.join("inner.txt")).expect("read"),
        "in the folder"
    );
}

#[cfg(unix)]
#[test]
fn a_trashed_file_comes_back_as_the_file_it_was() {
    let root = TempDir::new().expect("temp dir");
    let path = root.path().join("deploy.sh");
    std::fs::write(&path, "#!/bin/sh\n").expect("seed");
    set_mode(&path, 0o755);
    let before = read_identity(&path);
    let trash = StandInTrash::new();

    let (trashed, bytes, metadata) = trash_into(&trash, &path);
    assert!(!path.exists() && trash.holds("deploy.sh"));
    assert!(trashed.is_in_trash());
    let stamped = std::cell::RefCell::new(Vec::new());
    let hook = |at: &Path, held: &[u8]| {
        stamped
            .borrow_mut()
            .push((at.to_path_buf(), held.to_vec(), at.exists()))
    };

    let kept = KeptCopy {
        bytes: &bytes,
        metadata: &metadata,
    };
    note_ops::put_back(&trashed, Some(kept), Some(&hook), None).expect("put back");

    assert_eq!(read_identity(&path), before, "another file came back");
    assert_eq!(mode_of(&path), 0o755);
    assert_eq!(
        *stamped.borrow(),
        [(path.clone(), bytes, false)],
        "the watcher reads the file coming back as somebody else's"
    );
    assert!(
        !trash.holds("deploy.sh"),
        "the trash kept a copy of a file that was put back"
    );
    assert!(!trashed.is_in_trash());
}

#[test]
fn a_trashed_file_is_put_back_into_a_folder_that_went_since() {
    let root = TempDir::new().expect("temp dir");
    let folder = root.path().join("drafts");
    std::fs::create_dir(&folder).expect("mkdir");
    let path = folder.join("Plan.md");
    std::fs::write(&path, "the plan").expect("seed");
    let trash = StandInTrash::new();
    let (trashed, _, _) = trash_into(&trash, &path);
    std::fs::remove_dir(&folder).expect("rmdir");

    note_ops::put_back(&trashed, None, None, None).expect("put back");

    assert_eq!(std::fs::read_to_string(&path).expect("read"), "the plan");
}

#[test]
fn putting_a_trashed_file_back_never_replaces_one() {
    let root = TempDir::new().expect("temp dir");
    let path = root.path().join("Plan.md");
    std::fs::write(&path, "the plan").expect("seed");
    let trash = StandInTrash::new();
    let (trashed, bytes, metadata) = trash_into(&trash, &path);
    std::fs::write(&path, "written since").expect("another file");

    let kept = KeptCopy {
        bytes: &bytes,
        metadata: &metadata,
    };
    let error = note_ops::put_back(&trashed, Some(kept), None, None).expect_err("taken");

    assert!(
        matches!(error, StorageError::NoteNameTaken { ref name, .. } if name == "Plan.md"),
        "{error:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).expect("read"),
        "written since"
    );
    assert!(trash.holds("Plan.md"), "the trashed file went with it");
}

#[test]
fn another_file_in_its_place_in_the_trash_is_not_put_back() {
    let root = TempDir::new().expect("temp dir");
    let path = root.path().join("Plan.md");
    std::fs::write(&path, "the plan").expect("seed");
    let trash = StandInTrash::new();
    let (trashed, bytes, metadata) = trash_into(&trash, &path);
    let place = trashed.place.clone().expect("where it went");
    let other = root.path().join("other");
    std::fs::write(&other, "another plan").expect("seed");
    std::fs::rename(&other, &place).expect("take its place");

    assert!(!trashed.is_in_trash());
    let error = note_ops::put_back(&trashed, None, None, None).expect_err("another file");
    assert!(
        matches!(error, StorageError::NotInTrash { path: ref at } if *at == path),
        "{error:?}"
    );
    assert!(!path.exists());

    let kept = KeptCopy {
        bytes: &bytes,
        metadata: &metadata,
    };
    note_ops::put_back(&trashed, Some(kept), None, None).expect("the kept bytes");
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "the plan");
    assert_eq!(
        std::fs::read_to_string(&place).expect("read"),
        "another plan"
    );
}

#[cfg(unix)]
#[test]
fn a_file_the_trash_will_not_let_go_is_written_again_with_what_it_carried() {
    // A folder nothing can be moved out of refuses as macOS does when the app
    // may not reach into the Trash.
    // SAFETY: reads the process's effective user id.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let root = TempDir::new().expect("temp dir");
    let path = root.path().join("deploy.sh");
    std::fs::write(&path, "#!/bin/sh\n").expect("seed");
    set_mode(&path, 0o755);
    let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(90 * 86_400);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|file| file.set_modified(long_ago))
        .expect("an old file");
    let before = std::fs::metadata(&path).expect("stat");
    let trash = StandInTrash::new();
    let (trashed, bytes, metadata) = trash_into(&trash, &path);
    set_mode(trash.folder.path(), 0o555);
    let stamped = std::cell::RefCell::new(Vec::new());
    let hook = |at: &Path, written: &[u8]| {
        stamped
            .borrow_mut()
            .push((at.to_path_buf(), written.to_vec()))
    };

    let refused = note_ops::put_back(&trashed, None, Some(&hook), None);
    let written = note_ops::put_back(
        &trashed,
        Some(KeptCopy {
            bytes: &bytes,
            metadata: &metadata,
        }),
        Some(&hook),
        None,
    );
    set_mode(trash.folder.path(), 0o755);

    assert!(
        matches!(refused, Err(StorageError::Io(ref error)) if error.kind() == std::io::ErrorKind::PermissionDenied),
        "{refused:?}"
    );
    written.expect("the kept bytes");
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "#!/bin/sh\n");
    assert_eq!(mode_of(&path), 0o755, "the script can no longer run");
    let after = std::fs::metadata(&path).expect("stat");
    assert_eq!(
        after.modified().expect("modified"),
        before.modified().expect("modified")
    );
    #[cfg(target_os = "macos")]
    assert_eq!(
        after.created().expect("created"),
        before.created().expect("created")
    );
    assert!(trash.holds("deploy.sh"));
    assert!(
        stamped
            .borrow()
            .iter()
            .all(|(at, held)| *at == path && *held == bytes),
        "the watcher reads the file coming back as somebody else's"
    );
    assert!(!stamped.borrow().is_empty());
}

#[cfg(target_os = "macos")]
#[test]
fn the_system_trash_says_where_it_put_a_file_and_gives_it_back() {
    let disk = disk_image::DiskImage::mounted();
    for name in ["deploy.sh", "résumé.md", "ملاحظات.txt", "a b %20 #1.md"] {
        let path = disk.root().join(name);
        std::fs::write(&path, name).expect("seed");
        set_mode(&path, 0o755);
        let before = read_identity(&path);

        let trashed =
            note_ops::move_to_trash(&path, &note_ops::system_trash).expect("move to the trash");

        let place = trashed.place.as_deref().expect("where it went");
        let place = place.canonicalize().expect("the file is there");
        assert!(!path.exists(), "{name} is still at its path");
        assert!(place.starts_with(disk.root()), "{}", place.display());
        assert!(trashed.is_in_trash(), "{name} at {}", place.display());

        note_ops::put_back(&trashed, None, None, None).expect("put back");
        assert_eq!(read_identity(&path), before, "another {name} came back");
        assert_eq!(mode_of(&path), 0o755);
        assert!(!trashed.is_in_trash());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn the_system_trash_says_why_it_refuses_a_file_where_it_can() {
    use jotra_storage::errors::TrashRefusal;

    let disk = disk_image::DiskImage::mounted();
    let folder = disk.root().join("locked folder");
    std::fs::create_dir(&folder).expect("mkdir");
    let inside = folder.join("a.txt");
    std::fs::write(&inside, "a").expect("seed");
    set_mode(&folder, 0o555);
    let not_permitted = note_ops::system_trash(&inside);
    set_mode(&folder, 0o755);
    assert!(
        matches!(
            not_permitted,
            Err(StorageError::TrashRefused {
                refusal: TrashRefusal::NotPermitted,
                ..
            })
        ),
        "{not_permitted:?}"
    );

    // The same code comes back for a file that is locked itself, which is not
    // the folder's doing.
    let locked = disk.root().join("locked.txt");
    std::fs::write(&locked, "b").expect("seed");
    chflags(&locked, "uchg");
    let refused = note_ops::system_trash(&locked);
    chflags(&locked, "nouchg");
    assert!(
        matches!(refused, Err(StorageError::NoteTrash { .. })),
        "{refused:?}"
    );

    let missing = note_ops::system_trash(&disk.root().join("gone.txt"));
    assert!(
        matches!(missing, Err(StorageError::NoteTrash { .. })),
        "{missing:?}"
    );

    disk.remount_read_only();
    let no_trash = note_ops::system_trash(&locked);
    assert!(
        matches!(
            no_trash,
            Err(StorageError::TrashRefused {
                refusal: TrashRefusal::NoTrash,
                ..
            })
        ),
        "{no_trash:?}"
    );
    // The command line answers every refusal alike.
    let for_the_command = note_ops::trash_note(&locked);
    assert!(
        matches!(for_the_command, Err(StorageError::NoteTrash { .. })),
        "{for_the_command:?}"
    );
}

#[cfg(target_os = "macos")]
fn chflags(path: &Path, flags: &str) {
    let status = std::process::Command::new("chflags")
        .arg(flags)
        .arg(path)
        .status()
        .expect("run chflags");
    assert!(status.success());
}

/// The trash of Windows and Linux does not say where a file went, so the file
/// is looked for there.
#[cfg(not(target_os = "macos"))]
#[test]
fn the_system_trash_is_searched_for_the_file_it_took() {
    let root = TempDir::new().expect("temp dir");
    let path = root.path().join(format!("jotra-{}.md", std::process::id()));
    std::fs::write(&path, "the text").expect("seed");
    let before = read_identity(&path);

    let trashed = note_ops::move_to_trash(&path, &note_ops::system_trash).expect("trash");
    assert!(!path.exists(), "the note is still at its path");
    assert_eq!(trashed.place, None);

    if trashed.is_in_trash() {
        note_ops::put_back(&trashed, None, None, None).expect("put back");
        assert_eq!(read_identity(&path), before);
        assert!(!trashed.is_in_trash(), "the trash kept a record of it");
    } else {
        // The trash is on another volume, so the file there is a copy.
        let bytes = b"the text".to_vec();
        let metadata = CarriedMetadata::default();
        let kept = KeptCopy {
            bytes: &bytes,
            metadata: &metadata,
        };
        note_ops::put_back(&trashed, Some(kept), None, None).expect("the kept bytes");
    }
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "the text");
}

#[test]
fn a_whole_name_is_taken_as_it_is() {
    for (from, name) in [
        ("util.js", "util.ts"),
        (".env.example", ".env"),
        ("notes.md", "C# notes [draft].md"),
        ("Dockerfile.dev", "Dockerfile"),
    ] {
        let root = TempDir::new().expect("temp dir");
        let from = root.path().join(from);
        std::fs::write(&from, "the text").expect("seed");

        let to = note_ops::prepare_rename_to(&from, name, None, WriteOrigin::Editor, None)
            .and_then(note_ops::PreparedRename::commit)
            .expect("rename");

        assert_eq!(to, root.path().join(name));
        assert_eq!(listed(root.path()), [name]);
    }
}

#[test]
fn a_whole_name_cannot_take_a_file_to_another_folder() {
    let root = TempDir::new().expect("temp dir");
    let folder = root.path().join("folder");
    std::fs::create_dir(&folder).expect("mkdir");
    let from = folder.join("a.txt");
    std::fs::write(&from, "the text").expect("seed");

    for name in ["../a.txt", "sub/a.txt", "/a.txt", "..", ".", "a.txt/"] {
        let error = note_ops::prepare_rename_to(&from, name, None, WriteOrigin::Editor, None)
            .expect_err("a name with a folder in it");
        assert!(
            matches!(error, StorageError::Io(ref error) if error.kind() == std::io::ErrorKind::InvalidInput),
            "{name}: {error:?}"
        );
    }
    let empty = note_ops::prepare_rename_to(&from, "", None, WriteOrigin::Editor, None)
        .expect_err("no name");
    assert!(matches!(empty, StorageError::NoteNameEmpty), "{empty:?}");
    assert_eq!(listed(&folder), ["a.txt"]);
}

#[cfg(unix)]
#[test]
fn a_renamed_link_keeps_the_name_it_was_given() {
    let root = TempDir::new().expect("temp dir");
    std::fs::create_dir(root.path().join("docs")).expect("mkdir");
    std::fs::write(root.path().join("README.md"), "the text").expect("seed");
    let link = root.path().join("docs").join("link.md");
    std::os::unix::fs::symlink(root.path().join("README.md"), &link).expect("link");

    let to = note_ops::prepare_rename_to(&link, "Readme.md", None, WriteOrigin::Editor, None)
        .and_then(note_ops::PreparedRename::commit)
        .expect("rename");

    assert_eq!(to, root.path().join("docs").join("Readme.md"));
    assert_eq!(listed(&root.path().join("docs")), ["Readme.md"]);
}

#[cfg(target_os = "macos")]
#[test]
fn a_renamed_file_is_named_as_its_disk_spells_it() {
    let disk = disk_image::DiskImage::mounted();
    let from = disk.root().join("a.md");
    std::fs::write(&from, "the text").expect("seed");

    let to = note_ops::rename_note(&from, "r\u{e9}sum\u{e9}", None, WriteOrigin::Editor, None)
        .expect("rename");

    assert_eq!(to, disk.root().join("re\u{301}sume\u{301}.md"));
    assert_eq!(to, to.canonicalize().expect("canonical"));
}

#[test]
fn the_rows_of_closed_tabs_follow_a_renamed_file() {
    let root = TempDir::new().expect("temp dir");
    let conn = open_database(&root.path().join("jotra.db")).expect("open db");
    run_migrations(&conn).expect("migrations");
    let store = BufferStore::new(conn, root.path().join("buffers"));
    let [from, to, other] = ["config.ts", "settings.ts", "other.ts"].map(|n| root.path().join(n));
    for (id, path, status) in [
        ("closed", &from, BufferStatus::History),
        ("closed before it", &from, BufferStatus::History),
        ("open", &from, BufferStatus::Active),
        ("of another file", &other, BufferStatus::History),
    ] {
        let opened = BufferManager::new()
            .open_external(path.to_string_lossy().into_owned())
            .expect("a row");
        let row = BufferDocument {
            id: id.to_string(),
            status,
            ..opened
        };
        store.insert(&row).expect("insert");
    }
    let row = |id: &str| store.get(id).expect("a row");
    let before = ["closed", "closed before it"].map(|id| (id, row(id)));

    note_ops::move_closed_rows(&store, &from, &to).expect("move the rows");

    for (id, before) in before {
        let moved = BufferDocument {
            title: "settings.ts".to_string(),
            source_path: to.to_str().map(str::to_string),
            ..before
        };
        assert_eq!(
            format!("{:?}", row(id)),
            format!("{moved:?}"),
            "something else changed on the row"
        );
    }
    assert_eq!(row("open").source_path.as_deref(), from.to_str());
    assert_eq!(row("open").title, "config.ts");
    assert_eq!(
        row("of another file").source_path.as_deref(),
        other.to_str()
    );
}

/// The module's own source, up to its test module.
fn module_source() -> String {
    let source =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/note_ops.rs"))
            .expect("read the module");
    source
        .split_once("\n#[cfg(test)]")
        .map(|(before, _)| before.to_string())
        .unwrap_or(source)
}

/// Records every stamp the store makes, with what the filesystem held at the
/// moment it was made.
#[derive(Default)]
struct Stamps {
    seen: std::cell::RefCell<Vec<(PathBuf, bool)>>,
}

impl Stamps {
    fn hook(&self) -> impl Fn(&Path, &[u8]) + '_ {
        move |path: &Path, _bytes: &[u8]| {
            self.seen
                .borrow_mut()
                .push((path.to_path_buf(), path.exists()));
        }
    }

    fn paths(&self) -> Vec<PathBuf> {
        self.seen
            .borrow()
            .iter()
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Whether the file at `path` was already there when it was stamped.
    fn existed_at(&self, path: &Path) -> bool {
        self.seen
            .borrow()
            .iter()
            .find(|(stamped, _)| stamped == path)
            .map(|(_, existed)| *existed)
            .expect("nothing was stamped for that path")
    }
}

#[test]
fn every_write_is_stamped_before_it_happens() {
    // The watcher reads an unstamped write of Jotra's own as somebody else's
    // edit. The proof that the stamp comes first is that the file it names is
    // not there yet at the moment it is made.
    let root = TempDir::new().expect("temp dir");
    let stamps = Stamps::default();
    let hook = stamps.hook();

    let created = note_ops::create_note(
        root.path(),
        "2026-08-29",
        "md",
        WriteOrigin::Editor,
        Some(&hook),
        None,
    )
    .expect("create");
    assert_eq!(stamps.paths(), vec![created.clone()]);
    assert!(
        !stamps.existed_at(&created),
        "the note was written before it was stamped"
    );

    let copied = note_ops::save_copy(
        root.path(),
        "report",
        "md",
        "the text",
        WriteOrigin::Editor,
        Some(&hook),
        None,
    )
    .expect("copy");
    assert!(
        !stamps.existed_at(&copied),
        "the copy was written before it was stamped"
    );
    assert_eq!(stamps.paths(), vec![created.clone(), copied]);
}

#[test]
fn a_rename_stamps_both_the_name_it_leaves_and_the_one_it_takes() {
    // One rename reaches the watcher as a delete of the old name plus a create
    // of the new one. An unstamped pair reads as somebody else removing a note
    // and somebody else adding one.
    let root = TempDir::new().expect("temp dir");
    let from = root.path().join("2026-08-29.md");
    std::fs::write(&from, "the text").expect("seed");
    let stamps = Stamps::default();
    let hook = stamps.hook();

    let to = note_ops::rename_note(
        &from,
        "Grocery list",
        Some(recorded(&from)),
        WriteOrigin::Editor,
        Some(&hook),
    )
    .expect("rename");

    assert_eq!(stamps.paths(), vec![from.clone(), to.clone()]);
    assert!(
        stamps.existed_at(&from),
        "the old name was already gone when it was stamped"
    );
    assert!(
        !stamps.existed_at(&to),
        "the new name was already there when it was stamped"
    );
    assert!(to.exists());
    assert!(!from.exists());
}

#[test]
fn save_copy_writes_into_the_notes_folder_and_leaves_the_original_untouched() {
    let root = TempDir::new().expect("temp dir");
    let elsewhere = TempDir::new().expect("temp dir");
    let original = elsewhere.path().join("report.md");
    std::fs::write(&original, "the text").expect("seed");

    let copy = note_ops::save_copy(
        root.path(),
        "report",
        "md",
        "the text",
        WriteOrigin::Editor,
        None,
        None,
    )
    .expect("copy");

    assert_eq!(copy, root.path().join("report.md"));
    assert_eq!(std::fs::read_to_string(&copy).expect("read"), "the text");
    assert!(original.exists(), "the file the copy came from is gone");
    assert_eq!(
        std::fs::read_to_string(&original).expect("read"),
        "the text"
    );
}

#[test]
fn the_extension_the_caller_names_is_the_one_the_file_carries() {
    let root = tempfile::tempdir().expect("tempdir");

    let text = note_ops::create_note(root.path(), MINTED, "txt", WriteOrigin::Editor, None, None)
        .expect("create");
    let markdown =
        note_ops::create_note(root.path(), MINTED, "md", WriteOrigin::Editor, None, None)
            .expect("create");

    assert_eq!(text, root.path().join("jotra-260921-0748.txt"));
    assert_eq!(markdown, root.path().join("jotra-260921-0748.md"));
}

#[test]
fn a_second_unnamed_file_dedupes_within_its_own_format() {
    let root = tempfile::tempdir().expect("tempdir");

    let first = note_ops::create_note(root.path(), MINTED, "txt", WriteOrigin::Editor, None, None)
        .expect("create");
    let second = note_ops::create_note(root.path(), MINTED, "txt", WriteOrigin::Editor, None, None)
        .expect("create");

    assert_eq!(first, root.path().join("jotra-260921-0748.txt"));
    assert_eq!(second, root.path().join("jotra-260921-0748-2.txt"));
    assert!(first.exists(), "the first file was written over");
}

#[test]
fn a_rename_keeps_the_extension_the_file_already_had() {
    let root = tempfile::tempdir().expect("tempdir");
    let from = root.path().join("a.txt");
    std::fs::write(&from, "the text").expect("a plain-text file");

    let to =
        note_ops::rename_note(&from, "Groceries", None, WriteOrigin::Editor, None).expect("rename");

    assert_eq!(to, root.path().join("Groceries.txt"));
    assert_eq!(std::fs::read_to_string(&to).expect("read"), "the text");
}

#[test]
fn a_rename_that_spells_a_format_changes_the_file_to_it() {
    // The operator's case: `Untitled 9.txt` typed over as `Untitled 9.md` is a
    // Markdown file, not `Untitled 9.md.txt`.
    let root = tempfile::tempdir().expect("tempdir");
    let from = root.path().join("Untitled 9.txt");
    std::fs::write(&from, "the text").expect("a plain-text file");

    let to = note_ops::rename_note(&from, "Untitled 9.md", None, WriteOrigin::Editor, None)
        .expect("rename");

    assert_eq!(to, root.path().join("Untitled 9.md"));
    assert!(!from.exists(), "the old name is still there");
    assert_eq!(std::fs::read_to_string(&to).expect("read"), "the text");
}

#[test]
fn a_rename_to_an_extension_jotra_does_not_mint_keeps_the_file_s_own() {
    // `.rtf` spells no format Jotra mints, so the whole name is the stem and
    // the file stays plain text.
    let root = tempfile::tempdir().expect("tempdir");
    let from = root.path().join("a.txt");
    std::fs::write(&from, "the text").expect("a plain-text file");

    let to =
        note_ops::rename_note(&from, "b.rtf", None, WriteOrigin::Editor, None).expect("rename");

    assert_eq!(to, root.path().join("b.rtf.txt"));
    assert_eq!(std::fs::read_to_string(&to).expect("read"), "the text");
}

#[test]
fn a_rename_of_a_file_with_no_extension_leaves_it_with_none() {
    let root = tempfile::tempdir().expect("tempdir");
    let from = root.path().join("LICENSE");
    std::fs::write(&from, "the text").expect("a file with no extension");

    let to =
        note_ops::rename_note(&from, "COPYING", None, WriteOrigin::Editor, None).expect("rename");

    assert_eq!(to, root.path().join("COPYING"));
    assert_eq!(std::fs::read_to_string(&to).expect("read"), "the text");
}

/// The names `dir` holds, as the filesystem spells them.
fn listed(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

#[test]
fn a_case_only_rename_reaches_the_disk() {
    let root = TempDir::new().expect("temp dir");
    let from = root.path().join("Notes.md");
    std::fs::write(&from, "the text").expect("seed");

    let to =
        note_ops::rename_note(&from, "notes", None, WriteOrigin::Editor, None).expect("rename");

    assert_eq!(to, root.path().join("notes.md"));
    assert_eq!(listed(root.path()), vec!["notes.md".to_string()]);
    assert_eq!(std::fs::read_to_string(&to).expect("read"), "the text");
}

#[test]
fn a_normalisation_only_rename_reaches_the_disk() {
    let root = TempDir::new().expect("temp dir");
    let from = root.path().join("Cafe\u{301}.md");
    std::fs::write(&from, "the text").expect("seed");

    let to =
        note_ops::rename_note(&from, "Caf\u{e9}", None, WriteOrigin::Editor, None).expect("rename");

    assert_eq!(to, root.path().join("Caf\u{e9}.md"));
    assert_eq!(listed(root.path()), vec!["Caf\u{e9}.md".to_string()]);
}

/// A Mac reads each of these pairs as one name, and other disks as two.
#[test]
fn a_rename_to_a_name_the_disk_reads_as_the_files_own_reaches_it() {
    for (name, typed) in [
        ("Stra\u{df}e.md", "Strasse"),
        ("Strasse.md", "Stra\u{df}e"),
        ("\u{fb01}rst.md", "first"),
    ] {
        let root = TempDir::new().expect("temp dir");
        let from = root.path().join(name);
        std::fs::write(&from, "the text").expect("seed");

        let to = note_ops::rename_note(&from, typed, None, WriteOrigin::Editor, None)
            .unwrap_or_else(|error| panic!("{name} to {typed}: {error}"));

        assert_eq!(to, root.path().join(format!("{typed}.md")));
        assert_eq!(listed(root.path()), vec![format!("{typed}.md")]);
        assert_eq!(std::fs::read_to_string(&to).expect("read"), "the text");
    }
}

/// Two links to one file lead to the same place, and each is a name of its own.
#[cfg(unix)]
#[test]
fn a_link_is_not_renamed_over_another_to_the_same_file() {
    let root = TempDir::new().expect("temp dir");
    let (file, first) = (root.path().join("File.md"), root.path().join("First.md"));
    std::fs::write(&file, "the text").expect("seed");
    for link in [&first, &root.path().join("Second.md")] {
        std::os::unix::fs::symlink(&file, link).expect("link");
    }

    let error = note_ops::rename_note(&first, "Second", None, WriteOrigin::Editor, None)
        .expect_err("the rename should stop");

    assert!(
        matches!(error, StorageError::NoteNameTaken { ref name, .. } if name == "Second.md"),
        "expected a taken name, got {error:?}"
    );
    assert_eq!(listed(root.path()), ["File.md", "First.md", "Second.md"]);
}

/// Only a disk that tells case apart can hold both.
#[test]
fn a_second_link_named_in_another_case_is_a_taken_name() {
    let root = TempDir::new().expect("temp dir");
    let from = root.path().join("First.md");
    std::fs::write(&from, "the text").expect("seed");
    if std::fs::hard_link(&from, root.path().join("first.md")).is_err() {
        return;
    }

    let error = note_ops::rename_note(&from, "first", None, WriteOrigin::Editor, None)
        .expect_err("the rename should stop");

    assert!(
        matches!(error, StorageError::NoteNameTaken { ref name, .. } if name == "first.md"),
        "expected a taken name, got {error:?}"
    );
}

#[test]
fn a_second_link_to_the_same_file_is_a_taken_name() {
    let root = TempDir::new().expect("temp dir");
    let from = root.path().join("First.md");
    std::fs::write(&from, "the text").expect("seed");
    std::fs::hard_link(&from, root.path().join("Second.md")).expect("link");

    let error = note_ops::rename_note(&from, "Second", None, WriteOrigin::Editor, None)
        .expect_err("the rename should stop");

    assert!(
        matches!(error, StorageError::NoteNameTaken { ref name, .. } if name == "Second.md"),
        "expected a taken name, got {error:?}"
    );
    assert_eq!(
        listed(root.path()),
        vec!["First.md".to_string(), "Second.md".to_string()]
    );
}

#[test]
fn the_move_itself_refuses_a_file_already_at_the_new_name() {
    let root = TempDir::new().expect("temp dir");
    let from = root.path().join("Draft.md");
    let to = root.path().join("Final.md");
    std::fs::write(&from, "mine").expect("seed");
    std::fs::write(&to, "somebody else's").expect("seed");

    let error = note_ops::rename_file(&from, &to).expect_err("the move should stop");

    assert!(
        matches!(error, StorageError::NoteNameTaken { ref name, .. } if name == "Final.md"),
        "expected a taken name, got {error:?}"
    );
    assert_eq!(std::fs::read_to_string(&from).expect("read"), "mine");
    assert_eq!(
        std::fs::read_to_string(&to).expect("read"),
        "somebody else's"
    );
}

#[test]
fn a_markdown_note_is_renamed_without_link_syntax_in_its_name() {
    let root = TempDir::new().expect("temp dir");
    let old = root.path().join("Old.md");
    std::fs::write(&old, "").expect("seed");
    let draft = root.path().join("Draft.md");
    std::fs::write(&draft, "").expect("seed");

    let renamed =
        note_ops::rename_note(&old, "C# notes", None, WriteOrigin::Editor, None).expect("rename");
    let bracketed = note_ops::rename_note(&draft, "Q3 [draft] ^1", None, WriteOrigin::Editor, None)
        .expect("rename");

    assert_eq!(renamed, root.path().join("C notes.md"));
    assert_eq!(bracketed, root.path().join("Q3 draft 1.md"));
}

#[test]
fn a_text_file_keeps_the_characters_no_link_reads() {
    let root = TempDir::new().expect("temp dir");
    let old = root.path().join("Old.txt");
    std::fs::write(&old, "").expect("seed");

    let renamed =
        note_ops::rename_note(&old, "C# notes", None, WriteOrigin::Editor, None).expect("rename");

    assert_eq!(renamed, root.path().join("C# notes.txt"));
}

#[test]
fn a_text_file_renamed_into_markdown_takes_the_markdown_name() {
    let root = TempDir::new().expect("temp dir");
    let old = root.path().join("Old.txt");
    std::fs::write(&old, "").expect("seed");

    let renamed = note_ops::rename_note(&old, "C# notes.md", None, WriteOrigin::Editor, None)
        .expect("rename");

    assert_eq!(renamed, root.path().join("C notes.md"));
}

#[test]
fn a_new_note_is_minted_under_the_one_name_policy() {
    let root = TempDir::new().expect("temp dir");

    let markdown = note_ops::create_note(
        root.path(),
        "C# notes",
        "md",
        WriteOrigin::Editor,
        None,
        None,
    )
    .expect("create");
    let text = note_ops::create_note(
        root.path(),
        "C# notes",
        "txt",
        WriteOrigin::Editor,
        None,
        None,
    )
    .expect("create");
    let nothing =
        note_ops::create_note(root.path(), "# ^ []", "md", WriteOrigin::Editor, None, None);

    assert_eq!(markdown, root.path().join("C notes.md"));
    assert_eq!(text, root.path().join("C# notes.txt"));
    assert!(
        matches!(nothing, Err(StorageError::NoteNameEmpty)),
        "expected an empty name, got {nothing:?}"
    );
}
