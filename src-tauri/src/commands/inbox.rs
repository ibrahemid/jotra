use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use jotra_core::inbox::InboxFile;
use jotra_core::watcher::ignore::DEFAULT_IGNORE_TTL;
use jotra_core::workspace::is_ignored_name;
use jotra_storage::inbox_store;
use jotra_storage::notes_move::FolderMove;
use tauri::{AppHandle, Runtime, State};
use tracing::warn;

use crate::commands::config::mutate_config;
use crate::commands::offload::{run_blocking, ERR_COMMAND_STOPPED};
use crate::commands::storage::file_panel;
use crate::poison::recover_poison;
use crate::state::AppState;
use crate::watcher::handler::{classify_inbox_event, start_inbox_watcher, InboxWatcher};

pub fn set_inbox_path_from_path(state: &AppState, raw: &Path) -> Result<String, String> {
    let canonical = crate::security::canonicalize_root(raw)
        .map_err(|e| format!("folder not accessible: {e}"))?;
    if !canonical.is_dir() {
        return Err(format!("not a directory: {}", canonical.display()));
    }

    mutate_config(state, |config| {
        config.inbox.path = Some(canonical.to_string_lossy().into_owned());
        true
    })?;

    {
        let mut root = state.inbox_root.lock().map_err(|e| e.to_string())?;
        *root = Some(canonical.clone());
    }

    let handle = start_inbox_watcher(
        state.event_bus.clone(),
        canonical.clone(),
        state.watcher_ignore.clone(),
    )
    .map_err(|e| e.to_string())?;
    {
        let mut watcher = state.inbox_watcher.lock().map_err(|e| e.to_string())?;
        *watcher = Some(handle);
    }

    Ok(canonical.to_string_lossy().into_owned())
}

pub fn clear_inbox_inner(state: &AppState) -> Result<(), String> {
    mutate_config(state, |config| {
        config.inbox.path = None;
        true
    })?;

    {
        let mut root = state.inbox_root.lock().map_err(|e| e.to_string())?;
        *root = None;
    }

    {
        let mut watcher = state.inbox_watcher.lock().map_err(|e| e.to_string())?;
        *watcher = None;
    }

    Ok(())
}

/// The folder watched for new files while the folder that holds it moves. Its
/// watch is stopped, and a file it had not told of yet is opened afterwards, as
/// one that lands meanwhile is.
///
/// Windows renames no folder while something below it is open, and a watch
/// keeps its folder open.
pub(crate) struct PausedInbox {
    root: PathBuf,
    /// The files that are no news, named from it on: its watch found them there
    /// or has judged them. One that landed too shortly before the watch stopped
    /// is not among them.
    settled: HashSet<PathBuf>,
}

impl PausedInbox {
    /// Stops the watch, or answers `None` when the folder watched is not inside
    /// `moving`.
    pub(crate) fn stop(state: &AppState, moving: &Path) -> Option<Self> {
        const LOCATION: &str = "commands::inbox::PausedInbox::stop";
        let root = recover_poison(state.inbox_root.lock(), LOCATION)
            .clone()
            .filter(|root| root.starts_with(moving))?;
        let watch = {
            let mut slot = recover_poison(state.inbox_watcher.lock(), LOCATION);
            if !is_inbox(state, &root) {
                return None;
            }
            slot.take()
        };
        let settled = match watch.and_then(InboxWatcher::stop) {
            Some(judged) => judged.settled(),
            // Nothing watched it, so nothing in it waits to be told of.
            None => files_in(&root),
        };
        Some(Self { root, settled })
    }

    /// Watches the folder where `moved` took it, and has the next launch find it
    /// there. A folder no move takes stays watched where it is.
    pub(crate) fn follow(self, state: &AppState, moved: &FolderMove<'_>) {
        let now = moved
            .now_at(&self.root)
            .and_then(|folder| crate::security::canonicalize_root(&folder).ok());
        let Some(now) = now else {
            return self.resume(state);
        };
        {
            let mut root = recover_poison(
                state.inbox_root.lock(),
                "commands::inbox::PausedInbox::follow",
            );
            // Another folder was picked while the files moved, or none is
            // watched any more.
            if root.as_ref() != Some(&self.root) {
                return;
            }
            *root = Some(now.clone());
        }
        let text = now.to_string_lossy().into_owned();
        let recorded = mutate_config(state, |config| {
            config.inbox.path = Some(text);
            true
        });
        if let Err(error) = recorded {
            warn!(%error, "the settings still name the watched folder where it was");
        }
        self.watch_at(state, &now, |was| moved.took(was));
    }

    /// Watches the folder again where it was, and hands over what landed in it.
    pub(crate) fn resume(self, state: &AppState) {
        self.watch_at(state, &self.root, |_| true);
    }

    /// Watches `now`, where the folder is, and hands over the files in it that
    /// are news and `came` along, asked by the path each had before.
    fn watch_at(&self, state: &AppState, now: &Path, came: impl Fn(&Path) -> bool) {
        let watch = match start_inbox_watcher(
            state.event_bus.clone(),
            now.to_path_buf(),
            state.watcher_ignore.clone(),
        ) {
            Ok(watch) => Some(watch),
            Err(error) => {
                warn!(%error, "the watched folder is not watched any more");
                None
            }
        };
        {
            let mut slot = recover_poison(
                state.inbox_watcher.lock(),
                "commands::inbox::PausedInbox::watch_at",
            );
            if !is_inbox(state, now) {
                return;
            }
            *slot = watch;
        }
        let mut landed: Vec<PathBuf> = files_in(now)
            .difference(&self.settled)
            .filter(|file| came(&self.root.join(file)))
            .map(|file| now.join(file))
            .collect();
        landed.sort();
        for file in landed {
            let arrived = classify_inbox_event(
                &file,
                now,
                &HashSet::new(),
                &state.watcher_ignore,
                DEFAULT_IGNORE_TTL,
                Instant::now(),
            );
            if let Some(arrived) = arrived {
                state.event_bus.emit(arrived);
            }
        }
    }
}

/// Whether `root` is still the folder watched for new files.
fn is_inbox(state: &AppState, root: &Path) -> bool {
    recover_poison(state.inbox_root.lock(), "commands::inbox::is_inbox").as_deref() == Some(root)
}

/// Every file inside `root` that the watch of it can report, named from `root`
/// on.
fn files_in(root: &Path) -> HashSet<PathBuf> {
    let mut files = HashSet::new();
    let mut folders = vec![PathBuf::new()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(root.join(&folder)) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if is_ignored_name(&name.to_string_lossy()) {
                continue;
            }
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => folders.push(folder.join(name)),
                Ok(kind) if kind.is_file() => {
                    files.insert(folder.join(name));
                }
                _ => {}
            }
        }
    }
    files
}

#[tauri::command]
pub async fn pick_inbox_folder(app: tauri::AppHandle) -> Result<Option<String>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<Option<tauri_plugin_dialog::FilePath>>();
    file_panel(&app)
        .set_title("Watch Folder")
        .pick_folder(move |path| {
            let _ = tx.send(path);
        });

    let picked = rx.await.map_err(|e| e.to_string())?;
    let Some(fp) = picked else {
        return Ok(None);
    };
    let pb = fp.into_path().map_err(|e| e.to_string())?;
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        set_inbox_path_from_path(state, &pb).map(Some)
    })
    .await
}

#[tauri::command]
pub fn clear_inbox(state: State<'_, AppState>) -> Result<(), String> {
    clear_inbox_inner(&state)
}

#[tauri::command]
pub fn get_inbox_path(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let root = state.inbox_root.lock().map_err(|e| e.to_string())?;
    Ok(root.as_ref().map(|p| p.to_string_lossy().into_owned()))
}

#[tauri::command]
pub async fn list_inbox_files<R: Runtime>(app: AppHandle<R>) -> Result<Vec<InboxFile>, String> {
    run_blocking(app, ERR_COMMAND_STOPPED, |state| {
        let root = state.inbox_root.lock().map_err(|e| e.to_string())?.clone();
        match root {
            Some(root) => inbox_store::list_files(&root).map_err(|e| e.to_string()),
            None => Ok(Vec::new()),
        }
    })
    .await
}
