//! Removing files from Recent. Their rows are deleted only while they are closed:
//! a tab opened again is saved through its row, whatever the window knew when it
//! asked for the row to go.

#[path = "support/app_state.rs"]
mod app_state;

use std::path::{Path, PathBuf};
use std::sync::Barrier;
use std::time::Duration;

use app_state::AppStateBuilder;
use jotra_core::buffer::document::BufferStatus;
use jotra_tauri_lib::commands::buffer::{
    close_buffer_inner, delete_closed_buffers_inner, save_buffer_content_inner,
};
use jotra_tauri_lib::commands::file::open_file_from_path;
use jotra_tauri_lib::commands::history::restore_buffer_inner;
use jotra_tauri_lib::security::canonicalize_for_authorization;
use jotra_tauri_lib::state::AppState;
use tempfile::TempDir;

fn launch(dir: &TempDir) -> AppState {
    AppStateBuilder::new(dir.path()).build()
}

/// Writes `name` in the notes folder and opens it.
fn note(state: &AppState, name: &str) -> (String, PathBuf) {
    let file = state.notes_root().join(name);
    std::fs::write(&file, "as it was\n").unwrap();
    (open(state, &file), file)
}

fn open(state: &AppState, file: &Path) -> String {
    let canonical = canonicalize_for_authorization(file).expect("the file is there");
    open_file_from_path(state, &canonical)
        .expect("open")
        .doc
        .expect("a row")
        .id
}

fn rows(state: &AppState, status: BufferStatus) -> Vec<String> {
    let store = state.store.lock().unwrap();
    let rows = store.list_by_status(status).unwrap();
    rows.into_iter().map(|doc| doc.id).collect()
}

#[test]
fn a_file_open_again_keeps_its_row_and_its_saves() {
    let dir = TempDir::new().unwrap();
    let state = launch(&dir);
    let (gone, _) = note(&state, "gone.txt");
    let (back, file) = note(&state, "back.txt");
    for id in [&gone, &back] {
        close_buffer_inner(&state, id).expect("close");
    }
    restore_buffer_inner(&state, &back).expect("reopen");

    let deleted = delete_closed_buffers_inner(&state, &[gone.clone(), back.clone()]);

    assert_eq!(deleted, Ok(vec![gone]));
    assert_eq!(rows(&state, BufferStatus::History), Vec::<String>::new());
    assert_eq!(
        rows(&state, BufferStatus::Active),
        std::slice::from_ref(&back)
    );
    save_buffer_content_inner(&state, &back, "typed since\n").expect("the tab still saves");
    assert_eq!(std::fs::read_to_string(file).unwrap(), "typed since\n");
}

#[test]
fn only_the_closed_files_that_are_named_go() {
    let dir = TempDir::new().unwrap();
    let state = launch(&dir);
    let (named, file) = note(&state, "named.txt");
    let (other, _) = note(&state, "other.txt");
    for id in [&named, &other] {
        close_buffer_inner(&state, id).expect("close");
    }

    let ids = [named.clone(), "no row has this id".to_string()];
    assert_eq!(delete_closed_buffers_inner(&state, &ids), Ok(vec![named]));

    assert_eq!(rows(&state, BufferStatus::History), [other]);
    assert!(file.exists(), "the file stays where it is");
    assert_eq!(delete_closed_buffers_inner(&state, &ids), Ok(Vec::new()));
}

#[test]
fn the_files_that_go_may_be_written_no_longer() {
    let dir = TempDir::new().unwrap();
    let state = launch(&dir);
    let outside = |name: &str| {
        let file = dir.path().join(name);
        std::fs::write(&file, "outside the notes folder\n").unwrap();
        let path = canonicalize_for_authorization(&file).unwrap();
        state.authorized_paths.record_for_open(path.clone());
        (open(&state, &file), path)
    };
    let (gone, gone_path) = outside("gone.txt");
    let (still_open, open_path) = outside("open.txt");
    close_buffer_inner(&state, &gone).expect("close");
    state.authorized_paths.bless_source_path(&gone_path);

    delete_closed_buffers_inner(&state, &[gone, still_open]).expect("delete");

    assert!(!state.authorized_paths.is_blessed_source(&gone_path));
    assert!(state.authorized_paths.is_blessed_source(&open_path));
}

/// A folder moved with a link left in its place: the closed row has the old path
/// of a file that a tab shows under the new one.
#[cfg(unix)]
#[test]
fn a_tab_still_saves_when_a_removed_row_named_its_file_by_another_path() {
    let dir = TempDir::new().unwrap();
    let state = launch(&dir);
    let open_outside = |file: &Path| {
        let path = canonicalize_for_authorization(file).unwrap();
        state.authorized_paths.record_for_open(path);
        open(&state, file)
    };
    let (before, now) = (dir.path().join("before"), dir.path().join("now"));
    std::fs::create_dir(&before).unwrap();
    std::fs::write(before.join("notes.txt"), "as it was\n").unwrap();
    let closed = open_outside(&before.join("notes.txt"));
    close_buffer_inner(&state, &closed).expect("close");
    std::fs::rename(&before, &now).unwrap();
    std::os::unix::fs::symlink(&now, &before).unwrap();
    let tab = open_outside(&now.join("notes.txt"));
    assert_ne!(tab, closed);

    delete_closed_buffers_inner(&state, &[closed]).expect("delete");

    save_buffer_content_inner(&state, &tab, "typed since\n").expect("the tab still saves");
}

#[test]
fn a_file_opened_as_its_row_goes_always_has_a_row() {
    let dir = TempDir::new().unwrap();
    let state = launch(&dir);
    let (mut id, file) = note(&state, "notes.txt");
    // The delete begins a little later each time, from before the open to after it.
    for round in 0..60 {
        close_buffer_inner(&state, &id).expect("close");
        let start = Barrier::new(2);
        let opened = std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                std::thread::sleep(Duration::from_micros(round * 50));
                delete_closed_buffers_inner(&state, std::slice::from_ref(&id)).expect("delete");
            });
            start.wait();
            open(&state, &file)
        });
        assert_eq!(
            rows(&state, BufferStatus::Active),
            std::slice::from_ref(&opened)
        );
        id = opened;
    }
}
