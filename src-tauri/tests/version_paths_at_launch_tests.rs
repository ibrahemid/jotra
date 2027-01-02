//! Versions an earlier build named by their file's place inside the notes
//! folder, at the launch that finds them.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use jotra_core::note_history::VersionKey;
use jotra_storage::note_history::NoteHistoryStore;
use jotra_tauri_lib::commands::note_history::{note_version_content_inner, note_versions_inner};
use jotra_tauri_lib::security::canonicalize_root;
use jotra_tauri_lib::state::AppState;
use tempfile::TempDir;

// `AppState::initialize` reads `JOTRA_DATA_DIR` and `JOTRA_NOTES_DIR`, so the
// launches in this file take turns.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn launch(data: &Path) -> AppState {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("JOTRA_NOTES_DIR");
    std::env::set_var("JOTRA_DATA_DIR", data);
    let state = AppState::initialize().expect("app state");
    std::env::remove_var("JOTRA_DATA_DIR");
    state
}

/// Keeps `text` the way an earlier build did, under `Todo.md` and no folder.
fn kept_by_an_earlier_build(data: &Path, text: &str) {
    let store = NoteHistoryStore::open(data).expect("version store");
    let key = VersionKey::new(None, PathBuf::from("Todo.md"));
    store
        .capture_replaced(&key, text.as_bytes(), SystemTime::now())
        .expect("keep");
}

/// The texts `Revert To` lists for `file`, newest first.
fn versions_of(state: &AppState, file: &Path) -> Vec<String> {
    note_versions_inner(&state.note_history, file)
        .expect("versions")
        .versions
        .iter()
        .map(|version| {
            note_version_content_inner(&state.note_history, version.id, &|_| None).expect("text")
        })
        .collect()
}

#[test]
fn a_launch_lists_them_for_the_files_of_its_folder() {
    let data = TempDir::new().expect("temp dir");
    kept_by_an_earlier_build(data.path(), "before the update");

    let state = launch(data.path());

    assert_eq!(
        versions_of(&state, &state.notes_root().join("Todo.md")),
        ["before the update"]
    );
}

#[test]
fn a_launch_that_falls_back_keeps_them_for_the_folder_that_is_away() {
    let dir = TempDir::new().expect("temp dir");
    let base = canonicalize_root(dir.path()).expect("canonical");
    let data = base.join("data");
    std::fs::create_dir_all(&data).expect("data folder");
    // A file where the disk is mounted: the folder on it cannot be made.
    let disk = base.join("disk");
    std::fs::write(&disk, "not mounted").expect("seed");
    let away = disk.join("Vault");
    std::fs::write(
        data.join("config.toml"),
        format!("[notes]\nroot = '{}'\n", away.display()),
    )
    .expect("settings");
    kept_by_an_earlier_build(&data, "kept for the folder that is away");

    let fallen_back = launch(&data);
    assert!(fallen_back.notes_root_fallback().is_some());
    assert_eq!(
        versions_of(&fallen_back, &fallen_back.notes_root().join("Todo.md")),
        Vec::<String>::new(),
        "the folder in use has another file of that name"
    );
    drop(fallen_back);

    std::fs::remove_file(&disk).expect("mount");
    std::fs::create_dir_all(&away).expect("the folder is back");
    let state = launch(&data);
    assert_eq!(state.notes_root(), away);
    assert_eq!(
        versions_of(&state, &away.join("Todo.md")),
        ["kept for the folder that is away"]
    );
}
