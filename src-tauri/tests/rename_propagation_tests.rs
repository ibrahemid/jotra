//! A rename that carries the notes linking to it (spec L3).
//!
//! Each command is exercised through its Tauri-free inner function against a
//! real notes folder and a real index, so what is asserted is what the editor
//! receives: the count before the rename, the files rewritten, and the files
//! named as left alone.

#[path = "support/app_state.rs"]
mod app_state;
#[path = "support/opened_folder.rs"]
mod opened_folder;

use app_state::AppStateBuilder;
use opened_folder::OpenedFolder;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jotra_core::buffer::document::{BufferDocument, BufferStatus};
use jotra_core::text_encoding::TextEncoding;
use jotra_storage::database::connection::open_database;
#[cfg(unix)]
use jotra_tauri_lib::commands::buffer::ERR_READ_ONLY_DESTINATION;
use jotra_tauri_lib::commands::buffer::{
    close_buffer_inner, read_buffer_content_inner, reopen_with_encoding_inner,
    save_buffer_content_inner, ERR_FILE_CHANGED_ON_DISK,
};
use jotra_tauri_lib::commands::file::open_file_from_path;
use jotra_tauri_lib::commands::notes::{
    count_links_to_inner, new_note_named_inner, note_path_for_id, rename_note_with_links_inner,
    rename_note_with_undo, undo_rename_with_links_inner, use_notes_folder_at,
    ERR_LINK_NAME_NOT_UNIQUE, ERR_LINK_NOT_FOUND, NOT_IN_FOLDER_TO_RENAME, NO_RENAME_TO_UNDO,
};
use jotra_tauri_lib::commands::workspace::{
    clear_workspace_root_inner, set_workspace_root_from_path,
};
use jotra_tauri_lib::security::RenameUndo;
use jotra_tauri_lib::security::{canonicalize_for_authorization, canonicalize_root};
use jotra_tauri_lib::state::AppState;
use tempfile::TempDir;

fn make_state(dir: &TempDir) -> AppState {
    AppStateBuilder::new(dir.path()).build()
}

/// A notes folder holding `notes`, indexed once, with the app state over it.
fn seeded(notes: &[(&str, &str)]) -> (TempDir, AppState) {
    let dir = TempDir::new().expect("temp dir");
    let state = make_state(&dir);
    for (name, body) in notes {
        let path = note(&state, name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent");
        }
        std::fs::write(&path, body).expect("write note");
    }
    reindex(&state);
    (dir, state)
}

fn reindex(state: &AppState) {
    state
        .notes_index
        .reconcile(&state.notes_root(), &|| false, &|_| false)
        .expect("reconcile");
}

fn note(state: &AppState, name: &str) -> std::path::PathBuf {
    name.split('/')
        .fold(state.notes_root().to_path_buf(), |path, part| {
            path.join(part)
        })
}

fn path_text(state: &AppState, name: &str) -> String {
    note(state, name).to_string_lossy().into_owned()
}

fn read(state: &AppState, name: &str) -> String {
    std::fs::read_to_string(note(state, name)).expect("read")
}

#[test]
fn the_count_names_the_notes_that_link_here() {
    let (_dir, state) = seeded(&[
        ("Old note.md", "the note itself\n"),
        ("First.md", "see [[Old note]]\n"),
        (
            "Second.md",
            "see [[Old note|the one]] and [[Old note#Later]]\n",
        ),
        ("Third.md", "links [[Somewhere else]]\n"),
    ]);

    let count = count_links_to_inner(&state, &path_text(&state, "Old note.md")).expect("count");

    assert_eq!(count, 2, "two notes link here, across three links");
}

#[test]
fn a_note_nothing_links_to_counts_nothing() {
    let (_dir, state) = seeded(&[("Old note.md", "the note itself\n")]);

    let count = count_links_to_inner(&state, &path_text(&state, "Old note.md")).expect("count");

    assert_eq!(count, 0);
}

#[test]
fn a_rename_rewrites_the_notes_that_link_to_it() {
    let (_dir, state) = seeded(&[
        ("Old note.md", "the note itself\n"),
        ("First.md", "see [[Old note|the one]]\n"),
        ("Second.md", "see [a](Old%20note.md#later)\n"),
    ]);

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", true)
            .expect("rename");

    assert_eq!(outcome.renamed_path, path_text(&state, "New note.md"));
    assert_eq!(outcome.updated, 2);
    assert!(outcome.skipped.is_empty());
    assert_eq!(read(&state, "First.md"), "see [[New note|the one]]\n");
    assert_eq!(read(&state, "Second.md"), "see [a](New%20note.md#later)\n");
}

#[test]
fn a_rename_that_was_not_asked_to_update_links_leaves_them_alone() {
    let (_dir, state) = seeded(&[
        ("Old note.md", "the note itself\n"),
        ("First.md", "see [[Old note]]\n"),
    ]);

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", false)
            .expect("rename");

    assert_eq!(outcome.updated, 0);
    assert!(outcome.updated_paths.is_empty());
    assert!(outcome.skipped.is_empty());
    assert_eq!(read(&state, "First.md"), "see [[Old note]]\n");
    assert!(note(&state, "New note.md").exists());
}

#[test]
fn the_index_follows_the_rename_so_the_links_can_be_put_back() {
    let (_dir, state) = seeded(&[
        ("Old note.md", "the note itself\n"),
        ("First.md", "see [[Old note]]\n"),
    ]);

    rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", true)
        .expect("rename");

    let count = count_links_to_inner(&state, &path_text(&state, "New note.md")).expect("count");
    assert_eq!(count, 1, "the index still names the note by its old path");
}

#[test]
fn a_file_that_cannot_be_read_is_named_rather_than_rewritten() {
    let (_dir, state) = seeded(&[
        ("Old note.md", "the note itself\n"),
        ("First.md", "see [[Old note]]\n"),
    ]);
    // The file goes between the index naming it and the rewrite reaching it.
    // A file that is not downloaded is refused the same way, one layer down,
    // where the eviction flag can be simulated on every platform:
    // `jotra-storage`'s `note_link_rewrite_tests`.
    std::fs::remove_file(note(&state, "First.md")).expect("remove");

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", true)
            .expect("rename");

    assert_eq!(outcome.updated, 0);
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(outcome.skipped[0].path, path_text(&state, "First.md"));
    assert_eq!(outcome.skipped[0].reason, "ERR_FILE_MISSING");
}

#[cfg(unix)]
#[test]
fn a_read_only_note_is_named_rather_than_rewritten() {
    use std::os::unix::fs::PermissionsExt;

    let (_dir, state) = seeded(&[
        ("Old note.md", "the note itself\n"),
        ("First.md", "see [[Old note]]\n"),
    ]);
    let first = note(&state, "First.md");
    std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o444)).expect("chmod");

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", true)
            .expect("rename");

    std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    assert_eq!(outcome.updated, 0);
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(outcome.skipped[0].reason, ERR_READ_ONLY_DESTINATION);
    assert_eq!(read(&state, "First.md"), "see [[Old note]]\n");
    assert!(
        note(&state, "New note.md").exists(),
        "a file that could not be rewritten put the rename back"
    );
}

#[test]
fn an_ambiguous_link_is_left_alone() {
    let (_dir, state) = seeded(&[
        ("one/Note.md", "one of two\n"),
        ("two/Note.md", "two of two\n"),
        ("Reader.md", "see [[Note]]\n"),
    ]);

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "one/Note.md"), "Renamed", true)
            .expect("rename");

    assert_eq!(outcome.updated, 0);
    assert!(outcome.skipped.is_empty());
    assert_eq!(
        read(&state, "Reader.md"),
        "see [[Note]]\n",
        "a link naming two notes was rewritten to one of them"
    );
}

/// The mixed file: one link written with the folder, one bare link that
/// reaches the *other* note of that name. The file is rewritten for the first
/// and the second is left where it points.
#[test]
fn a_bare_link_reaching_another_note_of_the_same_name_is_left_alone() {
    let (_dir, state) = seeded(&[
        ("one/Note.md", "one of two\n"),
        ("two/Note.md", "two of two\n"),
        ("two/Reader.md", "see [[one/Note]] and [[Note]]\n"),
    ]);

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "one/Note.md"), "Renamed", true)
            .expect("rename");

    assert_eq!(outcome.updated, 1);
    assert!(outcome.skipped.is_empty());
    assert_eq!(
        read(&state, "two/Reader.md"),
        "see [[one/Renamed]] and [[Note]]\n",
        "a link reaching the other note of this name was repointed"
    );
    assert_eq!(read(&state, "two/Note.md"), "two of two\n");
}

/// The renamed note is never in the list of notes left unchanged: that list
/// names the other notes, and a note cannot be left holding a link to itself
/// under a name it no longer has.
#[test]
fn the_renamed_note_is_not_named_among_the_notes_left_unchanged() {
    let (_dir, state) = seeded(&[("Old note.md", "this is [[Old note]] itself\n")]);
    // The index says the note links to itself; the file no longer does.
    std::fs::write(note(&state, "Old note.md"), "nothing links anywhere\n").expect("write");

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", false)
            .expect("rename");

    assert_eq!(outcome.updated, 0);
    assert!(
        outcome.skipped.is_empty(),
        "the renamed note named itself as left unchanged: {:?}",
        outcome.skipped
    );
}

/// A second note of the same name that the index will not hold, because it is
/// over the size the index takes. It is still on disk, so a bare link might
/// mean it, and the file holding that link is left as it is and named.
#[test]
fn a_note_too_big_for_the_index_still_makes_a_bare_link_ambiguous() {
    let (_dir, state) = seeded(&[
        ("one/Note.md", "one of two\n"),
        ("two/Reader.md", "see [[one/Note]] and [[Note]]\n"),
    ]);
    std::fs::write(note(&state, "two/Note.md"), "x".repeat(5 * 1024 * 1024 + 1)).expect("write");
    reindex(&state);

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "one/Note.md"), "Renamed", true)
            .expect("rename");

    assert_eq!(outcome.updated, 0);
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(outcome.skipped[0].path, path_text(&state, "two/Reader.md"));
    assert_eq!(outcome.skipped[0].reason, ERR_LINK_NAME_NOT_UNIQUE);
    assert_eq!(
        read(&state, "two/Reader.md"),
        "see [[one/Note]] and [[Note]]\n",
        "a link that might mean a note the index never saw was rewritten"
    );
}

/// The other side of that: the rename reads the folder the way the index
/// reads it. A file in a folder the index prunes is not a note a link can
/// reach, and a file that is not note text never makes a name ambiguous — a
/// notes folder kept in git holds a `.git/index`, and a note called
/// `index.md` is ordinary.
#[test]
fn a_file_the_index_would_never_hold_does_not_make_a_bare_link_ambiguous() {
    let (_dir, state) = seeded(&[
        ("one/index.md", "one of one\n"),
        (".obsidian/index.md", "a key map\n"),
        ("two/Reader.md", "see [[one/index]] and [[index]]\n"),
    ]);
    std::fs::create_dir_all(note(&state, ".git")).expect("folder");
    std::fs::write(note(&state, ".git/index"), [0u8, 1, 2, 3, 4]).expect("write");

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "one/index.md"), "Renamed", true)
            .expect("rename");

    assert_eq!(outcome.updated, 1);
    assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
    assert_eq!(
        read(&state, "two/Reader.md"),
        "see [[one/Renamed]] and [[Renamed]]\n"
    );
}

/// The same folder read for kind rather than for where it is. A file that is
/// not note text is not a second note, in a folder nothing prunes: a notes
/// folder can hold a `bin/Note` and a note called `Note.md` at once.
#[test]
fn a_file_that_is_not_note_text_does_not_make_a_bare_link_ambiguous() {
    let (_dir, state) = seeded(&[
        ("one/Note.md", "the only note of that name\n"),
        ("two/Reader.md", "see [[Note]]\n"),
    ]);
    std::fs::create_dir_all(note(&state, "bin")).expect("folder");
    std::fs::write(note(&state, "bin/Note"), [0u8, 159, 146, 150, 0, 1]).expect("write");

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "one/Note.md"), "Renamed", true)
            .expect("rename");

    assert_eq!(outcome.updated, 1);
    assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
    assert_eq!(read(&state, "two/Reader.md"), "see [[Renamed]]\n");
}

/// A symlinked note is a note under the name the symlink carries. The index
/// walk does not follow it, so nothing else in the app resolves a link to it,
/// and a rename that repointed the link past it would be the one surface that
/// did.
#[cfg(unix)]
#[test]
fn a_note_reached_through_a_symlink_makes_a_bare_link_ambiguous() {
    let outside = TempDir::new().expect("temp dir");
    let real = outside.path().join("Note.md");
    std::fs::write(&real, "the other note\n").expect("write");
    let (_dir, state) = seeded(&[
        ("one/Note.md", "one of two\n"),
        ("two/Reader.md", "see [[one/Note]] and [[Note]]\n"),
    ]);
    std::os::unix::fs::symlink(&real, note(&state, "two/Note.md")).expect("symlink");

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "one/Note.md"), "Renamed", true)
            .expect("rename");

    assert_eq!(outcome.updated, 0);
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(outcome.skipped[0].reason, ERR_LINK_NAME_NOT_UNIQUE);
    assert_eq!(
        outcome.skipped[0].other_path.as_deref(),
        Some(path_text(&state, "two/Note.md").as_str()),
        "the note the link could have meant is named where a person can find it"
    );
    assert_eq!(
        read(&state, "two/Reader.md"),
        "see [[one/Note]] and [[Note]]\n"
    );
}

/// A link writes a name, and the name a symlink answers to is its own. What it
/// points at decides which file it is, never which links reach it.
#[cfg(unix)]
#[test]
fn a_symlink_is_a_twin_under_the_name_it_carries() {
    let outside = TempDir::new().expect("temp dir");
    let real = outside.path().join("Elsewhere.md");
    std::fs::write(&real, "the other note\n").expect("write");
    let (_dir, state) = seeded(&[
        ("one/Note.md", "one of two\n"),
        ("two/Reader.md", "see [[Note]]\n"),
    ]);
    std::os::unix::fs::symlink(&real, note(&state, "two/Note.md")).expect("symlink");

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "one/Note.md"), "Renamed", true)
            .expect("rename");

    assert_eq!(outcome.updated, 0);
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(outcome.skipped[0].reason, ERR_LINK_NAME_NOT_UNIQUE);
    assert_eq!(
        outcome.skipped[0].other_path.as_deref(),
        Some(path_text(&state, "two/Note.md").as_str())
    );
    assert_eq!(read(&state, "two/Reader.md"), "see [[Note]]\n");
}

/// A symlink pointing at the renamed note is another name for it, not a second
/// note, so it settles nothing and the rename goes through.
#[cfg(unix)]
#[test]
fn a_symlink_to_the_renamed_note_is_not_a_second_note() {
    let (_dir, state) = seeded(&[
        ("one/Note.md", "the note itself\n"),
        ("two/Reader.md", "see [[one/Note]] and [[Note]]\n"),
    ]);
    std::os::unix::fs::symlink(note(&state, "one/Note.md"), note(&state, "two/Note.md"))
        .expect("symlink");

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "one/Note.md"), "Renamed", true)
            .expect("rename");

    assert_eq!(outcome.updated, 1);
    assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
    assert_eq!(
        read(&state, "two/Reader.md"),
        "see [[one/Renamed]] and [[Renamed]]\n"
    );
}

/// The reindex after a rename can fail, and the undo still has to work: it
/// knows the files the rename rewrote and where the note is, and asks the
/// index for nothing it cannot do without.
#[test]
fn undo_puts_the_links_back_with_the_note_gone_from_the_index() {
    let before_first = "see [[Old note]]\n";
    let (_dir, state) = seeded(&[
        ("Old note.md", "the note itself\n"),
        ("First.md", before_first),
    ]);

    let renamed =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", true)
            .expect("rename");
    assert_eq!(renamed.updated, 1);

    // What a failed `index_path` after the rename leaves behind.
    state
        .notes_index
        .forget_path(std::path::Path::new(&renamed.renamed_path))
        .expect("forget");

    let undone = undo_rename_with_links_inner(
        &state,
        renamed.undo_token.as_deref().expect("an undo token"),
    )
    .expect("undo");

    assert_eq!(undone.updated, 1);
    assert!(undone.skipped.is_empty());
    assert_eq!(read(&state, "First.md"), before_first);
    assert!(note(&state, "Old note.md").exists());
}

/// A file the index named that holds no link to rewrite: nothing failed and
/// nothing was written, and it is named anyway, because from the outside it is
/// a file left holding its old links.
#[test]
fn a_file_the_index_named_that_holds_no_link_is_reported() {
    let (_dir, state) = seeded(&[
        ("Old note.md", "the note itself\n"),
        ("First.md", "see [[Old note]]\n"),
    ]);
    std::fs::write(note(&state, "First.md"), "somebody took the link out\n").expect("write");

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", true)
            .expect("rename");

    assert_eq!(outcome.updated, 0);
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(outcome.skipped[0].path, path_text(&state, "First.md"));
    assert_eq!(outcome.skipped[0].reason, ERR_LINK_NOT_FOUND);
}

#[test]
fn a_link_carrying_another_folder_is_left_alone() {
    let (_dir, state) = seeded(&[
        ("ideas/Note.md", "the note itself\n"),
        ("Reader.md", "see [[archive/Note]] and [[ideas/Note]]\n"),
    ]);

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "ideas/Note.md"), "Renamed", true)
            .expect("rename");

    assert_eq!(outcome.updated, 1);
    assert_eq!(
        read(&state, "Reader.md"),
        "see [[archive/Note]] and [[ideas/Renamed]]\n"
    );
}

#[test]
fn undo_puts_the_name_and_every_rewritten_link_back() {
    let before_first = "see [[Old note|the one]]\n";
    let before_second = "see [a](Old%20note.md#later)\n";
    let (_dir, state) = seeded(&[
        ("Old note.md", "the note itself\n"),
        ("First.md", before_first),
        ("Second.md", before_second),
    ]);

    let renamed =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", true)
            .expect("rename");

    let undone = undo_rename_with_links_inner(
        &state,
        renamed.undo_token.as_deref().expect("an undo token"),
    )
    .expect("undo");

    assert_eq!(undone.renamed_path, path_text(&state, "Old note.md"));
    assert_eq!(undone.updated, 2);
    assert!(undone.skipped.is_empty());
    assert_eq!(read(&state, "First.md"), before_first);
    assert_eq!(read(&state, "Second.md"), before_second);
    assert!(!note(&state, "New note.md").exists());
}

#[test]
fn undo_names_a_file_that_changed_since_the_rename() {
    let (_dir, state) = seeded(&[
        ("Old note.md", "the note itself\n"),
        ("First.md", "see [[Old note]]\n"),
    ]);
    let renamed =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", true)
            .expect("rename");
    std::fs::remove_file(note(&state, "First.md")).expect("remove");

    let undone = undo_rename_with_links_inner(
        &state,
        renamed.undo_token.as_deref().expect("an undo token"),
    )
    .expect("undo");

    assert_eq!(undone.updated, 0);
    assert_eq!(undone.skipped.len(), 1);
    assert_eq!(undone.skipped[0].reason, "ERR_FILE_MISSING");
    assert!(
        note(&state, "Old note.md").exists(),
        "the file kept the name the undo was meant to take off it"
    );
}

#[test]
fn a_note_that_links_to_itself_follows_its_own_rename() {
    let (_dir, state) = seeded(&[("Old note.md", "this is [[Old note]] itself\n")]);

    let count = count_links_to_inner(&state, &path_text(&state, "Old note.md")).expect("count");
    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", true)
            .expect("rename");

    assert_eq!(count, 0, "the note itself is not another note linking here");
    assert_eq!(outcome.updated, 1);
    assert_eq!(read(&state, "New note.md"), "this is [[New note]] itself\n");
}

/// Turning the offer down answers for the other notes. The renamed note's own
/// link to itself is not one of them, and is carried anyway.
#[test]
fn a_self_link_follows_the_rename_even_when_the_offer_is_turned_down() {
    let (_dir, state) = seeded(&[
        ("Old note.md", "this is [[Old note]] itself\n"),
        ("First.md", "see [[Old note]]\n"),
    ]);

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", false)
            .expect("rename");

    assert_eq!(outcome.updated, 1);
    assert_eq!(read(&state, "New note.md"), "this is [[New note]] itself\n");
    assert_eq!(
        read(&state, "First.md"),
        "see [[Old note]]\n",
        "the other note was left as the person asked"
    );
}

/// The codes the editor writes its sentences from, kept honest: a reason is a
/// bare code, never a code followed by an operating system's message.
#[test]
fn every_reason_is_a_bare_failure_code() {
    let (_dir, state) = seeded(&[
        ("Old note.md", "the note itself\n"),
        ("First.md", "see [[Old note]]\n"),
    ]);
    std::fs::remove_file(note(&state, "First.md")).expect("remove");

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", true)
            .expect("rename");

    for skipped in &outcome.skipped {
        assert!(
            skipped.reason.starts_with("ERR_") && !skipped.reason.contains(' '),
            "{} is not a bare code",
            skipped.reason
        );
    }
}

#[test]
fn a_note_something_else_rewrote_is_named_rather_than_rewritten() {
    let (_dir, state) = seeded(&[("Old note.md", "the note itself\n")]);
    // Markdown, because a plain-text file holds no links (ADR-041 section 2).
    let linking = new_note_named_inner(&state, "Linking.md").expect("new note");
    save_buffer_content_inner(&state, &linking.id, "see [[Old note]]\n").expect("save");
    let path = {
        let store = state.store.lock().expect("lock");
        store
            .get(&linking.id)
            .expect("row")
            .source_path
            .expect("file")
    };
    reindex(&state);
    std::fs::write(&path, "somebody else wrote this, and [[Old note]]\n").expect("outside write");

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", true)
            .expect("rename");

    assert_eq!(outcome.updated, 0);
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(outcome.skipped[0].path, path);
    assert_eq!(outcome.skipped[0].reason, ERR_FILE_CHANGED_ON_DISK);
    assert_eq!(
        std::fs::read_to_string(&path).expect("read"),
        "somebody else wrote this, and [[Old note]]\n",
        "the rewrite carried text Jotra had never seen"
    );
}

/// What note `id`'s tab shows once it has read its file again.
fn shown(state: &AppState, id: &str) -> String {
    let text = read_buffer_content_inner(state, id).expect("the tab reads its file");
    String::from_utf8(text).expect("UTF-8")
}

/// A note in the folder holding `bytes`, open in a tab that reads it in
/// `encoding`, which the person chose.
fn open_in(state: &AppState, name: &str, bytes: &[u8], encoding: &str) -> String {
    let path = note(state, name);
    std::fs::write(&path, bytes).expect("write");
    let canonical = canonicalize_for_authorization(&path).expect("canonical");
    state.authorized_paths.record_for_open(canonical.clone());
    let opened = open_file_from_path(state, &canonical).expect("open");
    let id = opened.doc.expect("the file opened").id;
    reopen_with_encoding_inner(state, &id, encoding).expect("reopens");
    id
}

#[test]
fn a_rename_writes_the_new_name_in_the_encoding_the_tab_reads_the_note_in() {
    let (_dir, state) = seeded(&[("Old note.md", "the note itself\n")]);
    let bytes = TextEncoding::from_label("windows-1251")
        .expect("an encoding")
        .encode("Привет! Встретимся завтра утром у метро. [[Old note]]\n")
        .expect("Windows-1251 text")
        .into_owned();
    let id = open_in(&state, "Call.md", &bytes, "KOI8-R");
    let before = shown(&state, &id);
    reindex(&state);

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "Заметка", true)
            .expect("rename");

    assert_eq!(outcome.updated, 1, "{:?}", outcome.skipped);
    assert_eq!(
        shown(&state, &id),
        before.replace("[[Old note]]", "[[Заметка]]")
    );
}

#[test]
fn a_rewritten_note_is_read_in_its_encoding_whatever_its_bytes_look_like() {
    // Two characters whose GBK bytes are also two characters of UTF-8.
    let (_dir, state) = seeded(&[("Old note.md", "the note itself\n")]);
    let text = |link: &str| format!("模式 [[{link}]]\n");
    let bytes = TextEncoding::from_label("GBK")
        .expect("an encoding")
        .encode(&text("Old note"))
        .expect("GBK text")
        .into_owned();
    let id = open_in(&state, "Mode.md", &bytes, "GBK");
    assert_eq!(shown(&state, &id), text("Old note"));
    reindex(&state);

    rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", true)
        .expect("rename");

    assert_eq!(shown(&state, &id), text("New note"));
}

#[test]
fn a_link_rewrite_of_an_open_note_waits_for_its_tabs_turn() {
    let (_dir, state) = seeded(&[("Old note.md", "the note itself\n")]);
    let linking = new_note_named_inner(&state, "Linking.md").expect("new note");
    save_buffer_content_inner(&state, &linking.id, "see [[Old note]]\n").expect("save");
    let path = {
        let store = state.store.lock().expect("lock");
        store
            .get(&linking.id)
            .expect("row")
            .source_path
            .expect("file")
    };
    reindex(&state);
    let old = path_text(&state, "Old note.md");

    let held = state.buffer_writes.turn(&linking.id);
    std::thread::scope(|scope| {
        let rename = scope.spawn(|| rename_note_with_links_inner(&state, &old, "New note", true));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "see [[Old note]]\n",
            "the rewrite wrote the open note while a save of it held its turn"
        );
        drop(held);
        let outcome = rename.join().expect("the rename thread").expect("rename");
        assert_eq!(outcome.updated, 1);
    });
    assert_eq!(
        std::fs::read_to_string(&path).expect("read"),
        "see [[New note]]\n"
    );
}

#[test]
fn a_link_rewrite_waits_for_the_write_lock_another_writer_holds() {
    let (_dir, state) = seeded(&[
        ("Old note.md", "the note itself\n"),
        ("First.md", "see [[Old note]]\n"),
    ]);
    let lock = jotra_storage::write_lock::WriteLock::in_data_folder(&state.jotra_dir);
    let held = lock.hold().expect("the lock is free");
    let old = path_text(&state, "Old note.md");

    std::thread::scope(|scope| {
        let rename = scope.spawn(|| rename_note_with_links_inner(&state, &old, "New note", true));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(
            read(&state, "First.md"),
            "see [[Old note]]\n",
            "the rewrite wrote while another writer held the data folder's lock"
        );
        drop(held);
        let outcome = rename.join().expect("the rename thread").expect("rename");
        assert_eq!(outcome.updated, 1);
    });
    assert_eq!(read(&state, "First.md"), "see [[New note]]\n");
}

/// Where the walk below stands with the note it reached first.
#[derive(Debug)]
enum RenameDuringWalk {
    /// Neither note reached yet.
    Waiting,
    /// The walk reached this note, and it was renamed with its links.
    Renamed(
        std::path::PathBuf,
        jotra_tauri_lib::commands::notes::RenamePropagationDto,
    ),
    /// The walk moved on, and the rename was undone.
    Undone(std::path::PathBuf),
}

/// A rename and its undo made while a walk is under way neither stop the walk
/// nor lose the note. The walk reads every note it had not read yet, and the
/// note the undo put back is in the index when the walk ends, under its own
/// name, with the link to it resolved.
///
/// The store is wired the way `AppState::initialize` wires it, and the walk
/// polls what the app's walk polls: shutdown, and whether the notes folder
/// moved since it started. The renamed note is whichever of two the walk
/// reaches first, so the walk always reaches the other one after it.
#[test]
fn a_rename_and_its_undo_during_a_walk_leave_the_walk_running_and_the_note_indexed() {
    use jotra_core::notes::links::Resolution;
    use jotra_storage::notes_index::index_key;
    use std::cell::RefCell;
    use std::sync::atomic::Ordering;

    let (_dir, state) = seeded(&[
        ("Home.md", "see [[Plan]] and [[Kestrel]]\n"),
        ("a/Plan.md", "plan body\n"),
        ("b/Kestrel.md", "kestrel body\n"),
    ]);
    {
        let mut store = state.store.lock().expect("store");
        store.set_notes_root(state.notes_root());
        store.set_notes_index(Arc::clone(&state.notes_index));
    }
    let late: Vec<std::path::PathBuf> = (0..12)
        .map(|idx| {
            let path = note(&state, &format!("c/late-{idx:02}.md"));
            std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
            std::fs::write(&path, "written after the last walk\n").expect("write");
            path
        })
        .collect();
    let candidates = [note(&state, "a/Plan.md"), note(&state, "b/Kestrel.md")];

    let index = Arc::clone(&state.notes_index);
    let cancel = Arc::clone(&state.notes_index_cancel);
    let generation = index.generation();
    let cancelled = || cancel.load(Ordering::Relaxed) || index.generation() != generation;
    let step = RefCell::new(RenameDuringWalk::Waiting);
    let hook = |path: &std::path::Path| {
        let mut step = step.borrow_mut();
        match &*step {
            RenameDuringWalk::Waiting if candidates.iter().any(|note| note == path) => {
                let stem = path.file_stem().expect("stem").to_string_lossy();
                let renamed = rename_note_with_links_inner(
                    &state,
                    &path.to_string_lossy(),
                    &format!("{stem} 2"),
                    true,
                )
                .expect("rename during the walk");
                *step = RenameDuringWalk::Renamed(path.to_path_buf(), renamed);
            }
            RenameDuringWalk::Renamed(original, renamed) => {
                let original = original.clone();
                undo_rename_with_links_inner(
                    &state,
                    renamed.undo_token.as_deref().expect("an undo token"),
                )
                .expect("undo during the walk");
                *step = RenameDuringWalk::Undone(original);
            }
            _ => {}
        }
        false
    };
    let outcome = index
        .reconcile(&state.notes_root(), &cancelled, &hook)
        .expect("walk");

    assert!(!outcome.cancelled, "a rename stopped the walk under way");
    let RenameDuringWalk::Undone(original) = step.into_inner() else {
        panic!("the walk did not reach a note after the renamed one");
    };
    let indexed: Vec<String> = index
        .snapshot()
        .expect("snapshot")
        .into_iter()
        .map(|(path, ..)| path)
        .collect();
    for path in &late {
        assert!(
            indexed.contains(&index_key(path)),
            "{} was never read",
            path.display()
        );
    }
    assert!(original.exists());
    assert!(
        indexed.contains(&index_key(&original)),
        "the note the undo put back is missing from the index"
    );
    let stem = original
        .file_stem()
        .expect("stem")
        .to_string_lossy()
        .into_owned();
    let renamed_key = index_key(&original.with_file_name(format!("{stem} 2.md")));
    assert!(
        !indexed.contains(&renamed_key),
        "the name the undo left is still indexed"
    );
    assert_eq!(
        index
            .resolve_link(&path_text(&state, "Home.md"), &stem)
            .expect("resolve"),
        Resolution::Resolved(index_key(&original))
    );
}

/// The path comes from the webview, so a file outside the notes folder is
/// refused before anything moves: a renamed `~/.zshrc` is the attack.
#[test]
fn a_rename_with_links_refuses_a_file_outside_the_notes_folder() {
    let (dir, state) = seeded(&[("First.md", "see [[outside]]\n")]);
    let outside = dir.path().join("outside.md");
    std::fs::write(&outside, "not a note\n").expect("write");

    let refused = rename_note_with_links_inner(&state, &outside.to_string_lossy(), "moved", true);

    assert_eq!(refused, Err(NOT_IN_FOLDER_TO_RENAME.to_string()));
    assert!(outside.exists(), "the file outside the folder was renamed");
    assert!(!dir.path().join("moved.md").exists());
    assert_eq!(read(&state, "First.md"), "see [[outside]]\n");
}

/// A link inside the folder that resolves outside it is the same file, and is
/// refused the same way.
#[cfg(unix)]
#[test]
fn a_rename_with_links_refuses_a_symlink_that_leaves_the_folder() {
    let (dir, state) = seeded(&[]);
    let outside = dir.path().join("target.md");
    std::fs::write(&outside, "not a note\n").expect("write");
    let link = note(&state, "Linked.md");
    std::os::unix::fs::symlink(&outside, &link).expect("symlink");

    let refused = rename_note_with_links_inner(&state, &link.to_string_lossy(), "moved", true);

    assert_eq!(refused, Err(NOT_IN_FOLDER_TO_RENAME.to_string()));
    assert!(link.exists());
    assert_eq!(
        std::fs::read_to_string(&outside).expect("read"),
        "not a note\n"
    );
}

/// The undo names no path: a token the rename did not hand out puts nothing
/// back, and the one it did is spent by the first undo.
#[test]
fn an_undo_runs_once_and_only_for_the_token_its_rename_handed_out() {
    let before_first = "see [[Old note]]\n";
    let (_dir, state) = seeded(&[
        ("Old note.md", "the note itself\n"),
        ("First.md", before_first),
    ]);
    let renamed =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", true)
            .expect("rename");
    let token = renamed.undo_token.clone().expect("an undo token");

    assert_eq!(
        undo_rename_with_links_inner(&state, "forged"),
        Err(NO_RENAME_TO_UNDO.to_string())
    );
    assert!(
        note(&state, "New note.md").exists(),
        "a forged token undid the rename"
    );

    let undone = undo_rename_with_links_inner(&state, &token).expect("undo");
    assert_eq!(undone.undo_token, None);
    assert_eq!(read(&state, "First.md"), before_first);
    assert!(note(&state, "Old note.md").exists());

    assert_eq!(
        undo_rename_with_links_inner(&state, &token),
        Err(NO_RENAME_TO_UNDO.to_string())
    );
}

/// A rename that changed nothing has nothing to undo.
#[test]
fn a_rename_to_the_same_name_hands_out_no_undo() {
    let (_dir, state) = seeded(&[("Note.md", "the note itself\n")]);

    let outcome = rename_note_with_links_inner(&state, &path_text(&state, "Note.md"), "Note", true)
        .expect("rename");

    assert_eq!(outcome.undo_token, None);
}

/// A name field opens on the name the file has, and a title loses the
/// characters a link cannot carry and the dot it starts with.
#[test]
fn a_note_keeps_the_name_it_has_and_a_dotfile_its_dot() {
    for (from, typed) in [
        ("C# notes.md", "C# notes.md"),
        (".gitignore", ".gitignore"),
        (".gitignore", ".gitignore_global"),
    ] {
        let (_dir, state) = seeded(&[(from, "kept\n")]);

        rename_note_with_links_inner(&state, &path_text(&state, from), typed, false)
            .unwrap_or_else(|refusal| panic!("{from} to {typed}: {refusal}"));

        assert_eq!(read(&state, typed), "kept\n", "{from} to {typed}");
        assert_eq!(
            note(&state, from).exists(),
            from == typed,
            "{from} to {typed}"
        );
    }
}

/// What an undo holds was recorded inside the folder, and the folder can move
/// before the undo runs. A held rename that no longer sits in it is refused.
#[test]
fn an_undo_refuses_a_held_rename_the_folder_no_longer_holds() {
    let (dir, state) = seeded(&[]);
    let outside = dir.path().join("Elsewhere.md");
    std::fs::write(&outside, "kept\n").expect("write");
    let token = state
        .authorized_paths
        .hold_rename_undo(RenameUndo {
            renamed: outside.clone(),
            previous_name: "Old.md".to_string(),
            updated: Vec::new(),
        })
        .expect("a token");

    assert_eq!(
        undo_rename_with_links_inner(&state, &token),
        Err(NOT_IN_FOLDER_TO_RENAME.to_string())
    );
    assert!(outside.exists());
    assert!(!dir.path().join("Old.md").exists());
}

/// A rewritten file the folder no longer holds is left as it is, byte for
/// byte, while the note itself still takes its name back.
#[test]
fn an_undo_leaves_a_rewritten_file_the_folder_no_longer_holds() {
    let (dir, state) = seeded(&[("New note.md", "the note itself\n")]);
    let outside = dir.path().join("Outside.md");
    let before = "see [[New note]]\n";
    std::fs::write(&outside, before).expect("write");
    let token = state
        .authorized_paths
        .hold_rename_undo(RenameUndo {
            renamed: note(&state, "New note.md"),
            previous_name: "Old note.md".to_string(),
            updated: vec![outside.to_string_lossy().into_owned()],
        })
        .expect("a token");

    let undone = undo_rename_with_links_inner(&state, &token).expect("undo");

    assert_eq!(std::fs::read_to_string(&outside).expect("read"), before);
    assert_eq!(undone.updated, 0);
    let left: Vec<&str> = undone.skipped.iter().map(|file| &*file.path).collect();
    assert_eq!(left, [outside.to_string_lossy()], "and it is named");
    assert!(note(&state, "Old note.md").exists());
}

/// A folder beside the notes folder, opened in the sidebar, with the file
/// `name` of it open in a tab: the file's path and its row.
fn open_in_a_project(state: &AppState, dir: &TempDir, name: &str) -> (PathBuf, String) {
    let folder = dir.path().join("project");
    std::fs::create_dir_all(&folder).expect("folder");
    set_workspace_root_from_path(state, &folder).expect("open the folder");
    open_a_file_in(state, &folder, name)
}

/// A file called `name` in the opened `folder`, open in a tab: its path and its
/// row.
fn open_a_file_in(state: &AppState, folder: &Path, name: &str) -> (PathBuf, String) {
    let path = canonicalize_root(folder).expect("canonical").join(name);
    std::fs::write(&path, "export {};\n").expect("seed");
    let opened = open_file_from_path(state, &path.to_string_lossy()).expect("open");
    (path, opened.doc.expect("the file opened").id)
}

/// The undo on offer is the last rename's, and a rename of a file outside the
/// notes folder is a rename like any other.
#[test]
fn undoing_a_rename_outside_the_notes_folder_leaves_an_earlier_one_alone() {
    let (dir, state) = seeded(&[("Plan.md", "the plan\n")]);
    let plan = rename_note_with_links_inner(&state, &path_text(&state, "Plan.md"), "Q3 plan", true)
        .expect("rename the note");
    let (config, id) = open_in_a_project(&state, &dir, "config.ts");

    let renamed = rename_note_with_undo(&state, &id, "settings.ts").expect("rename the file");

    let settings = config.with_file_name("settings.ts");
    assert_eq!(renamed.path, settings.to_string_lossy());
    assert_eq!(renamed.doc.expect("its row").id, id);
    let token = renamed.undo_token.expect("an undo token");
    assert!(settings.exists() && !config.exists());

    let undone = undo_rename_with_links_inner(&state, &token).expect("undo");

    assert!(config.exists() && !settings.exists());
    assert_eq!(undone.renamed_path, config.to_string_lossy());
    assert_eq!(undone.updated, 0);
    assert!(undone.updated_paths.is_empty() && undone.skipped.is_empty());
    assert_eq!(undone.undo_token, None);
    assert_eq!(
        note_path_for_id(&state, &id).expect("its row"),
        config.to_string_lossy(),
        "the tab did not follow its file back"
    );
    save_buffer_content_inner(&state, &id, "export const a = 1;\n").expect("save");

    assert!(
        note(&state, "Q3 plan.md").exists(),
        "the note went back too"
    );
    for spent in [token, plan.undo_token.expect("an undo token")] {
        assert_eq!(
            undo_rename_with_links_inner(&state, &spent),
            Err(NO_RENAME_TO_UNDO.to_string())
        );
    }
}

/// A rename that left the name as it was has nothing to put back, and the undo
/// of the one before it is no longer the last rename's.
#[test]
fn a_rename_from_a_tab_that_moves_nothing_clears_the_undo() {
    let (dir, state) = seeded(&[]);
    let (_, id) = open_in_a_project(&state, &dir, "config.ts");
    let first = rename_note_with_undo(&state, &id, "settings.ts").expect("rename");

    let same = rename_note_with_undo(&state, &id, "settings.ts").expect("rename");

    assert_eq!(same.undo_token, None);
    assert_eq!(
        undo_rename_with_links_inner(&state, &first.undo_token.expect("an undo token")),
        Err(NO_RENAME_TO_UNDO.to_string())
    );
}

/// The undo writes the path Rust recorded, while something the person has open
/// still reaches it: the tab, or the folder in the sidebar.
#[test]
fn an_undo_outside_the_notes_folder_needs_the_tab_or_the_opened_folder() {
    for (has_tab, has_folder) in [(true, true), (true, false), (false, true), (false, false)] {
        let (dir, state) = seeded(&[]);
        let (config, id) = open_in_a_project(&state, &dir, ".env.example");
        let renamed = rename_note_with_undo(&state, &id, ".env").expect("rename");
        if !has_tab {
            close_buffer_inner(&state, &id).expect("close the tab");
        }
        if !has_folder {
            clear_workspace_root_inner(&state).expect("close the folder");
        }

        let undone =
            undo_rename_with_links_inner(&state, &renamed.undo_token.expect("an undo token"));

        let case = format!("a tab: {has_tab}, the folder: {has_folder}");
        if has_tab || has_folder {
            undone.expect(&case);
            assert!(config.exists(), "{case}");
            assert_eq!(
                note_path_for_id(&state, &id).expect("its row"),
                config.to_string_lossy(),
                "{case}: the row names a file that is gone"
            );
        } else {
            assert_eq!(undone, Err(NOT_IN_FOLDER_TO_RENAME.to_string()), "{case}");
            assert!(!config.exists() && config.with_file_name(".env").exists());
        }
    }
}

/// The file and the title the row of a closed tab carries.
fn closed_row(state: &AppState, id: &str) -> (PathBuf, String) {
    let store = state.store.lock().expect("lock");
    let doc = store.get(id).expect("its row");
    assert_eq!(
        doc.status,
        BufferStatus::History,
        "the tab was opened again"
    );
    (PathBuf::from(doc.source_path.expect("a file")), doc.title)
}

/// Recent lists the row of a closed tab, and the next open of its file brings
/// that row back with what it remembers.
#[test]
fn the_row_of_a_closed_tab_follows_its_file() {
    let (dir, state) = seeded(&[("Plan.md", "the plan\n"), ("First.md", "see [[Plan]]\n")]);
    let (plan, renamed_plan) = (note(&state, "Plan.md"), note(&state, "Q3 plan.md"));
    let opened = open_file_from_path(&state, &plan.to_string_lossy()).expect("open");
    let plan_id = opened.doc.expect("the file opened").id;
    close_buffer_inner(&state, &plan_id).expect("close the tab");

    let renamed = rename_note_with_links_inner(&state, &plan.to_string_lossy(), "Q3 plan", true)
        .expect("rename from the tree");
    assert_eq!(
        closed_row(&state, &plan_id),
        (renamed_plan, "Q3 plan.md".to_string())
    );
    undo_rename_with_links_inner(&state, &renamed.undo_token.expect("an undo token"))
        .expect("undo");
    assert_eq!(
        closed_row(&state, &plan_id),
        (plan.clone(), "Plan.md".to_string())
    );

    let (config, config_id) = open_in_a_project(&state, &dir, "config.ts");
    let renamed = rename_note_with_undo(&state, &config_id, "settings.ts").expect("rename");
    close_buffer_inner(&state, &config_id).expect("close the tab");
    undo_rename_with_links_inner(&state, &renamed.undo_token.expect("an undo token"))
        .expect("undo");
    assert_eq!(
        closed_row(&state, &config_id),
        (config.clone(), "config.ts".to_string())
    );

    for (path, id) in [(plan, plan_id), (config, config_id)] {
        let opened = open_file_from_path(&state, &path.to_string_lossy()).expect("open again");
        assert_eq!(opened.doc.expect("the file opened").id, id, "a second row");
    }
}

#[test]
fn a_tab_opened_while_an_undo_reads_its_file_follows_it_back() {
    let (dir, state) = seeded(&[]);
    let (config, id) = open_in_a_project(&state, &dir, "config.ts");
    let renamed = rename_note_with_undo(&state, &id, "settings.ts").expect("rename");
    close_buffer_inner(&state, &id).expect("close the tab");
    let token = renamed.undo_token.expect("an undo token");

    // The undo has read the file when it stamps both names, which waits for this.
    let stamps = state.watcher_ignore.lock().expect("the stamps");
    std::thread::scope(|scope| {
        let undo = scope.spawn(|| undo_rename_with_links_inner(&state, &token));
        std::thread::sleep(std::time::Duration::from_millis(300));
        let opened = open_file_from_path(&state, &renamed.path).expect("open again");
        assert_eq!(opened.doc.expect("the file opened").id, id);
        drop(stamps);
        undo.join().expect("the undo thread").expect("undo");
    });

    assert_eq!(
        note_path_for_id(&state, &id).expect("its row"),
        config.to_string_lossy(),
        "the tab was left on a file that is gone"
    );
    save_buffer_content_inner(&state, &id, "export const a = 1;\n").expect("save");
    assert_eq!(
        std::fs::read_to_string(&config).expect("read"),
        "export const a = 1;\n"
    );
}

/// Save As can leave a closed tab's row on the file another tab has open.
#[test]
fn a_rename_takes_every_closed_row_of_the_file_along() {
    let (dir, state) = seeded(&[]);
    let (config, id) = open_in_a_project(&state, &dir, "config.ts");
    {
        let store = state.store.lock().expect("lock");
        let open = store.get(&id).expect("its row");
        for earlier in ["an-earlier-tab", "a-later-tab"] {
            store
                .insert(&BufferDocument {
                    id: earlier.to_string(),
                    status: BufferStatus::History,
                    ..open.clone()
                })
                .expect("a closed row");
        }
    }

    rename_note_with_undo(&state, &id, "settings.ts").expect("rename");

    let settings = config.with_file_name("settings.ts");
    for earlier in ["an-earlier-tab", "a-later-tab"] {
        assert_eq!(
            closed_row(&state, earlier),
            (settings.clone(), "settings.ts".to_string())
        );
    }
}

/// The file has its name back, and that is the undo. A row that cannot be
/// written leaves Recent behind, and nothing else.
#[test]
fn an_undo_stands_when_the_row_of_a_closed_tab_cannot_follow() {
    let (dir, state) = seeded(&[]);
    let (config, id) = open_in_a_project(&state, &dir, "config.ts");
    let renamed = rename_note_with_undo(&state, &id, "settings.ts").expect("rename");
    close_buffer_inner(&state, &id).expect("close the tab");
    open_database(&dir.path().join("jotra.db"))
        .expect("a second connection")
        .execute_batch(
            "CREATE TRIGGER rows_stay BEFORE UPDATE ON buffers \
             BEGIN SELECT RAISE(ABORT, 'the row stays'); END;",
        )
        .expect("trigger");

    let undone = undo_rename_with_links_inner(&state, &renamed.undo_token.expect("an undo token"))
        .expect("the file has its name back");

    assert_eq!(undone.renamed_path, config.to_string_lossy());
    assert!(config.exists() && !config.with_file_name("settings.ts").exists());
    assert_eq!(
        closed_row(&state, &id).0,
        config.with_file_name("settings.ts")
    );
}

#[test]
fn a_rename_outside_the_notes_folder_and_its_undo_are_announced_in_the_opened_folder() {
    let (dir, state) = seeded(&[]);
    let project = dir.path().join("project");
    std::fs::create_dir(&project).expect("folder");
    let folder = OpenedFolder::listening(&state, &project);
    let (_, id) = open_a_file_in(&state, &project, "config.ts");

    let renamed = rename_note_with_undo(&state, &id, "settings.ts").expect("rename");
    assert_eq!(
        folder.take_news(),
        [
            ("config.ts".to_string(), true),
            ("settings.ts".to_string(), false)
        ]
    );

    undo_rename_with_links_inner(&state, &renamed.undo_token.expect("an undo token"))
        .expect("undo");
    assert_eq!(
        folder.take_news(),
        [
            ("settings.ts".to_string(), true),
            ("config.ts".to_string(), false)
        ]
    );
}

#[test]
fn a_rename_with_links_and_its_undo_are_announced_in_the_opened_folder() {
    let (_dir, state) = seeded(&[
        ("Old note.md", "the note itself\n"),
        ("First.md", "see [[Old note]]\n"),
    ]);
    let folder = OpenedFolder::listening(&state, &state.notes_root());

    let renamed =
        rename_note_with_links_inner(&state, &path_text(&state, "Old note.md"), "New note", true)
            .expect("rename");
    assert_eq!(
        folder.take_news(),
        [
            ("Old note.md".to_string(), true),
            ("New note.md".to_string(), false)
        ]
    );

    undo_rename_with_links_inner(&state, &renamed.undo_token.expect("an undo token"))
        .expect("undo");
    assert_eq!(
        folder.take_news(),
        [
            ("New note.md".to_string(), true),
            ("Old note.md".to_string(), false)
        ]
    );
}

/// A name another program gave a file in the notes folder is not one Jotra
/// would mint, and an undo puts it back all the same.
#[test]
fn an_undo_restores_the_whole_name_a_file_had() {
    for name in ["data.json", "C# notes [draft].md", ".plan.md"] {
        let (_dir, state) = seeded(&[(name, "the text\n")]);
        let renamed =
            rename_note_with_links_inner(&state, &path_text(&state, name), "Renamed.md", true)
                .expect("rename");
        assert!(note(&state, "Renamed.md").exists(), "{name}");

        undo_rename_with_links_inner(&state, &renamed.undo_token.expect("an undo token"))
            .expect("undo");

        let names: Vec<String> = std::fs::read_dir(state.notes_root())
            .expect("list")
            .map(|entry| {
                let name = entry.expect("entry").file_name();
                name.to_string_lossy().into_owned()
            })
            .collect();
        assert_eq!(names, [name]);
    }
}

/// The fields the window reads.
#[test]
fn a_renamed_file_crosses_ipc_with_its_path_its_row_and_its_token() {
    let (dir, state) = seeded(&[]);
    let (config, id) = open_in_a_project(&state, &dir, "config.ts");

    let renamed = rename_note_with_undo(&state, &id, "settings").expect("rename");
    let json = serde_json::to_value(&renamed).expect("serialise");

    assert_eq!(
        json["path"].as_str(),
        config.with_file_name("settings.ts").to_str()
    );
    assert_eq!(json["doc"]["id"], id.as_str());
    assert_eq!(json["doc"]["source_path"], json["path"]);
    assert_eq!(
        json["undo_token"].as_str().map(str::len),
        Some(32),
        "{json}"
    );
}

/// The last component of an index key, whichever separator the platform
/// spells it with.
fn key_file_name(key: &str) -> String {
    std::path::Path::new(key)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[test]
fn a_case_only_rename_leaves_one_index_row_under_the_new_spelling() {
    let (_dir, state) = seeded(&[
        ("Notes.md", "the note itself\n"),
        ("First.md", "see [[Notes]]\n"),
    ]);

    let outcome =
        rename_note_with_links_inner(&state, &path_text(&state, "Notes.md"), "notes", true)
            .expect("rename");

    let renamed = path_text(&state, "notes.md");
    assert_eq!(outcome.renamed_path, renamed);
    let listed: Vec<String> = std::fs::read_dir(state.notes_root())
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(listed.contains(&"notes.md".to_string()), "{listed:?}");
    assert!(!listed.contains(&"Notes.md".to_string()), "{listed:?}");
    let rows: Vec<String> = state
        .notes_index
        .note_paths()
        .expect("paths")
        .into_iter()
        .filter(|path| key_file_name(path).eq_ignore_ascii_case("notes.md"))
        .collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(key_file_name(&rows[0]), "notes.md", "{rows:?}");
    assert_eq!(
        count_links_to_inner(&state, &renamed).expect("count"),
        1,
        "the link no longer reaches the renamed note"
    );

    let token = outcome.undo_token.expect("an undo");
    undo_rename_with_links_inner(&state, &token).expect("undo");
    let rows: Vec<String> = state
        .notes_index
        .note_paths()
        .expect("paths")
        .into_iter()
        .filter(|path| key_file_name(path).eq_ignore_ascii_case("notes.md"))
        .collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(key_file_name(&rows[0]), "Notes.md", "{rows:?}");
}

#[test]
fn a_rename_of_a_tab_in_case_alone_leaves_one_index_row_too() {
    let dir = TempDir::new().expect("temp dir");
    let state = AppStateBuilder::new(dir.path())
        .shared_notes_index()
        .build();
    std::fs::write(note(&state, "Notes.md"), "the note itself\n").expect("seed");
    let id = open_file_from_path(&state, &path_text(&state, "Notes.md"))
        .expect("open")
        .doc
        .expect("a row")
        .id;
    let indexed = || {
        let paths = state.notes_index.note_paths().expect("paths");
        paths
            .iter()
            .map(|path| key_file_name(path))
            .collect::<Vec<_>>()
    };
    assert_eq!(indexed(), ["Notes.md"]);

    rename_note_with_undo(&state, &id, "notes").expect("rename");

    assert_eq!(indexed(), ["notes.md"]);
}

/// A folder Jotra uses in place of the one `seeded` made, deeper on disk, so a
/// link resolved by the shortest path would pick the folder left.
fn use_a_deeper_folder(state: &AppState, notes: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().expect("temp dir");
    let folder = dir.path().join("one").join("two").join("three");
    std::fs::create_dir_all(&folder).expect("folder");
    for (name, body) in notes {
        std::fs::write(folder.join(name), body).expect("write note");
    }
    use_notes_folder_at(state, &folder).expect("use the folder");
    dir
}

#[test]
fn a_file_of_the_folder_jotra_left_is_never_rewritten_by_a_rename() {
    let (_dir, state) = seeded(&[("a.md", "see [[Plan]]\n")]);
    let left = note(&state, "a.md");
    let _vault = use_a_deeper_folder(&state, &[("Plan.md", "the plan\n")]);
    // What a read of the folder left writes once the switch is through.
    state.notes_index.index_path(&left).expect("index");
    let plan = note(&state, "Plan.md");
    state.notes_index.index_path(&plan).expect("index");

    let plan = plan.to_string_lossy().into_owned();
    assert_eq!(count_links_to_inner(&state, &plan).expect("count"), 0);
    let outcome = rename_note_with_links_inner(&state, &plan, "Roadmap", true).expect("rename");

    assert!(outcome.updated_paths.is_empty());
    assert_eq!(
        std::fs::read_to_string(&left).expect("read"),
        "see [[Plan]]\n"
    );
}

#[test]
fn a_file_of_the_folder_jotra_left_does_not_decide_what_an_undone_link_means() {
    let (_dir, state) = seeded(&[("Roadmap.md", "another one\n")]);
    let left = note(&state, "Roadmap.md");
    let _vault = use_a_deeper_folder(
        &state,
        &[("Plan.md", "the plan\n"), ("First.md", "see [[Plan]]\n")],
    );
    reindex(&state);
    let renamed =
        rename_note_with_links_inner(&state, &path_text(&state, "Plan.md"), "Roadmap", true)
            .expect("rename");
    assert_eq!(read(&state, "First.md"), "see [[Roadmap]]\n");
    state.notes_index.index_path(&left).expect("index");

    let token = renamed.undo_token.expect("an undo is offered");
    let undone = undo_rename_with_links_inner(&state, &token).expect("undo");

    assert_eq!(undone.updated, 1, "{:?}", undone.skipped);
    assert_eq!(read(&state, "First.md"), "see [[Plan]]\n");
}

#[test]
fn an_undo_that_cannot_put_the_links_back_leaves_the_name_too() {
    let (_dir, state) = seeded(&[("Plan.md", "the plan\n"), ("First.md", "see [[Plan]]\n")]);
    let (plan, first) = (note(&state, "Plan.md"), note(&state, "First.md"));
    open_file_from_path(&state, &plan.to_string_lossy()).expect("open a tab");
    let renamed = rename_note_with_links_inner(&state, &plan.to_string_lossy(), "Roadmap", true)
        .expect("rename");
    let _vault = use_a_deeper_folder(&state, &[]);

    let token = renamed.undo_token.expect("an undo is offered");
    let undone = undo_rename_with_links_inner(&state, &token);

    assert_eq!(undone, Err(NOT_IN_FOLDER_TO_RENAME.to_string()));
    assert!(Path::new(&renamed.renamed_path).exists() && !plan.exists());
    assert_eq!(
        std::fs::read_to_string(&first).expect("read"),
        "see [[Roadmap]]\n"
    );
}
