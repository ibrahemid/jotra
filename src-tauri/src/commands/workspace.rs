use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use chrono::Utc;
use jotra_core::workspace::file_search::FileHit;
use jotra_core::workspace::{DirListing, WorkspaceKind};
use jotra_storage::atomic::write_new;
use jotra_storage::errors::StorageError;
use jotra_storage::workspace_grep::{
    self, ContentHit, GrepLimits, GrepOutcome, GrepRequest, ScanObserver,
};
use jotra_storage::workspace_store;
use serde::Serialize;
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, Runtime, State};
use tauri_plugin_dialog::DialogExt;
use tracing::warn;

use crate::commands::buffer::{
    ignore_stamper, ignore_unstamper, save_failure_message, ERR_WRITE_FAILED,
};
use crate::commands::config::mutate_config;
use crate::commands::note_index::{announce_indexed, index_copy};
use crate::commands::offload::{run_blocking, ERR_COMMAND_STOPPED};
use crate::state::{AppState, SearchLane};
use crate::watcher::handler::start_workspace_watcher;
use crate::workspace_index::{self, IndexStatus};

/// Upper bound on file-name hits returned to the palette.
const FILE_SEARCH_LIMIT: usize = 100;

pub fn set_workspace_root_from_path(state: &AppState, raw: &Path) -> Result<String, String> {
    let canonical = crate::security::canonicalize_root(raw)
        .map_err(|e| format!("folder not accessible: {e}"))?;
    if !canonical.is_dir() {
        return Err(format!("not a directory: {}", canonical.display()));
    }

    mutate_config(state, |config| {
        config.workspace.root = Some(canonical.to_string_lossy().into_owned());
        true
    })?;

    {
        let mut root = state.workspace_root.lock().map_err(|e| e.to_string())?;
        *root = Some(canonical.clone());
    }

    workspace_index::set_root_and_rebuild(&state.workspace_index, Some(canonical.clone()));

    let handle = start_workspace_watcher(
        state.event_bus.clone(),
        canonical.clone(),
        workspace_kind(state, &canonical),
    )
    .map_err(|e| e.to_string())?;
    {
        let mut watcher = state.workspace_watcher.lock().map_err(|e| e.to_string())?;
        *watcher = Some(handle);
    }

    Ok(canonical.to_string_lossy().into_owned())
}

/// Whether `root`, the folder open as the workspace, is the notes folder.
///
/// Both are resolved the same way before they are compared, so the notes folder
/// reached through a symlink, or spelled with a Windows verbatim prefix, is
/// still the notes folder. A folder that will not resolve is any other folder.
pub(crate) fn workspace_kind(state: &AppState, root: &Path) -> WorkspaceKind {
    let notes = crate::security::canonicalize_root(&state.notes_root());
    match (notes, crate::security::canonicalize_root(root)) {
        (Ok(notes), Ok(root)) if notes == root => WorkspaceKind::Notes,
        _ => WorkspaceKind::Code,
    }
}

/// Starts the watcher of the folder open as the workspace again, when one is
/// open, so it leaves out what that folder's tree leaves out after the notes
/// folder moved to it or away from it.
pub(crate) fn rewatch_workspace(state: &AppState) {
    let root = state
        .workspace_root
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let Some(root) = root else {
        return;
    };
    let kind = workspace_kind(state, &root);
    match start_workspace_watcher(state.event_bus.clone(), root, kind) {
        Ok(handle) => {
            let mut watcher = state
                .workspace_watcher
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *watcher = Some(handle);
        }
        Err(e) => warn!(error = %e, "the workspace watcher did not follow the notes folder"),
    }
}

pub fn clear_workspace_root_inner(state: &AppState) -> Result<(), String> {
    mutate_config(state, |config| {
        config.workspace.root = None;
        true
    })?;

    {
        let mut root = state.workspace_root.lock().map_err(|e| e.to_string())?;
        *root = None;
    }

    workspace_index::set_root_and_rebuild(&state.workspace_index, None);

    {
        let mut watcher = state.workspace_watcher.lock().map_err(|e| e.to_string())?;
        *watcher = None;
    }

    Ok(())
}

pub fn list_workspace_dir_inner(state: &AppState, dir_path: &str) -> Result<DirListing, String> {
    let root = state
        .workspace_root
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or("no workspace folder is open")?;

    let dir = Path::new(dir_path);
    match workspace_kind(state, &root) {
        WorkspaceKind::Notes => workspace_store::list_notes_dir(&root, dir),
        WorkspaceKind::Code => workspace_store::list_dir(&root, dir),
    }
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn pick_workspace_folder(app: tauri::AppHandle) -> Result<Option<String>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<Option<tauri_plugin_dialog::FilePath>>();
    app.dialog()
        .file()
        .set_title("Open Folder")
        .pick_folder(move |path| {
            let _ = tx.send(path);
        });

    let picked = rx.await.map_err(|e| e.to_string())?;
    let Some(fp) = picked else {
        return Ok(None);
    };
    let pb = fp.into_path().map_err(|e| e.to_string())?;
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        set_workspace_root_from_path(state, &pb).map(Some)
    })
    .await
}

#[tauri::command]
pub fn clear_workspace_root(state: State<'_, AppState>) -> Result<(), String> {
    clear_workspace_root_inner(&state)
}

#[tauri::command]
pub async fn list_workspace_dir<R: Runtime>(
    app: AppHandle<R>,
    dir_path: String,
) -> Result<DirListing, String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        list_workspace_dir_inner(state, &dir_path)
    })
    .await
}

/// Code a request carries when it names a path the folder opened by hand does
/// not hold. The frontend never shows it: the menu it comes from is drawn only
/// on that folder's own rows.
pub const ERR_NOT_IN_FOLDER: &str = "ERR_NOT_IN_FOLDER";

/// The entry of the folder opened by hand that `path` names, resolved the way
/// the write gate resolves a path, and whether it is a folder. Anything outside
/// that folder, or a request with no folder open, answers [`ERR_NOT_IN_FOLDER`].
pub fn workspace_reveal_target(state: &AppState, path: &str) -> Result<(PathBuf, bool), String> {
    let root = state
        .workspace_root
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or(ERR_NOT_IN_FOLDER)?;
    let root = crate::security::resolve_for_containment(&root).ok_or(ERR_NOT_IN_FOLDER)?;
    let resolved =
        crate::security::resolve_for_containment(Path::new(path)).ok_or(ERR_NOT_IN_FOLDER)?;
    if !Path::new(&resolved).starts_with(&root) {
        return Err(ERR_NOT_IN_FOLDER.to_string());
    }
    let target = PathBuf::from(resolved);
    let is_dir = target.is_dir();
    Ok((target, is_dir))
}

/// IPC: shows an entry of the folder opened by hand in the platform's file
/// manager, a folder opened and a file selected in its folder.
#[tauri::command]
pub async fn show_workspace_entry_in_file_manager<R: Runtime>(
    app: AppHandle<R>,
    path: String,
) -> Result<(), String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        let (target, is_dir) = workspace_reveal_target(state, &path)?;
        if is_dir {
            crate::commands::storage::open_folder_in_file_manager(&target)
        } else {
            crate::commands::storage::show_in_file_manager(&target)
        }
    })
    .await
}

/// What New file… on the folder opened by hand came to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PickedNewFile {
    /// The file, ready to be opened.
    pub path: String,
    /// The file was there already, and holds what it held.
    pub existed: bool,
}

/// Where the New file… panel opens and the name it offers: `folder`, which the
/// folder opened by hand has to hold, and a minted name in the configured
/// format that nothing in `folder` has yet.
pub fn suggest_new_file(state: &AppState, folder: &str) -> Result<(PathBuf, String), String> {
    let (target, is_dir) = workspace_reveal_target(state, folder)?;
    if !is_dir {
        return Err(ERR_NOT_IN_FOLDER.to_string());
    }
    let now = Utc::now();
    let offered = crate::notes::mint_note_path(
        &target,
        &jotra_core::notes::minted_stem(now),
        now,
        state.default_extension(),
    );
    let name = offered
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok((target, name))
}

/// Makes the file the person named in the panel, empty, and lets it be opened.
///
/// A file already there is opened as it is, even when the panel asked whether
/// to replace it: emptying it would lose text that nothing could bring back.
pub fn make_picked_file(state: &AppState, picked: &Path) -> Result<PickedNewFile, String> {
    let path = crate::security::resolve_for_containment(picked)
        .ok_or_else(|| format!("{ERR_WRITE_FAILED}: the place picked cannot be written to"))?;
    let target = Path::new(&path);
    if target.is_dir() {
        return Err(format!("{ERR_WRITE_FAILED}: a folder has that name"));
    }
    let existed = target.exists() || {
        ignore_stamper(state)(target, b"");
        match write_new(target, b"") {
            Ok(()) => false,
            Err(error) => {
                ignore_unstamper(state)(target);
                if !target.is_file() {
                    return Err(save_failure_message(&StorageError::from(error)));
                }
                true
            }
        }
    };
    if !existed {
        if let Some(key) = index_copy(state, target) {
            announce_indexed(&state.event_bus, [key]);
        }
    }
    state.authorized_paths.record_for_open(path.clone());
    Ok(PickedNewFile { path, existed })
}

/// IPC: asks the person where a new file goes, makes it there and answers it,
/// or `None` when they cancelled.
///
/// `folder` only says where the panel opens ([`suggest_new_file`]). The path
/// written is the one the system's panel answered, so nothing the webview
/// sends decides where a file is made.
#[tauri::command]
pub async fn pick_new_file(
    app: tauri::AppHandle,
    folder: String,
) -> Result<Option<PickedNewFile>, String> {
    let (folder, name) = suggest_new_file(&app.state::<AppState>(), &folder)?;

    let (tx, rx) = tokio::sync::oneshot::channel::<Option<tauri_plugin_dialog::FilePath>>();
    app.dialog()
        .file()
        .set_title("New File")
        .set_directory(&folder)
        .set_file_name(name)
        .save_file(move |path| {
            let _ = tx.send(path);
        });

    let Some(picked) = rx.await.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let picked = picked.into_path().map_err(|e| e.to_string())?;
    run_blocking(app, ERR_WRITE_FAILED, move |state| {
        make_picked_file(state, &picked).map(Some)
    })
    .await
}

#[tauri::command]
pub fn get_workspace_root(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let root = state.workspace_root.lock().map_err(|e| e.to_string())?;
    Ok(root.as_ref().map(|p| p.to_string_lossy().into_owned()))
}

pub fn search_workspace_files_inner(state: &AppState, query: &str) -> Vec<FileHit> {
    state
        .workspace_index
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .search(query, FILE_SEARCH_LIMIT)
}

pub fn workspace_index_status_inner(state: &AppState) -> IndexStatus {
    state
        .workspace_index
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .status()
}

/// Ranks workspace file names against `query` via the in-memory index, off
/// the main thread: a folder of 200,000 files is ranked on every keystroke.
#[tauri::command]
pub async fn search_workspace_files<R: Runtime>(
    app: AppHandle<R>,
    query: String,
) -> Result<Vec<FileHit>, String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        Ok(search_workspace_files_inner(state, &query))
    })
    .await
}

/// Reports the file-name index size and whether it is truncated.
#[tauri::command]
pub fn workspace_index_status(state: State<'_, AppState>) -> IndexStatus {
    workspace_index_status_inner(&state)
}

/// One streamed batch of content-search results. The final batch carries the
/// [`GrepOutcome`]; every batch is stamped with its `generation` so the UI can
/// discard batches from a superseded query.
#[derive(Debug, Clone, Serialize)]
pub struct SearchBatch {
    /// Generation this batch belongs to.
    pub generation: u64,
    /// Hits in this batch (empty on the terminal outcome batch).
    pub hits: Vec<ContentHit>,
    /// Present only on the final batch.
    pub outcome: Option<GrepOutcome>,
}

/// Runs one content search, streaming every batch (and the terminal
/// outcome batch) through `emit`. Bumps `counter` and captures its value so a
/// newer search cancels this one; each batch is stamped with that generation.
/// `on_scanned` observes the walk's progress in step with the walk itself.
/// Synchronous and free of Tauri types, so it is unit-testable; the command
/// wraps it on a blocking thread and forwards `emit` to the IPC channel.
pub fn run_content_search(
    root: std::path::PathBuf,
    counter: Arc<std::sync::atomic::AtomicU64>,
    query: String,
    limits: GrepLimits,
    emit: Arc<dyn Fn(SearchBatch) + Send + Sync>,
    on_scanned: Option<ScanObserver>,
) -> Result<GrepOutcome, String> {
    let generation = counter.fetch_add(1, Ordering::SeqCst) + 1;

    let cancelled: Arc<dyn Fn() -> bool + Send + Sync> = {
        let counter = counter.clone();
        Arc::new(move || counter.load(Ordering::SeqCst) != generation)
    };

    let on_hits: Box<dyn FnMut(Vec<ContentHit>) + Send> = {
        let emit = emit.clone();
        Box::new(move |hits| {
            emit(SearchBatch {
                generation,
                hits,
                outcome: None,
            });
        })
    };

    let outcome = workspace_grep::search_workspace_content(
        GrepRequest {
            root,
            query,
            generation,
        },
        limits,
        cancelled,
        on_hits,
        on_scanned,
    )
    .map_err(|e| e.to_string())?;

    emit(SearchBatch {
        generation,
        hits: Vec::new(),
        outcome: Some(outcome),
    });

    Ok(outcome)
}

/// Streams content-search hits over `on_batch`. Bumps `lane`'s search
/// generation so an in-flight older search from the same place is cancelled at
/// its next check; the final batch carries the [`GrepOutcome`] with the caps the
/// UI must surface (ADR-026).
#[tauri::command]
pub async fn search_workspace_content(
    state: State<'_, AppState>,
    query: String,
    lane: SearchLane,
    on_batch: Channel<SearchBatch>,
) -> Result<(), String> {
    let root = state
        .workspace_root
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or("no workspace folder is open")?;
    let counter = state.search_generations.counter(lane);

    let emit: Arc<dyn Fn(SearchBatch) + Send + Sync> = Arc::new(move |batch| {
        let _ = on_batch.send(batch);
    });

    tauri::async_runtime::spawn_blocking(move || {
        run_content_search(root, counter, query, GrepLimits::default(), emit, None)
    })
    .await
    .map_err(|e| e.to_string())?
    .map(|_| ())
}
