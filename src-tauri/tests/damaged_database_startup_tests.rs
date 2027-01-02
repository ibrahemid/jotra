//! A launch that finds its databases damaged sets them aside and goes on with
//! new ones. `AppState::initialize` reads the environment, so one test fills
//! this binary.

use std::path::{Path, PathBuf};

use jotra_core::recovery::{DatabaseContents, ReplacedDatabase};
use jotra_tauri_lib::commands::buffer::{record_unsaved_notes_inner, UnsavedNote};
use jotra_tauri_lib::commands::file::open_file_from_path;
use jotra_tauri_lib::commands::recovery::{recovered_notes_inner, replaced_databases_inner};
use jotra_tauri_lib::security::canonicalize_for_authorization;
use jotra_tauri_lib::state::AppState;
use tempfile::TempDir;

/// The files in `folder` set aside as damaged, by name.
fn set_aside_in(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .expect("list")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("(damaged ") && name.ends_with(").db"))
        .collect();
    names.sort();
    names
}

fn cut_a_page_off(path: &Path) {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open");
    let len = file.metadata().expect("size").len();
    file.set_len(len - 4096).expect("cut");
}

#[test]
fn a_launch_over_damaged_databases_starts_and_brings_the_unsaved_text_back() {
    let data = TempDir::new().expect("data folder");
    let notes = TempDir::new().expect("notes folder");
    std::env::set_var("JOTRA_DATA_DIR", data.path());
    std::env::set_var("JOTRA_NOTES_DIR", notes.path());

    let session = AppState::initialize().expect("the first launch");
    assert!(replaced_databases_inner(&session).is_empty());
    let note = session.notes_root().join("Shared.md");
    std::fs::write(&note, "on disk\n").expect("write the note");
    let canonical = canonicalize_for_authorization(&note).expect("canonical");
    session.authorized_paths.record_for_open(canonical.clone());
    let opened = open_file_from_path(&session, &canonical).expect("open");
    let id = opened.doc.expect("a tab").id;
    record_unsaved_notes_inner(
        &session,
        vec![UnsavedNote {
            id,
            content: "typed\n".to_string(),
        }],
    )
    .expect("kept");
    drop(session);

    cut_a_page_off(&data.path().join("jotra.db"));
    std::fs::write(data.path().join("history.db"), "no database at all").expect("damage");

    let started = AppState::initialize();
    std::env::remove_var("JOTRA_DATA_DIR");
    std::env::remove_var("JOTRA_NOTES_DIR");
    let started = started.expect("the launch over damaged databases");

    let aside = set_aside_in(data.path());
    assert_eq!(aside.len(), 2, "{aside:?}");
    assert!(aside[0].starts_with("history (damaged "), "{aside:?}");
    assert!(aside[1].starts_with("jotra (damaged "), "{aside:?}");
    let told = |held: DatabaseContents, kept_as: &String| ReplacedDatabase {
        held,
        kept_as: kept_as.clone(),
    };
    assert_eq!(
        replaced_databases_inner(&started),
        vec![
            told(DatabaseContents::Files, &aside[1]),
            told(DatabaseContents::Versions, &aside[0]),
        ],
        "the window names the files that were set aside"
    );
    assert!(replaced_databases_inner(&started).is_empty(), "told once");

    let copies: Vec<PathBuf> = recovered_notes_inner(&started)
        .iter()
        .flat_map(|note| note.copies.iter().map(PathBuf::from))
        .collect();
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(
        copies[0].canonicalize().unwrap().parent(),
        note.canonicalize().unwrap().parent()
    );
    assert_eq!(std::fs::read_to_string(&copies[0]).unwrap(), "typed\n");
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "on disk\n");
}
