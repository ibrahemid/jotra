//! A database SQLite can no longer read is moved out of the way, and what only
//! it held is read out of it first.

use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeZone, Utc};
use jotra_core::buffer::manager::BufferManager;
use jotra_storage::buffer_store::BufferStore;
use jotra_storage::database::connection::open_database;
use jotra_storage::database::damaged::{is_damaged, open_or_replace, set_aside};
use jotra_storage::database::migrations::{
    applied_schema_version, binary_schema_version, run_migrations,
};
use jotra_storage::errors::StorageError;
use rusqlite::Connection;
use tempfile::TempDir;

const TEXTS: [&str; 3] = [
    "typed in the first",
    "typed in the second",
    "the last words",
];

/// A page of the size SQLite uses when it is not told otherwise.
const PAGE: u64 = 4096;

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 2, 10, 0, 0).unwrap()
}

/// The app's database in `dir` holding unsaved text, closed, with no log of
/// its own left.
fn database_with_unsaved_text(dir: &TempDir) -> PathBuf {
    let path = dir.path().join("jotra.db");
    let store = open_store(&path);
    for (n, text) in TEXTS.iter().enumerate() {
        keep(&store, &format!("note-{n}"), text);
    }
    // Something behind the journal, for a cut to fall into.
    for n in 0..400 {
        insert(&store, &format!("closed-{n}"));
    }
    drop(store);
    let conn = Connection::open(&path).expect("open");
    conn.pragma_update(None, "wal_checkpoint", "truncate").ok();
    drop(conn);
    path
}

fn open_store(path: &Path) -> BufferStore {
    let conn = open_database(path).expect("open");
    run_migrations(&conn).expect("migrations");
    BufferStore::new(conn, path.parent().unwrap().join("buffers"))
}

fn insert(store: &BufferStore, id: &str) {
    let mut doc = BufferManager::new()
        .create_buffer(Some(id.to_string()))
        .expect("create");
    doc.id = id.to_string();
    doc.source_path = Some(format!("/notes/{id}.md"));
    store.insert(&doc).expect("insert");
}

fn keep(store: &BufferStore, id: &str, text: &str) {
    if store.find(id).expect("look").is_none() {
        insert(store, id);
    }
    store
        .record_unsaved_text(id, text, now())
        .expect("keep the text");
}

fn texts_in(conn: &Connection) -> Vec<(String, Option<String>, String, i64)> {
    conn.prepare("SELECT buffer_id, path, text, in_tab FROM unsaved_text ORDER BY buffer_id")
        .expect("prepare")
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

fn all_texts() -> Vec<(String, Option<String>, String, i64)> {
    let of = |(n, text): (usize, &&str)| {
        let path = format!("/notes/note-{n}.md");
        (format!("note-{n}"), Some(path), text.to_string(), 0)
    };
    TEXTS.iter().enumerate().map(of).collect()
}

fn overwrite_start(path: &Path, bytes: &[u8]) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open");
    file.write_all(bytes).expect("overwrite");
}

fn cut_to(path: &Path, len: u64) {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open");
    file.set_len(len).expect("cut");
}

#[test]
fn a_damaged_database_is_set_aside_and_a_new_one_opened() {
    type Damage = fn(&Path);
    let damages: [(&str, Damage); 4] = [
        ("no database at all", |path| {
            let noise: Vec<u8> = (0..20_000u32).map(|n| (n * 31 % 251) as u8).collect();
            std::fs::write(path, noise).expect("write");
        }),
        ("its first page zeroed", |path| {
            overwrite_start(path, &[0; PAGE as usize])
        }),
        ("cut in half", |path| {
            cut_to(path, std::fs::metadata(path).unwrap().len() / 2)
        }),
        ("short of its last page", |path| {
            cut_to(path, std::fs::metadata(path).unwrap().len() - PAGE)
        }),
    ];
    for (damage, apply) in damages {
        let dir = TempDir::new().unwrap();
        let path = database_with_unsaved_text(&dir);
        apply(&path);
        let damaged = std::fs::read(&path).expect("read");

        let opened = open_or_replace(&path, now()).unwrap_or_else(|e| panic!("{damage}: {e}"));

        assert_eq!(
            applied_schema_version(&opened.conn).expect("version"),
            binary_schema_version(),
            "{damage}"
        );
        let aside = opened.set_aside.unwrap_or_else(|| panic!("{damage}"));
        let name = aside.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("jotra (damaged 2027-01-0") && name.ends_with(").db"),
            "{damage}: {name}"
        );
        assert_eq!(aside.parent(), path.parent(), "{damage}");
        assert!(
            std::fs::read(&aside).expect("read") == damaged,
            "{damage}: the damaged file was written to"
        );
    }
}

/// The unsaved text is the one thing in the database no file holds.
#[test]
fn the_unsaved_text_of_a_damaged_database_goes_to_the_new_one() {
    let dir = TempDir::new().unwrap();
    let path = database_with_unsaved_text(&dir);
    cut_to(&path, std::fs::metadata(&path).unwrap().len() - PAGE);

    let opened = open_or_replace(&path, now()).expect("open");

    assert!(opened.set_aside.is_some());
    assert_eq!(
        texts_in(&opened.conn),
        all_texts(),
        "every text, with the file it belongs to, for the launch to put on disk"
    );
}

/// A text on a damaged page costs itself alone: the ones on either side of it
/// are read.
#[test]
fn an_unsaved_text_that_cannot_be_read_costs_no_other() {
    let dir = TempDir::new().unwrap();
    let path = database_with_unsaved_text(&dir);
    let store = open_store(&path);
    keep(&store, "note-1", &"x".repeat(100_000));
    drop(store);
    let mut bytes = std::fs::read(&path).expect("read");
    let long = bytes
        .as_chunks::<{ PAGE as usize }>()
        .0
        .iter()
        .position(|page| page[4..].iter().all(|byte| *byte == b'x'))
        .expect("a page of the long text");
    let start = long * PAGE as usize;
    bytes[start..start + 4].fill(0xff);
    std::fs::write(&path, bytes).expect("break its chain");

    let opened = open_or_replace(&path, now()).expect("open");

    assert!(opened.set_aside.is_some());
    let mut others = all_texts();
    others.remove(1);
    assert_eq!(texts_in(&opened.conn), others);
}

/// What was written last is in the log beside the database, and a log left
/// behind would be read into the new one.
#[test]
fn the_log_of_a_damaged_database_goes_with_it() {
    let dir = TempDir::new().unwrap();
    let path = database_with_unsaved_text(&dir);
    let store = open_store(&path);
    keep(&store, "note-9", "typed a moment ago");
    let log = dir.path().join("jotra.db-wal");
    let (main, written) = (std::fs::read(&path).unwrap(), std::fs::read(&log).unwrap());
    drop(store);
    std::fs::write(&path, main).expect("as the process left it");
    std::fs::write(&log, &written).expect("as the process left it");
    cut_to(&path, std::fs::metadata(&path).unwrap().len() / 2);

    let opened = open_or_replace(&path, now()).expect("open");

    let aside = opened.set_aside.expect("set aside");
    let mut log_aside = aside.into_os_string();
    log_aside.push("-wal");
    assert!(Path::new(&log_aside).exists(), "{log_aside:?}");
    let found = texts_in(&opened.conn);
    assert!(
        found
            .iter()
            .any(|(_, _, text, _)| text == "typed a moment ago"),
        "{found:?}"
    );
    assert_eq!(
        applied_schema_version(&opened.conn).expect("version"),
        binary_schema_version()
    );
}

/// A schema change that stops over a damaged page says so in words alone.
#[test]
fn a_database_a_schema_change_finds_damaged_is_set_aside() {
    let dir = TempDir::new().unwrap();
    let path = database_with_unsaved_text(&dir);
    let conn = Connection::open(&path).expect("open");
    let rows: i64 = conn
        .query_row(
            "SELECT rootpage FROM sqlite_master WHERE name = 'buffers'",
            [],
            |row| row.get(0),
        )
        .expect("the page the rows begin on");
    conn.execute("DELETE FROM schema_version WHERE version = 44", [])
        .expect("as a build before 044 left it");
    drop(conn);
    let mut bytes = std::fs::read(&path).expect("read");
    let page = (rows as usize - 1) * PAGE as usize;
    bytes[page..page + PAGE as usize].fill(0xff);
    std::fs::write(&path, bytes).expect("damage the page");

    let opened = open_or_replace(&path, now()).expect("open");

    assert!(opened.set_aside.is_some());
    assert_eq!(texts_in(&opened.conn), all_texts());
}

#[test]
fn a_database_that_can_be_read_is_left_as_it_is() {
    let dir = TempDir::new().unwrap();
    let path = database_with_unsaved_text(&dir);

    let opened = open_or_replace(&path, now()).expect("open");

    assert_eq!(opened.set_aside, None);
    assert_eq!(texts_in(&opened.conn).len(), TEXTS.len());
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .expect("list")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names.iter().all(|name| !name.contains("damaged")),
        "{names:?}"
    );
}

/// A database a newer build wrote is not a damaged one.
#[test]
fn a_database_from_a_newer_build_stays_where_it_is() {
    let dir = TempDir::new().unwrap();
    let path = database_with_unsaved_text(&dir);
    let conn = open_database(&path).expect("open");
    conn.execute(
        "INSERT INTO schema_version (version, applied_at) VALUES (?1, datetime('now'))",
        [binary_schema_version() + 1],
    )
    .expect("stamp");
    drop(conn);

    let refused = open_or_replace(&path, now()).err().expect("refused");

    assert!(
        matches!(refused, StorageError::SchemaTooNew { .. }),
        "{refused}"
    );
    assert!(!is_damaged(&refused));
    assert!(path.exists());
}

/// Two damaged databases in one second keep a name each.
#[test]
fn a_damaged_database_takes_a_free_name() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("history.db");
    let mut names = Vec::new();
    for text in ["the first", "the second", "the third"] {
        std::fs::write(&path, text).expect("write");
        let aside = set_aside(&path, now()).expect("set aside");
        assert_eq!(std::fs::read_to_string(&aside).expect("read"), text);
        assert!(!path.exists());
        names.push(aside);
    }
    names.dedup();
    assert_eq!(names.len(), 3, "{names:?}");
}
