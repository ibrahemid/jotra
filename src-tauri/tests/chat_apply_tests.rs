//! What an applied proposal does beyond the file: what it reports, what it
//! tells the tab holding the note, and what the next unclean relaunch makes of
//! it.

#[path = "support/app_state.rs"]
mod app_state;

use app_state::AppStateBuilder;
use std::sync::mpsc;
use std::sync::Arc;

use jotra_ai::chat::{prepare_send, NoTabs};
use jotra_core::chat::{AssistantReply, Conversation, ProposalStatus, StoredProposal};
use jotra_core::config::{AiChatConfig, AiConfig};
use jotra_core::events::bus::JotraEvent;
use jotra_core::hash::{comparison_digest_hex, sha256_bytes, sha256_hex};
use jotra_core::text_encoding::TextEncoding;
use jotra_core::watcher::change_event::{modification_is_news, ExternalChange};
use jotra_storage::chat_store::ChatStore;
use jotra_tauri_lib::commands::buffer::{
    read_buffer_content_inner, record_unsaved_notes_inner, reopen_with_encoding_inner, UnsavedNote,
};
use jotra_tauri_lib::commands::chat::{
    announce_applied_note, apply_card, apply_proposal_inner, apply_proposal_to_state, discard_card,
    open_in_state, read_attached_in, undo_card, undo_proposal_to_state, Card, ChatState,
    EarlierTexts, TurnDto,
};
use jotra_tauri_lib::commands::file::open_file_from_path;
use jotra_tauri_lib::commands::notes::{move_notes_folder_to, use_notes_folder_at};
use jotra_tauri_lib::security::canonicalize_for_authorization;
use jotra_tauri_lib::state::AppState;
use jotra_tauri_lib::watcher::moves::FileTracking;
use jotra_tauri_lib::watcher::open_files::{start_open_file_watcher, NoOpenNotes};
use tempfile::TempDir;

fn make_state(dir: &TempDir) -> AppState {
    AppStateBuilder::new(dir.path()).build()
}
/// A state with the open-file watcher running, and every event it raises.
fn watching_state(dir: &TempDir) -> (Arc<AppState>, mpsc::Receiver<JotraEvent>) {
    watching(make_state(dir))
}

fn watching(state: AppState) -> (Arc<AppState>, mpsc::Receiver<JotraEvent>) {
    let state = Arc::new(state);
    let (tx, rx) = mpsc::channel();
    state.event_bus.subscribe(move |event| {
        let _ = tx.send(event.clone());
    });
    *state.file_tracking.lock().expect("tracking slot") = Some(FileTracking::of_state(&state));
    let open_files = start_open_file_watcher(
        state.event_bus.clone(),
        state.watcher_ignore.clone(),
        &state.notes_root(),
        state.file_tracking(),
    )
    .expect("start the open file watcher");
    *state.open_file_watcher.lock().expect("watcher slot") = Some(open_files);
    (state, rx)
}

/// A note on disk under the state's notes folder, and the digest it holds.
fn seed_note(state: &AppState, name: &str, body: &str) -> (std::path::PathBuf, String) {
    let file = state.notes_root().join(name);
    std::fs::write(&file, body).expect("seed a note");
    (file, sha256_hex(body.as_bytes()))
}

#[test]
fn applying_a_proposal_whose_text_the_note_already_holds_reports_no_change() {
    let dir = TempDir::new().expect("temp dir");
    let state = make_state(&dir);
    let (file, hash) = seed_note(&state, "Launch.md", "the same text\n");
    let before = std::fs::metadata(&file).expect("metadata").modified().ok();

    let outcome = apply_proposal_inner(
        &state.notes_root(),
        &NoOpenNotes,
        &state.jotra_dir,
        "probe-host",
        &file.to_string_lossy(),
        "the same text\n",
        &hash,
        None,
        |_, _, _| unreachable!(),
    )
    .expect("a proposal the note already holds is not a refusal");

    assert!(
        !outcome.changed,
        "the card would say Applied for a write that never happened"
    );
    assert_eq!(outcome.bytes, "the same text\n".len() as u64);
    assert_eq!(
        std::fs::metadata(&file).expect("metadata").modified().ok(),
        before,
        "the file was rewritten"
    );
}

#[test]
fn applying_a_proposal_that_moves_bytes_reports_a_change() {
    let dir = TempDir::new().expect("temp dir");
    let state = make_state(&dir);
    let (file, hash) = seed_note(&state, "Launch.md", "before\n");

    let outcome = apply_proposal_inner(
        &state.notes_root(),
        &NoOpenNotes,
        &state.jotra_dir,
        "probe-host",
        &file.to_string_lossy(),
        "after\n",
        &hash,
        None,
        |_, _, _| unreachable!(),
    )
    .expect("the proposal applies");

    assert!(outcome.changed);
    assert_eq!(std::fs::read_to_string(&file).expect("read"), "after\n");
}

#[test]
fn an_identical_apply_records_no_bytes_written() {
    let dir = TempDir::new().expect("temp dir");
    let state = make_state(&dir);
    let (file, hash) = seed_note(&state, "Launch.md", "the same text\n");

    apply_proposal_inner(
        &state.notes_root(),
        &NoOpenNotes,
        &state.jotra_dir,
        "probe-host",
        &file.to_string_lossy(),
        "the same text\n",
        &hash,
        None,
        |_, _, _| unreachable!(),
    )
    .expect("the apply returns");

    let records = jotra_storage::activity_log::read_recent(&state.jotra_dir, usize::MAX);
    let record = records
        .iter()
        .find(|record| record.action == "apply_proposal")
        .expect("a record of the apply");
    assert_eq!(
        record.bytes, None,
        "a write that moved nothing recorded a length"
    );
}

#[test]
fn an_applied_note_that_is_open_gets_one_external_change_for_its_tab() {
    let dir = TempDir::new().expect("temp dir");
    let (state, events) = watching_state(&dir);
    let (file, _) = seed_note(&state, "Launch.md", "before\n");
    state.follow_note_path("note-1", &file);
    while events.try_recv().is_ok() {}

    let applied = b"after\n";
    std::fs::write(&file, applied).expect("the apply writes");
    let told = announce_applied_note(&state, &file, applied);

    assert_eq!(told.as_deref(), Some("note-1"));
    let event = events.try_recv().expect("the tab was told");
    match event {
        JotraEvent::BufferExternal {
            buffer_id, change, ..
        } => {
            assert_eq!(buffer_id, "note-1");
            assert_eq!(change, ExternalChange::Modified);
        }
        other => panic!("expected an external change, got {other:?}"),
    }

    // What the watcher will deliver for the same write, judged the way the
    // watcher judges it: with the bytes on record it is not news, so the tab
    // gets one event rather than a reload followed by a bar.
    let recorded = state.disk_state("note-1").expect("the bytes are on record");
    assert_eq!(recorded.hash, sha256_bytes(applied));
    assert!(
        !modification_is_news(Some(recorded.hash), Some(sha256_bytes(applied)), false),
        "the watcher's own delivery would reach the tab a second time"
    );
}

#[test]
fn an_undo_puts_the_text_back_and_tells_the_tab_holding_the_note() {
    let dir = TempDir::new().expect("temp dir");
    let (state, events) = watching_state(&dir);
    state.note_history.set_notes_root(state.notes_root());
    let (file, before) = seed_note(&state, "Launch.md", "before\n");
    state.follow_note_path("note-1", &file);

    let applied = apply_proposal_inner(
        &state.notes_root(),
        &NoOpenNotes,
        &state.jotra_dir,
        "probe-host",
        "Launch.md",
        "after\n",
        &before,
        Some(&state.note_history),
        |_, _, _| unreachable!(),
    )
    .expect("applied");
    assert!(applied.undoable);
    while events.try_recv().is_ok() {}

    let undone = undo_proposal_to_state(
        &state,
        &EarlierTexts::default(),
        "probe-host",
        "Launch.md",
        &before,
        &applied.hash,
    )
    .expect("undone");

    assert!(undone.changed);
    assert_eq!(std::fs::read_to_string(&file).expect("read"), "before\n");
    let told = std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
        matches!(
            event,
            JotraEvent::BufferExternal { ref buffer_id, change: ExternalChange::Modified, .. }
                if buffer_id == "note-1"
        )
    });
    assert!(told, "the tab holding the note was not told");
    assert_eq!(
        state.disk_state("note-1").expect("on record").hash,
        sha256_bytes(b"before\n")
    );
}

#[test]
fn an_undo_puts_back_a_file_outside_the_folder_through_its_tab() {
    let dir = TempDir::new().expect("temp dir");
    let (state, events) = watching_state(&dir);
    let file = dir.path().join("README.md");
    std::fs::write(&file, "the readme text\n").expect("seed the file");
    let path = canonicalize_for_authorization(&file).expect("canonical");
    state.authorized_paths.record_for_open(path.clone());
    let tab = open_file_from_path(&state, &path)
        .expect("open")
        .doc
        .expect("a row")
        .id;
    let earlier = EarlierTexts::default();
    let before = sha256_hex(b"the readme text\n");

    let applied = apply_proposal_to_state(
        &state,
        &earlier,
        "probe-host",
        &path,
        "a tighter readme\n",
        &before,
    )
    .expect("applied");
    assert!(applied.undoable, "the text the apply replaced is kept");
    while events.try_recv().is_ok() {}

    let undone = undo_proposal_to_state(
        &state,
        &earlier,
        "probe-host",
        &path,
        &before,
        &applied.hash,
    )
    .expect("undone");

    assert!(undone.changed);
    assert_eq!(
        std::fs::read_to_string(&path).expect("read"),
        "the readme text\n"
    );
    let told = std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
        matches!(
            event,
            JotraEvent::BufferExternal { ref buffer_id, change: ExternalChange::Modified, .. }
                if *buffer_id == tab
        )
    });
    assert!(told, "the tab holding the file was not told");
    assert_eq!(
        state.disk_state(&tab).expect("on record").hash,
        sha256_bytes(b"the readme text\n")
    );
}

#[test]
fn an_apply_and_its_undo_leave_text_the_tab_holds_unsaved_in_the_journal() {
    let dir = TempDir::new().expect("temp dir");
    let state = make_state(&dir);
    let file = dir.path().join("README.md");
    std::fs::write(&file, "the readme text\n").expect("seed the file");
    let path = canonicalize_for_authorization(&file).expect("canonical");
    state.authorized_paths.record_for_open(path.clone());
    let tab = open_file_from_path(&state, &path)
        .expect("open")
        .doc
        .expect("a row")
        .id;
    record_unsaved_notes_inner(
        &state,
        vec![UnsavedNote {
            id: tab.clone(),
            content: "typed under the bar\n".to_string(),
        }],
    )
    .expect("the text is kept");
    let kept = || {
        let store = state.store.lock().expect("store");
        let entries = store.unsaved_text().expect("read the journal").entries;
        let texts: Vec<(String, String)> = entries
            .into_iter()
            .map(|entry| (entry.buffer_id, entry.text))
            .collect();
        texts
    };
    let typed = [(tab.clone(), "typed under the bar\n".to_string())];
    assert_eq!(kept(), typed);

    let earlier = EarlierTexts::default();
    let before = sha256_hex(b"the readme text\n");
    let applied = apply_proposal_to_state(
        &state,
        &earlier,
        "probe-host",
        &path,
        "a tighter readme\n",
        &before,
    )
    .expect("applied");
    assert_eq!(kept(), typed, "after the apply");

    undo_proposal_to_state(
        &state,
        &earlier,
        "probe-host",
        &path,
        &before,
        &applied.hash,
    )
    .expect("undone");
    assert_eq!(kept(), typed, "after the undo");
}

/// A file outside the notes folder holding `seeded`, open in a tab, with
/// `proposed` applied to it through its card: the state, the file's path, the
/// texts the card keeps for Undo, the digest the offer was made against and the
/// digest the apply reported.
fn applied_to_an_outside_file(
    dir: &TempDir,
    seeded: &[u8],
    proposed: &str,
) -> (AppState, String, EarlierTexts, String, String) {
    let state = make_state(dir);
    let file = dir.path().join("README.md");
    std::fs::write(&file, seeded).expect("seed the file");
    let path = canonicalize_for_authorization(&file).expect("canonical");
    state.authorized_paths.record_for_open(path.clone());
    open_file_from_path(&state, &path)
        .expect("open")
        .doc
        .expect("a row");
    let earlier = EarlierTexts::default();
    let before = sha256_hex(seeded);
    let applied = apply_proposal_to_state(&state, &earlier, "probe-host", &path, proposed, &before)
        .expect("applied");
    assert!(applied.undoable, "the text the apply replaced is kept");
    assert_ne!(
        std::fs::read(&path).expect("read"),
        proposed.as_bytes(),
        "the file keeps its own form"
    );
    (state, path, earlier, before, applied.hash)
}

#[test]
fn an_undo_restores_the_crlf_bytes_of_a_file_outside_the_folder() {
    let dir = TempDir::new().expect("temp dir");
    let seeded = b"first line\r\nsecond line\r\n";
    let (state, path, earlier, before, applied) =
        applied_to_an_outside_file(&dir, seeded, "first line\nsecond line, tightened\n");

    undo_proposal_to_state(&state, &earlier, "probe-host", &path, &before, &applied)
        .expect("undone");

    assert_eq!(std::fs::read(&path).expect("read"), seeded);
}

#[test]
fn an_undo_restores_the_byte_order_mark_of_a_file_outside_the_folder() {
    let dir = TempDir::new().expect("temp dir");
    let seeded = b"\xef\xbb\xbfthe readme text\n";
    let (state, path, earlier, before, applied) =
        applied_to_an_outside_file(&dir, seeded, "a tighter readme\n");

    undo_proposal_to_state(&state, &earlier, "probe-host", &path, &before, &applied)
        .expect("undone");

    assert_eq!(std::fs::read(&path).expect("read"), seeded);
}

#[test]
fn an_undo_restores_a_file_outside_the_folder_in_a_legacy_encoding() {
    let dir = TempDir::new().expect("temp dir");
    let seeded = b"Le caf\xe9 est ouvert. Une r\xe9union demain.\n";
    let (state, path, earlier, before, applied) =
        applied_to_an_outside_file(&dir, seeded, "Le caf\u{e9} est ferm\u{e9}.\n");

    undo_proposal_to_state(&state, &earlier, "probe-host", &path, &before, &applied)
        .expect("undone");

    assert_eq!(std::fs::read(&path).expect("read"), seeded);
}

fn in_encoding(label: &str, text: &str) -> Vec<u8> {
    let encoding = TextEncoding::from_label(label).expect("an encoding");
    encoding.encode(text).expect("has bytes").into_owned()
}

/// What tab `id` shows once it has read its file.
fn shown(state: &AppState, id: &str) -> String {
    let text = read_buffer_content_inner(state, id).expect("the tab reads its file");
    String::from_utf8(text).expect("UTF-8")
}

/// The file `path` holding `bytes`, open in a tab that has read it: the tab and
/// the path the chat names the file by.
fn open_holding(state: &AppState, path: &std::path::Path, bytes: &[u8]) -> (String, String) {
    std::fs::write(path, bytes).expect("seed the file");
    let path = canonicalize_for_authorization(path).expect("canonical");
    state.authorized_paths.record_for_open(path.clone());
    let opened = open_file_from_path(state, &path).expect("open");
    let id = opened.doc.expect("a row").id;
    shown(state, &id);
    (id, path)
}

/// The text the chat attaches of `path`, and the digest an offer is made
/// against.
fn attached(state: &AppState, path: &str) -> (String, String) {
    let notes = read_attached_in(&state.notes_root(), &state.open_tabs(), &[path.to_string()])
        .expect("the open file is context");
    (notes[0].text.clone(), notes[0].before_hash.clone())
}

/// A file the person reopened in another encoding than an open would find, in
/// the notes folder and outside it: the chat reads what the tab shows, and an
/// apply of it changes the bytes it means to change and no others.
#[test]
fn an_apply_keeps_the_letters_of_a_file_reopened_in_another_encoding() {
    let seeded = in_encoding(
        "windows-1251",
        "Привет! Встретимся завтра утром у метро. Room 5.\n",
    );
    let changed = in_encoding(
        "windows-1251",
        "Привет! Встретимся завтра утром у метро. Room 7.\n",
    );
    for is_note in [false, true] {
        let dir = TempDir::new().expect("temp dir");
        let state = AppStateBuilder::new(dir.path()).recorded_history().build();
        let folder = match is_note {
            true => state.notes_root(),
            false => dir.path().to_path_buf(),
        };
        let (tab, path) = open_holding(&state, &folder.join("Call.md"), &seeded);
        reopen_with_encoding_inner(&state, &tab, "KOI8-R").expect("the person chose KOI8-R");
        let before = shown(&state, &tab);
        let earlier = EarlierTexts::default();

        let (text, before_hash) = attached(&state, &path);
        assert_eq!(text, before, "the chat reads what the tab shows");
        let applied = apply_proposal_to_state(
            &state,
            &earlier,
            "probe-host",
            &path,
            &text.replace("Room 5", "Room 7"),
            &before_hash,
        )
        .expect("applied");

        assert_eq!(std::fs::read(&path).expect("read"), changed);
        assert_eq!(shown(&state, &tab), before.replace("Room 5", "Room 7"));
        assert!(applied.undoable, "the text the apply replaced is kept");
        undo_proposal_to_state(
            &state,
            &earlier,
            "probe-host",
            &path,
            &before_hash,
            &applied.hash,
        )
        .expect("undone");
        assert_eq!(std::fs::read(&path).expect("read"), seeded);
        assert_eq!(shown(&state, &tab), before);
    }
}

/// Bytes written in an encoding can be whole text in another. The tab is told
/// of the text it is about to read, and reads it.
#[test]
fn an_applied_note_is_read_in_its_encoding_whatever_its_bytes_look_like() {
    let dir = TempDir::new().expect("temp dir");
    let (state, events) = watching_state(&dir);
    let file = state.notes_root().join("Mode.md");
    let (tab, path) = open_holding(
        &state,
        &file,
        &in_encoding("GBK", "中文文本，这是一个测试。我们的文件。\n"),
    );
    while events.try_recv().is_ok() {}

    let (_, before_hash) = attached(&state, &path);
    apply_proposal_to_state(
        &state,
        &EarlierTexts::default(),
        "probe-host",
        &path,
        "模式\n",
        &before_hash,
    )
    .expect("applied");

    assert_eq!(
        std::fs::read(&path).expect("read"),
        in_encoding("GBK", "模式\n")
    );
    let told = std::iter::from_fn(|| events.try_recv().ok()).find_map(|event| match event {
        JotraEvent::BufferExternal { disk_hash, .. } => disk_hash,
        _ => None,
    });
    assert_eq!(told, Some(comparison_digest_hex("模式\n".as_bytes())));
    assert_eq!(shown(&state, &tab), "模式\n");
}

/// An apply the file's encoding has no bytes for writes nothing, and the tab
/// still knows which encoding its file is in.
#[test]
fn an_edit_after_a_refused_apply_is_read_in_the_encoding_the_person_chose() {
    let dir = TempDir::new().expect("temp dir");
    let state = make_state(&dir);
    // Two characters whose GBK bytes are also two characters of UTF-8.
    let holding = |line: &str| in_encoding("GBK", &format!("[目录]\n{line}\n"));
    let (tab, path) = open_holding(&state, &dir.path().join("Index.md"), &holding("1"));
    reopen_with_encoding_inner(&state, &tab, "GBK").expect("the person chose GBK");
    let (_, before_hash) = attached(&state, &path);

    apply_proposal_to_state(
        &state,
        &EarlierTexts::default(),
        "probe-host",
        &path,
        "[目录]\n\u{1F600}\n",
        &before_hash,
    )
    .expect_err("GBK has no bytes for the character");
    std::fs::write(&path, holding("2")).expect("another program changes the line below");

    assert_eq!(shown(&state, &tab), "[目录]\n2\n");
}

#[test]
fn an_apply_to_a_file_converted_since_its_tab_read_it_keeps_the_new_encoding() {
    let before = "Le café est ouvert. Une réunion demain.\n";
    let after = "Le café est fermé. 中文\n";
    for is_note in [false, true] {
        let dir = TempDir::new().expect("temp dir");
        let (state, events) = watching(AppStateBuilder::new(dir.path()).recorded_history().build());
        let folder = match is_note {
            true => state.notes_root(),
            false => dir.path().to_path_buf(),
        };
        let legacy = in_encoding("windows-1252", before);
        let (tab, path) = open_holding(&state, &folder.join("README.md"), &legacy);
        std::fs::write(&path, before).expect("another program converts it");
        let earlier = EarlierTexts::default();

        let (text, before_hash) = attached(&state, &path);
        assert_eq!(text, before);
        let applied =
            apply_proposal_to_state(&state, &earlier, "probe-host", &path, after, &before_hash)
                .expect("applied");

        assert_eq!(std::fs::read_to_string(&path).expect("UTF-8"), after);
        let told = events.try_iter().filter_map(|event| match event {
            JotraEvent::BufferExternal { disk_hash, .. } => disk_hash,
            _ => None,
        });
        assert!(
            told.collect::<Vec<_>>()
                .contains(&comparison_digest_hex(after.as_bytes())),
            "the tab is told of the text it is about to read"
        );
        assert_eq!(shown(&state, &tab), after);
        undo_proposal_to_state(
            &state,
            &earlier,
            "probe-host",
            &path,
            &before_hash,
            &applied.hash,
        )
        .expect("undone");
        assert_eq!(std::fs::read_to_string(&path).expect("UTF-8"), before);
    }
}

/// What an Undo leaves in a file and shows in its tab, for a note in the folder
/// and for a file outside it. The file held `seeded`, and its tab read it in
/// `chosen` at the Apply of `edit` and in `then` at the Undo.
fn undone(
    seeded: &[u8],
    chosen: &str,
    edit: impl Fn(&str) -> String,
    then: &str,
) -> [(Vec<u8>, String); 2] {
    [true, false].map(|is_note| {
        let dir = TempDir::new().expect("temp dir");
        let state = AppStateBuilder::new(dir.path()).recorded_history().build();
        let folder = match is_note {
            true => state.notes_root(),
            false => dir.path().to_path_buf(),
        };
        let (tab, path) = open_holding(&state, &folder.join("Call.md"), seeded);
        reopen_with_encoding_inner(&state, &tab, chosen).expect("the person chose it");
        let earlier = EarlierTexts::default();
        let (text, before) = attached(&state, &path);
        let applied =
            apply_proposal_to_state(&state, &earlier, "probe-host", &path, &edit(&text), &before)
                .expect("applied");
        reopen_with_encoding_inner(&state, &tab, then).expect("the person chose it");

        undo_proposal_to_state(
            &state,
            &earlier,
            "probe-host",
            &path,
            &before,
            &applied.hash,
        )
        .expect("undone");

        let held = std::fs::read(&path).expect("read");
        (held, shown(&state, &tab))
    })
}

#[test]
fn an_undo_after_a_reopen_in_another_encoding_puts_the_same_bytes_back() {
    let letters = "Привет! Встретимся завтра утром у метро. Room 5.\n";
    let seeded = in_encoding("windows-1251", letters);
    let edit = |shown: &str| shown.replace("Room 5", "Room 7");

    let left = undone(&seeded, "KOI8-R", edit, "windows-1251");

    let as_it_was = (seeded, letters.to_string());
    assert_eq!(left, [as_it_was.clone(), as_it_was]);
}

#[test]
fn an_undo_puts_back_bytes_that_are_also_whole_text_in_another_encoding() {
    // Two characters whose GBK bytes are also two characters of UTF-8.
    let letters = "[目录]\n";
    let seeded = in_encoding("GBK", letters);
    let edit = |shown: &str| format!("{shown}中文文本\n");

    let left = undone(&seeded, "GBK", edit, "GBK");

    let as_it_was = (seeded, letters.to_string());
    assert_eq!(left, [as_it_was.clone(), as_it_was]);
}

#[test]
fn an_undo_in_an_encoding_the_earlier_bytes_are_not_in_keeps_their_letters() {
    let letters = "Le café est ouvert. Une réunion demain.\n";
    let seeded = in_encoding("windows-1252", letters);

    let left = undone(&seeded, "windows-1252", |_| "Closed.\n".into(), "UTF-8");

    let in_utf8 = (letters.as_bytes().to_vec(), letters.to_string());
    assert_eq!(left, [in_utf8.clone(), in_utf8]);
}

#[test]
fn an_undo_of_a_file_outside_the_folder_another_program_edited_is_refused() {
    let dir = TempDir::new().expect("temp dir");
    let seeded = b"Le caf\xe9 est ouvert. Une r\xe9union demain.\n";
    let (state, path, earlier, before, applied) =
        applied_to_an_outside_file(&dir, seeded, "Le caf\u{e9} est ferm\u{e9}.\n");
    let landed = std::fs::read(&path).expect("read");
    let edited = b"Le caf\xe9 est ferm\xe9 le lundi.\n";
    std::fs::write(&path, edited).expect("another program writes");

    let refused = undo_proposal_to_state(&state, &earlier, "probe-host", &path, &before, &applied)
        .expect_err("the undo is refused");

    assert!(refused.contains("changed since the change was applied"));
    assert_eq!(std::fs::read(&path).expect("read"), edited);
    std::fs::write(&path, &landed).expect("the applied bytes come back");
    undo_proposal_to_state(&state, &earlier, "probe-host", &path, &before, &applied)
        .expect("undone once the file holds what the apply wrote");
    assert_eq!(std::fs::read(&path).expect("read"), seeded);
}

#[test]
fn an_applied_note_nobody_has_open_tells_no_tab() {
    let dir = TempDir::new().expect("temp dir");
    let (state, events) = watching_state(&dir);
    let (file, _) = seed_note(&state, "Launch.md", "before\n");
    while events.try_recv().is_ok() {}

    let applied = b"after\n";
    std::fs::write(&file, applied).expect("the apply writes");

    assert_eq!(announce_applied_note(&state, &file, applied), None);
    assert!(
        events.try_recv().is_err(),
        "a note nobody has open was announced to a tab"
    );
    assert!(state.disk_state("note-1").is_none());
}

/// A note the last session had open, with its row stamped where the launch
/// before this one left it.
fn open_row(state: &AppState, id: &str, file: &std::path::Path, content: &str) {
    let then = chrono::Utc::now() - chrono::Duration::seconds(30);
    let doc = jotra_core::buffer::document::BufferDocument {
        id: id.to_string(),
        title: "Launch".to_string(),
        filename: format!("{id}.md"),
        status: jotra_core::buffer::document::BufferStatus::Active,
        language: None,
        source_path: Some(file.to_string_lossy().into_owned()),
        cursor_pos: 0,
        scroll_pos: 0,
        tab_order: 0,
        created_at: then,
        updated_at: then,
        closed_at: None,
        read_only: false,
        size_bytes: content.len() as u64,
        line_ending: jotra_core::notes::line_ending::LineEnding::Lf,
        encoding: None,
        view_choices: Default::default(),
    };
    let store = state.store.lock().expect("store");
    store.open_from_path(&doc, content).expect("open the note");
}

#[test]
fn an_applied_edit_is_not_reverted_by_recovery() {
    let dir = TempDir::new().expect("temp dir");
    let state = make_state(&dir);
    let (file, hash) = seed_note(&state, "Launch.md", "before\n");
    open_row(&state, "note-1", &file, "before\n");

    // The 120 s heartbeat, which used to copy every open note's file into an
    // unclean snapshot that the next launch wrote back.
    jotra_tauri_lib::heartbeat::beat(&state);

    apply_proposal_inner(
        &state.notes_root(),
        &NoOpenNotes,
        &state.jotra_dir,
        "probe-host",
        &file.to_string_lossy(),
        "after\n",
        &hash,
        None,
        |_, _, _| unreachable!(),
    )
    .expect("the proposal applies");

    // What the tab does with the change: it reads the file back, which is
    // also where the row learns what the file now holds.
    let read = jotra_tauri_lib::commands::buffer::read_buffer_content_inner(&state, "note-1")
        .expect("the tab reloads");
    assert_eq!(String::from_utf8(read).expect("text"), "after\n");

    // The next launch, after a crash: nothing it restores may land over the
    // edit, because nothing but text a save could not write is kept for it.
    let restored = {
        let store = state.store.lock().expect("store");
        jotra_tauri_lib::state::restore_unsaved_text(
            &store,
            &state.notes_root(),
            state.default_extension(),
        )
    };
    assert!(
        restored.recovered.is_empty(),
        "the launch would write something back over the applied edit"
    );
    assert_eq!(std::fs::read_to_string(&file).expect("read"), "after\n");
}

#[test]
fn an_apply_to_an_open_note_in_the_folder_waits_for_its_tabs_turn() {
    let dir = TempDir::new().expect("temp dir");
    let state = make_state(&dir);
    let (file, hash) = seed_note(&state, "Launch.md", "before\n");
    open_row(&state, "note-1", &file, "before\n");
    let earlier = EarlierTexts::default();

    let held = state.buffer_writes.turn("note-1");
    std::thread::scope(|scope| {
        let apply = scope.spawn(|| {
            apply_proposal_to_state(
                &state,
                &earlier,
                "probe-host",
                "Launch.md",
                "after\n",
                &hash,
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            !apply.is_finished(),
            "the apply wrote while a save of the tab held its turn"
        );
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "before\n");
        drop(held);
        let outcome = apply
            .join()
            .expect("the apply thread")
            .expect("the apply lands once the turn is free");
        assert!(outcome.changed);
    });
    assert_eq!(std::fs::read_to_string(&file).expect("read"), "after\n");
}

#[test]
fn an_undo_of_an_open_note_in_the_folder_waits_for_its_tabs_turn() {
    let dir = TempDir::new().expect("temp dir");
    let state = make_state(&dir);
    state.note_history.set_notes_root(state.notes_root());
    let (file, before) = seed_note(&state, "Launch.md", "before\n");
    open_row(&state, "note-1", &file, "before\n");
    let earlier = EarlierTexts::default();
    let applied = apply_proposal_to_state(
        &state,
        &earlier,
        "probe-host",
        "Launch.md",
        "after\n",
        &before,
    )
    .expect("applied");

    let held = state.buffer_writes.turn("note-1");
    std::thread::scope(|scope| {
        let undo = scope.spawn(|| {
            undo_proposal_to_state(
                &state,
                &earlier,
                "probe-host",
                "Launch.md",
                &before,
                &applied.hash,
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            !undo.is_finished(),
            "the undo wrote while a save of the tab held its turn"
        );
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "after\n");
        drop(held);
        undo.join()
            .expect("the undo thread")
            .expect("the undo lands once the turn is free");
    });
    assert_eq!(std::fs::read_to_string(&file).expect("read"), "before\n");
}

/// A state whose notes folder is beside its data folder, so Jotra may use
/// another folder there.
fn state_beside_its_data(dir: &TempDir) -> AppState {
    AppStateBuilder::new(&dir.path().join("data"))
        .notes_dir(dir.path().join("Jotra"))
        .recorded_history()
        .build()
}

/// Chat on, over a server on this machine: a send needs no consent and no key.
fn chat_on() -> AiConfig {
    AiConfig {
        provider: "custom".to_string(),
        base_url: "http://localhost:11434/v1".to_string(),
        model: "a-model".to_string(),
        chat: AiChatConfig {
            enabled: true,
            ..Default::default()
        },
        ..AiConfig::default()
    }
}

/// A chat with one message, sent with `name` of the notes folder attached, and
/// a reply that offers `text` for it. Answers the chat's id.
fn offered(state: &AppState, name: &str, before_hash: &str, text: &str) -> String {
    let chats = ChatStore::new(&state.jotra_dir);
    let id = chats.create("custom", "a-model").expect("a chat").id;
    prepare_send(
        &chat_on(),
        &chats,
        &state.notes_root(),
        &NoTabs,
        None,
        |_| None,
        &id,
        "Tidy it.".to_string(),
        &[name.to_string()],
        None,
    )
    .expect("the message is sent");
    let mut chat = chats.load(&id).expect("load");
    let proposal = StoredProposal {
        path: name.to_string(),
        summary: "Tidy it".to_string(),
        before_hash: before_hash.to_string(),
        new_content: text.to_string(),
        status: ProposalStatus::Pending,
        applied_hash: None,
        undone: false,
    };
    let reply = AssistantReply {
        proposals: vec![proposal],
        ..AssistantReply::default()
    };
    chat.push_assistant("Here it is.".to_string(), reply, None, ChatStore::now());
    chats.save(&chat).expect("save");
    id
}

/// Makes a chat what a build that recorded no folder for a turn kept.
fn forget_folder(state: &AppState, chat: &str) -> Conversation {
    ChatStore::new(&state.jotra_dir)
        .change(chat, |held| {
            held.turns.iter_mut().for_each(|turn| turn.folder = None);
            true
        })
        .expect("written without it")
}

/// The card on the reply of an [`offered`] chat.
fn card_of<'a>(chat: &'a str, path: &'a str) -> Card<'a> {
    Card {
        conversation_id: chat,
        turn: 1,
        path,
    }
}

/// The turns of a chat as the pane reads them now.
fn turns_now(state: &AppState, earlier: &ChatState, chat: &str) -> Vec<TurnDto> {
    open_in_state(state, earlier, chat).expect("opened").turns
}

/// A folder beside the notes folder whose `todo.md` is another file than the
/// one there.
fn another_folder(dir: &TempDir) -> std::path::PathBuf {
    let folder = dir.path().join("Vault");
    std::fs::create_dir(&folder).expect("folder");
    std::fs::write(folder.join("todo.md"), "another list\n").expect("its todo.md");
    jotra_tauri_lib::security::canonicalize_root(&folder).expect("canonical")
}

/// Requires `folder` to hold what [`another_folder`] put there and nothing else.
fn is_untouched(folder: &std::path::Path) {
    let names: Vec<_> = std::fs::read_dir(folder)
        .expect("list")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(names, ["todo.md"]);
    assert_eq!(
        std::fs::read_to_string(folder.join("todo.md")).expect("read"),
        "another list\n"
    );
}

#[test]
fn an_undo_after_a_folder_change_puts_back_the_file_that_was_changed() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_beside_its_data(&dir);
    let chats = ChatState::default();
    let note = state.notes_root().join("todo.md");
    let (_, file) = open_holding(&state, &note, b"my list\n");
    let before = sha256_hex(b"my list\n");
    let chat = offered(&state, "todo.md", &before, "my tidy list\n");
    let card = card_of(&chat, "todo.md");
    let applied = apply_card(
        &state,
        chats.earlier_texts(),
        "probe-host",
        card,
        "my tidy list\n",
        &before,
    )
    .expect("applied");
    let other = another_folder(&dir);
    use_notes_folder_at(&state, &other).expect("use the other folder");

    let offer = turns_now(&state, &chats, &chat)
        .remove(1)
        .proposals
        .remove(0);
    assert_eq!(offer.path, file, "the card names the file it changed");
    assert!(
        offer.undoable,
        "its tab is open and its earlier text is kept"
    );

    undo_card(
        &state,
        chats.earlier_texts(),
        "probe-host",
        card,
        &before,
        &applied.hash,
    )
    .expect("undone");

    assert_eq!(std::fs::read_to_string(&note).expect("read"), "my list\n");
    is_untouched(&other);
    let offer = turns_now(&state, &chats, &chat)
        .remove(1)
        .proposals
        .remove(0);
    assert!(offer.undone && !offer.undoable);
}

#[test]
fn an_undo_after_a_folder_change_is_refused_by_name_when_its_tab_is_closed() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_beside_its_data(&dir);
    let chats = ChatState::default();
    let (note, before) = seed_note(&state, "todo.md", "my list\n");
    let chat = offered(&state, "todo.md", &before, "my tidy list\n");
    let card = card_of(&chat, "todo.md");
    let applied = apply_card(
        &state,
        chats.earlier_texts(),
        "probe-host",
        card,
        "my tidy list\n",
        &before,
    )
    .expect("applied");
    let other = another_folder(&dir);
    use_notes_folder_at(&state, &other).expect("use the other folder");

    let offer = turns_now(&state, &chats, &chat)
        .remove(1)
        .proposals
        .remove(0);
    assert!(!offer.undoable, "nothing open reaches the file");

    let refused = undo_card(
        &state,
        chats.earlier_texts(),
        "probe-host",
        card,
        &before,
        &applied.hash,
    )
    .expect_err("nothing open reaches the file");

    assert_eq!(refused, "todo.md is not in your folder.");
    assert_eq!(
        std::fs::read_to_string(&note).expect("read"),
        "my tidy list\n"
    );
    is_untouched(&other);
}

#[test]
fn an_offer_applied_after_a_folder_change_writes_the_file_it_was_made_for() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_beside_its_data(&dir);
    let chats = ChatState::default();
    let note = state.notes_root().join("todo.md");
    open_holding(&state, &note, b"my list\n");
    let before = sha256_hex(b"my list\n");
    let chat = offered(&state, "todo.md", &before, "my tidy list\n");
    let card = card_of(&chat, "todo.md");
    let other = another_folder(&dir);
    use_notes_folder_at(&state, &other).expect("use the other folder");

    let applied = apply_card(
        &state,
        chats.earlier_texts(),
        "probe-host",
        card,
        "my tidy list\n",
        &before,
    );

    is_untouched(&other);
    assert!(applied.expect("applied").undoable);
    assert_eq!(
        std::fs::read_to_string(&note).expect("read"),
        "my tidy list\n"
    );
    let offer = turns_now(&state, &chats, &chat)
        .remove(1)
        .proposals
        .remove(0);
    assert_eq!(offer.status, ProposalStatus::Applied);
}

#[test]
fn an_offer_discarded_after_a_folder_change_is_logged_for_its_own_file() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_beside_its_data(&dir);
    let note = state.notes_root().join("todo.md");
    let (_, file) = open_holding(&state, &note, b"my list\n");
    let chat = offered(&state, "todo.md", &sha256_hex(b"my list\n"), "tidy\n");
    use_notes_folder_at(&state, &another_folder(&dir)).expect("use the other folder");

    discard_card(&state, "probe-host", card_of(&chat, "todo.md")).expect("discarded");

    let records = jotra_storage::activity_log::read_recent(&state.jotra_dir, usize::MAX);
    let record = records
        .iter()
        .find(|record| record.action == "discard_proposal")
        .expect("a record of the discard");
    assert_eq!(record.path.as_deref(), Some(std::path::Path::new(&file)));
    let offer = turns_now(&state, &ChatState::default(), &chat)
        .remove(1)
        .proposals
        .remove(0);
    assert_eq!(offer.status, ProposalStatus::Discarded);
}

#[test]
fn a_chat_goes_with_the_folder_when_it_moves() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_beside_its_data(&dir);
    let chats = ChatState::default();
    let (_, before) = seed_note(&state, "todo.md", "my list\n");
    let chat = offered(&state, "todo.md", &before, "my tidy list\n");
    let to = dir.path().join("Moved");
    move_notes_folder_to(&state, &to).expect("moved");

    let turns = turns_now(&state, &chats, &chat);
    assert_eq!(turns[0].attachments[0].path, "todo.md");
    assert_eq!(turns[1].proposals[0].path, "todo.md");

    apply_card(
        &state,
        chats.earlier_texts(),
        "probe-host",
        card_of(&chat, "todo.md"),
        "my tidy list\n",
        &before,
    )
    .expect("applied");
    assert_eq!(
        std::fs::read_to_string(to.join("todo.md")).expect("read"),
        "my tidy list\n"
    );
}

#[test]
fn a_chat_with_no_folder_recorded_belongs_to_the_folder_that_was_left() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_beside_its_data(&dir);
    let (note, before) = seed_note(&state, "todo.md", "my list\n");
    let chat = offered(&state, "todo.md", &before, "my tidy list\n");
    let changed_at = forget_folder(&state, &chat).updated_at;

    use_notes_folder_at(&state, &another_folder(&dir)).expect("use the other folder");

    let opened = open_in_state(&state, &ChatState::default(), &chat).expect("opened");
    let file = canonicalize_for_authorization(&note).expect("canonical");
    assert_eq!(opened.turns[0].attachments[0].path, file);
    assert_eq!(opened.turns[1].proposals[0].path, file);
    assert_eq!(opened.updated_at, changed_at, "nobody wrote in the chat");
}

/// An apply to a file outside the notes folder holds its earlier text for the
/// session, and its folder can be the one in use by the time of the undo.
#[test]
fn an_undo_finds_the_earlier_text_once_the_folder_of_its_file_is_in_use() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_beside_its_data(&dir);
    let other = another_folder(&dir);
    let (_, path) = open_holding(&state, &other.join("todo.md"), b"another list\n");
    let before = sha256_hex(b"another list\n");
    let earlier = EarlierTexts::default();
    let applied = apply_proposal_to_state(
        &state,
        &earlier,
        "probe-host",
        &path,
        "a tidy list\n",
        &before,
    )
    .expect("applied");
    use_notes_folder_at(&state, &other).expect("use its folder");

    undo_proposal_to_state(
        &state,
        &earlier,
        "probe-host",
        &path,
        &before,
        &applied.hash,
    )
    .expect("undone");

    is_untouched(&other);
}

/// Runs `work` while no conversation file can be written.
#[cfg(unix)]
fn with_chats_locked<T>(state: &AppState, work: impl FnOnce() -> T) -> T {
    use std::os::unix::fs::PermissionsExt;

    let chats = state.jotra_dir.join("chats");
    let allow = |mode| {
        std::fs::set_permissions(&chats, std::fs::Permissions::from_mode(mode)).expect("chmod")
    };
    allow(0o555);
    let done = work();
    allow(0o755);
    done
}

#[cfg(unix)]
#[test]
fn a_folder_change_the_chats_cannot_record_does_not_happen() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_beside_its_data(&dir);
    let (_, before) = seed_note(&state, "todo.md", "my list\n");
    let chat = offered(&state, "todo.md", &before, "my tidy list\n");
    forget_folder(&state, &chat);
    let in_use = state.notes_root();
    let other = another_folder(&dir);

    let refused = with_chats_locked(&state, || use_notes_folder_at(&state, &other));

    assert_eq!(
        refused.expect_err("refused"),
        "Jotra could not save your chats, so the folder was not changed."
    );
    assert_eq!(state.notes_root(), in_use);
    use_notes_folder_at(&state, &other).expect("once they can be saved");
}

#[cfg(unix)]
#[test]
fn a_discard_that_is_not_recorded_says_so_and_is_not_logged() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_beside_its_data(&dir);
    let (_, before) = seed_note(&state, "todo.md", "my list\n");
    let chat = offered(&state, "todo.md", &before, "my tidy list\n");

    let refused = with_chats_locked(&state, || {
        discard_card(&state, "probe-host", card_of(&chat, "todo.md"))
    });

    assert_eq!(
        refused.expect_err("refused"),
        "Jotra could not save this chat."
    );
    let records = jotra_storage::activity_log::read_recent(&state.jotra_dir, usize::MAX);
    assert!(!records
        .iter()
        .any(|record| record.action == "discard_proposal"));
    let offer = turns_now(&state, &ChatState::default(), &chat)
        .remove(1)
        .proposals
        .remove(0);
    assert_eq!(offer.status, ProposalStatus::Pending);
}
