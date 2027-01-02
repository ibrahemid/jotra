//! The notes folder as the sidebar's tree lists it: `workspace_store::list_notes_dir`.
//!
//! The tree a tag filters is this listing, and the files a tag names come from
//! the notes index. A file the index holds and the tree hides would match the
//! tag and show nowhere, so what is tested here is that the two agree: the
//! listing hides what the index's walk skips, and nothing else.

use std::path::{Path, PathBuf};

use jotra_core::config::FileExtension;
use jotra_core::notes::host::{Capability, NoteHost};
use jotra_storage::note_host::NoteHostImpl;
use jotra_storage::notes_index::{self, NotesIndexStore};
use jotra_storage::workspace_store;
use tempfile::TempDir;

/// A notes folder holding `files`, and an index over it, walked once.
fn walked(files: &[&str]) -> (TempDir, PathBuf, NotesIndexStore) {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("jotra.db");
    let conn = jotra_storage::database::connection::open_database(&db_path).expect("open_database");
    jotra_storage::database::migrations::run_migrations(&conn).expect("migrations");
    drop(conn);

    let root = dir.path().join("Jotra");
    std::fs::create_dir_all(&root).expect("notes folder");
    let root = root.canonicalize().expect("canonical notes folder");
    for relative in files {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        std::fs::write(&path, "# Text\n\n#plan\n").expect("write");
    }

    let index = NotesIndexStore::open(&db_path).expect("index");
    index.reconcile(&root, &|| false, &|_| false).expect("walk");
    (dir, root, index)
}

/// Every file the tree shows, opening each folder it lists, in index spelling.
fn every_listed_file(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in workspace_store::list_notes_dir(root, &folder)
            .expect("listing")
            .entries
        {
            if entry.is_dir {
                folders.push(PathBuf::from(entry.path));
            } else {
                files.push(notes_index::index_key(Path::new(&entry.path)));
            }
        }
    }
    files.sort();
    files
}

#[test]
fn the_tree_shows_every_file_the_index_holds_and_none_it_skips() {
    let (_dir, root, index) = walked(&[
        "Plan.md",
        "Projects/Launch.md",
        "Projects/.obsidian/cache.md",
        "build/Plan.md",
        "vendor/Acme.md",
        ".obsidian/workspace.md",
        ".git/notes.md",
        ".DS_Store",
        ".jotra-tmp-a1b2c3",
        "Report.md.crdownload",
    ]);

    let mut held = index.note_paths().expect("index rows");
    held.sort();
    assert!(
        held.contains(&notes_index::index_key(
            &root.join("Projects").join("Launch.md")
        )),
        "the walk reads folders: {held:?}"
    );

    assert_eq!(
        every_listed_file(&root),
        held,
        "the tree hides what the index skips by name, and nothing else"
    );
}

/// On a disk with no room for a file's attributes a Mac writes them to
/// `._Plan.md` beside `Plan.md`. The tree, the index and a connected program
/// all leave that file out, and none of them leaves out a name that only starts
/// with a dot or an underscore.
#[test]
fn the_file_a_mac_writes_beside_a_note_on_exfat_is_listed_nowhere() {
    let (_dir, root, index) = walked(&[
        ".hidden.md",
        "._Plan.md",
        "Plan.md",
        "Projects/._Launch.md",
        "Projects/Launch.md",
        "_draft.md",
    ]);
    let mut kept: Vec<String> = [".hidden.md", "Plan.md", "Projects/Launch.md", "_draft.md"]
        .iter()
        .map(|file| notes_index::index_key(&root.join(file)))
        .collect();
    kept.sort();

    assert_eq!(every_listed_file(&root), kept, "the tree");
    assert_eq!(index.note_paths().expect("index rows"), kept, "the index");

    let program = NoteHostImpl::open(
        &root,
        None,
        [Capability::ListNotes].into_iter().collect(),
        FileExtension::Md,
    )
    .expect("open the folder for a program");
    let named: Vec<String> = program
        .list_notes(None, None, 10)
        .expect("list")
        .into_iter()
        .map(|note| note.name)
        .collect();
    assert_eq!(named, [".hidden", "Plan", "Launch", "_draft"]);
}

#[test]
fn a_name_the_index_reads_stays_in_the_tree() {
    let (_dir, root, _index) = walked(&["a.md", "Plan.md", "notes.txt", "README", "photo.png"]);
    std::fs::create_dir(root.join("Projects")).expect("folder");

    let names: Vec<String> = workspace_store::list_notes_dir(&root, &root)
        .expect("listing")
        .entries
        .into_iter()
        .map(|entry| entry.name)
        .collect();

    assert_eq!(
        names,
        vec![
            "Projects",
            "a.md",
            "notes.txt",
            "photo.png",
            "Plan.md",
            "README"
        ]
    );
}

#[test]
fn a_folder_outside_the_notes_folder_is_refused() {
    let (dir, root, _index) = walked(&["Plan.md"]);
    let outside = dir.path().join("elsewhere");
    std::fs::create_dir_all(&outside).expect("folder");
    std::fs::write(outside.join("Secret.md"), "# Secret\n").expect("write");

    assert!(workspace_store::list_notes_dir(&root, &outside).is_err());
    assert!(workspace_store::list_notes_dir(&root, &root.join("..")).is_err());
}
