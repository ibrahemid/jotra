//! A read that fails reaches the editor as a stable code, never as an empty
//! note.
//!
//! The editor decides from the code alone whether it may mount the file: a
//! rejection it cannot tell apart from "the file is empty" is how a file that
//! is not UTF-8 opened as a blank page whose first keystroke replaced it.
//! These go through the real open and read commands, because the failure is
//! the composition of the two: the open records the file and succeeds, and
//! only the read finds the bytes it cannot hand over.

#[path = "support/app_state.rs"]
mod app_state;

use app_state::AppStateBuilder;
use std::path::Path;

use jotra_core::file_ops::FileOpenMode;
use jotra_core::hash::comparison_digest_hex;
use jotra_core::notes::line_ending::LineEnding;
use jotra_core::text_encoding::TextEncoding;
use jotra_tauri_lib::commands::buffer::{
    close_buffer_inner, list_active_buffers_inner, note_disk_state_inner,
    peek_buffer_content_inner, read_buffer_content_inner, reopen_with_encoding_inner,
    save_buffer_content_inner, NoteDiskAnswer,
};
use jotra_tauri_lib::commands::file::open_file_from_path;
use jotra_tauri_lib::commands::history::restore_buffer_inner;
use jotra_tauri_lib::security::canonicalize_for_authorization;
use jotra_tauri_lib::state::AppState;
use tempfile::TempDir;

fn make_state(dir: &TempDir) -> AppState {
    AppStateBuilder::new(dir.path()).build()
}

/// Opens `path`, taking the single-use authorization the gate wants.
fn open(state: &AppState, path: &Path) -> String {
    let canonical = canonicalize_for_authorization(path).expect("canonical");
    state.authorized_paths.record_for_open(canonical.clone());
    open_file_from_path(state, &canonical)
        .expect("open")
        .doc
        .expect("the file opened")
        .id
}

fn read_error(state: &AppState, id: &str) -> String {
    match read_buffer_content_inner(state, id) {
        Ok(bytes) => panic!(
            "the read handed over {} bytes instead of failing",
            bytes.len()
        ),
        Err(message) => message,
    }
}

#[test]
fn a_file_that_is_no_longer_utf8_fails_its_read_with_a_code() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("prices.csv");
    std::fs::write(&file, "cafe,3.50\n").unwrap();
    let id = open(&state, &file);

    // Another program saves it as Windows-1252, where 0xE9 is "é" and on its
    // own is not UTF-8. The tab is still open and reads it on the next switch
    // or launch.
    let cp1252: &[u8] = b"caf\xe9,3.50\r\nth\xe9,2.00\r\n";
    std::fs::write(&file, cp1252).unwrap();
    let error = read_error(&state, &id);

    assert!(
        error.starts_with("ERR_READ_NOT_UTF8:"),
        "the editor cannot tell this read from an empty file: {error}"
    );
    assert_eq!(
        std::fs::read(&file).unwrap(),
        cp1252,
        "a failed read must leave the file as it was"
    );
}

/// The line ending the note's row holds.
fn line_ending_of(state: &AppState, id: &str) -> LineEnding {
    state.store.lock().unwrap().get(id).unwrap().line_ending
}

#[test]
fn a_file_that_is_not_utf8_opens_in_its_own_encoding_and_reads() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("prices-1252.csv");
    let cp1252: &[u8] = b"caf\xe9,3.50\r\nth\xe9,2.00\r\n";
    std::fs::write(&file, cp1252).unwrap();

    // The open detects the encoding (ADR-049), so the tab's read hands over
    // the text rather than failing on bytes that are not UTF-8.
    let canonical = canonicalize_for_authorization(&file).expect("canonical");
    state.authorized_paths.record_for_open(canonical.clone());
    let opened = open_file_from_path(&state, &canonical).expect("a file that is not UTF-8 opens");
    assert!(
        matches!(opened.mode, FileOpenMode::Normal),
        "a text file that is not UTF-8 is not a binary or large file"
    );
    let doc = opened.doc.expect("the open carries its note");
    assert_eq!(
        doc.encoding.map(|encoding| encoding.label()).as_deref(),
        Some("windows-1252")
    );
    let bytes = read_buffer_content_inner(&state, &doc.id).expect("the file reads");

    assert_eq!(bytes, "café,3.50\r\nthé,2.00\r\n".as_bytes());
    assert_eq!(
        std::fs::read(&file).unwrap(),
        cp1252,
        "opening and reading must leave the file as it was"
    );
}

#[test]
fn a_closed_file_reopened_after_it_stopped_being_utf8_reads_in_its_new_encoding() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("menu.txt");
    std::fs::write(&file, "café, in UTF-8\n").unwrap();
    let id = open(&state, &file);
    close_buffer_inner(&state, &id).expect("close");

    let cp1252: &[u8] = b"caf\xe9, in Windows-1252\r\n";
    std::fs::write(&file, cp1252).unwrap();
    let reopened = open(&state, &file);
    let bytes = read_buffer_content_inner(&state, &reopened).expect("the reopened file reads");

    assert_eq!(reopened, id, "the closed note comes back, not a second one");
    assert_eq!(bytes, "café, in Windows-1252\r\n".as_bytes());
    assert_eq!(line_ending_of(&state, &id), LineEnding::CrLf);
    assert_eq!(
        std::fs::read(&file).unwrap(),
        cp1252,
        "reopening and reading must leave the file as it was"
    );
}

#[test]
fn a_file_converted_to_another_encoding_while_open_reads_once_reopened_in_it() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("prices.csv");
    std::fs::write(&file, "cafe,3.50\r\n").unwrap();
    let id = open(&state, &file);

    // Another program saves it as Windows-1252 while the tab holds it as
    // UTF-8: the read fails with its code, and the note is reopened in the
    // encoding the file is in now.
    std::fs::write(&file, b"caf\xe9,3.50\r\nth\xe9,2.00\r\n").unwrap();
    assert!(read_error(&state, &id).starts_with("ERR_READ_NOT_UTF8:"));
    reopen_with_encoding_inner(&state, &id, "windows-1252").expect("reopens");
    let bytes = read_buffer_content_inner(&state, &id).expect("the file reads in its encoding");
    assert_eq!(bytes, "café,3.50\r\nthé,2.00\r\n".as_bytes());

    save_buffer_content_inner(&state, &id, "café,3.75\nthé,2.00\n")
        .expect("the reopened file saves");
    assert_eq!(
        std::fs::read(&file).unwrap(),
        b"caf\xe9,3.75\r\nth\xe9,2.00\r\n",
        "written back in its own encoding and ending"
    );
}

/// The name of the encoding the note's row holds.
fn encoding_of(state: &AppState, id: &str) -> Option<String> {
    let doc = state.store.lock().unwrap().get(id).unwrap();
    doc.encoding.map(|encoding| encoding.label())
}

#[test]
fn a_file_converted_to_utf8_while_open_reads_and_saves_as_utf8() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("menu.txt");
    std::fs::write(&file, b"caf\xe9\r\n").unwrap();
    let id = open(&state, &file);
    assert_eq!(
        read_buffer_content_inner(&state, &id).expect("reads"),
        "café\r\n".as_bytes()
    );
    assert_eq!(encoding_of(&state, &id).as_deref(), Some("windows-1252"));

    std::fs::write(&file, "café\n").unwrap();
    let bytes = read_buffer_content_inner(&state, &id).expect("the converted file reads");

    assert_eq!(String::from_utf8(bytes).unwrap(), "café\n");
    assert_eq!(encoding_of(&state, &id).as_deref(), Some("UTF-8"));
    assert_eq!(line_ending_of(&state, &id), LineEnding::Lf);
    save_buffer_content_inner(&state, &id, "café\nthé\n").expect("the next save lands");
    assert_eq!(
        String::from_utf8(std::fs::read(&file).unwrap()).expect("the file is whole UTF-8"),
        "café\nthé\n"
    );
}

#[test]
fn a_utf16_file_converted_to_utf8_while_open_reads_as_utf8() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    for (name, converted) in [("listing.txt", "a line\n"), ("menu.txt", "thé, 中文\n")] {
        let file = dir.path().join(name);
        let marked: Vec<u8> = b"\xff\xfe"
            .iter()
            .copied()
            .chain("dir\r\n".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        std::fs::write(&file, marked).unwrap();
        let id = open(&state, &file);
        read_buffer_content_inner(&state, &id).expect("reads");
        assert_eq!(encoding_of(&state, &id).as_deref(), Some("UTF-16LE BOM"));

        std::fs::write(&file, converted).unwrap();
        let bytes = read_buffer_content_inner(&state, &id).expect("the converted file reads");

        assert_eq!(String::from_utf8(bytes).unwrap(), converted);
        assert_eq!(encoding_of(&state, &id).as_deref(), Some("UTF-8"));
    }
}

#[test]
fn a_utf8_file_another_program_saved_as_utf16_reads_as_utf16() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("out.txt");
    std::fs::write(&file, "one\n").unwrap();
    let id = open(&state, &file);

    // Without its mark the file is also UTF-8 with a NUL after every letter.
    let unmarked: Vec<u8> = "one, two\r\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    std::fs::write(&file, unmarked).unwrap();
    let bytes = read_buffer_content_inner(&state, &id).expect("reads");

    assert_eq!(String::from_utf8(bytes).unwrap(), "one, two\r\n");
    assert_eq!(encoding_of(&state, &id).as_deref(), Some("UTF-16LE"));
}

#[test]
fn a_look_at_a_converted_file_reads_it_right_and_records_nothing() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("menu.txt");
    std::fs::write(&file, b"caf\xe9\n").unwrap();
    let id = open(&state, &file);
    read_buffer_content_inner(&state, &id).expect("reads");

    std::fs::write(&file, "café, thé\n").unwrap();
    let bytes = peek_buffer_content_inner(&state, &id).expect("the converted file reads");

    assert_eq!(String::from_utf8(bytes).unwrap(), "café, thé\n");
    assert_eq!(
        encoding_of(&state, &id).as_deref(),
        Some("windows-1252"),
        "the tab still holds the text it read in Windows-1252"
    );
}

#[test]
fn an_encoding_the_person_chose_stands_for_the_file_it_was_chosen_on() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("menu.txt");
    std::fs::write(&file, "café\n").unwrap();
    let id = open(&state, &file);
    read_buffer_content_inner(&state, &id).expect("reads");

    reopen_with_encoding_inner(&state, &id, "windows-1252").expect("reopens");
    for _ in 0..2 {
        let bytes = read_buffer_content_inner(&state, &id).expect("reads");
        assert_eq!(String::from_utf8(bytes).unwrap(), "caf\u{c3}\u{a9}\n");
        assert_eq!(encoding_of(&state, &id).as_deref(), Some("windows-1252"));
    }

    std::fs::write(&file, "café, thé\n").unwrap();
    let bytes = read_buffer_content_inner(&state, &id).expect("reads");
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        "café, thé\n",
        "another program's text is judged by its own bytes"
    );
}

/// Opens the file at `path` and reads it in `encoding`, which the person chose
/// for it with Reopen with Encoding.
fn open_in(state: &AppState, path: &Path, encoding: &str) -> String {
    let id = open(state, path);
    reopen_with_encoding_inner(state, &id, encoding).expect("reopens");
    id
}

fn read(state: &AppState, id: &str) -> String {
    let bytes = read_buffer_content_inner(state, id).expect("the file reads");
    String::from_utf8(bytes).expect("the tab is given UTF-8")
}

/// `text` in GBK.
fn gbk(text: &str) -> Vec<u8> {
    let gbk = TextEncoding::from_label("GBK").expect("known");
    gbk.encode(text)
        .expect("GBK has the characters")
        .into_owned()
}

/// What the editor is told note `id`'s file holds, as the digest it compares
/// its document with.
fn digest_of_file(state: &AppState, id: &str) -> String {
    match note_disk_state_inner(state, id).expect("an answer") {
        NoteDiskAnswer::Described { disk } => disk.hash,
        other => panic!("the file is there: {other:?}"),
    }
}

#[test]
fn the_digest_of_a_converted_file_is_of_the_text_a_reload_reads() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("menu.txt");
    std::fs::write(&file, b"caf\xe9\n").unwrap();
    let id = open(&state, &file);
    read(&state, &id);

    std::fs::write(&file, "café\n").unwrap();

    let digest = digest_of_file(&state, &id);
    assert_eq!(digest, comparison_digest_hex("café\n".as_bytes()));
    assert_eq!(
        encoding_of(&state, &id).as_deref(),
        Some("windows-1252"),
        "asking about the file records nothing"
    );
    assert_eq!(
        digest,
        comparison_digest_hex(read(&state, &id).as_bytes()),
        "the reload agrees"
    );
}

#[test]
fn the_digest_of_a_file_is_of_the_text_in_the_encoding_the_person_chose() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("mode.txt");
    std::fs::write(&file, gbk("模式\n")).unwrap();

    let id = open_in(&state, &file, "GBK");

    assert_eq!(
        digest_of_file(&state, &id),
        comparison_digest_hex("模式\n".as_bytes())
    );
}

#[test]
fn a_legacy_file_that_is_only_partly_utf8_is_read_in_its_encoding_after_an_edit() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("config.ini");
    // Three of its sequences past ASCII are UTF-8 as well, and two are not.
    std::fs::write(&file, gbk("默认模式=1\n")).unwrap();
    let id = open_in(&state, &file, "GBK");
    assert_eq!(read(&state, &id), "默认模式=1\n");

    std::fs::write(&file, gbk("默认模式=2\n")).unwrap();

    assert_eq!(read(&state, &id), "默认模式=2\n");
    assert_eq!(encoding_of(&state, &id).as_deref(), Some("GBK"));
}

#[test]
fn a_legacy_file_with_utf8_text_appended_to_it_is_read_in_its_encoding_each_time() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("menu.txt");
    std::fs::write(&file, b"caf\xe9\n").unwrap();
    let id = open(&state, &file);
    assert_eq!(read(&state, &id), "café\n");

    let mut shown = "café\n".to_string();
    for (appended, as_read) in [("thé, naïve\n", "thÃ©, naÃ¯ve\n"), ("crème\n", "crÃ¨me\n")]
    {
        let mut bytes = std::fs::read(&file).unwrap();
        bytes.extend_from_slice(appended.as_bytes());
        std::fs::write(&file, &bytes).unwrap();
        shown.push_str(as_read);

        assert_eq!(read(&state, &id), shown);
        assert_eq!(encoding_of(&state, &id).as_deref(), Some("windows-1252"));
    }

    let before = std::fs::read(&file).unwrap();
    save_buffer_content_inner(&state, &id, &format!("{shown}fin\n")).expect("saves");
    assert_eq!(
        std::fs::read(&file).unwrap(),
        [before.as_slice(), b"fin\n"].concat(),
        "every byte another program wrote is still the byte it wrote"
    );
}

#[test]
fn an_edit_beside_the_characters_leaves_the_encoding_the_person_chose() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("settings.txt");
    // Every byte past ASCII here is whole UTF-8 by chance.
    std::fs::write(&file, gbk("[目录]\nwidth=1\n")).unwrap();
    let id = open_in(&state, &file, "GBK");
    assert_eq!(read(&state, &id), "[目录]\nwidth=1\n");

    std::fs::write(&file, gbk("[目录]\nwidth=2\n")).unwrap();
    assert_eq!(read(&state, &id), "[目录]\nwidth=2\n");
    assert_eq!(encoding_of(&state, &id).as_deref(), Some("GBK"));

    // And beside what a save wrote.
    save_buffer_content_inner(&state, &id, "[目录]\nheight=2\n").expect("saves");
    std::fs::write(&file, gbk("[目录]\nheight=3\n")).unwrap();
    assert_eq!(read(&state, &id), "[目录]\nheight=3\n");

    save_buffer_content_inner(&state, &id, "[目录]\n宽度=3\n").expect("saves");
    assert_eq!(std::fs::read(&file).unwrap(), gbk("[目录]\n宽度=3\n"));
}

#[test]
fn a_file_converted_after_an_edit_beside_its_characters_is_still_followed() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("settings.txt");
    std::fs::write(&file, gbk("[目录]\nwidth=1\n")).unwrap();
    let id = open_in(&state, &file, "GBK");
    read(&state, &id);
    std::fs::write(&file, gbk("[目录]\nwidth=2\n")).unwrap();
    read(&state, &id);

    std::fs::write(&file, "[目录]\nwidth=2\n").unwrap();

    assert_eq!(read(&state, &id), "[目录]\nwidth=2\n");
    assert_eq!(encoding_of(&state, &id).as_deref(), Some("UTF-8"));
}

/// Jotra launched again over the same data folder, with its tabs listed as the
/// window lists them.
fn relaunch(state: AppState, dir: &TempDir) -> AppState {
    drop(state);
    let state = make_state(dir);
    list_active_buffers_inner(&state).expect("the tabs are listed");
    state
}

#[test]
fn an_encoding_the_person_chose_stands_after_a_relaunch() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("menu.txt");
    std::fs::write(&file, "café\n").unwrap();
    let id = open(&state, &file);
    reopen_with_encoding_inner(&state, &id, "windows-1252").expect("reopens");
    read_buffer_content_inner(&state, &id).expect("reads");

    let state = relaunch(state, &dir);
    let bytes = read_buffer_content_inner(&state, &id).expect("reads");

    assert_eq!(String::from_utf8(bytes).unwrap(), "caf\u{c3}\u{a9}\n");
    assert_eq!(encoding_of(&state, &id).as_deref(), Some("windows-1252"));
}

#[test]
fn a_file_converted_while_jotra_was_closed_reads_in_its_new_encoding() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (shown, closed) = (dir.path().join("menu.txt"), dir.path().join("prices.txt"));
    let [shown_id, closed_id] = [&shown, &closed].map(|file| {
        std::fs::write(file, b"caf\xe9\r\n").unwrap();
        let id = open(&state, file);
        read_buffer_content_inner(&state, &id).expect("reads");
        id
    });
    close_buffer_inner(&state, &closed_id).expect("close");

    drop(state);
    for file in [&shown, &closed] {
        std::fs::write(file, "café, thé\n").unwrap();
    }
    let state = make_state(&dir);
    list_active_buffers_inner(&state).expect("the tabs are listed");
    restore_buffer_inner(&state, &closed_id).expect("reopen from History");

    for id in [&shown_id, &closed_id] {
        let bytes = read_buffer_content_inner(&state, id).expect("the converted file reads");
        assert_eq!(String::from_utf8(bytes).unwrap(), "café, thé\n");
        assert_eq!(encoding_of(&state, id).as_deref(), Some("UTF-8"));
        assert_eq!(line_ending_of(&state, id), LineEnding::Lf);
    }
}

#[test]
fn text_saved_in_a_legacy_encoding_reads_back_as_it_was_typed() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("config.txt");
    std::fs::write(&file, b"\xd6\xd0\xce\xc4\xce\xc4\xb1\xbe\n").unwrap();
    let id = open(&state, &file);
    reopen_with_encoding_inner(&state, &id, "GBK").expect("reopens");
    read_buffer_content_inner(&state, &id).expect("reads");

    // These two characters are also whole UTF-8 in GBK's bytes.
    save_buffer_content_inner(&state, &id, "模式\n").expect("saves");
    assert_eq!(std::fs::read(&file).unwrap(), b"\xc4\xa3\xca\xbd\n");

    let bytes = read_buffer_content_inner(&state, &id).expect("reads");
    assert_eq!(String::from_utf8(bytes).unwrap(), "模式\n");
    assert_eq!(encoding_of(&state, &id).as_deref(), Some("GBK"));
}

#[test]
fn a_file_that_went_away_fails_its_read_with_a_code() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("gone.txt");
    std::fs::write(&file, "here when it was opened\n").unwrap();

    let id = open(&state, &file);
    std::fs::remove_file(&file).unwrap();
    let error = read_error(&state, &id);

    assert!(
        error.starts_with("ERR_READ_FILE_MISSING:"),
        "a missing file read as an uncoded failure: {error}"
    );
}

#[cfg(unix)]
#[test]
fn a_file_jotra_may_not_read_fails_its_read_with_a_code() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("locked.txt");
    std::fs::write(&file, "somebody else's\n").unwrap();

    let id = open(&state, &file);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    // A process that may read anything (root in a container) reads it anyway,
    // and there is no refusal to check.
    if std::fs::read(&file).is_ok() {
        return;
    }
    let error = read_error(&state, &id);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

    assert!(
        error.starts_with("ERR_READ_PERMISSION_DENIED:"),
        "a refused read reached the editor without its code: {error}"
    );
}

#[test]
fn a_utf8_file_still_reads() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("plain.txt");
    std::fs::write(&file, "café, in UTF-8\n").unwrap();

    let id = open(&state, &file);
    let bytes = read_buffer_content_inner(&state, &id).expect("a UTF-8 file reads");

    assert_eq!(bytes, "café, in UTF-8\n".as_bytes());
}

#[test]
fn a_binary_file_still_opens_as_its_hex_view() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let file = dir.path().join("blob.bin");
    std::fs::write(&file, b"\x00\x01\x02\xff\xfe binary").unwrap();

    let id = open(&state, &file);
    let bytes = read_buffer_content_inner(&state, &id).expect("a binary file reads read-only");

    assert!(!bytes.is_empty(), "the hex view came back empty");
}
