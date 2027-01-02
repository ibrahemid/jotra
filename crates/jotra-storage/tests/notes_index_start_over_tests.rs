//! The index once Jotra stops using a folder: nothing of that folder is found
//! any more, and the walk of the next one fills the same tables again.

use std::path::{Path, PathBuf};

use jotra_core::search::{search_terms, to_prefix_match};
use jotra_storage::database::connection::open_database;
use jotra_storage::database::migrations::run_migrations;
use jotra_storage::notes_index::{index_key, NotesIndexStore};
use tempfile::TempDir;

struct Fixture {
    dir: TempDir,
    index: NotesIndexStore,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().expect("temp dir");
        let db = dir.path().join("jotra.db");
        run_migrations(&open_database(&db).expect("open")).expect("migrations");
        let index = NotesIndexStore::open(&db).expect("index");
        Self { dir, index }
    }

    /// A folder whose files carry one of everything the index keeps.
    fn folder(&self, name: &str) -> PathBuf {
        let folder = self.dir.path().join(name);
        std::fs::create_dir_all(&folder).expect("folder");
        for (file, text) in [
            (
                "Plan.md",
                "---\nstatus: open\n---\n# Kestrel\n\n#birds and [[خطة]]\n",
            ),
            ("خطة.md", "# عنوان\n\nنص قصير\n"),
        ] {
            std::fs::write(folder.join(file), text).expect("write");
        }
        folder
    }

    fn walk(&self, folder: &Path) {
        self.index
            .reconcile(folder, &|| false, &|_| false)
            .expect("walk");
    }

    fn found(&self, text: &str) -> usize {
        let query = to_prefix_match(text).expect("query");
        self.index
            .search_hits(&query, &search_terms(text), 10)
            .expect("search")
            .len()
    }

    /// Every row the index keeps, counted table by table.
    fn rows(&self) -> Vec<(String, i64)> {
        let conn = open_database(&self.dir.path().join("jotra.db")).expect("open");
        [
            "files",
            "links",
            "properties",
            "tags",
            "headings",
            "files_fts",
            "files_folded",
            "files_short",
        ]
        .into_iter()
        .map(|table| {
            let rows = conn
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count");
            (table.to_string(), rows)
        })
        .collect()
    }

    fn schema(&self) -> Vec<(String, Option<String>)> {
        let conn = open_database(&self.dir.path().join("jotra.db")).expect("open");
        let mut statement = conn
            .prepare("SELECT name, sql FROM sqlite_master ORDER BY name")
            .expect("prepare");
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    }
}

#[test]
fn nothing_of_the_folder_is_found_any_more() {
    let fixture = Fixture::new();
    let folder = fixture.folder("Left");
    fixture.walk(&folder);
    assert!(
        fixture.rows().iter().all(|(_, rows)| *rows > 0),
        "every table holds something first: {:?}",
        fixture.rows()
    );
    assert_eq!(fixture.found("kestrel"), 1);

    fixture.index.start_over().expect("start over");

    assert!(
        fixture.rows().iter().all(|(_, rows)| *rows == 0),
        "{:?}",
        fixture.rows()
    );
    assert_eq!(fixture.found("kestrel"), 0);
    assert!(fixture.index.note_paths().expect("paths").is_empty());
    assert!(fixture
        .index
        .search_names("plan", &folder, 10)
        .expect("names")
        .is_empty());
    assert!(fixture.index.all_tags().expect("tags").is_empty());
    assert!(fixture
        .index
        .graph(&folder)
        .expect("graph")
        .nodes
        .is_empty());
    assert!(fixture
        .index
        .candidate_paths("Plan")
        .expect("candidates")
        .is_empty());
}

#[test]
fn the_tables_are_the_ones_a_new_database_has() {
    let fixture = Fixture::new();
    let made = fixture.schema();
    fixture.walk(&fixture.folder("Left"));

    fixture.index.start_over().expect("start over");

    assert_eq!(fixture.schema(), made);
}

#[test]
fn the_walk_of_the_next_folder_fills_it_again() {
    let fixture = Fixture::new();
    fixture.walk(&fixture.folder("Left"));
    fixture.index.start_over().expect("start over");

    let next = fixture.folder("Vault");
    fixture.walk(&next);

    let mut paths = fixture.index.note_paths().expect("paths");
    paths.sort();
    let mut expected = vec![
        index_key(&next.join("Plan.md")),
        index_key(&next.join("خطة.md")),
    ];
    expected.sort();
    assert_eq!(paths, expected);
    assert_eq!(fixture.found("kestrel"), 1);
    assert_eq!(fixture.found("قصير"), 1);
    assert_eq!(
        fixture
            .index
            .links_to(&index_key(&next.join("خطة.md")))
            .expect("links")
            .len(),
        1
    );
    assert!(
        fixture.rows().iter().all(|(_, rows)| *rows > 0),
        "{:?}",
        fixture.rows()
    );
}

#[test]
fn a_walk_writes_nothing_it_read_before_the_index_started_over() {
    let fixture = Fixture::new();
    let folder = fixture.folder("Left");
    let left = std::cell::Cell::new(false);

    // The index starts over after the walk looked at a file and before it
    // writes what it read there, and the walk is told so at its next file.
    fixture
        .index
        .reconcile(&folder, &|| left.get(), &|_| {
            fixture.index.start_over().expect("start over");
            left.set(true);
            false
        })
        .expect("walk");

    assert!(fixture.index.snapshot().expect("snapshot").is_empty());
}

#[test]
fn starting_over_waits_for_another_writer_rather_than_fails() {
    let fixture = Fixture::new();
    fixture.walk(&fixture.folder("Left"));
    let other = open_database(&fixture.dir.path().join("jotra.db")).expect("open");
    other.execute_batch("BEGIN IMMEDIATE;").expect("begin");
    let writing = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        other.execute_batch("COMMIT").expect("commit");
    });

    let started = fixture.index.start_over();

    writing.join().expect("the other writer");
    started.expect("start over");
    assert!(fixture.index.snapshot().expect("snapshot").is_empty());
}
