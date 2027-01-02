use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use jotra_core::startup::{classify_data_dir, DataDirVerdict, FolderAsk, Platform};
use jotra_storage::paths::file_name_only;
use tracing::{info, warn};

use crate::commands::workspace::{hold_workspace_root, repeat_root_change};
use crate::poison::recover_poison;
use crate::security::{
    canonicalize_for_authorization, canonicalize_root, resolve_for_containment, AuthorizedPaths,
};
use crate::state::AppState;

/// Opens the folder this launch was `given` on its command line, in place of
/// the saved one, and answers whether a folder is open. With none given, or
/// one that cannot be opened, the saved one is open.
///
/// The watch is left to the caller
/// ([`crate::commands::workspace::spawn_folder_watch`]): on Linux it walks the
/// whole tree, and the window does not wait for that.
pub fn open_launch_folder(state: &AppState, given: Option<PathBuf>) -> bool {
    if let Some(folder) = given {
        match hold_workspace_root(state, &folder) {
            Ok(opened) => {
                info!(
                    folder = %file_name_only(&opened),
                    "folder opened from OS via argv"
                );
                return true;
            }
            Err(e) => warn!(error = %e, "the folder given at launch could not be opened"),
        }
    }
    let is_restored = open_folder(state).is_some();
    if is_restored {
        crate::workspace_index::spawn_rebuild(state.workspace_index.clone());
    }
    is_restored
}

/// The folder that is open now, if any.
fn open_folder(state: &AppState) -> Option<PathBuf> {
    recover_poison(state.workspace_root.lock(), "startup::open_folder").clone()
}

/// [`open_folder`] once one that is being opened or closed now is through: the
/// watch's lock is held for as long as that takes.
fn open_folder_when_settled(state: &AppState) -> Option<PathBuf> {
    let _one_at_a_time = recover_poison(
        state.workspace_watcher.lock(),
        "startup::open_folder_when_settled",
    );
    open_folder(state)
}

/// Takes a place in the order for what was just asked for from outside the
/// window ([`jotra_core::startup::FolderAsks`]). It asks no disk, so the main
/// thread can.
pub fn ask_for_folder(state: &AppState) -> FolderAsk {
    state.folder_asks.ask(|| open_folder(state))
}

/// What came of a folder asked for from outside the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskedFolder {
    /// It is open.
    Opened,
    /// Another was asked for later and is open, or the person opened or closed
    /// one since. That stays.
    StaysClosed,
    /// It could not be opened. The folder that was open stays.
    Failed,
}

/// Opens the folder at `raw` for `asked`, unless that was decided since.
///
/// The watch is left to the caller
/// ([`crate::commands::workspace::spawn_folder_watch`]).
pub fn open_asked_folder(state: &AppState, asked: &FolderAsk, raw: &Path) -> AskedFolder {
    // Every other ask waits while one opens its folder, so a disk that is slow
    // to answer is heard out first.
    let opened = canonicalize_root(raw)
        .map_err(|e| e.to_string())
        .map(|folder| {
            state.folder_asks.open_in_turn(
                asked,
                || open_folder_when_settled(state),
                || hold_workspace_root(state, &folder),
            )
        });
    match opened {
        Ok(Some(Ok(opened))) => {
            info!(folder = %file_name_only(&opened), "folder opened from outside the window");
            AskedFolder::Opened
        }
        Ok(None) => {
            info!("a folder that answered late stays closed");
            AskedFolder::StaysClosed
        }
        Ok(Some(Err(error))) | Err(error) => {
            warn!(%error, "a folder asked for from outside the window could not be opened");
            AskedFolder::Failed
        }
    }
}

/// The environment tauri starts Jotra again from, without the arguments of this
/// launch.
///
/// After an update the restart and the Windows installer both hand on the
/// arguments held in it. The files, links and folder among them were opened
/// when this launch started, and would open again over what is open now.
/// `--login` would keep the new window hidden.
pub fn restart_environment(mut env: tauri::Env) -> tauri::Env {
    // The updater takes what follows the program's own path.
    env.args_os.truncate(1);
    env
}

/// Marks the frontend ready and takes the files parked until it was.
///
/// The flag is flipped under the `pending` lock, the same lock
/// [`park_or_pass_opens`] reads it under, so a file opened from the OS while
/// the frontend reports ready is either in what this returns or passed on by
/// the caller that brought it, never parked after the drain.
pub fn mark_ready_and_drain(pending: &Mutex<Vec<String>>, ready: &AtomicBool) -> Vec<String> {
    let mut parked = match pending.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    ready.store(true, Ordering::SeqCst);
    std::mem::take(&mut *parked)
}

/// [`mark_ready_and_drain`] for the running app. The first time, it also raises
/// the last change of the open folder again, made before the frontend listened.
///
/// A page that loads again reports ready again. It read which folder is open as
/// it started, so only a change made since ([`page_gone`]) is raised for it.
pub fn mark_frontend_ready(state: &AppState) -> Vec<String> {
    let is_first = !state.frontend_ready.load(Ordering::SeqCst);
    let parked = mark_ready_and_drain(&state.pending_opens, &state.frontend_ready);
    if is_first {
        repeat_root_change(state);
    }
    parked
}

/// Takes back the last ready report when the main window starts loading a page
/// again, as macOS has it do once its web process ends: until the new page
/// reports ready nobody hears an event, and no quit has a flush to wait for.
///
/// The new page reads which folder is open as it starts, so the last change of
/// it is dropped. A page whose load brought no ready report yet keeps it.
///
/// A question that held a quit went with the page, so the quit goes on.
pub fn page_gone(state: &AppState) {
    state.quit.let_go();
    let _parked = recover_poison(state.pending_opens.lock(), "startup::page_gone");
    if state.frontend_ready.swap(false, Ordering::SeqCst) {
        state.event_bus.forget_root_change();
    }
}

/// Parks `files` until the frontend is ready, or hands them back for the
/// caller to send now when it already is.
///
/// Reads the flag under the `pending` lock (see [`mark_ready_and_drain`]).
pub fn park_or_pass_opens(
    pending: &Mutex<Vec<String>>,
    ready: &AtomicBool,
    files: Vec<String>,
) -> Option<Vec<String>> {
    let mut parked = match pending.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if ready.load(Ordering::SeqCst) {
        return Some(files);
    }
    parked.extend(files);
    None
}

pub fn authorize_and_canonicalize(
    authorized: &AuthorizedPaths,
    raw_paths: &[String],
) -> Vec<String> {
    let mut out = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        if let Ok(canonical) = canonicalize_for_authorization(Path::new(raw)) {
            authorized.record_for_open(canonical.clone());
            out.push(canonical);
        }
    }
    out
}

/// The platform table [`jotra_core::startup::classify_data_dir`] is given.
///
/// Each host builds only its own constant; the other tables are reached from
/// tests, which pass the variant they mean.
#[cfg(target_os = "macos")]
pub const HOST_PLATFORM: Platform = Platform::Macos;
/// The platform table [`jotra_core::startup::classify_data_dir`] is given.
#[cfg(target_os = "windows")]
pub const HOST_PLATFORM: Platform = Platform::Windows;
/// The platform table [`jotra_core::startup::classify_data_dir`] is given.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub const HOST_PLATFORM: Platform = Platform::Linux;

/// The `.stfolder` marker file name Syncthing writes at the top of every
/// folder it syncs.
const STFOLDER: &str = ".stfolder";

/// Ancestors of `dir` that hold a [`STFOLDER`] marker, nearest first.
///
/// Syncthing names a synced folder whatever the user named it, so the marker
/// is the only signal there is. The walk is bounded by the ancestor count, so
/// it costs a handful of `exists()` calls on the startup path.
pub fn stfolder_markers(dir: &Path) -> Vec<PathBuf> {
    dir.ancestors()
        .filter(|ancestor| ancestor.join(STFOLDER).exists())
        .map(Path::to_path_buf)
        .collect()
}

/// Asks [`classify_data_dir`] where `data_dir` will land and returns the
/// first answer that stops the launch.
///
/// The policy compares paths as given, so the adapter has to resolve them
/// first. [`resolve_for_containment`] resolves the deepest part of the path
/// that exists and appends the rest, which is what makes the answer honest on
/// a first launch: the folder Jotra is about to create does not exist, so
/// `canonicalize` alone says nothing, and a symlinked parent would carry the
/// database into a synced folder unseen. On macOS it also settles the
/// `/var` against `/private/var` spelling `notes_root` arrives in.
///
/// The resolved path is asked about first, so a refusal names the folder the
/// database would land in. The path as given is asked about second, for the
/// paths resolution has no answer for: a relative or non-UTF-8 `JOTRA_DATA_DIR`
/// returns `None` there, and so does a symlink whose target does not exist,
/// which `create_dir_all` then turns down in `AppState::initialize` rather
/// than following.
pub fn data_dir_verdict(
    data_dir: &Path,
    home: Option<&Path>,
    notes_root: Option<&Path>,
) -> DataDirVerdict {
    let mut spellings = Vec::with_capacity(2);
    if let Some(planned) = resolve_for_containment(data_dir).map(PathBuf::from) {
        spellings.push(planned);
    }
    if !spellings.iter().any(|known| known == data_dir) {
        spellings.push(data_dir.to_path_buf());
    }

    for spelling in &spellings {
        let verdict = classify_data_dir(
            HOST_PLATFORM,
            spelling,
            home,
            notes_root,
            &stfolder_markers(spelling),
        );
        if verdict != DataDirVerdict::Ok {
            return verdict;
        }
    }
    DataDirVerdict::Ok
}

/// The sync service whose tree `dir` sits in, as the user knows it, or `None`
/// when the folder is not in one.
///
/// The same classifier that refuses a data folder in a synced tree
/// ([`classify_data_dir`]), asked about the notes folder, where the answer is
/// the opposite: notes in a synced folder are the point, and the name is what
/// Settings reports. `notes_root` is not passed, because the overlap between
/// the two folders is the data folder's question and is answered at launch.
pub fn sync_provider_for(dir: &Path, home: Option<&Path>) -> Option<String> {
    let resolved = resolve_for_containment(dir)
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.to_path_buf());

    match classify_data_dir(
        HOST_PLATFORM,
        &resolved,
        home,
        None,
        &stfolder_markers(&resolved),
    ) {
        DataDirVerdict::InsideSyncProvider { provider, .. } => Some(provider.label().to_string()),
        DataDirVerdict::InsideSyncContainer { name, .. } => Some(name),
        DataDirVerdict::Ok | DataDirVerdict::InsideNotesFolder { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notes_folder_under_a_syncthing_marker_names_syncthing() {
        let dir = tempfile::TempDir::new().unwrap();
        let synced = dir.path().join("Sync");
        std::fs::create_dir_all(synced.join(".stfolder")).unwrap();
        let notes = synced.join("Jotra");
        std::fs::create_dir_all(&notes).unwrap();

        assert_eq!(
            sync_provider_for(&notes, None),
            Some("Syncthing".to_string())
        );
    }

    #[test]
    fn a_notes_folder_under_a_provider_folder_names_the_provider() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = crate::security::canonicalize_root(dir.path()).unwrap();
        let notes = home.join("Dropbox").join("Jotra");
        std::fs::create_dir_all(&notes).unwrap();

        assert_eq!(
            sync_provider_for(&notes, Some(&home)),
            Some("Dropbox".to_string())
        );
    }

    #[test]
    fn a_notes_folder_outside_a_synced_tree_names_nothing() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = crate::security::canonicalize_root(dir.path()).unwrap();
        let notes = home.join("Jotra");
        std::fs::create_dir_all(&notes).unwrap();

        assert_eq!(sync_provider_for(&notes, Some(&home)), None);
    }
}
