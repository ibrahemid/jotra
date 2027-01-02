//! The work ADR-047 moved off the main thread, as the functions behind the
//! commands do it: startup maintenance after the window shows, the note
//! search and the context pack, which read notes saved a moment ago, closes
//! and chat edits that wait for their notes' turns, a rename that reads its
//! file with the store free, the files macOS hands over, and a share that
//! stopped answering, which holds up the work on its own files alone.

#[path = "support/app_state.rs"]
mod app_state;

use app_state::AppStateBuilder;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jotra_core::buffer::manager::BufferManager;
use jotra_core::events::bus::JotraEvent;
use jotra_core::notes::containment::lookup::{self, StoppedShare};
use jotra_core::prompt::pack::ContextPack;
use jotra_storage::context_pack::PackSource;
use jotra_storage::database::connection::{
    open_database, open_database_for_maintenance, yielding_to_writes,
};
use jotra_storage::instance::create_wait_marker;
use jotra_tauri_lib::commands::buffer::{
    close_buffer_inner, close_buffers_inner, get_buffer, list_active_buffers,
    list_active_buffers_inner, read_buffer_content_inner, record_unsaved_notes,
    record_unsaved_notes_inner, reindex_settled_buffer, restore_note_file,
    save_buffer_content_inner, save_in_turn, save_note_to_inner, UnsavedNote,
};
use jotra_tauri_lib::commands::chat::{apply_proposal_to_state, EarlierTexts};
use jotra_tauri_lib::commands::file::{
    open_file_from_path, open_generated_document, suggest_note_save_path,
};
use jotra_tauri_lib::commands::history::{
    restore_buffer_inner, search_buffers, search_buffers_inner, SearchResults,
};
use jotra_tauri_lib::commands::note_index::{
    note_backlinks, note_facts, note_folder_candidates, note_graph, note_heading_line,
    note_name_candidates, note_paths_in_folder, resolve_note_link, resolve_note_link_inner,
};
use jotra_tauri_lib::commands::notes::{
    get_notes_folder, move_archived_notes_inner, new_note_named_inner, rename_note_inner,
    rename_note_with_links_inner, undo_rename_with_links_inner,
};
use jotra_tauri_lib::commands::pending_reindex::reindex_pending_within;
use jotra_tauri_lib::commands::prompt::prompt_context_pack;
use jotra_tauri_lib::commands::workspace::hold_workspace_root;
use jotra_tauri_lib::events::emitter::DropPoint;
use jotra_tauri_lib::instance::tabs_closed;
use jotra_tauri_lib::security::{canonicalize_for_authorization, canonicalize_root};
use jotra_tauri_lib::state::{bless_persisted_sources, AppState};
use jotra_tauri_lib::watcher::moves::FileTracking;
use jotra_tauri_lib::watcher::open_files::OpenNotes;
use jotra_tauri_lib::{open_dropped, open_handed_over, open_launch_arguments};
use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
use tauri::{AppHandle, Listener, Manager};
use tempfile::TempDir;

fn make_state(dir: &TempDir) -> AppState {
    AppStateBuilder::new(&dir.path().join("data"))
        .notes_dir(dir.path().join("Jotra"))
        .shared_notes_index()
        .build()
}

fn open(state: &AppState, path: &std::path::Path) -> String {
    let canonical = canonicalize_for_authorization(path).expect("canonical");
    state.authorized_paths.record_for_open(canonical.clone());
    open_file_from_path(state, &canonical)
        .expect("open")
        .doc
        .expect("a row")
        .id
}

#[test]
fn the_wait_for_the_window_ends_when_it_is_revealed() {
    let dir = TempDir::new().unwrap();
    let state = Arc::new(make_state(&dir));
    let revealer = Arc::clone(&state);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        revealer.window_revealed.store(true, Ordering::SeqCst);
    });
    assert!(state.wait_for_reveal(Duration::from_secs(10)));
}

#[test]
fn the_wait_for_a_window_nothing_shows_gives_up_at_its_limit() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    assert!(!state.wait_for_reveal(Duration::from_millis(60)));
}

/// Leaves the state's database mostly free pages, which a startup `VACUUM`
/// reclaims.
fn fill_with_free_pages(state: &AppState) {
    let side = open_database(&state.jotra_dir.join("jotra.db")).expect("db");
    side.execute_batch(
        "CREATE TABLE bloat (body BLOB);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2400)
         INSERT INTO bloat SELECT randomblob(4096) FROM n;
         DROP TABLE bloat;
         PRAGMA wal_checkpoint(TRUNCATE);",
    )
    .expect("bloat");
}

#[test]
fn startup_maintenance_vacuums_a_database_that_is_mostly_free_pages() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    fill_with_free_pages(&state);
    let before = state.store.lock().unwrap().database_stats().expect("stats");
    assert!(before.freelist_count > jotra_core::maintenance::VACUUM_MIN_FREE_PAGES);

    state.run_startup_maintenance();
    let after = state.store.lock().unwrap().database_stats().expect("stats");
    assert_eq!(after.freelist_count, 0);
    assert!(after.page_count < before.page_count);
}

#[test]
fn startup_maintenance_leaves_the_store_free_while_it_runs() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    fill_with_free_pages(&state);

    std::thread::scope(|scope| {
        let maintenance = state.notes_index.holding_writes(|| {
            let maintenance = scope.spawn(|| state.run_startup_maintenance());
            std::thread::sleep(Duration::from_millis(300));
            assert!(
                !maintenance.is_finished(),
                "it waits for the index's writer"
            );
            assert!(
                state.store.try_lock().is_ok(),
                "the store is held while the maintenance waits to run"
            );
            maintenance
        });
        maintenance.join().expect("the maintenance ran");
    });
    let after = state.store.lock().unwrap().database_stats().expect("stats");
    assert_eq!(after.freelist_count, 0);
}

/// A write that holds the database's write lock for seconds, as a `VACUUM`
/// of a large file does, until it is cut short.
const LONG_WRITE: &str = "INSERT INTO held SELECT count(*) FROM (
     WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 30000000)
     SELECT i FROM n)";

/// Waits until another connection holds the write lock of the database at
/// `path`.
fn wait_until_the_write_lock_is_held(path: &std::path::Path) {
    let probe = open_database_for_maintenance(path).expect("probe");
    probe.busy_timeout(Duration::ZERO).expect("no busy wait");
    let deadline = Instant::now() + Duration::from_secs(10);
    while probe.execute_batch("BEGIN IMMEDIATE; ROLLBACK;").is_ok() {
        assert!(
            Instant::now() < deadline,
            "the long write never took the lock"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_row_write_under_the_store_cuts_short_the_maintenance_it_meets() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let path = state.notes_root().join("Plan.md");
    std::fs::write(&path, "# Plan\n").unwrap();
    let id = open(&state, &path);
    let database = state.jotra_dir.join("jotra.db");
    let side = open_database_for_maintenance(&database).expect("maintenance connection");
    side.execute_batch("CREATE TABLE held (n INTEGER)")
        .expect("table");

    std::thread::scope(|scope| {
        let work =
            scope.spawn(move || yielding_to_writes(&side, || side.execute_batch(LONG_WRITE)));
        wait_until_the_write_lock_is_held(&database);
        let started = Instant::now();
        record_unsaved_notes_inner(
            &state,
            vec![UnsavedNote {
                id: id.clone(),
                content: "# Plan\n\nNot saved yet.\n".into(),
            }],
        )
        .expect("journaled");
        let waited = started.elapsed();
        assert!(
            waited < Duration::from_secs(2),
            "the write held the store for {} ms while the maintenance ran",
            waited.as_millis()
        );
        assert!(
            work.join().expect("the long write ran").is_err(),
            "the write cut the long write short"
        );
    });
}

/// How long the startup maintenance is held at its `VACUUM` at most.
const VACUUM_HELD_FOR: Duration = Duration::from_secs(6);

fn index_hits(state: &AppState, word: &str) -> usize {
    let query = jotra_core::search::to_prefix_match(word).expect("query");
    let terms = jotra_core::search::search_terms(word);
    state
        .notes_index
        .search_hits(&query, &terms, 10)
        .expect("search")
        .len()
}

#[test]
fn an_edit_during_the_startup_vacuum_leaves_the_store_free_and_reaches_the_index_after() {
    let dir = TempDir::new().unwrap();
    let app = mock_builder()
        .manage(make_state(&dir))
        .build(mock_context(noop_assets()))
        .expect("mock app");
    let state: &AppState = app.state::<AppState>().inner();
    let path = state.notes_root().join("Plan.md");
    std::fs::write(&path, "# Plan\n").unwrap();
    let id = open(state, &path);
    fill_with_free_pages(state);
    let bloated = state.store.lock().unwrap().database_stats().expect("stats");
    let (reached_tx, reached_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    std::thread::scope(|scope| {
        let maintenance = scope.spawn(move || {
            jotra_storage::maintenance::before_next_vacuum(move || {
                let _ = reached_tx.send(());
                let _ = release_rx.recv_timeout(VACUUM_HELD_FOR);
            });
            state.run_startup_maintenance();
        });
        reached_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the maintenance reached its VACUUM");

        save_buffer_content_inner(state, &id, "# Plan\n\nkestrel\n").expect("the save lands");
        let reindex = scope.spawn(|| reindex_settled_buffer(state, &id));
        let settled = Instant::now() + Duration::from_millis(500);
        while !reindex.is_finished() && Instant::now() < settled {
            std::thread::sleep(Duration::from_millis(5));
        }
        let started = Instant::now();
        get_buffer(app.state(), id.clone()).expect("the row");
        let read = started.elapsed();
        let started = Instant::now();
        record_unsaved_notes(
            app.state(),
            vec![UnsavedNote {
                id: id.clone(),
                content: "# Plan\n\nkestrel, not saved yet\n".into(),
            }],
        )
        .expect("journaled");
        let journaled = started.elapsed();
        let indexed_during = index_hits(state, "kestrel");
        let _ = release_tx.send(());
        maintenance.join().expect("the maintenance ran");
        reindex.join().expect("the reindex ran");

        assert!(
            read < Duration::from_secs(2),
            "get_buffer waited {} ms for the store during the VACUUM",
            read.as_millis()
        );
        assert!(
            journaled < Duration::from_secs(2),
            "record_unsaved_notes waited {} ms for the store during the VACUUM",
            journaled.as_millis()
        );
        assert_eq!(indexed_during, 0, "the index was written during the VACUUM");
    });
    let after = state.store.lock().unwrap().database_stats().expect("stats");
    assert!(after.page_count < bloated.page_count, "the VACUUM ran");
    assert_eq!(
        index_hits(state, "kestrel"),
        1,
        "the edit reached the index once the VACUUM ended"
    );
}

#[test]
fn the_note_search_names_the_tab_that_shows_a_hit() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let path = state.notes_root().join("Plan.md");
    std::fs::write(&path, "# Plan\n\nThe launch checklist.\n").unwrap();
    state
        .notes_index
        .reconcile(&state.notes_root(), &|| false, &|_| false)
        .expect("reconcile");
    let id = open(&state, &path);

    let found = search_buffers_inner(&state, "checkl").expect("search");
    assert_eq!(found.total, 1);
    assert_eq!(found.hits[0].buffer_id, id);
    assert_eq!(search_buffers_inner(&state, "").expect("empty").total, 0);
}

/// The text search as the sidebar asks for it.
fn search(app: &AppHandle<MockRuntime>, query: &str) -> SearchResults {
    tauri::async_runtime::block_on(search_buffers(app.clone(), query.to_string())).expect("search")
}

#[test]
fn the_note_search_finds_text_saved_a_moment_ago() {
    let dir = TempDir::new().unwrap();
    let app = app_over(&dir, &[("Plan.md", "# Plan\n\nThe launch checklist.\n")]);
    let state: &AppState = app.state::<AppState>().inner();
    let id = open_and_save(
        state,
        "Plan.md",
        "# Plan\n\nThe launch checklist.\nmarzipan\n",
    );

    let found = search(app.handle(), "marzip");

    assert_eq!(found.total, 1, "the text saved a moment ago is searchable");
    assert_eq!(found.hits[0].buffer_id, id);
    assert!(state.fts_scheduler.take_pending().is_empty());
}

#[test]
fn a_query_with_nothing_to_look_for_waits_for_no_reindex() {
    let dir = TempDir::new().unwrap();
    let app = app_over(&dir, &[("Plan.md", "# Plan\n")]);
    let state: &AppState = app.state::<AppState>().inner();
    let id = open_and_save(state, "Plan.md", "# Plan\n\nmarzipan\n");

    assert_eq!(search(app.handle(), "").total, 0);

    assert_eq!(state.fts_scheduler.take_pending(), [id]);
}

#[test]
fn a_search_reads_a_note_saved_a_moment_ago_after_its_write_lands() {
    let dir = TempDir::new().unwrap();
    let app = app_over(&dir, &[("Plan.md", "# Plan\n")]);
    let state: &AppState = app.state::<AppState>().inner();
    let id = open_and_save(state, "Plan.md", "# Plan\nmarzipan\n");

    let held = state.buffer_writes.turn(&id);
    let (done, searched) = mpsc::channel();
    let handle = app.handle().clone();
    std::thread::spawn(move || done.send(search(&handle, "marzip")).unwrap());
    wait_for_places(state, &id, 2, "the search started no reindex of the note");
    assert!(
        searched.try_recv().is_err(),
        "the search read the note while a write of it held the turn"
    );
    drop(held);
    let found = searched
        .recv_timeout(Duration::from_secs(5))
        .expect("the search finished");
    assert_eq!(found.total, 1);
    assert_eq!(state.buffer_writes.outstanding(&id), 0);
}

/// An app holding a notes folder with `files` in it, each of them indexed.
fn app_over(dir: &TempDir, files: &[(&str, &str)]) -> tauri::App<MockRuntime> {
    let state = make_state(dir);
    for (name, text) in files {
        std::fs::write(state.notes_root().join(name), text).unwrap();
    }
    state
        .notes_index
        .reconcile(&state.notes_root(), &|| false, &|_| false)
        .expect("reconcile");
    mock_builder()
        .manage(state)
        .build(mock_context(noop_assets()))
        .expect("mock app")
}

/// Opens the note called `name` and saves `text` to it as the save IPC does:
/// the write lands, and the reindex waits for a debounce window that has not
/// passed yet.
fn open_and_save(state: &AppState, name: &str, text: &str) -> String {
    let id = open(state, &state.notes_root().join(name));
    save_buffer_content_inner(state, &id, text).expect("the save lands");
    assert!(state.fts_scheduler.on_edit(&id).is_some());
    id
}

fn linked_from(state: &AppState, name: &str) -> PackSource {
    PackSource::Linked {
        path: state.notes_root().join(name).to_string_lossy().into_owned(),
    }
}

fn pack(app: &AppHandle<MockRuntime>, source: PackSource) -> ContextPack {
    tauri::async_runtime::block_on(prompt_context_pack(app.clone(), source, Vec::new()))
        .expect("pack")
}

fn packed_files(pack: &ContextPack) -> Vec<&str> {
    pack.files.iter().map(|file| file.path.as_str()).collect()
}

#[test]
fn the_wait_for_pending_reindexes_ends_with_every_note_in_the_index() {
    let dir = TempDir::new().unwrap();
    let app = app_over(&dir, &[("Plan.md", "# Plan\n"), ("Log.md", "# Log\n")]);
    let state: &AppState = app.state::<AppState>().inner();
    open_and_save(state, "Plan.md", "# Plan\n\nmarzipan\n");
    open_and_save(state, "Log.md", "# Log\n\nmarzipan\n");

    tauri::async_runtime::block_on(reindex_pending_within(
        app.handle(),
        Duration::from_secs(30),
    ));

    assert_eq!(index_hits(state, "marzipan"), 2);
    assert!(state.fts_scheduler.take_pending().is_empty());
}

/// Waits for the pending reindexes as a command does, under a limit no test
/// reaches, and tells when that wait is over.
fn wait_for_reindexes(app: &AppHandle<MockRuntime>) -> mpsc::Receiver<()> {
    let (done, over) = mpsc::channel();
    let app = app.clone();
    std::thread::spawn(move || {
        tauri::async_runtime::block_on(reindex_pending_within(&app, Duration::from_secs(30)));
        let _ = done.send(());
    });
    over
}

#[test]
fn a_second_wait_for_a_note_lasts_as_long_as_the_reindex_the_first_one_started() {
    let dir = TempDir::new().unwrap();
    let app = app_over(&dir, &[("Plan.md", "# Plan\n")]);
    let state: &AppState = app.state::<AppState>().inner();
    let id = open_and_save(state, "Plan.md", "# Plan\n\nmarzipan\n");

    let landing = state.buffer_writes.turn(&id);
    let first = wait_for_reindexes(app.handle());
    let deadline = Instant::now() + Duration::from_secs(10);
    while state.buffer_writes.outstanding(&id) < 2 {
        assert!(Instant::now() < deadline, "the reindex never queued");
        std::thread::sleep(Duration::from_millis(1));
    }
    let second = wait_for_reindexes(app.handle());
    assert!(
        second.recv_timeout(Duration::from_millis(200)).is_err(),
        "the second wait ended with the note not in the index"
    );
    assert_eq!(
        state.buffer_writes.outstanding(&id),
        2,
        "the second wait started a reindex of its own"
    );

    drop(landing);
    second
        .recv_timeout(Duration::from_secs(10))
        .expect("the second wait ended");
    assert_eq!(index_hits(state, "marzipan"), 1);
    first
        .recv_timeout(Duration::from_secs(10))
        .expect("the first wait ended");
}

#[test]
fn the_wait_for_pending_reindexes_lasts_until_a_busy_index_has_their_rows() {
    let dir = TempDir::new().unwrap();
    let app = app_over(&dir, &[("Plan.md", "# Plan\n")]);
    let state: &AppState = app.state::<AppState>().inner();
    open_and_save(state, "Plan.md", "# Plan\n\nmarzipan\n");

    let waited = state.notes_index.holding_writes(|| {
        let waited = wait_for_reindexes(app.handle());
        assert!(
            waited.recv_timeout(Duration::from_millis(300)).is_err(),
            "the wait ended with the note's rows left for the write holding the index"
        );
        waited
    });
    waited
        .recv_timeout(Duration::from_secs(10))
        .expect("the wait ended");
    assert_eq!(index_hits(state, "marzipan"), 1);
}

#[test]
fn a_context_pack_follows_a_link_saved_a_moment_ago() {
    let dir = TempDir::new().unwrap();
    let app = app_over(
        &dir,
        &[("Plan.md", "# Plan\n"), ("Budget.md", "Ten thousand.\n")],
    );
    let state: &AppState = app.state::<AppState>().inner();
    open_and_save(state, "Plan.md", "# Plan\n\nSee [[Budget]].\n");

    let pack = pack(app.handle(), linked_from(state, "Plan.md"));

    assert_eq!(packed_files(&pack), ["Plan.md", "Budget.md"]);
}

#[test]
fn a_context_pack_by_tag_holds_a_file_tagged_a_moment_ago() {
    let dir = TempDir::new().unwrap();
    let app = app_over(&dir, &[("Plan.md", "# Plan\n"), ("Log.md", "#launch\n")]);
    let state: &AppState = app.state::<AppState>().inner();
    open_and_save(state, "Plan.md", "# Plan\n\n#launch\n");

    let tag = "launch".to_string();
    let pack = pack(app.handle(), PackSource::Tag { tag });

    let mut files = packed_files(&pack);
    files.sort_unstable();
    assert_eq!(files, ["Log.md", "Plan.md"]);
}

#[test]
fn a_stalled_save_of_one_note_holds_back_neither_a_context_pack_nor_the_other_notes() {
    let dir = TempDir::new().unwrap();
    let app = app_over(
        &dir,
        &[
            ("Plan.md", "# Plan\n"),
            ("Budget.md", "Ten thousand.\n"),
            ("Shared.md", "# Shared\n"),
        ],
    );
    let state: &AppState = app.state::<AppState>().inner();
    let shared = open_and_save(state, "Shared.md", "# Shared\n\nmarzipan\n");
    open_and_save(state, "Plan.md", "# Plan\n\nSee [[Budget]].\n");

    // A write to a share that stopped answering keeps its note's turn.
    let stalled = state.buffer_writes.turn(&shared);
    for _ in 0..2 {
        let (done, packed) = mpsc::channel();
        let handle = app.handle().clone();
        let source = linked_from(state, "Plan.md");
        std::thread::spawn(move || done.send(pack(&handle, source)).unwrap());
        let pack = packed
            .recv_timeout(Duration::from_secs(10))
            .expect("the pack waited for the stalled save");
        assert_eq!(packed_files(&pack), ["Plan.md", "Budget.md"]);
        assert_eq!(index_hits(state, "marzipan"), 0);
        assert_eq!(
            state.buffer_writes.outstanding(&shared),
            2,
            "one reindex waits behind the stalled save, however many packs are asked for"
        );
    }

    drop(stalled);
    let deadline = Instant::now() + Duration::from_secs(10);
    while index_hits(state, "marzipan") == 0 {
        assert!(
            Instant::now() < deadline,
            "the note whose save was stalled never reached the index"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_thread_that_panicked_holding_the_store_leaves_saves_and_closes_working() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let path = dir.path().join("a.md");
    std::fs::write(&path, "before\n").unwrap();
    let id = open(&state, &path);

    std::thread::scope(|scope| {
        let panicked = scope
            .spawn(|| {
                let _store = state.store.lock();
                panic!("a worker failed while it held the store");
            })
            .join();
        assert!(panicked.is_err());
    });
    assert!(state.store.is_poisoned());

    save_buffer_content_inner(&state, &id, "after\n").expect("the save lands");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
    assert!(!state.store.is_poisoned());
    close_buffers_inner(&state, std::slice::from_ref(&id)).expect("the close lands");
}

#[test]
fn a_close_waits_for_its_notes_turns_and_takes_each_once() {
    let dir = TempDir::new().unwrap();
    let state = Arc::new(make_state(&dir));
    let a = dir.path().join("a.md");
    let b = dir.path().join("b.md");
    std::fs::write(&a, "a\n").unwrap();
    std::fs::write(&b, "b\n").unwrap();
    let a = open(&state, &a);
    let b = open(&state, &b);

    let held = state.buffer_writes.turn(&b);
    let (done, closed) = mpsc::channel();
    let closer = Arc::clone(&state);
    let ids = vec![b.clone(), a.clone(), b.clone()];
    std::thread::spawn(move || {
        done.send(close_buffers_inner(&closer, &ids)).unwrap();
    });
    assert!(
        closed.recv_timeout(Duration::from_millis(100)).is_err(),
        "the close ran while a write of one of its notes held the turn"
    );
    drop(held);
    closed
        .recv_timeout(Duration::from_secs(5))
        .expect("the close finished")
        .expect("closed");
    assert_eq!(state.buffer_writes.outstanding(&a), 0);
    assert_eq!(state.buffer_writes.outstanding(&b), 0);
}

#[test]
fn a_chat_edit_of_an_open_file_checks_it_after_a_save_still_landing() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("Plan.md");
    std::fs::write(&file, "X\n").unwrap();
    let file = std::path::PathBuf::from(canonicalize_for_authorization(&file).expect("canonical"));
    let id = open(&state, &file);
    let offered_against = jotra_core::hash::sha256_hex(b"X\n");

    let landing = state.buffer_writes.turn(&id);
    std::thread::scope(|scope| {
        let applying = scope.spawn(|| {
            apply_proposal_to_state(
                &state,
                &EarlierTexts::default(),
                "test-host",
                &file.to_string_lossy(),
                "AI\n",
                &offered_against,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while state.buffer_writes.outstanding(&id) < 2 && !applying.is_finished() {
            assert!(Instant::now() < deadline, "the edit never queued");
            std::thread::sleep(Duration::from_millis(1));
        }
        save_in_turn(&state, &landing, "Y\n").expect("the save lands");
        drop(landing);
        let refused = applying
            .join()
            .expect("edit thread")
            .expect_err("the edit was checked against the file before the save landed");
        assert!(
            refused.contains("changed since this was proposed"),
            "{refused}"
        );
    });
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "Y\n");
}

#[test]
fn a_rename_that_waited_for_the_store_is_stamped_after_the_wait() {
    use jotra_core::watcher::ignore::{source_key, SuppressDecision};

    let dir = TempDir::new().unwrap();
    let state = Arc::new(make_state(&dir));
    let file = dir.path().join("stamped.log");
    std::fs::write(&file, "X\n").unwrap();
    let file = std::path::PathBuf::from(canonicalize_for_authorization(&file).expect("canonical"));
    let id = open(&state, &file);

    let ignore = state.watcher_ignore.lock().unwrap();
    let renamer = Arc::clone(&state);
    let renamed_id = id.clone();
    let renaming = std::thread::spawn(move || rename_note_inner(&renamer, &renamed_id, "renamed"));
    // The rename reads the file and blocks on its stamps.
    std::thread::sleep(Duration::from_millis(200));
    let store = state.store.lock().unwrap();
    drop(ignore);
    std::thread::sleep(Duration::from_millis(600));
    drop(store);
    let renamed = renaming
        .join()
        .expect("rename thread")
        .expect("the rename lands");

    let to = file.with_file_name("renamed.log");
    assert_eq!(renamed.source_path.as_deref(), to.to_str());
    let decision = state.watcher_ignore.lock().unwrap().decide(
        &source_key(&to),
        Some(b"X\n"),
        Instant::now(),
        Duration::from_millis(300),
    );
    assert_eq!(
        decision,
        SuppressDecision::Suppress,
        "the new name's stamp aged out while the rename waited for the store"
    );
}

#[cfg(unix)]
#[test]
fn a_rename_reads_its_file_with_the_store_free() {
    use std::io::Write;

    let dir = TempDir::new().unwrap();
    let state = Arc::new(make_state(&dir));
    let file = dir.path().join("big.log");
    std::fs::write(&file, "X\n").unwrap();
    let file = std::path::PathBuf::from(canonicalize_for_authorization(&file).expect("canonical"));
    let id = open(&state, &file);
    std::fs::remove_file(&file).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(&file)
        .status()
        .expect("mkfifo");
    assert!(made.success(), "mkfifo failed");

    let (reading, read_started) = mpsc::channel();
    let (go_on, let_go) = mpsc::channel::<()>();
    let pipe = file.clone();
    std::thread::spawn(move || {
        // Fed once: a second read of the file waits for a writer that never comes.
        let mut writer = std::fs::OpenOptions::new()
            .write(true)
            .open(&pipe)
            .expect("open the pipe");
        reading.send(()).unwrap();
        let_go.recv().unwrap();
        writer.write_all(b"X\n").expect("feed the pipe");
    });
    let (done, renamed) = mpsc::channel();
    let renamer = Arc::clone(&state);
    let renamed_id = id.clone();
    std::thread::spawn(move || {
        done.send(rename_note_inner(&renamer, &renamed_id, "renamed"))
            .unwrap();
    });

    read_started
        .recv_timeout(Duration::from_secs(10))
        .expect("the rename read its file");
    let store_was_free = state.store.try_lock().is_ok();
    go_on.send(()).unwrap();
    let renamed = renamed
        .recv_timeout(Duration::from_secs(10))
        .expect("the rename finished");
    assert!(
        store_was_free,
        "the rename held the store while it read the file"
    );
    let renamed = renamed.expect("renamed");
    assert_eq!(
        renamed.source_path.as_deref(),
        Some(
            file.with_file_name("renamed.log")
                .to_string_lossy()
                .as_ref()
        )
    );
}

#[cfg(unix)]
#[test]
fn the_reindex_at_quit_reads_a_file_with_the_store_free() {
    use jotra_tauri_lib::commands::pending_reindex::reindex_pending_at_quit;
    use std::io::Write;

    let dir = TempDir::new().unwrap();
    let app = app_over(&dir, &[("note.md", "before\n")]);
    let state: &AppState = app.state::<AppState>().inner();
    let file = state.notes_root().join("note.md");
    let id = open(state, &file);
    std::fs::remove_file(&file).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(&file)
        .status()
        .expect("mkfifo");
    assert!(made.success(), "mkfifo failed");
    state.fts_scheduler.on_edit(&id);

    let (reading, read_started) = mpsc::channel();
    let (go_on, let_go) = mpsc::channel::<()>();
    let pipe = file.clone();
    std::thread::spawn(move || {
        let mut writer = std::fs::OpenOptions::new()
            .write(true)
            .open(&pipe)
            .expect("open the pipe");
        reading.send(()).unwrap();
        let_go.recv().unwrap();
        writer.write_all(b"after\n").expect("feed the pipe");
    });
    let (done, finished) = mpsc::channel();
    let quitting = app.handle().clone();
    std::thread::spawn(move || {
        reindex_pending_at_quit(&quitting);
        done.send(()).unwrap();
    });

    read_started
        .recv_timeout(Duration::from_secs(10))
        .expect("the reindex read the file");
    let store_was_free = state.store.try_lock().is_ok();
    go_on.send(()).unwrap();
    finished
        .recv_timeout(Duration::from_secs(10))
        .expect("the reindex finished");
    assert!(
        store_was_free,
        "the reindex held the store while it read the file"
    );
}

/// The longest a test waits for an answer a share that stopped answering must
/// not hold up.
const IN_TIME: Duration = Duration::from_secs(5);

/// What `act` answers on a thread of its own, or `None` when it has not after
/// [`IN_TIME`].
fn in_time<T: Send + 'static>(act: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (done, answered) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(act());
    });
    answered.recv_timeout(IN_TIME).ok()
}

fn wait_until_asked(share: &StoppedShare) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while share.waiting() == 0 {
        assert!(Instant::now() < deadline, "nothing asked the share");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Whether another thread can take the store within a second, which it cannot
/// from one that holds it while it waits for the share.
fn store_comes_free(state: &AppState) -> bool {
    let deadline = Instant::now() + Duration::from_secs(1);
    while state.store.try_lock().is_err() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

/// A new folder called `name` beside the notes folder, spelled as the rows and
/// the lookups spell it: with no prefix on Windows, unlike `canonicalize`.
fn folder_beside(dir: &TempDir, name: &str) -> std::path::PathBuf {
    let folder = dir.path().join(name);
    std::fs::create_dir(&folder).unwrap();
    canonicalize_root(&folder).unwrap()
}

/// Two open tabs, one on a file in the notes folder and one on a file in a
/// folder beside it, the share a test stops.
struct TabsOnAndOffAShare {
    state: Arc<AppState>,
    share: std::path::PathBuf,
    here: String,
    there: String,
}

impl TabsOnAndOffAShare {
    fn over(dir: &TempDir) -> Self {
        let state = Arc::new(make_state(dir));
        let share = folder_beside(dir, "share");
        let here = state.notes_root().join("Here.md");
        std::fs::write(&here, "here\n").unwrap();
        std::fs::write(share.join("There.md"), "there\n").unwrap();
        let here = open(&state, &here);
        let there = open(&state, &share.join("There.md"));
        Self {
            state,
            share,
            here,
            there,
        }
    }

    fn path_of(&self, id: &str) -> std::path::PathBuf {
        let doc = self.state.store.lock().unwrap().get(id).unwrap();
        std::path::PathBuf::from(doc.source_path.expect("a file"))
    }
}

/// Puts a row for the file at `path` in the store and nothing else, as an open
/// by another command left it.
fn a_tab_on(state: &AppState, path: &std::path::Path) -> String {
    let doc = BufferManager::new()
        .open_external(path.to_string_lossy().into_owned())
        .expect("a row");
    let store = state.store.lock().unwrap();
    store.open_from_path_unindexed(&doc).expect("the row");
    doc.id
}

#[test]
fn a_save_asks_the_disk_nothing_with_the_store_held() {
    let dir = TempDir::new().unwrap();
    let app = app_over(&dir, &[("Plan.md", "# Plan\n")]);
    let state = app.state::<AppState>();
    let path = state.notes_root().join("Plan.md");
    let id = a_tab_on(&state, &path);

    let saving = restore_note_file(app.handle().clone(), id, "# Plan\n\nmarzipan\n".into());
    let saved = tauri::async_runtime::block_on(saving);

    assert!(saved.is_ok(), "{saved:?}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# Plan\n\nmarzipan\n"
    );
}

#[test]
fn nothing_a_tab_does_asks_the_disk_with_the_store_held() {
    let dir = TempDir::new().unwrap();
    let tabs = TabsOnAndOffAShare::over(&dir);
    let state = &*tabs.state;

    for id in [&tabs.here, &tabs.there] {
        read_buffer_content_inner(state, id).expect("reads");
        save_buffer_content_inner(state, id, "one\n").expect("saves");
        reindex_settled_buffer(state, id);
        close_buffer_inner(state, id).expect("closes");
        restore_buffer_inner(state, id).expect("reopens");
        open(state, &tabs.path_of(id));
        list_active_buffers_inner(state).expect("the tabs are listed");
    }
    assert_eq!(
        state.open_tabs().note_at(&tabs.path_of(&tabs.there)),
        Some(tabs.there.clone())
    );
    assert_eq!(state.open_tabs().open_files().len(), 2);

    let moved = tabs.share.join("Moved.md");
    let from = tabs.path_of(&tabs.there);
    std::fs::rename(&from, &moved).unwrap();
    FileTracking::of_state(&tabs.state)
        .files
        .note_file_moved(&tabs.there, &from, &moved);
    assert_eq!(tabs.path_of(&tabs.there), moved);
    close_buffers_inner(state, std::slice::from_ref(&tabs.there)).expect("closes");
    open(state, &moved);

    open_generated_document(state, "Shortcuts", "generated\n").expect("the page opens");
    open_generated_document(state, "Shortcuts", "generated again\n").expect("it opens again");

    let unsaved = BufferManager::new().create_buffer(None).expect("a note");
    state.store.lock().unwrap().insert(&unsaved).unwrap();
    suggest_note_save_path(state, &unsaved.id).expect("a place is suggested");
    let chosen = state.notes_root().join("Chosen.md");
    save_note_to_inner(state, &unsaved.id, "chosen\n", &chosen.to_string_lossy())
        .expect("the note is saved there");
}

/// Puts a tab with no file yet in the store.
fn a_blank_tab(state: &AppState) -> String {
    let doc = BufferManager::new().create_buffer(None).expect("a note");
    state.store.lock().unwrap().insert(&doc).unwrap();
    doc.id
}

#[test]
fn a_new_and_a_renamed_file_ask_the_disk_nothing_with_the_store_held() {
    let dir = TempDir::new().unwrap();
    let tabs = TabsOnAndOffAShare::over(&dir);
    let state = &*tabs.state;
    let text_at = |path: &std::path::Path| std::fs::read_to_string(path).expect("the file");

    let made = new_note_named_inner(state, "Made").expect("a new file");
    let link = state.notes_root().join("Link.md");
    std::fs::write(&link, "[[Here]]\n").unwrap();
    state
        .notes_index
        .reconcile(&state.notes_root(), &|| false, &|_| false)
        .expect("reconcile");

    rename_note_inner(state, &made.id, "Made again").expect("a tab in the notes folder");
    rename_note_inner(state, &tabs.there, "Elsewhere.md").expect("a tab on another file");
    assert_eq!(tabs.path_of(&tabs.there), tabs.share.join("Elsewhere.md"));
    let named = rename_note_inner(state, &a_blank_tab(state), "Named").expect("a tab with no file");
    assert!(named.source_path.is_some());

    let here = tabs.path_of(&tabs.here).to_string_lossy().into_owned();
    let renamed = rename_note_with_links_inner(state, &here, "There", true).expect("a linked file");
    assert_eq!(renamed.updated, 1, "{renamed:?}");
    assert_eq!(text_at(&link), "[[There]]\n");
    let token = renamed.undo_token.expect("an undo");
    undo_rename_with_links_inner(state, &token).expect("the rename is undone");
    assert_eq!(text_at(&link), "[[Here]]\n");

    close_buffer_inner(state, &tabs.here).expect("closes");
    rename_note_with_links_inner(state, &here, "Closed", false).expect("a file no tab has open");
    assert_eq!(
        tabs.path_of(&tabs.here),
        state.notes_root().join("Closed.md")
    );
}

/// A rename that is about to move its file, which is on a share that stopped
/// answering once every check of the rename was made.
struct AboutToMove<T> {
    renaming: std::thread::JoinHandle<T>,
    stopped: StoppedShare,
}

impl<T: Send + 'static> AboutToMove<T> {
    fn of(
        tabs: &TabsOnAndOffAShare,
        share: &std::path::Path,
        rename: impl FnOnce(&AppState) -> T + Send + 'static,
    ) -> Self {
        let stamps = tabs.state.watcher_ignore.lock().unwrap();
        let state = Arc::clone(&tabs.state);
        let renaming = std::thread::spawn(move || rename(&state));
        // It reads the file and waits to stamp both names.
        std::thread::sleep(Duration::from_millis(200));
        let store = tabs.state.store.lock().unwrap();
        drop(stamps);
        // It waits for the store to look at the rows again.
        std::thread::sleep(Duration::from_millis(200));
        let stopped = lookup::stop_answering(share);
        drop(store);
        wait_until_asked(&stopped);
        Self { renaming, stopped }
    }

    /// What the rename answers once the share answers again.
    fn goes_on(self) -> T {
        drop(self.stopped);
        self.renaming.join().expect("the rename ended")
    }
}

#[test]
fn a_file_moves_to_its_new_name_with_the_store_free() {
    let dir = TempDir::new().unwrap();
    let tabs = TabsOnAndOffAShare::over(&dir);
    let there = tabs.there.clone();
    let rename = AboutToMove::of(&tabs, &tabs.share, move |state| {
        rename_note_inner(state, &there, "Renamed.md")
    });

    let is_free = store_comes_free(&tabs.state);
    // What a listing of the tabs finds between the move and the row write.
    tabs.state.mark_removed_on_disk(&tabs.there);
    rename.goes_on().expect("renamed");

    assert!(is_free, "the rename held the store while its file moved");
    assert_eq!(tabs.path_of(&tabs.there), tabs.share.join("Renamed.md"));
    save_buffer_content_inner(&tabs.state, &tabs.there, "more\n").expect("its file is there");
}

#[test]
fn a_file_goes_back_when_another_tab_opens_on_its_new_name() {
    let dir = TempDir::new().unwrap();
    let tabs = TabsOnAndOffAShare::over(&dir);
    let (from, to) = (tabs.path_of(&tabs.there), tabs.share.join("Taken.md"));
    let there = tabs.there.clone();
    let rename = AboutToMove::of(&tabs, &tabs.share, move |state| {
        rename_note_inner(state, &there, "Taken.md")
    });

    a_tab_on(&tabs.state, &to);
    let refused = rename.goes_on().expect_err("two tabs on one file");

    assert_eq!(refused, "Pick another name: \"Taken.md\" is open in a tab.");
    assert_eq!(tabs.path_of(&tabs.there), from);
    assert!(from.exists() && !to.exists());
}

#[test]
fn a_tab_whose_file_is_gone_keeps_its_name_to_itself() {
    let dir = TempDir::new().unwrap();
    let tabs = TabsOnAndOffAShare::over(&dir);
    let (here, gone) = (
        tabs.path_of(&tabs.here),
        tabs.state.notes_root().join("Gone.md"),
    );
    std::fs::write(&gone, "gone\n").unwrap();
    open(&tabs.state, &gone);
    std::fs::remove_file(&gone).unwrap();

    let refused = rename_note_inner(&tabs.state, &tabs.here, "Gone").expect_err("a tab is on it");

    assert_eq!(refused, "Pick another name: \"Gone.md\" is open in a tab.");
    assert_eq!(tabs.path_of(&tabs.here), here);
    assert!(here.exists() && !gone.exists());
}

#[test]
fn a_tab_that_opens_on_a_file_as_it_is_renamed_goes_with_it() {
    let dir = TempDir::new().unwrap();
    let tabs = TabsOnAndOffAShare::over(&dir);
    let folder = state_folder(&tabs, "Sub");
    let (from, to) = (folder.join("Plan.md"), folder.join("Scheme.md"));
    std::fs::write(&from, "# Plan\n").unwrap();
    let asked = from.to_string_lossy().into_owned();
    let rename = AboutToMove::of(&tabs, &folder, move |state| {
        rename_note_with_links_inner(state, &asked, "Scheme", false)
    });

    let opened = a_tab_on(&tabs.state, &from);
    rename.goes_on().expect("renamed");

    assert!(to.exists() && !from.exists());
    assert_eq!(tabs.path_of(&opened), to);
}

#[test]
fn archived_files_move_into_a_folder_that_does_not_answer_with_the_store_free() {
    let dir = TempDir::new().unwrap();
    let state = Arc::new(make_state(&dir));
    let archive = state.jotra_dir.join("archive");
    std::fs::create_dir_all(&archive).unwrap();
    std::fs::write(archive.join("Old.md"), "old\n").unwrap();
    let stopped = lookup::stop_answering(&state.notes_root());
    let moving = {
        let state = Arc::clone(&state);
        std::thread::spawn(move || move_archived_notes_inner(&state))
    };
    wait_until_asked(&stopped);

    let is_free = store_comes_free(&state);
    drop(stopped);
    let outcome = moving.join().expect("the move ended").expect("moved");

    assert!(is_free, "the store was held while the files moved");
    assert_eq!(outcome.moved, 1);
    assert!(state.notes_root().join("Old.md").exists());
}

#[test]
fn a_command_waiting_for_tabs_on_a_silent_share_is_answered_once_they_close() {
    let dir = TempDir::new().unwrap();
    let tabs = TabsOnAndOffAShare::over(&dir);
    let closed: Vec<String> = (0..30)
        .map(|at| tabs.share.join(format!("{at}.md")))
        .map(|file| file.to_string_lossy().into_owned())
        .collect();
    let marker = create_wait_marker(&tabs.state.jotra_dir, "t1").unwrap();
    tabs.state
        .cli_waits
        .lock()
        .unwrap()
        .register("t1", closed.clone());
    let stopped = lookup::stop_answering(&tabs.share);

    let state = Arc::clone(&tabs.state);
    let answered = in_time(move || tabs_closed(&state, &closed));
    drop(stopped);

    assert!(answered.is_some(), "the command waited for the share");
    assert!(!marker.exists());
}

/// What a tab on a silent share is asked to do, each of which waits for the
/// share for as long as it takes.
type OnAShare = fn(&AppState, &str);

const ON_A_SILENT_SHARE: [(&str, OnAShare); 7] = [
    ("save", |state, id| {
        let _ = save_buffer_content_inner(state, id, "more\n");
    }),
    ("reindex", reindex_settled_buffer),
    ("close", |state, id| {
        let _ = close_buffer_inner(state, id);
    }),
    ("closing several", |state, id| {
        let _ = close_buffers_inner(state, &[id.to_string()]);
    }),
    ("looking for the tab of another file", |state, _| {
        let _ = state
            .open_tabs()
            .note_at(std::path::Path::new("/nowhere/Plan.md"));
    }),
    ("listing the open files", |state, _| {
        let _ = state.open_tabs().open_files();
    }),
    ("the maintenance after the launch", |state, _| {
        state.run_startup_maintenance()
    }),
];

#[test]
fn a_tab_on_a_share_that_stopped_answering_leaves_the_store_free() {
    for (what, act) in ON_A_SILENT_SHARE {
        let dir = TempDir::new().unwrap();
        let tabs = TabsOnAndOffAShare::over(&dir);
        let stopped = lookup::stop_answering(&tabs.share);
        let (state, there) = (Arc::clone(&tabs.state), tabs.there.clone());
        let acting = std::thread::spawn(move || act(&state, &there));
        wait_until_asked(&stopped);

        let is_free = store_comes_free(&tabs.state);
        drop(stopped);
        acting.join().expect("it ended once the share answered");
        assert!(
            is_free,
            "{what} holds the store while it waits for the share"
        );
    }
}

#[test]
fn a_save_to_a_share_that_stopped_answering_holds_back_no_other_save() {
    let dir = TempDir::new().unwrap();
    let tabs = TabsOnAndOffAShare::over(&dir);
    let stopped = lookup::stop_answering(&tabs.share);
    let (state, there) = (Arc::clone(&tabs.state), tabs.there.clone());
    let stalled =
        std::thread::spawn(move || save_buffer_content_inner(&state, &there, "there, later\n"));
    wait_until_asked(&stopped);

    let (state, here) = (Arc::clone(&tabs.state), tabs.here.clone());
    let saved = in_time(move || save_buffer_content_inner(&state, &here, "here, now\n"));

    drop(stopped);
    stalled
        .join()
        .expect("the stalled save ended")
        .expect("it landed once the share answered");
    saved
        .expect("the save waited for the one to the share")
        .expect("the save lands");
    for (id, text) in [(&tabs.here, "here, now\n"), (&tabs.there, "there, later\n")] {
        assert_eq!(std::fs::read_to_string(tabs.path_of(id)).unwrap(), text);
    }
}

impl TabsOnAndOffAShare {
    /// Runs `act` on the tab on the share, whose file is moved into the notes
    /// folder while `act` waits to hear where its path leads, and answers what
    /// `act` did with the two paths.
    fn moved_while<T: Send + 'static>(
        &self,
        act: impl FnOnce(&AppState, &str) -> T + Send + 'static,
    ) -> (T, [std::path::PathBuf; 2]) {
        let from = self.path_of(&self.there);
        let to = self.state.notes_root().join("There.md");
        let stopped = lookup::stop_answering(&self.share);
        let (state, there) = (Arc::clone(&self.state), self.there.clone());
        let acting = std::thread::spawn(move || act(&state, &there));
        wait_until_asked(&stopped);

        std::fs::rename(&from, &to).expect("the file moves");
        let store = self.state.lock_store();
        store
            .update_source_path(&self.there, &to.to_string_lossy())
            .expect("its row follows");
        drop(store);
        drop(stopped);
        (acting.join().expect("it ended"), [from, to])
    }
}

#[test]
fn a_save_lands_where_its_file_went_while_its_path_was_looked_up() {
    let dir = TempDir::new().unwrap();
    let tabs = TabsOnAndOffAShare::over(&dir);

    let (saved, [from, to]) =
        tabs.moved_while(|state, id| save_buffer_content_inner(state, id, "there, later\n"));

    saved.expect("the save lands");
    assert_eq!(std::fs::read_to_string(to).unwrap(), "there, later\n");
    assert!(!from.exists(), "the save made the file it had left again");
}

#[test]
fn a_closed_tab_reopens_on_the_file_its_row_has_by_the_time_it_answers() {
    let dir = TempDir::new().unwrap();
    let tabs = TabsOnAndOffAShare::over(&dir);
    close_buffer_inner(&tabs.state, &tabs.there).expect("closes");

    let (reopened, [_, to]) = tabs.moved_while(restore_buffer_inner);

    let doc = reopened.expect("reopens").doc.expect("a row");
    assert_eq!(doc.source_path.as_deref(), to.to_str());
}

#[test]
fn the_tabs_are_listed_while_one_of_them_is_on_a_share_that_stopped_answering() {
    let dir = TempDir::new().unwrap();
    let tabs = TabsOnAndOffAShare::over(&dir);
    std::fs::write(tabs.path_of(&tabs.here), "grown while it was closed\n").unwrap();
    let stopped = lookup::stop_answering(&tabs.share);

    let state = Arc::clone(&tabs.state);
    let listed = in_time(move || list_active_buffers_inner(&state));

    drop(stopped);
    let listed = listed
        .expect("the tabs waited for the share")
        .expect("the tabs are listed");
    let sizes: Vec<(&str, u64)> = listed
        .iter()
        .map(|doc| (doc.id.as_str(), doc.size_bytes))
        .collect();
    assert_eq!(
        sizes,
        [(tabs.here.as_str(), 26), (tabs.there.as_str(), 6)],
        "the tab on the share is listed at the size on record"
    );
}

#[test]
fn a_tab_the_listing_gave_up_on_is_taken_up_once_its_file_answers() {
    let dir = TempDir::new().unwrap();
    let left = TabsOnAndOffAShare::over(&dir);
    let (share, there) = (left.share.clone(), left.there.clone());
    let path = left.path_of(&there);
    drop(left);
    std::fs::write(&path, "grown while Jotra was closed\n").unwrap();
    let app = mock_builder()
        .manage(make_state(&dir))
        .build(mock_context(noop_assets()))
        .expect("mock app");
    let state: &AppState = app.state::<AppState>().inner();
    let size_of = |id: &str| state.lock_store().get(id).unwrap().size_bytes;

    let stopped = lookup::stop_answering(&share);
    let listing = list_active_buffers(app.handle().clone());
    let listed = tauri::async_runtime::block_on(listing).expect("the tabs are listed");
    assert_eq!(listed.len(), 2);
    assert_eq!(size_of(&there), 6, "the size on record stands for now");
    drop(stopped);

    let deadline = Instant::now() + Duration::from_secs(10);
    while state.source_identity(&there).is_none() {
        assert!(Instant::now() < deadline, "the tab's file is not followed");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(size_of(&there), 29);
    assert!(state
        .authorized_paths
        .is_blessed_source(&path.to_string_lossy()));
}

#[test]
fn a_launch_allows_a_tab_its_path_and_asks_where_it_leads_as_the_tabs_are_listed() {
    let dir = TempDir::new().unwrap();
    let left = TabsOnAndOffAShare::over(&dir);
    let (share, path) = (left.share.clone(), left.path_of(&left.there));
    drop(left);
    let moved = share.with_file_name("moved");
    std::fs::rename(&share, &moved).unwrap();
    link_folder(&moved, &share);
    let state = Arc::new(make_state(&dir));
    let may_write = |path: &std::path::Path| {
        let allowed = &state.authorized_paths;
        allowed.is_blessed_source(&path.to_string_lossy())
    };

    let stopped = lookup::stop_answering(&share);
    let launching = Arc::clone(&state);
    let allowed = in_time(move || {
        bless_persisted_sources(&launching.lock_store(), &launching.authorized_paths)
    });
    drop(stopped);
    assert_eq!(allowed, Some(2), "the launch waited for the share");
    assert!(may_write(&path));
    assert!(!may_write(&moved.join("There.md")));

    list_active_buffers_inner(&state).expect("the tabs are listed");
    assert!(may_write(&moved.join("There.md")));
}

#[test]
fn a_tab_is_found_while_another_one_is_on_a_share_that_stopped_answering() {
    let dir = TempDir::new().unwrap();
    let tabs = TabsOnAndOffAShare::over(&dir);
    // Its row names the file through a folder that became a link since.
    let old = state_folder(&tabs, "Old");
    let moved = old.with_file_name("New");
    std::fs::write(old.join("Linked.md"), "linked\n").unwrap();
    let linked = open(&tabs.state, &old.join("Linked.md"));
    std::fs::rename(&old, &moved).unwrap();
    link_folder(&moved, &old);
    let stopped = lookup::stop_answering(&tabs.share);

    let (here, resolved) = (tabs.path_of(&tabs.here), moved.join("Linked.md"));
    let found = [here, resolved].map(|path| {
        let state = Arc::clone(&tabs.state);
        in_time(move || state.open_tabs().note_at(&path))
    });

    drop(stopped);
    assert_eq!(
        found,
        [Some(Some(tabs.here.clone())), Some(Some(linked))],
        "a tab on another file waited for the share"
    );
}

/// A new folder called `name` in the notes folder.
fn state_folder(tabs: &TabsOnAndOffAShare, name: &str) -> std::path::PathBuf {
    let folder = tabs.state.notes_root().join(name);
    std::fs::create_dir(&folder).unwrap();
    folder
}

fn link_folder(to: &std::path::Path, link: &std::path::Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(to, link).expect("link");
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(to, link).expect("link");
}

/// An app, a file in its notes folder and a share beside it with a file of its
/// own, each path as the system hands it over.
struct HandedOver {
    app: tauri::App<MockRuntime>,
    share: std::path::PathBuf,
    here: String,
    there: String,
}

impl HandedOver {
    fn over(dir: &TempDir) -> Self {
        let app = app_over(dir, &[("Here.md", "here\n")]);
        let share = folder_beside(dir, "share");
        let there = share.join("There.md");
        std::fs::write(&there, "there\n").unwrap();
        let state = app.state::<AppState>();
        let here = state.notes_root().join("Here.md");
        // A late file shows the window, and no page of this one ever paints.
        state.window_revealed.store(true, Ordering::SeqCst);
        Self {
            app,
            share,
            here: here.to_string_lossy().into_owned(),
            there: there.to_string_lossy().into_owned(),
        }
    }

    fn state(&self) -> &AppState {
        self.app.state::<AppState>().inner()
    }

    /// Hands `paths` over as the main thread does, which must not wait.
    fn hand_over(&self, paths: &[&str]) {
        let app = self.app.handle().clone();
        let paths = paths.iter().map(|path| path.to_string()).collect();
        in_time(move || open_handed_over(&app, paths)).expect("the main thread waited");
    }

    /// Starts the app with `args`, which no window waits for.
    fn launch_with(&self, args: &[&str]) {
        let app = self.app.handle().clone();
        let args = args.iter().map(std::ffi::OsString::from).collect();
        in_time(move || open_launch_arguments(&app, args)).expect("the launch waited");
    }

    /// Drops `paths` onto the window as the main thread does, which must not
    /// wait.
    fn drop_onto_the_window(&self, paths: &[&str], position: Option<DropPoint>) {
        let app = self.app.handle().clone();
        let paths = paths.iter().map(std::path::PathBuf::from).collect();
        in_time(move || open_dropped(&app, paths, position)).expect("the main thread waited");
    }

    /// What the window is sent as `event`, for a window that listens.
    fn sent_as(&self, event: &str) -> mpsc::Receiver<serde_json::Value> {
        self.state().frontend_ready.store(true, Ordering::SeqCst);
        let (sent, heard) = mpsc::channel();
        self.app.listen_any(event, move |event| {
            let sent_now: serde_json::Value = serde_json::from_str(event.payload()).expect("json");
            let _ = sent.send(sent_now["payload"].clone());
        });
        heard
    }

    fn kept_files(&self) -> Vec<String> {
        self.state().pending_opens.lock().unwrap().clone()
    }

    /// Waits until the files kept for the window are `paths`.
    fn wait_for_files(&self, paths: &[&str]) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let kept = self.kept_files();
            if kept == paths {
                return;
            }
            assert!(Instant::now() < deadline, "the window is kept {kept:?}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn open_folder(&self) -> Option<std::path::PathBuf> {
        self.state().workspace_root.lock().unwrap().clone()
    }

    fn wait_for_folder(&self, folder: &std::path::Path) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.open_folder().as_deref() != Some(folder) {
            assert!(Instant::now() < deadline, "the folder never opened");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[test]
fn a_silent_file_handed_over_holds_up_neither_the_main_thread_nor_the_others() {
    let dir = TempDir::new().unwrap();
    let handed = HandedOver::over(&dir);
    let stopped = lookup::stop_answering(&handed.share);

    handed.hand_over(&[&handed.there, &handed.here]);
    handed.wait_for_files(&[&handed.here]);
    drop(stopped);

    handed.wait_for_files(&[&handed.here, &handed.there]);
    for path in [&handed.here, &handed.there] {
        assert!(handed.state().authorized_paths.is_pending_open(path));
    }
}

#[test]
fn files_handed_over_to_a_window_that_listens_are_sent_to_it_in_their_order() {
    let dir = TempDir::new().unwrap();
    let handed = HandedOver::over(&dir);
    let heard = handed.sent_as("jotra://pending-opens");

    let gone = handed.share.join("gone.md");
    handed.hand_over(&[&handed.there, &gone.to_string_lossy(), &handed.here]);

    let sent = heard.recv_timeout(IN_TIME).expect("the files are sent");
    assert_eq!(
        sent["paths"],
        serde_json::json!([handed.there, handed.here])
    );
    assert!(handed.kept_files().is_empty());
}

#[test]
fn the_last_folder_handed_over_opens_with_the_files_beside_it() {
    let dir = TempDir::new().unwrap();
    let handed = HandedOver::over(&dir);
    let last = folder_beside(&dir, "last");

    handed.hand_over(&[
        &handed.share.to_string_lossy(),
        &handed.here,
        &last.to_string_lossy(),
    ]);

    handed.wait_for_files(&[&handed.here]);
    handed.wait_for_folder(&last);
}

#[test]
fn a_silent_folder_handed_over_opens_once_it_answers() {
    let dir = TempDir::new().unwrap();
    let handed = HandedOver::over(&dir);
    let stopped = lookup::stop_answering(&handed.share);

    handed.hand_over(&[&handed.share.to_string_lossy(), &handed.here]);
    handed.wait_for_files(&[&handed.here]);
    assert_eq!(handed.open_folder(), None);
    drop(stopped);

    handed.wait_for_folder(&handed.share);
}

#[test]
fn a_folder_that_answers_late_leaves_the_one_opened_meanwhile() {
    let dir = TempDir::new().unwrap();
    let handed = HandedOver::over(&dir);
    let meanwhile = folder_beside(&dir, "meanwhile");
    let stopped = lookup::stop_answering(&handed.share);

    handed.hand_over(&[&handed.share.to_string_lossy(), &handed.there, &handed.here]);
    handed.wait_for_files(&[&handed.here]);
    hold_workspace_root(handed.state(), &meanwhile).expect("opens");
    drop(stopped);

    handed.wait_for_files(&[&handed.here, &handed.there]);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(handed.open_folder(), Some(meanwhile));
}

/// Asking for the folder that is open already is asking for one all the same.
#[test]
fn a_folder_that_answers_late_leaves_the_open_one_that_was_handed_over_since() {
    let dir = TempDir::new().unwrap();
    let handed = HandedOver::over(&dir);
    let open = folder_beside(&dir, "open");
    hold_workspace_root(handed.state(), &open).expect("opens");
    let (told, heard) = mpsc::channel();
    handed.state().event_bus.subscribe(move |event| {
        if let JotraEvent::WorkspaceRootChanged { root } = event {
            let _ = told.send(root.clone());
        }
    });
    let stopped = lookup::stop_answering(&handed.share);

    handed.hand_over(&[&handed.share.to_string_lossy(), &handed.there]);
    wait_until_asked(&stopped);
    handed.hand_over(&[&open.to_string_lossy()]);
    heard.recv_timeout(IN_TIME).expect("it is said again");
    drop(stopped);

    handed.wait_for_files(&[&handed.there]);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(handed.open_folder(), Some(open));
}

/// What the app does with the event, read from its source: only a running app
/// raises one.
#[test]
fn what_macos_hands_over_is_not_looked_up_on_the_main_thread() {
    const LIB_RS: &str = include_str!("../src/lib.rs");
    let (_, opened) = LIB_RS
        .split_once("tauri::RunEvent::Opened { urls } = &event")
        .expect("the app hears of files it is handed");
    let (opened, _) = opened
        .split_once("tauri::RunEvent::Reopen")
        .expect("the event after it");

    assert!(opened.contains("open_handed_over(app_handle, "));
    for asks in ["canonicalize", "is_dir", "is_file", "exists", "metadata"] {
        assert!(!opened.contains(asks), "it asks the disk: {asks}");
    }
}

#[test]
fn a_launch_keeps_each_file_it_was_given_once_and_in_order() {
    let dir = TempDir::new().unwrap();
    let handed = HandedOver::over(&dir);
    handed
        .state()
        .pending_opens
        .lock()
        .unwrap()
        .push("earlier.md".to_string());
    let gone = handed.share.join("gone.md");

    handed.launch_with(&[]);
    assert_eq!(handed.kept_files(), ["earlier.md"]);
    handed.launch_with(&[
        &handed.there,
        "--flag",
        "-v",
        &gone.to_string_lossy(),
        &handed.here,
        &handed.there,
    ]);

    assert_eq!(
        handed.kept_files(),
        ["earlier.md", &handed.there, &handed.here]
    );
    for path in [&handed.there, &handed.here] {
        let allowed = &handed.state().authorized_paths;
        assert!(allowed.consume_for_open(path));
        assert!(!allowed.consume_for_open(path));
    }
}

#[test]
fn a_silent_file_given_to_a_launch_holds_up_neither_the_window_nor_the_others() {
    let dir = TempDir::new().unwrap();
    let handed = HandedOver::over(&dir);
    let stopped = lookup::stop_answering(&handed.share);

    handed.launch_with(&[&handed.there, &handed.here]);
    assert_eq!(handed.kept_files(), std::slice::from_ref(&handed.here));
    drop(stopped);

    handed.wait_for_files(&[&handed.here, &handed.there]);
}

#[test]
fn a_launch_opens_the_last_folder_it_was_given_with_the_files_beside_it() {
    let dir = TempDir::new().unwrap();
    let handed = HandedOver::over(&dir);
    let (saved, last) = (folder_beside(&dir, "saved"), folder_beside(&dir, "last"));
    hold_workspace_root(handed.state(), &saved).expect("the folder of the last session");

    handed.launch_with(&[
        &handed.share.to_string_lossy(),
        &handed.here,
        &last.to_string_lossy(),
    ]);

    assert_eq!(handed.kept_files(), std::slice::from_ref(&handed.here));
    assert_eq!(handed.open_folder(), Some(last));
}

#[test]
fn a_silent_folder_given_to_a_launch_takes_the_place_of_the_saved_one_once_it_answers() {
    let dir = TempDir::new().unwrap();
    let handed = HandedOver::over(&dir);
    let saved = folder_beside(&dir, "saved");
    hold_workspace_root(handed.state(), &saved).expect("the folder of the last session");
    let stopped = lookup::stop_answering(&handed.share);

    handed.launch_with(&[&handed.share.to_string_lossy()]);
    assert_eq!(handed.open_folder(), Some(saved));
    drop(stopped);

    handed.wait_for_folder(&handed.share);
}

#[test]
fn files_dropped_onto_the_window_are_sent_to_it_with_the_place() {
    let dir = TempDir::new().unwrap();
    let handed = HandedOver::over(&dir);
    let heard = handed.sent_as("jotra://files-dropped");
    let gone = handed.share.join("gone.md");

    // A drag whose pasteboard is empty drops nothing.
    handed.drop_onto_the_window(&[], None);
    handed.drop_onto_the_window(&["", "relative/missing", "/no/such/file"], None);
    handed.drop_onto_the_window(
        &[&handed.there, &gone.to_string_lossy(), &handed.here],
        Some(DropPoint { x: 12.0, y: 8.0 }),
    );

    let sent = heard.recv_timeout(IN_TIME).expect("the files are sent");
    assert_eq!(
        sent,
        serde_json::json!({
            "paths": [handed.there, handed.here],
            "position": { "x": 12.0, "y": 8.0 },
        })
    );
    for path in [&handed.there, &handed.here] {
        assert!(handed.state().authorized_paths.is_pending_open(path));
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(heard.try_recv().is_err(), "nothing else was dropped");
}

#[test]
fn a_silent_file_dropped_onto_the_window_opens_by_itself_once_it_answers() {
    let dir = TempDir::new().unwrap();
    let handed = HandedOver::over(&dir);
    let dropped = handed.sent_as("jotra://files-dropped");
    let opened = handed.sent_as("jotra://pending-opens");
    let stopped = lookup::stop_answering(&handed.share);

    handed.drop_onto_the_window(&[&handed.there, &handed.here], None);
    let sent = dropped
        .recv_timeout(IN_TIME)
        .expect("the file that is there");
    assert_eq!(sent["paths"], serde_json::json!([handed.here]));
    drop(stopped);

    let sent = opened.recv_timeout(IN_TIME).expect("the silent file");
    assert_eq!(sent["paths"], serde_json::json!([handed.there]));
}

/// What the app does as it starts and as files are dropped onto it, read from
/// its source: only a running app does either.
#[test]
fn neither_a_launch_nor_a_drop_looks_its_files_up_on_the_main_thread() {
    const LIB_RS: &str = include_str!("../src/lib.rs");
    let between = |from: &str, to: &str| {
        let (_, after) = LIB_RS.split_once(from).expect(from);
        after.split_once(to).expect(to).0
    };
    let launch = between("std::env::args_os()", "app.listen(\"frontend-ready\"");
    let dropped = between("tauri::DragDropEvent::Drop {", "#[cfg(test)]");

    assert!(launch.contains("open_launch_arguments(&handle, "));
    assert!(launch.contains("spawn_blocking(move || links::follow("));
    assert!(dropped.contains("open_dropped(app_handle, "));
    for part in [launch, dropped] {
        for asks in ["canonicalize", "is_dir", "is_file", "exists", "metadata"] {
            assert!(!part.contains(asks), "it asks the disk: {asks}");
        }
    }
}

#[test]
fn a_search_answers_while_a_save_of_a_note_to_be_reindexed_has_stalled() {
    let dir = TempDir::new().unwrap();
    let app = app_over(
        &dir,
        &[("Plan.md", "# Plan\n"), ("Log.md", "the harbour\n")],
    );
    let state: &AppState = app.state::<AppState>().inner();
    let id = open_and_save(state, "Plan.md", "# Plan\n\nmarzipan\n");

    let stalled = state.buffer_writes.turn(&id);
    let handle = app.handle().clone();
    let found = in_time(move || {
        tauri::async_runtime::block_on(search_buffers(handle, "harbo".to_string()))
    });
    drop(stalled);

    let found = found
        .expect("the search waited for the stalled save")
        .expect("search");
    assert_eq!(found.total, 1);
}

#[cfg(unix)]
#[test]
fn the_quit_gives_up_on_a_file_that_does_not_answer() {
    use jotra_tauri_lib::commands::pending_reindex::reindex_pending_at_quit;

    let dir = TempDir::new().unwrap();
    let app = app_over(&dir, &[("Plan.md", "# Plan\n")]);
    let state: &AppState = app.state::<AppState>().inner();
    open_and_save(state, "Plan.md", "# Plan\n\nmarzipan\n");
    let path = state.notes_root().join("Plan.md");
    std::fs::remove_file(&path).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(&path)
        .status()
        .expect("mkfifo");
    assert!(made.success(), "mkfifo failed");

    let handle = app.handle().clone();
    let quit = in_time(move || reindex_pending_at_quit(&handle));
    let is_free = store_comes_free(state);
    // A reader that waits for a writer ends once there has been one.
    let _ = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path);

    assert!(quit.is_some(), "the quit waited for the file");
    assert!(is_free, "the reindex holds the store while it waits");
}

#[test]
fn a_link_resolves_during_the_startup_vacuum_when_no_name_was_read_before() {
    let dir = TempDir::new().unwrap();
    drop(app_over(
        &dir,
        &[("Plan.md", "# Plan\n"), ("Budget.md", "Ten thousand.\n")],
    ));
    // Opened again over the same index, whose names nothing has read.
    let app = mock_builder()
        .manage(make_state(&dir))
        .build(mock_context(noop_assets()))
        .expect("mock app");
    let state: &AppState = app.state::<AppState>().inner();
    fill_with_free_pages(state);
    let from = state.notes_root().join("Plan.md");
    let from = from.to_string_lossy().into_owned();
    let (reached_tx, reached_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    std::thread::scope(|scope| {
        let maintenance = scope.spawn(move || {
            jotra_storage::maintenance::before_next_vacuum(move || {
                let _ = reached_tx.send(());
                let _ = release_rx.recv_timeout(VACUUM_HELD_FOR);
            });
            state.run_startup_maintenance();
        });
        reached_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the maintenance reached its VACUUM");

        let asked = Instant::now();
        let answer = resolve_note_link_inner(&state.notes_index, &from, "Budget");
        let waited = asked.elapsed();
        let _ = release_tx.send(());
        maintenance.join().expect("the maintenance ran");

        assert!(answer.is_ok(), "{answer:?}");
        assert!(
            waited < Duration::from_secs(2),
            "the link waited {} ms for the VACUUM",
            waited.as_millis()
        );
    });
}

/// Polls `answer` once on this thread, as the main thread does with a command,
/// and fails when that waited or already had the answer.
fn assert_handed_over<T>(name: &str, answer: impl std::future::Future<Output = T>) {
    let mut answer = std::pin::pin!(answer);
    let asked = Instant::now();
    let polled = answer
        .as_mut()
        .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()));
    assert!(polled.is_pending(), "{name} answered on this thread");
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "{name} waited for the folder"
    );
}

/// Each of these asks the disk where a path leads, which a share that stopped
/// answering never says.
#[test]
fn no_question_to_the_index_waits_for_a_silent_folder_on_the_main_thread() {
    let dir = TempDir::new().unwrap();
    let app = app_over(&dir, &[("Plan.md", "# Plan\n")]);
    let root = app.state::<AppState>().notes_root();
    let plan = root.join("Plan.md").to_string_lossy().into_owned();
    let asker = || app.handle().clone();
    let stopped = lookup::stop_answering(&root);

    assert_handed_over("note_facts", note_facts(asker(), plan.clone()));
    assert_handed_over("note_backlinks", note_backlinks(asker(), plan.clone()));
    assert_handed_over(
        "note_heading_line",
        note_heading_line(asker(), plan.clone(), "plan".into()),
    );
    assert_handed_over(
        "resolve_note_link",
        resolve_note_link(asker(), plan, "Plan".into()),
    );
    assert_handed_over("note_graph", note_graph(asker()));
    assert_handed_over(
        "note_name_candidates",
        note_name_candidates(asker(), "pl".into(), None),
    );
    assert_handed_over(
        "note_folder_candidates",
        note_folder_candidates(asker(), "pl".into(), None),
    );
    assert_handed_over(
        "note_paths_in_folder",
        note_paths_in_folder(asker(), root.to_string_lossy().into_owned()),
    );
    assert_handed_over("get_notes_folder", get_notes_folder(asker()));
    drop(stopped);
}

/// Writes `text` to the note called `name` through a command that schedules the
/// deferred reindex, which its worker then runs by itself.
fn save_with_a_deferred_worker(app: &AppHandle<MockRuntime>, name: &str, text: &str) -> String {
    let state = app.state::<AppState>();
    let path = state.notes_root().join(name);
    let id = open(&state, &path);
    std::fs::remove_file(&path).unwrap();
    let saving = restore_note_file(app.clone(), id.clone(), text.into());
    tauri::async_runtime::block_on(saving).expect("the save lands");
    id
}

/// Waits until `count` places are taken in the queue of note `id`.
fn wait_for_places(state: &AppState, id: &str, count: u64, otherwise: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while state.buffer_writes.outstanding(id) != count {
        assert!(Instant::now() < deadline, "{otherwise}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn the_wait_for_pending_reindexes_lasts_as_long_as_the_deferred_worker_has_one() {
    let dir = TempDir::new().unwrap();
    let app = app_over(&dir, &[("Plan.md", "# Plan\n")]);
    let state: &AppState = app.state::<AppState>().inner();
    let id = save_with_a_deferred_worker(app.handle(), "Plan.md", "# Plan\n\nmarzipan\n");

    let landing = state.buffer_writes.turn(&id);
    wait_for_places(
        state,
        &id,
        2,
        "the deferred worker took no turn on the note",
    );
    let waited = state.notes_index.holding_writes(|| {
        drop(landing);
        wait_for_places(state, &id, 0, "the deferred worker never read the note");
        let waited = wait_for_reindexes(app.handle());
        assert!(
            waited.recv_timeout(Duration::from_millis(300)).is_err(),
            "the wait ended with the deferred worker's rows not in the index"
        );
        waited
    });
    waited
        .recv_timeout(Duration::from_secs(10))
        .expect("the wait ended");
    assert_eq!(index_hits(state, "marzipan"), 1);
}

#[test]
fn the_deferred_worker_reads_a_note_after_a_save_of_it_still_landing() {
    let dir = TempDir::new().unwrap();
    let app = app_over(&dir, &[("Plan.md", "# Plan\n")]);
    let state: &AppState = app.state::<AppState>().inner();
    let id = save_with_a_deferred_worker(app.handle(), "Plan.md", "# Plan\n\nmarzipan\n");

    let landing = state.buffer_writes.turn(&id);
    wait_for_places(
        state,
        &id,
        2,
        "the deferred worker read the note beside a save of it",
    );
    save_in_turn(state, &landing, "# Plan\n\nkestrel\n").expect("the save lands");
    drop(landing);

    let deadline = Instant::now() + Duration::from_secs(10);
    while index_hits(state, "kestrel") == 0 {
        assert!(Instant::now() < deadline, "the note was never reindexed");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(index_hits(state, "marzipan"), 0);
}

#[test]
fn a_reindex_left_for_a_busy_index_is_announced_once_its_rows_are_there() {
    let dir = TempDir::new().unwrap();
    let state = Arc::new(make_state(&dir));
    let path = state.notes_root().join("Plan.md");
    std::fs::write(&path, "# Plan\n").unwrap();
    let id = open(&state, &path);
    save_buffer_content_inner(&state, &id, "# Plan\n\nmarzipan\n").expect("the save lands");
    let (told, announced) = mpsc::channel();
    let index = Arc::clone(&state.notes_index);
    state.event_bus.subscribe(move |event| {
        if matches!(event, JotraEvent::NotesIndexed { .. }) {
            let query = jotra_core::search::to_prefix_match("marzipan").expect("query");
            let terms = jotra_core::search::search_terms("marzipan");
            let found = index.search_hits(&query, &terms, 10).expect("search");
            let _ = told.send(found.len());
        }
    });

    let reindexing = state.notes_index.holding_writes(|| {
        let worker = Arc::clone(&state);
        let reindexing = std::thread::spawn(move || reindex_settled_buffer(&worker, &id));
        assert!(
            announced.recv_timeout(Duration::from_millis(300)).is_err(),
            "the note was announced with its rows left for the write holding the index"
        );
        reindexing
    });
    reindexing.join().expect("the reindex ended");
    assert_eq!(
        announced.recv_timeout(Duration::from_secs(10)),
        Ok(1),
        "whoever reads the index on the announcement finds the rows"
    );
}

#[test]
fn a_context_pack_reads_a_file_in_the_encoding_its_tab_reads_it_in() {
    use jotra_tauri_lib::commands::buffer::reopen_with_encoding_inner;

    let dir = TempDir::new().unwrap();
    let app = app_over(&dir, &[("Plan.md", "See [[Menu]].\n"), ("Menu.md", "")]);
    let state: &AppState = app.state::<AppState>().inner();
    let menu = state.notes_root().join("Menu.md");
    std::fs::write(&menu, "caf\u{e9}\n").unwrap();
    let id = open(state, &menu);
    // UTF-8's two bytes for the accent are two letters in the encoding the
    // person chose, which the tab and every save of it read them as.
    reopen_with_encoding_inner(state, &id, "windows-1252").expect("reopens");
    let shown = read_buffer_content_inner(state, &id).expect("reads");
    let shown = String::from_utf8(shown).expect("text");

    let pack = pack(app.handle(), linked_from(state, "Plan.md"));

    assert!(
        pack.text.contains(shown.trim_end()),
        "the pack holds the file's text as another encoding reads it: {}",
        pack.text
    );
}
