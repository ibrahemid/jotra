//! A file renamed only in the spelling of its name while Jotra was closed.
//!
//! A disk that ignores case still finds the file under the name on its row, so
//! the tab comes back looking right. Opening the file asks for the name on
//! disk, and the row has to have taken that name by then, or the file opens in
//! a second tab.

#[path = "support/app_state.rs"]
mod app_state;

use std::path::{Path, PathBuf};

use app_state::AppStateBuilder;
use jotra_core::buffer::document::{BufferDocument, BufferStatus};
use jotra_tauri_lib::commands::buffer::{close_buffer_inner, list_active_buffers_inner};
use jotra_tauri_lib::commands::file::open_file_from_path;
use jotra_tauri_lib::commands::history::restore_buffer_inner;
use jotra_tauri_lib::security::canonicalize_for_authorization;
use jotra_tauri_lib::state::AppState;
use tempfile::TempDir;

fn launch(dir: &TempDir) -> AppState {
    AppStateBuilder::new(dir.path()).build()
}

/// Opens `file` as the webview does, by the name the disk has for it.
fn open(state: &AppState, file: &Path) -> BufferDocument {
    let canonical = canonicalize_for_authorization(file).expect("the file is there");
    open_file_from_path(state, &canonical)
        .expect("open")
        .doc
        .expect("a row")
}

fn open_rows(state: &AppState) -> Vec<(String, String)> {
    let store = state.store.lock().unwrap();
    store
        .list_by_status(BufferStatus::Active)
        .unwrap()
        .into_iter()
        .map(|doc| (doc.id, doc.source_path.unwrap_or_default()))
        .collect()
}

/// Whether the disk under `folder` keeps two names that differ only in case as
/// one file.
fn ignores_case(folder: &Path) -> bool {
    let probe = folder.join("case-probe");
    std::fs::write(&probe, b"").unwrap();
    let ignores = folder.join("CASE-PROBE").exists();
    std::fs::remove_file(&probe).unwrap();
    ignores
}

/// A tab left open on `notes.txt`, and the folder the file is in.
fn left_open(dir: &TempDir) -> (PathBuf, String) {
    let state = launch(dir);
    let folder = state.notes_root();
    std::fs::write(folder.join("notes.txt"), "some notes\n").unwrap();
    let id = open(&state, &folder.join("notes.txt")).id;
    (folder, id)
}

#[test]
fn a_file_renamed_in_case_while_jotra_was_closed_opens_in_the_tab_it_had() {
    let dir = TempDir::new().unwrap();
    let (folder, id) = left_open(&dir);
    if !ignores_case(&folder) {
        return;
    }
    std::fs::rename(folder.join("notes.txt"), folder.join("Notes.txt")).unwrap();

    let state = launch(&dir);
    let restored = list_active_buffers_inner(&state).expect("the tabs");

    let on_disk = folder.join("Notes.txt").to_string_lossy().into_owned();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].id, id);
    assert_eq!(restored[0].source_path.as_deref(), Some(on_disk.as_str()));
    assert_eq!(restored[0].title, "Notes.txt");

    assert_eq!(open(&state, &folder.join("Notes.txt")).id, id);
    assert_eq!(open_rows(&state), [(id, on_disk)]);
}

#[test]
fn a_folder_renamed_in_case_while_jotra_was_closed_keeps_its_tabs() {
    let dir = TempDir::new().unwrap();
    let state = launch(&dir);
    let folder = state.notes_root();
    if !ignores_case(&folder) {
        return;
    }
    std::fs::create_dir(folder.join("work")).unwrap();
    std::fs::write(folder.join("work").join("plan.txt"), "a plan\n").unwrap();
    let id = open(&state, &folder.join("work").join("plan.txt")).id;
    drop(state);
    std::fs::rename(folder.join("work"), folder.join("Work")).unwrap();

    let state = launch(&dir);
    list_active_buffers_inner(&state).expect("the tabs");

    assert_eq!(open(&state, &folder.join("Work").join("plan.txt")).id, id);
    assert_eq!(open_rows(&state).len(), 1);
}

// An accented letter has two forms, and a disk can take both for one name.
#[test]
fn a_tab_whose_file_has_its_accents_in_the_other_form_now_is_the_one_it_opens_in() {
    let dir = TempDir::new().unwrap();
    let state = launch(&dir);
    let folder = state.notes_root();
    let (one_letter, letter_and_mark) = ("caf\u{e9}.txt", "cafe\u{301}.txt");
    std::fs::write(folder.join(one_letter), "a list\n").unwrap();
    if !folder.join(letter_and_mark).exists() {
        return;
    }
    let id = open(&state, &folder.join(one_letter)).id;
    drop(state);
    std::fs::rename(folder.join(one_letter), folder.join(letter_and_mark)).unwrap();

    let state = launch(&dir);
    list_active_buffers_inner(&state).expect("the tabs");

    assert_eq!(open(&state, &folder.join(letter_and_mark)).id, id);
    assert_eq!(open_rows(&state).len(), 1);
}

#[test]
fn a_tab_whose_file_kept_its_name_keeps_its_path_and_its_title() {
    let dir = TempDir::new().unwrap();
    let (folder, id) = left_open(&dir);
    let state = launch(&dir);

    let restored = list_active_buffers_inner(&state).expect("the tabs");

    let path = folder.join("notes.txt").to_string_lossy().into_owned();
    assert_eq!(restored[0].title, "notes.txt");
    assert_eq!(open_rows(&state), [(id, path)]);
}

// A name that leads somewhere else is a link, not a rename: the tab stays on
// the path the person opened.
#[cfg(unix)]
#[test]
fn a_tab_whose_file_became_a_link_keeps_the_path_it_was_opened_by() {
    let dir = TempDir::new().unwrap();
    let (folder, id) = left_open(&dir);
    std::fs::rename(folder.join("notes.txt"), folder.join("archive.txt")).unwrap();
    std::os::unix::fs::symlink(folder.join("archive.txt"), folder.join("notes.txt")).unwrap();

    let state = launch(&dir);
    let restored = list_active_buffers_inner(&state).expect("the tabs");

    let path = folder.join("notes.txt").to_string_lossy().into_owned();
    assert_eq!(restored[0].source_path.as_deref(), Some(path.as_str()));
    assert_eq!(restored[0].title, "notes.txt");
    assert_eq!(open_rows(&state), [(id, path)]);
}

// Two tabs on one file are left from a version that opened the second one. The
// row that has the disk's spelling keeps it, and no two rows hold one path.
#[test]
fn a_tab_whose_new_name_another_tab_holds_is_left_as_it_was() {
    let dir = TempDir::new().unwrap();
    let (folder, id) = left_open(&dir);
    if !ignores_case(&folder) {
        return;
    }
    std::fs::rename(folder.join("notes.txt"), folder.join("Notes.txt")).unwrap();
    let state = launch(&dir);
    let second = open(&state, &folder.join("Notes.txt")).id;
    assert_ne!(second, id);
    drop(state);

    let state = launch(&dir);
    list_active_buffers_inner(&state).expect("the tabs");

    let path = |name: &str| folder.join(name).to_string_lossy().into_owned();
    assert_eq!(
        open_rows(&state),
        [(id, path("notes.txt")), (second.clone(), path("Notes.txt"))]
    );
    assert_eq!(open(&state, &folder.join("Notes.txt")).id, second);
}

#[test]
fn a_closed_tab_whose_file_was_renamed_in_case_comes_back_under_the_name_on_disk() {
    let dir = TempDir::new().unwrap();
    let (folder, id) = left_open(&dir);
    if !ignores_case(&folder) {
        return;
    }
    let state = launch(&dir);
    close_buffer_inner(&state, &id).expect("close");
    std::fs::rename(folder.join("notes.txt"), folder.join("Notes.txt")).unwrap();

    let reopened = restore_buffer_inner(&state, &id).expect("reopen");

    let on_disk = folder.join("Notes.txt").to_string_lossy().into_owned();
    let doc = reopened.doc.expect("a row");
    assert_eq!(doc.source_path.as_deref(), Some(on_disk.as_str()));
    assert_eq!(doc.title, "Notes.txt");
    assert_eq!(open(&state, &folder.join("Notes.txt")).id, id);
    assert_eq!(open_rows(&state), [(id, on_disk)]);
}

#[test]
fn a_closed_tab_whose_file_is_open_under_its_new_case_gives_way_to_that_tab() {
    let dir = TempDir::new().unwrap();
    let (folder, closed) = left_open(&dir);
    if !ignores_case(&folder) {
        return;
    }
    let state = launch(&dir);
    close_buffer_inner(&state, &closed).expect("close");
    std::fs::rename(folder.join("notes.txt"), folder.join("Notes.txt")).unwrap();
    let front = open(&state, &folder.join("Notes.txt")).id;

    let reopened = restore_buffer_inner(&state, &closed).expect("reopen");

    assert_eq!(reopened.doc.expect("a row").id, front);
    assert_eq!(open_rows(&state).len(), 1);
}
