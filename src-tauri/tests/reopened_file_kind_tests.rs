//! A closed file whose bytes became text while it was closed, or text bytes,
//! comes back as what it is now, through the real commands.

#[path = "support/app_state.rs"]
mod app_state;

use app_state::AppStateBuilder;
use std::path::Path;

use jotra_core::file_ops::FileOpenMode;
use jotra_core::notes::line_ending::LineEnding;
use jotra_core::text_encoding::TextEncoding;
use jotra_tauri_lib::commands::buffer::{
    close_buffer_inner, read_buffer_content_inner, save_buffer_content_inner,
};
use jotra_tauri_lib::commands::file::{open_file_from_path, FileOpenResult};
use jotra_tauri_lib::commands::history::restore_buffer_inner;
use jotra_tauri_lib::security::canonicalize_for_authorization;
use jotra_tauri_lib::state::AppState;
use tempfile::TempDir;

fn make_state(dir: &TempDir) -> AppState {
    AppStateBuilder::new(dir.path()).build()
}

fn read(state: &AppState, id: &str) -> String {
    String::from_utf8(read_buffer_content_inner(state, id).expect("reads")).expect("UTF-8 text")
}

/// What opening the file at `path` answers.
fn answer(state: &AppState, path: &Path) -> FileOpenResult {
    let canonical = canonicalize_for_authorization(path).expect("canonical");
    state.authorized_paths.record_for_open(canonical.clone());
    open_file_from_path(state, &canonical).expect("open")
}

#[test]
fn a_file_of_bytes_written_anew_as_text_opens_as_text_when_it_is_opened_again() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("app.log");
    std::fs::write(&file, b"\0\0\0\0left by a crash\n").unwrap();
    let opened = answer(&state, &file);
    assert_eq!(opened.mode, FileOpenMode::Binary);
    let id = opened.doc.expect("the file opened").id;
    close_buffer_inner(&state, &id).expect("close");

    std::fs::write(&file, "started\r\n").unwrap();
    let again = answer(&state, &file);

    assert_eq!(again.mode, FileOpenMode::Normal);
    let row = again.doc.expect("the closed tab comes back");
    assert_eq!(row.id, id);
    assert!(!row.read_only);
    assert_eq!(row.size_bytes, 9);
    assert_eq!(row.line_ending, LineEnding::CrLf);
    assert_eq!(
        row.encoding.map(TextEncoding::label).as_deref(),
        Some("UTF-8")
    );
    assert_eq!(read(&state, &id), "started\r\n");
    save_buffer_content_inner(&state, &id, "started\nstopped\n").expect("the text can be saved");
    assert_eq!(std::fs::read(&file).unwrap(), b"started\r\nstopped\r\n");
}

#[test]
fn a_text_file_that_holds_bytes_by_now_opens_as_a_hex_view_when_it_is_opened_again() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("data.txt");
    std::fs::write(&file, "one\n").unwrap();
    let id = answer(&state, &file).doc.expect("the file opened").id;
    close_buffer_inner(&state, &id).expect("close");

    std::fs::write(&file, b"\0\x01\xff\xfe").unwrap();
    let again = answer(&state, &file);

    assert_eq!(again.mode, FileOpenMode::Binary);
    let row = again.doc.expect("the closed tab comes back");
    assert_eq!(row.id, id);
    assert!(row.read_only);
    assert_eq!(row.encoding, None);
    assert!(read(&state, &id).starts_with("00000000  00 01 ff fe"));
}

#[test]
fn a_file_reopened_from_history_opens_as_what_it_holds_now() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("app.log");
    std::fs::write(&file, b"\0\0\0\0left by a crash\n").unwrap();
    let id = answer(&state, &file).doc.expect("the file opened").id;
    close_buffer_inner(&state, &id).expect("close");

    std::fs::write(&file, "started\n").unwrap();
    let text = restore_buffer_inner(&state, &id).expect("reopen");
    assert_eq!(text.mode, FileOpenMode::Normal);
    assert!(!text.doc.expect("the closed tab comes back").read_only);
    assert_eq!(read(&state, &id), "started\n");
    close_buffer_inner(&state, &id).expect("close");

    std::fs::write(&file, b"\0\x01\xff\xfe").unwrap();
    let bytes = restore_buffer_inner(&state, &id).expect("reopen");
    assert_eq!(bytes.mode, FileOpenMode::Binary);
    assert!(bytes.doc.expect("the closed tab comes back").read_only);
    assert!(read(&state, &id).starts_with("00000000  00 01 ff fe"));
}

#[test]
fn a_closed_log_that_shrank_comes_back_with_the_size_it_has() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("big.log");
    std::fs::write(&file, "a line\n".repeat(900_000)).unwrap();
    let opened = answer(&state, &file);
    assert_eq!(opened.mode, FileOpenMode::LargeFile);
    let id = opened.doc.expect("the file opened").id;
    close_buffer_inner(&state, &id).expect("close");

    std::fs::write(&file, "rotated\n").unwrap();
    let row = answer(&state, &file)
        .doc
        .expect("the closed tab comes back");

    assert_eq!(row.id, id);
    assert_eq!(row.size_bytes, 8);
}
