//! The save command and the unsaved-text journal (ADR-044).
//!
//! A save that does not land leaves the text it carried in the journal before
//! it returns, and the next save of that note that does land clears it. These
//! drive the command layer the frontend calls, for each way a save can fail
//! that can be built on a test machine; the rest are proven on the
//! classification they share (`recovery_tests` in jotra-storage).

#[path = "support/app_state.rs"]
mod app_state;
#[path = "support/locked_folder.rs"]
mod locked_folder;

use app_state::AppStateBuilder;
use locked_folder::LockedFolder;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use jotra_core::buffer::document::{BufferDocument, BufferStatus};
use jotra_core::events::bus::JotraEvent;
use jotra_core::file_ops::{FileOpenMode, ERR_OPEN_TOO_LARGE, THRESHOLD_MAX_BYTES};
use jotra_core::notes::line_ending::LineEnding;
use jotra_core::notes::reload::ChangeChoice;
use jotra_core::recovery::{RecoveredBuffer, UnmadeFile};
use jotra_storage::database::connection::open_database;
use jotra_storage::notes_index::{self};
use jotra_tauri_lib::commands::buffer::{
    close_buffer_inner, delete_buffer_inner, discard_unsaved_text_inner, keep_typed_ahead_inner,
    list_active_buffers_inner, read_buffer_content_inner, record_unsaved_notes_inner,
    resolve_external_change_inner, restore_note_file_inner, save_buffer_content_inner,
    save_note_copy_to_inner, save_note_to_inner, suggest_copy_name, UnsavedNote,
    ERR_FILE_CHANGED_NO_COPY, ERR_FILE_CHANGED_ON_DISK, ERR_FILE_REMOVED_ON_DISK,
    ERR_NOTE_READ_ONLY, ERR_READ_ONLY_DESTINATION, ERR_WRITE_FAILED,
};
use jotra_tauri_lib::commands::file::{
    accept_note_save_path, open_file_from_path, suggest_note_save_path,
};
use jotra_tauri_lib::commands::history::{reopen_with_its_text, restore_buffer_inner};
use jotra_tauri_lib::commands::notes::save_note_copy_inner;
use jotra_tauri_lib::commands::recovery::recovered_notes_inner;
use jotra_tauri_lib::security::{canonicalize_for_authorization, resolve_for_containment};
use jotra_tauri_lib::state::{restore_unsaved_text, AppState, RestoredText};
use tempfile::TempDir;

fn make_state(dir: &TempDir) -> AppState {
    AppStateBuilder::new(dir.path()).build()
}

/// Opens `path` holding `content` through the command layer, the way the
/// frontend reaches a file, and returns its note id and canonical path.
fn open_note_at(state: &AppState, path: &Path, content: &str) -> (String, PathBuf) {
    std::fs::write(path, content).expect("write");
    let canonical = canonicalize_for_authorization(path).expect("canonical");
    state.authorized_paths.record_for_open(canonical.clone());
    let opened = open_file_from_path(state, &canonical).expect("open");
    (
        opened.doc.expect("the file opened").id,
        PathBuf::from(canonical),
    )
}

/// What the journal holds for `id`, if anything.
fn journaled(state: &AppState, id: &str) -> Option<String> {
    state
        .store
        .lock()
        .expect("store")
        .unsaved_text()
        .expect("read the journal")
        .entries
        .into_iter()
        .find(|entry| entry.buffer_id == id)
        .map(|entry| entry.text)
}

fn set_read_only(path: &Path, read_only: bool) {
    let mut permissions = std::fs::metadata(path).expect("metadata").permissions();
    permissions.set_readonly(read_only);
    std::fs::set_permissions(path, permissions).expect("set permissions");
}

fn dated_copies(dir: &Path, label: &str) -> Vec<PathBuf> {
    let marker = format!("({label} ");
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("read_dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().contains(&marker))
        })
        .collect();
    found.sort();
    found
}

/// Runs another program's delete of something just written, waiting while
/// Windows says a scanner still has it open.
fn delete_outside_jotra(delete: impl FnMut() -> std::io::Result<()>) {
    jotra_storage::atomic::retry_while_in_use(delete, |attempt| {
        std::thread::sleep(jotra_storage::atomic::persist_retry_delay(attempt))
    })
    .expect("deleted outside Jotra");
}

#[test]
fn a_save_a_read_only_file_refuses_is_journaled_until_a_save_lands() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path) = open_note_at(&state, &state.notes_root().join("Locked.md"), "on disk\n");

    set_read_only(&path, true);
    let refused = save_buffer_content_inner(&state, &id, "typed once\n").expect_err("read-only");
    assert!(refused.starts_with(ERR_READ_ONLY_DESTINATION), "{refused}");
    assert_eq!(journaled(&state, &id).as_deref(), Some("typed once\n"));

    // Autosave carries on and keeps failing: the entry follows the newest text.
    save_buffer_content_inner(&state, &id, "typed twice\n").expect_err("still read-only");
    assert_eq!(journaled(&state, &id).as_deref(), Some("typed twice\n"));

    set_read_only(&path, false);
    save_buffer_content_inner(&state, &id, "typed twice\n").expect("the save lands");
    assert_eq!(journaled(&state, &id), None);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "typed twice\n");
}

#[test]
fn a_save_into_a_folder_that_is_gone_is_journaled() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let volume = state.notes_root().join("Volume");
    std::fs::create_dir_all(&volume).expect("the mounted folder");
    let (id, _) = open_note_at(&state, &volume.join("Remote.md"), "on disk\n");

    // What an unmounted volume looks like from here: the folder is not there.
    delete_outside_jotra(|| std::fs::remove_dir_all(&volume));
    save_buffer_content_inner(&state, &id, "typed while it was gone\n")
        .expect_err("there is nowhere to write");
    assert_eq!(
        journaled(&state, &id).as_deref(),
        Some("typed while it was gone\n")
    );
}

#[test]
fn a_save_to_a_file_deleted_outside_jotra_is_journaled_until_it_is_put_back() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path) = open_note_at(&state, &state.notes_root().join("Gone.md"), "on disk\n");

    delete_outside_jotra(|| std::fs::remove_file(&path));
    state.mark_removed_on_disk(&id);
    let refused = save_buffer_content_inner(&state, &id, "typed after it went\n")
        .expect_err("a deleted file is not recreated by a keystroke");
    assert!(refused.starts_with(ERR_FILE_REMOVED_ON_DISK), "{refused}");
    assert_eq!(
        journaled(&state, &id).as_deref(),
        Some("typed after it went\n")
    );

    restore_note_file_inner(&state, &id, "typed after it went\n").expect("put the file back");
    assert_eq!(journaled(&state, &id), None);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "typed after it went\n"
    );
}

#[test]
fn a_read_only_note_journals_nothing() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = state.notes_root().join("Generated.md");
    std::fs::write(&file, "not anybody's typing").expect("write");
    let now = chrono::Utc::now();
    let doc = BufferDocument {
        id: "generated".to_string(),
        title: "Generated".to_string(),
        filename: "generated.md".to_string(),
        status: BufferStatus::Active,
        language: None,
        source_path: Some(file.to_string_lossy().into_owned()),
        cursor_pos: 0,
        scroll_pos: 0,
        tab_order: 0,
        created_at: now,
        updated_at: now,
        closed_at: None,
        read_only: true,
        size_bytes: 20,
        line_ending: jotra_core::notes::line_ending::LineEnding::Lf,
        encoding: None,
        view_choices: Default::default(),
    };
    state.store.lock().unwrap().insert(&doc).expect("insert");

    let refused =
        save_buffer_content_inner(&state, "generated", "edited").expect_err("read-only note");
    assert!(refused.starts_with(ERR_NOTE_READ_ONLY), "{refused}");
    assert_eq!(journaled(&state, "generated"), None);
}

#[test]
fn a_generated_document_the_last_0_5_snapshot_held_leaves_nothing_in_the_journal() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let file = notes.join("Third-party licences.md");
    std::fs::write(&file, "generated\n").expect("write");
    let opened_at = chrono::Utc::now() - chrono::Duration::seconds(30);
    let doc = BufferDocument {
        id: "licences".to_string(),
        title: "Third-party licences".to_string(),
        filename: "licences.md".to_string(),
        status: BufferStatus::Active,
        language: None,
        source_path: Some(file.to_string_lossy().into_owned()),
        cursor_pos: 0,
        scroll_pos: 0,
        tab_order: 0,
        created_at: opened_at,
        updated_at: opened_at,
        closed_at: None,
        read_only: true,
        size_bytes: 10,
        line_ending: jotra_core::notes::line_ending::LineEnding::Lf,
        encoding: None,
        view_choices: Default::default(),
    };
    state.store.lock().unwrap().insert(&doc).expect("insert");
    let conn = open_database(&dir.path().join("jotra.db")).expect("open db");
    conn.execute(
        "INSERT INTO session_snapshots (id, format_version, state_json, created_at, is_clean)
         VALUES ('heartbeat', 1, ?1, datetime('now'), 0)",
        [r#"{"buffers":{"licences":"generated\n"}}"#],
    )
    .expect("the snapshot 0.5 left");

    for launch in ["first", "second"] {
        let restored = {
            let store = state.store.lock().expect("store");
            restore_unsaved_text(&store, &notes, state.default_extension())
        };
        assert!(restored.recovered.is_empty(), "{launch} launch");
        assert_eq!(
            state.store.lock().unwrap().unsaved_text_count().unwrap(),
            0,
            "{launch} launch: an entry the launch cannot write would never clear"
        );
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "generated\n");
    assert!(dated_copies(&notes, "recovered").is_empty());
}

#[test]
fn a_refused_save_whose_text_went_beside_the_note_clears_the_entry() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Shared.md"), "on disk\n");

    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "typed\n").expect_err("read-only");
    assert!(journaled(&state, &id).is_some());

    // The file comes back writable holding what another device wrote.
    set_read_only(&path, false);
    std::fs::write(&path, "what a sync client delivered\n").expect("external write");
    let refused = save_buffer_content_inner(&state, &id, "typed more\n")
        .expect_err("the guard stops a write over a change Jotra never read");
    assert!(refused.starts_with(ERR_FILE_CHANGED_ON_DISK), "{refused}");

    let copies = dated_copies(&notes, "conflict");
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(std::fs::read_to_string(&copies[0]).unwrap(), "typed more\n");
    assert_eq!(
        journaled(&state, &id),
        None,
        "the copy is a file holding the text, so the journal keeps no second one"
    );
}

#[test]
fn an_answer_that_keeps_the_files_version_clears_the_entry() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Answered.md"), "on disk\n");

    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "mine\n").expect_err("read-only");
    set_read_only(&path, false);
    std::fs::write(&path, "theirs\n").expect("external write");

    let outcome = resolve_external_change_inner(&state, &id, ChangeChoice::UseDisk, "mine\n")
        .expect("the answer lands");
    assert_eq!(outcome.content.as_deref(), Some("theirs\n"));
    let copy = outcome
        .conflict_copy_path
        .expect("mine went beside the note");
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "mine\n");
    assert_eq!(journaled(&state, &id), None);
}

#[test]
fn text_the_person_chose_to_lose_does_not_come_back_at_the_next_launch() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Lost.md"), "on disk\n");
    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "typed\n").expect_err("read-only");
    assert!(journaled(&state, &id).is_some());

    // "Close and lose changes".
    discard_unsaved_text_inner(&state, std::slice::from_ref(&id)).expect("discard");
    close_buffer_inner(&state, &id).expect("close");
    set_read_only(&path, false);

    assert_eq!(journaled(&state, &id), None);
    let restored = {
        let store = state.store.lock().expect("store");
        restore_unsaved_text(&store, &notes, state.default_extension())
    };
    assert!(restored.recovered.is_empty());
    assert!(dated_copies(&notes, "recovered").is_empty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "on disk\n");
}

/// The frontend reaches these by name through `invoke`, so a command dropped
/// from the handler compiles and every test here still passes, while text the
/// person chose to lose comes back at the next launch.
#[test]
fn the_journal_commands_are_in_the_invoke_handler() {
    const LIB_RS: &str = include_str!("../src/lib.rs");

    for command in [
        "commands::buffer::record_unsaved_notes,",
        "commands::buffer::keep_typed_ahead,",
        "commands::buffer::discard_unsaved_text,",
        "commands::buffer::save_note_to,",
        "commands::buffer::save_note_copy_as,",
        "commands::file::pick_note_save_path,",
        "commands::recovery::get_recovered_buffers,",
        "commands::recovery::get_replaced_databases,",
    ] {
        assert!(
            LIB_RS.contains(command),
            "{} is not in the invoke handler, so the frontend cannot call it",
            command.trim_end_matches(',')
        );
    }
}

/// A note with no file yet, the way a new tab starts (`create_buffer`).
fn insert_new_note(state: &AppState, id: &str, title: &str) {
    let now = chrono::Utc::now();
    let doc = BufferDocument {
        id: id.to_string(),
        title: title.to_string(),
        filename: format!("{id}.txt"),
        status: BufferStatus::Active,
        language: None,
        source_path: None,
        cursor_pos: 0,
        scroll_pos: 0,
        tab_order: 0,
        created_at: now,
        updated_at: now,
        closed_at: None,
        read_only: false,
        size_bytes: 0,
        line_ending: jotra_core::notes::line_ending::LineEnding::Lf,
        encoding: None,
        view_choices: Default::default(),
    };
    state.store.lock().unwrap().insert(&doc).expect("insert");
}

/// The file a note titled `title` gets first in this state's notes folder,
/// as the bar names it when the launch could not make it.
fn unmade(state: &AppState, title: &str) -> UnmadeFile {
    UnmadeFile {
        name: format!("{title}.{}", state.default_extension().as_str()),
        folder: state
            .notes_root()
            .file_name()
            .expect("the notes folder has a name")
            .to_string_lossy()
            .into_owned(),
    }
}

/// The file note `id`'s row names, if it names one.
fn row_path(state: &AppState, id: &str) -> Option<String> {
    state
        .store
        .lock()
        .unwrap()
        .get(id)
        .expect("the note's row")
        .source_path
}

#[test]
fn a_new_note_whose_first_file_cannot_be_made_gets_one_at_the_next_launch() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    insert_new_note(&state, "fresh", "Fresh");

    let locked = LockedFolder::new(&notes);
    let refused = save_buffer_content_inner(&state, "fresh", "the first words");
    drop(locked);

    refused.expect_err("the notes folder took no new file");
    assert_eq!(
        journaled(&state, "fresh").as_deref(),
        Some("the first words")
    );
    assert_eq!(
        std::fs::read_dir(&notes).expect("read_dir").count(),
        0,
        "the refused save made no file"
    );

    let restored = {
        let store = state.store.lock().expect("store");
        restore_unsaved_text(&store, &notes, state.default_extension())
    };
    let offered = restored
        .recovered
        .iter()
        .find(|buf| buf.id == "fresh")
        .expect("the launch restores the text");
    assert!(
        !offered.removed_on_disk,
        "a note whose first file was never made came back as deleted"
    );
    let path = row_path(&state, "fresh").expect("the launch gave the note its file");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "the first words");
    assert_eq!(Path::new(&path).parent(), Some(notes.as_path()));
    assert_eq!(journaled(&state, "fresh"), None);
}

#[test]
fn a_new_note_whose_first_file_cannot_be_made_gets_one_from_the_next_save() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    insert_new_note(&state, "fresh", "Fresh");

    let locked = LockedFolder::new(&notes);
    let refused = save_buffer_content_inner(&state, "fresh", "the first words");
    drop(locked);

    refused.expect_err("the notes folder took no new file");
    assert_eq!(
        row_path(&state, "fresh"),
        None,
        "the note names a file that was never made"
    );

    save_buffer_content_inner(&state, "fresh", "the first words")
        .expect("the folder takes the file now");
    let path = row_path(&state, "fresh").expect("the save gave the note its file");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "the first words");
    assert_eq!(journaled(&state, "fresh"), None);
}

/// A tab may write the file minted for it, so the gate refuses one only when it
/// cannot tell where the path leads. Here the path goes through a file.
#[cfg(unix)]
#[test]
fn a_new_notes_first_save_the_write_gate_refuses_gives_back_the_path_it_minted() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let in_its_place = state.notes_root().join("Notes");
    std::fs::write(&in_its_place, "no folder").expect("seed");
    insert_new_note(&state, "fresh", "Fresh");
    state.set_notes_root(in_its_place.clone());

    let refused = save_buffer_content_inner(&state, "fresh", "the first words")
        .expect_err("the write gate refused the minted path");

    assert!(
        refused.contains("Jotra cannot open that file from here"),
        "{refused}"
    );
    assert_eq!(
        journaled(&state, "fresh").as_deref(),
        Some("the first words")
    );
    assert_eq!(
        row_path(&state, "fresh"),
        None,
        "the note names a file the gate kept it from making"
    );
    assert_eq!(
        std::fs::read_to_string(&in_its_place).expect("read"),
        "no folder"
    );
}

#[test]
fn a_new_note_whose_text_cannot_be_journaled_keeps_the_path_its_save_minted() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    insert_new_note(&state, "fresh", "Fresh");
    open_database(&dir.path().join("jotra.db"))
        .expect("open db")
        .execute("DROP TABLE unsaved_text", [])
        .expect("the journal can take nothing");

    let locked = LockedFolder::new(&notes);
    let refused = save_buffer_content_inner(&state, "fresh", "the first words");
    drop(locked);

    refused.expect_err("the notes folder took no new file");
    assert!(
        row_path(&state, "fresh").is_some(),
        "a note whose text is nowhere was left looking like an empty one"
    );
}

#[test]
fn a_launch_that_cannot_make_a_new_notes_first_file_hands_the_text_to_its_tab() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    insert_new_note(&state, "fresh", "Fresh");
    state
        .store
        .lock()
        .unwrap()
        .record_unsaved_text("fresh", "the first words", chrono::Utc::now())
        .expect("journal");

    let locked = LockedFolder::new(&notes);
    let restored = {
        let store = state.store.lock().expect("store");
        restore_unsaved_text(&store, &notes, state.default_extension())
    };
    drop(locked);

    let handed = restored
        .recovered
        .iter()
        .find(|buf| buf.id == "fresh")
        .expect("the tab is handed the text");
    assert!(
        handed.removed_on_disk,
        "the tab came up without the bar that holds its saves"
    );
    assert_eq!(handed.content, "the first words");
    assert_eq!(
        handed.unmade_file,
        Some(unmade(&state, "Fresh")),
        "the tab names the file that could not be made, not a deleted one"
    );
    assert_eq!(
        journaled(&state, "fresh").as_deref(),
        Some("the first words")
    );
    assert_eq!(row_path(&state, "fresh"), None);

    restore_note_file_inner(&state, "fresh", "the first words")
        .expect("the folder takes the file now");
    let path = row_path(&state, "fresh").expect("putting the file back gave the note its file");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "the first words");
    assert_eq!(journaled(&state, "fresh"), None);
}

#[test]
fn a_new_note_a_launch_could_not_give_a_file_gets_one_at_the_next() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    insert_new_note(&state, "fresh", "Fresh");
    state
        .store
        .lock()
        .unwrap()
        .record_unsaved_text("fresh", "the first words", chrono::Utc::now())
        .expect("journal");

    let locked = LockedFolder::new(&notes);
    let first = {
        let store = state.store.lock().expect("store");
        restore_unsaved_text(&store, &notes, state.default_extension())
    };
    drop(locked);

    assert!(
        first
            .recovered
            .iter()
            .any(|buf| buf.id == "fresh" && buf.removed_on_disk),
        "the tab is handed the text"
    );
    assert_eq!(
        journaled(&state, "fresh").as_deref(),
        Some("the first words"),
        "the next launch tries again"
    );

    let second = {
        let store = state.store.lock().expect("store");
        restore_unsaved_text(&store, &notes, state.default_extension())
    };
    let offered = second
        .recovered
        .iter()
        .find(|buf| buf.id == "fresh")
        .expect("the next launch restores the text");
    assert!(
        !offered.removed_on_disk,
        "a note whose first file was never made came back as deleted"
    );
    let path = row_path(&state, "fresh").expect("the launch gave the note its file");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "the first words");
    assert_eq!(journaled(&state, "fresh"), None);
}

#[test]
fn a_launch_that_cannot_name_a_new_notes_first_file_hands_the_text_to_its_tab() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    insert_new_note(&state, "fresh", "Fresh");
    state
        .store
        .lock()
        .unwrap()
        .record_unsaved_text("fresh", "the first words", chrono::Utc::now())
        .expect("journal");
    let conn = open_database(&dir.path().join("jotra.db")).expect("open db");
    conn.execute_batch(
        "CREATE TRIGGER no_file_for_a_row BEFORE UPDATE OF source_path ON buffers
         BEGIN SELECT RAISE(ABORT, 'no file for a row'); END;",
    )
    .expect("a row can be given no file");

    let restored = {
        let store = state.store.lock().expect("store");
        restore_unsaved_text(&store, &notes, state.default_extension())
    };
    let handed = restored
        .recovered
        .iter()
        .find(|buf| buf.id == "fresh")
        .expect("the tab is handed the text");
    assert!(
        handed.removed_on_disk,
        "the tab came up without the bar that holds its saves"
    );
    assert_eq!(handed.content, "the first words");
    assert_eq!(handed.unmade_file, Some(unmade(&state, "Fresh")));
    assert_eq!(
        journaled(&state, "fresh").as_deref(),
        Some("the first words")
    );

    conn.execute_batch("DROP TRIGGER no_file_for_a_row;")
        .expect("rows take files again");
    let next = {
        let store = state.store.lock().expect("store");
        restore_unsaved_text(&store, &notes, state.default_extension())
    };
    let offered = next
        .recovered
        .iter()
        .find(|buf| buf.id == "fresh")
        .expect("the next launch restores the text");
    assert!(!offered.removed_on_disk);
    let path = row_path(&state, "fresh").expect("the launch gave the note its file");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "the first words");
    assert_eq!(journaled(&state, "fresh"), None);
}

/// Collects what the restore logs.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn the_restore_logs_and_keeps_an_entry_it_cannot_decode() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (good, good_path) = open_note_at(&state, &notes.join("Good.md"), "on disk\n");
    let (bad, _) = open_note_at(&state, &notes.join("Bad.md"), "on disk\n");
    state
        .store
        .lock()
        .unwrap()
        .record_unsaved_text(&good, "typed\n", chrono::Utc::now())
        .expect("journal");
    let conn = open_database(&dir.path().join("jotra.db")).expect("open db");
    conn.execute(
        "INSERT INTO unsaved_text (buffer_id, path, text, text_hash, recorded_at)
         VALUES (?1, NULL, CAST(X'FFFE' AS TEXT), 'hash', '2026-10-13T00:00:00+00:00')",
        [&bad],
    )
    .expect("insert text that is not UTF-8");

    let logs = Captured::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let restored = tracing::subscriber::with_default(subscriber, || {
        let store = state.store.lock().expect("store");
        restore_unsaved_text(&store, &notes, state.default_extension())
    });

    let logged = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
    assert!(
        logged.contains("could not be decoded"),
        "nothing in the log names the entry that could not be read:\n{logged}"
    );
    let ids: Vec<&str> = restored
        .recovered
        .iter()
        .map(|buf| buf.id.as_str())
        .collect();
    assert_eq!(ids, vec![good.as_str()]);
    assert_eq!(
        std::fs::read_to_string(&dated_copies(&notes, "recovered")[0]).unwrap(),
        "typed\n"
    );
    assert_eq!(std::fs::read_to_string(&good_path).unwrap(), "on disk\n");

    let kept: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM unsaved_text WHERE buffer_id = ?1",
            [&bad],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(kept, 1, "the entry that could not be read is still there");
    assert_eq!(
        journaled(&state, &good),
        None,
        "the restored entry was cleared"
    );
}

/// Neither the file nor a copy beside it can be written, so the text goes to
/// its tab, whose next save tries again.
#[test]
fn a_restore_that_cannot_write_hands_the_text_to_its_tab() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let folder = notes.join("Locked");
    std::fs::create_dir_all(&folder).expect("folder");
    let (id, _) = open_note_at(&state, &folder.join("Note.md"), "on disk\n");
    state
        .store
        .lock()
        .unwrap()
        .record_unsaved_text(&id, "typed\n", chrono::Utc::now())
        .expect("journal");

    // The file holds other text, so the restore writes beside it, and the
    // folder takes no new file.
    let locked = LockedFolder::new(&folder);
    let restored = {
        let store = state.store.lock().expect("store");
        restore_unsaved_text(&store, &notes, state.default_extension())
    };
    drop(locked);

    let handed = handed_to_a_tab(&restored, &id);
    assert_eq!(handed.content, "typed\n");
    assert!(
        handed.not_saved && !handed.removed_on_disk,
        "the file is there, and the toast claims no restore: {handed:?}"
    );
    assert_eq!(handed.copies, Vec::<String>::new());
    assert_eq!(
        journaled(&state, &id).as_deref(),
        Some("typed\n"),
        "the journal keeps it until a save lands"
    );
}

/// The one thing the launch says about note `id`.
fn handed_to_a_tab(restored: &RestoredText, id: &str) -> RecoveredBuffer {
    let mut of_note = restored.recovered.iter().filter(|note| note.id == id);
    let handed = of_note.next().expect("the launch lists the note").clone();
    assert!(of_note.next().is_none(), "the note is listed twice");
    handed
}

/// A launch run against this state's store, as [`relaunch`], whose record of
/// the files is the one the saves after it are guarded with.
fn relaunch_into(state: &AppState) -> RestoredText {
    let restored = relaunch(state);
    let mut record = state.last_disk_hash.lock().expect("the record");
    record.clear();
    record.extend(
        restored
            .disk_states
            .iter()
            .map(|(id, disk)| (id.clone(), *disk)),
    );
    drop(record);
    restored
}

/// A note in a folder of its own whose file refused a save, closed or still
/// open, as the next launch finds it with the folder taking no new file.
fn refused_in_a_locked_folder(state: &AppState, closed: bool) -> (String, PathBuf, LockedFolder) {
    let folder = state.notes_root().join("Locked");
    std::fs::create_dir_all(&folder).expect("folder");
    let (id, path) = open_note_at(state, &folder.join("Note.md"), "on disk\n");
    set_read_only(&path, true);
    save_buffer_content_inner(state, &id, "typed\n").expect_err("read-only");
    if closed {
        close_tab_handing_over(state, &id, "typed\n");
    }
    (id, path, LockedFolder::new(&folder))
}

/// The save the tab makes of the text it was handed writes the file the text
/// was typed in, as the refused save would have.
#[test]
fn text_a_launch_hands_to_a_tab_is_saved_once_its_file_can_be_written() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path, locked) = refused_in_a_locked_folder(&state, false);

    let handed = handed_to_a_tab(&relaunch_into(&state), &id);
    hand_over(&state, &id, &handed.content);
    let refused =
        save_buffer_content_inner(&state, &id, &handed.content).expect_err("still read-only");
    assert!(
        refused.starts_with(ERR_READ_ONLY_DESTINATION),
        "the file did not change, so that is not what the bar says: {refused}"
    );
    assert_eq!(journaled(&state, &id).as_deref(), Some("typed\n"));

    drop(locked);
    set_read_only(&path, false);
    save_buffer_content_inner(&state, &id, &handed.content).expect("the file takes the text");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "typed\n");
    assert_eq!(copy_texts(path.parent().unwrap(), "conflict").len(), 0);
    assert_eq!(journal_count(&state), 0);
}

/// A file another program changed while Jotra was down is not the one the text
/// was typed in, so the same save leaves it alone.
#[test]
fn text_a_launch_hands_to_a_tab_is_not_written_over_a_file_that_changed() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path, locked) = refused_in_a_locked_folder(&state, false);
    set_read_only(&path, false);
    std::fs::write(&path, "theirs\n").expect("external write");

    let handed = handed_to_a_tab(&relaunch_into(&state), &id);
    assert!(handed.not_saved);
    drop(locked);
    hand_over(&state, &id, &handed.content);
    let refused =
        save_buffer_content_inner(&state, &id, &handed.content).expect_err("the file changed");
    assert!(refused.starts_with(ERR_FILE_CHANGED_ON_DISK), "{refused}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs\n");
    assert_eq!(
        copy_texts(path.parent().unwrap(), "conflict"),
        vec!["typed\n"]
    );
    assert_eq!(journal_count(&state), 0, "the copy holds the text");
}

/// Whether note `id` is open, and the last of the open tabs.
fn is_last_open_tab(state: &AppState, id: &str) -> bool {
    let store = state.store.lock().expect("store");
    let open = store.list_by_status(BufferStatus::Active).expect("tabs");
    open.last().is_some_and(|doc| doc.id == id)
}

/// Nothing shows the text of a closed note, so its tab comes back with it.
#[test]
fn a_closed_note_whose_text_can_be_written_nowhere_comes_back_with_its_tab() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, _, locked) = refused_in_a_locked_folder(&state, true);
    open_note_at(&state, &state.notes_root().join("Open.md"), "another tab\n");

    let restored = relaunch(&state);
    drop(locked);
    let handed = handed_to_a_tab(&restored, &id);
    assert!(handed.not_saved);
    assert_eq!(handed.content, "typed\n");
    assert!(is_last_open_tab(&state, &id), "its tab stayed closed");
    assert_eq!(journaled(&state, &id).as_deref(), Some("typed\n"));
}

/// The tab of a file deleted outside Jotra, closed with text typed after the
/// delete: the next launch opens it again under the bar that offers the ways
/// out, and putting the file back is the end of it.
#[test]
fn a_closed_note_whose_file_is_gone_comes_back_with_its_tab() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Gone.md"), "start\n");
    open_note_at(&state, &notes.join("Open.md"), "another tab\n");
    delete_outside_jotra(|| std::fs::remove_file(&path));
    state.mark_removed_on_disk(&id);
    close_tab_handing_over(&state, &id, "start, typed\n");

    let handed = handed_to_a_tab(&relaunch_into(&state), &id);
    assert!(handed.removed_on_disk && !handed.not_saved, "{handed:?}");
    assert_eq!(handed.content, "start, typed\n");
    assert!(is_last_open_tab(&state, &id), "its tab stayed closed");

    restore_note_file_inner(&state, &id, "start, typed\n").expect("put the file back");
    save_buffer_content_inner(&state, &id, "start, typed on\n").expect("the save lands");
    assert_eq!(journal_count(&state), 0, "the text is in its file");

    let again = relaunch(&state);
    assert!(again.recovered.is_empty(), "nothing was left to restore");
    assert_eq!(copy_texts(&notes, "recovered"), Vec::<String>::new());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "start, typed on\n");
}

/// Whether note `id` is in the history, where no tab shows it.
fn is_closed(state: &AppState, id: &str) -> bool {
    let row = state.store.lock().expect("store").get(id).expect("the row");
    row.status == BufferStatus::History
}

/// What the editor holds of note `id`'s file: its text, with LF line breaks.
fn text_in_the_editor(state: &AppState, id: &str) -> String {
    let read = read_buffer_content_inner(state, id).expect("the tab reads its file");
    LineEnding::normalise(&String::from_utf8(read).expect("text")).into_owned()
}

/// A bar holds the text of a deleted file's tab, and the journal gets it, typed
/// in or not. With nothing typed, closing the tab is the end of it: no launch
/// opens it again. The text is kept for whoever opens the file from Recent.
#[test]
fn a_closed_tab_nobody_typed_in_stays_closed_once_its_file_is_gone() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let files = [
        ("Lf.md", b"start\nof it\n".as_slice()),
        ("CrLf.md", b"start\r\nof it\r\n"),
        ("Latin.txt", b"caf\xe9 au lait, na\xefve, d\xe9j\xe0 vu\r\n"),
        ("Bom.txt", b"\xef\xbb\xbfstart\n"),
    ];
    let closed = files.map(|(name, on_disk)| {
        std::fs::write(notes.join(name), on_disk).expect("what the file holds");
        let path = canonicalize_for_authorization(&notes.join(name)).expect("canonical");
        let path = PathBuf::from(path);
        let id = reopen_at(&state, &path);
        let text = text_in_the_editor(&state, &id);
        delete_outside_jotra(|| std::fs::remove_file(&path));
        state.mark_removed_on_disk(&id);
        hand_over(&state, &id, &text);
        close_tab_handing_over(&state, &id, &text);
        (id, text)
    });

    for launch in ["first", "second"] {
        let restored = relaunch(&state);
        assert!(
            restored.recovered.is_empty(),
            "{launch} launch: {:?}",
            restored.recovered
        );
        for (id, text) in &closed {
            assert!(is_closed(&state, id), "the {launch} launch opened {text:?}");
        }
    }
    for (id, text) in closed {
        let reopened = reopen_with_its_text(&state, &id).expect("an answer");
        assert_eq!(reopened.unsaved_text, Some(text));
    }
    assert_eq!(copy_texts(&notes, "recovered"), Vec::<String>::new());
}

/// A launch brings a closed tab back for its text once. Closed again, it stays
/// closed, and the journal keeps the text for whoever opens the file from Recent.
#[test]
fn a_closed_tab_comes_back_for_its_text_once() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (gone, path) = open_note_at(&state, &notes.join("Gone.md"), "start\n");
    delete_outside_jotra(|| std::fs::remove_file(&path));
    state.mark_removed_on_disk(&gone);
    close_tab_handing_over(&state, &gone, "start, typed\n");
    let (refused, _, locked) = refused_in_a_locked_folder(&state, true);

    let first = relaunch_into(&state);
    for (id, text) in [(&gone, "start, typed\n"), (&refused, "typed\n")] {
        assert_eq!(handed_to_a_tab(&first, id).content, text);
        assert!(!is_closed(&state, id), "{text}: its tab stayed closed");
        hand_over(&state, id, text);
        close_tab_handing_over(&state, id, text);
    }

    for launch in ["second", "third"] {
        let again = relaunch_into(&state);
        assert!(
            again.recovered.is_empty(),
            "{launch}: {:?}",
            again.recovered
        );
        assert!(again.disk_states.is_empty(), "{launch}");
        for id in [&gone, &refused] {
            assert!(is_closed(&state, id), "the {launch} launch opened it again");
        }
    }
    assert_eq!(journaled(&state, &refused).as_deref(), Some("typed\n"));
    let reopened = reopen_with_its_text(&state, &gone).expect("an answer");
    assert_eq!(reopened.unsaved_text.as_deref(), Some("start, typed\n"));

    // A folder that takes files again gets the text, whoever closed its tab.
    drop(locked);
    let last = relaunch(&state);
    assert_eq!(handed_to_a_tab(&last, &refused).copies.len(), 1);
    assert_eq!(
        copy_texts(&notes.join("Locked"), "recovered"),
        vec!["typed\n"]
    );
    assert!(is_closed(&state, &refused));
}

/// The same for a tab that was still open when a launch handed it its text.
#[test]
fn a_tab_a_launch_handed_its_text_stays_closed_once_it_is_closed() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path) = open_note_at(&state, &state.notes_root().join("Gone.md"), "start\n");
    delete_outside_jotra(|| std::fs::remove_file(&path));
    state.mark_removed_on_disk(&id);
    hand_over(&state, &id, "start, typed\n");

    for launch in ["first", "second"] {
        let handed = handed_to_a_tab(&relaunch_into(&state), &id);
        assert_eq!(
            handed.content, "start, typed\n",
            "{launch}: its tab is open"
        );
        hand_over(&state, &id, "start, typed\n");
    }
    close_tab_handing_over(&state, &id, "start, typed\n");
    assert!(relaunch(&state).recovered.is_empty());
    assert!(is_closed(&state, &id));
}

/// Words typed in the tab a launch opened have come back to nobody yet.
#[test]
fn more_typing_in_a_tab_a_launch_opened_brings_it_back_once_more() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path) = open_note_at(&state, &state.notes_root().join("Gone.md"), "start\n");
    delete_outside_jotra(|| std::fs::remove_file(&path));
    state.mark_removed_on_disk(&id);
    close_tab_handing_over(&state, &id, "start, typed\n");
    relaunch_into(&state);
    hand_over(&state, &id, "start, typed\n");
    close_tab_handing_over(&state, &id, "start, typed on\n");

    let handed = handed_to_a_tab(&relaunch_into(&state), &id);
    assert_eq!(handed.content, "start, typed on\n");
    hand_over(&state, &id, "start, typed on\n");
    close_tab_handing_over(&state, &id, "start, typed on\n");
    assert!(relaunch(&state).recovered.is_empty());
}

/// A window that never put the text into the tab has shown it to nobody, so the
/// close of that tab is no answer to it.
#[test]
fn a_tab_that_never_showed_the_text_it_was_handed_comes_back_again() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path) = open_note_at(&state, &state.notes_root().join("Gone.md"), "start\n");
    delete_outside_jotra(|| std::fs::remove_file(&path));
    state.mark_removed_on_disk(&id);
    close_tab_handing_over(&state, &id, "start, typed\n");

    for launch in ["first", "second"] {
        let handed = handed_to_a_tab(&relaunch_into(&state), &id);
        assert_eq!(handed.content, "start, typed\n", "{launch} launch");
        close_buffer_inner(&state, &id).expect("close");
    }
}

/// A new note whose first file no launch could make comes back once as well, and
/// keeps no path that would read as a deleted file.
#[test]
fn a_closed_note_with_no_file_comes_back_for_its_text_once() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    insert_new_note(&state, "fresh", "Fresh");
    let locked = LockedFolder::new(&notes);
    save_buffer_content_inner(&state, "fresh", "the first words").expect_err("no new file");
    close_tab_handing_over(&state, "fresh", "the first words");

    let handed = handed_to_a_tab(&relaunch_into(&state), "fresh");
    assert_eq!(handed.unmade_file, Some(unmade(&state, "Fresh")));
    hand_over(&state, "fresh", "the first words");
    close_tab_handing_over(&state, "fresh", "the first words");
    assert!(relaunch(&state).recovered.is_empty());
    assert!(is_closed(&state, "fresh"));
    assert_eq!(row_path(&state, "fresh"), None);

    drop(locked);
    relaunch(&state);
    let path = row_path(&state, "fresh").expect("the folder takes its file by now");
    assert_eq!(std::fs::read_to_string(path).unwrap(), "the first words");
    assert_eq!(journal_count(&state), 0);
}

/// "Save As…" put the text in a file the person named, so closing the tab after
/// that is the end of it too. Text typed after the copy is in no file.
#[test]
fn a_closed_tab_whose_text_is_in_a_copy_stays_closed() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let mut closed = Vec::new();
    for (name, held) in [("Copied.md", "typed\n"), ("TypedOn.md", "typed on\n")] {
        let (id, path) = open_note_at(&state, &notes.join(name), "start\n");
        delete_outside_jotra(|| std::fs::remove_file(&path));
        state.mark_removed_on_disk(&id);
        hand_over(&state, &id, "typed\n");
        let picked = dir.path().join(format!("Picked {name}"));
        save_note_copy_to_inner(&state, &id, "typed\n", &picked).expect("a copy");
        close_tab_handing_over(&state, &id, held);
        closed.push(id);
    }

    let restored = relaunch(&state);
    assert_eq!(restored.recovered.len(), 1, "{:?}", restored.recovered);
    assert_eq!(handed_to_a_tab(&restored, &closed[1]).content, "typed on\n");
    assert!(is_closed(&state, &closed[0]), "the launch opened it again");
    assert_eq!(journal_texts(&state, &closed[0]), vec!["typed\n"]);
}

/// "Save a copy…" puts it in the notes folder, which is no different.
#[test]
fn a_closed_tab_whose_text_is_in_a_copy_in_the_notes_folder_stays_closed() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path) = open_note_at(&state, &dir.path().join("Outside.md"), "start\n");
    delete_outside_jotra(|| std::fs::remove_file(&path));
    state.mark_removed_on_disk(&id);
    hand_over(&state, &id, "typed\n");
    save_note_copy_inner(&state, &id, "typed\n").expect("a copy");
    close_tab_handing_over(&state, &id, "typed\n");

    let restored = relaunch(&state);
    assert!(restored.recovered.is_empty(), "{:?}", restored.recovered);
    assert!(is_closed(&state, &id));
    assert_eq!(journal_texts(&state, &id), vec!["typed\n"]);
}

/// The file is there and no launch opens the tab again, so reopening it from
/// Recent is the way to the text, and its save is guarded as a launch's is.
#[test]
fn reopening_a_note_whose_text_a_launch_has_shown_answers_it_over_its_file() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path, locked) = refused_in_a_locked_folder(&state, true);
    relaunch_into(&state);
    hand_over(&state, &id, "typed\n");
    close_tab_handing_over(&state, &id, "typed\n");
    assert!(relaunch_into(&state).recovered.is_empty());

    let reopened = reopen_with_its_text(&state, &id).expect("an answer");
    assert_eq!(reopened.unsaved_text, None, "its file was not deleted");
    let answer = serde_json::to_value(&reopened).expect("encode");
    assert_eq!(answer["unsaved_over_file"], "typed\n");

    drop(locked);
    set_read_only(&path, false);
    std::fs::write(&path, "theirs\n").expect("external write");
    hand_over(&state, &id, "typed\n");
    let refused = save_buffer_content_inner(&state, &id, "typed\n").expect_err("it changed");
    assert!(refused.starts_with(ERR_FILE_CHANGED_ON_DISK), "{refused}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs\n");
    assert_eq!(
        journal_count(&state),
        0,
        "the copy beside it holds the text"
    );
}

/// The launch says which files hold the text it could not put where it was
/// typed, newest text first.
#[test]
fn a_restore_names_the_copies_it_wrote() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (twice, twice_path) = open_note_at(&state, &notes.join("Twice.md"), "on disk\n");
    let (same, _) = open_note_at(&state, &notes.join("Same.md"), "already there\n");
    let (removed, _) = open_note_at(&state, &notes.join("Removed.md"), "on disk\n");
    insert_new_note(&state, "fresh", "Fresh");
    hand_over(&state, &same, "already there\n");
    hand_over(&state, "fresh", "the first words\n");
    hand_over(&state, &removed, "typed in a removed note\n");
    close_buffer_inner(&state, &removed).expect("close");
    delete_buffer_inner(&state, &removed).expect("remove from history");
    close_tab_handing_over(&state, &twice, "typed before the close\n");
    assert_eq!(reopen_at(&state, &twice_path), twice);
    hand_over(&state, &twice, "typed after the reopen\n");

    let restored = relaunch(&state);
    let texts_of = |id: &str| -> Vec<String> {
        handed_to_a_tab(&restored, id)
            .copies
            .iter()
            .map(|copy| std::fs::read_to_string(copy).expect("the copy it names"))
            .collect()
    };
    assert_eq!(
        texts_of(&twice),
        vec!["typed after the reopen\n", "typed before the close\n"]
    );
    assert_eq!(texts_of(&removed), vec!["typed in a removed note\n"]);
    for id in [same.as_str(), "fresh"] {
        let restored = handed_to_a_tab(&restored, id);
        assert_eq!(restored.copies, Vec::<String>::new(), "{id}");
        assert!(!restored.not_saved && !restored.removed_on_disk, "{id}");
    }
}

/// A page that loads after the first took what the launch restored: macOS
/// loads a page again in the same process when the one before it died.
fn load_page_again(state: &AppState) -> Vec<RecoveredBuffer> {
    recovered_notes_inner(state)
}

/// What a page is told of note `id`, when it is told of it.
fn told_of(listed: &[RecoveredBuffer], id: &str) -> Option<RecoveredBuffer> {
    listed.iter().find(|note| note.id == id).cloned()
}

/// The page before held text no file does, in tabs that are still open. The
/// next one is told all of it: what its bar says of a file is for it to find
/// out, apart from a file that is gone.
#[test]
fn a_page_that_loads_again_is_told_the_text_its_tabs_hold() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (refused, refused_path) = open_note_at(&state, &notes.join("Refused.md"), "on disk\n");
    let (gone, gone_path) = open_note_at(&state, &notes.join("Gone.md"), "start\n");
    let (closed, closed_path) = open_note_at(&state, &notes.join("Closed.md"), "on disk\n");
    open_note_at(&state, &notes.join("Saved.md"), "saved\n");
    insert_new_note(&state, "fresh", "Fresh");
    assert!(
        recovered_notes_inner(&state).is_empty(),
        "the launch restored nothing"
    );

    for (id, path, text) in [
        (&refused, &refused_path, "typed\n"),
        (&closed, &closed_path, "typed in a closed tab\n"),
    ] {
        set_read_only(path, true);
        save_buffer_content_inner(&state, id, text).expect_err("read-only");
    }
    close_tab_handing_over(&state, &closed, "typed in a closed tab\n");
    delete_outside_jotra(|| std::fs::remove_file(&gone_path));
    state.mark_removed_on_disk(&gone);
    hand_over(&state, &gone, "start, typed\n");
    let locked = LockedFolder::new(&notes);
    save_buffer_content_inner(&state, "fresh", "the first words\n").expect_err("no new file");

    for asked in ["the page after", "one more page"] {
        let listed = load_page_again(&state);
        let of = |id: &str| told_of(&listed, id).unwrap_or_else(|| panic!("{asked}: {id}"));
        assert_eq!(listed.len(), 3, "{asked}: {listed:?}");
        for (id, text) in [
            (refused.as_str(), "typed\n"),
            ("fresh", "the first words\n"),
        ] {
            assert_eq!(of(id).content, text, "{asked}");
            assert!(of(id).not_saved && !of(id).removed_on_disk, "{asked}");
        }
        assert_eq!(of(&gone).content, "start, typed\n", "{asked}");
        assert!(of(&gone).removed_on_disk && !of(&gone).not_saved, "{asked}");
    }
    drop(locked);
    assert_eq!(copy_texts(&notes, "recovered"), Vec::<String>::new());
    assert_eq!(journal_count(&state), 4, "every text is still kept");
}

/// The next page can come up without its answer. Its tab then shows the file,
/// and nothing typed in it is the end of the text it was not shown.
#[test]
fn text_a_page_was_told_of_outlives_the_saves_of_a_page_that_never_showed_it() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Refused.md"), "on disk\n");
    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "a page of notes\n").expect_err("read-only");
    assert!(told_of(&load_page_again(&state), &id).is_some());

    set_read_only(&path, false);
    save_buffer_content_inner(&state, &id, "x\n").expect("the save lands");
    assert_eq!(journal_texts(&state, &id), vec!["a page of notes\n"]);
    relaunch(&state);
    assert_eq!(copy_texts(&notes, "recovered"), vec!["a page of notes\n"]);
}

/// Text typed before its file opened is part of a text, and the next page has no
/// tab to show it in, so it goes to a file of its own.
#[test]
fn a_page_that_loads_again_is_told_which_file_has_what_was_typed_ahead() {
    let dir = TempDir::new().unwrap();
    let elsewhere = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path) = open_note_at(&state, &elsewhere.path().join("Slow.md"), "on disk\n");
    keep_typed_ahead_inner(&state, "part", &id, "typed ahead").expect("kept");

    let listed = load_page_again(&state);
    let told = told_of(&listed, "part").expect("the page is told");
    assert!(!told.not_saved && !told.removed_on_disk, "{told:?}");
    assert_eq!(told.copies.len(), 1, "{told:?}");
    open_file_from_path(&state, &told.copies[0]).expect("the message opens it");
    assert_eq!(
        copy_texts(path.parent().unwrap(), "recovered"),
        vec!["typed ahead"]
    );
    assert!(told_of(&listed, &id).is_none(), "its tab shows the file");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "on disk\n");
    assert_eq!(journal_count(&state), 0);
    assert!(load_page_again(&state).is_empty());
}

/// The page that does show it hands it over, and its next save is the end of
/// it, as of any text a tab holds.
#[test]
fn a_page_that_shows_the_text_it_was_told_of_saves_it() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Refused.md"), "on disk\n");
    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "typed\n").expect_err("read-only");
    let told = told_of(&load_page_again(&state), &id).expect("the page is told");

    hand_over(&state, &id, &told.content);
    set_read_only(&path, false);
    save_buffer_content_inner(&state, &id, "typed on\n").expect("the save lands");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "typed on\n");
    assert_eq!(journal_count(&state), 0);
    assert!(load_page_again(&state).is_empty());
}

/// A save the page before sent can still be on its way to the file, and what
/// the journal holds is settled only when it ends.
#[test]
fn a_page_that_loads_again_waits_for_the_saves_of_the_one_before() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path) = open_note_at(&state, &state.notes_root().join("Slow.md"), "on disk\n");
    hand_over(&state, &id, "typed\n");

    let listed = std::thread::scope(|scope| {
        let record = state.last_disk_hash.lock().expect("the record");
        let saving = scope.spawn(|| save_buffer_content_inner(&state, &id, "typed\n"));
        let began = wait_until(|| state.buffer_writes.outstanding(&id) == 1);
        let asking = scope.spawn(|| load_page_again(&state));
        wait_until(|| state.buffer_writes.outstanding(&id) == 2);
        drop(record);
        saving.join().expect("the save ran").expect("it lands");
        assert!(began, "the save never began");
        asking.join().expect("an answer")
    });
    assert!(listed.is_empty(), "the file holds the text: {listed:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "typed\n");
}

/// One that never ends does not keep the window empty.
#[test]
fn a_page_that_loads_again_does_not_wait_for_a_save_that_never_ends() {
    let dir = TempDir::new().unwrap();
    let state = Arc::new(make_state(&dir));
    let (id, _) = open_note_at(&state, &state.notes_root().join("Hung.md"), "on disk\n");
    hand_over(&state, &id, "typed\n");

    let hung = state.buffer_writes.turn(&id);
    let (answered, answer) = std::sync::mpsc::channel();
    let page = Arc::clone(&state);
    std::thread::spawn(move || {
        let _ = answered.send(load_page_again(&page));
    });
    let listed = answer
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the page waited for the save");
    drop(hung);
    assert_eq!(
        told_of(&listed, &id).expect("the page is told").content,
        "typed\n"
    );
}

/// A copy beside a file outside the folders Jotra opens from is a file nobody
/// picked, so naming it allows opening it, once.
#[test]
fn a_copy_the_launch_names_can_be_opened_outside_the_notes_folder() {
    let dir = TempDir::new().unwrap();
    let elsewhere = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path) = open_note_at(&state, &elsewhere.path().join("hosts"), "on disk\n");
    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "typed\n").expect_err("read-only");
    set_read_only(&path, false);
    *state.recovered_buffers.lock().expect("the list") = relaunch(&state).recovered;

    let listed = recovered_notes_inner(&state);
    let copies = told_of(&listed, &id).expect("the note").copies;
    assert_eq!(copies.len(), 1);
    let opened = open_file_from_path(&state, &copies[0]).expect("the copy opens");
    let doc = opened.doc.expect("a tab");
    assert_eq!(
        read_buffer_content_inner(&state, &doc.id).expect("its text"),
        b"typed\n"
    );
}

/// Cmd+W on the tab of a deleted file, then Cmd+Shift+T: the file is still
/// gone, and the journal has the words the tab held.
#[test]
fn reopening_a_note_whose_file_is_gone_answers_the_text_its_tab_held() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Gone.md"), "text b\n");
    delete_outside_jotra(|| std::fs::remove_file(&path));
    state.mark_removed_on_disk(&id);
    close_tab_handing_over(&state, &id, "text b\ntyped after the delete");

    let reopened = reopen_with_its_text(&state, &id).expect("an answer");
    assert_eq!(
        reopened.unsaved_text.as_deref(),
        Some("text b\ntyped after the delete")
    );
    assert_eq!(reopened.opened.doc.expect("the tab is back").id, id);

    restore_note_file_inner(&state, &id, "text b\ntyped after the delete")
        .expect("put the file back");
    assert_eq!(journal_count(&state), 0, "the text is in its file");
    relaunch(&state);
    assert_eq!(copy_texts(&notes, "recovered"), Vec::<String>::new());
}

/// The same for a note no folder would take a first file for.
#[test]
fn reopening_a_note_that_never_had_a_file_answers_the_text_its_tab_held() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    insert_new_note(&state, "fresh", "Fresh");
    let locked = LockedFolder::new(&state.notes_root());
    save_buffer_content_inner(&state, "fresh", "the first words\n").expect_err("no new file");
    close_tab_handing_over(&state, "fresh", "the first words\n");
    drop(locked);

    let reopened = reopen_with_its_text(&state, "fresh").expect("an answer");
    assert_eq!(reopened.unsaved_text.as_deref(), Some("the first words\n"));
    save_buffer_content_inner(&state, "fresh", "the first words\n").expect("it gets its file");
    assert_eq!(journal_count(&state), 0);
}

/// A tab whose file is there shows the file, and the next launch has the text.
#[test]
fn reopening_a_note_whose_file_is_there_answers_no_text() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path) = open_note_at(&state, &state.notes_root().join("There.md"), "on disk\n");
    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "typed\n").expect_err("read-only");
    close_tab_handing_over(&state, &id, "typed\n");

    let reopened = reopen_with_its_text(&state, &id).expect("an answer");
    set_read_only(&path, false);
    assert_eq!(reopened.unsaved_text, None);
    assert_eq!(journal_texts(&state, &id), vec!["typed\n"]);
}

/// A save stopped over a file that changed sets its text aside beside it. A
/// folder that takes no new file leaves no copy to tell the person of, so the
/// refusal says that apart.
#[test]
fn a_save_stopped_over_a_changed_file_says_when_no_copy_could_be_made() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let folder = state.notes_root().join("Locked");
    std::fs::create_dir_all(&folder).expect("folder");
    let (id, path) = open_note_at(&state, &folder.join("Note.md"), "on disk\n");
    std::fs::write(&path, "theirs\n").expect("external write");

    let locked = LockedFolder::new(&folder);
    let refused = save_buffer_content_inner(&state, &id, "mine\n").expect_err("it changed");
    drop(locked);
    assert!(refused.starts_with(ERR_FILE_CHANGED_NO_COPY), "{refused}");
    assert_eq!(journaled(&state, &id).as_deref(), Some("mine\n"));

    let refused = save_buffer_content_inner(&state, &id, "mine\n").expect_err("it changed");
    assert!(refused.starts_with(ERR_FILE_CHANGED_ON_DISK), "{refused}");
    assert_eq!(copy_texts(&folder, "conflict"), vec!["mine\n"]);
    assert_eq!(journaled(&state, &id), None, "the copy holds the text");
}

/// Text whose note is gone from the history goes to the notes folder when the
/// folder of its file takes no new one.
#[test]
fn removed_text_whose_folder_takes_no_file_goes_to_the_notes_folder() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, _, locked) = refused_in_a_locked_folder(&state, true);
    delete_buffer_inner(&state, &id).expect("remove from history");

    let restored = relaunch(&state);
    drop(locked);
    assert_eq!(copy_texts(&notes, "recovered"), vec!["typed\n"]);
    assert_eq!(handed_to_a_tab(&restored, &id).copies.len(), 1);
    assert_eq!(journal_count(&state), 0);
}

/// A tab whose file never opened holds what was typed for it. Over that file it
/// would stand for the whole text, so the next launch writes it beside.
#[test]
fn what_was_typed_before_a_file_opened_gets_a_file_of_its_own_at_the_next_launch() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Slow.md"), "on disk\n");
    keep_typed_ahead_inner(&state, "part", &id, "typed").expect("kept");
    keep_typed_ahead_inner(&state, "part", &id, "typed ahead").expect("kept");

    let restored = relaunch(&state);
    assert_eq!(copy_texts(&notes, "recovered"), vec!["typed ahead"]);
    assert_eq!(handed_to_a_tab(&restored, "part").copies.len(), 1);
    assert_eq!(restored.recovered.len(), 1, "its tab shows the file");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "on disk\n");
    assert_eq!(journal_count(&state), 0);
}

/// The text of a tab whose file never opened was most likely typed for a share
/// that stopped answering, and the next launch finds it no better.
#[cfg(unix)]
#[test]
fn text_with_no_tab_goes_to_the_notes_folder_while_its_file_does_not_answer() {
    let dir = TempDir::new().unwrap();
    let share = TempDir::new().unwrap();
    let state = Arc::new(make_state(&dir));
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &share.path().join("Slow.md"), "on disk\n");
    keep_typed_ahead_inner(&state, "part", &id, "typed ahead").expect("kept");

    let stopped = jotra_core::notes::containment::lookup::stop_answering(path.parent().unwrap());
    let restored = restored_in_time(&state);
    drop(stopped);
    let (restored, _) = restored.expect("the launch waited for the share");
    assert_eq!(copy_texts(&notes, "recovered"), vec!["typed ahead"]);
    assert_eq!(handed_to_a_tab(&restored, "part").copies.len(), 1);
    assert_eq!(journal_count(&state), 0);
}

/// The one thing a launch or a page is told of `text`, which has a tab of its own
/// under the bar that offers Save As….
fn opened_for(listed: &[RecoveredBuffer], text: &str) -> RecoveredBuffer {
    let mut with_text = listed.iter().filter(|note| note.content == text);
    let opened = with_text
        .next()
        .unwrap_or_else(|| panic!("nothing is said of {text:?}: {listed:?}"))
        .clone();
    assert!(with_text.next().is_none(), "{text:?} is listed twice");
    assert!(opened.removed_on_disk && !opened.not_saved, "{opened:?}");
    assert!(opened.copies.is_empty(), "{opened:?}");
    opened
}

/// Text with no note to go back to is on screen when no folder takes a file for
/// it, and gets its file once one does.
#[test]
fn text_with_no_note_gets_a_tab_of_its_own_when_no_folder_takes_a_file() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (slow, path) = open_note_at(&state, &notes.join("Slow.md"), "on disk\n");
    keep_typed_ahead_inner(&state, "part", &slow, "typed ahead").expect("kept");
    keep_typed_ahead_inner(&state, "another", "no row yet", "typed anew").expect("kept");
    let locked = LockedFolder::new(&notes);

    let first = relaunch_into(&state);
    assert_eq!(first.recovered.len(), 2, "{:?}", first.recovered);
    let today = jotra_core::notes::date_stem(chrono::Utc::now());
    let mut opened = Vec::new();
    for (text, file) in [("typed ahead", "Slow"), ("typed anew", today.as_str())] {
        let tab = opened_for(&first.recovered, text);
        let named = tab.unmade_file.clone().expect("the bar names its file");
        assert!(
            named.name.starts_with(&format!("{file} (recovered ")),
            "{named:?}"
        );
        assert_eq!(named, unmade(&state, title_of(&state, &tab.id).as_str()));
        assert!(!is_closed(&state, &tab.id));
        assert_eq!(row_path(&state, &tab.id), None);
        assert_eq!(journal_texts(&state, &tab.id), vec![text]);
        hand_over(&state, &tab.id, text);
        opened.push((tab.id, text, file));
    }
    assert_eq!(journal_count(&state), 2, "each text is kept once");

    let second = relaunch_into(&state);
    assert_eq!(second.recovered.len(), 2, "its tab comes up, not one more");
    for (id, text, _) in &opened {
        assert_eq!(handed_to_a_tab(&second, id).content, *text);
    }

    drop(locked);
    relaunch(&state);
    for (id, text, file) in &opened {
        let own = PathBuf::from(row_path(&state, id).expect("the folder takes its file"));
        let name = own.file_name().expect("a name").to_string_lossy();
        assert!(name.starts_with(&format!("{file} (recovered ")), "{name}");
        assert_eq!(std::fs::read_to_string(&own).unwrap(), *text);
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "on disk\n");
    assert_eq!(journal_count(&state), 0);
}

/// Every text of a note taken out of Recent is one nothing else shows, so each
/// gets a tab, and a tab that is closed again stays closed.
#[test]
fn every_text_of_a_removed_note_gets_a_tab_once() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, _, folder) = refused_in_a_locked_folder(&state, true);
    state.store.lock().unwrap().restore(&id).expect("reopen");
    save_buffer_content_inner(&state, &id, "typed after the reopen\n").expect_err("read-only");
    close_tab_handing_over(&state, &id, "typed after the reopen\n");
    delete_buffer_inner(&state, &id).expect("remove from history");
    let locked = LockedFolder::new(&notes);

    let restored = relaunch_into(&state);
    assert_eq!(restored.recovered.len(), 2, "{:?}", restored.recovered);
    for text in ["typed\n", "typed after the reopen\n"] {
        let tab = opened_for(&restored.recovered, text);
        assert_ne!(tab.id, id, "the note it was typed in is gone");
        hand_over(&state, &tab.id, text);
        close_tab_handing_over(&state, &tab.id, text);
    }
    assert!(relaunch(&state).recovered.is_empty());
    assert_eq!(journal_count(&state), 2, "every text is still kept");
    drop((locked, folder));
}

/// The notes folder is on a share that stopped answering.
#[cfg(unix)]
#[test]
fn text_with_no_note_gets_a_tab_of_its_own_while_the_notes_folder_does_not_answer() {
    let dir = TempDir::new().unwrap();
    let state = Arc::new(make_state(&dir));
    let notes = state.notes_root();
    keep_typed_ahead_inner(&state, "part", "no row yet", "typed ahead").expect("kept");

    let stopped = jotra_core::notes::containment::lookup::stop_answering(&notes);
    let restored = restored_in_time(&state);
    drop(stopped);
    let (restored, _) = restored.expect("the launch waited for the share");
    let tab = opened_for(&restored.recovered, "typed ahead");
    assert!(is_last_open_tab(&state, &tab.id));
    assert_eq!(journal_texts(&state, &tab.id), vec!["typed ahead"]);
}

/// A page that loads again has listed its tabs by the time it asks, so it is told
/// the row of the one opened for the text.
#[test]
fn a_page_that_loads_again_is_given_a_tab_for_text_no_folder_takes() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (slow, _) = open_note_at(&state, &notes.join("Slow.md"), "on disk\n");
    keep_typed_ahead_inner(&state, "part", &slow, "typed ahead").expect("kept");

    let locked = LockedFolder::new(&notes);
    let listed = load_page_again(&state);
    assert_eq!(listed.len(), 1, "{listed:?}");
    let tab = opened_for(&listed, "typed ahead");
    assert!(is_last_open_tab(&state, &tab.id));
    let row = state.store.lock().unwrap().get(&tab.id).expect("its row");
    assert_eq!(
        serde_json::to_value(&tab).expect("encode")["tab"],
        serde_json::to_value(&row).expect("encode")
    );

    let next = load_page_again(&state);
    assert_eq!(next.len(), 1, "the next page shows the same tab: {next:?}");
    assert_eq!(
        told_of(&next, &tab.id).expect("its tab").content,
        "typed ahead"
    );
    drop(locked);
    hand_over(&state, &tab.id, "typed ahead");
    save_buffer_content_inner(&state, &tab.id, "typed ahead").expect("the folder takes its file");
    let own = row_path(&state, &tab.id).expect("its file");
    assert_eq!(std::fs::read_to_string(own).unwrap(), "typed ahead");
    assert_eq!(journal_count(&state), 0);
}

/// A note that is read-only by now has a tab that takes no text, so its text goes
/// where the text of a removed one does.
#[test]
fn text_whose_note_is_read_only_by_now_is_not_left_in_the_journal() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let mut ids = Vec::new();
    for name in ["Copied.md", "Shown.md"] {
        let (id, _) = open_note_at(&state, &notes.join(name), "on disk\n");
        hand_over(&state, &id, &format!("typed in {name}"));
        let store = state.store.lock().unwrap();
        store.set_read_only(&id, true).expect("read-only");
        drop(store);
        if name == "Copied.md" {
            let restored = relaunch(&state);
            assert_eq!(handed_to_a_tab(&restored, &id).copies.len(), 1);
            assert_eq!(copy_texts(&notes, "recovered"), vec!["typed in Copied.md"]);
            assert_eq!(journal_count(&state), 0);
        }
        ids.push(id);
    }

    let locked = LockedFolder::new(&notes);
    let restored = relaunch(&state);
    drop(locked);
    assert_eq!(restored.recovered.len(), 1, "{:?}", restored.recovered);
    let tab = opened_for(&restored.recovered, "typed in Shown.md");
    assert!(!ids.contains(&tab.id), "the note's own tab takes no text");
}

/// What the tab of note `id` is called.
fn title_of(state: &AppState, id: &str) -> String {
    let row = state.store.lock().expect("store").get(id);
    row.expect("the note's row").title
}

/// Closes note `id`'s tab the way Cmd+W does after a save the guard refused:
/// the row is closed first, then the frontend hands over the text only it
/// still holds (`forgetClosed`, `keepUnsavedForRecovery`).
fn close_tab_handing_over(state: &AppState, id: &str, text: &str) {
    close_buffer_inner(state, id).expect("close the tab");
    record_unsaved_notes_inner(
        state,
        vec![UnsavedNote {
            id: id.to_string(),
            content: text.to_string(),
        }],
    )
    .expect("hand the text over");
}

/// Opens the file at `path` again through the command layer, which brings
/// back the closed note's row, and returns the note's id.
fn reopen_at(state: &AppState, path: &Path) -> String {
    let canonical = path.to_string_lossy().into_owned();
    state.authorized_paths.record_for_open(canonical.clone());
    open_file_from_path(state, &canonical)
        .expect("open")
        .doc
        .expect("the file opened")
        .id
}

/// What the next launch does with the journal, run against this state's store.
fn relaunch(state: &AppState) -> RestoredText {
    let store = state.store.lock().expect("store");
    restore_unsaved_text(&store, &state.notes_root(), state.default_extension())
}

/// The text of every dated copy labelled `label` in `dir`, sorted.
fn copy_texts(dir: &Path, label: &str) -> Vec<String> {
    let mut texts: Vec<String> = dated_copies(dir, label)
        .iter()
        .map(|path| std::fs::read_to_string(path).expect("read the copy"))
        .collect();
    texts.sort();
    texts
}

/// Every text the journal holds for `id`, oldest first.
fn journal_texts(state: &AppState, id: &str) -> Vec<String> {
    state
        .store
        .lock()
        .expect("store")
        .unsaved_text()
        .expect("read the journal")
        .entries
        .into_iter()
        .filter(|entry| entry.buffer_id == id)
        .map(|entry| entry.text)
        .collect()
}

fn journal_count(state: &AppState) -> usize {
    state
        .store
        .lock()
        .expect("store")
        .unsaved_text_count()
        .expect("count the journal")
}

/// Cmd+W after a read-only refusal closes the tab without asking, because
/// that refusal is not retried, and hands its text over. The note reopened
/// later in the session shows its file, so none of the reopened tab's saves
/// carries that text.
#[test]
fn text_a_closed_tab_handed_over_survives_a_reopen_and_a_save_that_lands() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Shared.md"), "on disk\n");

    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "typed before the close\n").expect_err("read-only");
    close_tab_handing_over(&state, &id, "typed before the close\n");

    set_read_only(&path, false);
    assert_eq!(
        reopen_at(&state, &path),
        id,
        "the reopen brings the row back"
    );
    save_buffer_content_inner(&state, &id, "on disk\ntyped after the reopen\n")
        .expect("the save lands");

    let restored = relaunch(&state);
    assert_eq!(
        copy_texts(&notes, "recovered"),
        vec!["typed before the close\n"],
        "the text typed before the close is on disk after the launch"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "on disk\ntyped after the reopen\n"
    );
    assert_eq!(restored.recovered.len(), 1);
    assert_eq!(journal_count(&state), 0);
}

/// The same close and reopen with the file still read-only. The reopened
/// tab's refused save is text of its own, kept beside what the closed tab
/// handed over rather than in place of it.
#[test]
fn a_refused_save_after_a_reopen_keeps_the_text_an_earlier_tab_handed_over() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Shared.md"), "on disk\n");

    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "typed before the close\n").expect_err("read-only");
    close_tab_handing_over(&state, &id, "typed before the close\n");

    assert_eq!(
        reopen_at(&state, &path),
        id,
        "the reopen brings the row back"
    );
    save_buffer_content_inner(&state, &id, "on disk\ntyped after the reopen\n")
        .expect_err("still read-only");
    set_read_only(&path, false);

    relaunch(&state);
    assert_eq!(
        copy_texts(&notes, "recovered"),
        vec![
            "on disk\ntyped after the reopen\n",
            "typed before the close\n"
        ],
        "both texts are on disk after the launch"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "on disk\n");
    assert_eq!(journal_count(&state), 0);
}

/// A tab that never came to hold the text a launch handed to it shows its file,
/// so none of that tab's saves carries the text either.
#[test]
fn text_a_launch_could_not_write_survives_a_save_of_its_note() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let folder = state.notes_root().join("Locked");
    std::fs::create_dir_all(&folder).expect("folder");
    let (id, path) = open_note_at(&state, &folder.join("Note.md"), "on disk\n");
    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "typed\n").expect_err("read-only");
    set_read_only(&path, false);

    // The file holds other text, so the launch writes beside it, and the
    // folder takes no new file.
    let locked = LockedFolder::new(&folder);
    let first = relaunch(&state);
    drop(locked);
    assert!(
        handed_to_a_tab(&first, &id).not_saved,
        "nothing was restored"
    );

    save_buffer_content_inner(&state, &id, "on disk\ntyped after the launch\n")
        .expect("the save lands");

    relaunch(&state);
    assert_eq!(
        copy_texts(&folder, "recovered"),
        vec!["typed\n"],
        "the text the first launch could not write is on disk after the next"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "on disk\ntyped after the launch\n"
    );
    assert_eq!(journal_count(&state), 0);
}

/// Text kept for a note whose file was deleted outside Jotra, with the note's
/// tab closed. The file comes back, the person opens it, and the tab shows
/// what came back.
#[test]
fn text_kept_for_a_deleted_file_survives_its_return_a_reopen_and_a_save() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Gone.md"), "on disk\n");

    delete_outside_jotra(|| std::fs::remove_file(&path));
    state.mark_removed_on_disk(&id);
    save_buffer_content_inner(&state, &id, "typed after it went\n")
        .expect_err("a deleted file is not recreated by a keystroke");
    close_tab_handing_over(&state, &id, "typed after it went\n");

    let first = relaunch(&state);
    let offered: Vec<_> = first.recovered.iter().filter(|buf| buf.id == id).collect();
    assert_eq!(offered.len(), 1);
    assert!(offered[0].removed_on_disk);
    assert_eq!(offered[0].content, "typed after it went\n");

    std::fs::write(&path, "back from the trash\n").expect("the file comes back");
    assert_eq!(
        reopen_at(&state, &path),
        id,
        "the reopen brings the row back"
    );
    save_buffer_content_inner(&state, &id, "back from the trash\nedited\n")
        .expect("the save lands");

    relaunch(&state);
    assert_eq!(
        copy_texts(&notes, "recovered"),
        vec!["typed after it went\n"],
        "the text kept while the file was gone is on disk after the launch"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "back from the trash\nedited\n"
    );
    assert_eq!(journal_count(&state), 0);
}

/// "Close and lose changes" on the reopened tab loses the text that tab held.
/// What the earlier tab handed over was never in it.
#[test]
fn losing_a_reopened_tabs_changes_keeps_what_an_earlier_tab_handed_over() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Shared.md"), "on disk\n");

    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "typed before the close\n").expect_err("read-only");
    close_tab_handing_over(&state, &id, "typed before the close\n");

    assert_eq!(
        reopen_at(&state, &path),
        id,
        "the reopen brings the row back"
    );
    save_buffer_content_inner(&state, &id, "on disk\ntyped after the reopen\n")
        .expect_err("still read-only");
    discard_unsaved_text_inner(&state, std::slice::from_ref(&id)).expect("discard");
    close_buffer_inner(&state, &id).expect("close");
    set_read_only(&path, false);

    relaunch(&state);
    assert_eq!(
        copy_texts(&notes, "recovered"),
        vec!["typed before the close\n"]
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "on disk\n");
    assert_eq!(journal_count(&state), 0);
}

/// Two texts kept for a note whose file is gone: the one a closed tab handed
/// over, and the one the tab the history list brought back could not save.
/// The tab is handed the newer, which "Put the file back" writes. The older is
/// still kept, and goes beside the file at the next launch.
#[test]
fn a_note_whose_file_is_gone_gets_its_newest_text_and_keeps_the_older() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Gone.md"), "on disk\n");

    delete_outside_jotra(|| std::fs::remove_file(&path));
    state.mark_removed_on_disk(&id);
    save_buffer_content_inner(&state, &id, "typed before the close\n")
        .expect_err("a deleted file is not recreated by a keystroke");
    close_tab_handing_over(&state, &id, "typed before the close\n");

    // The history list brings the row back (`restore_buffer`), and the file
    // is still gone.
    state.store.lock().unwrap().restore(&id).expect("reopen");
    state.mark_removed_on_disk(&id);
    save_buffer_content_inner(&state, &id, "typed after the reopen\n")
        .expect_err("a deleted file is not recreated by a keystroke");

    let first = relaunch(&state);
    let offered: Vec<_> = first.recovered.iter().filter(|buf| buf.id == id).collect();
    assert_eq!(offered.len(), 1, "the tab is handed one text");
    assert!(offered[0].removed_on_disk);
    assert_eq!(
        offered[0].unmade_file, None,
        "a deleted file is named as deleted"
    );
    assert_eq!(offered[0].content, "typed after the reopen\n");
    assert_eq!(
        journal_texts(&state, &id),
        vec!["typed before the close\n", "typed after the reopen\n"],
        "both texts are kept"
    );

    restore_note_file_inner(&state, &id, "typed after the reopen\n").expect("put the file back");
    assert_eq!(
        journal_texts(&state, &id),
        vec!["typed before the close\n"],
        "putting the file back settles the text the tab was handed"
    );

    relaunch(&state);
    assert_eq!(
        copy_texts(&notes, "recovered"),
        vec!["typed before the close\n"]
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "typed after the reopen\n"
    );
    assert_eq!(journal_count(&state), 0);
}

/// Every note is tried, and the call fails once the rest are kept, so the
/// editor keeps its own copy of the text the journal could not take.
#[test]
fn a_handover_that_cannot_keep_one_notes_text_keeps_the_rest_and_fails() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (kept, _) = open_note_at(&state, &notes.join("Kept.md"), "on disk\n");
    let (refused, _) = open_note_at(&state, &notes.join("Refused.md"), "on disk\n");
    let conn = open_database(&dir.path().join("jotra.db")).expect("open db");
    conn.execute_batch(&format!(
        "CREATE TRIGGER refuse_one BEFORE INSERT ON unsaved_text
         WHEN NEW.buffer_id = '{refused}'
         BEGIN SELECT RAISE(ABORT, 'the journal refuses this note'); END;"
    ))
    .expect("make the journal refuse one note");

    let error = record_unsaved_notes_inner(
        &state,
        vec![
            UnsavedNote {
                id: refused.clone(),
                content: "not kept\n".to_string(),
            },
            UnsavedNote {
                id: kept.clone(),
                content: "kept\n".to_string(),
            },
        ],
    )
    .expect_err("one note's text could not be kept");
    assert!(error.starts_with(ERR_WRITE_FAILED), "{error}");
    assert!(error.contains("1 of 2"), "{error}");
    assert_eq!(
        journal_texts(&state, &kept),
        vec!["kept\n"],
        "the note after the one that failed is still tried"
    );
    assert!(journal_texts(&state, &refused).is_empty());
}

/// "Remove from history" deletes the note's row and leaves the text its tab
/// handed over: an entry keeps its own lifetime, and the next launch writes
/// it beside the file it was typed for (ADR-044 §3).
#[test]
fn text_whose_history_row_was_removed_comes_back_at_the_next_launch() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Removed.md"), "on disk\n");

    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "typed before the close\n").expect_err("read-only");
    close_tab_handing_over(&state, &id, "typed before the close\n");
    set_read_only(&path, false);
    delete_buffer_inner(&state, &id).expect("remove the note from history");
    assert_eq!(
        journal_texts(&state, &id),
        vec!["typed before the close\n"],
        "deleting the row leaves the text"
    );

    let restored = relaunch(&state);
    assert_eq!(
        copy_texts(&notes, "recovered"),
        vec!["typed before the close\n"],
        "the text is on disk beside the file after the launch"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "on disk\n");
    assert_eq!(restored.recovered.len(), 1, "the toast counts it");
    assert!(!restored.recovered[0].removed_on_disk);
    assert_eq!(journal_count(&state), 0);
}

/// The same for a note that never had a file: there is no file to write
/// beside, so the launch gives the text a file of its own in the notes
/// folder.
#[test]
fn text_of_a_note_with_no_file_whose_row_was_removed_gets_a_file_of_its_own() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    insert_new_note(&state, "fresh", "jotra-1760000000000");
    state
        .store
        .lock()
        .unwrap()
        .record_unsaved_text("fresh", "the only copy\n", chrono::Utc::now())
        .expect("journal");
    close_buffer_inner(&state, "fresh").expect("close the tab");
    delete_buffer_inner(&state, "fresh").expect("remove the note from history");

    let restored = relaunch(&state);
    let written: Vec<String> = std::fs::read_dir(&notes)
        .expect("read_dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .map(|path| std::fs::read_to_string(path).expect("read the file"))
        .collect();
    assert_eq!(written, vec!["the only copy\n"]);
    assert_eq!(restored.recovered.len(), 1);
    assert_eq!(journal_count(&state), 0);
}

/// A save the guard stopped wrote its text beside the note, and the tab still
/// holds that text when it closes or Jotra quits. The dated copy already holds
/// it, so the handover keeps nothing and the next launch writes no second
/// copy. Text the copy does not hold is kept as before (ADR-033 §15).
#[test]
fn text_a_dated_copy_already_holds_is_not_handed_over_again() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Shared.md"), "on disk\n");
    std::fs::write(&path, "what a sync client delivered\n").expect("external write");
    let refused = save_buffer_content_inner(&state, &id, "typed\n")
        .expect_err("the guard stops a write over a change Jotra never read");
    assert!(refused.starts_with(ERR_FILE_CHANGED_ON_DISK), "{refused}");
    assert_eq!(copy_texts(&notes, "conflict"), vec!["typed\n"]);
    let (other, _) = open_note_at(&state, &notes.join("Other.md"), "other\n");

    record_unsaved_notes_inner(
        &state,
        vec![
            UnsavedNote {
                id: id.clone(),
                content: "typed\n".to_string(),
            },
            UnsavedNote {
                id: other.clone(),
                content: "held for the other\n".to_string(),
            },
        ],
    )
    .expect("hand the text over");
    assert_eq!(
        journaled(&state, &id),
        None,
        "the dated copy holds this text"
    );
    assert_eq!(
        journaled(&state, &other).as_deref(),
        Some("held for the other\n")
    );

    relaunch(&state);
    assert_eq!(
        copy_texts(&notes, "recovered"),
        vec!["held for the other\n"],
        "no second copy of the text the guard set aside"
    );
    assert_eq!(copy_texts(&notes, "conflict"), vec!["typed\n"]);

    record_unsaved_notes_inner(
        &state,
        vec![UnsavedNote {
            id: id.clone(),
            content: "typed\nand more\n".to_string(),
        }],
    )
    .expect("hand the text over");
    assert_eq!(
        journaled(&state, &id).as_deref(),
        Some("typed\nand more\n"),
        "text typed after the copy is kept"
    );
}

/// Two texts of one note come back as two copies, and the launch counts the
/// note once: the toast counts notes, not texts (ADR-044 §4).
#[test]
fn a_note_restored_from_two_texts_counts_once() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Twice.md"), "on disk\n");

    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "typed before the close\n").expect_err("read-only");
    close_tab_handing_over(&state, &id, "typed before the close\n");
    assert_eq!(reopen_at(&state, &path), id);
    save_buffer_content_inner(&state, &id, "on disk\ntyped after the reopen\n")
        .expect_err("still read-only");
    set_read_only(&path, false);

    let restored = relaunch(&state);
    assert_eq!(copy_texts(&notes, "recovered").len(), 2);
    let counted: Vec<&str> = restored
        .recovered
        .iter()
        .filter(|note| !note.removed_on_disk)
        .map(|note| note.id.as_str())
        .collect();
    assert_eq!(counted, vec![id.as_str()]);
    assert_eq!(journal_count(&state), 0);
}

/// A path outside the notes folder, resolved the way the save panel's answer
/// is ([`jotra_tauri_lib::commands::file::pick_note_save_path`]).
fn chosen_path(dir: &Path) -> String {
    resolve_for_containment(dir).expect("the chosen path resolves")
}

/// "Save As…" on the bar of a note whose first file could not be made: the
/// place the person picked takes the text, the row names it, and the journal
/// entry clears. A place nobody picked is refused and changes nothing.
#[test]
fn save_as_gives_a_note_with_no_file_its_first_file_where_the_person_chose() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    insert_new_note(&state, "fresh", "Fresh");
    state
        .store
        .lock()
        .unwrap()
        .record_unsaved_text("fresh", "the first words", chrono::Utc::now())
        .expect("journal");
    let elsewhere = dir.path().join("Elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("folder");
    let chosen = chosen_path(&elsewhere.join("Chosen.txt"));

    save_note_to_inner(&state, "fresh", "the first words", &chosen)
        .expect_err("a place outside the notes folder nobody picked");
    assert_eq!(row_path(&state, "fresh"), None);
    assert!(!Path::new(&chosen).exists());
    assert_eq!(
        journaled(&state, "fresh").as_deref(),
        Some("the first words")
    );

    state.authorized_paths.record_blessed_source(chosen.clone());
    let disk_hash = save_note_to_inner(&state, "fresh", "the first words", &chosen)
        .expect("the place the person picked takes the text");
    assert!(disk_hash.is_some());
    assert_eq!(std::fs::read_to_string(&chosen).unwrap(), "the first words");
    assert_eq!(row_path(&state, "fresh").as_deref(), Some(chosen.as_str()));
    assert_eq!(journaled(&state, "fresh"), None);

    let second = chosen_path(&elsewhere.join("Second.txt"));
    state.authorized_paths.record_blessed_source(second.clone());
    save_note_to_inner(&state, "fresh", "more words", &second)
        .expect_err("a note that has a file is not given a second one");
    assert_eq!(row_path(&state, "fresh").as_deref(), Some(chosen.as_str()));
    assert!(!Path::new(&second).exists());
}

/// The save panel asks before a file is replaced, so a file at the chosen
/// place is one the person chose to replace.
#[test]
fn save_as_over_a_file_the_person_chose_to_replace_lands() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    insert_new_note(&state, "fresh", "Fresh");
    let elsewhere = dir.path().join("Elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("folder");
    std::fs::write(elsewhere.join("Old.txt"), "what the file held\n").expect("write");
    let chosen = chosen_path(&elsewhere.join("Old.txt"));
    state.authorized_paths.record_blessed_source(chosen.clone());

    save_note_to_inner(&state, "fresh", "the first words", &chosen).expect("replaced");
    assert_eq!(std::fs::read_to_string(&chosen).unwrap(), "the first words");
    assert_eq!(row_path(&state, "fresh").as_deref(), Some(chosen.as_str()));
    assert!(
        dated_copies(&elsewhere, "conflict").is_empty(),
        "Jotra held no record of the file, so the guard let the write land"
    );
}

/// A file another tab has open stays that tab's: Save As does not give a
/// second note the same file.
#[test]
fn save_as_does_not_take_a_file_another_tab_has_open() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (_, open_path) = open_note_at(&state, &notes.join("Open.md"), "the open tab's text\n");
    insert_new_note(&state, "fresh", "Fresh");
    state
        .store
        .lock()
        .unwrap()
        .record_unsaved_text("fresh", "the first words", chrono::Utc::now())
        .expect("journal");

    let refused = save_note_to_inner(
        &state,
        "fresh",
        "the first words",
        &open_path.to_string_lossy(),
    )
    .expect_err("a file another tab has open is not replaced");
    assert!(refused.starts_with(ERR_WRITE_FAILED), "{refused}");
    assert_eq!(row_path(&state, "fresh"), None);
    assert_eq!(
        std::fs::read_to_string(&open_path).unwrap(),
        "the open tab's text\n"
    );
    assert_eq!(
        journaled(&state, "fresh").as_deref(),
        Some("the first words")
    );
}

/// "Save As…" on the bar of a save that failed: the text goes to the place the
/// person picked in its file's own line endings, as a file that can be opened
/// from there. The note keeps its file and its text stays in the journal.
#[test]
fn a_copy_goes_where_the_person_picked_when_the_folder_refuses_every_write() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Plan.log"), "on disk\r\n");
    let elsewhere = dir.path().join("Elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("folder");
    let folder = LockedFolder::new(path.parent().expect("a folder"));
    save_buffer_content_inner(&state, &id, "on disk\ntyped\n").expect_err("a locked folder");

    assert_eq!(suggest_copy_name(&state, &id).expect("a name"), "Plan.log");
    let written = save_note_copy_to_inner(
        &state,
        &id,
        "on disk\ntyped\n",
        &elsewhere.join("Picked.log"),
    )
    .expect("the place the person picked takes the text");
    drop(folder);

    assert_eq!(
        std::fs::read_to_string(elsewhere.join("Picked.log")).unwrap(),
        "on disk\r\ntyped\r\n"
    );
    assert_eq!(
        row_path(&state, &id).as_deref(),
        Some(path.to_string_lossy().as_ref())
    );
    assert_eq!(
        journaled(&state, &id).as_deref(),
        Some("on disk\ntyped\n"),
        "the note's own file still lacks the text"
    );
    let opened = open_file_from_path(&state, &written).expect("the copy opens");
    assert_ne!(opened.doc.expect("a tab").id, id);
}

/// The save panel asks before a file is replaced, and what it held stays as a
/// version when the notes folder has it. A file a tab shows is never written
/// under that tab, the note's own included.
#[test]
fn a_copy_replaces_the_file_picked_but_never_one_a_tab_shows() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Plan.md"), "on disk\n");
    let (_, other) = open_note_at(&state, &notes.join("Other.md"), "another tab\n");
    std::fs::write(notes.join("Old.md"), "what the file held\n").expect("write");

    save_note_copy_to_inner(&state, &id, "typed\n", &notes.join("Old.md")).expect("replaced");
    assert_eq!(
        std::fs::read_to_string(notes.join("Old.md")).unwrap(),
        "typed\n"
    );
    assert!(dated_copies(&notes, "conflict").is_empty());

    for shown in [&path, &other] {
        let before = std::fs::read_to_string(shown).unwrap();
        let refused = save_note_copy_to_inner(&state, &id, "typed\n", shown)
            .expect_err("a file in a tab is not written under it");
        let name = shown.file_name().unwrap().to_string_lossy();
        assert_eq!(
            refused,
            format!("Pick another name: \"{name}\" is open in a tab.")
        );
        assert_eq!(std::fs::read_to_string(shown).unwrap(), before);
    }
}

/// Characters the file's own encoding has no bytes for are what stopped the
/// save, so the copy of that text is UTF-8.
#[test]
fn a_copy_of_text_its_encoding_cannot_hold_is_utf8() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let legacy = dir.path().join("Legacy.txt");
    std::fs::write(&legacy, b"caf\xe9 au lait, na\xefve, d\xe9j\xe0 vu\r\n").expect("write");
    let canonical = canonicalize_for_authorization(&legacy).expect("canonical");
    state.authorized_paths.record_for_open(canonical.clone());
    let id = open_file_from_path(&state, &canonical)
        .expect("open")
        .doc
        .expect("a tab")
        .id;
    let in_its_encoding = dir.path().join("Same.txt");
    save_note_copy_to_inner(&state, &id, "caf\u{e9}\n", &in_its_encoding).expect("a copy");
    assert_eq!(std::fs::read(&in_its_encoding).unwrap(), b"caf\xe9\r\n");

    let in_utf8 = dir.path().join("Wide.txt");
    save_note_copy_to_inner(&state, &id, "caf\u{e9} \u{4e2d}\n", &in_utf8).expect("a copy");
    assert_eq!(
        std::fs::read_to_string(&in_utf8).unwrap(),
        "caf\u{e9} \u{4e2d}\r\n"
    );
}

/// A write to the chosen place that does not land leaves the note as it was:
/// no file on its row, its text in the journal, and a file the person meant
/// to replace untouched.
#[test]
fn save_as_that_does_not_land_takes_the_chosen_path_back() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    insert_new_note(&state, "fresh", "Fresh");
    state
        .store
        .lock()
        .unwrap()
        .record_unsaved_text("fresh", "the first words", chrono::Utc::now())
        .expect("journal");

    let gone = chosen_path(&dir.path().join("Gone").join("Chosen.txt"));
    state.authorized_paths.record_blessed_source(gone.clone());
    save_note_to_inner(&state, "fresh", "the first words", &gone)
        .expect_err("a folder that is not there takes no file");
    assert_eq!(row_path(&state, "fresh"), None);

    let elsewhere = dir.path().join("Elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("folder");
    std::fs::write(elsewhere.join("Locked.txt"), "what the file held\n").expect("write");
    let locked = chosen_path(&elsewhere.join("Locked.txt"));
    set_read_only(Path::new(&locked), true);
    state.authorized_paths.record_blessed_source(locked.clone());
    let refused = save_note_to_inner(&state, "fresh", "the first words", &locked)
        .expect_err("a read-only file is not replaced");
    assert!(refused.starts_with(ERR_READ_ONLY_DESTINATION), "{refused}");
    set_read_only(Path::new(&locked), false);
    assert_eq!(row_path(&state, "fresh"), None);
    assert_eq!(
        std::fs::read_to_string(&locked).unwrap(),
        "what the file held\n"
    );
    assert_eq!(
        journaled(&state, "fresh").as_deref(),
        Some("the first words")
    );
}

/// Another spelling of a file is that file: Save As resolves the path it is
/// given before it compares it with the open tabs, so a file another tab has
/// open is refused however it is spelled, and a note given a file records the
/// resolved spelling.
#[test]
fn save_as_takes_another_spelling_of_a_path_as_that_file() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (_, open_path) = open_note_at(&state, &notes.join("Open.md"), "the open tab's text\n");
    std::fs::create_dir_all(notes.join("sub")).expect("folder");
    insert_new_note(&state, "fresh", "Fresh");
    state
        .store
        .lock()
        .unwrap()
        .record_unsaved_text("fresh", "the first words", chrono::Utc::now())
        .expect("journal");

    let open_respelled = notes.join("sub").join("..").join("Open.md");
    let refused = save_note_to_inner(
        &state,
        "fresh",
        "the first words",
        &open_respelled.to_string_lossy(),
    )
    .expect_err("a file another tab has open is not replaced");
    assert!(refused.starts_with(ERR_WRITE_FAILED), "{refused}");
    assert_eq!(
        std::fs::read_to_string(&open_path).unwrap(),
        "the open tab's text\n"
    );
    assert_eq!(row_path(&state, "fresh"), None);
    assert_eq!(
        journaled(&state, "fresh").as_deref(),
        Some("the first words")
    );

    let free_respelled = notes.join("sub").join("..").join("Free.md");
    save_note_to_inner(
        &state,
        "fresh",
        "the first words",
        &free_respelled.to_string_lossy(),
    )
    .expect("a place nothing has open takes the text");
    let free = canonicalize_for_authorization(&notes.join("Free.md")).expect("the file is there");
    assert_eq!(row_path(&state, "fresh").as_deref(), Some(free.as_str()));
    assert_eq!(std::fs::read_to_string(&free).unwrap(), "the first words");
    assert_eq!(journaled(&state, "fresh"), None);
}

/// A write through another spelling of the path that does not land takes the
/// resolved path back off the row, the spelling the row was given.
#[test]
fn save_as_through_another_spelling_that_does_not_land_takes_the_path_back() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    std::fs::create_dir_all(notes.join("sub")).expect("folder");
    let locked = notes.join("Locked.md");
    std::fs::write(&locked, "what the file held\n").expect("write");
    set_read_only(&locked, true);
    insert_new_note(&state, "fresh", "Fresh");
    state
        .store
        .lock()
        .unwrap()
        .record_unsaved_text("fresh", "the first words", chrono::Utc::now())
        .expect("journal");

    let respelled = notes.join("sub").join("..").join("Locked.md");
    let refused = save_note_to_inner(
        &state,
        "fresh",
        "the first words",
        &respelled.to_string_lossy(),
    )
    .expect_err("a read-only file is not replaced");
    set_read_only(&locked, false);
    assert!(refused.starts_with(ERR_READ_ONLY_DESTINATION), "{refused}");
    assert_eq!(row_path(&state, "fresh"), None);
    assert_eq!(
        std::fs::read_to_string(&locked).unwrap(),
        "what the file held\n"
    );
    assert_eq!(
        journaled(&state, "fresh").as_deref(),
        Some("the first words")
    );
}

/// The save panel opens on the notes folder with the name the note's first
/// save gives it, and the place the person picks comes back resolved and
/// recorded as theirs, so the Save As that follows lands there
/// (`pick_note_save_path` around the panel).
#[test]
fn the_save_panel_opens_on_the_notes_folder_and_takes_the_place_picked() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    insert_new_note(&state, "fresh", "Fresh");

    let (folder, name) = suggest_note_save_path(&state, "fresh").expect("a place to offer");
    assert_eq!(folder, state.notes_root());
    assert_eq!(name, unmade(&state, "Fresh").name);

    let elsewhere = dir.path().join("Elsewhere");
    std::fs::create_dir_all(elsewhere.join("sub")).expect("folders");
    let picked = elsewhere.join("sub").join("..").join("Chosen.txt");
    let answer = accept_note_save_path(&state, &picked).expect("the place resolves");
    assert_eq!(
        Some(answer.clone()),
        resolve_for_containment(&elsewhere.join("Chosen.txt")),
        "the answer is the place picked, resolved"
    );

    save_note_to_inner(&state, "fresh", "the first words", &answer)
        .expect("the place picked takes the text");
    assert_eq!(std::fs::read_to_string(&answer).unwrap(), "the first words");
    assert_eq!(row_path(&state, "fresh").as_deref(), Some(answer.as_str()));
    assert_eq!(journaled(&state, "fresh"), None);

    accept_note_save_path(&state, Path::new("Chosen.txt"))
        .expect_err("a path that names no folder is no place");
}

/// A closed file that Save As gave to another note is that note's now:
/// reopening it from the history list answers with the tab that has it open,
/// and the closed row stays closed, so the file has one open tab.
#[test]
fn reopening_a_closed_file_another_tab_has_open_answers_with_that_tab() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (closed, _) = open_note_at(&state, &notes.join("Hist.md"), "what the file held\n");
    close_buffer_inner(&state, &closed).expect("close the tab");
    insert_new_note(&state, "fresh", "Fresh");
    let chosen = row_path(&state, &closed).expect("the closed row names its file");
    save_note_to_inner(&state, "fresh", "the first words\n", &chosen).expect("Save As lands");

    let reopened = restore_buffer_inner(&state, &closed).expect("an answer");

    assert_eq!(reopened.doc.expect("a tab").id, "fresh");
    let store = state.store.lock().unwrap();
    assert_eq!(
        store.get(&closed).unwrap().status,
        BufferStatus::History,
        "the closed row stays closed"
    );
    let open: Vec<String> = store
        .list_by_status(BufferStatus::Active)
        .unwrap()
        .into_iter()
        .filter(|row| row.source_path.as_deref() == Some(chosen.as_str()))
        .map(|row| row.id)
        .collect();
    assert_eq!(open, vec!["fresh".to_string()]);
}

/// Text whose history row was removed goes beside its file while that file is
/// there, wherever it is: a file outside the notes folder keeps its copy in
/// its own folder (ADR-044 §4, `plan_orphan_recovery`).
#[test]
fn removed_text_goes_beside_its_file_outside_the_notes_folder() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let away = dir.path().join("Away");
    std::fs::create_dir_all(&away).expect("folder");
    let (id, path) = open_note_at(&state, &away.join("Away.md"), "on disk\n");
    let folder = path.parent().expect("the file's folder").to_path_buf();

    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "typed away\n").expect_err("read-only");
    close_tab_handing_over(&state, &id, "typed away\n");
    set_read_only(&path, false);
    delete_buffer_inner(&state, &id).expect("remove the note from history");

    let restored = relaunch(&state);
    assert_eq!(copy_texts(&folder, "recovered"), vec!["typed away\n"]);
    assert!(
        dated_copies(&notes, "recovered").is_empty(),
        "nothing goes to the notes folder"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "on disk\n");
    assert_eq!(restored.recovered.len(), 1);
    assert_eq!(journal_count(&state), 0);
}

/// The same text once its file outside the notes folder is gone: the folder
/// the file left gets nothing, and the copy goes to the notes folder, named
/// for the file.
#[test]
fn removed_text_whose_file_outside_the_notes_folder_is_gone_goes_to_the_notes_folder() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let away = dir.path().join("Away");
    std::fs::create_dir_all(&away).expect("folder");
    let (id, path) = open_note_at(&state, &away.join("Away.md"), "on disk\n");
    let folder = path.parent().expect("the file's folder").to_path_buf();

    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "typed away\n").expect_err("read-only");
    close_tab_handing_over(&state, &id, "typed away\n");
    set_read_only(&path, false);
    delete_buffer_inner(&state, &id).expect("remove the note from history");
    delete_outside_jotra(|| std::fs::remove_file(&path));

    let restored = relaunch(&state);
    assert!(
        std::fs::read_dir(&folder)
            .expect("read_dir")
            .next()
            .is_none(),
        "nothing is made in the folder the file left"
    );
    let copies = dated_copies(&notes, "recovered");
    assert_eq!(copies.len(), 1);
    assert!(
        copies[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("Away (recovered "),
        "{copies:?}"
    );
    assert_eq!(copy_texts(&notes, "recovered"), vec!["typed away\n"]);
    assert_eq!(restored.recovered.len(), 1);
    assert_eq!(journal_count(&state), 0);
}

/// "Use the file on disk" sets the tab's text aside in a dated copy, and the
/// tab still holds that text when it closes or Jotra quits. The copy holds it,
/// so the handover keeps nothing and the next launch writes no second copy
/// (ADR-033 decision 15).
#[test]
fn text_an_answer_set_aside_is_not_handed_over_again() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Answered.md"), "on disk\n");
    std::fs::write(&path, "theirs\n").expect("external write");

    let outcome = resolve_external_change_inner(&state, &id, ChangeChoice::UseDisk, "mine\n")
        .expect("the answer lands");
    assert!(outcome.conflict_copy_path.is_some());
    assert_eq!(copy_texts(&notes, "conflict"), vec!["mine\n"]);
    assert_eq!(journaled(&state, &id), None);

    record_unsaved_notes_inner(
        &state,
        vec![UnsavedNote {
            id: id.clone(),
            content: "mine\n".to_string(),
        }],
    )
    .expect("hand the text over");
    assert_eq!(
        journaled(&state, &id),
        None,
        "the copy the answer wrote holds this text"
    );

    let restored = relaunch(&state);
    assert!(restored.recovered.iter().all(|note| note.id != id));
    assert!(
        dated_copies(&notes, "recovered").is_empty(),
        "no second copy beside the note"
    );
    assert_eq!(copy_texts(&notes, "conflict"), vec!["mine\n"]);
}

/// `Keep mine` writes the tab's text the way every save does, so a write that
/// does not land leaves the text in the journal, and the next save that lands
/// clears it.
#[test]
fn keep_mine_whose_write_does_not_land_keeps_the_text() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Kept.md"), "on disk\n");
    std::fs::write(&path, "theirs\n").expect("external write");
    set_read_only(&path, true);

    let refused = resolve_external_change_inner(&state, &id, ChangeChoice::KeepMine, "mine\n")
        .expect_err("a read-only file takes no write");
    set_read_only(&path, false);
    assert!(refused.starts_with(ERR_READ_ONLY_DESTINATION), "{refused}");
    assert_eq!(journaled(&state, &id).as_deref(), Some("mine\n"));
    assert_eq!(
        copy_texts(&notes, "conflict"),
        vec!["theirs\n"],
        "what the file held went beside it first"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs\n");

    save_buffer_content_inner(&state, &id, "mine\n").expect("the next save lands");
    assert_eq!(journaled(&state, &id), None);
}

/// Polls `ready` until it holds, for up to ten seconds.
fn wait_until(ready: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if ready() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    ready()
}

/// `Keep mine` whose own write the guard stops: the file changed again while
/// the answer ran, so the write left the tab's text in a copy beside the note.
/// The copy holds the text, so the answer keeps nothing in the journal and the
/// next launch writes no second copy.
#[test]
fn keep_mine_whose_write_the_guard_stops_keeps_nothing_a_copy_holds() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Raced.md"), "on disk\n");
    std::fs::write(&path, "theirs\n").expect("external write");

    // The answer records what it read just before its own write, so holding
    // the record stops it between the two: where a change it never read lands.
    let record = state.last_disk_hash.lock().expect("the record");
    let answered = std::thread::scope(|scope| {
        let answer = scope
            .spawn(|| resolve_external_change_inner(&state, &id, ChangeChoice::KeepMine, "mine\n"));
        let read = wait_until(|| !dated_copies(&notes, "conflict").is_empty());
        std::fs::write(&path, "theirs again\n").expect("a second external write");
        drop(record);
        let answered = answer.join().expect("the answer ran");
        assert!(read, "the answer read the file and set its text aside");
        answered
    });

    let refused = answered.expect_err("the guard stopped the write");
    assert!(refused.starts_with(ERR_FILE_CHANGED_ON_DISK), "{refused}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs again\n");
    assert_eq!(copy_texts(&notes, "conflict"), vec!["mine\n", "theirs\n"]);
    assert_eq!(
        journaled(&state, &id),
        None,
        "the copy the stopped write left holds the text"
    );

    record_unsaved_notes_inner(
        &state,
        vec![UnsavedNote {
            id: id.clone(),
            content: "mine\n".to_string(),
        }],
    )
    .expect("hand the text over");
    relaunch(&state);
    assert!(
        dated_copies(&notes, "recovered").is_empty(),
        "no second copy beside the note"
    );
}

fn hand_over(state: &AppState, id: &str, text: &str) {
    record_unsaved_notes_inner(
        state,
        vec![UnsavedNote {
            id: id.to_string(),
            content: text.to_string(),
        }],
    )
    .expect("hand the text over");
}

/// Runs `write` up to where it asks what Jotra last saw the note's file hold,
/// which is after everything it plans and before it touches the file, does
/// `meanwhile`, and lets the write go on.
fn held_before_it_lands<T: Send>(
    state: &AppState,
    id: &str,
    write: impl FnOnce() -> T + Send,
    meanwhile: impl FnOnce(),
) -> T {
    let record = state.last_disk_hash.lock().expect("the record");
    std::thread::scope(|scope| {
        let writing = scope.spawn(write);
        let began = wait_until(|| state.buffer_writes.outstanding(id) == 1);
        meanwhile();
        drop(record);
        let written = writing.join().expect("the write ran");
        assert!(began, "the write never began");
        written
    })
}

/// A quit and a close stop waiting for a save that does not answer and hand
/// over what the tab holds by then. The save that lands after that carried
/// older text, so it does not settle the newer one.
#[test]
fn a_save_that_lands_late_leaves_the_newer_text_handed_over_meanwhile() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path) = open_note_at(&state, &state.notes_root().join("Late.md"), "on disk\n");

    held_before_it_lands(
        &state,
        &id,
        || save_buffer_content_inner(&state, &id, "older\n"),
        || hand_over(&state, &id, "newer\n"),
    )
    .expect("the save lands");

    assert_eq!(std::fs::read_to_string(&path).unwrap(), "older\n");
    assert_eq!(journaled(&state, &id).as_deref(), Some("newer\n"));

    save_buffer_content_inner(&state, &id, "newer\n").expect("the newer text lands");
    assert_eq!(journaled(&state, &id), None);
}

/// The same for a save that was still waiting for its note's turn when the
/// newer text was handed over.
#[test]
fn a_save_that_waited_for_its_turn_leaves_the_newer_text_handed_over_meanwhile() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path) = open_note_at(&state, &state.notes_root().join("Queued.md"), "on disk\n");

    let stalled = state.buffer_writes.turn(&id);
    std::thread::scope(|scope| {
        let saving = scope.spawn(|| save_buffer_content_inner(&state, &id, "older\n"));
        let queued = wait_until(|| state.buffer_writes.outstanding(&id) == 2);
        hand_over(&state, &id, "newer\n");
        drop(stalled);
        saving
            .join()
            .expect("the save ran")
            .expect("the save lands");
        assert!(queued, "the save never queued");
    });

    assert_eq!(std::fs::read_to_string(&path).unwrap(), "older\n");
    assert_eq!(journaled(&state, &id).as_deref(), Some("newer\n"));
}

/// The text handed over can be the very text the late save carries: it is in
/// the file then, and nothing is left to restore.
#[test]
fn a_save_that_lands_late_clears_the_text_it_carried_itself() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, _) = open_note_at(&state, &state.notes_root().join("Same.md"), "on disk\n");

    held_before_it_lands(
        &state,
        &id,
        || save_buffer_content_inner(&state, &id, "typed\n"),
        || hand_over(&state, &id, "typed\n"),
    )
    .expect("the save lands");

    assert_eq!(journaled(&state, &id), None);
}

/// A late save that does not land has nothing newer to keep: the newer text is
/// in the journal, and text the person chose to lose stays lost.
#[test]
fn a_late_save_that_does_not_land_leaves_the_journal_to_what_came_after_it() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path) = open_note_at(&state, &state.notes_root().join("Refused.md"), "on disk\n");
    set_read_only(&path, true);

    held_before_it_lands(
        &state,
        &id,
        || save_buffer_content_inner(&state, &id, "older\n"),
        || hand_over(&state, &id, "newer\n"),
    )
    .expect_err("read-only");
    assert_eq!(journaled(&state, &id).as_deref(), Some("newer\n"));

    held_before_it_lands(
        &state,
        &id,
        || save_buffer_content_inner(&state, &id, "newer\n"),
        || discard_unsaved_text_inner(&state, std::slice::from_ref(&id)).expect("discard"),
    )
    .expect_err("read-only");
    set_read_only(&path, false);
    assert_eq!(journaled(&state, &id), None);
}

/// An answer to a changed file is a write of the tab's text like any save.
#[test]
fn an_answer_that_lands_late_leaves_the_newer_text_handed_over_meanwhile() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (id, path) = open_note_at(&state, &state.notes_root().join("Answer.md"), "on disk\n");
    std::fs::write(&path, "theirs\n").expect("external write");

    held_before_it_lands(
        &state,
        &id,
        || resolve_external_change_inner(&state, &id, ChangeChoice::KeepMine, "older\n"),
        || hand_over(&state, &id, "newer\n"),
    )
    .expect("the answer lands");

    assert_eq!(std::fs::read_to_string(&path).unwrap(), "older\n");
    assert_eq!(journaled(&state, &id).as_deref(), Some("newer\n"));
}

/// The name of the file note `id`'s row names, once it names one.
fn first_file_name(state: &AppState, id: &str) -> String {
    let path = row_path(state, id).expect("the save gave the note its file");
    let name = Path::new(&path).file_name().expect("a file name");
    name.to_string_lossy().into_owned()
}

/// Saves waiting in several tabs go out at once, and each note that has no
/// file yet is given one by its own save.
#[test]
fn two_new_notes_first_saved_at_once_get_a_file_each() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    insert_new_note(&state, "one", "Plan");
    insert_new_note(&state, "two", "plan");

    let record = state.last_disk_hash.lock().expect("the record");
    std::thread::scope(|scope| {
        let one = scope.spawn(|| save_buffer_content_inner(&state, "one", "the first text"));
        let two = scope.spawn(|| save_buffer_content_inner(&state, "two", "the second text"));
        let planned =
            wait_until(|| row_path(&state, "one").is_some() && row_path(&state, "two").is_some());
        drop(record);
        one.join().expect("ran").expect("the first save lands");
        two.join().expect("ran").expect("the second save lands");
        assert!(planned, "a first save never planned its file");
    });

    let text_of = |id: &str| {
        let path = row_path(&state, id).expect("the note has a file");
        std::fs::read_to_string(path).expect("read the file")
    };
    assert_eq!(text_of("one"), "the first text");
    assert_eq!(text_of("two"), "the second text");
    assert_ne!(
        first_file_name(&state, "one").to_lowercase(),
        first_file_name(&state, "two").to_lowercase(),
        "one file took both texts"
    );
}

/// A closed note's row can name a file that is not there. Its name is not
/// given to another note, which the closed one would come back to.
#[test]
fn a_first_save_takes_no_name_a_closed_notes_row_still_has() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let extension = state.default_extension();
    let gone = state
        .notes_root()
        .join(format!("Plan.{}", extension.as_str()));
    let (closed, path) = open_note_at(&state, &gone, "on disk\n");
    close_buffer_inner(&state, &closed).expect("close");
    delete_outside_jotra(|| std::fs::remove_file(&path));
    insert_new_note(&state, "fresh", "Plan");

    save_buffer_content_inner(&state, "fresh", "the first words").expect("the save lands");

    assert_eq!(
        first_file_name(&state, "fresh"),
        format!("Plan-2.{}", extension.as_str())
    );
}

/// A file another program made at the name while the first save was on its way
/// is left as it is, and the note gets the next name.
#[test]
fn a_first_save_leaves_a_file_that_took_its_name_meanwhile() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let extension = state.default_extension();
    let theirs = state
        .notes_root()
        .join(format!("Plan.{}", extension.as_str()));
    insert_new_note(&state, "fresh", "Plan");

    held_before_it_lands(
        &state,
        "fresh",
        || save_buffer_content_inner(&state, "fresh", "the first words"),
        || {
            assert!(wait_until(|| row_path(&state, "fresh").is_some()));
            std::fs::write(&theirs, "theirs").expect("another program's file");
        },
    )
    .expect("the save lands");

    assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "theirs");
    assert_eq!(
        first_file_name(&state, "fresh"),
        format!("Plan-2.{}", extension.as_str())
    );
    let path = row_path(&state, "fresh").expect("the note has a file");
    assert_eq!(std::fs::read_to_string(path).unwrap(), "the first words");
    assert_eq!(journaled(&state, "fresh"), None);
    assert!(
        dated_copies(&state.notes_root(), "conflict").is_empty(),
        "the refused write left a copy behind"
    );
}

/// Every `notes:indexed` the state's bus sends from now on, one list of paths
/// per event (ADR-036 section 4).
fn announcements(state: &AppState) -> Arc<Mutex<Vec<Vec<String>>>> {
    let heard = Arc::new(Mutex::new(Vec::new()));
    let sink = heard.clone();
    state.event_bus.subscribe(move |event| {
        if let JotraEvent::NotesIndexed { paths, .. } = event {
            sink.lock().unwrap().push(paths.clone());
        }
    });
    heard
}

/// A save the guard stops leaves its text in a copy beside the note. The
/// journal settles on that copy and the index is told about it: the tab's
/// entry clears, a handover of the same text keeps nothing, and the copy has
/// rows and is announced once.
#[test]
fn a_save_the_guard_stops_clears_the_entry_and_indexes_its_copy() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Shared.md"), "# On disk\n");

    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "# Typed\n").expect_err("read-only");
    set_read_only(&path, false);
    assert_eq!(journaled(&state, &id).as_deref(), Some("# Typed\n"));

    std::fs::write(&path, "# What a sync client delivered\n").expect("external write");
    let heard = announcements(&state);
    let refused = save_buffer_content_inner(&state, &id, "# Typed\n\n## More\n")
        .expect_err("the guard stops a write over a change Jotra never read");
    assert!(refused.starts_with(ERR_FILE_CHANGED_ON_DISK), "{refused}");

    let copies = dated_copies(&notes, "conflict");
    assert_eq!(copies.len(), 1, "{copies:?}");
    let copy = notes_index::index_key(&copies[0]);
    assert_eq!(
        heard.lock().unwrap().clone(),
        vec![vec![copy.clone()]],
        "one announcement, naming the copy"
    );
    assert!(
        state.notes_index.note_paths().unwrap().contains(&copy),
        "the copy has rows"
    );
    assert_eq!(
        journaled(&state, &id),
        None,
        "the copy is a file holding the text"
    );

    record_unsaved_notes_inner(
        &state,
        vec![UnsavedNote {
            id: id.clone(),
            content: "# Typed\n\n## More\n".to_string(),
        }],
    )
    .expect("hand the text over");
    assert_eq!(
        journaled(&state, &id),
        None,
        "the copy the stopped save left holds this text"
    );
}

/// `Keep mine` whose own write the guard stops writes two copies, what the
/// file held and what the tab held, and the answer announces both as one
/// event, with nothing left in the journal.
#[test]
fn keep_mine_whose_write_the_guard_stops_announces_both_copies_once() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Raced.md"), "# On disk\n");
    std::fs::write(&path, "# Theirs\n").expect("external write");
    let heard = announcements(&state);

    // Stops the answer between its read and its own write, as in
    // `keep_mine_whose_write_the_guard_stops_keeps_nothing_a_copy_holds`.
    let record = state.last_disk_hash.lock().expect("the record");
    let answered = std::thread::scope(|scope| {
        let answer = scope.spawn(|| {
            resolve_external_change_inner(&state, &id, ChangeChoice::KeepMine, "# Mine\n")
        });
        let read = wait_until(|| !dated_copies(&notes, "conflict").is_empty());
        std::fs::write(&path, "# Theirs again\n").expect("a second external write");
        drop(record);
        let answered = answer.join().expect("the answer ran");
        assert!(read, "the answer read the file and set its text aside");
        answered
    });

    let refused = answered.expect_err("the guard stopped the write");
    assert!(refused.starts_with(ERR_FILE_CHANGED_ON_DISK), "{refused}");
    let copy_holding = |text: &str| -> String {
        let found: Vec<PathBuf> = dated_copies(&notes, "conflict")
            .into_iter()
            .filter(|copy| std::fs::read_to_string(copy).unwrap() == text)
            .collect();
        assert_eq!(found.len(), 1, "{text:?}: {found:?}");
        notes_index::index_key(&found[0])
    };
    let read_copy = copy_holding("# Theirs\n");
    let stopped_copy = copy_holding("# Mine\n");
    assert_eq!(
        heard.lock().unwrap().clone(),
        vec![vec![read_copy.clone(), stopped_copy.clone()]],
        "one answer is one announcement"
    );
    let rows = state.notes_index.note_paths().unwrap();
    assert!(
        rows.contains(&read_copy) && rows.contains(&stopped_copy),
        "{rows:?}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# Theirs again\n");
    assert_eq!(journaled(&state, &id), None, "both texts are in files");
}

/// A tab whose file grew past the size Jotra opens keeps the text its refused
/// save left in the journal: the read that finds the file too large, the
/// launch's listing that measures it and the open that refuses it again leave
/// the entry alone, and the next launch writes the text beside the file
/// without reading it (ADR-044 §4, ADR-019).
#[test]
fn a_tab_whose_file_grew_past_the_size_jotra_opens_keeps_its_journaled_text() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (id, path) = open_note_at(&state, &notes.join("Grew.txt"), "a line\n");

    set_read_only(&path, true);
    save_buffer_content_inner(&state, &id, "a line\ntyped\n").expect_err("read-only");
    set_read_only(&path, false);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open")
        .set_len(THRESHOLD_MAX_BYTES + 1)
        .expect("grow");

    let refused = read_buffer_content_inner(&state, &id).expect_err("too large to read");
    assert!(refused.starts_with(ERR_OPEN_TOO_LARGE), "{refused}");
    list_active_buffers_inner(&state).expect("the tabs");
    let reopened = restore_buffer_inner(&state, &id).expect("an answer");
    assert!(
        matches!(reopened.mode, FileOpenMode::Refused { .. }),
        "{:?}",
        reopened.mode
    );
    assert_eq!(journaled(&state, &id).as_deref(), Some("a line\ntyped\n"));

    let restored = relaunch(&state);
    assert_eq!(copy_texts(&notes, "recovered"), vec!["a line\ntyped\n"]);
    assert!(
        !restored.disk_states.contains_key(&id),
        "nothing was read, so nothing is recorded about the file"
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        THRESHOLD_MAX_BYTES + 1
    );
    assert_eq!(journal_count(&state), 0);
}

/// Runs `launch` on a thread of its own and answers what it restored, or `None`
/// when it did not come back in five seconds.
#[cfg(unix)]
fn restored_in_time(
    state: &Arc<AppState>,
) -> Option<(jotra_tauri_lib::state::RestoredText, std::time::Duration)> {
    let (done, finished) = std::sync::mpsc::channel();
    let launching = Arc::clone(state);
    std::thread::spawn(move || {
        let began = std::time::Instant::now();
        let restored = relaunch(&launching);
        let _ = done.send((restored, began.elapsed()));
    });
    finished
        .recv_timeout(std::time::Duration::from_secs(5))
        .ok()
}

/// A share that stopped answering answers no read, which a pipe nobody writes
/// to does not either.
#[cfg(unix)]
#[test]
fn a_launch_gives_up_on_a_file_that_does_not_answer_and_restores_the_rest() {
    let dir = TempDir::new().unwrap();
    let state = Arc::new(make_state(&dir));
    let notes = state.notes_root();
    let (silent, silent_path) = open_note_at(&state, &notes.join("Silent.md"), "on disk\n");
    let (near, near_path) = open_note_at(&state, &notes.join("Near.md"), "typed near\n");
    insert_new_note(&state, "fresh", "Fresh");
    hand_over(&state, "fresh", "the first words");
    hand_over(&state, &near, "typed near\n");
    hand_over(&state, &silent, "typed on the share\n");
    std::fs::remove_file(&silent_path).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(&silent_path)
        .status()
        .expect("mkfifo");
    assert!(made.success(), "mkfifo failed");

    let (restored, _) = restored_in_time(&state).expect("the launch waited for the silent file");

    let mut ids: Vec<&str> = restored
        .recovered
        .iter()
        .filter(|note| !note.not_saved)
        .map(|note| note.id.as_str())
        .collect();
    ids.sort_unstable();
    let mut expected = vec!["fresh", near.as_str()];
    expected.sort_unstable();
    assert_eq!(ids, expected);
    let handed = handed_to_a_tab(&restored, &silent);
    assert!(handed.not_saved && !handed.removed_on_disk, "{handed:?}");
    assert_eq!(handed.content, "typed on the share\n");
    assert_eq!(
        journaled(&state, &silent).as_deref(),
        Some("typed on the share\n"),
        "the journal keeps it until a save lands"
    );
    assert_eq!(journaled(&state, &near), None);
    assert_eq!(std::fs::read_to_string(&near_path).unwrap(), "typed near\n");
    assert_eq!(
        restored.disk_states.get(&silent),
        Some(&jotra_core::recovery::last_seen_before(Some(
            jotra_core::hash::sha256_bytes(b"on disk\n")
        ))),
        "nothing was read, so the record is what the text was typed over"
    );
}
