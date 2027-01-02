//! What `open_file` answers for a file it does not open straight away.
//!
//! A file over `THRESHOLD_LARGE_BYTES` is asked about before anything reads
//! it, and a file over `THRESHOLD_MAX_BYTES` is not opened at all. Both are
//! answers, not failures: the mode says which, `size_bytes` carries the size
//! the question names, and no row exists until the person says Open. A path is
//! never encoded into a string the frontend has to take apart, so a Windows
//! drive colon or a colon in a file name reaches the confirmed open intact.

#[path = "support/app_state.rs"]
mod app_state;

use app_state::AppStateBuilder;
use std::io::Write;

use jotra_core::buffer::document::BufferStatus;
use jotra_core::config::FileExtension;
use jotra_core::file_ops::{
    FileOpenMode, ERR_OPEN_TOO_LARGE, THRESHOLD_LARGE_BYTES, THRESHOLD_MAX_BYTES,
};
use jotra_core::notes::containment::lookup::{self, StoppedShare};
use jotra_tauri_lib::commands::buffer::{
    close_buffer_inner, list_active_buffers_inner, read_buffer_content_inner,
};
use jotra_tauri_lib::commands::file::{
    open_file_confirmed_from_path, open_file_from_path, ERR_OPEN_FILE_MISSING,
    ERR_OPEN_NOT_AUTHORIZED,
};
use jotra_tauri_lib::commands::history::{restore_buffer_confirmed_inner, restore_buffer_inner};
use jotra_tauri_lib::commands::workspace::{clear_workspace_root_inner, hold_workspace_root};
use jotra_tauri_lib::first_run::finish_first_run_inner;
use jotra_tauri_lib::security::canonicalize_for_authorization;
use jotra_tauri_lib::startup::mark_frontend_ready;
use jotra_tauri_lib::state::AppState;
use tempfile::TempDir;

fn make_state(dir: &TempDir) -> AppState {
    AppStateBuilder::new(dir.path()).build()
}

/// A text file of `size` bytes whose first 8 KiB are text and whose tail is a
/// hole. The binary sniff reads only the head, so the size alone decides the
/// tier, and nothing near `size` bytes is written to the test machine's disk.
fn sparse_text_file(path: &std::path::Path, size: u64) {
    sparse_file_of(path, b"2026-10-13 10:30:00 INFO a line of a log\n", size);
}

/// [`sparse_text_file`] with the head made of `line`.
fn sparse_file_of(path: &std::path::Path, line: &[u8], size: u64) {
    let mut file = std::fs::File::create(path).expect("create");
    let mut written = 0usize;
    while written < 8192 {
        file.write_all(line).expect("write head");
        written += line.len();
    }
    file.set_len(size).expect("extend");
}

fn active_row_for(state: &AppState, canonical: &str) -> bool {
    state
        .store
        .lock()
        .unwrap()
        .find_active_by_source_path(canonical)
        .unwrap()
        .is_some()
}

const SIXTY_MB: u64 = 60_000_000;

#[test]
fn a_file_over_fifty_mib_answers_the_confirm_as_data_and_reads_nothing() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = state.notes_root().join("server.log");
    sparse_text_file(&file, SIXTY_MB);
    let canonical = canonicalize_for_authorization(&file).unwrap();

    let result = open_file_from_path(&state, &canonical)
        .expect("the confirm tier is an answer, not an error");

    assert_eq!(result.mode, FileOpenMode::LargeFileConfirm);
    assert_eq!(result.size_bytes, SIXTY_MB);
    assert!(result.doc.is_none(), "nothing is registered before Open");
    assert!(!active_row_for(&state, &canonical));
}

#[test]
fn the_confirm_tier_starts_one_byte_over_fifty_mib() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let at = state.notes_root().join("at.log");
    let over = state.notes_root().join("over.log");
    sparse_text_file(&at, THRESHOLD_LARGE_BYTES);
    sparse_text_file(&over, THRESHOLD_LARGE_BYTES + 1);

    let at = open_file_from_path(&state, &canonicalize_for_authorization(&at).unwrap())
        .expect("open at the limit");
    assert_eq!(at.mode, FileOpenMode::LargeFile);
    assert!(at.doc.is_some());

    let over = open_file_from_path(&state, &canonicalize_for_authorization(&over).unwrap())
        .expect("answer over the limit");
    assert_eq!(over.mode, FileOpenMode::LargeFileConfirm);
    assert!(over.doc.is_none());
}

// A colon is a legal file-name character on macOS and Linux. The old answer
// put the path inside "__CONFIRM_REQUIRED__:{path}:{size}", which the
// frontend split on ":", so this name confirmed at "…/10" with a size of 30 B.
#[cfg(unix)]
#[test]
fn a_colon_in_the_name_reaches_the_confirmed_open_intact() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = state.notes_root().join("10:30.log");
    sparse_text_file(&file, SIXTY_MB);
    let canonical = canonicalize_for_authorization(&file).unwrap();

    let asked = open_file_from_path(&state, &canonical).expect("answer");
    assert_eq!(asked.mode, FileOpenMode::LargeFileConfirm);
    assert_eq!(asked.size_bytes, SIXTY_MB);

    let opened = open_file_confirmed_from_path(&state, &canonical).expect("open after Open");
    assert_eq!(opened.mode, FileOpenMode::LargeFile);
    let doc = opened.doc.expect("the confirmed open registers the file");
    assert_eq!(doc.source_path.as_deref(), Some(canonical.as_str()));
    assert_eq!(doc.size_bytes, SIXTY_MB);
}

#[test]
fn a_file_over_five_hundred_mib_is_refused_as_data_with_a_code() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = state.notes_root().join("dump.log");
    // Refused is decided from the size before the sniff, so a hole is enough.
    std::fs::File::create(&file)
        .unwrap()
        .set_len(THRESHOLD_MAX_BYTES + 1)
        .unwrap();
    let canonical = canonicalize_for_authorization(&file).unwrap();

    let result = open_file_from_path(&state, &canonical).expect("a refusal is an answer");

    let FileOpenMode::Refused { reason } = &result.mode else {
        panic!("expected a refusal, got {:?}", result.mode);
    };
    assert!(
        reason.starts_with(&format!("{ERR_OPEN_TOO_LARGE}: ")),
        "the reason leads with its code: {reason}"
    );
    assert_eq!(result.size_bytes, THRESHOLD_MAX_BYTES + 1);
    assert!(result.doc.is_none());
    assert!(!active_row_for(&state, &canonical));

    let confirmed = open_file_confirmed_from_path(&state, &canonical)
        .expect("the confirmed entry point refuses the same way");
    assert!(matches!(confirmed.mode, FileOpenMode::Refused { .. }));
    assert!(confirmed.doc.is_none());
}

// A path outside every root is opened on a one-shot grant. The question costs
// no grant: the answer hands it back, so the Open that follows is authorized.
#[test]
fn the_confirm_answer_keeps_the_grant_for_the_open_that_follows() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let outside = dir.path().join("elsewhere");
    std::fs::create_dir_all(&outside).unwrap();
    let file = outside.join("big.log");
    sparse_text_file(&file, SIXTY_MB);
    let canonical = canonicalize_for_authorization(&file).unwrap();
    state.authorized_paths.record_for_open(canonical.clone());

    let asked = open_file_from_path(&state, &canonical).expect("answer");
    assert_eq!(asked.mode, FileOpenMode::LargeFileConfirm);
    assert_eq!(state.authorized_paths.pending_open_len(), 1);

    let opened = open_file_confirmed_from_path(&state, &canonical)
        .expect("the grant the question left authorizes the open");
    assert!(opened.doc.is_some());
}

// The confirm is a question asked before a read. A file of that size that is
// already open answers as what it is shown as: a large file.
#[test]
fn a_large_file_that_is_already_open_answers_as_a_large_file() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = state.notes_root().join("open.log");
    sparse_text_file(&file, SIXTY_MB);
    let canonical = canonicalize_for_authorization(&file).unwrap();

    let first = open_file_confirmed_from_path(&state, &canonical).expect("first open");
    let first_id = first.doc.expect("row").id;

    let again = open_file_confirmed_from_path(&state, &canonical).expect("second open");
    assert_eq!(again.mode, FileOpenMode::LargeFile);
    assert_eq!(again.doc.expect("same row").id, first_id);
}

// The read that fails is named by a code the frontend words, never by the
// operating system's sentence.
#[cfg(unix)]
#[test]
fn a_file_without_read_permission_answers_with_the_read_code() {
    use jotra_tauri_lib::commands::buffer::ERR_READ_PERMISSION_DENIED;
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = state.notes_root().join("locked.txt");
    std::fs::write(&file, "secret").unwrap();
    let canonical = canonicalize_for_authorization(&file).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&file).is_ok() {
        // Running as root reads through the mode; there is nothing to assert.
        return;
    }

    let error = open_file_from_path(&state, &canonical).expect_err("cannot be read");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

    assert!(
        error.starts_with(&format!("{ERR_READ_PERMISSION_DENIED}: ")),
        "the failure leads with its code: {error}"
    );
}

// A path no folder and no gesture authorizes answers with a code the frontend
// words. A path that does not resolve answers with the same string, so the
// answer says nothing about what is on disk outside the folders.
#[test]
fn an_open_nothing_authorizes_answers_with_its_code_whether_or_not_the_file_is_there() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let outside = dir.path().join("elsewhere");
    std::fs::create_dir_all(&outside).unwrap();
    let there = outside.join("there.txt");
    std::fs::write(&there, "text").unwrap();
    let missing = outside.join("missing.txt");

    let mut answers = Vec::new();
    for path in [&there, &missing] {
        let raw = path.to_string_lossy();
        let error = open_file_from_path(&state, &raw).expect_err("nothing authorizes it");
        assert!(
            error.starts_with(&format!("{ERR_OPEN_NOT_AUTHORIZED}: ")),
            "the failure leads with its code: {error}"
        );
        let confirmed =
            open_file_confirmed_from_path(&state, &raw).expect_err("nor the confirmed open");
        assert_eq!(confirmed, error);
        answers.push(error);
    }
    assert_eq!(answers[0], answers[1]);
}

// The question is asked before a read. A file of that size a tab already shows
// was read, so a plain open answers that tab as the large file it is shown as.
#[test]
fn a_confirm_tier_file_a_tab_shows_answers_that_tab() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = state.notes_root().join("shown.log");
    sparse_text_file(&file, SIXTY_MB);
    let canonical = canonicalize_for_authorization(&file).unwrap();
    let first = open_file_confirmed_from_path(&state, &canonical).expect("open after Open");
    let first_id = first.doc.expect("row").id;

    let again = open_file_from_path(&state, &canonical).expect("open again");

    assert_eq!(again.mode, FileOpenMode::LargeFile);
    assert_eq!(again.size_bytes, SIXTY_MB);
    assert_eq!(again.doc.expect("the tab's row").id, first_id);
}

// The frontend finds an open tab by the path it was asked for. A path that
// spells the same file another way reaches Rust, which answers the tab too.
#[cfg(unix)]
#[test]
fn a_link_to_a_confirm_tier_file_a_tab_shows_answers_that_tab() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = state.notes_root().join("target.log");
    sparse_text_file(&file, SIXTY_MB);
    let canonical = canonicalize_for_authorization(&file).unwrap();
    let first_id = open_file_confirmed_from_path(&state, &canonical)
        .expect("open after Open")
        .doc
        .expect("row")
        .id;
    let link = state.notes_root().join("link.log");
    std::os::unix::fs::symlink(&file, &link).unwrap();

    let again = open_file_from_path(&state, &link.to_string_lossy()).expect("open by the link");

    assert_eq!(again.mode, FileOpenMode::LargeFile);
    assert_eq!(again.doc.expect("the tab's row").id, first_id);
}

// Answering the tab reads the file again, which a file past the limit must not
// cost: it stays refused even with a tab open on it.
#[test]
fn a_file_in_a_tab_that_grew_past_the_limit_is_still_refused() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = state.notes_root().join("growing.log");
    sparse_text_file(&file, SIXTY_MB);
    let canonical = canonicalize_for_authorization(&file).unwrap();
    open_file_confirmed_from_path(&state, &canonical).expect("open after Open");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_len(THRESHOLD_MAX_BYTES + 1)
        .unwrap();

    let again = open_file_from_path(&state, &canonical).expect("an answer");

    assert!(matches!(again.mode, FileOpenMode::Refused { .. }));
    assert!(again.doc.is_none());
}

/// A short text file in the notes folder, opened and closed again.
fn closed_file(state: &AppState, name: &str) -> (std::path::PathBuf, String) {
    let file = state.notes_root().join(name);
    std::fs::write(&file, "a line of a log\n").unwrap();
    let canonical = canonicalize_for_authorization(&file).unwrap();
    let id = open_file_from_path(state, &canonical)
        .expect("open")
        .doc
        .expect("row")
        .id;
    close_buffer_inner(state, &id).expect("close");
    (file, id)
}

fn grow(file: &std::path::Path, size: u64) {
    std::fs::OpenOptions::new()
        .write(true)
        .open(file)
        .unwrap()
        .set_len(size)
        .unwrap();
}

fn status_of(state: &AppState, id: &str) -> BufferStatus {
    state.store.lock().unwrap().get(id).unwrap().status
}

// Reopening a closed file reads it. A file that grew past 50 MiB while it was
// closed is asked about first, and stays closed until the person says Open.
#[test]
fn a_closed_file_that_grew_past_fifty_mib_is_asked_about_before_it_reopens() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (file, id) = closed_file(&state, "grew.log");
    sparse_text_file(&file, SIXTY_MB);

    let asked = restore_buffer_inner(&state, &id).expect("an answer");

    assert_eq!(asked.mode, FileOpenMode::LargeFileConfirm);
    assert_eq!(asked.size_bytes, SIXTY_MB);
    assert!(asked.doc.is_none());
    assert_eq!(status_of(&state, &id), BufferStatus::History);

    let reopened = restore_buffer_confirmed_inner(&state, &id).expect("reopen after Open");

    assert_eq!(reopened.mode, FileOpenMode::LargeFile);
    assert_eq!(reopened.size_bytes, SIXTY_MB);
    let doc = reopened.doc.expect("the row");
    assert_eq!(doc.id, id);
    // The editor reads its tier off the row, so the row carries the size the
    // file has now rather than the size it had when it was closed.
    assert_eq!(doc.size_bytes, SIXTY_MB);
    assert_eq!(size_of(&state, &id), SIXTY_MB);
    assert_eq!(status_of(&state, &id), BufferStatus::Active);
}

#[test]
fn a_closed_file_that_grew_past_the_limit_stays_closed() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (file, id) = closed_file(&state, "huge.log");
    grow(&file, THRESHOLD_MAX_BYTES + 1);

    for answer in [
        restore_buffer_inner(&state, &id).expect("an answer"),
        restore_buffer_confirmed_inner(&state, &id).expect("an answer after Open"),
    ] {
        let FileOpenMode::Refused { reason } = &answer.mode else {
            panic!("expected a refusal, got {:?}", answer.mode);
        };
        assert!(
            reason.starts_with(&format!("{ERR_OPEN_TOO_LARGE}: ")),
            "{reason}"
        );
        assert_eq!(answer.size_bytes, THRESHOLD_MAX_BYTES + 1);
        assert!(answer.doc.is_none());
    }
    assert_eq!(status_of(&state, &id), BufferStatus::History);
}

#[test]
fn a_closed_file_of_ordinary_size_reopens_at_once() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (_file, id) = closed_file(&state, "small.log");

    let reopened = restore_buffer_inner(&state, &id).expect("reopen");

    assert_eq!(reopened.mode, FileOpenMode::Normal);
    assert_eq!(reopened.doc.expect("the row").id, id);
    assert_eq!(status_of(&state, &id), BufferStatus::Active);
}

// Nothing is there to measure, so nothing is asked: the tab reopens and its
// read says the file is gone, as it did before.
#[test]
fn a_closed_file_that_is_gone_reopens_without_a_question() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (file, id) = closed_file(&state, "gone.log");
    std::fs::remove_file(&file).unwrap();

    let reopened = restore_buffer_inner(&state, &id).expect("reopen");

    assert_eq!(reopened.doc.expect("the row").id, id);
    assert_eq!(status_of(&state, &id), BufferStatus::Active);
}

fn size_of(state: &AppState, id: &str) -> u64 {
    state.store.lock().unwrap().get(id).unwrap().size_bytes
}

fn updated_at_of(state: &AppState, id: &str) -> chrono::DateTime<chrono::Utc> {
    state.store.lock().unwrap().get(id).unwrap().updated_at
}

/// A short text file in the notes folder, opened and left open, as the last
/// session left it.
fn open_tab(state: &AppState, name: &str) -> (std::path::PathBuf, String) {
    let file = state.notes_root().join(name);
    std::fs::write(&file, "a line of a log\n").unwrap();
    let canonical = canonicalize_for_authorization(&file).unwrap();
    let id = open_file_from_path(state, &canonical)
        .expect("open")
        .doc
        .expect("row")
        .id;
    (file, id)
}

// A file can change size while Jotra is closed. The launch measures each tab it
// restores before anything reads it, and the row it hands the editor carries
// the size the file has now: the editor's tier and the index both read it off
// the row. A stat is not a read, so the stamp a read leaves is not moved.
#[test]
fn a_tab_restored_at_launch_carries_the_size_its_file_has_now() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (file, id) = open_tab(&state, "grew.log");
    let stamped = updated_at_of(&state, &id);
    grow(&file, SIXTY_MB);

    let restored = list_active_buffers_inner(&state).expect("the tabs");

    let row = restored.iter().find(|doc| doc.id == id).expect("the tab");
    assert_eq!(row.size_bytes, SIXTY_MB);
    assert_eq!(size_of(&state, &id), SIXTY_MB);
    assert_eq!(updated_at_of(&state, &id), stamped);
}

// A tab whose file is gone has nothing to measure. It is listed at the size
// on record, so a tab over 50 MiB stays unread rather than being read as soon
// as its file is back.
#[test]
fn a_restored_tab_whose_file_is_gone_is_listed_at_the_size_on_record() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (file, id) = open_tab(&state, "gone.log");
    grow(&file, SIXTY_MB);
    list_active_buffers_inner(&state).expect("a launch that measured it");
    std::fs::remove_file(&file).unwrap();

    let restored = list_active_buffers_inner(&state).expect("the tabs");

    let row = restored.iter().find(|doc| doc.id == id).expect("the tab");
    assert_eq!(row.size_bytes, SIXTY_MB);
    assert_eq!(size_of(&state, &id), SIXTY_MB);
}

// Showing that tab while its file is gone says so and leaves it unread; once
// the file is back, the open measures it and asks before anything is read.
#[test]
fn a_restored_tab_whose_file_comes_back_is_asked_about_before_it_is_read() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (file, id) = open_tab(&state, "mounted.log");
    grow(&file, SIXTY_MB);
    list_active_buffers_inner(&state).expect("a launch that measured it");
    std::fs::remove_file(&file).unwrap();
    list_active_buffers_inner(&state).expect("the launch");

    let missing = restore_buffer_inner(&state, &id).expect_err("no file to open");
    assert!(missing.starts_with(&format!("{ERR_OPEN_FILE_MISSING}: ")));
    assert_eq!(status_of(&state, &id), BufferStatus::Active);

    std::fs::File::create(&file).unwrap();
    grow(&file, SIXTY_MB);
    let asked = restore_buffer_inner(&state, &id).expect("an answer");

    assert_eq!(asked.mode, FileOpenMode::LargeFileConfirm);
    assert_eq!(asked.size_bytes, SIXTY_MB);
    assert!(asked.doc.is_none());
}

// A tab restored over 50 MiB opens the way a closed file does from History:
// the question first, then the confirmed reopen, which measures again. The tab
// was never closed, so it stays where it is and its stamp is not moved.
#[test]
fn a_restored_tab_over_fifty_mib_is_asked_about_and_opens_in_place() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (file, id) = open_tab(&state, "restored.log");
    grow(&file, SIXTY_MB);
    list_active_buffers_inner(&state).expect("the launch");
    let stamped = updated_at_of(&state, &id);

    let asked = restore_buffer_inner(&state, &id).expect("an answer");

    assert_eq!(asked.mode, FileOpenMode::LargeFileConfirm);
    assert_eq!(asked.size_bytes, SIXTY_MB);
    assert!(asked.doc.is_none());
    assert_eq!(status_of(&state, &id), BufferStatus::Active);

    let opened = restore_buffer_confirmed_inner(&state, &id).expect("open after Open");

    assert_eq!(opened.mode, FileOpenMode::LargeFile);
    let doc = opened.doc.expect("the row");
    assert_eq!(doc.id, id);
    assert_eq!(doc.size_bytes, SIXTY_MB);
    assert_eq!(status_of(&state, &id), BufferStatus::Active);
    assert_eq!(updated_at_of(&state, &id), stamped);
}

// Past the size Jotra opens, the tab stays, refused: it is a tab the last
// session left, and closing it is the person's call.
#[test]
fn a_restored_tab_past_the_limit_is_refused_and_keeps_its_tab() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (file, id) = open_tab(&state, "huge.log");
    grow(&file, THRESHOLD_MAX_BYTES + 1);
    list_active_buffers_inner(&state).expect("the launch");

    for answer in [
        restore_buffer_inner(&state, &id).expect("an answer"),
        restore_buffer_confirmed_inner(&state, &id).expect("an answer after Open"),
    ] {
        let FileOpenMode::Refused { reason } = &answer.mode else {
            panic!("expected a refusal, got {:?}", answer.mode);
        };
        assert!(
            reason.starts_with(&format!("{ERR_OPEN_TOO_LARGE}: ")),
            "{reason}"
        );
        assert!(answer.doc.is_none());
    }
    assert_eq!(status_of(&state, &id), BufferStatus::Active);
}

// A path in a folder Jotra opens from on its own, with nothing at it, says so:
// a link written before its note is an everyday thing, and telling the person
// to use File > Open File for a file that is not there cannot work. Both entry
// points answer the same.
#[test]
fn a_missing_file_inside_the_notes_folder_answers_that_it_is_missing() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();

    for path in [
        notes.join("spec.md"),
        notes.join("new").join("dir").join("x.md"),
    ] {
        let raw = path.to_string_lossy();
        let error = open_file_from_path(&state, &raw).expect_err("nothing is there");
        assert!(
            error.starts_with("ERR_OPEN_FILE_MISSING: "),
            "the failure leads with its code: {error}"
        );
        let confirmed =
            open_file_confirmed_from_path(&state, &raw).expect_err("nor for the confirmed open");
        assert_eq!(confirmed, error);
    }
}

// Containment is decided on the resolved path, so a `..` out of the notes
// folder answers as any path outside it does, and says nothing about whether
// the file is there.
#[test]
fn a_missing_file_reached_through_dot_dot_answers_not_authorized() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    std::fs::create_dir_all(dir.path().join("elsewhere")).unwrap();
    let escape = state
        .notes_root()
        .join("..")
        .join("elsewhere")
        .join("missing.txt");

    let error = open_file_from_path(&state, &escape.to_string_lossy()).expect_err("outside");

    assert!(
        error.starts_with(&format!("{ERR_OPEN_NOT_AUTHORIZED}: ")),
        "{error}"
    );
}

// A link inside the notes folder to a folder outside it is resolved before the
// check, so a missing file under it is outside too.
#[cfg(unix)]
#[test]
fn a_missing_file_under_a_link_out_of_the_notes_folder_answers_not_authorized() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let outside = dir.path().join("elsewhere");
    std::fs::create_dir_all(&outside).unwrap();
    let link = state.notes_root().join("linked");
    std::os::unix::fs::symlink(&outside, &link).unwrap();

    let error = open_file_from_path(&state, &link.join("missing.txt").to_string_lossy())
        .expect_err("outside");

    assert!(
        error.starts_with(&format!("{ERR_OPEN_NOT_AUTHORIZED}: ")),
        "{error}"
    );
}

fn is_followed(state: &AppState, id: &str) -> bool {
    state.source_records.lock().unwrap().contains_key(id)
}

// A file the launch measured under the size Jotra opens can grow past it before
// its tab is shown, or while it is open. The read measures it first and reads
// none of it: the answer is the refusal's code, and the row records the size
// found, so the editor states it and the reads that go by the row's size
// leave the file alone. The reload after a change outside Jotra is this same
// read. A stat is not a read, so the stamp a read leaves is not moved.
#[test]
fn a_tab_whose_file_grew_past_the_limit_is_measured_by_its_read_and_not_read() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (file, id) = open_tab(&state, "grown.log");
    list_active_buffers_inner(&state).expect("the launch");
    let stamped = updated_at_of(&state, &id);
    grow(&file, THRESHOLD_MAX_BYTES + 1);

    let error = match read_buffer_content_inner(&state, &id) {
        Ok(bytes) => panic!("the read handed over {} bytes", bytes.len()),
        Err(message) => message,
    };

    assert!(
        error.starts_with(&format!("{ERR_OPEN_TOO_LARGE}: ")),
        "{error}"
    );
    assert_eq!(size_of(&state, &id), THRESHOLD_MAX_BYTES + 1);
    assert_eq!(updated_at_of(&state, &id), stamped);
}

// The frontend finds a tab by the path it was asked for, so a link to a file
// a tab restored at launch shows reaches Rust. The answer is that tab's row
// and nothing reads the file, nor follows it again: the tab's own open
// measures it and asks.
#[cfg(unix)]
#[test]
fn a_link_to_a_file_a_restored_tab_shows_answers_the_tab_and_reads_nothing() {
    use jotra_core::notes::line_ending::LineEnding;
    let line_ending_of =
        |state: &AppState, id: &str| state.store.lock().unwrap().get(id).unwrap().line_ending;
    let dir = TempDir::new().unwrap();
    let (file, id) = {
        let last_session = make_state(&dir);
        open_tab(&last_session, "restored.log")
    };
    let state = make_state(&dir);
    // Its endings changed with it, which a read would follow onto the row.
    sparse_file_of(
        &file,
        b"2026-10-13 10:30:00 INFO a line of a log\r\n",
        SIXTY_MB,
    );
    list_active_buffers_inner(&state).expect("the launch");
    assert_eq!(line_ending_of(&state, &id), LineEnding::Lf);
    state.source_records.lock().unwrap().clear();
    let link = state.notes_root().join("link.log");
    std::os::unix::fs::symlink(&file, &link).unwrap();

    let answer = open_file_from_path(&state, &link.to_string_lossy()).expect("an answer");

    assert_eq!(answer.mode, FileOpenMode::LargeFile);
    assert_eq!(answer.doc.expect("the tab's row").id, id);
    assert_eq!(line_ending_of(&state, &id), LineEnding::Lf);
    assert!(!is_followed(&state, &id));
}

// A path that holds a folder holds no file to measure: the row keeps the size
// on record rather than taking the folder's.
#[test]
fn a_closed_file_whose_path_is_now_a_folder_keeps_its_recorded_size() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (file, id) = closed_file(&state, "was-a-file.log");
    let recorded = size_of(&state, &id);
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    for index in 0..8 {
        std::fs::write(file.join(format!("{index}.txt")), "x").unwrap();
    }

    restore_buffer_inner(&state, &id).expect("an answer");

    assert_eq!(size_of(&state, &id), recorded);
}

// A tab restored at launch is followed from the launch on. Its open after Open
// does not follow it again: on a volume with no file id, naming the file means
// reading all of it.
#[test]
fn opening_a_tab_restored_at_launch_does_not_follow_its_file_again() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (file, id) = open_tab(&state, "restored.log");
    grow(&file, SIXTY_MB);
    list_active_buffers_inner(&state).expect("the launch");
    assert!(is_followed(&state, &id));
    state.source_records.lock().unwrap().clear();

    restore_buffer_confirmed_inner(&state, &id).expect("open after Open");

    assert!(!is_followed(&state, &id));
}

// Closing a tab stops following its file, so reopening it from History starts
// again.
#[test]
fn a_file_reopened_from_history_is_followed_again() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (_file, id) = closed_file(&state, "closed.log");
    assert!(!is_followed(&state, &id));

    restore_buffer_inner(&state, &id).expect("reopen");

    assert!(is_followed(&state, &id));
}

/// A `jotra` request for `paths`, with a line for some of them and a wait.
fn cli_request(
    paths: &[&str],
    lines: &[(&str, u32)],
    wait: Option<&str>,
) -> jotra_core::instance::OpenRequest {
    jotra_core::instance::OpenRequest {
        paths: paths.iter().map(|path| path.to_string()).collect(),
        sent_at_ms: 0,
        lines: lines
            .iter()
            .map(|(path, line)| (path.to_string(), *line))
            .collect(),
        wait: wait.map(str::to_string),
        links: Vec::new(),
        context: None,
        review: None,
        rewrite: None,
    }
}

#[test]
fn a_request_parked_before_the_frontend_is_ready_keeps_each_line_beside_its_file() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = state.notes_root().join("Plan.md");
    std::fs::write(&file, "one\ntwo\n").unwrap();
    let missing = state.notes_root().join("Gone.md");
    let (file, missing) = (file.to_string_lossy(), missing.to_string_lossy());
    let request = cli_request(&[&missing, &file], &[(&missing, 3), (&file, 7)], None);

    assert_eq!(
        jotra_tauri_lib::instance::route_forwarded(&state, &request),
        None
    );
    let canonical = canonicalize_for_authorization(std::path::Path::new(&*file)).unwrap();
    assert_eq!(
        *state.pending_opens.lock().unwrap(),
        vec![canonical.clone()]
    );
    assert_eq!(
        state
            .pending_lines
            .lock()
            .unwrap()
            .iter()
            .map(|(path, line)| (path.clone(), *line))
            .collect::<Vec<_>>(),
        vec![(canonical, 7)]
    );
}

#[test]
fn a_waiting_command_is_answered_when_the_tab_it_opened_closes() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    state
        .frontend_ready
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let file = state.notes_root().join("COMMIT_EDITMSG");
    std::fs::write(&file, "message\n").unwrap();
    let marker = jotra_storage::instance::create_wait_marker(&state.jotra_dir, "t1").unwrap();
    let request = cli_request(&[&file.to_string_lossy()], &[], Some("t1"));

    let opens = jotra_tauri_lib::instance::route_forwarded(&state, &request).expect("opens");
    let opened = open_file_from_path(&state, &opens.paths[0]).expect("open");
    let id = opened.doc.expect("a tab").id;
    assert!(marker.exists(), "the tab is still open");

    close_buffer_inner(&state, &id).expect("close");
    assert!(!marker.exists(), "closing the tab answers the wait");
}

#[test]
fn a_waiting_command_whose_files_cannot_open_is_answered_at_once() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let marker = jotra_storage::instance::create_wait_marker(&state.jotra_dir, "t2").unwrap();
    let missing = state.notes_root().join("Gone.md");
    let request = cli_request(&[&missing.to_string_lossy()], &[], Some("t2"));

    assert_eq!(
        jotra_tauri_lib::instance::route_forwarded(&state, &request),
        None
    );
    assert!(!marker.exists());
}

#[test]
fn a_waiting_command_is_answered_when_the_window_opens_no_tab_for_its_file() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    state
        .frontend_ready
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let file = state.notes_root().join("export.log");
    std::fs::write(&file, "line\n").unwrap();
    let marker = jotra_storage::instance::create_wait_marker(&state.jotra_dir, "t3").unwrap();
    let request = cli_request(&[&file.to_string_lossy()], &[], Some("t3"));

    let opens = jotra_tauri_lib::instance::route_forwarded(&state, &request).expect("opens");
    assert!(marker.exists(), "nothing has answered the window yet");

    jotra_tauri_lib::instance::tabs_not_opened(&state, &opens.paths);
    assert!(!marker.exists(), "a file that got no tab answers the wait");
}

#[test]
fn a_file_a_tab_already_shows_keeps_its_wait_when_another_open_of_it_is_declined() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    state
        .frontend_ready
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let file = state.notes_root().join("Plan.md");
    std::fs::write(&file, "plan\n").unwrap();
    let marker = jotra_storage::instance::create_wait_marker(&state.jotra_dir, "t4").unwrap();
    let request = cli_request(&[&file.to_string_lossy()], &[], Some("t4"));
    let opens = jotra_tauri_lib::instance::route_forwarded(&state, &request).expect("opens");
    let id = open_file_from_path(&state, &opens.paths[0])
        .expect("open")
        .doc
        .expect("a tab")
        .id;

    jotra_tauri_lib::instance::tabs_not_opened(&state, &opens.paths);
    assert!(
        marker.exists(),
        "the tab showing the file still holds the wait"
    );

    close_buffer_inner(&state, &id).expect("close");
    assert!(!marker.exists());
}

#[test]
fn a_waiting_command_is_answered_when_its_renamed_tab_closes() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    state
        .frontend_ready
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let file = state.notes_root().join("Draft.md");
    std::fs::write(&file, "draft\n").unwrap();
    let marker = jotra_storage::instance::create_wait_marker(&state.jotra_dir, "t5").unwrap();
    let request = cli_request(&[&file.to_string_lossy()], &[], Some("t5"));
    let opens = jotra_tauri_lib::instance::route_forwarded(&state, &request).expect("opens");
    let id = open_file_from_path(&state, &opens.paths[0])
        .expect("open")
        .doc
        .expect("a tab")
        .id;

    let renamed =
        jotra_tauri_lib::commands::notes::rename_note_inner(&state, &id, "Final").expect("rename");
    assert!(renamed
        .source_path
        .as_deref()
        .is_some_and(|path| path.ends_with("Final.md")));
    assert!(marker.exists(), "the renamed tab is still open");

    close_buffer_inner(&state, &id).expect("close");
    assert!(!marker.exists(), "closing the renamed tab answers the wait");
}

/// `name` beside the notes folder, made, and its path as Jotra spells it once
/// it is open.
fn folder_beside(dir: &TempDir, name: &str) -> String {
    let folder = dir.path().join(name);
    std::fs::create_dir_all(&folder).unwrap();
    spelled(&folder)
}

fn spelled(path: &std::path::Path) -> String {
    jotra_tauri_lib::security::canonicalize_root(path)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn opened_folder(state: &AppState) -> Option<String> {
    state
        .workspace_root
        .lock()
        .unwrap()
        .as_ref()
        .map(|root| root.to_string_lossy().into_owned())
}

/// What the bus says about the opened folder from here on.
fn folder_changes(state: &AppState) -> std::sync::mpsc::Receiver<Option<String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    state.event_bus.subscribe(move |event| {
        if let jotra_core::events::bus::JotraEvent::WorkspaceRootChanged { root } = event {
            let _ = tx.send(root.clone());
        }
    });
    rx
}

// `jotra .` on Windows and Linux: the second launch hands the folder over and
// the running app opens it. Nothing waits for the frontend as a file does, and
// a folder takes no grant to open it as a file.
#[test]
fn a_forwarded_folder_opens_and_parks_nothing() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let folder = folder_beside(&dir, "project");
    let heard = folder_changes(&state);

    let now =
        jotra_tauri_lib::instance::route_forwarded(&state, &cli_request(&[&folder], &[], None));

    assert_eq!(now, None, "there is no file to tell the frontend about");
    assert_eq!(opened_folder(&state), Some(folder.clone()));
    assert_eq!(heard.try_iter().collect::<Vec<_>>(), [Some(folder)]);
    assert!(state.pending_opens.lock().unwrap().is_empty());
    assert_eq!(state.authorized_paths.pending_open_len(), 0);
}

#[test]
fn a_folder_forwarded_with_files_opens_and_the_files_go_their_own_way() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let folder = folder_beside(&dir, "project");
    let elsewhere = folder_beside(&dir, "elsewhere");
    let file = std::path::Path::new(&elsewhere).join("Plan.md");
    std::fs::write(&file, "one\ntwo\n").unwrap();
    let file = spelled(&file);
    let request = cli_request(&[&folder, &file], &[(&file, 2)], None);

    assert_eq!(
        jotra_tauri_lib::instance::route_forwarded(&state, &request),
        None
    );
    assert_eq!(opened_folder(&state), Some(folder.clone()));
    assert_eq!(*state.pending_opens.lock().unwrap(), vec![file.clone()]);

    state
        .frontend_ready
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let now = jotra_tauri_lib::instance::route_forwarded(&state, &request).expect("the file");
    assert_eq!(now.paths, vec![file.clone()]);
    assert_eq!(now.lines.get(&file), Some(&2));
    assert!(open_file_from_path(&state, &file)
        .expect("the file opens")
        .doc
        .is_some());
}

#[test]
fn the_last_of_several_forwarded_folders_is_the_one_opened() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (first, last) = (folder_beside(&dir, "first"), folder_beside(&dir, "last"));
    let heard = folder_changes(&state);

    jotra_tauri_lib::instance::route_forwarded(&state, &cli_request(&[&first, &last], &[], None));

    assert_eq!(opened_folder(&state), Some(last.clone()));
    assert_eq!(
        heard.try_iter().collect::<Vec<_>>(),
        [Some(last)],
        "the first was opened on the way"
    );
}

#[test]
fn a_forwarded_folder_that_is_gone_leaves_the_open_one() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let open = folder_beside(&dir, "open");
    jotra_tauri_lib::instance::route_forwarded(&state, &cli_request(&[&open], &[], None));
    let gone = folder_beside(&dir, "gone");
    std::fs::remove_dir(&gone).unwrap();
    let heard = folder_changes(&state);

    let now = jotra_tauri_lib::instance::route_forwarded(&state, &cli_request(&[&gone], &[], None));

    assert_eq!(now, None);
    assert_eq!(opened_folder(&state), Some(open));
    assert_eq!(heard.try_iter().next(), None);
    assert!(state.pending_opens.lock().unwrap().is_empty());
}

#[test]
fn a_forwarded_folder_the_settings_cannot_record_leaves_the_files_to_open() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let folder = folder_beside(&dir, "project");
    let file = std::path::Path::new(&folder).join("Plan.md");
    std::fs::write(&file, "plan\n").unwrap();
    let file = spelled(&file);
    // A folder where config.toml goes, so nothing can be written to it.
    std::fs::create_dir_all(state.jotra_dir.join("config.toml").join("held")).unwrap();

    jotra_tauri_lib::instance::route_forwarded(&state, &cli_request(&[&folder, &file], &[], None));

    assert_eq!(opened_folder(&state), None);
    assert_eq!(*state.pending_opens.lock().unwrap(), vec![file]);
}

/// Forwards `folder`, which is on a share that stopped answering, on a thread
/// of its own, and comes back once it waits for that share.
fn forward_from_a_silent_share<'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    state: &'scope AppState,
    folder: &'scope str,
    share: &StoppedShare,
) -> std::thread::ScopedJoinHandle<'scope, ()> {
    let forwarding = scope.spawn(move || {
        jotra_tauri_lib::instance::route_forwarded(state, &cli_request(&[folder], &[], None));
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while share.waiting() == 0 {
        assert!(std::time::Instant::now() < deadline, "nothing asked it");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    forwarding
}

fn stop_answering(folder: &str) -> StoppedShare {
    lookup::stop_answering(std::path::Path::new(folder))
}

// A request whose folder is silent holds up none behind it, so it can be ready
// last. Asking for the folder that is open already is asking for one, too.
#[test]
fn a_forwarded_folder_that_answers_late_leaves_the_one_asked_for_after_it() {
    let dir = TempDir::new().unwrap();
    let (share, here) = (folder_beside(&dir, "share"), folder_beside(&dir, "here"));
    for is_open_already in [false, true] {
        let state = make_state(&dir);
        if is_open_already {
            hold_workspace_root(&state, std::path::Path::new(&here)).expect("open");
        }
        let stopped = stop_answering(&share);

        std::thread::scope(|scope| {
            forward_from_a_silent_share(scope, &state, &share, &stopped);
            jotra_tauri_lib::instance::route_forwarded(&state, &cli_request(&[&here], &[], None));
            drop(stopped);
        });

        assert_eq!(opened_folder(&state).as_ref(), Some(&here));
    }
}

#[test]
fn a_forwarded_folder_that_answers_late_leaves_what_the_person_did_since() {
    let dir = TempDir::new().unwrap();
    let (share, saved) = (folder_beside(&dir, "share"), folder_beside(&dir, "saved"));
    for picked in [Some(folder_beside(&dir, "picked")), None] {
        let state = make_state(&dir);
        hold_workspace_root(&state, std::path::Path::new(&saved)).expect("open");
        let stopped = stop_answering(&share);

        std::thread::scope(|scope| {
            forward_from_a_silent_share(scope, &state, &share, &stopped);
            match &picked {
                Some(folder) => hold_workspace_root(&state, folder.as_ref()).map(drop),
                None => clear_workspace_root_inner(&state),
            }
            .expect("in the window");
            drop(stopped);
        });

        assert_eq!(opened_folder(&state), picked);
    }
}

// The open picked in the window waits here for the file-name index, with its
// folder in the settings and not open yet.
#[test]
fn a_forwarded_folder_that_answers_late_leaves_the_one_being_opened() {
    let dir = TempDir::new().unwrap();
    let (share, picked) = (folder_beside(&dir, "share"), folder_beside(&dir, "picked"));
    let state = make_state(&dir);
    let stopped = stop_answering(&share);

    std::thread::scope(|scope| {
        forward_from_a_silent_share(scope, &state, &share, &stopped);
        let index = state.workspace_index.write().unwrap();
        let picking = scope.spawn(|| hold_workspace_root(&state, picked.as_ref()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while state.config.lock().unwrap().workspace.root.is_none() {
            assert!(std::time::Instant::now() < deadline, "it never began");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        drop(stopped);
        std::thread::sleep(std::time::Duration::from_millis(200));
        drop(index);
        picking.join().expect("the pick").expect("open");
    });

    assert_eq!(opened_folder(&state), Some(picked));
}

#[test]
fn of_two_forwarded_folders_that_answer_late_the_one_asked_for_last_stays_open() {
    let dir = TempDir::new().unwrap();
    let (first, last) = (folder_beside(&dir, "first"), folder_beside(&dir, "last"));
    for answers_first in [&first, &last] {
        let state = make_state(&dir);
        let silent = [stop_answering(&first), stop_answering(&last)];

        std::thread::scope(|scope| {
            let forwarding = [
                forward_from_a_silent_share(scope, &state, &first, &silent[0]),
                forward_from_a_silent_share(scope, &state, &last, &silent[1]),
            ];
            let mut ready: Vec<_> = silent.into_iter().zip(forwarding).collect();
            if answers_first == &last {
                ready.reverse();
            }
            for (share, forwarding) in ready {
                drop(share);
                forwarding.join().expect("it was routed");
            }
        });

        assert_eq!(opened_folder(&state).as_ref(), Some(&last));
    }
}

// Handing over the folder that is open already is asking to see it, so the
// window is told again.
#[test]
fn a_forwarded_folder_that_is_open_already_is_said_again() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let folder = folder_beside(&dir, "project");
    let request = cli_request(&[&folder], &[], None);
    jotra_tauri_lib::instance::route_forwarded(&state, &request);
    let heard = folder_changes(&state);

    jotra_tauri_lib::instance::route_forwarded(&state, &request);

    assert_eq!(opened_folder(&state), Some(folder.clone()));
    assert_eq!(heard.try_iter().collect::<Vec<_>>(), [Some(folder)]);
}

#[test]
fn a_forwarded_folder_inside_the_notes_folder_opens_and_the_notes_folder_stays() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    std::fs::create_dir(notes.join("Projects")).unwrap();
    let folder = spelled(&notes.join("Projects"));

    jotra_tauri_lib::instance::route_forwarded(&state, &cli_request(&[&folder], &[], None));

    assert_eq!(opened_folder(&state), Some(folder));
    assert_eq!(state.notes_root(), notes);
}

// The window hears what came before it was there once, and a page that loads
// again is told nothing twice.
#[test]
fn a_folder_and_a_file_forwarded_before_the_frontend_is_ready_reach_it_once() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let folder = folder_beside(&dir, "project");
    let file = std::path::Path::new(&folder).join("Plan.md");
    std::fs::write(&file, "plan\n").unwrap();
    let file = spelled(&file);
    jotra_tauri_lib::instance::route_forwarded(&state, &cli_request(&[&folder, &file], &[], None));
    let heard = folder_changes(&state);

    assert_eq!(mark_frontend_ready(&state), [file]);
    assert_eq!(heard.try_iter().collect::<Vec<_>>(), [Some(folder)]);

    assert!(mark_frontend_ready(&state).is_empty());
    assert_eq!(heard.try_iter().next(), None);
}

// With no config.toml the next launch asks its question again, so a folder that
// arrives under the question is written by the answer.
#[test]
fn a_folder_forwarded_under_the_first_question_is_saved_with_its_answer() {
    let dir = TempDir::new().unwrap();
    let state = AppStateBuilder::new(dir.path()).first_launch().build();
    let folder = folder_beside(&dir, "project");

    jotra_tauri_lib::instance::route_forwarded(&state, &cli_request(&[&folder], &[], None));

    assert_eq!(opened_folder(&state), Some(folder.clone()));
    assert!(!state.jotra_dir.join("config.toml").exists());

    finish_first_run_inner(&state, FileExtension::Txt, &[]).expect("the answer");
    let saved = state.config_store.read().expect("read config back");
    assert_eq!(saved.workspace.root, Some(folder));
}

// A folder opens no tab, so there is no tab whose close would answer.
#[test]
fn a_waiting_command_that_names_only_a_folder_is_answered_at_once() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let folder = folder_beside(&dir, "project");
    let marker = jotra_storage::instance::create_wait_marker(&state.jotra_dir, "t6").unwrap();

    jotra_tauri_lib::instance::route_forwarded(&state, &cli_request(&[&folder], &[], Some("t6")));

    assert_eq!(opened_folder(&state), Some(folder));
    assert!(!marker.exists());
}

// The whole way of a second launch on Windows and Linux, from its arguments to
// the running app, with nothing but the process boundary left out.
#[test]
fn a_second_launch_hands_over_its_files_and_the_last_folder_it_was_given() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (first, last) = (folder_beside(&dir, "first"), folder_beside(&dir, "last"));
    let file = std::path::Path::new(&first).join("Plan.md");
    std::fs::write(&file, "plan\n").unwrap();
    let file = spelled(&file);

    let paths = jotra_tauri_lib::instance::launch_paths(
        ["--login", &first, &file, &last]
            .into_iter()
            .map(std::ffi::OsString::from),
    );
    assert_eq!(paths, vec![file.clone(), last.clone()]);

    let handed: Vec<&str> = paths.iter().map(String::as_str).collect();
    jotra_tauri_lib::instance::route_forwarded(&state, &cli_request(&handed, &[], None));
    assert_eq!(opened_folder(&state), Some(last));
    assert_eq!(*state.pending_opens.lock().unwrap(), vec![file]);
}
