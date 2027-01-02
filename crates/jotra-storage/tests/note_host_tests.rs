//! The capability check, and what every method answers once it passes.
//!
//! The check is the first line of each method, so the refusal tests here are
//! about what did *not* happen: a refused write leaves the file's bytes and its
//! modification time alone and writes no conflict copy, a refused read of a
//! path outside the folder says the caller may not read rather than where the
//! path went, and a refused index read on a host with no index says the same
//! rather than that the index is missing. Each of those three would be a
//! different answer if the check ran second.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use jotra_core::config::FileExtension;
use jotra_core::notes::containment::resolve_for_containment;
use jotra_core::notes::host::{
    Capability, HostError, LastKnown, NoteHost, NoteSummary, PermissionSet, MAX_NOTE_BYTES,
};
use jotra_core::notes::WriteOrigin;
use jotra_core::text_encoding::TextEncoding;
use jotra_storage::buffer_store::OpenFileEncodings;
use jotra_storage::database::connection::open_database;
use jotra_storage::database::migrations::run_migrations;
use jotra_storage::note_host::NoteHostImpl;
use jotra_storage::notes_index;
use jotra_storage::paths::relative_slug;
use tempfile::TempDir;

/// A notes folder and the path an index would live at.
struct Fixture {
    _dir: TempDir,
    notes: PathBuf,
    db: PathBuf,
}

fn fixture() -> Fixture {
    let dir = TempDir::new().expect("temp dir");
    let notes = dir.path().join("notes");
    std::fs::create_dir_all(&notes).expect("notes folder");
    Fixture {
        db: dir.path().join("jotra.db"),
        notes,
        _dir: dir,
    }
}

fn write_note(fixture: &Fixture, name: &str, body: &str) -> PathBuf {
    let file = fixture.notes.join(name);
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).expect("note folder");
    }
    std::fs::write(&file, body).expect("seed a note");
    file
}

/// Walks the folder into a fresh index, so the index-backed methods have rows.
fn build_index(fixture: &Fixture) {
    let conn = open_database(&fixture.db).expect("open the database");
    run_migrations(&conn).expect("migrations");
    notes_index::reconcile(&conn, &fixture.notes, &|| false, &|_| false).expect("walk the folder");
}

fn held(capabilities: &[Capability]) -> PermissionSet {
    capabilities.iter().copied().collect()
}

/// A host over the folder alone, holding `capabilities`.
fn host(fixture: &Fixture, capabilities: &[Capability]) -> NoteHostImpl<'static> {
    NoteHostImpl::open(&fixture.notes, None, held(capabilities), FileExtension::Md)
        .expect("open the host")
}

/// A host over the folder and the index it was walked into.
fn indexed_host(fixture: &Fixture, capabilities: &[Capability]) -> NoteHostImpl<'static> {
    NoteHostImpl::open(
        &fixture.notes,
        Some(&fixture.db),
        held(capabilities),
        FileExtension::Md,
    )
    .expect("open the host")
}

fn origin() -> WriteOrigin {
    WriteOrigin::Mcp {
        client: "a program".to_string(),
    }
}

fn refused(error: HostError, capability: Capability) {
    assert_eq!(error, HostError::NotPermitted { capability });
}

fn modified(file: &Path) -> Option<SystemTime> {
    std::fs::metadata(file).expect("metadata").modified().ok()
}

/// Every entry under the notes folder, at any depth, sorted.
fn folder_contents(notes: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut queue = vec![notes.to_path_buf()];
    while let Some(dir) = queue.pop() {
        for entry in std::fs::read_dir(&dir).expect("read the notes folder") {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                queue.push(path);
                continue;
            }
            found.push(
                path.file_name()
                    .expect("a name")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    found.sort();
    found
}

#[test]
fn a_host_holding_nothing_refuses_every_method() {
    let fixture = fixture();
    write_note(&fixture, "Launch.md", "before\n");
    build_index(&fixture);
    let host = indexed_host(&fixture, &[]);

    refused(
        host.list_notes(None, None, 10).expect_err("list"),
        Capability::ListNotes,
    );
    refused(
        host.read_note("Launch.md").expect_err("read"),
        Capability::ReadNote,
    );
    refused(
        host.note_summary("Launch.md").expect_err("summary"),
        Capability::ReadNote,
    );
    refused(
        host.search_notes("before", 0, 10).expect_err("search"),
        Capability::SearchNotes,
    );
    refused(
        host.note_links("Launch.md").expect_err("links"),
        Capability::ReadIndex,
    );
    refused(
        host.note_backlinks("Launch.md").expect_err("backlinks"),
        Capability::ReadIndex,
    );
    refused(
        host.note_facts("Launch.md").expect_err("facts"),
        Capability::ReadIndex,
    );
    refused(host.folder_tags().expect_err("tags"), Capability::ReadIndex);
    refused(
        host.write_note("Launch.md", "after\n", LastKnown::Overwrite, origin())
            .expect_err("write"),
        Capability::WriteNote,
    );
    refused(
        host.replace_note("Launch.md", "after\n", LastKnown::Overwrite, origin())
            .expect_err("replace"),
        Capability::WriteNote,
    );
    refused(
        host.append_note("Launch.md", "more\n", origin())
            .expect_err("append"),
        Capability::WriteNote,
    );
    refused(
        host.create_note("Ship it", "text\n", origin())
            .expect_err("create"),
        Capability::CreateNote,
    );
    refused(
        host.rename_note("Launch.md", "Landed", origin())
            .expect_err("rename"),
        Capability::RenameNote,
    );
}

#[test]
fn a_refused_write_leaves_the_file_as_it_was_and_writes_nothing_beside_it() {
    let fixture = fixture();
    let note = write_note(&fixture, "Launch.md", "before\n");
    let before = modified(&note);
    let host = host(&fixture, &[Capability::ReadNote]);

    refused(
        host.write_note("Launch.md", "after\n", LastKnown::Overwrite, origin())
            .expect_err("a read-only set has no write path"),
        Capability::WriteNote,
    );

    assert_eq!(
        std::fs::read_to_string(&note).expect("read back"),
        "before\n"
    );
    assert_eq!(modified(&note), before, "the file was not touched");
    assert_eq!(
        folder_contents(&fixture.notes),
        vec!["Launch.md".to_string()],
        "a refusal writes no conflict copy: there was no write to refuse"
    );
}

#[test]
fn a_refused_read_answers_before_it_resolves_the_path() {
    let fixture = fixture();
    let outside = fixture.notes.parent().expect("a parent").join("outside.md");
    std::fs::write(&outside, "not a note of this folder\n").expect("seed");
    let host = host(&fixture, &[Capability::ListNotes]);

    refused(
        host.read_note(&outside.to_string_lossy())
            .expect_err("a path out of the folder"),
        Capability::ReadNote,
    );
    refused(
        host.read_note("Missing.md")
            .expect_err("a path with no file"),
        Capability::ReadNote,
    );
}

#[test]
fn a_refused_index_read_answers_before_it_asks_for_the_index() {
    let fixture = fixture();
    write_note(&fixture, "Launch.md", "before\n");
    let host = host(&fixture, &[Capability::ReadNote]);

    assert!(!host.has_index(), "the fixture opened no index");
    refused(
        host.note_links("Launch.md").expect_err("links"),
        Capability::ReadIndex,
    );
    refused(host.folder_tags().expect_err("tags"), Capability::ReadIndex);
    refused(
        host.search_notes("before", 0, 10).expect_err("search"),
        Capability::SearchNotes,
    );
}

#[test]
fn an_index_read_held_but_absent_says_the_index_is_not_there() {
    let fixture = fixture();
    write_note(&fixture, "Launch.md", "before\n");
    let host = host(&fixture, &[Capability::ReadIndex]);

    assert_eq!(
        host.note_links("Launch.md").expect_err("no index"),
        HostError::IndexUnavailable
    );
}

#[test]
fn an_index_missing_a_migration_below_its_highest_is_not_read() {
    let fixture = fixture();
    write_note(&fixture, "Launch.md", "see [[Plan]]\n");
    build_index(&fixture);
    let conn = open_database(&fixture.db).expect("open the database");
    let skipped: i32 = conn
        .query_row(
            "SELECT version FROM schema_version ORDER BY version DESC LIMIT 1 OFFSET 1",
            [],
            |row| row.get(0),
        )
        .expect("a version below the highest");
    conn.execute("DELETE FROM schema_version WHERE version = ?1", [skipped])
        .expect("forget one migration");
    drop(conn);

    let host = indexed_host(&fixture, &[Capability::ReadIndex]);

    assert!(!host.has_index());
    assert_eq!(
        host.note_links("Launch.md").expect_err("no current index"),
        HostError::IndexUnavailable
    );
}

#[test]
fn list_notes_answers_in_path_order_and_stops_at_the_limit() {
    let fixture = fixture();
    write_note(&fixture, "Beta.md", "b\n");
    write_note(&fixture, "Alpha.md", "a\n");
    write_note(&fixture, "Projects/Jotra.md", "w\n");
    write_note(&fixture, "Notes.txt", "a plain text note\n");
    write_note(&fixture, "diagram.png", "not a note\n");
    let host = host(&fixture, &[Capability::ListNotes]);

    let listed = host.list_notes(None, None, 10).expect("list");
    let names: Vec<&str> = listed.iter().map(|note| note.name.as_str()).collect();
    assert_eq!(names, ["Alpha", "Beta", "Notes.txt", "Jotra"]);
    assert_eq!(listed[0].bytes, 2);

    assert_eq!(host.list_notes(None, None, 1).expect("list").len(), 1);
    let scoped = host.list_notes(Some("Projects"), None, 10).expect("list");
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].name, "Jotra");
}

/// The path of each listed note relative to the folder, with `/` between the
/// parts, which is the spelling `after` takes.
fn relative_paths(fixture: &Fixture, listed: &[NoteSummary]) -> Vec<String> {
    let root = resolve_for_containment(&fixture.notes).expect("the notes folder");
    listed
        .iter()
        .map(|note| relative_slug(&root, Path::new(&note.path)).expect("a note in the folder"))
        .collect()
}

/// The notes on a page cost their length, and the notes before it and after
/// it cost nothing.
#[test]
fn a_page_asks_the_length_of_the_notes_on_it_and_of_no_other() {
    let fixture = fixture();
    for number in 0..500 {
        write_note(
            &fixture,
            &format!("Folder {}/Note {number:03}.md", number / 100),
            "text\n",
        );
    }
    let host = host(&fixture, &[Capability::ListNotes]);
    let asked = RefCell::new(Vec::new());

    let page = host
        .list_notes_measured(None, Some("Folder 2/Note 249.md"), 2, &|file| {
            let name = file.file_name().expect("a name").to_string_lossy();
            asked.borrow_mut().push(name.into_owned());
            5
        })
        .expect("a page");

    assert_eq!(
        relative_paths(&fixture, &page),
        ["Folder 2/Note 250.md", "Folder 2/Note 251.md"]
    );
    assert!(page.iter().all(|note| note.bytes == 5), "{page:?}");
    let asked = asked.into_inner();
    assert_eq!(asked.len(), 2, "the page asked {} files", asked.len());
    assert_eq!(asked, ["Note 250.md", "Note 251.md"]);
}

/// Notes around the `/` that ends a folder's name: siblings that sort before
/// it, folders named like a file, and names in the other case.
const AROUND_A_FOLDER: &[&str] = &[
    ".hidden/Note.md",
    "Log.txt/Monday.md",
    "Log.txt-old.txt",
    "Log.txt copy/Monday.md",
    "Log.txt.md",
    "Projects/Plan.md",
    "Projects/Sub/Deep/Note.md",
    "Projects/Sub.md",
    "Projects/Sub copy.md",
    "Projects/Sub-old/Note.md",
    "Projects copy/Plan.md",
    "Projects (old)/Plan.md",
    "Projects-old/Plan.md",
    "Projects.md",
    "Projects2/Plan.md",
    "Zebra.md",
    "apple.md",
    "projectors/Lamp.md",
    "\u{c9}clair.md",
    "\u{645}\u{644}\u{627}\u{62d}\u{638}\u{627}\u{62a}/\u{62e}\u{637}\u{629}.md",
];

#[test]
fn the_pages_of_any_size_are_the_paths_sorted_as_text() {
    let fixture = fixture();
    for name in AROUND_A_FOLDER {
        write_note(&fixture, name, "a note\n");
    }
    let host = host(&fixture, &[Capability::ListNotes]);
    let mut sorted = AROUND_A_FOLDER.to_vec();
    sorted.sort_unstable();

    let whole = host.list_notes(None, None, usize::MAX).expect("list");
    assert_eq!(relative_paths(&fixture, &whole), sorted);

    for size in 1..=sorted.len() {
        let mut paged: Vec<String> = Vec::new();
        loop {
            let page = host
                .list_notes(None, paged.last().map(String::as_str), size)
                .expect("a page");
            assert!(page.len() <= size);
            if page.is_empty() {
                break;
            }
            paged.extend(relative_paths(&fixture, &page));
        }
        assert_eq!(paged, sorted, "pages of {size}");
    }
}

/// A cursor is a place among the paths, so one stays good when the note it
/// names is gone, when it names a folder, and when it names nothing.
#[test]
fn a_page_starts_at_the_first_path_that_sorts_after_its_cursor() {
    let fixture = fixture();
    for name in AROUND_A_FOLDER {
        write_note(&fixture, name, "a note\n");
    }
    let host = host(&fixture, &[Capability::ListNotes]);
    let mut sorted = AROUND_A_FOLDER.to_vec();
    sorted.sort_unstable();
    let nowhere = [
        "",
        "/",
        "Log.txt",
        "Log.txt/",
        "Projects",
        "Projects/",
        "Projects/Gone.md",
        "Projects/Plan.md/",
        "Projects/Sub",
        "Projects/Sub/",
        "Projects/Sub/Deep",
        "Projects0",
        "PROJECTS/Plan.md",
        "projects/plan.md",
        "zzz",
    ];

    for after in sorted.iter().chain(&nowhere) {
        let expected: Vec<&str> = sorted.iter().copied().filter(|path| path > after).collect();
        for size in [1, 3, usize::MAX] {
            let page = host.list_notes(None, Some(after), size).expect("a page");
            assert_eq!(
                relative_paths(&fixture, &page),
                expected[..expected.len().min(size)],
                "{size} after {after:?}"
            );
        }
    }

    let scoped = host
        .list_notes(Some("Projects/"), Some("Projects/Sub copy.md"), usize::MAX)
        .expect("a page");
    assert_eq!(
        relative_paths(&fixture, &scoped),
        [
            "Projects/Sub-old/Note.md",
            "Projects/Sub.md",
            "Projects/Sub/Deep/Note.md"
        ]
    );
}

#[test]
fn names_that_differ_only_in_case_are_each_listed_where_the_volume_keeps_both() {
    let fixture = fixture();
    write_note(&fixture, "Plan.md", "one\n");
    let folds_case = fixture.notes.join("plan.md").exists();
    write_note(&fixture, "PLANS/One.md", "two\n");
    if !folds_case {
        write_note(&fixture, "plan.md", "three\n");
        write_note(&fixture, "plans/One.md", "four\n");
    }
    let host = host(&fixture, &[Capability::ListNotes]);
    let expected: &[&str] = if folds_case {
        &["PLANS/One.md", "Plan.md"]
    } else {
        &["PLANS/One.md", "Plan.md", "plan.md", "plans/One.md"]
    };

    let listed = host.list_notes(None, None, 10).expect("list");
    assert_eq!(relative_paths(&fixture, &listed), expected);

    let after = host
        .list_notes(None, Some("PLANS/One.md"), 10)
        .expect("a page");
    assert_eq!(relative_paths(&fixture, &after), expected[1..]);
    let in_the_other_case = host.list_notes(None, Some("plans/"), 10).expect("a page");
    assert_eq!(
        relative_paths(&fixture, &in_the_other_case),
        expected[expected.len().min(3)..],
        "a cursor is compared as it is written"
    );
}

/// What the whole listing leaves out, a page leaves out wherever it starts.
#[test]
fn a_page_leaves_out_a_skipped_name_on_either_side_of_its_cursor() {
    let fixture = fixture();
    for name in [
        ".git/Head.md",
        ".jotra-tmp-a1b2c3.md",
        ".obsidian/Workspace.md",
        ".tmpfolder/Note.md",
        ".trash/Old.md",
        "Home.md",
        "Notes/.obsidian/Workspace.md",
        "Notes/Plan.md",
        "Zebra.md",
    ] {
        write_note(&fixture, name, "a note\n");
    }
    let host = host(&fixture, &[Capability::ListNotes]);

    for after in [
        "",
        ".git",
        ".git/",
        ".git/Gone.md",
        ".git/Head.md",
        ".obsidian/A.md",
        ".trash/",
    ] {
        let page = host.list_notes(None, Some(after), 2).expect("a page");
        assert_eq!(
            relative_paths(&fixture, &page),
            ["Home.md", "Notes/Plan.md"],
            "after {after:?}"
        );
    }
    let inside = host
        .list_notes(None, Some("Notes/.obsidian/A.md"), 10)
        .expect("a page");
    assert_eq!(
        relative_paths(&fixture, &inside),
        ["Notes/Plan.md", "Zebra.md"]
    );
}

/// A link is not walked and not listed, and a notes folder reached through one
/// is spelled as it resolves, so a path the listing hands out is the path a
/// read answers with.
#[cfg(unix)]
#[test]
fn a_link_in_the_folder_is_not_listed_and_a_linked_folder_is_spelled_as_it_resolves() {
    use std::os::unix::fs::symlink;

    let fixture = fixture();
    let beside = fixture.notes.parent().expect("a parent").to_path_buf();
    let elsewhere = beside.join("elsewhere");
    std::fs::create_dir(&elsewhere).expect("a folder outside");
    std::fs::write(elsewhere.join("Outside.md"), "not in the folder\n").expect("seed");
    write_note(&fixture, "Ideas/One.md", "one\n");
    write_note(&fixture, "Plan.md", "a plan\n");
    symlink(&elsewhere, fixture.notes.join("Linked")).expect("a linked folder");
    symlink(elsewhere.join("Outside.md"), fixture.notes.join("Link.md")).expect("a linked file");
    symlink(&fixture.notes, beside.join("notes-link")).expect("a link to the notes folder");

    let host = NoteHostImpl::open(
        &beside.join("notes-link"),
        None,
        held(&[Capability::ListNotes, Capability::ReadNote]),
        FileExtension::Md,
    )
    .expect("open the host");

    let listed = host.list_notes(None, None, 10).expect("list");
    assert_eq!(
        relative_paths(&fixture, &listed),
        ["Ideas/One.md", "Plan.md"]
    );
    for note in &listed {
        let read = host.read_note(&note.path).expect("read");
        assert_eq!(note.path, read.path);
        assert_eq!(note.bytes, read.bytes);
    }

    let after_the_link = host
        .list_notes(None, Some("Linked/Outside.md"), 10)
        .expect("a page");
    assert_eq!(relative_paths(&fixture, &after_the_link), ["Plan.md"]);
}

/// The listing walks the notes folder the way the index does: a note under
/// `vendor`, `build`, `coverage` or `node_modules`, or one a `.gitignore`
/// names, is listed, and what git, another note app, a sync client or a save
/// in flight keeps for itself is not (ADR-028 section 7).
#[test]
fn list_notes_lists_every_note_the_index_walks_and_nothing_another_tool_keeps() {
    let fixture = fixture();
    for name in [
        "Home.md",
        "vendor/Acme.md",
        "build/Plan.md",
        "coverage/Report.md",
        "node_modules/Readme.md",
        "scratch/Idea.md",
        ".git/Head.md",
        ".obsidian/Workspace.md",
        ".trash/Old.md",
        ".stfolder/Marker.md",
        ".stversions/Plan.md",
        ".jotra-tmp-a1b2c3.md",
    ] {
        write_note(&fixture, name, "a note\n");
    }
    write_note(&fixture, ".gitignore", "scratch/\nvendor/\nbuild/\n*.md\n");
    let host = host(&fixture, &[Capability::ListNotes]);

    let listed = host.list_notes(None, None, 50).expect("list");

    let names: Vec<&str> = listed.iter().map(|note| note.name.as_str()).collect();
    assert_eq!(names, ["Home", "Plan", "Report", "Readme", "Idea", "Acme"]);
}

#[test]
fn read_note_answers_with_the_text_the_file_holds_and_its_hash() {
    let fixture = fixture();
    write_note(&fixture, "Launch.md", "---\ntag: one\n---\nbody\n");
    let host = host(&fixture, &[Capability::ReadNote]);

    let content = host.read_note("Launch.md").expect("read");
    assert_eq!(content.text, "---\ntag: one\n---\nbody\n");
    assert_eq!(content.bytes, content.text.len() as u64);
    assert_eq!(
        content.hash,
        jotra_core::hash::sha256_hex(content.text.as_bytes())
    );
}

#[test]
fn a_note_that_is_binary_is_answered_as_not_text_and_not_as_unreadable() {
    let fixture = fixture();
    let note = fixture.notes.join("Bytes.md");
    std::fs::write(&note, [0x00, 0x9f, 0x92, 0x96]).expect("seed");
    let host = host(&fixture, &[Capability::ReadNote]);

    assert_eq!(
        host.read_note("Bytes.md").expect_err("not text"),
        HostError::NotText {
            path: "Bytes.md".to_string()
        }
    );
}

#[test]
fn a_note_in_another_encoding_reads_as_the_app_reads_it_and_its_hash_guards_a_write() {
    let fixture = fixture();
    let note = fixture.notes.join("Prices.md");
    let cp1252: &[u8] = b"caf\xe9,3.50\r\nth\xe9,2.00\r\n";
    std::fs::write(&note, cp1252).expect("seed");
    let host = host(&fixture, &[Capability::ReadNote, Capability::WriteNote]);

    let content = host.read_note("Prices.md").expect("read");
    assert_eq!(content.text, "café,3.50\r\nthé,2.00\r\n");
    assert_eq!(content.bytes, cp1252.len() as u64);
    // The hash is of the file's bytes, which is what a write is compared with.
    assert_eq!(content.hash, jotra_core::hash::sha256_hex(cp1252));
    let hash = jotra_core::hash::digest_from_hex(&content.hash).expect("a digest");
    host.write_note("Prices.md", "café,3.75\n", LastKnown::Hash(hash), origin())
        .expect("the hash the read handed out lets the write land");
}

/// A tab that reads every note in `reads_in`, and what it was told was written.
struct OpenTab {
    reads_in: TextEncoding,
    told: Mutex<Vec<(PathBuf, Vec<u8>, TextEncoding)>>,
}

impl OpenFileEncodings for OpenTab {
    fn encoding_of(&self, _file: &Path, _bytes: &[u8]) -> Option<TextEncoding> {
        Some(self.reads_in)
    }

    fn wrote(&self, file: &Path, bytes: &[u8], encoding: TextEncoding) {
        let told = (file.to_path_buf(), bytes.to_vec(), encoding);
        self.told.lock().expect("told").push(told);
    }
}

#[test]
fn a_note_a_tab_has_open_is_read_and_written_in_the_encoding_the_tab_reads_it_in() {
    let named = |label: &str| TextEncoding::from_label(label).expect("an encoding");
    let fixture = fixture();
    let note = fixture.notes.join("Call.md");
    let bytes = named("windows-1251")
        .encode("Привет! Встретимся завтра утром у метро.\n")
        .expect("Windows-1251 text")
        .into_owned();
    std::fs::write(&note, &bytes).expect("seed");
    let chosen = named("KOI8-R");
    let shown = |bytes: &[u8]| chosen.decode(bytes).expect("KOI8-R text").into_owned();
    let tab = OpenTab {
        reads_in: chosen,
        told: Mutex::default(),
    };
    let host =
        host(&fixture, &[Capability::ReadNote, Capability::WriteNote]).with_encodings(Some(&tab));
    // What the note holds as the tab shows it, once the tab knows the encoding
    // of exactly those bytes.
    let landed = || {
        let held = std::fs::read(&note).expect("read back");
        let (file, bytes, encoding) = tab
            .told
            .lock()
            .expect("told")
            .pop()
            .expect("the tab is told of the write");
        assert_eq!(file, PathBuf::from(notes_index::index_key(&note)));
        assert_eq!((&bytes, encoding), (&held, chosen));
        shown(&held)
    };

    assert_eq!(host.read_note("Call.md").expect("read").text, shown(&bytes));
    assert_eq!(host.note_encoding("Call.md"), Ok(chosen));

    let whole = format!("{}Буду.\n", shown(&bytes));
    host.write_note("Call.md", &whole, LastKnown::LastSeen, origin())
        .expect("write");
    assert_eq!(landed(), whole);

    host.append_note("Call.md", "Опоздаю", origin())
        .expect("append");
    let appended = landed();
    assert!(appended.starts_with(&whole) && appended.contains("Опоздаю"));

    host.replace_in_note("Call.md", "Опоздаю", "Не приду", origin())
        .expect("replace");
    assert_eq!(landed(), appended.replace("Опоздаю", "Не приду"));

    host.replace_note("Call.md", "Завтра\n", LastKnown::LastSeen, origin())
        .expect("replace the note");
    assert_eq!(landed(), "Завтра\n");
}

#[test]
fn the_encoding_of_a_note_no_tab_has_open_is_the_one_an_open_finds() {
    let fixture = fixture();
    let prices: &[u8] = b"caf\xe9,3.50\n";
    let too_long_to_read = [vec![b' '; MAX_NOTE_BYTES as usize], prices.to_vec()].concat();
    std::fs::write(fixture.notes.join("Prices.md"), prices).expect("seed");
    std::fs::write(fixture.notes.join("Long.md"), too_long_to_read).expect("seed");
    std::fs::write(fixture.notes.join("Bytes.md"), [0x00, 0x9f, 0x92]).expect("seed");
    let reader = host(&fixture, &[Capability::ReadNote]);

    for note in ["Prices.md", "Long.md"] {
        assert_eq!(
            reader.note_encoding(note),
            Ok(TextEncoding::windows_1252()),
            "{note}"
        );
    }
    assert_eq!(
        reader.note_encoding("Bytes.md"),
        Err(HostError::NotText {
            path: "Bytes.md".to_string()
        })
    );
    assert_eq!(
        reader.note_encoding("Missing.md"),
        Err(HostError::NotFound {
            path: "Missing.md".to_string()
        })
    );
    assert_eq!(
        host(&fixture, &[Capability::WriteNote]).note_encoding("Prices.md"),
        Err(HostError::NotPermitted {
            capability: Capability::ReadNote
        })
    );
}

#[test]
fn note_summary_answers_the_length_without_reading_the_text() {
    let fixture = fixture();
    write_note(&fixture, "Launch.md", "before\n");
    let host = host(&fixture, &[Capability::ReadNote]);

    let summary = host.note_summary("Launch.md").expect("summary");
    assert_eq!(summary.name, "Launch");
    assert_eq!(summary.bytes, "before\n".len() as u64);
    assert!(summary.path.ends_with("Launch.md"));
}

#[test]
fn a_path_the_folder_does_not_hold_is_refused_once_the_capability_is_held() {
    let fixture = fixture();
    let outside = fixture.notes.parent().expect("a parent").join("outside.md");
    std::fs::write(&outside, "elsewhere\n").expect("seed");
    let host = host(&fixture, &[Capability::ReadNote]);

    assert_eq!(
        host.read_note(&outside.to_string_lossy())
            .expect_err("outside"),
        HostError::OutsideNotesFolder {
            path: outside.to_string_lossy().into_owned()
        }
    );
    assert_eq!(
        host.read_note("Missing.md").expect_err("missing"),
        HostError::NotFound {
            path: "Missing.md".to_string()
        }
    );
}

#[test]
fn write_note_lands_the_bytes_and_answers_with_the_new_hash() {
    let fixture = fixture();
    let note = write_note(&fixture, "Launch.md", "before\n");
    let host = host(&fixture, &[Capability::WriteNote]);

    let receipt = host
        .write_note("Launch.md", "after\n", LastKnown::Overwrite, origin())
        .expect("write");

    assert_eq!(
        std::fs::read_to_string(&note).expect("read back"),
        "after\n"
    );
    assert_eq!(receipt.bytes, "after\n".len() as u64);
    assert_eq!(receipt.hash, jotra_core::hash::sha256_hex(b"after\n"));
}

#[test]
fn a_write_against_a_note_changed_underneath_is_refused_with_a_copy() {
    let fixture = fixture();
    let note = write_note(&fixture, "Launch.md", "before\n");
    let stale = jotra_core::hash::sha256_bytes(b"what the caller read\n");
    let host = host(&fixture, &[Capability::WriteNote]);

    let error = host
        .write_note("Launch.md", "after\n", LastKnown::Hash(stale), origin())
        .expect_err("the note holds something else");

    match error {
        HostError::Conflict { conflict_copy, .. } => {
            assert!(conflict_copy.is_some(), "the text lands beside the note");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(&note).expect("read back"),
        "before\n"
    );
}

/// The capabilities a session that reads and writes holds.
const READ_AND_WRITE: &[Capability] = &[
    Capability::ReadNote,
    Capability::WriteNote,
    Capability::CreateNote,
    Capability::RenameNote,
];

#[test]
fn a_write_against_what_the_host_last_saw_lands_after_a_read() {
    let fixture = fixture();
    let note = write_note(&fixture, "Launch.md", "before\n");
    let host = host(&fixture, READ_AND_WRITE);

    host.read_note("Launch.md").expect("read");
    let receipt = host
        .write_note("Launch.md", "after\n", LastKnown::LastSeen, origin())
        .expect("the note still holds what was read");

    assert_eq!(
        std::fs::read_to_string(&note).expect("read back"),
        "after\n"
    );
    assert!(receipt.changed);
}

#[test]
fn a_note_the_host_has_not_seen_is_refused_and_left_alone() {
    let fixture = fixture();
    let note = write_note(&fixture, "Launch.md", "before\n");
    let before = modified(&note);
    let host = host(&fixture, READ_AND_WRITE);

    let error = host
        .write_note("Launch.md", "after\n", LastKnown::LastSeen, origin())
        .expect_err("there is nothing to compare the write with");

    assert_eq!(
        error,
        HostError::HashRequired {
            path: "Launch.md".to_string()
        }
    );
    assert_eq!(
        std::fs::read_to_string(&note).expect("read back"),
        "before\n"
    );
    assert_eq!(modified(&note), before);
    assert_eq!(folder_contents(&fixture.notes), ["Launch.md"]);
}

#[test]
fn a_path_the_folder_does_not_hold_keeps_its_own_answer_over_an_unseen_note() {
    let fixture = fixture();
    let host = host(&fixture, READ_AND_WRITE);

    assert_eq!(
        host.write_note("Missing.md", "after\n", LastKnown::LastSeen, origin())
            .expect_err("nothing is there"),
        HostError::NotFound {
            path: "Missing.md".to_string()
        }
    );
    assert!(matches!(
        host.write_note("../outside.md", "after\n", LastKnown::LastSeen, origin())
            .expect_err("out of the folder"),
        HostError::OutsideNotesFolder { .. }
    ));
}

#[test]
fn a_note_changed_since_the_host_read_it_is_refused_with_a_copy() {
    let fixture = fixture();
    let note = write_note(&fixture, "Launch.md", "as it was read\n");
    let host = host(&fixture, READ_AND_WRITE);
    host.read_note("Launch.md").expect("read");
    std::fs::write(&note, "as somebody else left it\n").expect("edit underneath");

    let error = host
        .write_note(
            "Launch.md",
            "what the caller sent\n",
            LastKnown::LastSeen,
            origin(),
        )
        .expect_err("the note moved on since it was read");

    let HostError::Conflict { conflict_copy, .. } = error else {
        panic!("expected a conflict, got {error:?}");
    };
    let copy = conflict_copy.expect("the text lands beside the note");
    assert_eq!(
        std::fs::read_to_string(copy).expect("read the copy"),
        "what the caller sent\n"
    );
    assert_eq!(
        std::fs::read_to_string(&note).expect("read back"),
        "as somebody else left it\n"
    );
}

#[test]
fn a_handle_derived_from_the_host_sees_what_the_host_read() {
    let fixture = fixture();
    let note = write_note(&fixture, "Launch.md", "before\n");
    let reading = host(&fixture, &[Capability::ReadNote]);
    let writing = reading.with_permissions(held(&[Capability::WriteNote]));

    reading.read_note("Launch.md").expect("read");
    writing
        .write_note("Launch.md", "after\n", LastKnown::LastSeen, origin())
        .expect("a read on one handle is a read on the other");

    assert_eq!(
        std::fs::read_to_string(&note).expect("read back"),
        "after\n"
    );
}

#[test]
fn a_second_host_over_the_same_folder_has_seen_nothing() {
    let fixture = fixture();
    write_note(&fixture, "Launch.md", "before\n");
    host(&fixture, READ_AND_WRITE)
        .read_note("Launch.md")
        .expect("read");

    assert!(matches!(
        host(&fixture, READ_AND_WRITE)
            .write_note("Launch.md", "after\n", LastKnown::LastSeen, origin())
            .expect_err("another session's read is not this one's"),
        HostError::HashRequired { .. }
    ));
}

#[test]
fn the_hosts_own_write_is_what_its_next_write_is_compared_with() {
    let fixture = fixture();
    let note = write_note(&fixture, "Launch.md", "before\n");
    let host = host(&fixture, READ_AND_WRITE);
    host.read_note("Launch.md").expect("read");

    host.write_note("Launch.md", "first\n", LastKnown::LastSeen, origin())
        .expect("first write");
    host.write_note("Launch.md", "second\n", LastKnown::LastSeen, origin())
        .expect("the note holds what the first write left");

    assert_eq!(
        std::fs::read_to_string(&note).expect("read back"),
        "second\n"
    );
    assert_eq!(folder_contents(&fixture.notes), ["Launch.md"]);
}

#[test]
fn a_note_the_host_minted_is_one_it_has_seen() {
    let fixture = fixture();
    let host = host(&fixture, READ_AND_WRITE);
    let minted = host
        .create_note("Ship it", "first\n", origin())
        .expect("mint");

    host.write_note(&minted.path, "second\n", LastKnown::LastSeen, origin())
        .expect("the host knows what it minted");

    assert_eq!(
        std::fs::read_to_string(fixture.notes.join("Ship it.md")).expect("read back"),
        "second\n"
    );
}

#[test]
fn a_renamed_note_keeps_what_the_host_saw_under_its_new_path() {
    let fixture = fixture();
    write_note(&fixture, "Jotra.md", "body\n");
    let host = host(&fixture, READ_AND_WRITE);
    host.read_note("Jotra.md").expect("read");
    let moved = host
        .rename_note("Jotra.md", "Landed", origin())
        .expect("rename");

    host.write_note(&moved.path, "after\n", LastKnown::LastSeen, origin())
        .expect("a rename moves no byte");

    assert_eq!(
        std::fs::read_to_string(fixture.notes.join("Landed.md")).expect("read back"),
        "after\n"
    );
}

#[test]
fn an_overwrite_lands_on_a_note_the_host_has_not_seen() {
    let fixture = fixture();
    let note = write_note(&fixture, "Launch.md", "before\n");
    let host = host(&fixture, &[Capability::WriteNote]);

    host.write_note("Launch.md", "after\n", LastKnown::Overwrite, origin())
        .expect("an overwrite compares with nothing");

    assert_eq!(
        std::fs::read_to_string(&note).expect("read back"),
        "after\n"
    );
}

#[test]
fn create_note_mints_the_note_and_refuses_a_name_the_folder_holds() {
    let fixture = fixture();
    let host = host(&fixture, &[Capability::CreateNote]);

    let receipt = host
        .create_note("Ship it", "text\n", origin())
        .expect("mint");
    assert!(receipt.path.ends_with("Ship it.md"));
    assert!(fixture.notes.join("Ship it.md").is_file());

    assert!(matches!(
        host.create_note("Ship it", "other\n", origin())
            .expect_err("the name is taken"),
        HostError::NameTaken { .. }
    ));
    assert_eq!(
        std::fs::read_to_string(fixture.notes.join("Ship it.md")).expect("read back"),
        "text\n"
    );
}

#[test]
fn rename_note_moves_the_file_inside_its_folder() {
    let fixture = fixture();
    write_note(&fixture, "Projects/Jotra.md", "body\n");
    let host = host(&fixture, &[Capability::RenameNote]);

    let receipt = host
        .rename_note("Projects/Jotra.md", "Landed", origin())
        .expect("rename");

    assert!(receipt.path.ends_with("Projects/Landed.md") || receipt.path.ends_with("Landed.md"));
    assert!(receipt.previous_path.ends_with("Jotra.md"));
    assert_eq!(receipt.bytes, "body\n".len() as u64);
    assert!(fixture.notes.join("Projects/Landed.md").is_file());
    assert!(!fixture.notes.join("Projects/Jotra.md").exists());
}

#[test]
fn the_index_backed_methods_answer_from_the_walk() {
    let fixture = fixture();
    write_note(&fixture, "One.md", "#idea\n\nSee [[Two]].\n");
    write_note(&fixture, "Two.md", "---\nstatus: open\n---\nbody\n");
    build_index(&fixture);
    let host = indexed_host(
        &fixture,
        &[
            Capability::ReadIndex,
            Capability::SearchNotes,
            Capability::ReadNote,
        ],
    );

    assert_eq!(host.note_links("One.md").expect("links").len(), 1);
    assert_eq!(host.note_backlinks("Two.md").expect("backlinks").len(), 1);
    assert_eq!(
        host.note_facts("One.md").expect("facts").tags,
        vec![("idea".to_string(), 1)]
    );
    assert_eq!(
        host.note_facts("Two.md").expect("facts").properties.len(),
        1
    );
    assert!(host
        .folder_tags()
        .expect("tags")
        .iter()
        .any(|tag| tag.tag == "idea"));
    assert!(!host.search_notes("body", 0, 10).expect("search").is_empty());
}

#[test]
fn a_second_handle_serves_another_set_over_the_same_folder_and_index() {
    let fixture = fixture();
    write_note(&fixture, "One.md", "#idea\n\nbody\n");
    build_index(&fixture);
    let reading = indexed_host(&fixture, &[Capability::ReadIndex]);

    let writing = reading.with_permissions(held(&[Capability::WriteNote]));

    assert!(
        writing.has_index(),
        "the second handle holds the same index"
    );
    assert_eq!(
        writing.notes_root(),
        resolve_for_containment(&fixture.notes)
            .expect("resolve the notes folder")
            .as_path(),
        "and the same folder"
    );
    assert!(reading.folder_tags().is_ok());
    refused(
        writing
            .folder_tags()
            .expect_err("the second set reads no index"),
        Capability::ReadIndex,
    );
    assert!(writing
        .write_note("One.md", "other\n", LastKnown::Overwrite, origin())
        .is_ok());
    refused(
        reading
            .write_note("One.md", "again\n", LastKnown::Overwrite, origin())
            .expect_err("the first set writes nothing"),
        Capability::WriteNote,
    );
}

#[test]
fn opening_a_folder_that_is_not_there_fails_rather_than_creating_one() {
    let dir = TempDir::new().expect("temp dir");
    let absent = dir.path().join("notes");

    let opened = NoteHostImpl::open(
        &absent,
        None,
        held(&[Capability::ListNotes]),
        FileExtension::Md,
    );

    assert!(matches!(opened, Err(HostError::NotFound { .. })));
    assert!(!absent.exists());
}

#[test]
fn opening_an_index_that_is_not_there_creates_no_database() {
    let fixture = fixture();

    let host = indexed_host(&fixture, &[Capability::ReadIndex]);

    assert!(!host.has_index());
    assert!(!fixture.db.exists(), "no database was created");
}

#[test]
fn an_identical_proposal_reports_no_change() {
    let fixture = fixture();
    let note = write_note(&fixture, "Launch.md", "the same text\n");
    let before = modified(&note);
    let host = host(&fixture, &[Capability::WriteNote]);

    let receipt = host
        .write_note(
            "Launch.md",
            "the same text\n",
            LastKnown::Overwrite,
            origin(),
        )
        .expect("a write of the text the note already holds is not a refusal");

    assert!(
        !receipt.changed,
        "a write that moved no bytes must not report a change"
    );
    assert_eq!(receipt.bytes, "the same text\n".len() as u64);
    assert_eq!(
        std::fs::read_to_string(&note).expect("read"),
        "the same text\n"
    );
    assert_eq!(modified(&note), before, "the file was rewritten");
}

#[test]
fn a_proposal_that_moves_bytes_reports_a_change() {
    let fixture = fixture();
    write_note(&fixture, "Launch.md", "before\n");
    let host = host(&fixture, &[Capability::WriteNote]);

    let receipt = host
        .write_note("Launch.md", "after\n", LastKnown::Overwrite, origin())
        .expect("the write lands");

    assert!(receipt.changed);
}

#[test]
fn a_host_mints_in_the_format_it_was_opened_with() {
    let fixture = fixture();
    let text = NoteHostImpl::open(
        &fixture.notes,
        None,
        held(&[Capability::CreateNote]),
        FileExtension::Txt,
    )
    .expect("open the host");

    let receipt = text
        .create_note("Ship it", "body\n", origin())
        .expect("the note is minted");

    assert!(receipt.path.ends_with("Ship it.txt"), "{}", receipt.path);
    assert!(fixture.notes.join("Ship it.txt").is_file());
}

#[test]
fn a_write_keeping_versions_keeps_the_ones_a_renamed_note_had_under_its_old_name() {
    use jotra_storage::identity::PlatformIdentity;
    use jotra_storage::note_history::NoteHistoryStore;
    use std::time::Duration;

    let fixture = fixture();
    write_note(&fixture, "Draft.md", "v1\n");
    let host = host(&fixture, &[Capability::WriteNote]);
    // Keyed against the folder as the host resolved it, the way the app and
    // `jotra mcp` hand it to their stores.
    let notes = host.notes_root().to_path_buf();
    let note = notes.join("Draft.md");
    let store = NoteHistoryStore::open(&fixture._dir.path().join("data")).expect("open the store");
    store.set_notes_root(notes.clone());
    store.set_probe(std::sync::Arc::new(PlatformIdentity));
    // Two versions under the old name, so the text the write replaces is not
    // the whole of what the note had.
    let key = store.key_for(&note).expect("a key");
    let now = SystemTime::now();
    store
        .capture_replaced(&key, b"v0\n", now - Duration::from_secs(20))
        .expect("keep v0");
    store
        .capture_replaced(&key, b"v1\n", now - Duration::from_secs(10))
        .expect("keep v1");
    let renamed = notes.join("Final.md");
    std::fs::rename(&note, &renamed).expect("rename outside the host");

    host.with_history(Some(&store))
        .write_note("Final.md", "v2\n", LastKnown::Overwrite, origin())
        .expect("the write is made");

    let key = store.key_for(&renamed).expect("a key");
    let texts: Vec<Vec<u8>> = store
        .versions(&key)
        .expect("versions")
        .into_iter()
        .map(|entry| store.content(entry.id).expect("content"))
        .collect();
    assert_eq!(
        texts,
        [b"v2\n".to_vec(), b"v1\n".to_vec(), b"v0\n".to_vec()]
    );
}

#[test]
fn a_reopened_handle_follows_the_folder_and_index_it_is_given_and_remembers_what_was_read() {
    let first = fixture();
    let moved = fixture();
    write_note(&first, "Launch.md", "# Launch\n");
    let note = write_note(&moved, "Launch.md", "# Launch\n");
    let everything = [
        Capability::ReadNote,
        Capability::WriteNote,
        Capability::CreateNote,
        Capability::SearchNotes,
    ];
    let host = host(&first, &everything);
    // The first handle answers for its own folder and no other.
    host.read_note(&moved.notes.join("Launch.md").to_string_lossy())
        .expect_err("the other folder is outside this one");
    build_index(&moved);

    let reopened = host
        .reopen(&moved.notes, Some(&moved.db), FileExtension::Txt)
        .expect("reopen");
    assert_eq!(
        reopened.notes_root(),
        resolve_for_containment(&moved.notes).expect("resolve")
    );
    assert!(reopened.has_index(), "the index that appeared is opened");
    assert_eq!(reopened.default_extension(), FileExtension::Txt);

    reopened
        .read_note("Launch.md")
        .expect("read in the new folder");
    // What the reopened handle saw, the first one saw too: the two share it.
    let receipt = host
        .reopen(&moved.notes, None, FileExtension::Txt)
        .expect("reopen again")
        .write_note(
            "Launch.md",
            "# Launch, moved\n",
            LastKnown::LastSeen,
            origin(),
        )
        .expect("a note read through a reopened handle can be written without a hash");
    assert!(receipt.changed);
    assert_eq!(
        std::fs::read_to_string(&note).expect("read back"),
        "# Launch, moved\n"
    );

    let missing = first.notes.join("gone");
    assert!(matches!(
        host.reopen(&missing, None, FileExtension::Md),
        Err(HostError::NotFound { .. })
    ));
}

#[test]
fn create_note_keeps_the_text_format_a_name_spells() {
    let fixture = fixture();
    let host = NoteHostImpl::open(
        &fixture.notes,
        None,
        held(&[Capability::CreateNote]),
        FileExtension::Txt,
    )
    .expect("open the host");

    host.create_note("Plan.md", "text\n", origin())
        .expect("Plan.md");
    host.create_note("Plan.2026", "text\n", origin())
        .expect("Plan.2026");

    assert!(fixture.notes.join("Plan.md").is_file());
    assert!(fixture.notes.join("Plan.2026.txt").is_file());
    assert!(!fixture.notes.join("Plan.md.txt").exists());
}
