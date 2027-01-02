//! An edit to config.toml from outside Jotra reaches the running app:
//! `AppState::reload_config_from_disk` replaces the copy every command
//! answers from, and leaves it alone when the file no longer parses.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use jotra_tauri_lib::commands::ai::{
    connection_key_state, held_key_inner, key_inner, AiState, KeyStore, KeyStoreUnread,
    MemoryKeyStore,
};
use jotra_tauri_lib::commands::spelling::add_ignored_word_to_state;
use jotra_tauri_lib::state::AppState;
use tempfile::TempDir;

// `AppState::initialize` reads `JOTRA_DATA_DIR` and `JOTRA_NOTES_DIR`; the tests
// in this file all set them, so they take turns.
static ENV_LOCK: StdMutex<()> = StdMutex::new(());

fn launch(data_dir: &std::path::Path, notes_dir: &std::path::Path) -> AppState {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("JOTRA_DATA_DIR", data_dir);
    std::env::set_var("JOTRA_NOTES_DIR", notes_dir);
    let state = AppState::initialize().expect("app state");
    std::env::remove_var("JOTRA_DATA_DIR");
    std::env::remove_var("JOTRA_NOTES_DIR");
    state
}

fn config_text(state: &AppState) -> String {
    let config = state.config.lock().expect("config lock");
    format!(
        "{}|{}|{:?}",
        config.sidebar.width, config.editor.font_size, config.sidebar.collapsed
    )
}

#[test]
fn an_external_edit_replaces_the_running_config() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let state = launch(data.path(), notes.path());
    assert_eq!(config_text(&state), "240|16|[]");

    // What another program, or a hand in an editor, leaves behind: a file
    // that names only what it changed.
    let path = data.path().join("config.toml");
    std::fs::write(&path, "[sidebar]\nwidth = 300\ncollapsed = [\"tags\"]\n").expect("edit config");

    assert!(state.reload_config_from_disk());
    assert_eq!(
        config_text(&state),
        "300|16|[Tags]",
        "the copy commands answer from is the file's"
    );
}

#[test]
fn a_write_that_lands_while_a_reload_waits_is_not_undone() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    std::fs::write(data.path().join("config.toml"), "[sidebar]\nwidth = 300\n")
        .expect("write config");
    let state = Arc::new(launch(data.path(), notes.path()));

    // The lock is held as a settings write holds it, until the write is on
    // disk and in the running copy.
    let mut live = state.config.lock().expect("config lock");
    let reload = {
        let state = Arc::clone(&state);
        std::thread::spawn(move || state.reload_config_from_disk())
    };
    // Long enough for a reload that reads before it waits to have read.
    std::thread::sleep(Duration::from_millis(150));
    live.sidebar.width = 260;
    state.config_store.write(&live).expect("settings write");
    drop(live);

    assert!(reload.join().expect("the reload"));
    assert_eq!(config_text(&state), "260|16|[]");
}

#[test]
fn a_file_that_no_longer_parses_leaves_the_running_config_alone() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let state = launch(data.path(), notes.path());

    let path = data.path().join("config.toml");
    std::fs::write(&path, "[sidebar]\nwidth = \"wide\"\n").expect("break config");

    assert!(!state.reload_config_from_disk());
    assert_eq!(config_text(&state), "240|16|[]");
}

#[test]
fn a_file_that_cannot_be_opened_leaves_the_running_config_alone() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let path = data.path().join("config.toml");
    std::fs::write(&path, "[sidebar]\nwidth = 300\n").expect("write config");
    let state = launch(data.path(), notes.path());

    std::fs::remove_file(&path).expect("remove config");
    std::fs::create_dir(&path).expect("config in the way");

    assert!(!state.reload_config_from_disk());
    assert_eq!(config_text(&state), "300|16|[]");
    assert!(state.config_diagnostics.lock().expect("held").is_empty());
}

/// A later launch asks the first launch's question again for as long as there
/// is no config.toml.
#[test]
fn a_reload_before_the_first_answer_writes_no_config() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let state = launch(data.path(), notes.path());
    add_ignored_word_to_state(&state, "jotra".to_string()).expect("add");
    let path = data.path().join("config.toml");
    assert!(!path.exists(), "the change waits for the answer");

    let is_read = state.reload_config_from_disk();

    assert!(!path.exists(), "nothing but the answer writes the file");
    assert!(!is_read, "there is no file to read");
    let words = state.config.lock().expect("config lock").spelling.clone();
    assert_eq!(words.ignored_words, ["jotra"]);
}

#[test]
fn a_saved_local_key_is_used_once_the_file_that_lists_it_is_fixed() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let path = data.path().join("config.toml");
    std::fs::write(&path, "[ai\nprovider = \"jan\"\n").expect("write config");
    let state = launch(data.path(), notes.path());
    let store = MemoryKeyStore::default();
    store.set("jan", "k").expect("seeded");
    store.set("custom", "for another host").expect("seeded");
    let ai = AiState::with_store(Box::new(store));
    assert_eq!(key_inner(&ai, &state, "jan"), None);
    assert_eq!(held_key_inner(&ai, &state, "jan"), Ok(None));

    std::fs::write(&path, "[ai]\nprovider = \"jan\"\nlocal_keys = [\"jan\"]\n")
        .expect("fix config");
    assert!(state.reload_config_from_disk());
    assert_eq!(held_key_inner(&ai, &state, "jan"), Err(KeyStoreUnread));
    let mut connection = state.config.lock().expect("config lock").ai.clone();
    assert!(connection_key_state(&ai, &state, &connection).is_set);
    assert_eq!(key_inner(&ai, &state, "jan").as_deref(), Some("k"));
    assert_eq!(
        held_key_inner(&ai, &state, "jan"),
        Ok(Some("k".to_string()))
    );

    // The same server at a typed address takes no key.
    connection.provider = "custom".to_string();
    connection.base_url = "http://127.0.0.1:1337/v1".to_string();
    assert!(!connection_key_state(&ai, &state, &connection).is_set);
}
