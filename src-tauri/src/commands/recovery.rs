use std::path::Path;
use std::time::{Duration, Instant};

use crate::commands::buffer::ERR_READ_FAILED;
use crate::commands::offload::run_blocking;
use crate::poison::recover_poison;
use crate::security::canonicalize_for_authorization;
use crate::state::{open_tab_of_its_own, restore_orphaned_text, AppState};
use jotra_core::buffer::document::BufferStatus;
use jotra_core::notes::containment::lookup;
use jotra_core::recovery::{
    plan_recovery, RecoveredBuffer, RecoveryPlan, ReplacedDatabase, UnsavedText,
};
use tauri::{AppHandle, Runtime, State};

/// How long a page that loads again waits for the saves the page before it
/// sent, and after that for the files of its tabs. No tab shows before then.
const EARLIER_PAGE_LIMIT: Duration = Duration::from_secs(1);

/// IPC: [`recovered_notes_inner`], off the main thread: it waits for saves and
/// asks the disk about the files of the tabs.
#[tauri::command]
pub async fn get_recovered_buffers<R: Runtime>(
    app: AppHandle<R>,
) -> Result<Vec<RecoveredBuffer>, String> {
    run_blocking(app, ERR_READ_FAILED, |state| {
        Ok(recovered_notes_inner(state))
    })
    .await
}

/// The notes a page that has just loaded is to tell about, or to show the text
/// of.
///
/// The first page is answered with what the launch did with the unsaved-text
/// journal ([`crate::state::restore_unsaved_text`]). A page that loads later
/// follows one that died with its tabs, in the same process, and is answered
/// with the text those tabs held that no file does ([`texts_of_open_tabs`]).
///
/// Some of the texts went to files beside their notes. Each of those may be
/// opened once by its path, as a file the person picked may: one outside the
/// folders Jotra opens from could not be opened from the message naming it.
pub fn recovered_notes_inner(state: &AppState) -> Vec<RecoveredBuffer> {
    let launched = std::mem::take(&mut *recover_poison(
        state.recovered_buffers.lock(),
        "commands::recovery::recovered_notes",
    ));
    let told = match launched.is_empty() {
        true => texts_of_open_tabs(state),
        false => launched,
    };
    for copy in told.iter().flat_map(|note| &note.copies) {
        match canonicalize_for_authorization(Path::new(copy)) {
            Ok(canonical) => state.authorized_paths.record_for_open(canonical),
            Err(e) => tracing::warn!(error = %e, "a recovered copy could not be resolved"),
        }
    }
    told
}

/// The text the open tabs held that no file does, as the unsaved-text journal
/// has it, for a page that has to show it in those tabs again.
///
/// No note's file is written here. The page saves each text as the page before
/// it would have, so the write guard, the bars and the person's choices are the
/// ones they know. The text of a closed note stays for the next launch. Text
/// with no row, typed before its file opened, has no tab to be shown in and
/// gets a file of its own, or a tab ([`give_files_of_their_own`]).
///
/// A save the page before sent can still be on its way, and what it does to the
/// journal is settled when it ends, so each is waited for first.
fn texts_of_open_tabs(state: &AppState) -> Vec<RecoveredBuffer> {
    wait_for_saves(state, Instant::now() + EARLIER_PAGE_LIMIT);
    let mut with_no_row = Vec::new();
    let held = {
        let store = state.lock_store();
        let entries = match store.unsaved_text() {
            Ok(journal) => journal.entries,
            Err(e) => {
                tracing::warn!(error = %e, "the unsaved-text journal could not be read");
                return Vec::new();
            }
        };
        let mut held = Vec::new();
        for entry in entries.into_iter().filter(|entry| entry.in_tab) {
            let doc = match store.find(&entry.buffer_id) {
                Ok(Some(doc)) if doc.status == BufferStatus::Active => doc,
                Ok(None) => {
                    with_no_row.push(entry);
                    continue;
                }
                _ => continue,
            };
            if let Err(e) = store.hand_back_unsaved_text(&entry) {
                tracing::warn!(buffer_id = %doc.id, error = %e, "a tab's text could not be handed back to it");
            }
            held.push((entry, doc.source_path));
        }
        held
    };
    let paths = held.iter().map(|(_, path)| path.clone()).collect();
    let limit = Instant::now() + EARLIER_PAGE_LIMIT;
    let is_gone = lookup::ask_each(paths, limit, |path: Option<String>| {
        let is_there = |path: &String| lookup::symlink_metadata(Path::new(path)).is_ok();
        let plan = plan_recovery(path.is_some(), path.as_ref().is_some_and(is_there));
        plan == RecoveryPlan::Withhold
    });
    held.into_iter()
        .zip(is_gone)
        .map(|((entry, _), is_gone)| {
            let removed_on_disk = is_gone.unwrap_or(false);
            RecoveredBuffer {
                id: entry.buffer_id,
                content: entry.text,
                removed_on_disk,
                not_saved: !removed_on_disk,
                ..RecoveredBuffer::default()
            }
        })
        .chain(give_files_of_their_own(state, with_no_row))
        .collect()
}

/// Writes the texts of `entries` to dated copies, as a launch does
/// ([`restore_orphaned_text`]), and answers where each is. One that no folder
/// took a file for has a new tab ([`open_tab_of_its_own`]), whose row the page
/// is told, having listed its tabs already.
fn give_files_of_their_own(state: &AppState, entries: Vec<UnsavedText>) -> Vec<RecoveredBuffer> {
    if entries.is_empty() {
        return Vec::new();
    }
    let (root, extension) = (state.notes_root(), state.default_extension());
    let notes_root = root.clone();
    let limit = Instant::now() + EARLIER_PAGE_LIMIT;
    let texts: Vec<_> = entries
        .iter()
        .map(|entry| (entry.path.clone(), entry.text.clone()))
        .collect();
    let copies = lookup::ask_each(texts, limit, move |(path, text)| {
        restore_orphaned_text(&notes_root, path.as_deref(), &text, extension, limit)
    });
    let store = state.lock_store();
    let mut told = Vec::new();
    for (entry, copy) in entries.into_iter().zip(copies) {
        let copy = match copy {
            Some(Ok(copy)) => copy,
            unwritten => {
                tracing::warn!(?unwritten, "no folder took a file for text with no note");
                told.extend(open_tab_of_its_own(&store, &entry, &root, extension));
                continue;
            }
        };
        if let Err(e) = store.remove_unsaved_text_entry(entry.entry_id) {
            tracing::warn!(error = %e, "a restored journal entry could not be cleared");
        }
        told.push(RecoveredBuffer {
            id: entry.buffer_id,
            content: entry.text,
            copies: vec![copy.to_string_lossy().into_owned()],
            ..RecoveredBuffer::default()
        });
    }
    told
}

/// Waits until every save sent for an open tab has ended, or until `deadline`.
fn wait_for_saves(state: &AppState, deadline: Instant) {
    let open = state.lock_store().list_by_status(BufferStatus::Active);
    for doc in open.unwrap_or_default() {
        if state.buffer_writes.outstanding(&doc.id) == 0 {
            continue;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if state.buffer_writes.turn_within(&doc.id, left).is_none() {
            tracing::warn!(buffer_id = %doc.id, "a save of the page before has not ended");
        }
    }
}

/// IPC: [`replaced_databases_inner`].
#[tauri::command]
pub fn get_replaced_databases(state: State<'_, AppState>) -> Vec<ReplacedDatabase> {
    replaced_databases_inner(&state)
}

/// The databases this launch found damaged and started anew, for the window to
/// say once.
pub fn replaced_databases_inner(state: &AppState) -> Vec<ReplacedDatabase> {
    std::mem::take(&mut *recover_poison(
        state.replaced_databases.lock(),
        "commands::recovery::replaced_databases",
    ))
}
