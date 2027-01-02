//! The working folder of the process while the notes folder moves. It belongs
//! to every thread of the process, so this file holds one test.

#[path = "support/app_state.rs"]
mod app_state;

use app_state::AppStateBuilder;
use std::path::{Path, PathBuf};

use jotra_tauri_lib::commands::notes::move_notes_folder_to;
use jotra_tauri_lib::security::canonicalize_root;
use tempfile::TempDir;

fn working_folder() -> PathBuf {
    canonicalize_root(&std::env::current_dir().expect("a working folder")).expect("canonical")
}

fn work_in(folder: &Path) {
    std::env::set_current_dir(folder).expect("the folder is there");
}

/// Windows moves no folder a process works in.
#[test]
fn a_move_takes_no_folder_jotra_works_in() {
    let dir = TempDir::new().expect("temp");
    let state = AppStateBuilder::new(&dir.path().join("data"))
        .notes_dir(dir.path().join("Jotra"))
        .build();
    let elsewhere = canonicalize_root(dir.path()).expect("canonical");

    work_in(&elsewhere);
    move_notes_folder_to(&state, &dir.path().join("Moved")).expect("move");
    let after_working_elsewhere = working_folder();

    let inside = state.notes_root().join("Work");
    std::fs::create_dir(&inside).expect("folder");
    work_in(&inside);
    move_notes_folder_to(&state, &dir.path().join("Moved again")).expect("move");
    let after_working_inside = working_folder();

    work_in(&std::env::temp_dir());
    assert_eq!(after_working_elsewhere, elsewhere);
    assert_eq!(
        after_working_inside,
        canonicalize_root(&state.jotra_dir).expect("canonical")
    );
}
