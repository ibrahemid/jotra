//! The first launch, through the path the app itself runs (ADR-041 §3): the
//! folder, the format the screen records, the file, the one line, and what the
//! file's first line may do to the file's name.

use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use jotra_core::buffer::document::{BufferDocument, BufferStatus};
use jotra_core::buffer::manager::BufferManager;
use jotra_core::config::{AppId, FileExtension, JotraConfig, SidebarSection};
use jotra_core::events::bus::JotraEvent;
use jotra_core::notes::containment::lookup;
use jotra_core::notes::{name_is_taken, NAME_IS_EMPTY};
use jotra_storage::buffer_store::{BufferStore, MovedFile};
use jotra_storage::errors::StorageError;
use jotra_storage::notes_index;
use jotra_tauri_lib::commands::buffer::{
    close_buffer_inner, close_buffers_inner, decide_create_buffer, save_buffer_content_inner,
    save_in_turn, save_note_to_inner, CreateDecision,
};
#[cfg(unix)]
use jotra_tauri_lib::commands::buffer::{ERR_FOLDER_NOT_WRITABLE, ERR_PERMISSION_DENIED};
use jotra_tauri_lib::commands::file::open_file_from_path;
use jotra_tauri_lib::commands::first_run::{
    auto_retitle_note_inner, dismiss_first_run_hint_inner, first_run_state_inner,
    name_files_left_at_quit, retitle_left_note_inner, RetitleOutcome,
};
use jotra_tauri_lib::commands::notes::{
    move_notes_folder_to, new_note_in_folder_inner, new_note_inner, rename_note_inner,
    rename_note_recording, rename_note_with_undo, todays_note_inner, use_notes_folder_at,
};
use jotra_tauri_lib::commands::spelling::add_ignored_word_to_state;
use jotra_tauri_lib::first_run::{finish_first_run_inner, ERR_FIRST_FILE};
use jotra_tauri_lib::startup::open_launch_folder;
use jotra_tauri_lib::state::AppState;

// `AppState::initialize` reads `JOTRA_DATA_DIR` and `JOTRA_NOTES_DIR`; the tests
// in this file all set them, so they take turns.
static ENV_LOCK: StdMutex<()> = StdMutex::new(());

/// Starts the app against `data_dir` the way `run()` does.
fn launch(data_dir: &std::path::Path) -> AppState {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("JOTRA_DATA_DIR", data_dir);
    std::env::remove_var("JOTRA_NOTES_DIR");
    let state = AppState::initialize().expect("app state");
    std::env::remove_var("JOTRA_DATA_DIR");
    state
}

/// Starts the app against a notes folder that is already there, which is what
/// a returning person has.
fn launch_with_notes(data_dir: &std::path::Path, notes_dir: &std::path::Path) -> AppState {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("JOTRA_DATA_DIR", data_dir);
    std::env::set_var("JOTRA_NOTES_DIR", notes_dir);
    let state = AppState::initialize().expect("app state");
    std::env::remove_var("JOTRA_DATA_DIR");
    std::env::remove_var("JOTRA_NOTES_DIR");
    state
}

/// Answers the first-launch screen with plain text, which is its default.
fn finish(state: &AppState) -> Option<jotra_core::buffer::document::BufferDocument> {
    finish_first_run_inner(state, FileExtension::Txt, &[]).expect("the screen is answered")
}

/// The config file a launch writes for itself.
fn config_file(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join("config.toml")
}

/// The file a note was opened from.
fn opened_path(note: &jotra_core::buffer::document::BufferDocument) -> std::path::PathBuf {
    std::path::PathBuf::from(note.source_path.clone().expect("a file"))
}

/// Every stem `jotra_core::notes::minted_stem` gives a moment from `since` to
/// `until`, oldest first. The clock can pass a minute between the app minting
/// a file and a test naming it, so each minute the span touches is a stem the
/// file may carry.
fn minted_stems(since: DateTime<Utc>, until: DateTime<Utc>) -> Vec<String> {
    let mut stems = Vec::new();
    let mut moment = since;
    while moment <= until {
        stems.push(jotra_core::notes::minted_stem(moment));
        moment += chrono::Duration::seconds(60);
    }
    stems.push(jotra_core::notes::minted_stem(until));
    stems.dedup();
    stems
}

/// The names a file nobody named can carry when it was minted from `since` to
/// `until`: a minted stem plus the format the launch was answered with.
fn minted_names(since: DateTime<Utc>, until: DateTime<Utc>, extension: &str) -> Vec<String> {
    minted_stems(since, until)
        .into_iter()
        .map(|stem| format!("{stem}.{extension}"))
        .collect()
}

/// The one file in the notes folder, which must carry a name minted since
/// `since`.
fn minted_file(state: &AppState, since: DateTime<Utc>, extension: &str, why: &str) -> String {
    let entries = notes_folder_entries(state);
    let names = minted_names(since, Utc::now(), extension);
    match entries.as_slice() {
        [name] if names.contains(name) => name.clone(),
        _ => panic!("{why}: the folder holds {entries:?}, not one of {names:?} alone"),
    }
}

#[test]
fn a_file_minted_the_minute_before_the_check_still_carries_a_minted_name() {
    let stem = jotra_core::notes::minted_stem;
    let minute = chrono::Duration::seconds(60);
    let since = Utc
        .with_ymd_and_hms(2026, 1, 15, 3, 33, 59)
        .single()
        .expect("a moment");
    let until = since + chrono::Duration::seconds(2);
    assert_ne!(stem(since), stem(until), "the check is a minute later");

    let names = minted_names(since, until, "txt");
    let accepted = [
        format!("{}.txt", stem(since)),
        format!("{}.txt", stem(until)),
    ];
    for name in accepted {
        assert!(names.contains(&name), "{name} is not one of {names:?}");
    }
    let rejected = [
        format!("{}.txt", stem(since - minute)),
        format!("{}.txt", stem(until + minute)),
        format!("{}.md", stem(since)),
        format!("{}-2.txt", stem(since)),
    ];
    for name in rejected {
        assert!(!names.contains(&name), "{name} is one of {names:?}");
    }

    // A span over a minute long whose last minute has barely begun still
    // reaches that minute.
    let since = since - chrono::Duration::seconds(9);
    let until = since + chrono::Duration::seconds(80);
    assert_eq!(
        minted_stems(since, until),
        vec![stem(since), stem(since + minute), stem(until)]
    );
}

/// Opens a tab with no file yet, as New file leaves one.
fn blank_tab(state: &AppState) -> BufferDocument {
    let mut mgr = BufferManager::new();
    let store = state.lock_store();
    match decide_create_buffer(&store, &mut mgr, None).expect("a tab") {
        CreateDecision::Reuse(doc) => doc,
        CreateDecision::Create(doc) => {
            store.insert(&doc).expect("its row");
            doc
        }
    }
}

/// The row of `note` as it stands now.
fn row_of(state: &AppState, note: &BufferDocument) -> BufferDocument {
    state.lock_store().get(&note.id).expect("its row")
}

/// Every file and folder directly inside the notes folder, sorted.
fn notes_folder_entries(state: &AppState) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(state.notes_root())
        .expect("the notes folder is there")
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
fn a_first_launch_creates_one_notes_folder_and_one_file_and_a_second_creates_neither() {
    let dir = tempfile::tempdir().expect("tempdir");

    let first = launch(dir.path());
    assert!(first.first_run, "no config file means a first launch");
    let notes_root = first.notes_root();
    assert!(
        notes_root.is_dir(),
        "the notes folder is created before use"
    );
    assert!(
        notes_folder_entries(&first).is_empty(),
        "nothing is in the folder before the screen is answered"
    );
    assert!(
        !config_file(dir.path()).is_file(),
        "nothing is written until the screen is answered"
    );

    let since = Utc::now();
    let note = finish(&first).expect("the first launch opens a file");
    let first_name = minted_file(
        &first,
        since,
        "txt",
        "exactly one file, unnamed, in the format that was chosen",
    );
    assert_eq!(
        note.source_path.as_deref().map(std::path::Path::new),
        Some(notes_root.join(&first_name).as_path())
    );
    assert!(
        config_file(dir.path()).is_file(),
        "the answer records the launch"
    );
    drop(first);

    let second = launch(dir.path());
    assert!(!second.first_run, "a config file means a later launch");
    assert!(finish(&second).is_none(), "a later launch mints nothing");
    assert_eq!(
        notes_folder_entries(&second),
        vec![first_name],
        "the file from the first launch is the only one, and it is still there"
    );
    assert_eq!(
        second
            .store
            .lock()
            .unwrap()
            .list_by_status(jotra_core::buffer::document::BufferStatus::Active)
            .expect("open notes")
            .len(),
        1,
        "one file, opened once"
    );
}

#[test]
fn the_format_the_screen_was_answered_with_is_written_and_is_what_gets_minted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());

    let since = Utc::now();
    let note = finish_first_run_inner(&state, FileExtension::Md, &[])
        .expect("the screen is answered")
        .expect("the first launch opens a file");

    let name = minted_file(
        &state,
        since,
        "md",
        "Markdown was chosen, so the file is Markdown",
    );
    assert_eq!(opened_path(&note).file_name(), Some(name.as_ref()));

    let written = std::fs::read_to_string(config_file(dir.path())).expect("the config");
    assert_eq!(
        jotra_core::config::FilesConfig::from_config_text(&written).default_extension,
        FileExtension::Md,
        "the answer is on disk for the next launch to read"
    );
    assert_eq!(
        state.default_extension(),
        FileExtension::Md,
        "and in the copy every command answers from"
    );
}

#[test]
fn answering_the_screen_twice_mints_one_file_and_records_one_answer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());

    let since = Utc::now();
    let first = finish(&state).expect("the first launch opens a file");
    let written = std::fs::read_to_string(config_file(dir.path())).expect("the config");

    let second = finish_first_run_inner(&state, FileExtension::Md, &[])
        .expect("the second call is answered");

    assert!(
        second.is_none(),
        "the launch has already been answered, so there is nothing to open"
    );
    let name = minted_file(
        &state,
        since,
        "txt",
        "no second file beside the one the answer minted",
    );
    assert_eq!(
        std::fs::read_to_string(config_file(dir.path())).expect("the config"),
        written,
        "and the format the second call carried is not written over the first"
    );
    assert_eq!(state.default_extension(), FileExtension::Txt);
    assert_eq!(opened_path(&first).file_name(), Some(name.as_ref()));
}

/// The next launch asks its question again for as long as there is no config
/// file, so a change made while the screen is up waits for the answer.
#[test]
fn a_change_made_before_the_answer_is_written_with_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let words = |state: &AppState| state.config.lock().unwrap().spelling.ignored_words.clone();

    let left_unanswered = launch(dir.path());
    add_ignored_word_to_state(&left_unanswered, "jotra".to_string()).expect("the change");
    assert_eq!(words(&left_unanswered), ["jotra"], "the change applies");
    assert!(!config_file(dir.path()).exists(), "nothing is written yet");
    drop(left_unanswered);

    let answered = launch(dir.path());
    assert!(answered.first_run, "the next launch asks again");
    add_ignored_word_to_state(&answered, "plaintext".to_string()).expect("the change");
    finish(&answered).expect("the first launch opens a file");
    drop(answered);

    let later = launch(dir.path());
    assert!(!later.first_run);
    assert_eq!(words(&later), ["plaintext"]);
}

#[test]
fn a_folder_opened_before_the_answer_is_open_after_it_and_after_a_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let folder = tempfile::tempdir().expect("a folder");
    let open = |state: &AppState| state.workspace_root.lock().unwrap().clone();

    let state = launch(dir.path());
    assert!(open_launch_folder(
        &state,
        Some(folder.path().to_path_buf())
    ));
    let opened = open(&state);
    assert!(opened.is_some());
    assert!(!config_file(dir.path()).exists(), "nothing is written yet");

    finish(&state).expect("the first launch opens a file");
    assert_eq!(open(&state), opened);
    drop(state);
    assert_eq!(open(&launch(dir.path())), opened);
}

#[test]
fn a_run_that_could_not_record_the_answer_can_be_answered_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());

    // The config has nowhere to land: a folder is sitting on its path. The
    // screen stays up, and the answer it is still holding is taken on the
    // retry once the way is clear.
    let config = config_file(dir.path());
    std::fs::create_dir_all(&config).expect("a folder where the config goes");
    let error = finish_first_run_inner(&state, FileExtension::Md, &[]).expect_err("no config");
    assert!(
        error.starts_with("ERR_") && !error.starts_with(ERR_FIRST_FILE),
        "the setup screen reads the config's own code: {error}"
    );
    assert!(
        notes_folder_entries(&state).is_empty(),
        "a run that recorded nothing mints nothing"
    );
    std::fs::remove_dir_all(&config).expect("the way is clear");

    let since = Utc::now();
    let note = finish_first_run_inner(&state, FileExtension::Md, &[])
        .expect("the screen is answered")
        .expect("the retry opens a file");

    let name = opened_path(&note)
        .file_name()
        .expect("a file name")
        .to_string_lossy()
        .into_owned();
    let names = minted_names(since, Utc::now(), "md");
    assert!(names.contains(&name), "{name} is not one of {names:?}");
    assert_eq!(state.default_extension(), FileExtension::Md);
}

/// The answer is recorded before the file is made, so a file that could not be
/// made carries a code of its own around the one it failed with.
#[test]
fn a_first_file_that_cannot_be_made_is_told_apart_from_an_answer_that_cannot_be_saved() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let notes_root = state.notes_root();
    std::fs::remove_dir(&notes_root).expect("an empty notes folder");
    std::fs::write(&notes_root, "").expect("a file where the folder was");

    let error = finish_first_run_inner(&state, FileExtension::Md, &[]).expect_err("no file");

    assert!(
        error.starts_with(&format!("{ERR_FIRST_FILE}: ERR_")),
        "the code inside is kept: {error}"
    );
    assert!(config_file(dir.path()).is_file(), "the answer is recorded");

    std::fs::remove_file(&notes_root).expect("the way is clear");
    std::fs::create_dir(&notes_root).expect("the notes folder");
    let note = finish_first_run_inner(&state, FileExtension::Md, &[])
        .expect("the screen is answered")
        .expect("the retry opens a file");
    assert_eq!(opened_path(&note).parent(), Some(notes_root.as_path()));
}

#[cfg(unix)]
#[test]
fn a_read_only_notes_folder_is_named_as_the_folder_that_cannot_be_written() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let notes_root = state.notes_root();
    std::fs::set_permissions(&notes_root, std::fs::Permissions::from_mode(0o555)).expect("chmod");

    let error = finish_first_run_inner(&state, FileExtension::Txt, &[]).expect_err("no file");

    std::fs::set_permissions(&notes_root, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let inside = error
        .strip_prefix(&format!("{ERR_FIRST_FILE}: "))
        .unwrap_or_else(|| panic!("not the first file's failure: {error}"));
    assert!(
        [ERR_PERMISSION_DENIED, ERR_FOLDER_NOT_WRITABLE]
            .iter()
            .any(|code| inside.starts_with(code)),
        "the setup screen has no line for {inside}"
    );
    assert!(notes_folder_entries(&state).is_empty());
}

#[test]
fn a_later_launch_records_nothing_and_leaves_the_format_alone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let first = launch(dir.path());
    let since = Utc::now();
    finish(&first).expect("the first launch opens a file");
    drop(first);

    let second = launch(dir.path());
    assert!(!second.first_run);
    let before = std::fs::read_to_string(config_file(dir.path())).expect("the config");

    assert!(finish_first_run_inner(&second, FileExtension::Md, &[])
        .expect("a later launch answers with nothing")
        .is_none());
    assert_eq!(
        std::fs::read_to_string(config_file(dir.path())).expect("the config"),
        before,
        "a later launch writes nothing"
    );
    assert_eq!(second.default_extension(), FileExtension::Txt);
    minted_file(&second, since, "txt", "and mints nothing");
}

#[test]
fn the_first_launch_state_carries_the_hint_until_it_is_dismissed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());

    let before = first_run_state_inner(&state).expect("first-run state");
    assert!(before.first_run);
    assert!(!before.hint_dismissed);
    assert!(["Finder", "File Explorer", "Files"].contains(&before.file_manager.as_str()));

    finish(&state);
    dismiss_first_run_hint_inner(&state).expect("dismiss");
    let after = first_run_state_inner(&state).expect("first-run state");
    assert!(after.hint_dismissed, "the line does not come back");

    // Dismissed once is dismissed for good: it survives the launch that reads
    // the config back off disk.
    std::env::set_var("JOTRA_DATA_DIR", dir.path());
    let relaunched = launch(dir.path());
    assert!(
        first_run_state_inner(&relaunched)
            .expect("first-run state")
            .hint_dismissed
    );
}

/// Types `text` into the note and lets the save land, the way the editor does.
fn type_into(state: &AppState, note: &jotra_core::buffer::document::BufferDocument, text: &str) {
    save_buffer_content_inner(state, &note.id, text).expect("save");
}

#[test]
fn a_first_line_renames_the_file_it_was_typed_in_and_keeps_its_format() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let note = finish(&state).expect("a file");
    type_into(&state, &note, "Grocery list\n\nmilk\n");

    let outcome = auto_retitle_note_inner(&state, &note.id).expect("retitle");
    let RetitleOutcome::Renamed { note: renamed } = outcome else {
        panic!("a file nothing has touched is renamed");
    };
    assert_eq!(
        notes_folder_entries(&state),
        vec!["Grocery list.txt".to_string()],
        "the stem changes and the format does not"
    );
    assert_eq!(renamed.title, "Grocery list.txt");

    // Once. The file is no longer watched, so a later first line leaves it
    // where the person can now find it.
    type_into(&state, &renamed, "Something else\n");
    assert!(matches!(
        auto_retitle_note_inner(&state, &renamed.id).expect("retitle"),
        RetitleOutcome::Skipped
    ));
}

#[test]
fn a_first_line_still_being_typed_leaves_the_file_its_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let since = Utc::now();
    let note = finish(&state).expect("a file");

    for so_far in ["#", "# ", "# Bud", "# Budget"] {
        type_into(&state, &note, so_far);
        let outcome = auto_retitle_note_inner(&state, &note.id).expect("retitle");
        assert!(
            matches!(outcome, RetitleOutcome::NotYet),
            "{so_far:?}: {outcome:?}"
        );
    }
    minted_file(&state, since, "txt", "a pause is not the end of the line");

    type_into(&state, &note, "# Budget plan\n");
    let outcome = auto_retitle_note_inner(&state, &note.id).expect("retitle");
    assert!(
        matches!(outcome, RetitleOutcome::Renamed { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        notes_folder_entries(&state),
        vec!["Budget plan.txt".to_string()]
    );
}

#[test]
fn a_file_of_one_line_is_named_when_its_tab_is_left() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let since = Utc::now();
    let note = finish(&state).expect("a file");

    type_into(&state, &note, "- ");
    let outcome = retitle_left_note_inner(&state, &note.id).expect("retitle");
    assert!(matches!(outcome, RetitleOutcome::NotYet), "{outcome:?}");
    minted_file(&state, since, "txt", "a marker alone names nothing yet");

    type_into(&state, &note, "- Buy milk");
    let outcome = retitle_left_note_inner(&state, &note.id).expect("retitle");
    assert!(
        matches!(outcome, RetitleOutcome::Renamed { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        notes_folder_entries(&state),
        vec!["Buy milk.txt".to_string()]
    );
}

#[test]
fn a_first_line_is_a_title_and_the_format_stays_wherever_the_file_is() {
    for is_folder_left in [true, false] {
        for (line, name) in [
            ("Call the bank.", "Call the bank.txt"),
            ("Milk/eggs", "Milk eggs.txt"),
            (".env", "env.txt"),
            ("Read README.md", "Read README.md.txt"),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let elsewhere = tempfile::tempdir().expect("another folder");
            let state = launch(dir.path());
            let folder = state.notes_root();
            let note = finish(&state).expect("a file");
            if is_folder_left {
                use_notes_folder_at(&state, elsewhere.path()).expect("the other folder");
            }

            type_into(&state, &note, &format!("{line}\n"));
            let outcome = auto_retitle_note_inner(&state, &note.id);

            let why = format!("{line:?}, folder left: {is_folder_left}: {outcome:?}");
            assert!(
                matches!(outcome, Ok(RetitleOutcome::Renamed { .. })),
                "{why}"
            );
            let path = opened_path(&row_of(&state, &note));
            assert_eq!(path, folder.join(name), "{why}");
            assert_eq!(
                std::fs::read_to_string(&path).expect("the file"),
                format!("{line}\n")
            );
        }
    }
}

#[test]
fn the_name_offered_for_a_file_in_the_folder_left_can_be_taken() {
    let dir = tempfile::tempdir().expect("tempdir");
    let elsewhere = tempfile::tempdir().expect("another folder");
    let state = launch(dir.path());
    let left = state.notes_root();
    let note = finish(&state).expect("a file");
    state.retitle_watch.changed_outside(&opened_path(&note));
    use_notes_folder_at(&state, elsewhere.path()).expect("the other folder");

    type_into(&state, &note, "Milk/eggs.\n");
    let outcome = auto_retitle_note_inner(&state, &note.id).expect("retitle");

    let RetitleOutcome::Ask { title } = outcome else {
        panic!("a file something else has touched is asked about: {outcome:?}");
    };
    assert_eq!(title, "Milk eggs.txt");
    let renamed = rename_note_inner(&state, &note.id, &title).expect("the offer is taken");
    assert_eq!(opened_path(&renamed), left.join("Milk eggs.txt"));
}

#[test]
fn a_file_nobody_named_takes_its_first_line_after_its_folder_moved() {
    let dir = tempfile::tempdir().expect("tempdir");
    let elsewhere = tempfile::tempdir().expect("another folder");
    let state = launch(dir.path());
    let note = finish(&state).expect("a file");
    let closing = new_note_inner(&state).expect("another");
    type_into(&state, &note, "Budget");
    type_into(&state, &closing, "Buy milk");

    move_notes_folder_to(&state, &elsewhere.path().join("Moved")).expect("the move");

    type_into(&state, &note, "Budget\n");
    let outcome = auto_retitle_note_inner(&state, &note.id).expect("retitle");
    assert!(
        matches!(outcome, RetitleOutcome::Renamed { .. }),
        "{outcome:?}"
    );
    close_buffer_inner(&state, &closing.id).expect("close");
    assert_eq!(
        notes_folder_entries(&state),
        vec!["Budget.txt".to_string(), "Buy milk.txt".to_string()]
    );
    assert_eq!(
        opened_path(&row_of(&state, &note)),
        state.notes_root().join("Budget.txt")
    );
}

#[test]
fn a_tab_nothing_was_typed_in_has_no_file_to_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let tab = blank_tab(&state);

    for outcome in [
        auto_retitle_note_inner(&state, &tab.id),
        retitle_left_note_inner(&state, &tab.id),
    ] {
        let outcome = outcome.expect("nothing to read");
        assert!(matches!(outcome, RetitleOutcome::NotYet), "{outcome:?}");
    }
    close_buffer_inner(&state, &tab.id).expect("close");
    assert!(notes_folder_entries(&state).is_empty());
}

#[test]
fn a_tab_with_no_file_gets_a_minted_one_and_then_its_first_lines_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let since = Utc::now();
    let tab = blank_tab(&state);
    assert!(
        minted_stems(since, Utc::now()).contains(&tab.title),
        "{} is no minted name",
        tab.title
    );

    type_into(&state, &tab, "Bud");
    let name = minted_file(&state, since, "txt", "the first save makes the file");
    assert_eq!(
        name,
        format!("{}.txt", tab.title),
        "the name the tab showed"
    );
    assert_eq!(row_of(&state, &tab).title, name);

    type_into(&state, &tab, "Budget\n\nrent\n");
    let outcome = auto_retitle_note_inner(&state, &tab.id).expect("retitle");
    assert!(
        matches!(outcome, RetitleOutcome::Renamed { .. }),
        "{outcome:?}"
    );
    assert_eq!(notes_folder_entries(&state), vec!["Budget.txt".to_string()]);
}

/// The name a tab shows for `note`, whose file is plain text.
fn shown_name(note: &BufferDocument) -> &str {
    note.title.strip_suffix(".txt").unwrap_or(&note.title)
}

#[test]
fn files_nobody_named_keep_clear_of_the_name_on_a_tab_with_no_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let folder = state.notes_root().join("Work");
    std::fs::create_dir_all(&folder).expect("a folder");
    let tab = blank_tab(&state);

    let made = [
        new_note_inner(&state),
        new_note_inner(&state),
        new_note_in_folder_inner(&state, &folder.to_string_lossy()),
    ]
    .map(|note| note.expect("a new file"));

    let names = made.each_ref().map(shown_name);
    for name in names {
        assert!(jotra_core::notes::is_minted_stem(name), "{name}");
        assert_ne!(name, tab.title);
    }
    assert_ne!(names[0], names[1]);

    type_into(&state, &tab, "Budget");
    assert_eq!(
        opened_path(&row_of(&state, &tab)),
        state.notes_root().join(format!("{}.txt", tab.title)),
        "the name the tab showed"
    );
}

/// A folder that lists nothing says which names it holds only by refusing them.
#[cfg(unix)]
#[test]
fn a_file_nobody_named_keeps_clear_of_the_files_other_programs_made() {
    use std::os::unix::fs::PermissionsExt;

    for (mode, what) in [(0o755, "listed"), (0o300, "not listed")] {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = launch(dir.path());
        let root = state.notes_root();
        let now = Utc::now();
        let theirs: Vec<PathBuf> = minted_stems(now, now + chrono::Duration::seconds(60))
            .iter()
            .flat_map(|stem| [format!("{stem}.txt"), format!("{stem}-2.txt")])
            .map(|name| root.join(name))
            .collect();
        for path in &theirs {
            std::fs::write(path, "theirs").expect("their file");
        }

        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(mode)).expect("chmod");
        let made = new_note_inner(&state);
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let made = made.unwrap_or_else(|error| panic!("{what}: {error}"));
        assert!(made.title.ends_with("-3.txt"), "{what}: {}", made.title);
        assert_eq!(notes_folder_entries(&state).len(), theirs.len() + 1);
        for path in &theirs {
            assert_eq!(std::fs::read_to_string(path).expect("their file"), "theirs");
        }
    }
}

#[test]
fn a_tab_with_no_file_keeps_clear_of_the_names_files_have() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let open = new_note_inner(&state).expect("a new file");
    let closed = new_note_inner(&state).expect("another");
    close_buffer_inner(&state, &closed.id).expect("close");

    let tab = blank_tab(&state);

    assert!(
        jotra_core::notes::is_minted_stem(&tab.title),
        "{}",
        tab.title
    );
    for file in [&open, &closed] {
        assert_ne!(tab.title, shown_name(file));
    }
    type_into(&state, &tab, "Budget");
    assert_eq!(
        opened_path(&row_of(&state, &tab)),
        state.notes_root().join(format!("{}.txt", tab.title)),
        "the name the tab showed"
    );
}

#[test]
fn todays_file_is_never_the_file_of_a_tab_nobody_named() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let tab = blank_tab(&state);
    type_into(&state, &tab, "Budget");

    let now = Utc::now();
    let today = todays_note_inner(&state, now).expect("today's file");

    let day = jotra_core::notes::date_stem(now);
    let path = PathBuf::from(&today.path);
    assert_eq!(
        path.file_name(),
        Some(format!("{day}.txt").as_ref()),
        "the dated name"
    );
    assert_ne!(row_of(&state, &tab).source_path, Some(today.path));
    assert_eq!(std::fs::read_to_string(&path).expect("today's file"), "");
}

#[test]
fn todays_file_is_the_tab_that_holds_its_text_once_the_file_was_deleted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let now = Utc::now();
    let today = todays_note_inner(&state, now).expect("today's file");
    let tab = today.opened.doc.expect("its tab");
    type_into(&state, &tab, "Budget\n");
    std::fs::remove_file(&today.path).expect("delete");

    let again = todays_note_inner(&state, now).expect("today's file again");

    assert_eq!(again.opened.doc.expect("a tab").id, tab.id);
    assert_eq!(again.path, today.path);
    assert!(
        !PathBuf::from(&today.path).exists(),
        "the tab asks what becomes of its file"
    );
}

#[test]
fn a_file_saved_under_a_chosen_name_is_shown_by_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let tab = blank_tab(&state);
    let chosen = state.notes_root().join("Plans.md");

    save_note_to_inner(&state, &tab.id, "Budget\n", &chosen.to_string_lossy()).expect("save");

    assert_eq!(row_of(&state, &tab).title, "Plans.md");
    let outcome = auto_retitle_note_inner(&state, &tab.id).expect("retitle");
    assert!(matches!(outcome, RetitleOutcome::Skipped), "{outcome:?}");
    assert_eq!(notes_folder_entries(&state), vec!["Plans.md".to_string()]);
}

#[test]
fn a_tab_with_no_file_is_named_by_making_its_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let tab = blank_tab(&state);

    let named = rename_note_with_undo(&state, &tab.id, "Ideas").expect("the name");

    let doc = named.doc.expect("the tab's row");
    let path = state.notes_root().join("Ideas.txt");
    assert_eq!(doc.id, tab.id);
    assert_eq!(doc.title, "Ideas.txt");
    assert_eq!(opened_path(&doc), path);
    assert_eq!(named.path, path.to_string_lossy());
    assert_eq!(named.undo_token, None, "it had no name to go back to");
    assert_eq!(notes_folder_entries(&state), vec!["Ideas.txt".to_string()]);

    // What was typed before the name and had not been saved goes into it, and
    // the name a person gave stays whatever the first line says.
    type_into(&state, &tab, "Budget\n");
    assert_eq!(
        std::fs::read_to_string(&path).expect("the file"),
        "Budget\n"
    );
    let outcome = auto_retitle_note_inner(&state, &tab.id).expect("retitle");
    assert!(matches!(outcome, RetitleOutcome::Skipped), "{outcome:?}");
    assert_eq!(notes_folder_entries(&state), vec!["Ideas.txt".to_string()]);
}

#[test]
fn a_tab_with_no_file_keeps_the_format_its_name_spells() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let tab = blank_tab(&state);

    let named = rename_note_with_undo(&state, &tab.id, " Ideas.MD ").expect("the name");

    assert_eq!(named.doc.expect("its row").title, "Ideas.md");
    assert_eq!(notes_folder_entries(&state), vec!["Ideas.md".to_string()]);
}

#[test]
fn a_name_a_tab_with_no_file_cannot_have_makes_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let tab = blank_tab(&state);
    let taken = state.notes_root().join("Ideas.txt");
    std::fs::write(&taken, "somebody else's\n").expect("the file in the way");

    for (typed, refusal) in [
        ("  ", NAME_IS_EMPTY.to_string()),
        ("///", NAME_IS_EMPTY.to_string()),
        ("Ideas", name_is_taken("Ideas.txt")),
        ("ideas.txt", name_is_taken("ideas.txt")),
    ] {
        let error = rename_note_with_undo(&state, &tab.id, typed).expect_err("refused");
        assert_eq!(error, refusal, "{typed:?}");
    }

    let row = row_of(&state, &tab);
    assert_eq!((row.source_path, row.title), (None, tab.title.clone()));
    assert_eq!(notes_folder_entries(&state), vec!["Ideas.txt".to_string()]);
    assert_eq!(
        std::fs::read_to_string(&taken).expect("the file in the way"),
        "somebody else's\n"
    );
}

#[test]
fn a_tab_with_no_file_cannot_take_the_name_of_a_tab_whose_file_is_gone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let gone = state.notes_root().join("Gone.txt");
    std::fs::write(&gone, "gone\n").expect("a file");
    let on_it = open_file_from_path(&state, &gone.to_string_lossy())
        .expect("open")
        .doc
        .expect("its tab");
    std::fs::remove_file(&gone).expect("the file goes");
    let tab = blank_tab(&state);

    for typed in ["Gone", "gone.txt"] {
        let error = rename_note_with_undo(&state, &tab.id, typed).expect_err("a tab is on it");
        assert_eq!(
            error, "Pick another name: \"Gone.txt\" is open in a tab.",
            "{typed:?}"
        );
    }
    assert!(notes_folder_entries(&state).is_empty());
    let row = row_of(&state, &tab);
    assert_eq!((row.source_path, row.title), (None, tab.title.clone()));

    close_buffer_inner(&state, &on_it.id).expect("close");
    rename_note_inner(&state, &tab.id, "Gone").expect("the name is free");
    assert_eq!(opened_path(&row_of(&state, &tab)), gone);
}

#[test]
fn a_file_its_tab_could_not_take_is_not_left_in_the_folder() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let tab = blank_tab(&state);

    let refuse = |_: &BufferStore, _: &str, _: &str, _: &str, _: &MovedFile, _: &str| {
        Err(StorageError::Consistency {
            message: "the row cannot be written".to_string(),
        })
    };
    rename_note_recording(&state, &tab.id, "Ideas", &refuse).expect_err("the row");
    assert!(notes_folder_entries(&state).is_empty());
    assert_eq!(row_of(&state, &tab).source_path, None);

    rename_note_inner(&state, &tab.id, "Ideas").expect("the name is free");
    assert_eq!(notes_folder_entries(&state), vec!["Ideas.txt".to_string()]);
}

#[test]
fn a_file_made_by_naming_its_tab_is_announced_once_the_index_holds_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let tab = blank_tab(&state);
    let heard = Arc::new(StdMutex::new(Vec::new()));
    let (sink, index) = (Arc::clone(&heard), state.notes_index.clone());
    state.event_bus.subscribe(move |event| {
        if let JotraEvent::NotesIndexed { paths, .. } = event {
            let rows = index.note_paths().expect("the index");
            sink.lock().expect("heard").push((paths.clone(), rows));
        }
    });

    rename_note_with_undo(&state, &tab.id, "Ideas").expect("the name");

    let key = notes_index::index_key(&state.notes_root().join("Ideas.txt"));
    let heard = heard.lock().expect("heard");
    let [(paths, rows)] = heard.as_slice() else {
        panic!("one new file is one announcement: {heard:?}");
    };
    assert_eq!(paths, &vec![key.clone()]);
    assert!(rows.contains(&key), "{rows:?}");
}

/// Waits until `count` pieces of work want `note`'s turn, the one that has it
/// included.
fn wait_for_turns(state: &AppState, note: &BufferDocument, count: u64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while state.buffer_writes.outstanding(&note.id) < count {
        assert!(Instant::now() < deadline, "nobody asked for the turn");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_name_typed_while_the_first_line_is_read_stays() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = Arc::new(launch(dir.path()));
    let note = finish(&state).expect("a file");
    type_into(&state, &note, "Budget\n");

    let earlier = state.buffer_writes.turn(&note.id);
    let typed = {
        let (state, id) = (Arc::clone(&state), note.id.clone());
        std::thread::spawn(move || rename_note_inner(&state, &id, "Plans"))
    };
    wait_for_turns(&state, &note, 2);
    let automatic = {
        let (state, id) = (Arc::clone(&state), note.id.clone());
        std::thread::spawn(move || auto_retitle_note_inner(&state, &id))
    };
    wait_for_turns(&state, &note, 3);
    drop(earlier);

    typed.join().expect("no panic").expect("the typed name");
    let outcome = automatic.join().expect("no panic").expect("retitle");
    assert!(matches!(outcome, RetitleOutcome::Skipped), "{outcome:?}");
    assert_eq!(notes_folder_entries(&state), vec!["Plans.txt".to_string()]);
}

#[test]
fn closing_a_tab_names_a_file_of_one_line() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let note = finish(&state).expect("a file");
    type_into(&state, &note, "Buy milk");

    close_buffer_inner(&state, &note.id).expect("close");

    let row = row_of(&state, &note);
    assert_eq!(row.status, BufferStatus::History);
    assert_eq!(row.title, "Buy milk.txt");
    assert_eq!(opened_path(&row), state.notes_root().join("Buy milk.txt"));
    assert_eq!(
        notes_folder_entries(&state),
        vec!["Buy milk.txt".to_string()]
    );
    assert!(
        state.retitle_watch.answer(&opened_path(&note)).is_none()
            && state.retitle_watch.answer(&opened_path(&row)).is_none(),
        "it is answered for once"
    );
}

#[test]
fn closing_several_tabs_names_each_file_of_one_line() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let first = finish(&state).expect("a file");
    let second = new_note_inner(&state).expect("another");
    let blank = blank_tab(&state);
    type_into(&state, &first, "Buy milk");
    type_into(&state, &second, "Call the bank");

    let ids = [first.id.clone(), second.id.clone(), blank.id.clone()];
    close_buffers_inner(&state, &ids).expect("close");

    assert_eq!(
        notes_folder_entries(&state),
        vec!["Buy milk.txt".to_string(), "Call the bank.txt".to_string()]
    );
}

#[test]
fn quitting_names_the_files_of_one_line_still_open() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let first = finish(&state).expect("a file");
    let second = new_note_inner(&state).expect("another");
    let blank = blank_tab(&state);
    type_into(&state, &first, "Buy milk");
    type_into(&state, &second, "Call the bank\nbefore noon");

    name_files_left_at_quit(&state);

    assert_eq!(
        notes_folder_entries(&state),
        vec!["Buy milk.txt".to_string(), "Call the bank.txt".to_string()]
    );
    let row = row_of(&state, &first);
    assert_eq!(
        (row.status, row.title.as_str()),
        (BufferStatus::Active, "Buy milk.txt")
    );
    assert_eq!(row_of(&state, &blank).source_path, None);
}

#[test]
fn quitting_does_not_wait_for_a_save_or_a_folder_that_never_answers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = Arc::new(launch(dir.path()));
    let note = finish(&state).expect("a file");
    type_into(&state, &note, "Buy milk");
    let quit = |state: &Arc<AppState>| {
        let (done, quit) = mpsc::channel();
        let naming = {
            let state = Arc::clone(state);
            std::thread::spawn(move || {
                name_files_left_at_quit(&state);
                let _ = done.send(());
            })
        };
        (quit.recv_timeout(Duration::from_secs(5)), naming)
    };

    let saving = state.buffer_writes.turn(&note.id);
    let (answer, naming) = quit(&state);
    drop(saving);
    naming.join().expect("no panic");
    assert_eq!(answer, Ok(()), "the quit waited for the save");

    let silent = lookup::stop_answering(&state.notes_root());
    let (answer, naming) = quit(&state);
    drop(silent);
    naming.join().expect("no panic");
    assert_eq!(answer, Ok(()), "the quit waited for the folder");

    assert_eq!(row_of(&state, &note).source_path, note.source_path);
    name_files_left_at_quit(&state);
    assert_eq!(row_of(&state, &note).title, "Buy milk.txt");
}

#[test]
fn quitting_names_a_file_after_the_line_its_last_save_brings() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = Arc::new(launch(dir.path()));
    let note = finish(&state).expect("a file");
    type_into(&state, &note, "Bud");

    let saving = state.buffer_writes.turn(&note.id);
    let quitting = {
        let state = Arc::clone(&state);
        std::thread::spawn(move || name_files_left_at_quit(&state))
    };
    wait_for_turns(&state, &note, 2);
    save_in_turn(&state, &saving, "Budget for June").expect("the save");
    drop(saving);
    quitting.join().expect("no panic");

    assert_eq!(
        notes_folder_entries(&state),
        vec!["Budget for June.txt".to_string()]
    );
}

#[test]
fn a_file_whose_save_does_not_land_holds_up_no_other() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = Arc::new(launch(dir.path()));
    let stuck = finish(&state).expect("a file");
    let landing = new_note_inner(&state).expect("another");
    let saved = new_note_inner(&state).expect("a third");
    type_into(&state, &stuck, "Buy milk");
    type_into(&state, &landing, "Bud");
    type_into(&state, &saved, "Call the bank");

    let never_lands = state.buffer_writes.turn(&stuck.id);
    let saving = state.buffer_writes.turn(&landing.id);
    let quitting = {
        let state = Arc::clone(&state);
        std::thread::spawn(move || name_files_left_at_quit(&state))
    };
    wait_for_turns(&state, &stuck, 2);
    save_in_turn(&state, &saving, "Budget for June").expect("the save");
    drop(saving);
    quitting.join().expect("no panic");
    drop(never_lands);

    assert_eq!(row_of(&state, &stuck).source_path, stuck.source_path);
    assert_eq!(row_of(&state, &landing).title, "Budget for June.txt");
    assert_eq!(row_of(&state, &saved).title, "Call the bank.txt");
}

#[test]
fn a_file_closing_cannot_name_closes_under_the_name_it_has() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let touched = finish(&state).expect("a file");
    type_into(&state, &touched, "Grocery list");
    state.retitle_watch.changed_outside(&opened_path(&touched));
    let unnameable = new_note_inner(&state).expect("another");
    type_into(&state, &unnameable, "Buy milk");
    std::fs::write(state.notes_root().join("Buy milk.txt"), "theirs\n").expect("in the way");

    for note in [&touched, &unnameable] {
        close_buffer_inner(&state, &note.id).expect("close");
        let row = row_of(&state, note);
        assert_eq!(row.status, BufferStatus::History);
        assert_eq!(row.source_path, note.source_path);
        assert!(opened_path(&row).is_file());
    }
}

#[test]
fn a_tab_closes_without_waiting_for_a_file_that_does_not_answer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = Arc::new(launch(dir.path()));
    let note = finish(&state).expect("a file");
    type_into(&state, &note, "Buy milk");

    let silent = lookup::stop_answering(&state.notes_root());
    let (done, closed) = mpsc::channel();
    let closing = {
        let (state, id) = (Arc::clone(&state), note.id.clone());
        std::thread::spawn(move || {
            let _ = done.send(close_buffer_inner(&state, &id));
        })
    };
    let answer = closed.recv_timeout(Duration::from_secs(5));
    drop(silent);
    closing.join().expect("no panic");

    assert_eq!(answer, Ok(Ok(())), "the close waited for the folder");
    assert_eq!(row_of(&state, &note).status, BufferStatus::History);
}

#[test]
fn a_first_save_under_way_when_the_folder_changes_keeps_its_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let elsewhere = tempfile::tempdir().expect("another folder");
    let state = Arc::new(launch(dir.path()));
    let left = state.notes_root();
    let tab = blank_tab(&state);

    let silent = lookup::stop_answering(&left);
    let saving = {
        let (state, id) = (Arc::clone(&state), tab.id.clone());
        std::thread::spawn(move || save_buffer_content_inner(&state, &id, "first\n"))
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while silent.waiting() == 0 {
        assert!(
            Instant::now() < deadline,
            "the save never listed the folder"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    use_notes_folder_at(&state, elsewhere.path()).expect("the other folder");
    drop(silent);

    saving
        .join()
        .expect("no panic")
        .expect("the save under way lands");
    let path = opened_path(&row_of(&state, &tab));
    assert!(path.starts_with(&left), "{} is not there", path.display());
    type_into(&state, &tab, "second\n");
    assert_eq!(
        std::fs::read_to_string(&path).expect("its file"),
        "second\n"
    );
    assert!(notes_folder_entries(&state).is_empty());
}

/// The folder takes files and lists none, so the first save tries a name that
/// is another program's file.
#[cfg(unix)]
#[test]
fn a_name_another_program_has_gives_no_permission_to_write_its_file() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let root = state.notes_root();
    let tab = blank_tab(&state);
    let theirs = root.join(format!("{}.txt", tab.title));
    std::fs::write(&theirs, "theirs").expect("their file");

    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o300)).expect("unlisted");
    let saved = save_buffer_content_inner(&state, &tab.id, "ours");
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).expect("listed");

    saved.expect("the save lands");
    assert_eq!(
        std::fs::read_to_string(&theirs).expect("their file"),
        "theirs"
    );
    let ours = opened_path(&row_of(&state, &tab));
    assert_ne!(ours, theirs);
    let may_write = |path: &std::path::Path| {
        state
            .authorized_paths
            .is_blessed_source(&path.to_string_lossy())
    };
    assert!(may_write(&ours) && !may_write(&theirs));
}

#[test]
fn a_note_something_else_has_touched_is_offered_the_rename_instead() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let since = Utc::now();
    let note = finish_first_run_inner(&state, FileExtension::Md, &[])
        .expect("the screen is answered")
        .expect("a file");
    let path = opened_path(&note);

    type_into(&state, &note, "# Grocery list\n");
    state.retitle_watch.changed_outside(&path);

    let outcome = auto_retitle_note_inner(&state, &note.id).expect("retitle");
    let RetitleOutcome::Ask { title } = outcome else {
        panic!("a note something else has touched is asked about, not renamed");
    };
    assert_eq!(title, "Grocery list");
    let name = minted_file(&state, since, "md", "nothing moved");

    // Taking the offer lands the same file name the unasked rename would
    // have, and it carries the links with it: the offer is only reached
    // because something outside Jotra already touched the note, which is when
    // a link naming it can exist.
    let journal = state.notes_root().join("Journal.md");
    let stem = std::path::Path::new(&name)
        .file_stem()
        .expect("a stem")
        .to_string_lossy()
        .into_owned();
    std::fs::write(&journal, format!("see [[{stem}]]\n")).expect("a file that links to it");
    state
        .notes_index
        .reconcile(&state.notes_root(), &|| false, &|_| false)
        .expect("index");

    let outcome = jotra_tauri_lib::commands::notes::rename_note_with_links_inner(
        &state,
        &path.to_string_lossy(),
        &title,
        true,
    )
    .expect("rename");

    assert_eq!(
        outcome.updated, 1,
        "the note that linked to it was rewritten"
    );
    assert_eq!(
        std::fs::read_to_string(&journal).expect("the linking note"),
        "see [[Grocery list]]\n"
    );
    assert_eq!(
        notes_folder_entries(&state),
        vec!["Grocery list.md".to_string(), "Journal.md".to_string()]
    );
}

#[test]
fn a_file_with_no_first_line_yet_is_left_alone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let since = Utc::now();
    let note = finish(&state).expect("a file");

    assert!(matches!(
        auto_retitle_note_inner(&state, &note.id).expect("retitle"),
        RetitleOutcome::NotYet
    ));
    minted_file(&state, since, "txt", "the file keeps its minted name");
}

#[test]
fn a_file_that_opens_with_frontmatter_keeps_its_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let since = Utc::now();
    let note = finish(&state).expect("a file");

    type_into(&state, &note, "---\ntitle: Grocery list\n---\n\nmilk\n");

    // Not `NotYet`: the fence is the first line for good, so nothing is
    // gained by reading the file again on every later save.
    assert!(matches!(
        auto_retitle_note_inner(&state, &note.id).expect("retitle"),
        RetitleOutcome::Skipped
    ));
    minted_file(&state, since, "txt", "the file keeps its minted name");
}

#[test]
fn a_launch_nobody_typed_in_still_records_itself_and_keeps_the_hint() {
    let dir = tempfile::tempdir().expect("tempdir");

    let first = launch(dir.path());
    let since = Utc::now();
    finish(&first).expect("the first launch opens a file");
    drop(first);

    // Quit before the first keystroke: the config is there, and the one line
    // is still undismissed because nothing dismissed it.
    assert!(config_file(dir.path()).is_file());
    let second = launch(dir.path());
    let state = first_run_state_inner(&second).expect("first-run state");
    assert!(!state.first_run, "a config file means a later launch");
    assert!(!state.hint_dismissed, "nothing dismissed the line");
    assert!(finish(&second).is_none(), "a later launch mints nothing");
    minted_file(
        &second,
        since,
        "txt",
        "one file, from the launch that made it",
    );
}

#[test]
fn a_folder_of_plain_text_is_a_folder_with_work_in_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let notes = tempfile::tempdir().expect("notes dir");
    let existing = notes.path().join("notes.txt");
    std::fs::write(&existing, "My existing notes\n").expect("a plain-text file");

    // Somebody who deleted the config: the launch reads as a first one, and
    // the folder is not empty.
    let state = launch_with_notes(dir.path(), notes.path());
    assert!(state.first_run);
    let note = finish(&state).expect("the file that is already there");

    assert_eq!(
        notes_folder_entries(&state),
        vec!["notes.txt".to_string()],
        "nothing was minted"
    );
    assert_eq!(
        std::fs::read_to_string(&existing).expect("the file"),
        "My existing notes\n",
        "and nothing was written over"
    );
    assert_eq!(opened_path(&note).file_name(), existing.file_name());

    // A file Jotra did not mint is never renamed from its own first line: only
    // minting arms the watch.
    assert!(state.retitle_watch.answer(&opened_path(&note)).is_none());
}

#[test]
fn a_folder_that_already_holds_files_opens_the_newest_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let notes = tempfile::tempdir().expect("notes dir");
    let older = notes.path().join("Older.md");
    let newer = notes.path().join("Newer.md");
    std::fs::write(&older, "Last month\n").expect("the older note");
    std::fs::write(&newer, "Yesterday\n").expect("the newer note");
    let an_hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(&older)
        .expect("the older note")
        .set_modified(an_hour_ago)
        .expect("an older timestamp");

    let state = launch_with_notes(dir.path(), notes.path());
    let note = finish(&state).expect("the newest file");

    assert_eq!(opened_path(&note).file_name(), newer.file_name());
    assert_eq!(
        notes_folder_entries(&state),
        vec!["Newer.md".to_string(), "Older.md".to_string()],
        "nothing was minted"
    );
}

#[test]
fn a_rename_the_guard_refuses_leaves_the_file_answerable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());
    let note = finish(&state).expect("a file");
    let path = opened_path(&note);

    // The name the first line asks for is already taken, so the rename is
    // refused rather than made.
    let taken = state.notes_root().join("Grocery list.txt");
    std::fs::write(&taken, "somebody else's file\n").expect("the file in the way");
    type_into(&state, &note, "Grocery list\n");
    assert!(auto_retitle_note_inner(&state, &note.id).is_err());

    // The refusal answered nothing, so the file is still watched and the next
    // save still gets its name.
    assert!(state.retitle_watch.answer(&path).is_some());
    std::fs::remove_file(&taken).expect("the file in the way goes");
    assert!(matches!(
        auto_retitle_note_inner(&state, &note.id).expect("retitle"),
        RetitleOutcome::Renamed { .. }
    ));
    assert_eq!(
        notes_folder_entries(&state),
        vec!["Grocery list.txt".to_string()]
    );
}

#[test]
fn a_launch_that_finds_open_tabs_leaves_them_to_the_frontend() {
    let dir = tempfile::tempdir().expect("tempdir");
    let notes = tempfile::tempdir().expect("notes dir");
    std::fs::write(notes.path().join("Other.md"), "Something else\n").expect("a note");

    let first = launch_with_notes(dir.path(), notes.path());
    let opened = finish(&first).expect("the note that is already there");
    assert_eq!(opened_path(&opened).file_name(), Some("Other.md".as_ref()));
    drop(first);

    // The config goes, the database stays: the launch reads as a first one
    // again, but the row from the last session is still open, so the frontend
    // restores it and nothing here opens anything.
    std::fs::remove_file(config_file(dir.path())).expect("the config goes");
    let second = launch_with_notes(dir.path(), notes.path());
    assert!(second.first_run);
    assert!(
        finish(&second).is_none(),
        "the tabs the last session left are the launch's answer"
    );
    assert_eq!(
        notes_folder_entries(&second),
        vec!["Other.md".to_string()],
        "nothing was minted"
    );
}

#[test]
fn the_apps_the_screen_was_answered_with_are_written_with_the_format() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());

    finish_first_run_inner(&state, FileExtension::Txt, &[AppId::Chat, AppId::Tags])
        .expect("the screen is answered");

    let written = std::fs::read_to_string(config_file(dir.path())).expect("the config");
    let on_disk = JotraConfig::parse(&written).expect("the config parses");
    assert_eq!(
        on_disk.apps_on().into_iter().collect::<Vec<_>>(),
        vec![AppId::Chat, AppId::Tags],
        "the two apps switched on are on, and nothing else"
    );
    let live = state.config.lock().expect("config").clone();
    assert_eq!(
        live.apps_on(),
        on_disk.apps_on(),
        "and the running copy agrees"
    );
}

#[test]
fn a_launch_answered_with_no_apps_writes_every_app_off_and_a_quiet_sidebar() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = launch(dir.path());

    finish(&state);

    let written = std::fs::read_to_string(config_file(dir.path())).expect("the config");
    let on_disk = JotraConfig::parse(&written).expect("the config parses");
    assert!(on_disk.apps_on().is_empty(), "{written}");
    assert_eq!(
        on_disk.sidebar.hidden,
        vec![SidebarSection::Recent],
        "the sidebar is the file tree and search"
    );
}
