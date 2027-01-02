use std::path::Path;

use jotra_core::search::plan_search;
use jotra_storage::database::connection::open_database;
use jotra_storage::database::migrations::run_migrations;
use jotra_storage::notes_index::{self, NotesIndex};
use jotra_storage::pane_layout::{PaneId, PaneLayoutStore, StoredPanes, TabsInFront};
use tempfile::TempDir;

/// The store an app on the data folder `dir` opens.
fn store_in(dir: &Path) -> PaneLayoutStore {
    let db_path = dir.join("jotra.db");
    let conn = open_database(&db_path).expect("failed to open database");
    run_migrations(&conn).expect("migrations failed");
    PaneLayoutStore::new(open_database(&db_path).expect("second connection"))
}

fn split() -> StoredPanes {
    StoredPanes {
        v: 1,
        ratio: 0.25,
        focused: PaneId::Right,
        right: vec!["c".to_string()],
        both: vec!["b".to_string()],
        active: TabsInFront {
            left: Some("a".to_string()),
            right: Some("c".to_string()),
        },
    }
}

fn one_pane() -> StoredPanes {
    StoredPanes {
        v: 1,
        ratio: 0.5,
        focused: PaneId::Left,
        right: Vec::new(),
        both: Vec::new(),
        active: TabsInFront::default(),
    }
}

#[test]
fn a_fresh_database_keeps_no_layout() {
    let dir = TempDir::new().unwrap();
    assert_eq!(store_in(dir.path()).get().unwrap(), None);
}

#[test]
fn a_layout_comes_back_after_the_database_is_opened_again() {
    let dir = TempDir::new().unwrap();
    store_in(dir.path()).set(&split()).unwrap();
    assert_eq!(store_in(dir.path()).get().unwrap(), Some(split()));
}

#[test]
fn a_later_layout_takes_the_place_of_the_one_before() {
    let dir = TempDir::new().unwrap();
    let store = store_in(dir.path());
    store.set(&split()).unwrap();
    store.set(&one_pane()).unwrap();

    assert_eq!(store.get().unwrap(), Some(one_pane()));
    let rows: i64 = open_database(&dir.path().join("jotra.db"))
        .unwrap()
        .query_row("SELECT count(*) FROM pane_layout", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1);
}

#[test]
fn each_data_folder_keeps_a_layout_of_its_own() {
    let (daily, other) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    store_in(daily.path()).set(&split()).unwrap();
    let elsewhere = store_in(other.path());
    assert_eq!(elsewhere.get().unwrap(), None);

    elsewhere.set(&one_pane()).unwrap();
    assert_eq!(store_in(daily.path()).get().unwrap(), Some(split()));
}

#[test]
fn a_row_that_is_no_layout_counts_as_none_until_the_next_one() {
    let dir = TempDir::new().unwrap();
    let store = store_in(dir.path());
    let side = open_database(&dir.path().join("jotra.db")).unwrap();
    for bad in ["", "{", "null", r#"{"v":1,"ratio":"wide"}"#] {
        side.execute(
            "INSERT OR REPLACE INTO pane_layout (id, layout) VALUES (1, ?1)",
            [bad],
        )
        .unwrap();
        assert_eq!(store.get().unwrap(), None, "{bad}");
    }

    store.set(&split()).unwrap();
    assert_eq!(store.get().unwrap(), Some(split()));
}

/// The window reads and writes these names (`StoredPanes` in
/// `src/lib/pane-layout.ts`).
#[test]
fn the_row_is_the_json_the_window_reads() {
    let dir = TempDir::new().unwrap();
    store_in(dir.path()).set(&split()).unwrap();
    let kept: String = open_database(&dir.path().join("jotra.db"))
        .unwrap()
        .query_row("SELECT layout FROM pane_layout", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        kept,
        r#"{"v":1,"ratio":0.25,"focused":"right","right":["c"],"both":["b"],"active":{"left":"a","right":"c"}}"#
    );
}

/// What a release before migration 054 leaves behind opens with the search and
/// the tabs it had.
#[test]
fn a_database_from_before_the_table_gains_it_and_keeps_the_rest() {
    let dir = TempDir::new().unwrap();
    let notes = dir.path().join("notes");
    std::fs::create_dir(&notes).unwrap();
    std::fs::write(notes.join("diary.md"), "我喜欢写作\n").unwrap();
    let conn = open_database(&dir.path().join("jotra.db")).unwrap();
    run_migrations(&conn).unwrap();
    notes_index::reconcile(&conn, &notes, &|| false, &|_| false).unwrap();
    conn.execute_batch(
        "INSERT INTO buffers
            (id, title, filename, status, cursor_pos, scroll_pos, tab_order,
             created_at, updated_at, read_only, size_bytes)
         VALUES ('diary', 'diary', 'diary.md', 'active', 0, 0, 0,
                 '2026-12-08T00:00:00Z', '2026-12-08T00:00:00Z', 0, 0);
         DROP TABLE pane_layout;
         DELETE FROM schema_version WHERE version = 54;",
    )
    .unwrap();

    let store = store_in(dir.path());
    store.set(&split()).unwrap();

    assert_eq!(store.get().unwrap(), Some(split()));
    for typed in ["写作", "写"] {
        let query = plan_search(typed).unwrap();
        assert_eq!(NotesIndex::new(&conn).search_count(&query).unwrap(), 1);
    }
    let tabs: i64 = conn
        .query_row(
            "SELECT count(*) FROM buffers WHERE status = 'active'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tabs, 1);
}
