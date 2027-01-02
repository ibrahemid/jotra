use std::path::Path;

use tauri::{AppHandle, Manager, Runtime, State};
use tauri_plugin_dialog::{DialogExt, FileDialogBuilder};

use crate::commands::offload::{run_blocking, ERR_COMMAND_STOPPED};
use crate::state::AppState;

/// What the person reads when no file manager opened.
const NO_FILE_MANAGER: &str = "Could not open the file manager.";

#[derive(Debug, serde::Serialize)]
pub struct StorageInfo {
    pub db_path: String,
    pub dir: String,
}

/// IPC: absolute paths to the SQLite database file and its parent directory.
#[tauri::command]
pub fn get_storage_info(state: State<'_, AppState>) -> StorageInfo {
    let dir = state.jotra_dir.clone();
    let db_path = jotra_storage::data_folder::locate_index(&dir);
    StorageInfo {
        db_path: db_path.to_string_lossy().into_owned(),
        dir: dir.to_string_lossy().into_owned(),
    }
}

/// IPC: reveal the SQLite database in the OS file manager. Falls back to the
/// storage directory when the database file does not exist yet.
#[tauri::command]
pub async fn reveal_storage_path<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    run_blocking(app, ERR_COMMAND_STOPPED, |state| {
        let db_path = jotra_storage::data_folder::locate_index(&state.jotra_dir);
        if db_path.exists() {
            show_in_file_manager(&db_path)
        } else {
            open_folder_in_file_manager(&state.jotra_dir)
        }
    })
    .await
}

/// Opens `dir` in the platform's file manager.
///
/// A folder is opened rather than selected. The notes folder's whole point is
/// what is inside it, and every platform's "select" verb would hand back the
/// folder's parent with one icon highlighted (ADR-028 section 2).
///
/// Waits on the system, so it is called off the main thread ([`run_blocking`]).
pub(crate) fn open_folder_in_file_manager(dir: &Path) -> Result<(), String> {
    tauri_plugin_opener::open_path(dir, None::<&str>).map_err(|error| {
        tracing::warn!(%error, "opening the file manager failed");
        NO_FILE_MANAGER.to_string()
    })
}

/// Opens the platform's file manager with `target` selected.
///
/// Shared with the note commands, which put the same action on a note row:
/// one place asks the system, and one sentence comes back when it cannot
/// answer. Called off the main thread, as [`open_folder_in_file_manager`] is.
pub(crate) fn show_in_file_manager(target: &Path) -> Result<(), String> {
    select_or_open_folder(
        target,
        |target| tauri_plugin_opener::reveal_item_in_dir(target),
        open_folder_in_file_manager,
    )
}

/// Selects `target` with `select`, and where that fails opens its folder with
/// `open_folder`: a Linux desktop selects a file only when its file manager
/// answers on D-Bus.
fn select_or_open_folder(
    target: &Path,
    select: impl FnOnce(&Path) -> Result<(), tauri_plugin_opener::Error>,
    open_folder: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let Err(error) = select(target) else {
        return Ok(());
    };
    tracing::warn!(%error, "the file was not selected in the file manager");
    match target.parent() {
        Some(folder) => open_folder(folder),
        None => Err(NO_FILE_MANAGER.to_string()),
    }
}

/// The system's panel for picking files and folders, over Jotra's window.
///
/// On Windows a panel with no parent can fall behind the window, which stays
/// usable under it.
pub(crate) fn file_panel<R: Runtime>(app: &AppHandle<R>) -> FileDialogBuilder<R> {
    let panel = app.dialog().file();
    match app.get_webview_window("main") {
        Some(window) => panel.set_parent(&window),
        None => panel,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_cannot_be_selected_has_its_folder_opened() {
        let plan = Path::new("/notes/plan.md");
        let opened = std::cell::RefCell::new(Vec::new());

        let answer = select_or_open_folder(
            plan,
            |_| {
                let no_service = std::io::Error::other("no such service");
                Err(tauri_plugin_opener::Error::Io(no_service))
            },
            |folder| {
                opened.borrow_mut().push(folder.to_path_buf());
                Ok(())
            },
        );
        assert_eq!(answer, Ok(()));
        assert_eq!(*opened.borrow(), [Path::new("/notes")]);

        let selected = select_or_open_folder(plan, |_| Ok(()), |_| Err("opened too".to_string()));
        assert_eq!(selected, Ok(()));
    }

    /// The part of a source file above its tests.
    fn code(source: &'static str) -> &'static str {
        source.split("#[cfg(test)]\nmod tests").next().unwrap()
    }

    #[test]
    fn showing_a_file_starts_no_process_here() {
        let storage = code(include_str!("storage.rs"));
        assert!(!storage.contains("process::Command"));
    }

    #[test]
    fn a_path_that_is_gone_says_the_file_manager_did_not_open() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone");
        let said = Err("Could not open the file manager.".to_string());
        assert_eq!(open_folder_in_file_manager(&gone), said);
        assert_eq!(show_in_file_manager(&gone.join("a.txt")), said);
    }

    #[test]
    fn every_command_that_shows_a_file_runs_off_the_main_thread() {
        let storage = code(include_str!("storage.rs"));
        let notes = code(include_str!("notes.rs"));
        let workspace = include_str!("workspace.rs");
        for (source, command) in [
            (storage, "reveal_storage_path"),
            (notes, "show_note_in_file_manager"),
            (notes, "show_notes_file_in_file_manager"),
            (notes, "show_notes_folder_in_finder"),
            (notes, "show_migrated_files"),
            (workspace, "show_workspace_entry_in_file_manager"),
        ] {
            let body = source
                .split(&format!("pub async fn {command}<"))
                .nth(1)
                .unwrap_or_else(|| panic!("{command} runs on the main thread"));
            let body = &body[..body.find("\n}\n").unwrap()];
            assert!(body.contains("run_blocking(app, "), "{command}");
        }
    }

    #[test]
    fn every_file_panel_opens_over_the_window() {
        let storage = code(include_str!("storage.rs"));
        let panel = storage
            .split("pub(crate) fn file_panel<")
            .nth(1)
            .expect("the one place a panel is made");
        assert!(panel[..panel.find("\n}\n").unwrap()].contains(".set_parent(&window)"));

        for (name, source) in [
            ("file.rs", include_str!("file.rs")),
            ("inbox.rs", include_str!("inbox.rs")),
            ("notes.rs", include_str!("notes.rs")),
            ("workspace.rs", include_str!("workspace.rs")),
        ] {
            assert!(!source.contains(".dialog()"), "{name} makes a panel itself");
            assert!(source.contains("file_panel("), "{name}");
        }
    }

    #[test]
    fn storage_info_serializes_expected_keys() {
        let info = StorageInfo {
            db_path: "/a/jotra.db".into(),
            dir: "/a".into(),
        };
        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("db_path"));
        assert!(json.contains("\"dir\""));
    }
}
