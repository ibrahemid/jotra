use crate::commands::buffer::{take_name_on_disk, TabFile, ERR_READ_FAILED};
use crate::commands::file::{opens_read_only, FileOpenResult, ERR_OPEN_FILE_MISSING};
use crate::commands::offload::{run_blocking, ERR_COMMAND_STOPPED};
use crate::commands::pending_reindex::{reindex_pending_within, PENDING_REINDEX_LIMIT};
use crate::state::AppState;
use jotra_core::buffer::document::{BufferDocument, BufferStatus};
use jotra_core::file_ops::{self, FileOpenMode};
use jotra_core::notes::containment::lookup;
use jotra_core::recovery::last_seen_before;
use jotra_core::search::SearchHit;
use jotra_core::workspace::file_search::FileHit;
use jotra_storage::buffer_store::BufferStore;
use jotra_storage::notes_index::{is_dataless, SearchPage};
use serde::Serialize;
use std::path::Path;
use tauri::{AppHandle, Runtime, State};

/// Caps the number of ranked hits returned to the UI; `total` still reports the
/// full match count so the footer can show "N of M".
const SEARCH_RESULT_LIMIT: usize = 100;

/// Caps the quick-open list. A name palette the user scrolls is a name palette
/// they should have typed more into.
const QUICK_OPEN_LIMIT: usize = 50;

/// Full-text search results for the sidebar: the top-ranked hits plus the total
/// number of matches (which may exceed `hits.len()`).
#[derive(Debug, Serialize)]
pub struct SearchResults {
    pub hits: Vec<SearchHit>,
    pub total: usize,
}

#[tauri::command]
pub fn list_history(state: State<'_, AppState>) -> Result<Vec<BufferDocument>, String> {
    let store = state.lock_store();
    store
        .list_by_status(BufferStatus::History)
        .map_err(|e| e.to_string())
}

/// IPC: [`reopen_with_its_text`].
#[tauri::command]
pub async fn restore_buffer<R: Runtime>(
    app: AppHandle<R>,
    id: String,
) -> Result<ReopenedFile, String> {
    run_blocking(app, ERR_READ_FAILED, move |state| {
        reopen_with_its_text(state, &id)
    })
    .await
}

/// IPC: [`restore_buffer_confirmed_inner`].
#[tauri::command]
pub async fn restore_buffer_confirmed<R: Runtime>(
    app: AppHandle<R>,
    id: String,
) -> Result<FileOpenResult, String> {
    run_blocking(app, ERR_READ_FAILED, move |state| {
        restore_buffer_confirmed_inner(state, &id)
    })
    .await
}

/// Brings a closed file back as an open tab, answering as an open does.
///
/// Reopening reads the file, and it may have grown while it was closed: one
/// now over the size Jotra opens without asking answers
/// [`FileOpenMode::LargeFileConfirm`] and stays closed until
/// [`restore_buffer_confirmed_inner`], and one over the size Jotra opens is
/// refused. The size comes from a stat, never a read, since reading a file
/// whose bytes are with a sync provider fetches them. A file that is not there
/// reopens as it always did, and its tab says what became of it.
///
/// A tab restored at launch whose file was over the size Jotra opens without
/// asking answers the same way when it is shown. It was never closed, so it
/// stays where it is and nothing is restored. Its file not being there answers
/// [`ERR_OPEN_FILE_MISSING`], so the tab stays unread and is measured again
/// when it is next opened, once a volume that holds it is back.
///
/// The tab starts being followed again here. Its watch went when it closed,
/// and the file has had every moment since then to change. A tab restored at
/// launch has been followed since the launch listed it, and is not followed
/// again: on a volume with no file id, naming the file reads all of it.
///
/// A closed file another tab has open answers with that tab, and the closed
/// row stays closed: a file is one open tab, and two tabs on it would each
/// save over the other. Save As can give a note a file that is still in the
/// history list under a row of its own.
pub fn restore_buffer_inner(state: &AppState, id: &str) -> Result<FileOpenResult, String> {
    reopen_closed(state, id, false)
}

/// A reopened tab, with the text the tab it had before held, when that is not
/// in a file the new one can show.
#[derive(Debug, Clone, Serialize)]
pub struct ReopenedFile {
    /// What [`restore_buffer_inner`] answered.
    #[serde(flatten)]
    pub opened: FileOpenResult,
    /// The text of the closed tab, for a note whose file is not there or that
    /// never had one.
    pub unsaved_text: Option<String>,
    /// The same for a note whose file is there without it, when no launch opens
    /// the tab again for it. The tab shows it and saves it to that file.
    pub unsaved_over_file: Option<String>,
}

/// [`restore_buffer_inner`], with the text the closed tab left in the
/// unsaved-text journal when nothing else shows it.
///
/// The text is the tab's again, as at a launch
/// ([`BufferStore::hand_back_unsaved_text`]): a tab that came up empty would
/// offer to put back a file with nothing in it. A note whose file is there
/// shows it, and its text waits for the next launch (ADR-044 §3). Once the
/// person has been offered the text
/// ([`jotra_core::recovery::UnsavedText::offered`]) no launch shows it again,
/// so the tab does.
pub fn reopen_with_its_text(state: &AppState, id: &str) -> Result<ReopenedFile, String> {
    let was_closed = {
        let closed = state.lock_store().get(id).map_err(|e| e.to_string())?;
        closed.status == BufferStatus::History
    };
    let mut reopened = ReopenedFile {
        opened: restore_buffer_inner(state, id)?,
        unsaved_text: None,
        unsaved_over_file: None,
    };
    let doc = reopened.opened.doc.as_ref();
    let Some(doc) = doc.filter(|doc| was_closed && doc.id == id) else {
        return Ok(reopened);
    };
    let has_file = doc
        .source_path
        .as_deref()
        .is_some_and(|path| lookup::symlink_metadata(Path::new(path)).is_ok());
    let takes_text = !doc.read_only;
    if !has_file {
        reopened.unsaved_text = hand_back_newest_text(state, id, false);
    } else if takes_text {
        reopened.unsaved_over_file = hand_back_newest_text(state, id, true);
    }
    Ok(reopened)
}

/// Makes the newest text the journal holds for note `id` its tab's again, and
/// answers it. `over_file` is for a tab whose file is there: the text has then to
/// be one the person has been offered, and its save is guarded with the bytes it
/// was typed over, since the tab reads no file first ([`last_seen_before`]).
fn hand_back_newest_text(state: &AppState, id: &str, over_file: bool) -> Option<String> {
    let store = state.lock_store();
    let newest = match store.newest_unsaved_text(id) {
        Ok(newest) => newest.filter(|newest| newest.offered || !over_file)?,
        Err(e) => {
            tracing::warn!(buffer_id = %id, error = %e, "the unsaved-text journal could not be read");
            return None;
        }
    };
    if let Err(e) = store.hand_back_unsaved_text(&newest) {
        tracing::warn!(buffer_id = %id, error = %e, "a reopened tab's text could not be handed back to it");
    }
    drop(store);
    if over_file {
        state.set_disk_state(id, last_seen_before(newest.typed_over));
    }
    Some(newest.text)
}

/// [`restore_buffer_inner`] once the person said Open. The size is asked
/// again, since the file can grow while the question is up.
pub fn restore_buffer_confirmed_inner(
    state: &AppState,
    id: &str,
) -> Result<FileOpenResult, String> {
    reopen_closed(state, id, true)
}

/// The file is looked at with the store let go (ADR-047): the row in one hold,
/// its file outside, and the reopen in a second hold that still finds the row
/// on that file. A row that left it in between is looked at again.
fn reopen_closed(state: &AppState, id: &str, confirmed: bool) -> Result<FileOpenResult, String> {
    loop {
        let seen = state.lock_store().get(id).map_err(|e| e.to_string())?;
        let file = seen.source_path.as_deref().map(TabFile::at);
        let now = file_now(state, &seen);
        if let Some(reopened) = reopen_over(state, &seen, file.as_ref(), now, confirmed)? {
            return Ok(reopened);
        }
    }
}

/// What the file of a closed tab is by now.
#[derive(Clone, Copy)]
struct FileNow {
    holds_bytes: bool,
    opens_read_only: bool,
}

/// Looks at the file of a closed tab, which its program can have written anew
/// since. `None` when it was not looked at: for a tab that is open, for a file
/// that is not there, and for one whose bytes are not on this machine, which
/// looking would download.
fn file_now(state: &AppState, closed: &BufferDocument) -> Option<FileNow> {
    let path = closed.source_path.as_deref()?;
    if closed.status != BufferStatus::History || is_dataless(Path::new(path)) {
        return None;
    }
    let found = file_ops::classify_path(Path::new(path)).ok()?;
    let holds_bytes = matches!(found.mode, FileOpenMode::Binary);
    Some(FileNow {
        holds_bytes,
        opens_read_only: opens_read_only(state, path, holds_bytes),
    })
}

/// [`reopen_closed`] from `file` and `now`, what was found at the path of `seen`
/// ([`file_now`]). `None` when the row has another path by now.
fn reopen_over(
    state: &AppState,
    seen: &BufferDocument,
    file: Option<&TabFile>,
    now: Option<FileNow>,
    confirmed: bool,
) -> Result<Option<FileOpenResult>, String> {
    let id = seen.id.as_str();
    let (doc, mode, size_bytes, reopened) = {
        let store = state.lock_store();
        let mut closed = store.get(id).map_err(|e| e.to_string())?;
        if closed.source_path != seen.source_path {
            return Ok(None);
        }
        // Its file may have been renamed in case alone since it closed, and a
        // tab can be open under the new name.
        if let Some(path) = file.and_then(|file| file.name_on_disk(&closed)) {
            let taken = store
                .find_active_by_source_path(&path)
                .map_err(|e| e.to_string())?;
            if taken.is_some() {
                closed.source_path = Some(path);
            } else {
                take_name_on_disk(&store, &mut closed, path).map_err(|e| e.to_string())?;
            }
        }
        if let Some(open) = open_elsewhere(&store, &closed)? {
            let mode = file_ops::classify_file(open.size_bytes, open.read_only).once_open();
            return Ok(Some(FileOpenResult {
                mode,
                size_bytes: open.size_bytes,
                doc: Some(open),
            }));
        }
        let size_now = file.and_then(|file| file.size);
        let is_missing = file.is_some_and(|file| file.is_missing);
        if is_missing && closed.status == BufferStatus::Active {
            return Err(format!(
                "{ERR_OPEN_FILE_MISSING}: the tab's file is not there"
            ));
        }
        let shows_bytes = now.map_or(closed.read_only, |now| now.holds_bytes);
        let (mode, size_bytes) = match size_now {
            Some(size) => (file_ops::classify_size(size, shows_bytes), size),
            None => (
                file_ops::classify_file(closed.size_bytes, shows_bytes).once_open(),
                closed.size_bytes,
            ),
        };
        let asks = mode == FileOpenMode::LargeFileConfirm && !confirmed;
        if asks || matches!(mode, FileOpenMode::Refused { .. }) {
            return Ok(Some(FileOpenResult {
                mode,
                size_bytes,
                doc: None,
            }));
        }
        let reopened = closed.status == BufferStatus::History;
        if reopened {
            store.restore(id).map_err(|e| e.to_string())?;
            if let Some(now) = now {
                store
                    .set_read_only(id, now.opens_read_only)
                    .map_err(|e| e.to_string())?;
            }
        }
        // The editor reads the tier off the row, so the row carries the size
        // the file has now rather than the size it had when it was closed.
        if size_bytes != closed.size_bytes {
            store
                .record_size(id, size_bytes)
                .map_err(|e| e.to_string())?;
        }
        let doc = store.get(id).map_err(|e| e.to_string())?;
        (doc, mode.once_open(), size_bytes, reopened)
    };
    if reopened {
        state.follow_note_file(&doc);
        // Closing the tab took its file's write permission away.
        if let Some(path) = doc.source_path.as_deref() {
            state.authorized_paths.bless_source_path(path);
        }
    }
    Ok(Some(FileOpenResult {
        mode,
        size_bytes,
        doc: Some(doc),
    }))
}

/// The open tab on the file a closed row names, when one other than the row
/// itself has it open.
fn open_elsewhere(
    store: &BufferStore,
    closed: &BufferDocument,
) -> Result<Option<BufferDocument>, String> {
    if closed.status != BufferStatus::History {
        return Ok(None);
    }
    let Some(path) = closed.source_path.as_deref() else {
        return Ok(None);
    };
    let open = store
        .find_active_by_source_path(path)
        .map_err(|e| e.to_string())?;
    Ok(open.filter(|open| open.id != closed.id))
}

/// IPC: [`clear_history_inner`].
#[tauri::command]
pub fn clear_history(state: State<'_, AppState>) -> Result<(), String> {
    clear_history_inner(&state)
}

/// Forgets every closed tab, and with it any permission to write the files
/// they named that no open tab still holds.
pub fn clear_history_inner(state: &AppState) -> Result<(), String> {
    let released: Vec<String> = {
        let store = state.lock_store();
        let history = store
            .list_by_status(BufferStatus::History)
            .map_err(|e| e.to_string())?;
        let ids: Vec<String> = history.iter().map(|buf| buf.id.clone()).collect();
        store.delete_many(&ids).map_err(|e| e.to_string())?;
        history
            .into_iter()
            .filter_map(|buf| crate::commands::buffer::released_source(&store, buf.source_path))
            .collect()
    };
    crate::commands::buffer::revoke_released(state, &released);
    Ok(())
}

/// Searches note names and content for the user's query.
///
/// Raw input is planned by [`jotra_core::search::plan_search`], which says what
/// each table of the notes index is asked: typing `tok` finds `token`
/// (search-as-you-type), and FTS5 operators in the input can never reach the
/// `MATCH` parser. A query with nothing to look for (empty, or one letter or
/// digit alone) returns no results without touching the index.
///
/// The command name and payload are unchanged; what moved underneath is the
/// index, which is keyed by file path now (ADR-028 section 7). A hit carries
/// the note's path, plus the id of the tab already showing it when there is
/// one, so the sidebar can focus an open tab and open everything else by path.
///
/// Notes saved in the last debounce window are reindexed first, so the text
/// typed a moment ago is found ([`reindex_pending_within`]). One whose file is
/// slow to answer holds the search up for [`PENDING_REINDEX_LIMIT`] and no
/// longer.
#[tauri::command]
pub async fn search_buffers<R: Runtime>(
    app: AppHandle<R>,
    query: String,
) -> Result<SearchResults, String> {
    if jotra_core::search::plan_search(&query).is_some() {
        reindex_pending_within(&app, PENDING_REINDEX_LIMIT).await;
    }
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        search_buffers_inner(state, &query)
    })
    .await
}

/// [`search_buffers`] of the index as it stands.
pub fn search_buffers_inner(state: &AppState, query: &str) -> Result<SearchResults, String> {
    let Some(planned) = jotra_core::search::plan_search(query) else {
        return Ok(SearchResults {
            hits: Vec::new(),
            total: 0,
        });
    };
    let SearchPage { mut hits, total } = state
        .notes_index
        .search_page(&planned, 0, SEARCH_RESULT_LIMIT)
        .map_err(|e| e.to_string())?;

    let store = state.lock_store();
    for hit in &mut hits {
        let Some(path) = hit.path.as_deref() else {
            continue;
        };
        if let Ok(Some(doc)) = store.find_active_by_source_path(path) {
            hit.buffer_id = doc.id;
        } else if let Ok(Some(doc)) = store.find_history_by_source_path(path) {
            hit.buffer_id = doc.id;
        }
    }

    Ok(SearchResults { hits, total })
}

/// Ranked note names for quick open.
///
/// Name-only, so the palette's list stays the notes themselves rather than the
/// lines inside them. Ranked by the same subsequence scorer the workspace file
/// palette uses, so a prefix of a name comes first.
#[tauri::command]
pub async fn search_notes_by_name<R: Runtime>(
    app: AppHandle<R>,
    query: String,
) -> Result<Vec<FileHit>, String> {
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        state
            .notes_index
            .search_names(&query, &state.notes_root(), QUICK_OPEN_LIMIT)
            .map_err(|e| e.to_string())
    })
    .await
}
