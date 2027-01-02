//! The notes folder as Settings drives it: where it is, moving it, emptying
//! the archive into it, and the report the migration left (ADR-028 §2, §4).

#[path = "support/app_state.rs"]
mod app_state;
#[path = "support/fed_watchers.rs"]
mod fed_watchers;
#[path = "support/locked_folder.rs"]
mod locked_folder;

use app_state::AppStateBuilder;
use fed_watchers::FedWatchers;
use locked_folder::LockedFolder;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use chrono::Utc;
use jotra_core::buffer::document::{BufferDocument, BufferStatus};
use jotra_core::events::bus::JotraEvent;
use jotra_core::notes::containment::lookup::{self, StoppedShare};
use jotra_core::watcher::ignore::source_key;
use jotra_storage::database::connection::open_database;
use jotra_storage::database::queries;
use jotra_storage::notes_migration::{MigrationReport, RowOutcome};
use jotra_storage::schema_meta::{self, KEY_NOTES_MIGRATION_REPORT};
use jotra_tauri_lib::commands::buffer::{
    close_buffer_inner, restore_note_file_inner, save_buffer_content_inner,
};
use jotra_tauri_lib::commands::file::authorize_source_write;
use jotra_tauri_lib::commands::inbox::set_inbox_path_from_path;
use jotra_tauri_lib::commands::note_history::{
    note_version_content_inner, note_versions_inner, restore_note_version_for_tab,
};
use jotra_tauri_lib::commands::notes::{
    dismiss_notes_migration_report_inner, migrated_files_to_show, move_archived_notes_inner,
    move_notes_folder_to, notes_folder_info, notes_migration_notice, notes_migration_report,
    use_notes_folder_at, watch_folders_left, MoveNotesOutcome,
};
use jotra_tauri_lib::commands::workspace::{
    list_workspace_dir_inner, set_workspace_root_from_path,
};
use jotra_tauri_lib::state::{
    resolve_and_create_notes_root, AppState, NotesRootFallback, NotesRootFallbackReason,
};
use jotra_tauri_lib::watcher::handler::start_notes_watcher;
use tempfile::TempDir;

fn make_state_at(dir: &TempDir, notes_name: &str, fallback: Option<NotesRootFallback>) -> AppState {
    AppStateBuilder::new(&dir.path().join("data"))
        .notes_dir(dir.path().join(notes_name))
        .notes_root_fallback(fallback)
        .build()
}

fn make_state(dir: &TempDir) -> AppState {
    make_state_at(dir, "Jotra", None)
}

/// Inserts a row pointing at `source_path`, as an opened file would.
fn seed_row(state: &AppState, id: &str, source_path: Option<&str>) {
    let now = Utc::now();
    let doc = BufferDocument {
        id: id.to_string(),
        title: format!("{id}.md"),
        filename: format!("{id}.txt"),
        status: BufferStatus::Active,
        language: None,
        source_path: source_path.map(str::to_string),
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
    let store = state.store.lock().expect("lock");
    store.open_from_path(&doc, "").expect("insert row");
}

/// The database file, which a test opens its own connection to.
///
/// The store keeps its connection and does not lend it out; WAL permits a
/// second one, which is how the layout store already works.
fn db_path(state: &AppState) -> std::path::PathBuf {
    state.jotra_dir.join("jotra.db")
}

fn source_path_of(state: &AppState, id: &str) -> Option<String> {
    let store = state.store.lock().expect("lock");
    store.get(id).expect("row").source_path
}

#[test]
fn move_refuses_when_the_destination_has_a_colliding_name_and_names_it() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();

    std::fs::write(from.join("Grocery list.md"), "mine").expect("seed");
    std::fs::write(from.join("Recipes.md"), "mine too").expect("seed");
    let to = dir.path().join("Elsewhere");
    std::fs::create_dir_all(&to).expect("destination");
    std::fs::write(to.join("grocery list.md"), "theirs").expect("seed");

    let outcome = move_notes_folder_to(&state, &to).expect("move");

    assert_eq!(outcome.collided, vec!["Grocery list.md".to_string()]);
    assert_eq!(outcome.moved, 0);
    assert_eq!(outcome.new_root, from.to_string_lossy());
    assert_eq!(state.notes_root(), from, "the folder did not move");
    assert!(from.join("Recipes.md").exists(), "nothing else moved");
    assert_eq!(
        std::fs::read_to_string(to.join("grocery list.md")).expect("read"),
        "theirs",
        "the file already there is untouched"
    );
}

#[test]
fn move_rewrites_source_paths_for_every_row_under_the_old_root() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();

    std::fs::create_dir_all(from.join("projects")).expect("subfolder");
    std::fs::write(from.join("One.md"), "one").expect("seed");
    std::fs::write(from.join("projects").join("Two.md"), "two").expect("seed");
    let outside = dir.path().join("outside.md");
    std::fs::write(&outside, "somebody else's").expect("seed");

    seed_row(&state, "one", Some(&from.join("One.md").to_string_lossy()));
    seed_row(
        &state,
        "two",
        Some(&from.join("projects").join("Two.md").to_string_lossy()),
    );
    seed_row(&state, "outside", Some(&outside.to_string_lossy()));

    let to = dir.path().join("Elsewhere");
    let outcome = move_notes_folder_to(&state, &to).expect("move");
    let to = jotra_tauri_lib::security::canonicalize_root(&to).expect("canonical");

    assert_eq!(outcome.moved, 2);
    assert!(outcome.collided.is_empty());
    assert_eq!(state.notes_root(), to);
    assert_eq!(
        source_path_of(&state, "one").as_deref(),
        Some(to.join("One.md").to_string_lossy().as_ref())
    );
    assert_eq!(
        source_path_of(&state, "two").as_deref(),
        Some(
            to.join("projects")
                .join("Two.md")
                .to_string_lossy()
                .as_ref()
        )
    );
    assert_eq!(
        source_path_of(&state, "outside").as_deref(),
        Some(outside.to_string_lossy().as_ref()),
        "a file outside the notes folder keeps its own path"
    );

    let config = state.config.lock().expect("lock");
    assert_eq!(
        config.notes.root.as_deref(),
        Some(to.to_string_lossy().as_ref())
    );
}

#[test]
fn notes_folder_path_round_trips_spaces_apostrophe_and_arabic() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);

    let awkward = dir.path().join("It's a folder").join("مجلد ملاحظات");
    std::fs::create_dir_all(&awkward).expect("awkward folder");
    std::fs::write(state.notes_root().join("ملاحظة.md"), "نص").expect("seed");
    seed_row(
        &state,
        "arabic",
        Some(&state.notes_root().join("ملاحظة.md").to_string_lossy()),
    );

    let outcome = move_notes_folder_to(&state, &awkward).expect("move");
    let awkward = jotra_tauri_lib::security::canonicalize_root(&awkward).expect("canonical");

    assert_eq!(outcome.moved, 1);
    assert_eq!(outcome.new_root, awkward.to_string_lossy());

    let info = notes_folder_info(&state);
    assert_eq!(info.path, awkward.to_string_lossy());
    assert!(
        info.display_path.ends_with("مجلد ملاحظات"),
        "{}",
        info.display_path
    );
    assert_eq!(info.fallback, None);

    let moved = awkward.join("ملاحظة.md");
    assert_eq!(std::fs::read_to_string(&moved).expect("read"), "نص");
    assert_eq!(
        source_path_of(&state, "arabic").as_deref(),
        Some(moved.to_string_lossy().as_ref())
    );
    assert!(state.is_within_notes(&moved.to_string_lossy()));

    save_buffer_content_inner(&state, "arabic", "نص محفوظ").expect("save through the write gate");

    assert_eq!(
        std::fs::read(&moved).expect("read back"),
        "نص محفوظ".as_bytes(),
        "the bytes on disk are the ones that were saved"
    );
    assert_eq!(
        source_path_of(&state, "arabic").as_deref(),
        Some(moved.to_string_lossy().as_ref()),
        "the row still names the file the save landed in"
    );
    assert_eq!(moved.parent(), Some(awkward.as_path()));

    seed_row(&state, "minted", None);
    save_buffer_content_inner(&state, "minted", "ملاحظة جديدة").expect("mint a file and save it");

    let minted = source_path_of(&state, "minted").expect("the note was given a file");
    let minted = std::path::Path::new(&minted);
    assert_eq!(minted.parent(), Some(awkward.as_path()));
    assert_eq!(
        std::fs::read(minted).expect("read back"),
        "ملاحظة جديدة".as_bytes()
    );
}

#[test]
fn the_folder_row_names_the_one_that_could_not_be_used() {
    let dir = TempDir::new().expect("temp");
    let state = make_state_at(
        &dir,
        "Jotra",
        Some(NotesRootFallback {
            from: "/nope/Jotra".to_string(),
            reason: NotesRootFallbackReason::Unusable,
        }),
    );
    let info = notes_folder_info(&state);
    assert_eq!(
        info.fallback,
        Some(NotesRootFallback {
            from: "/nope/Jotra".to_string(),
            reason: NotesRootFallbackReason::Unusable,
        })
    );
    assert_eq!(info.path, state.notes_root().to_string_lossy());
}

#[test]
fn the_folder_row_carries_the_sync_service_over_the_wire() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);

    let info = notes_folder_info(&state);
    assert_eq!(
        info.sync_provider, None,
        "a folder in no synced tree names no service"
    );

    let payload = serde_json::to_value(&info).expect("serialize");
    assert!(
        payload.get("sync_provider").is_some(),
        "the field is always on the payload, so the row can render from it"
    );
    assert_eq!(payload["sync_provider"], serde_json::Value::Null);
}

#[test]
fn move_archived_notes_dedupes_and_updates_rows() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let notes = state.notes_root();
    let archive = state.jotra_dir.join("archive");
    std::fs::create_dir_all(&archive).expect("archive");

    std::fs::write(notes.join("Meeting.md"), "the note already there").expect("seed");
    std::fs::write(archive.join("Meeting.md"), "archived one").expect("seed");
    std::fs::write(archive.join("Ideas.md"), "archived two").expect("seed");

    seed_archived_row(&state, "meeting", &archive.join("Meeting.md"));
    seed_archived_row(&state, "ideas", &archive.join("Ideas.md"));

    let outcome = move_archived_notes_inner(&state).expect("move the archive");

    assert_eq!(outcome.moved, 2);
    assert_eq!(outcome.collided, vec!["Meeting.md".to_string()]);
    assert_eq!(
        std::fs::read_to_string(notes.join("Meeting.md")).expect("read"),
        "the note already there",
        "the note already in the folder is untouched"
    );
    assert_eq!(
        std::fs::read_to_string(notes.join("Meeting-2.md")).expect("read"),
        "archived one"
    );
    assert_eq!(
        source_path_of(&state, "meeting").as_deref(),
        Some(notes.join("Meeting-2.md").to_string_lossy().as_ref())
    );
    assert_eq!(
        source_path_of(&state, "ideas").as_deref(),
        Some(notes.join("Ideas.md").to_string_lossy().as_ref())
    );

    assert_eq!(
        queries::get_migrated_path(
            &open_database(&db_path(&state)).expect("open db"),
            "meeting"
        )
        .expect("migrated path")
        .as_deref(),
        Some(notes.join("Meeting-2.md").to_string_lossy().as_ref()),
        "the record no longer names the archive"
    );
    assert!(
        !archive.join("Meeting.md").exists() && !archive.join("Ideas.md").exists(),
        "the archive is empty"
    );
}

/// A closed row whose text the notes migration put into the archive, at `file`.
fn seed_archived_row(state: &AppState, id: &str, file: &Path) {
    seed_row(state, id, None);
    state.store.lock().expect("lock").close(id).expect("close");
    let conn = open_database(&db_path(state)).expect("open db");
    queries::mark_migrated(&conn, id, &file.to_string_lossy(), 0).expect("mark");
}

/// The tab shows no text of that file, and its first save would put what it
/// shows in the file's place.
#[test]
fn an_open_tab_is_not_put_on_the_archived_file_of_its_row() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let archive = state.jotra_dir.join("archive");
    std::fs::create_dir_all(&archive).expect("archive");
    std::fs::write(archive.join("Ideas.md"), "archived").expect("seed");
    seed_archived_row(&state, "ideas", &archive.join("Ideas.md"));
    let store = state.store.lock().expect("lock");
    store.restore("ideas").expect("opened again");
    drop(store);

    move_archived_notes_inner(&state).expect("move the archive");
    assert_eq!(source_path_of(&state, "ideas"), None);
    save_buffer_content_inner(&state, "ideas", "typed since").expect("save");

    let moved = state.notes_root().join("Ideas.md");
    assert_eq!(std::fs::read_to_string(&moved).expect("read"), "archived");
}

#[test]
fn an_archived_file_whose_row_cannot_follow_stays_in_the_archive() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let archive = state.jotra_dir.join("archive");
    std::fs::create_dir_all(&archive).expect("archive");
    let (first, second) = (archive.join("Arrives.md"), archive.join("Stays.md"));
    for file in [&first, &second] {
        std::fs::write(file, "archived").expect("seed");
    }
    seed_archived_row(&state, "stays", &second);
    let rows = [("gone", &first), ("stays", &second)].map(|(id, file)| {
        let path = file.to_string_lossy().into_owned();
        (id.to_string(), RowOutcome::Archived { path })
    });
    put_report(
        &state,
        &MigrationReport {
            archived: 2,
            rows: rows.to_vec(),
            ..MigrationReport::default()
        },
    );
    refuse_new_paths(&state);

    move_archived_notes_inner(&state).expect_err("the row could not follow");

    assert!(state.notes_root().join("Arrives.md").exists());
    assert!(second.exists() && !state.notes_root().join("Stays.md").exists());
    let report = notes_migration_report(&state)
        .expect("report")
        .expect("one");
    assert_eq!((report.migrated, report.archived), (1, 1));
}

// A destination is compared against paths Jotra has resolved, and on macOS a
// temporary folder is handed out as `/var/...` while its resolved form is
// `/private/var/...`. Both refusals have to answer on the resolved pair or
// they never fire on the platform Jotra ships on first.
#[test]
fn a_folder_inside_the_notes_folder_is_refused_whichever_way_it_is_spelled() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    std::fs::write(state.notes_root().join("One.md"), "one").expect("seed");

    let inside = dir.path().join("Jotra").join("deeper");
    let error = move_notes_folder_to(&state, &inside).expect_err("refused");

    assert_eq!(error, "Pick a folder outside your current one.");
    assert!(state.notes_root().join("One.md").exists(), "nothing moved");
}

#[test]
fn a_folder_holding_writs_own_data_is_refused_whichever_way_it_is_spelled() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    std::fs::write(state.notes_root().join("One.md"), "one").expect("seed");
    let before = state.notes_root();

    let error = move_notes_folder_to(&state, dir.path()).expect_err("refused");

    assert_eq!(
        error,
        "Jotra keeps its own data in that folder, so it cannot also hold your files."
    );
    assert_eq!(state.notes_root(), before);
    assert!(before.join("One.md").exists(), "nothing moved");
}

#[test]
fn a_folder_inside_writs_own_data_folder_is_refused_and_nothing_is_created() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    std::fs::write(state.notes_root().join("One.md"), "one").expect("seed");
    let before = state.notes_root();

    let inside = state.jotra_dir.join("archive");
    let error = move_notes_folder_to(&state, &inside).expect_err("refused");

    assert_eq!(
        error,
        "Jotra keeps its own data in that folder, so it cannot also hold your files."
    );
    assert_eq!(state.notes_root(), before);
    assert!(before.join("One.md").exists(), "nothing moved");
    assert!(
        !inside.exists(),
        "a folder that is refused is not created on the way to refusing it"
    );
}

#[test]
fn a_folder_that_does_not_exist_yet_under_the_data_folder_is_refused_before_it_is_created() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    std::fs::write(state.notes_root().join("One.md"), "one").expect("seed");
    let before = state.notes_root();

    let archive = state.jotra_dir.join("archive");
    let two_levels_down = archive.join("new-notes");
    let error = move_notes_folder_to(&state, &two_levels_down).expect_err("refused");

    assert_eq!(
        error,
        "Jotra keeps its own data in that folder, so it cannot also hold your files."
    );
    assert_eq!(state.notes_root(), before);
    assert!(before.join("One.md").exists(), "nothing moved");
    assert!(
        !two_levels_down.exists(),
        "the picked folder was not created"
    );
    assert!(!archive.exists(), "nor the level above it");
}

#[test]
fn the_archive_can_never_become_its_own_destination() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let archive = state.jotra_dir.join("archive");
    std::fs::create_dir_all(&archive).expect("archive");
    std::fs::write(archive.join("Ideas.md"), "archived").expect("seed");

    move_notes_folder_to(&state, &archive).expect_err("the archive cannot be the notes folder");
    assert_ne!(state.notes_root(), archive);

    let outcome = move_archived_notes_inner(&state).expect("move the archive");
    assert_eq!(outcome.moved, 1);
    assert!(
        outcome.collided.is_empty(),
        "nothing was renamed onto itself"
    );
    assert_eq!(
        std::fs::read_to_string(state.notes_root().join("Ideas.md")).expect("read"),
        "archived"
    );
    assert!(!archive.join("Ideas.md").exists(), "the archive is empty");
}

#[test]
fn the_archive_offer_does_not_come_back_after_the_notes_have_been_moved() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let archive = state.jotra_dir.join("archive");
    std::fs::create_dir_all(&archive).expect("archive");
    std::fs::write(archive.join("Ideas.md"), "archived").expect("seed");

    seed_row(&state, "ideas", None);
    let archived_path = archive.join("Ideas.md").to_string_lossy().into_owned();
    queries::mark_migrated(
        &open_database(&db_path(&state)).expect("open db"),
        "ideas",
        &archived_path,
        0,
    )
    .expect("mark");
    put_report(
        &state,
        &MigrationReport {
            ran_at: Utc::now().to_rfc3339(),
            first_ran_at: Utc::now().to_rfc3339(),
            notes_folder: state.notes_root().to_string_lossy().into_owned(),
            archive_folder: archive.to_string_lossy().into_owned(),
            archived: 1,
            rows: vec![(
                "ideas".to_string(),
                RowOutcome::Archived {
                    path: archived_path,
                },
            )],
            ..MigrationReport::default()
        },
    );

    assert_eq!(
        notes_migration_report(&state)
            .expect("report")
            .map(|report| report.archived),
        Some(1)
    );

    let outcome = move_archived_notes_inner(&state).expect("move the archive");
    assert_eq!(outcome.moved, 1);

    // A second launch over the same database, which is where an offer that was
    // only cleared in memory would come back.
    let relaunched = make_state(&dir);
    let report = notes_migration_report(&relaunched)
        .expect("report")
        .expect("still worth showing");
    assert_eq!(report.archived, 0, "the archive is empty and says so");
    assert_eq!(report.migrated, 1, "the note is now a file in the folder");
}

#[test]
fn dismissed_report_stays_dismissed_across_launches() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    store_report(&state);

    let shown = notes_migration_report(&state).expect("report");
    assert_eq!(shown.map(|report| report.migrated), Some(1));

    dismiss_notes_migration_report_inner(&state).expect("dismiss");
    assert_eq!(notes_migration_report(&state).expect("report"), None);

    // A second launch over the same database, which is what "once" has to
    // survive: the dismissal is a row, not a signal in this process.
    let relaunched = make_state(&dir);
    assert_eq!(notes_migration_report(&relaunched).expect("report"), None);
}

#[test]
fn a_run_that_placed_nothing_has_no_report_to_show() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    put_report(&state, &MigrationReport::default());
    assert_eq!(notes_migration_report(&state).expect("report"), None);
}

#[test]
fn pick_notes_folder_move_updates_disk_state_map() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();

    let note = from.join("Open.md");
    std::fs::write(&note, "open in a tab").expect("seed");
    seed_row(&state, "open", Some(&note.to_string_lossy()));
    state.record_disk_state_bytes("open", &note, b"open in a tab");

    let closed = from.join("Closed.md");
    std::fs::write(&closed, "not open").expect("seed");
    seed_row(&state, "closed", Some(&closed.to_string_lossy()));

    let before = state.disk_state("open").expect("recorded");

    let to = dir.path().join("Elsewhere");
    move_notes_folder_to(&state, &to).expect("move");
    let to = jotra_tauri_lib::security::canonicalize_root(&to).expect("canonical");

    let after = state.disk_state("open").expect("still recorded");
    assert_eq!(after.hash, before.hash, "the bytes did not change");
    assert!(
        state.disk_hash_matches("open", b"open in a tab"),
        "the record describes the file in its new home"
    );
    assert!(
        state.disk_state("closed").is_none(),
        "a note Jotra never read is not read now"
    );
    assert!(to.join("Open.md").exists());
}

/// Stores a report describing one migrated note, the way a real run would.
fn store_report(state: &AppState) {
    let report = MigrationReport {
        ran_at: Utc::now().to_rfc3339(),
        first_ran_at: Utc::now().to_rfc3339(),
        notes_folder: state.notes_root().to_string_lossy().into_owned(),
        archive_folder: state
            .jotra_dir
            .join("archive")
            .to_string_lossy()
            .into_owned(),
        migrated: 1,
        rows: vec![(
            "one".to_string(),
            RowOutcome::WrittenToNotes {
                path: "One.md".to_string(),
            },
        )],
        ..MigrationReport::default()
    };
    put_report(state, &report);
}

/// Writes a report into the row the migration stores it in.
fn put_report(state: &AppState, report: &MigrationReport) {
    schema_meta::set(
        &open_database(&db_path(state)).expect("open db"),
        KEY_NOTES_MIGRATION_REPORT,
        &serde_json::to_string(report).expect("serialize"),
    )
    .expect("store the report");
}

#[test]
fn a_notes_folder_set_to_the_archive_boots_with_the_default_one() {
    let dir = TempDir::new().expect("temp");
    let jotra_dir = dir.path().join("data");
    let archive = jotra_dir.join("archive");
    std::fs::create_dir_all(&archive).expect("archive");
    std::fs::write(archive.join("Ideas.md"), "archived").expect("seed");

    let (root, fallback) = resolve_and_create_notes_root(
        jotra_core::notes::NotesRootSources {
            env_override: Some(&archive.to_string_lossy()),
            configured: None,
            default_root: Some(&jotra_dir.join("Jotra")),
            home: Some(dir.path()),
        },
        &jotra_dir,
    )
    .expect("startup resolves a notes folder");

    assert_eq!(
        root,
        jotra_tauri_lib::security::canonicalize_root(&jotra_dir.join("Jotra"))
            .expect("the default under the data folder")
    );
    assert_eq!(
        fallback,
        Some(NotesRootFallback {
            from: archive.to_string_lossy().into_owned(),
            reason: NotesRootFallbackReason::HoldsJotraData,
        }),
        "the Settings row can say which folder was turned down and why"
    );
    assert!(
        archive.join("Ideas.md").exists(),
        "the archive was left as it was"
    );
    assert_eq!(
        std::fs::read_dir(&archive)
            .expect("read the archive")
            .count(),
        1,
        "and nothing was created inside it"
    );
}

#[test]
fn a_destination_that_climbs_back_into_the_data_folder_creates_nothing() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let before = state.notes_root();

    let archive = state.jotra_dir.join("archive");
    let climbing = archive.join("..");
    let error = move_notes_folder_to(&state, &climbing).expect_err("turned down");

    // Unix cannot resolve `..` through a folder that does not exist, so the
    // move is refused as uncheckable; Windows collapses it first and refuses
    // the data folder itself. Both stop before anything is created.
    assert!(
        error == "That folder cannot hold your files."
            || error
                == "Jotra keeps its own data in that folder, so it cannot also hold your files.",
        "unexpected refusal: {error}"
    );
    assert_eq!(state.notes_root(), before);
    assert!(
        !archive.exists(),
        "no folder was created inside the data folder"
    );
}

#[test]
fn moving_the_notes_folder_clears_the_row_naming_the_one_jotra_could_not_use() {
    let dir = TempDir::new().expect("temp");
    let jotra_dir = dir.path().join("data");
    let archive = jotra_dir.join("archive");
    std::fs::create_dir_all(&archive).expect("archive");

    // The fallback startup itself would leave behind, not a hand-written one.
    let (_, fallback) = resolve_and_create_notes_root(
        jotra_core::notes::NotesRootSources {
            env_override: Some(&archive.to_string_lossy()),
            configured: None,
            default_root: Some(&jotra_dir.join("Jotra")),
            home: Some(dir.path()),
        },
        &jotra_dir,
    )
    .expect("startup resolves a notes folder");
    assert!(fallback.is_some(), "the launch this test starts from");

    let state = make_state_at(&dir, "Jotra", fallback);
    std::fs::write(state.notes_root().join("One.md"), "one").expect("seed");
    assert!(
        notes_folder_info(&state).fallback.is_some(),
        "the row says so before the move"
    );

    let destination = dir.path().join("Moved Notes");
    let outcome = move_notes_folder_to(&state, &destination).expect("the move");
    assert_eq!(outcome.moved, 1);

    let info = notes_folder_info(&state);
    assert_eq!(
        info.fallback, None,
        "the settings now name the folder in use, so there is nothing to say"
    );
    assert_eq!(info.path, state.notes_root().to_string_lossy());
}

/// The index's paths for `text`, in rank order.
fn index_paths(state: &AppState, text: &str) -> Vec<String> {
    let query = jotra_core::search::to_prefix_match(text).expect("query");
    let terms = jotra_core::search::search_terms(text);
    state
        .notes_index
        .search_hits(&query, &terms, 50)
        .expect("search_hits")
        .into_iter()
        .map(|hit| hit.path.expect("a notes-index hit carries its path"))
        .collect()
}

#[test]
fn moving_the_notes_folder_reindexes_under_the_new_root_and_forgets_the_old_paths() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();

    std::fs::create_dir_all(from.join("projects")).expect("subfolder");
    let before = from.join("projects").join("Kept.md");
    std::fs::write(&before, "portable sentence").expect("seed");
    state
        .notes_index
        .index_path(&before)
        .expect("index the note where it started");
    assert_eq!(
        index_paths(&state, "portable"),
        vec![jotra_storage::notes_index::index_key(&before)]
    );

    let to = dir.path().join("Elsewhere");
    move_notes_folder_to(&state, &to).expect("move");
    let to = jotra_tauri_lib::security::canonicalize_root(&to).expect("canonical");

    let after = to.join("projects").join("Kept.md");
    assert_eq!(
        index_paths(&state, "portable"),
        vec![jotra_storage::notes_index::index_key(&after)],
        "the hit opens the file where it now is"
    );
    let old_prefix = from.to_string_lossy().into_owned();
    assert!(
        !state
            .notes_index
            .snapshot()
            .expect("snapshot")
            .iter()
            .any(|(path, _, _)| path.starts_with(&old_prefix)),
        "no row is left naming the old folder"
    );
}

#[test]
fn a_save_after_a_move_is_indexed_under_the_new_root() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();
    let seeded = from.join("Later.md");
    std::fs::write(&seeded, "before").expect("seed");
    seed_row(&state, "later", Some(&seeded.to_string_lossy()));

    let to = dir.path().join("Elsewhere");
    move_notes_folder_to(&state, &to).expect("move");
    let to = jotra_tauri_lib::security::canonicalize_root(&to).expect("canonical");

    save_buffer_content_inner(&state, "later", "afterwards").expect("save");
    // A save writes the file and defers the index write (ADR-020); the
    // scheduler calls this when the typing stops.
    state
        .store
        .lock()
        .expect("lock")
        .reindex_buffer("later")
        .expect("the deferred index write");

    assert_eq!(
        index_paths(&state, "afterwards"),
        vec![jotra_storage::notes_index::index_key(&to.join("Later.md"))],
        "the save path indexes under the folder the state names now"
    );
}

#[test]
fn the_notes_watcher_follows_the_folder_to_its_new_root() {
    use jotra_tauri_lib::watcher::handler::classify_notes_event;
    use std::time::{Duration, Instant};

    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();

    let to = dir.path().join("Elsewhere");
    move_notes_folder_to(&state, &to).expect("move");
    let to = jotra_tauri_lib::security::canonicalize_root(&to).expect("canonical");

    assert!(
        state.notes_watcher.lock().expect("lock").is_some(),
        "the move leaves a watcher running"
    );

    // The debouncer's own thread is not driven here: what the restart has to
    // get right is which root the events are judged against, and that is a
    // pure function.
    let arrived = to.join("Arrived.md");
    std::fs::write(&arrived, "new").expect("seed");
    assert!(
        classify_notes_event(
            &arrived,
            &to,
            &state.watcher_ignore,
            Duration::from_secs(5),
            Instant::now(),
        )
        .is_some(),
        "a file created in the new folder is a notes change"
    );
    assert!(
        classify_notes_event(
            &from.join("Arrived.md"),
            &to,
            &state.watcher_ignore,
            Duration::from_secs(5),
            Instant::now(),
        )
        .is_none(),
        "a file in the folder Jotra left is not"
    );
}

#[test]
fn a_move_that_does_not_happen_leaves_the_old_folder_watched() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();
    std::fs::write(from.join("Notes.md"), "mine").expect("seed");
    let to = dir.path().join("Elsewhere");
    std::fs::create_dir_all(&to).expect("destination");
    std::fs::write(to.join("notes.md"), "theirs").expect("seed");

    let outcome = move_notes_folder_to(&state, &to).expect("move");

    assert_eq!(outcome.collided, vec!["Notes.md".to_string()]);
    assert!(
        state.notes_watcher.lock().expect("lock").is_some(),
        "the watcher stopped for the move is running again on the old folder"
    );
}

#[test]
fn a_move_whose_folder_cannot_be_recorded_puts_the_files_back() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();
    std::fs::create_dir_all(from.join("projects")).expect("subfolder");
    std::fs::write(from.join("Notes.md"), "mine").expect("seed");
    std::fs::write(from.join("projects").join("Deep.md"), "deep").expect("seed");
    let to = dir.path().join("Elsewhere");
    std::fs::create_dir_all(&to).expect("destination");
    std::fs::write(to.join("Theirs.md"), "theirs").expect("seed");
    // A folder where config.toml belongs takes no write, on every platform.
    std::fs::create_dir_all(state.config_store.path()).expect("config in the way");

    move_notes_folder_to(&state, &to).expect_err("the folder could not be recorded");

    assert_eq!(state.notes_root(), from, "Jotra still uses the old folder");
    assert_eq!(
        std::fs::read_to_string(from.join("Notes.md")).expect("back"),
        "mine"
    );
    assert_eq!(
        std::fs::read_to_string(from.join("projects").join("Deep.md")).expect("back"),
        "deep"
    );
    assert!(
        !to.join("Notes.md").exists(),
        "nothing stays at the destination"
    );
    assert!(
        !to.join("projects").exists(),
        "nothing stays at the destination"
    );
    assert!(to.join("Theirs.md").exists(), "what was there before stays");
    assert!(
        state.notes_watcher.lock().expect("lock").is_some(),
        "the old folder is watched again"
    );
}

#[test]
fn a_move_asks_for_its_walk_the_way_every_other_walk_is_asked_for() {
    use jotra_core::events::bus::JotraEvent;
    use std::sync::{Arc, Mutex};

    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let swept: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let heard = Arc::clone(&swept);
    state.event_bus.subscribe(move |event| {
        if let JotraEvent::NotesSwept { root } = event {
            heard.lock().expect("lock").push(root.clone());
        }
    });

    let to = dir.path().join("Elsewhere");
    let outcome = move_notes_folder_to(&state, &to).expect("move");

    assert_eq!(*swept.lock().expect("lock"), vec![outcome.new_root]);
}

#[test]
fn a_move_waits_for_an_open_note_whose_save_is_still_landing() {
    use std::time::Duration;

    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();
    let note = from.join("Open.md");
    std::fs::write(&note, "typed").expect("seed");
    seed_row(&state, "open", Some(&note.to_string_lossy()));
    let to = dir.path().join("Elsewhere");

    // A save of the open note holds its turn.
    let saving = state.buffer_writes.turn("open");
    std::thread::scope(|scope| {
        let moving = scope.spawn(|| move_notes_folder_to(&state, &to));
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            note.exists(),
            "nothing moves while a save of an open note is landing"
        );
        drop(saving);
        let outcome = moving.join().expect("the move thread").expect("move");
        assert_eq!(outcome.moved, 1);
    });
    assert!(!note.exists());
}

#[test]
fn using_another_folder_moves_nothing_and_lists_what_it_holds() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();
    let old = from.join("Old.md");
    std::fs::write(&old, "portable old").expect("seed");
    state.notes_index.index_path(&old).expect("index");
    let to = dir.path().join("Vault");
    std::fs::create_dir_all(&to).expect("folder");
    std::fs::write(to.join("New.md"), "portable new").expect("seed");

    let in_force = use_notes_folder_at(&state, &to).expect("use");

    let to = jotra_tauri_lib::security::canonicalize_root(&to).expect("canonical");
    assert_eq!(in_force, to.to_string_lossy());
    assert_eq!(state.notes_root(), to);
    assert_eq!(
        state.config.lock().expect("lock").notes.root.as_deref(),
        Some(in_force.as_str())
    );
    assert_eq!(std::fs::read_to_string(&old).expect("read"), "portable old");
    assert_eq!(
        std::fs::read_dir(&to).expect("list").count(),
        1,
        "nothing was written into the folder"
    );
    assert!(
        index_paths(&state, "portable").is_empty(),
        "the folder left answers nothing while the new one is first read"
    );

    state
        .notes_index
        .reconcile(&to, &|| false, &|_| false)
        .expect("the walk the change asks for");
    assert_eq!(
        index_paths(&state, "portable"),
        vec![jotra_storage::notes_index::index_key(&to.join("New.md"))]
    );
}

#[test]
fn a_tab_keeps_saving_to_the_folder_jotra_left_until_it_closes() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let note = state.notes_root().join("Open.md");
    std::fs::write(&note, "before").expect("seed");
    seed_row(&state, "open", Some(&note.to_string_lossy()));
    let to = dir.path().join("Vault");
    std::fs::create_dir_all(&to).expect("folder");

    use_notes_folder_at(&state, &to).expect("use");

    save_buffer_content_inner(&state, "open", "after").expect("save");
    assert_eq!(std::fs::read_to_string(&note).expect("read"), "after");
    jotra_tauri_lib::commands::buffer::close_buffer_inner(&state, "open").expect("close");
    assert!(
        jotra_tauri_lib::commands::file::authorize_source_write(&state, &note.to_string_lossy())
            .is_err(),
        "a closed file outside the folder is not writable"
    );
}

#[test]
fn another_folder_may_be_inside_the_old_one_but_never_hold_jotras_data() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();

    let error = use_notes_folder_at(&state, &state.jotra_dir.clone()).expect_err("refused");
    assert_eq!(
        error,
        "Jotra keeps its own data in that folder, so it cannot also hold your files."
    );
    assert!(use_notes_folder_at(&state, &from.join("absent")).is_err());
    assert!(!from.join("absent").exists());
    assert_eq!(state.notes_root(), from);

    let inside = from.join("Vault");
    std::fs::create_dir_all(&inside).expect("folder");
    use_notes_folder_at(&state, &inside).expect("use");
    assert_eq!(
        state.notes_root(),
        jotra_tauri_lib::security::canonicalize_root(&inside).expect("canonical")
    );
}

fn canonical(folder: &Path) -> PathBuf {
    jotra_tauri_lib::security::canonicalize_root(folder).expect("canonical")
}

/// A folder beside the notes folder, for Jotra to use instead.
fn another_folder(dir: &TempDir, name: &str) -> PathBuf {
    let folder = dir.path().join(name);
    std::fs::create_dir_all(&folder).expect("folder");
    canonical(&folder)
}

/// Writes `name` into the notes folder and opens a tab on it.
fn open_tab(state: &AppState, id: &str, name: &str, text: &str) -> PathBuf {
    let file = state.notes_root().join(name);
    std::fs::write(&file, text).expect("seed");
    seed_row(state, id, Some(&file.to_string_lossy()));
    state.record_disk_state_bytes(id, &file, text.as_bytes());
    file
}

fn configured_root(state: &AppState) -> Option<String> {
    state.config.lock().expect("lock").notes.root.clone()
}

/// The folder each `NotesSwept` names, from here on.
fn sweeps(state: &AppState) -> Arc<Mutex<Vec<String>>> {
    let swept: Arc<Mutex<Vec<String>>> = Arc::default();
    let heard = Arc::clone(&swept);
    state.event_bus.subscribe(move |event| {
        if let JotraEvent::NotesSwept { root } = event {
            heard.lock().expect("lock").push(root.clone());
        }
    });
    swept
}

fn is_watched(state: &AppState) -> bool {
    state.notes_watcher.lock().expect("lock").is_some()
}

/// Watches the notes folder as a launch does.
fn watch_the_folder_in_use(state: &AppState) {
    let watcher = start_notes_watcher(
        state.event_bus.clone(),
        state.notes_root(),
        state.watcher_ignore.clone(),
        state.open_notes(),
        state.file_tracking(),
    )
    .expect("notes watcher");
    *state.notes_watcher.lock().expect("lock") = Some(watcher);
}

/// The files the notes watcher says changed, as it says so.
fn changes_told(state: &AppState) -> mpsc::Receiver<String> {
    let (heard, changes) = mpsc::channel();
    let heard = Mutex::new(heard);
    state.event_bus.subscribe(move |event| {
        if let JotraEvent::NotesChanged { path, .. } = event {
            let _ = heard.lock().expect("lock").send(path.clone());
        }
    });
    changes
}

/// Hands the running notes watcher a change of `path`.
fn deliver_change(state: &AppState, path: &Path) {
    let watcher = state.notes_watcher.lock().expect("lock");
    watcher
        .as_ref()
        .expect("the folder in use is watched")
        .deliver(&[path.to_path_buf()])
        .expect("deliver");
}

/// A folder where `config.toml` belongs takes no write, on every platform.
fn block_the_config(state: &AppState) {
    std::fs::create_dir_all(state.config_store.path()).expect("config in the way");
}

const CANNOT_HOLD_FILES: &str = "That folder cannot hold your files.";
#[cfg(unix)]
const NAME_CANNOT_BE_SAVED: &str =
    "Jotra can't save that folder's name. Rename the folder, then pick it again.";

/// What `act` answers on a thread of its own, or `None` when it is still
/// waiting after five seconds, so waiting without end is a failed test rather
/// than one that never ends.
fn in_time<T: Send + 'static>(act: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (done, answered) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(act());
    });
    answered.recv_timeout(Duration::from_secs(5)).ok()
}

fn wait_until_asked(share: &StoppedShare) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while share.waiting() == 0 {
        assert!(Instant::now() < deadline, "nothing asked the folder");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_switch_goes_on_without_a_save_that_never_ends() {
    let dir = TempDir::new().expect("temp");
    let state = Arc::new(make_state(&dir));
    open_tab(&state, "open", "Open.md", "typed");
    let to = another_folder(&dir, "Vault");

    let stuck = state.buffer_writes.turn("open");
    let answer = {
        let (state, to) = (Arc::clone(&state), to.clone());
        in_time(move || use_notes_folder_at(&state, &to))
    };
    drop(stuck);

    answer
        .expect("the switch waited for a save that is stuck")
        .expect("use");
    assert_eq!(state.notes_root(), to);
}

#[test]
fn a_switch_asks_nothing_of_a_folder_that_stopped_answering() {
    let dir = TempDir::new().expect("temp");
    let state = Arc::new(make_state(&dir));
    let mut watchers = FedWatchers::install(&state);
    let from = state.notes_root();
    let note = open_tab(&state, "open", "Open.md", "typed");
    state.follow_note_path("open", &note);
    let to = another_folder(&dir, "Vault");

    let stopped = lookup::stop_answering(&from);
    let answer = {
        let (state, to) = (Arc::clone(&state), to.clone());
        in_time(move || use_notes_folder_at(&state, &to))
    };
    let watching = {
        let state = Arc::clone(&state);
        std::thread::spawn(move || watch_folders_left(&state))
    };
    wait_until_asked(&stopped);
    let new = open_tab(&state, "new", "New.md", "new");
    let followed = {
        let state = Arc::clone(&state);
        in_time(move || state.follow_note_path("new", &new))
    };
    drop(stopped);
    watching.join().expect("it ended once the folder answered");

    answer
        .expect("the switch waited for the folder it leaves")
        .expect("use");
    assert_eq!(state.notes_root(), to);
    assert!(
        followed.is_some(),
        "a file of the folder in use waited for the one left"
    );
    assert!(watchers.watches(&from));
    assert!(hears_of_a_change(&mut watchers, &note, "another program's"));
}

#[test]
fn a_name_looked_for_in_a_folder_that_stopped_answering_holds_up_no_switch() {
    let dir = TempDir::new().expect("temp");
    let state = Arc::new(make_state(&dir));
    let from = state.notes_root();
    let to = another_folder(&dir, "Vault");

    let stopped = lookup::stop_answering(&from);
    let searching = {
        let (index, from) = (Arc::clone(&state.notes_index), from.clone());
        std::thread::spawn(move || index.search_names("plan", &from, 10))
    };
    wait_until_asked(&stopped);
    let answer = {
        let (state, to) = (Arc::clone(&state), to.clone());
        in_time(move || use_notes_folder_at(&state, &to))
    };
    drop(stopped);
    searching
        .join()
        .expect("it ended once the folder answered")
        .expect("the names");

    answer
        .expect("the switch waited for the search")
        .expect("use");
    assert_eq!(state.notes_root(), to);
}

#[test]
fn a_move_of_a_folder_that_stopped_answering_says_so_and_leaves_the_way_out_open() {
    let dir = TempDir::new().expect("temp");
    let state = Arc::new(make_state(&dir));
    let from = state.notes_root();
    open_tab(&state, "open", "Open.md", "typed");
    let to = another_folder(&dir, "Vault");

    let stopped = lookup::stop_answering(&from);
    let (told, used) = {
        let (state, to) = (Arc::clone(&state), to.clone());
        let (done, answered) = mpsc::channel();
        std::thread::spawn(move || {
            let told = move_notes_folder_to(&state, &to.join("Moved"));
            let _ = done.send((told, use_notes_folder_at(&state, &to)));
        });
        answered
            .recv_timeout(Duration::from_secs(30))
            .expect("the move waited for the folder without end")
    };
    drop(stopped);

    assert_eq!(
        told.expect_err("nothing can move"),
        "Jotra could not read your folder, so nothing moved."
    );
    assert!(!to.join("Moved").exists(), "a folder was made for no files");
    used.expect("the other folder is used");
    assert_eq!(state.notes_root(), to);
}

/// An ejected disk leaves a folder that lists nothing, which is no folder
/// without files: rows sent after such a move would name files that are not
/// anywhere.
#[test]
fn a_move_of_a_folder_that_is_away_changes_nothing() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();
    let file = open_tab(&state, "open", "Open.md", "typed");
    let aside = dir.path().join("ejected");
    std::fs::rename(&from, &aside).expect("the disk goes");

    let told = move_notes_folder_to(&state, &dir.path().join("Vault"));

    assert_eq!(
        told.expect_err("nothing can move"),
        "Jotra could not read your folder, so nothing moved."
    );
    assert_eq!(state.notes_root(), from);
    assert_eq!(
        source_path_of(&state, "open").as_deref(),
        file.to_str(),
        "the tab went to a folder that holds no file of its name"
    );
    assert!(!dir.path().join("Vault").exists());
}

#[test]
fn the_read_of_the_new_folder_waits_for_none_of_the_folder_left() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let old_read = state
        .notes_reconcile
        .request()
        .expect("a read of the old folder runs, and its disk never answers");

    use_notes_folder_at(&state, &another_folder(&dir, "Vault")).expect("use");

    assert!(state.notes_reconcile.request().is_some());
    assert!(!state.notes_reconcile.finished(old_read));
    assert!(
        state.notes_reconcile.is_walking(),
        "the old read ends and the new one is still the one that runs"
    );
}

#[test]
fn a_move_asks_nothing_of_a_folder_left_before_it() {
    let dir = TempDir::new().expect("temp");
    let state = Arc::new(make_state(&dir));
    let watchers = FedWatchers::install(&state);
    let left = state.notes_root();
    let note = open_tab(&state, "left", "Left.md", "typed");
    state.follow_note_path("left", &note);
    use_notes_folder_at(&state, &another_folder(&dir, "Vault")).expect("use");
    let hidden = open_tab(&state, "hidden", ".hidden.md", "stays");
    state.follow_note_path("hidden", &hidden);

    let stopped = lookup::stop_answering(&left);
    let watching = {
        let state = Arc::clone(&state);
        std::thread::spawn(move || watch_folders_left(&state))
    };
    wait_until_asked(&stopped);
    let moved = {
        let (state, to) = (Arc::clone(&state), dir.path().join("Moved"));
        in_time(move || move_notes_folder_to(&state, &to))
    };
    let is_hidden_watched = watchers.watches(&dir.path().join("Vault"));
    drop(stopped);
    watching.join().expect("it ended once the folder answered");

    moved
        .expect("the move waited for a folder it has nothing in")
        .expect("move");
    assert!(is_hidden_watched, "what the move left behind is watched");
    assert!(watchers.watches(&left));
}

#[test]
fn a_move_goes_on_without_a_save_outside_the_folder() {
    let dir = TempDir::new().expect("temp");
    let state = Arc::new(make_state(&dir));
    open_tab(&state, "open", "Open.md", "typed");
    let far = another_folder(&dir, "Share").join("Far.md");
    std::fs::write(&far, "far").expect("seed");
    seed_row(&state, "far", Some(&far.to_string_lossy()));

    let stuck = state.buffer_writes.turn("far");
    let moved = {
        let (state, to) = (Arc::clone(&state), dir.path().join("Moved"));
        in_time(move || move_notes_folder_to(&state, &to))
    };
    drop(stuck);

    let moved = moved
        .expect("the move waited for a save it takes no part in")
        .expect("move");
    assert_eq!(moved.moved, 1);
    assert!(far.exists());
}

#[test]
fn a_switch_waits_for_a_save_that_is_landing() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();
    open_tab(&state, "open", "Open.md", "typed");
    let to = another_folder(&dir, "Vault");

    let saving = state.buffer_writes.turn("open");
    std::thread::scope(|scope| {
        let switching = scope.spawn(|| use_notes_folder_at(&state, &to));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            state.notes_root(),
            from,
            "the folder stays while a save of an open tab is landing"
        );
        drop(saving);
        switching.join().expect("the switch thread").expect("use");
    });
    assert_eq!(state.notes_root(), to);
}

#[test]
fn a_switch_reads_and_watches_the_new_folder() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let left = state.notes_root().join("Old.md");
    std::fs::write(&left, "old").expect("seed");
    let to = another_folder(&dir, "Vault");
    std::fs::write(to.join("New.md"), "new").expect("seed");
    let swept = sweeps(&state);

    let in_force = use_notes_folder_at(&state, &to).expect("use");
    assert_eq!(*swept.lock().expect("lock"), vec![in_force]);

    let changes = changes_told(&state);
    deliver_change(&state, &left);
    deliver_change(&state, &to.join("New.md"));
    assert_eq!(
        changes
            .recv_timeout(Duration::from_secs(5))
            .expect("a change in the new folder is told"),
        to.join("New.md").to_string_lossy(),
        "and one in the folder left is not"
    );
}

#[test]
fn a_switch_that_cannot_be_recorded_changes_nothing() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();
    let kept = from.join("Kept.md");
    std::fs::write(&kept, "portable sentence").expect("seed");
    state.notes_index.index_path(&kept).expect("index");
    watch_the_folder_in_use(&state);
    let changes = changes_told(&state);
    let to = another_folder(&dir, "Vault");
    block_the_config(&state);
    let reading = state.notes_index.generation();

    use_notes_folder_at(&state, &to).expect_err("the folder could not be recorded");

    assert_eq!(state.notes_root(), from);
    assert_eq!(configured_root(&state), None);
    deliver_change(&state, &kept);
    assert_eq!(
        changes
            .recv_timeout(Duration::from_secs(5))
            .expect("a change in the folder in use is told"),
        kept.to_string_lossy()
    );
    assert_eq!(
        state.notes_index.generation(),
        reading,
        "a read of the folder that is under way goes on"
    );
    assert_eq!(index_paths(&state, "portable").len(), 1);
}

#[test]
fn a_move_that_cannot_be_recorded_reads_the_old_folder_again() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();
    std::fs::write(from.join("Notes.md"), "mine").expect("seed");
    block_the_config(&state);
    let swept = sweeps(&state);

    move_notes_folder_to(&state, &dir.path().join("Elsewhere"))
        .expect_err("the folder could not be recorded");

    assert_eq!(
        *swept.lock().expect("lock"),
        vec![from.to_string_lossy().into_owned()],
        "the read the move ended starts again"
    );
}

#[test]
fn a_tab_whose_file_was_already_gone_can_put_it_back_after_a_switch() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let note = open_tab(&state, "open", "Open.md", "text");
    std::fs::remove_file(&note).expect("delete");
    let to = another_folder(&dir, "Vault");

    use_notes_folder_at(&state, &to).expect("use");

    restore_note_file_inner(&state, "open", "text").expect("put the file back");
    assert_eq!(std::fs::read_to_string(&note).expect("read"), "text");
}

#[test]
fn a_folder_jotra_cannot_write_to_is_turned_down_and_changes_nothing() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();
    let to = another_folder(&dir, "Vault");
    let locked = LockedFolder::new(&to);
    let reading = state.notes_index.generation();

    assert_eq!(
        use_notes_folder_at(&state, &to).expect_err("refused"),
        CANNOT_HOLD_FILES
    );
    assert_eq!(
        move_notes_folder_to(&state, &to).expect_err("refused with nothing to move"),
        CANNOT_HOLD_FILES
    );

    assert_eq!(state.notes_root(), from);
    assert_eq!(configured_root(&state), None);
    assert!(!state.config_store.path().exists(), "no settings written");
    assert_eq!(state.notes_index.generation(), reading);
    drop(locked);
    assert_eq!(std::fs::read_dir(&to).expect("list").count(), 0);
}

#[cfg(unix)]
#[test]
fn a_folder_whose_name_the_settings_cannot_hold_is_turned_down() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();
    std::fs::write(from.join("One.md"), "one").expect("seed");
    let to = another_folder(&dir, "Vault ");

    for error in [
        use_notes_folder_at(&state, &to).expect_err("refused"),
        move_notes_folder_to(&state, &to).expect_err("refused"),
        move_notes_folder_to(&state, &dir.path().join("New ")).expect_err("refused"),
    ] {
        assert_eq!(error, NAME_CANNOT_BE_SAVED);
    }

    assert_eq!(state.notes_root(), from);
    assert_eq!(configured_root(&state), None);
    assert!(from.join("One.md").exists(), "nothing moved");
    assert!(!dir.path().join("New ").exists(), "nothing was created");
}

#[cfg(target_os = "linux")]
#[test]
fn a_folder_whose_name_is_not_text_is_turned_down() {
    use std::os::unix::ffi::OsStrExt;

    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let from = state.notes_root();
    let to = dir.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
    std::fs::create_dir(&to).expect("folder");

    assert_eq!(
        use_notes_folder_at(&state, &to).expect_err("refused"),
        NAME_CANNOT_BE_SAVED
    );
    assert_eq!(state.notes_root(), from);
    assert_eq!(configured_root(&state), None);
}

/// A launch whose folder was not there, so Jotra uses its own.
fn fallen_back(dir: &TempDir) -> AppState {
    let state = make_state_at(
        dir,
        "Jotra",
        Some(NotesRootFallback {
            from: "/nope/Vault".to_string(),
            reason: NotesRootFallbackReason::Unusable,
        }),
    );
    state.config.lock().expect("lock").notes.root = Some("/nope/Vault".to_string());
    state
}

#[test]
fn picking_the_folder_jotra_fell_back_to_keeps_it() {
    for pick in [
        (|state, folder| use_notes_folder_at(state, folder).map(|_| ()))
            as fn(&AppState, &Path) -> Result<(), String>,
        |state, folder| move_notes_folder_to(state, folder).map(|_| ()),
    ] {
        let dir = TempDir::new().expect("temp");
        let state = fallen_back(&dir);
        let in_force = state.notes_root();

        pick(&state, &in_force).expect("pick the folder in use");

        assert_eq!(
            configured_root(&state).as_deref(),
            Some(in_force.to_string_lossy().as_ref()),
            "the next launch uses it too"
        );
        assert_eq!(notes_folder_info(&state).fallback, None);
        assert_eq!(state.notes_root(), in_force);
    }
}

#[test]
fn a_closed_file_a_move_carried_is_not_writable_once_another_folder_is_used() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    open_tab(&state, "closed", "Closed.md", "closed");
    open_tab(&state, "open", "Open.md", "open");
    close_buffer_inner(&state, "closed").expect("close");

    move_notes_folder_to(&state, &dir.path().join("Moved")).expect("move");
    let moved = state.notes_root();
    use_notes_folder_at(&state, &another_folder(&dir, "Vault")).expect("use");

    let may_write =
        |name: &str| authorize_source_write(&state, &moved.join(name).to_string_lossy()).is_ok();
    assert!(may_write("Open.md"), "its tab is open");
    assert!(!may_write("Closed.md"), "nothing has it open");
}

#[test]
fn a_switch_remembers_where_the_files_of_the_upgrade_are() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let first = state.notes_root();
    store_report(&state);
    let files_folder = |state: &AppState| {
        notes_migration_report(state)
            .expect("report")
            .expect("still shown")
            .files_folder
            .map(PathBuf::from)
    };
    assert_eq!(files_folder(&state), None);

    use_notes_folder_at(&state, &another_folder(&dir, "Vault")).expect("use");
    assert_eq!(files_folder(&state), Some(first.clone()));
    use_notes_folder_at(&state, &another_folder(&dir, "Third")).expect("use");
    assert_eq!(
        files_folder(&state),
        Some(first.clone()),
        "the first one left"
    );

    use_notes_folder_at(&state, &first).expect("back to the first");
    move_notes_folder_to(&state, &dir.path().join("Moved")).expect("move");
    assert_eq!(
        files_folder(&state),
        Some(state.notes_root()),
        "the files went along"
    );
}

#[test]
fn the_upgrade_notice_names_the_folder_its_files_are_in() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let first = state.notes_root();
    std::fs::create_dir_all(first.join("Recovered")).expect("folder");
    store_report(&state);
    let named = |state: &AppState| {
        notes_migration_notice(state)
            .expect("notice")
            .expect("still shown")
            .files_display_path
    };
    let shown = notes_folder_info(&state).display_path;
    assert_eq!(named(&state), shown);

    use_notes_folder_at(&state, &another_folder(&dir, "Vault")).expect("use");

    assert_ne!(notes_folder_info(&state).display_path, shown);
    assert_eq!(
        named(&state),
        shown,
        "no file of it is in the folder in use"
    );
    assert_eq!(migrated_files_to_show(&state, false), Ok(first.clone()));
    assert_eq!(
        migrated_files_to_show(&state, true),
        Ok(first.join("Recovered"))
    );
    std::fs::remove_dir(first.join("Recovered")).expect("delete");
    assert_eq!(migrated_files_to_show(&state, true), Ok(first.clone()));

    let payload =
        serde_json::to_value(notes_migration_notice(&state).expect("notice")).expect("serialize");
    assert_eq!(
        payload["migrated"], 1,
        "the report's own fields are beside it"
    );
    assert_eq!(
        payload["files_display_path"],
        first.to_string_lossy().as_ref()
    );
}

/// What a tab is told when another program writes `text` to its file.
fn hears_of_a_change(watchers: &mut FedWatchers, file: &Path, text: &str) -> bool {
    std::fs::write(file, text).expect("another program writes");
    watchers
        .reports(&[file])
        .iter()
        .any(|event| matches!(event, JotraEvent::BufferExternal { .. }))
}

#[test]
fn a_tab_left_in_the_old_folder_is_watched_without_the_switch_waiting_for_it() {
    let dir = TempDir::new().expect("temp");
    let state = Arc::new(make_state(&dir));
    let mut watchers = FedWatchers::install(&state);
    let from = state.notes_root();
    let note = open_tab(&state, "open", "Open.md", "typed");
    state.follow_note_path("open", &note);

    use_notes_folder_at(&state, &another_folder(&dir, "Vault")).expect("use");
    assert!(
        !watchers.watches(&from),
        "the switch itself asks nothing of the folder left"
    );

    watch_folders_left(&state);
    assert!(watchers.watches(&from));
    assert!(hears_of_a_change(&mut watchers, &note, "another program's"));
}

#[test]
fn a_tab_a_move_leaves_behind_is_still_watched() {
    let dir = TempDir::new().expect("temp");
    let state = Arc::new(make_state(&dir));
    let mut watchers = FedWatchers::install(&state);
    let from = state.notes_root();
    let hidden = open_tab(&state, "hidden", ".hidden.md", "stays");
    let note = open_tab(&state, "open", "Open.md", "goes");
    state.follow_note_path("hidden", &hidden);
    state.follow_note_path("open", &note);

    move_notes_folder_to(&state, &dir.path().join("Moved")).expect("move");

    assert!(watchers.watches(&from));
    assert!(
        !watchers.watches(&state.notes_root()),
        "the notes watcher has the new folder"
    );
    assert!(hears_of_a_change(
        &mut watchers,
        &hidden,
        "another program's"
    ));
}

/// The disk said no once, maybe after a long wait, and every opening and
/// closing tab waits for whoever asks it again.
#[test]
fn a_folder_left_that_is_gone_is_not_asked_again() {
    let dir = TempDir::new().expect("temp");
    let state = Arc::new(make_state(&dir));
    let watchers = FedWatchers::install(&state);
    let from = state.notes_root();
    let note = open_tab(&state, "open", "Open.md", "typed");
    state.follow_note_path("open", &note);
    use_notes_folder_at(&state, &another_folder(&dir, "Vault")).expect("use");
    std::fs::remove_dir_all(&from).expect("the folder goes");

    watch_folders_left(&state);
    assert!(!watchers.watches(&from), "no backend was asked to watch it");

    std::fs::create_dir(&from).expect("the folder is back");
    std::fs::write(&note, "typed").expect("and its file");
    state.follow_note_path("open", &note);
    assert!(watchers.watches(&from), "its tab opened again is watched");
}

/// A move takes over the watch of the folder it goes to, which a tab can be
/// open in already.
#[test]
fn a_move_put_back_leaves_a_tab_in_its_destination_watched() {
    let dir = TempDir::new().expect("temp");
    let state = Arc::new(make_state(&dir));
    let mut watchers = FedWatchers::install(&state);
    open_tab(&state, "open", "Open.md", "typed");
    let to = another_folder(&dir, "Elsewhere");
    let theirs = to.join("Theirs.md");
    std::fs::write(&theirs, "theirs").expect("seed");
    seed_row(&state, "theirs", Some(&theirs.to_string_lossy()));
    state.record_disk_state_bytes("theirs", &theirs, b"theirs");
    state.follow_note_path("theirs", &theirs);
    refuse_new_paths(&state);

    move_notes_folder_to(&state, &to).expect_err("the tabs could not follow");

    assert!(watchers.watches(&to));
    assert!(hears_of_a_change(
        &mut watchers,
        &theirs,
        "another program's"
    ));
}

/// A state whose saves keep versions, as the app's do.
fn make_state_with_versions(dir: &TempDir) -> AppState {
    AppStateBuilder::new(&dir.path().join("data"))
        .notes_dir(dir.path().join("Jotra"))
        .recorded_history()
        .build()
}

fn keep_version(state: &AppState, file: &Path, text: &str) {
    let key = state.note_history.key_for(file).expect("in the folder");
    state
        .note_history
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
fn two_files_that_share_a_name_never_share_their_versions() {
    let dir = TempDir::new().expect("temp");
    let state = make_state_with_versions(&dir);
    let from = state.notes_root();
    let mine = from.join("Todo.md");
    std::fs::write(&mine, "mine now").expect("seed");
    keep_version(&state, &mine, "mine before");
    let version = note_versions_inner(&state.note_history, &mine)
        .expect("versions")
        .versions[0]
        .id;
    let to = another_folder(&dir, "Vault");
    let theirs = to.join("Todo.md");
    std::fs::write(&theirs, "theirs").expect("seed");

    use_notes_folder_at(&state, &to).expect("use");

    assert_eq!(versions_of(&state, &theirs), Vec::<String>::new());
    restore_note_version_for_tab(&state, version).expect_err("another folder's version");
    assert_eq!(std::fs::read_to_string(&theirs).expect("read"), "theirs");
    assert_eq!(std::fs::read_to_string(&mine).expect("read"), "mine now");

    use_notes_folder_at(&state, &from).expect("use the first one again");
    assert_eq!(versions_of(&state, &mine), vec!["mine before"]);
}

#[test]
fn a_move_takes_the_versions_of_its_files_along() {
    let dir = TempDir::new().expect("temp");
    let state = make_state_with_versions(&dir);
    let from = state.notes_root();
    std::fs::create_dir_all(from.join("projects")).expect("subfolder");
    for name in ["Todo.md", "projects/Deep.md", "Gone.md"] {
        std::fs::write(from.join(name), "now").expect("seed");
        keep_version(&state, &from.join(name), name);
    }
    std::fs::remove_file(from.join("Gone.md")).expect("delete");
    // A file of the destination, under the name of one that is gone.
    let to = another_folder(&dir, "Moved");
    std::fs::write(from.join("Theirs.md"), "now").expect("seed");
    keep_version(&state, &from.join("Theirs.md"), "mine");
    std::fs::remove_file(from.join("Theirs.md")).expect("delete");
    std::fs::write(to.join("Theirs.md"), "theirs").expect("seed");

    move_notes_folder_to(&state, &to).expect("move");

    for name in ["Todo.md", "projects/Deep.md", "Gone.md"] {
        assert_eq!(versions_of(&state, &to.join(name)), vec![name]);
    }
    assert_eq!(
        versions_of(&state, &to.join("Theirs.md")),
        Vec::<String>::new(),
        "a file that was already there keeps its own past"
    );
}

/// Uses a folder that once held a `Todo.md` with a version of its own, then
/// comes back to the first folder, which holds another `Todo.md`.
fn with_a_past_at_the_destination(dir: &TempDir, state: &AppState) -> (PathBuf, PathBuf) {
    let from = state.notes_root();
    let to = another_folder(dir, "Vault");
    use_notes_folder_at(state, &to).expect("use");
    std::fs::write(to.join("Todo.md"), "theirs now").expect("seed");
    keep_version(state, &to.join("Todo.md"), "theirs");
    std::fs::remove_file(to.join("Todo.md")).expect("delete");
    use_notes_folder_at(state, &from).expect("back");
    std::fs::write(from.join("Todo.md"), "mine now").expect("seed");
    keep_version(state, &from.join("Todo.md"), "mine");
    (from, to)
}

#[test]
fn a_moved_file_lists_its_own_versions_where_another_file_was() {
    let dir = TempDir::new().expect("temp");
    let state = make_state_with_versions(&dir);
    let (from, to) = with_a_past_at_the_destination(&dir, &state);

    move_notes_folder_to(&state, &to).expect("move");

    assert_eq!(versions_of(&state, &to.join("Todo.md")), vec!["mine"]);
    use_notes_folder_at(&state, &from).expect("the folder left is still there");
    assert_eq!(
        versions_of(&state, &from.join("Todo.md")),
        vec!["theirs"],
        "the versions that were there are kept"
    );
}

#[test]
fn a_move_that_does_not_happen_leaves_every_version_where_it_was() {
    let dir = TempDir::new().expect("temp");
    let state = make_state_with_versions(&dir);
    let (from, to) = with_a_past_at_the_destination(&dir, &state);
    std::fs::remove_file(state.config_store.path()).expect("the settings so far");
    block_the_config(&state);

    move_notes_folder_to(&state, &to).expect_err("the folder could not be recorded");

    assert_eq!(versions_of(&state, &from.join("Todo.md")), vec!["mine"]);
    std::fs::remove_dir(state.config_store.path()).expect("out of the way");
    use_notes_folder_at(&state, &to).expect("use");
    assert_eq!(versions_of(&state, &to.join("Todo.md")), vec!["theirs"]);
}

/// Refuses every change of the file a tab is on, the way a full disk would.
fn refuse_new_paths(state: &AppState) {
    open_database(&db_path(state))
        .expect("open db")
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE UPDATE OF source_path ON buffers \
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .expect("trigger");
}

#[test]
fn a_move_whose_tabs_cannot_follow_is_put_back_whole() {
    let dir = TempDir::new().expect("temp");
    let state = fallen_back(&dir);
    let fallback = state.notes_root_fallback();
    let from = state.notes_root();
    let note = open_tab(&state, "open", "Open.md", "typed");
    let to = dir.path().join("Elsewhere");
    refuse_new_paths(&state);
    let swept = sweeps(&state);

    move_notes_folder_to(&state, &to).expect_err("the tabs could not follow");

    assert_eq!(state.notes_root(), from);
    assert_eq!(configured_root(&state).as_deref(), Some("/nope/Vault"));
    let saved = state
        .config_store
        .read()
        .expect("read the settings")
        .notes
        .root;
    assert_eq!(saved.as_deref(), Some("/nope/Vault"), "and on disk");
    assert_eq!(state.notes_root_fallback(), fallback);
    assert_eq!(std::fs::read_to_string(&note).expect("read"), "typed");
    assert!(!to.join("Open.md").exists());
    assert!(is_watched(&state), "the old folder is watched again");
    assert_eq!(
        *swept.lock().expect("lock"),
        vec![from.to_string_lossy().into_owned()]
    );
    save_buffer_content_inner(&state, "open", "typed on").expect("save");
    assert_eq!(std::fs::read_to_string(&note).expect("read"), "typed on");
}

/// A move of the notes folder to `to` that has moved the files and waits with
/// the rows, which refuse the new paths once it goes on.
struct MovedButNotAdopted {
    moving: std::thread::JoinHandle<Result<(), String>>,
    stopped: StoppedShare,
}

impl MovedButNotAdopted {
    fn of(state: &Arc<AppState>, to: &Path) -> Self {
        // What names a file that is gone is looked for in the new folder.
        let gone = state.notes_root().join("Gone.md");
        seed_row(state, "gone", Some(&gone.to_string_lossy()));
        refuse_new_paths(state);
        let stopped = lookup::stop_answering(&to.join("Gone.md"));
        let (state, to) = (Arc::clone(state), to.to_path_buf());
        let moving = std::thread::spawn(move || move_notes_folder_to(&state, &to).map(drop));
        wait_until_asked(&stopped);
        Self { moving, stopped }
    }

    /// Lets the move go on, and answers what the person is told once it was
    /// undone.
    fn undone(self) -> String {
        drop(self.stopped);
        let moved = self.moving.join().expect("the move ended");
        moved.expect_err("the rows could not follow")
    }
}

#[test]
fn what_cannot_go_back_after_a_move_stays_whole_and_is_named() {
    let dir = TempDir::new().expect("temp");
    let state = Arc::new(make_state(&dir));
    let (from, to) = (state.notes_root(), another_folder(&dir, "Elsewhere"));
    for name in ["One.md", "Two.md", "Three.md"] {
        std::fs::write(from.join(name), "mine").expect("seed");
    }
    let text_at = |file: PathBuf| std::fs::read_to_string(file).expect("read");

    let moved = MovedButNotAdopted::of(&state, &to);
    std::fs::write(from.join("Two.md"), "theirs").expect("another program's");
    let told = moved.undone();

    assert_eq!(state.notes_root(), from);
    for name in ["One.md", "Three.md"] {
        assert_eq!(text_at(from.join(name)), "mine");
        assert!(!to.join(name).exists());
    }
    assert_eq!(text_at(from.join("Two.md")), "theirs");
    assert_eq!(text_at(to.join("Two.md")), "mine");
    let place = jotra_core::notes::display_path(&to, dirs::home_dir().as_deref());
    assert_eq!(
        told,
        format!("Jotra could not move your folder. \"Two.md\" is still in {place}.")
    );
}

/// A folder that takes no new file goes into no other one, which stops the move
/// once the files ahead of it have gone.
#[cfg(unix)]
#[test]
fn what_cannot_go_back_after_a_move_that_stopped_is_named() {
    let dir = TempDir::new().expect("temp");
    let state = Arc::new(make_state(&dir));
    let (from, to) = (state.notes_root(), another_folder(&dir, "Elsewhere"));
    for name in ["One.md", "Two.md"] {
        std::fs::write(from.join(name), "mine").expect("seed");
    }
    std::fs::create_dir(from.join("locked")).expect("folder");
    let locked = LockedFolder::new(&from.join("locked"));
    let text_at = |file: PathBuf| std::fs::read_to_string(file).expect("read");

    let stopped = lookup::stop_answering(&from.join("One.md"));
    let moving = {
        let (state, to) = (Arc::clone(&state), to.clone());
        std::thread::spawn(move || move_notes_folder_to(&state, &to).map(drop))
    };
    wait_until_asked(&stopped);
    std::fs::write(from.join("Two.md"), "theirs").expect("another program's");
    drop(stopped);
    let moved = moving.join().expect("the move ended");
    drop(locked);

    let told = moved.expect_err("the folder did not move");
    assert_eq!(state.notes_root(), from);
    assert_eq!(text_at(from.join("One.md")), "mine");
    assert_eq!(text_at(from.join("Two.md")), "theirs");
    assert_eq!(text_at(to.join("Two.md")), "mine");
    let place = jotra_core::notes::display_path(&to, dirs::home_dir().as_deref());
    assert_eq!(
        told,
        format!("Jotra could not move your folder. \"Two.md\" is still in {place}.")
    );
}

#[test]
fn a_tab_whose_file_is_gone_is_not_moved_onto_another_file() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let gone = open_tab(&state, "gone", "Plan.md", "mine");
    std::fs::remove_file(&gone).expect("delete");
    let hidden = open_tab(&state, "hidden", ".hidden.md", "left behind");
    let to = another_folder(&dir, "Moved");
    std::fs::write(to.join("Plan.md"), "theirs").expect("seed");

    move_notes_folder_to(&state, &to).expect("move");

    for (id, file) in [("gone", &gone), ("hidden", &hidden)] {
        assert_eq!(
            source_path_of(&state, id).as_deref(),
            Some(file.to_string_lossy().as_ref())
        );
    }
    save_buffer_content_inner(&state, "hidden", "typed").expect("its tab still saves it");
    restore_note_file_inner(&state, "gone", "mine").expect("put the file back");
    assert_eq!(
        std::fs::read_to_string(to.join("Plan.md")).expect("read"),
        "theirs"
    );
}

/// The folder each `WorkspaceRootChanged` names, from here on.
fn opened_folders(state: &AppState) -> Arc<Mutex<Vec<Option<String>>>> {
    let opened: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let heard = Arc::clone(&opened);
    state.event_bus.subscribe(move |event| {
        if let JotraEvent::WorkspaceRootChanged { root } = event {
            heard.lock().expect("lock").push(root.clone());
        }
    });
    opened
}

#[test]
fn a_folder_opened_inside_the_notes_folder_moves_with_it() {
    for inside in [&["Work", "Projects"][..], &["projects"], &[]] {
        let dir = TempDir::new().expect("temp");
        let state = make_state(&dir);
        let opened: PathBuf = std::iter::once(state.notes_root())
            .chain(inside.iter().map(PathBuf::from))
            .collect();
        std::fs::create_dir_all(&opened).expect("folder");
        std::fs::write(opened.join("Deep.md"), "deep").expect("seed");
        set_workspace_root_from_path(&state, &opened).expect("open");
        let told = opened_folders(&state);

        move_notes_folder_to(&state, &dir.path().join("Moved")).expect("move");

        let now: PathBuf = std::iter::once(state.notes_root())
            .chain(inside.iter().map(PathBuf::from))
            .collect();
        let spelled = now.to_string_lossy().into_owned();
        assert_eq!(
            state.workspace_root.lock().expect("lock").clone(),
            Some(now.clone())
        );
        assert_eq!(
            state.config.lock().expect("lock").workspace.root.as_deref(),
            Some(spelled.as_str()),
            "the next launch opens it there"
        );
        assert_eq!(*told.lock().expect("lock"), vec![Some(spelled.clone())]);
        let listing = list_workspace_dir_inner(&state, &spelled).expect("list");
        assert!(listing.entries.iter().any(|entry| entry.name == "Deep.md"));
        assert!(is_opened_folder_watched(&state));
    }
}

/// What starts with a dot stays in the old folder, also where the new one has a
/// folder of that name.
#[test]
fn a_hidden_folder_opened_inside_the_notes_folder_stays_open_where_it_is() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let opened = state.notes_root().join(".drafts");
    std::fs::create_dir_all(&opened).expect("folder");
    set_workspace_root_from_path(&state, &opened).expect("open");
    let moved = dir.path().join("Moved");
    std::fs::create_dir_all(moved.join(".drafts")).expect("another folder of that name");

    move_notes_folder_to(&state, &moved).expect("move");

    assert_eq!(
        state.workspace_root.lock().expect("lock").clone(),
        Some(opened)
    );
}

fn is_opened_folder_watched(state: &AppState) -> bool {
    state.workspace_watcher.lock().expect("lock").is_some()
}

/// Opens `Work/Projects` of the notes folder in the sidebar.
fn open_a_folder_two_levels_down(state: &AppState) -> PathBuf {
    let opened = state.notes_root().join("Work").join("Projects");
    std::fs::create_dir_all(&opened).expect("folder");
    std::fs::write(opened.join("Deep.md"), "deep").expect("seed");
    set_workspace_root_from_path(state, &opened).expect("open");
    assert!(is_opened_folder_watched(state));
    opened
}

/// Windows renames no folder while something below it is open, and a watch
/// keeps its folder open.
#[test]
fn a_move_stops_the_watch_of_a_folder_opened_inside_before_a_file_moves() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let opened = open_a_folder_two_levels_down(&state);
    let to = dir.path().join("Moved");

    // The move stamps what it takes once nothing watches it any more.
    let stamps = state.watcher_ignore.lock().expect("stamps");
    std::thread::scope(|scope| {
        let moving = scope.spawn(|| move_notes_folder_to(&state, &to));
        let deadline = Instant::now() + Duration::from_secs(10);
        while is_opened_folder_watched(&state) {
            assert!(Instant::now() < deadline, "the folder is still watched");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(opened.join("Deep.md").exists(), "nothing has moved yet");
        drop(stamps);
        moving.join().expect("the move thread").expect("move");
    });
}

#[test]
fn a_move_that_does_not_happen_leaves_a_folder_opened_inside_watched() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let opened = open_a_folder_two_levels_down(&state);
    let to = another_folder(&dir, "Elsewhere");
    std::fs::write(to.join("work"), "theirs").expect("seed");
    let swept: Arc<Mutex<Vec<String>>> = Arc::default();
    let heard = Arc::clone(&swept);
    state.event_bus.subscribe(move |event| {
        if let JotraEvent::WorkspaceSwept { root, .. } = event {
            heard.lock().expect("lock").push(root.clone());
        }
    });

    let outcome = move_notes_folder_to(&state, &to).expect("move");

    assert_eq!(outcome.collided, vec!["Work".to_string()]);
    assert!(is_opened_folder_watched(&state));
    assert_eq!(
        *swept.lock().expect("lock"),
        vec![opened.to_string_lossy().into_owned()],
        "what changed in it meanwhile is looked for"
    );
}

#[test]
fn a_folder_opened_elsewhere_stays_when_the_notes_folder_moves() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let elsewhere = another_folder(&dir, "Jotra project");
    set_workspace_root_from_path(&state, &elsewhere).expect("open");
    let told = opened_folders(&state);

    move_notes_folder_to(&state, &dir.path().join("Moved")).expect("move");

    assert_eq!(
        state.workspace_root.lock().expect("lock").clone(),
        Some(elsewhere)
    );
    assert!(told.lock().expect("lock").is_empty());
}

/// Watches `Reports` of the notes folder for new files. `Old.md` is there.
fn watch_reports(state: &AppState) -> PathBuf {
    let watched = state.notes_root().join("Reports");
    std::fs::create_dir_all(&watched).expect("folder");
    std::fs::write(watched.join("Old.md"), "old").expect("seed");
    set_inbox_path_from_path(state, &watched).expect("watch");
    watched
}

fn watched_folder(state: &AppState) -> Option<PathBuf> {
    state.inbox_root.lock().expect("lock").clone()
}

fn is_watched_for_new_files(state: &AppState) -> bool {
    state.inbox_watcher.lock().expect("lock").is_some()
}

/// The files that arrived in the watched folder, as the bus says so.
fn arrivals(state: &AppState) -> Arc<Mutex<Vec<PathBuf>>> {
    let arrived: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let heard = Arc::clone(&arrived);
    state.event_bus.subscribe(move |event| {
        if let JotraEvent::InboxFileArrived { path } = event {
            heard.lock().expect("lock").push(PathBuf::from(path));
        }
    });
    arrived
}

#[test]
fn the_folder_watched_for_new_files_moves_with_the_notes_folder() {
    for inside in [&["Work", "Reports"][..], &["Reports"], &[]] {
        let dir = TempDir::new().expect("temp");
        let state = make_state(&dir);
        let at = |root: PathBuf| -> PathBuf {
            std::iter::once(root)
                .chain(inside.iter().map(PathBuf::from))
                .collect()
        };
        let watched = at(state.notes_root());
        std::fs::create_dir_all(&watched).expect("folder");
        std::fs::write(watched.join("Old.md"), "old").expect("seed");
        set_inbox_path_from_path(&state, &watched).expect("watch");
        let arrived = arrivals(&state);

        move_notes_folder_to(&state, &dir.path().join("Moved")).expect("move");

        let now = at(state.notes_root());
        assert_eq!(watched_folder(&state), Some(now.clone()));
        let saved = state.config_store.read().expect("read the settings").inbox;
        assert_eq!(saved.path.as_deref(), Some(now.to_string_lossy().as_ref()));
        assert!(is_watched_for_new_files(&state));
        assert!(
            arrived.lock().expect("lock").is_empty(),
            "a file that was there before has not arrived"
        );
    }
}

/// Runs `meanwhile` once a move to `to` has stopped the watch of the folder
/// watched for new files and before the first file moves.
fn while_nothing_watches(
    state: &AppState,
    to: &Path,
    meanwhile: impl FnOnce(),
) -> Result<MoveNotesOutcome, String> {
    // The move stamps what it takes once nothing watches it any more.
    let stamps = state.watcher_ignore.lock().expect("stamps");
    std::thread::scope(|scope| {
        let moving = scope.spawn(|| move_notes_folder_to(state, to));
        let deadline = Instant::now() + Duration::from_secs(10);
        while is_watched_for_new_files(state) {
            assert!(Instant::now() < deadline, "the folder is still watched");
            std::thread::sleep(Duration::from_millis(1));
        }
        meanwhile();
        drop(stamps);
        moving.join().expect("the move thread")
    })
}

#[test]
fn a_file_that_lands_in_the_watched_folder_while_it_moves_is_opened_where_it_went() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let watched = watch_reports(&state);
    let arrived = arrivals(&state);

    while_nothing_watches(&state, &dir.path().join("Moved"), || {
        assert!(watched.join("Old.md").exists(), "nothing has moved yet");
        std::fs::write(watched.join("New.md"), "new").expect("land");
    })
    .expect("move");

    let landed = state.notes_root().join("Reports").join("New.md");
    assert!(landed.exists());
    assert_eq!(*arrived.lock().expect("lock"), [landed]);
}

/// A watch tells of a file half a second after it landed.
#[test]
fn a_file_that_lands_right_before_the_watched_folder_moves_is_told_once() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let watched = watch_reports(&state);
    let arrived = arrivals(&state);

    std::fs::write(watched.join("New.md"), "new").expect("land");
    move_notes_folder_to(&state, &dir.path().join("Moved")).expect("move");

    let arrived = arrived.lock().expect("lock");
    assert_eq!(arrived.len(), 1, "{arrived:?}");
    assert!(arrived[0].ends_with("Reports/New.md"), "{arrived:?}");
}

#[test]
fn nothing_arrives_in_a_watched_folder_that_was_moved_by_hand_first() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let watched = watch_reports(&state);
    let to = another_folder(&dir, "Moved");
    let now = to.join("Reports");
    std::fs::rename(&watched, &now).expect("move by hand");
    std::fs::write(now.join("Since.md"), "since").expect("land");
    let arrived = arrivals(&state);

    move_notes_folder_to(&state, &to).expect("move");

    assert_eq!(watched_folder(&state), Some(now));
    assert!(is_watched_for_new_files(&state));
    assert_eq!(*arrived.lock().expect("lock"), Vec::<PathBuf>::new());
}

#[test]
fn files_the_new_folder_held_before_have_not_arrived() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let notes = state.notes_root();
    std::fs::write(notes.join("Old.md"), "old").expect("seed");
    set_inbox_path_from_path(&state, &notes).expect("watch");
    let to = another_folder(&dir, "Elsewhere");
    std::fs::create_dir(to.join("Archive")).expect("folder");
    for theirs in ["Theirs.md", "Archive/Deep.md"] {
        std::fs::write(to.join(theirs), "theirs").expect("seed");
    }
    let arrived = arrivals(&state);

    while_nothing_watches(&state, &to, || {
        std::fs::write(notes.join("New.md"), "new").expect("land");
    })
    .expect("move");

    assert_eq!(watched_folder(&state), Some(to.clone()));
    assert_eq!(*arrived.lock().expect("lock"), [to.join("New.md")]);
}

/// Has the watch of the folder watched for new files hear of `paths`, the last
/// of them a new file, and waits until it has told of that one.
fn hear_of(state: &AppState, arrived: &Mutex<Vec<PathBuf>>, paths: &[PathBuf]) {
    {
        let watch = state.inbox_watcher.lock().expect("lock");
        let watch = watch.as_ref().expect("a watch");
        watch.deliver(paths).expect("it runs");
    }
    let last = paths.last().expect("a new file");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !arrived.lock().expect("lock").contains(last) {
        assert!(Instant::now() < deadline, "the new file never arrived");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A file Jotra wrote, the files of a folder that came whole, which the
/// platform does not name, and a file that has arrived.
#[test]
fn a_move_tells_of_nothing_the_watch_has_judged() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let watched = watch_reports(&state);
    let arrived = arrivals(&state);
    let own = watched.join("Mine.md");
    state
        .watcher_ignore
        .lock()
        .expect("stamps")
        .record(source_key(&own), b"mine", Instant::now());
    std::fs::write(&own, "mine").expect("save");
    let batch = another_folder(&dir, "Batch");
    std::fs::write(batch.join("Inside.md"), "inside").expect("seed");
    std::fs::rename(&batch, watched.join("Batch")).expect("a folder comes");
    std::fs::write(watched.join("New.md"), "new").expect("land");
    let heard = [own, watched.join("Batch"), watched.join("New.md")];
    hear_of(&state, &arrived, &heard);
    assert_eq!(*arrived.lock().expect("lock"), [watched.join("New.md")]);

    move_notes_folder_to(&state, &dir.path().join("Moved")).expect("move");

    assert_eq!(*arrived.lock().expect("lock"), [watched.join("New.md")]);
}

#[test]
fn a_move_that_does_not_happen_leaves_the_watched_folder_watched() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let watched = watch_reports(&state);
    let to = another_folder(&dir, "Elsewhere");
    std::fs::write(to.join("reports"), "theirs").expect("seed");
    let arrived = arrivals(&state);

    let outcome = while_nothing_watches(&state, &to, || {
        std::fs::write(watched.join("New.md"), "new").expect("land");
    })
    .expect("move");

    assert_eq!(outcome.collided, vec!["Reports".to_string()]);
    assert_eq!(watched_folder(&state), Some(watched.clone()));
    assert!(is_watched_for_new_files(&state));
    assert_eq!(*arrived.lock().expect("lock"), [watched.join("New.md")]);
}

#[test]
fn a_watched_folder_no_move_takes_stays_watched_where_it_is() {
    let dir = TempDir::new().expect("temp");
    let state = make_state(&dir);
    let to = another_folder(&dir, "Moved");
    for hidden in [state.notes_root(), to.clone()] {
        std::fs::create_dir(hidden.join(".reports")).expect("folder");
    }
    let elsewhere = another_folder(&dir, "Jotra reports");

    for (watched, moved_to) in [
        (state.notes_root().join(".reports"), to),
        (elsewhere, dir.path().join("Moved again")),
    ] {
        set_inbox_path_from_path(&state, &watched).expect("watch");
        move_notes_folder_to(&state, &moved_to).expect("move");

        assert_eq!(watched_folder(&state), Some(watched));
        assert!(is_watched_for_new_files(&state));
    }
}
