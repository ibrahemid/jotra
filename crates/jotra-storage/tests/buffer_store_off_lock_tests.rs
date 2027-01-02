//! The halves of a read, a save and a reindex a caller runs without holding
//! the store (ADR-047), and the size check that keeps a reindex from reading a
//! file the index does not take.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use jotra_core::buffer::document::BufferDocument;
use jotra_core::buffer::manager::BufferManager;
use jotra_core::notes::links::{self, Resolution};
use jotra_core::text_encoding::TextEncoding;
use jotra_storage::buffer_store::{
    read_disk_state, read_doc_text, read_indexable_text, read_note_file, read_note_file_state,
    BufferStore, MovedFile,
};
use jotra_storage::database::connection::open_database;
use jotra_storage::database::migrations::run_migrations;
use jotra_storage::errors::StorageError;
use jotra_storage::notes_index::{self, IndexedNote, NotesIndexStore};
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    notes: PathBuf,
    index: Arc<NotesIndexStore>,
    store: BufferStore,
}

fn fixture() -> Fixture {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("jotra.db");
    let conn = open_database(&db_path).expect("open_database");
    run_migrations(&conn).expect("migrations");
    let notes = dir.path().join("Jotra");
    std::fs::create_dir_all(&notes).expect("notes dir");
    let notes = notes.canonicalize().expect("canonical notes");
    let index = Arc::new(NotesIndexStore::open(&db_path).expect("index"));
    let mut store = BufferStore::new(conn, dir.path().join("buffers"));
    store.set_notes_root(notes.clone());
    store.set_notes_index(Arc::clone(&index));
    Fixture {
        _dir: dir,
        notes,
        index,
        store,
    }
}

/// A row for `path`, recorded without indexing anything.
fn row(store: &BufferStore, path: &Path, size_bytes: u64, read_only: bool) -> BufferDocument {
    let doc = BufferManager::new()
        .open_external(path.to_string_lossy().into_owned())
        .expect("open");
    let doc = BufferDocument {
        size_bytes,
        read_only,
        ..doc
    };
    store.open_from_path_unindexed(&doc).expect("row");
    doc
}

fn indexed_paths(index: &NotesIndexStore) -> Vec<String> {
    index
        .snapshot()
        .expect("snapshot")
        .into_iter()
        .map(|(path, _, _)| path)
        .collect()
}

#[test]
fn a_row_over_the_normal_tier_is_no_reindex_target() {
    let f = fixture();
    let path = f.notes.join("big.log");
    std::fs::write(&path, "line\n").expect("write");
    let doc = row(
        &f.store,
        &path,
        jotra_core::file_ops::THRESHOLD_NORMAL_BYTES + 1,
        false,
    );
    assert!(f.store.reindex_target(&doc.id).expect("target").is_none());
}

#[test]
fn a_read_only_row_is_no_reindex_target() {
    let f = fixture();
    let path = f.notes.join("generated.md");
    std::fs::write(&path, "# Generated\n").expect("write");
    let doc = row(&f.store, &path, 10, true);
    assert!(f.store.reindex_target(&doc.id).expect("target").is_none());
}

#[test]
fn a_note_row_is_a_reindex_target_and_its_text_lands_in_the_index() {
    let f = fixture();
    let path = f.notes.join("Plan.md");
    std::fs::write(&path, "# Plan\n").expect("write");
    let doc = row(&f.store, &path, 7, false);

    let target = f
        .store
        .reindex_target(&doc.id)
        .expect("target")
        .expect("a note in the folder is indexed");
    assert_eq!(target.id, doc.id);
    let file = notes_index::note_to_index(&f.notes, &path).expect("a file in the folder");
    let text = read_indexable_text(&target, f.store.encoding_evidence(&doc.id));
    assert_eq!(text, "# Plan\n");
    f.store
        .reindex_with(&target, &file, &text)
        .expect("reindex");
    assert!(indexed_paths(&f.index).contains(&notes_index::index_key(&path)));
}

#[test]
fn a_note_another_program_converted_is_read_for_the_index_as_it_reads_now() {
    let f = fixture();
    let path = f.notes.join("Menu.md");
    let (legacy, converted) = (b"caf\xe9\n", "café\n");
    std::fs::write(&path, legacy).expect("write");
    let doc = BufferDocument {
        encoding: Some(TextEncoding::windows_1252()),
        ..row(&f.store, &path, legacy.len() as u64, false)
    };
    f.store.remember_encoding(
        &doc.id,
        jotra_core::hash::sha256_bytes(legacy),
        TextEncoding::windows_1252(),
    );
    let text = || read_indexable_text(&doc, f.store.encoding_evidence(&doc.id));
    assert_eq!(text(), converted);

    std::fs::write(&path, converted).expect("another program converts it");

    assert_eq!(text(), converted);
}

#[test]
fn a_file_outside_the_notes_folder_is_not_one_the_index_takes() {
    let f = fixture();
    let outside = f._dir.path().join("outside.md");
    std::fs::write(&outside, "# Elsewhere\n").expect("write");
    let doc = row(&f.store, &outside, 12, false);
    assert!(
        f.store.reindex_target(&doc.id).expect("target").is_some(),
        "the row alone does not say where the folder is"
    );
    assert_eq!(notes_index::note_to_index(&f.notes, &outside), None);
}

#[test]
fn a_file_looked_up_in_a_folder_the_notes_left_since_is_not_recorded() {
    let mut f = fixture();
    let path = f.notes.join("Plan.md");
    std::fs::write(&path, "# Plan\n").expect("write");
    let doc = row(&f.store, &path, 7, false);
    let file = notes_index::note_to_index(&f.notes, &path).expect("a file in the folder");

    f.store.set_notes_root(f._dir.path().join("Elsewhere"));
    f.store
        .reindex_with(&doc, &file, "# Plan\n")
        .expect("reindex");

    assert!(indexed_paths(&f.index).is_empty());
}

#[test]
fn a_move_is_recorded_from_what_was_looked_up_before_it() {
    let f = fixture();
    let (old, new) = (f.notes.join("Plan.md"), f.notes.join("Launch.md"));
    std::fs::write(&old, "# Plan\n").expect("write");
    let doc = row(&f.store, &old, 7, false);
    f.store.reindex_buffer(&doc.id).expect("reindex");
    assert_eq!(indexed_paths(&f.index), [notes_index::index_key(&old)]);

    std::fs::rename(&old, &new).expect("moved");
    let moved = MovedFile::between(&f.notes, Some(&old), &new);
    f.store
        .move_to_file(
            &doc.id,
            &new.to_string_lossy(),
            "Launch",
            &moved,
            "# Plan\n",
        )
        .expect("the row follows");

    assert_eq!(indexed_paths(&f.index), [notes_index::index_key(&new)]);
    let doc = f.store.get(&doc.id).expect("the row");
    assert_eq!(doc.source_path.as_deref(), new.to_str());
    assert_eq!(doc.title, "Launch");
}

#[test]
fn a_write_that_makes_its_file_leaves_one_that_is_there_alone() {
    let f = fixture();
    let path = f.notes.join("2026-08-28.md");
    let doc = row(&f.store, &path, 0, false);
    let planned = f
        .store
        .plan_source_write(&doc.id, "ours\n")
        .expect("planned")
        .into_new_file();
    std::fs::write(&path, "theirs\n").expect("another program makes it first");

    let refused = planned.land(None, None).expect_err("the name is taken");

    assert!(
        matches!(
            refused,
            StorageError::SourceChangedOnDisk {
                conflict_copy: None,
                ..
            }
        ),
        "{refused}"
    );
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "theirs\n");
    assert_eq!(
        std::fs::read_dir(&f.notes).expect("list").count(),
        1,
        "nothing is set beside it"
    );
    std::fs::remove_file(&path).expect("gone again");
    planned.land(None, None).expect("the name is free");
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "ours\n");
}

#[test]
fn recovered_text_nobody_waits_for_any_more_is_written_nowhere() {
    let f = fixture();
    let (moved_on, unmade) = (f.notes.join("Moved on.md"), f.notes.join("Unmade.md"));
    std::fs::write(&moved_on, "a newer version\n").expect("write");
    let planned = [&moved_on, &unmade].map(|path| {
        let doc = row(&f.store, path, 0, false);
        let planned = f.store.plan_recovered_write(&doc.id, "typed\n");
        planned.expect("planned")
    });

    for write in &planned {
        assert!(write.land_while(&|| false, None, None).is_err());
    }
    assert_eq!(std::fs::read_dir(&f.notes).expect("list").count(), 1);
    assert_eq!(
        std::fs::read_to_string(&moved_on).expect("read"),
        "a newer version\n"
    );

    for write in &planned {
        write.land_while(&|| true, None, None).expect("it lands");
    }
    assert_eq!(std::fs::read_to_string(&unmade).expect("read"), "typed\n");
    assert_eq!(
        std::fs::read_dir(&f.notes).expect("list").count(),
        3,
        "one file is made and one text goes beside the newer version"
    );
}

#[test]
fn the_names_the_rows_put_in_a_folder_are_found_with_no_file_at_them() {
    let f = fixture();
    row(&f.store, &f.notes.join("Plan.md"), 0, false);
    let closed = row(&f.store, &f.notes.join("Caf\u{e9}.md"), 0, false);
    f.store.close(&closed.id).expect("close");
    row(&f.store, &f.notes.join("Sub").join("Deeper.md"), 0, false);
    row(&f.store, &f._dir.path().join("Elsewhere.md"), 0, false);

    let mut names: Vec<String> = f
        .store
        .file_names_in(&f.notes)
        .expect("names")
        .into_iter()
        .collect();
    names.sort();

    assert_eq!(names, ["Caf\u{e9}.md", "Plan.md"]);
}

#[test]
fn a_planned_write_lands_without_the_store_and_settles_back_under_it() {
    let f = fixture();
    let path = f.notes.join("Note.md");
    std::fs::write(&path, "one\r\ntwo\r\n").expect("write");
    let doc = row(&f.store, &path, 10, false);
    let doc = BufferDocument {
        line_ending: jotra_core::notes::line_ending::LineEnding::CrLf,
        ..doc
    };
    f.store
        .set_line_ending(&doc.id, doc.line_ending)
        .expect("ending");
    let before = f.store.get(&doc.id).expect("row").updated_at;

    let planned = f
        .store
        .plan_source_write(&doc.id, "one\ntwo\nthree\n")
        .expect("plan");
    assert_eq!(planned.doc().id, doc.id);
    let outcome = planned.land(None, None).expect("land");
    assert_eq!(
        std::fs::read(&path).expect("read"),
        b"one\r\ntwo\r\nthree\r\n"
    );
    assert_eq!(
        Some(outcome.disk_state.hash),
        read_disk_state(&path)
            .expect("state")
            .map(|state| state.hash)
    );
    std::thread::sleep(Duration::from_millis(5));
    f.store
        .settle_source_write(&doc.id, &outcome)
        .expect("settle");
    assert!(f.store.get(&doc.id).expect("row").updated_at >= before);
}

#[test]
fn a_settled_write_records_the_size_it_wrote_on_the_row() {
    let f = fixture();
    let path = f.notes.join("Grown.md");
    std::fs::write(&path, "small\n").expect("write");
    let doc = row(&f.store, &path, 6, false);
    f.store
        .set_line_ending(&doc.id, jotra_core::notes::line_ending::LineEnding::CrLf)
        .expect("ending");

    let grown = "line\n".repeat(4096);
    let planned = f.store.plan_source_write(&doc.id, &grown).expect("plan");
    let outcome = planned.land(None, None).expect("land");
    f.store
        .settle_source_write(&doc.id, &outcome)
        .expect("settle");

    let on_disk = std::fs::metadata(&path).expect("metadata").len();
    assert_eq!(on_disk, 4096 * 6, "the file carries its CRLF endings");
    assert_eq!(f.store.get(&doc.id).expect("row").size_bytes, on_disk);
}

#[test]
fn a_save_through_the_store_records_the_size_it_wrote_on_the_row() {
    let f = fixture();
    let path = f.notes.join("Saved.md");
    std::fs::write(&path, "small\n").expect("write");
    let doc = row(&f.store, &path, 6, false);

    let state = f
        .store
        .save_to_source_without_index(&doc.id, "a longer body than before\n", None, None)
        .expect("save");
    assert_eq!(state.size, 26);
    assert_eq!(f.store.get(&doc.id).expect("row").size_bytes, 26);

    f.store
        .save_to_source(&doc.id, "short\n", Some(state), None)
        .expect("save");
    assert_eq!(f.store.get(&doc.id).expect("row").size_bytes, 6);
}

#[test]
fn a_planned_write_keeps_the_guard_against_a_change_jotra_never_read() {
    let f = fixture();
    let path = f.notes.join("Note.md");
    std::fs::write(&path, "first\n").expect("write");
    let doc = row(&f.store, &path, 6, false);
    let seen = read_disk_state(&path).expect("state").expect("file");
    std::fs::write(&path, "changed elsewhere\n").expect("write");

    let planned = f.store.plan_source_write(&doc.id, "mine\n").expect("plan");
    match planned.land(Some(seen), None) {
        Err(StorageError::SourceChangedOnDisk { .. }) => {}
        other => panic!("expected the guard to stop the write, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(&path).expect("read"),
        "changed elsewhere\n"
    );
}

#[test]
fn a_read_only_row_has_no_write_to_plan() {
    let f = fixture();
    let path = f.notes.join("Generated.md");
    std::fs::write(&path, "made by jotra\n").expect("write");
    let doc = row(&f.store, &path, 13, true);
    assert!(matches!(
        f.store.plan_source_write(&doc.id, "edit"),
        Err(StorageError::Consistency { .. })
    ));
}

#[test]
fn a_write_planned_in_another_encoding_lands_in_it_and_leaves_the_row_alone() {
    let f = fixture();
    let path = f.notes.join("Menu.csv");
    std::fs::write(&path, b"Caf\xe9\n").expect("write");
    let doc = row(&f.store, &path, 5, false);
    let windows_1252 = TextEncoding::from_label("windows-1252").expect("an encoding");
    f.store
        .set_encoding(&doc.id, Some(windows_1252))
        .expect("encoding");
    assert!(matches!(
        f.store.plan_source_write(&doc.id, "Café 😀\n"),
        Err(StorageError::EncodingLossy { .. })
    ));

    let planned = f
        .store
        .plan_source_write_in(&doc.id, "Café 😀\n", TextEncoding::utf8())
        .expect("plan");
    planned.land(None, None).expect("land");

    assert_eq!(std::fs::read(&path).expect("read"), "Café 😀\n".as_bytes());
    assert_eq!(
        f.store.get(&doc.id).expect("row").encoding,
        Some(windows_1252),
        "the caller records the encoding once the write has landed"
    );
}

#[test]
fn reading_a_row_in_hand_reads_what_the_store_reads() {
    let f = fixture();
    let path = f.notes.join("Note.md");
    std::fs::write(&path, "text\n").expect("write");
    let doc = row(&f.store, &path, 5, false);
    let in_hand = read_doc_text(&doc).expect("read");
    assert_eq!(in_hand, f.store.read_text(&doc.id).expect("read"));
    assert_eq!(in_hand.text, "text\n");
    assert_eq!(in_hand.bytes(), Some(&b"text\n"[..]));
}

#[test]
fn one_read_of_a_note_file_answers_its_state_and_its_bytes() {
    let f = fixture();
    let path = f.notes.join("Note.md");
    std::fs::write(&path, "a\r\nb\r\n").expect("write");
    let encoding = TextEncoding::utf8();
    let (state, bytes) = read_note_file(&path, |_| encoding)
        .expect("read")
        .expect("file");
    assert_eq!(bytes, b"a\r\nb\r\n");
    let alone = read_note_file_state(&path, encoding)
        .expect("state")
        .expect("file");
    assert_eq!(state.disk.hash, alone.disk.hash);
    assert_eq!(state.comparison_hash, alone.comparison_hash);
    assert_eq!(
        Some(state.disk.hash),
        read_disk_state(&path).expect("disk").map(|disk| disk.hash)
    );
    assert!(read_note_file(&f.notes.join("missing.md"), |_| encoding)
        .expect("read")
        .is_none());
    assert!(read_disk_state(&f.notes.join("missing.md"))
        .expect("read")
        .is_none());
}

#[test]
fn the_disk_state_and_its_bytes_come_from_one_read() {
    let f = fixture();
    let path = f.notes.join("Note.md");
    std::fs::write(&path, b"caf\xe9\r\n").expect("write");
    let (disk, bytes) = jotra_storage::buffer_store::read_disk_state_and_bytes(&path)
        .expect("read")
        .expect("file");
    assert_eq!(bytes, b"caf\xe9\r\n");
    assert_eq!(disk.hash, jotra_core::hash::sha256_bytes(&bytes));
    assert_eq!(disk.size, bytes.len() as u64);
    assert_eq!(
        Some(disk),
        read_disk_state(&path).expect("disk"),
        "the pair describes the file as the guard reads it"
    );
    assert!(
        jotra_storage::buffer_store::read_disk_state_and_bytes(&f.notes.join("missing.md"))
            .expect("read")
            .is_none()
    );
}

#[test]
fn links_resolved_together_answer_as_each_one_alone() {
    let f = fixture();
    std::fs::create_dir_all(f.notes.join("a")).expect("folder");
    std::fs::create_dir_all(f.notes.join("b")).expect("folder");
    for rel in ["Note.md", "a/Twin.md", "b/Twin.md", "From.md"] {
        std::fs::write(f.notes.join(rel), "# x\n").expect("write");
    }
    f.index
        .reconcile(&f.notes, &|| false, &|_| false)
        .expect("reconcile");
    let from = notes_index::index_key(&f.notes.join("From.md"));
    let inners = ["Note", "Twin", "Nowhere", "a/Twin|alias", "Note#Heading"];
    let targets: Vec<_> = inners
        .iter()
        .map(|inner| links::parse_wikilink(inner))
        .collect();
    let together = f.index.resolve_links(&from, &targets).expect("batch");
    let alone: Vec<Resolution> = inners
        .iter()
        .map(|inner| f.index.resolve_link(&from, inner).expect("one"))
        .collect();
    assert_eq!(together, alone);
    assert!(matches!(together[0], Resolution::Resolved(_)));
    assert!(matches!(together[2], Resolution::Missing));
}

#[test]
fn a_write_to_the_index_waits_for_a_held_writer() {
    let f = fixture();
    let path = f.notes.join("Note.md");
    std::fs::write(&path, "# Note\n").expect("write");
    let note = IndexedNote::from_file(&path).expect("note");
    let index = Arc::clone(&f.index);
    let released = Arc::new(AtomicBool::new(false));
    let (started, start) = mpsc::channel();
    let writer = {
        let released = Arc::clone(&released);
        std::thread::spawn(move || {
            start.recv().expect("start");
            index.upsert(&note, "# Note\n").expect("upsert");
            released.load(Ordering::SeqCst)
        })
    };
    let answer = f.index.holding_writes(|| {
        started.send(()).expect("send");
        std::thread::sleep(Duration::from_millis(100));
        released.store(true, Ordering::SeqCst);
        7
    });
    assert_eq!(answer, 7);
    assert!(
        writer.join().expect("writer"),
        "the write landed while the writer was held"
    );
}
