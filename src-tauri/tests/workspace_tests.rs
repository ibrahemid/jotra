#[path = "support/app_state.rs"]
mod app_state;

use app_state::AppStateBuilder;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use jotra_core::buffer::manager::BufferManager;
use jotra_core::config::FileExtension;
use jotra_core::events::bus::JotraEvent;
use jotra_core::file_ops::arg_folder_from_iter;
use jotra_tauri_lib::commands::buffer::{decide_create_buffer, CreateDecision};
use jotra_tauri_lib::commands::file::open_file_from_path;
use jotra_tauri_lib::commands::notes::move_notes_folder_to;
use jotra_tauri_lib::commands::workspace::{
    clear_workspace_root, clear_workspace_root_inner, hold_workspace_root,
    list_workspace_dir_inner, make_picked_file, open_picked_folder, rewatch_workspace,
    search_workspace_files_inner, set_workspace_root_from_path, suggest_new_file,
    workspace_reveal_target, ERR_NOT_IN_FOLDER,
};
use jotra_tauri_lib::first_run::finish_first_run_inner;
use jotra_tauri_lib::security::canonicalize_root;
use jotra_tauri_lib::startup::{
    mark_frontend_ready, open_launch_folder, page_gone, park_or_pass_opens, restart_environment,
};
use jotra_tauri_lib::state::AppState;
use tauri::test::{mock_builder, mock_context, noop_assets};
use tauri::{Listener, Manager};
use tempfile::TempDir;

fn make_state(dir: &TempDir) -> AppState {
    AppStateBuilder::new(dir.path()).build()
}

#[test]
fn set_root_canonicalizes_persists_and_starts_watcher() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();

    let root = set_workspace_root_from_path(&state, ws.path()).expect("set root");

    assert_eq!(
        root,
        jotra_tauri_lib::security::canonicalize_root(ws.path())
            .unwrap()
            .to_string_lossy()
    );
    assert!(state.workspace_watcher.lock().unwrap().is_some());
    assert_eq!(
        state.config.lock().unwrap().workspace.root.as_deref(),
        Some(root.as_str())
    );

    let persisted = state.config_store.read().expect("read config back");
    assert_eq!(persisted.workspace.root.as_deref(), Some(root.as_str()));
}

#[test]
fn set_root_rejects_file_path() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    let file = ws.path().join("a.txt");
    std::fs::write(&file, "x").unwrap();

    assert!(set_workspace_root_from_path(&state, &file).is_err());
}

#[test]
fn set_root_rejects_missing_path() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);

    assert!(
        set_workspace_root_from_path(&state, std::path::Path::new("/nonexistent/jotra-ws"))
            .is_err()
    );
}

#[test]
fn clear_root_drops_state_watcher_and_config() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();

    set_workspace_root_from_path(&state, ws.path()).expect("set root");
    clear_workspace_root_inner(&state).expect("clear root");

    assert!(state.workspace_root.lock().unwrap().is_none());
    assert!(state.workspace_watcher.lock().unwrap().is_none());
    assert!(state.config.lock().unwrap().workspace.root.is_none());

    let persisted = state.config_store.read().expect("read config back");
    assert!(persisted.workspace.root.is_none());
}

#[test]
fn list_dir_without_root_errors() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);

    assert!(list_workspace_dir_inner(&state, "/tmp").is_err());
}

#[test]
fn list_dir_inside_root_returns_sorted_entries() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    std::fs::create_dir(ws.path().join("src")).unwrap();
    std::fs::write(ws.path().join("a.md"), "x").unwrap();
    std::fs::create_dir(ws.path().join("node_modules")).unwrap();

    let root = set_workspace_root_from_path(&state, ws.path()).expect("set root");

    let entries = list_workspace_dir_inner(&state, &root)
        .expect("list")
        .entries;
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["src", "a.md"]);
}

#[test]
fn a_listed_entry_carries_the_conflict_flag_over_the_wire() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join("a.md"), "x").unwrap();
    std::fs::write(
        ws.path().join("a.sync-conflict-20260822-120000-ABCD.md"),
        "x",
    )
    .unwrap();
    std::fs::write(ws.path().join(".a.md.icloud"), "").unwrap();

    let root = set_workspace_root_from_path(&state, ws.path()).expect("set root");
    let entries = list_workspace_dir_inner(&state, &root)
        .expect("list")
        .entries;

    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["a.md", "a.sync-conflict-20260822-120000-ABCD.md"]);

    let payload = serde_json::to_value(&entries).expect("serialize");
    assert_eq!(payload[0]["conflict_copy"], serde_json::Value::Null);
    assert_eq!(payload[1]["conflict_copy"], "sync_client");
}

#[test]
fn list_dir_outside_root_is_rejected() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();

    set_workspace_root_from_path(&state, ws.path()).expect("set root");

    assert!(list_workspace_dir_inner(&state, &outside.path().to_string_lossy()).is_err());
}

#[test]
fn a_reveal_names_an_entry_of_the_open_folder_and_nothing_else() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    std::fs::create_dir(ws.path().join("src")).unwrap();
    std::fs::write(ws.path().join("src").join("main.rs"), "").unwrap();
    std::fs::write(outside.path().join("secret.txt"), "").unwrap();

    assert_eq!(
        workspace_reveal_target(&state, &ws.path().join("src").to_string_lossy()),
        Err(ERR_NOT_IN_FOLDER.to_string()),
        "no folder is open yet"
    );

    let root = set_workspace_root_from_path(&state, ws.path()).expect("set root");
    let (folder, folder_is_dir) =
        workspace_reveal_target(&state, &format!("{root}/src")).expect("a folder in it");
    assert!(folder_is_dir);
    assert!(folder.ends_with("src"));
    let (file, file_is_dir) =
        workspace_reveal_target(&state, &format!("{root}/src/main.rs")).expect("a file in it");
    assert!(!file_is_dir);
    assert!(file.ends_with("main.rs"));

    for refused in [
        outside
            .path()
            .join("secret.txt")
            .to_string_lossy()
            .into_owned(),
        format!("{root}/../"),
    ] {
        assert_eq!(
            workspace_reveal_target(&state, &refused),
            Err(ERR_NOT_IN_FOLDER.to_string()),
            "{refused} is not in the open folder"
        );
    }
}

/// Long enough for a loaded machine; only a failing run waits it out.
const DELIVERY_BOUND: Duration = Duration::from_secs(15);

/// What the workspace watcher says on the bus, in order: each changed path,
/// and `swept:<root>` for a sweep.
fn workspace_reports(state: &AppState) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    state.event_bus.subscribe(move |event| match event {
        JotraEvent::WorkspaceChanged { path, .. } => {
            let _ = tx.send(path.clone());
        }
        JotraEvent::WorkspaceSwept { root, .. } => {
            let _ = tx.send(format!("swept:{root}"));
        }
        _ => {}
    });
    rx
}

/// The reports received up to and including the first one `stop` accepts, or
/// `None` when none came within [`DELIVERY_BOUND`].
fn reports_through(
    rx: &mpsc::Receiver<String>,
    stop: impl Fn(&str) -> bool,
) -> Option<Vec<String>> {
    let deadline = Instant::now() + DELIVERY_BOUND;
    let mut seen = Vec::new();
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let report = rx.recv_timeout(left).ok()?;
        let done = stop(&report);
        seen.push(report);
        if done {
            return Some(seen);
        }
    }
    None
}

/// Hands the workspace watcher `paths` as one delivery, as the platform would
/// after its debounce.
fn deliver_to_workspace(state: &AppState, paths: &[PathBuf]) {
    state
        .workspace_watcher
        .lock()
        .unwrap()
        .as_ref()
        .expect("the workspace watcher")
        .deliver(paths)
        .expect("the workspace watcher takes the delivery");
}

/// The one test here that runs the platform's watcher. Delivery lags on a
/// loaded machine, so a file that has not been reported is followed by
/// another, each under a new name.
#[test]
fn the_platform_watcher_reports_a_new_file_in_the_workspace() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    let rx = workspace_reports(&state);

    set_workspace_root_from_path(&state, ws.path()).expect("set root");

    let heard = (0..4).any(|attempt| {
        let name = format!("fresh-{attempt}.md");
        std::fs::write(ws.path().join(&name), "hello").unwrap();
        reports_through(&rx, |report| report.ends_with(&name)).is_some()
    });
    assert!(heard, "a file written into the workspace never arrived");
}

#[test]
fn lost_changes_sweep_the_workspace() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    let rx = workspace_reports(&state);
    let root = set_workspace_root_from_path(&state, ws.path()).expect("set root");

    state
        .workspace_watcher
        .lock()
        .unwrap()
        .as_ref()
        .expect("the workspace watcher")
        .deliver_rescan()
        .expect("the workspace watcher takes the rescan");

    let sweep = format!("swept:{root}");
    assert!(reports_through(&rx, |report| report == sweep).is_some());
}

/// The notes folder opened as the workspace lists what the notes walk reads:
/// a note under `vendor/` is in the tree as it is in search and backlinks, and
/// only what another tool keeps for itself is left out (RC-D4).
#[test]
fn the_notes_folder_as_the_workspace_lists_the_notes_under_vendor() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    std::fs::create_dir_all(notes.join("vendor")).unwrap();
    std::fs::write(notes.join("vendor").join("Acme.md"), "supplier").unwrap();
    std::fs::create_dir(notes.join("build")).unwrap();
    std::fs::create_dir(notes.join(".obsidian")).unwrap();
    std::fs::write(notes.join("Home.md"), "see [[Acme]]").unwrap();

    let root = set_workspace_root_from_path(&state, &notes).expect("set root");

    let entries = list_workspace_dir_inner(&state, &root)
        .expect("list")
        .entries;
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["build", "vendor", "Home.md"]);
    let vendor = &entries[1].path;
    let entries = list_workspace_dir_inner(&state, vendor)
        .expect("list vendor")
        .entries;
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["Acme.md"]);
}

/// Any other folder opened as the workspace keeps the code-workspace list.
#[test]
fn a_code_workspace_still_hides_vendor() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    std::fs::create_dir(ws.path().join("vendor")).unwrap();
    std::fs::write(ws.path().join("vendor").join("Acme.md"), "supplier").unwrap();
    std::fs::write(ws.path().join("main.rs"), "fn main() {}").unwrap();

    let root = set_workspace_root_from_path(&state, ws.path()).expect("set root");

    let entries = list_workspace_dir_inner(&state, &root)
        .expect("list")
        .entries;
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["main.rs"]);
}

/// A change to `vendor/Acme.md` delivered with one to `marker.md` beside it,
/// and what the watcher said up to the marker, which every kind of folder
/// reports.
fn reports_for_a_vendor_note(state: &AppState, root: &Path) -> Vec<String> {
    let rx = workspace_reports(state);
    let note = root.join("vendor").join("Acme.md");
    let marker = root.join("marker.md");
    std::fs::write(&note, "supplier").unwrap();
    std::fs::write(&marker, "written last").unwrap();
    deliver_to_workspace(state, &[note, marker]);
    reports_through(&rx, |report| report.ends_with("marker.md")).expect("the marker arrived")
}

/// The tree of the notes folder opened as the workspace hears about a note
/// written under `vendor/`, so the folder it lists stays current.
#[test]
fn the_notes_folder_as_the_workspace_hears_a_note_under_vendor() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    std::fs::create_dir_all(notes.join("vendor")).unwrap();

    let root = set_workspace_root_from_path(&state, &notes).expect("set root");

    let seen = reports_for_a_vendor_note(&state, Path::new(&root));
    assert!(
        seen.iter().any(|p| p.ends_with("Acme.md")),
        "the change under vendor/ never reached the tree: {seen:?}"
    );
}

/// When the notes folder moves into the folder open as the workspace, that
/// folder's tree lists and hears what the notes walk reads from then on.
#[test]
fn the_workspace_the_notes_folder_moves_into_lists_and_hears_vendor() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    std::fs::create_dir(ws.path().join("vendor")).unwrap();

    let root = set_workspace_root_from_path(&state, ws.path()).expect("set root");
    let names = |state: &AppState| -> Vec<String> {
        list_workspace_dir_inner(state, &root)
            .expect("list")
            .entries
            .into_iter()
            .map(|e| e.name)
            .collect()
    };
    assert!(names(&state).is_empty(), "a code workspace hides vendor/");

    move_notes_folder_to(&state, Path::new(&root)).expect("move");
    assert_eq!(names(&state), ["vendor"]);

    let seen = reports_for_a_vendor_note(&state, Path::new(&root));
    assert!(
        seen.iter().any(|p| p.ends_with("Acme.md")),
        "the change under vendor/ never reached the tree after the move: {seen:?}"
    );
}

/// An install into `.venv` inside an opened code folder reaches nothing: no
/// event for any of its files, while a file delivered beside it afterwards
/// still arrives, which shows the watcher was listening the whole time (TS-12).
#[test]
fn an_install_into_a_venv_inside_the_workspace_raises_no_event() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    let rx = workspace_reports(&state);

    let root = PathBuf::from(set_workspace_root_from_path(&state, ws.path()).expect("set root"));

    let site = root.join(".venv/lib/python3.12/site-packages");
    let install: Vec<PathBuf> = (0..40)
        .flat_map(|package| {
            let folder = site.join(format!("pkg{package}"));
            (0..10).map(move |module| folder.join(format!("m{module}.py")))
        })
        .collect();
    deliver_to_workspace(&state, &install);
    std::fs::write(root.join("after.md"), "written last").unwrap();
    deliver_to_workspace(&state, &[root.join("after.md")]);

    let from_the_install = |report: &str| report.contains(".venv") || report.starts_with("swept:");
    let seen = reports_through(&rx, |report| {
        report.ends_with("after.md") || from_the_install(report)
    })
    .expect("the file delivered after the install arrived");
    let from_the_install: Vec<&String> = seen.iter().filter(|p| from_the_install(p)).collect();
    assert!(from_the_install.is_empty(), "{from_the_install:?}");
}

#[test]
fn a_new_file_panel_opens_in_the_folder_asked_for_with_a_name_nothing_there_has() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    std::fs::create_dir(ws.path().join("src")).unwrap();
    let root = set_workspace_root_from_path(&state, ws.path()).expect("set root");
    let folder = PathBuf::from(&root).join("src");

    let (at, first) = suggest_new_file(&state, &folder.to_string_lossy()).expect("a place");
    std::fs::write(at.join(&first), "").unwrap();
    let (again, second) = suggest_new_file(&state, &folder.to_string_lossy()).expect("a place");

    assert_eq!(at, folder);
    assert_eq!(again, folder);
    assert_ne!(first, second);
}

/// Its first save makes a file under that name.
#[test]
fn a_new_file_panel_keeps_clear_of_the_name_a_tab_with_no_file_shows() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    let root = set_workspace_root_from_path(&state, ws.path()).expect("set root");
    let store = state.lock_store();
    let tab = match decide_create_buffer(&store, &mut BufferManager::new(), None).expect("a tab") {
        CreateDecision::Reuse(tab) | CreateDecision::Create(tab) => tab,
    };
    store.insert(&tab).expect("its row");
    drop(store);

    let (_, offered) = suggest_new_file(&state, &root).expect("a place");

    assert_ne!(
        Path::new(&offered)
            .file_stem()
            .and_then(|stem| stem.to_str()),
        Some(tab.title.as_str())
    );
}

#[test]
fn a_new_file_panel_opens_nowhere_the_opened_folder_does_not_hold() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    let elsewhere = TempDir::new().unwrap();

    let none_open = suggest_new_file(&state, &ws.path().to_string_lossy());
    assert_eq!(none_open, Err(ERR_NOT_IN_FOLDER.to_string()));

    let root = set_workspace_root_from_path(&state, ws.path()).expect("set root");
    std::fs::write(ws.path().join("a.txt"), "x").unwrap();
    for refused in [
        elsewhere.path().to_string_lossy().into_owned(),
        format!("{root}/.."),
        format!("{root}/a.txt"),
    ] {
        assert_eq!(
            suggest_new_file(&state, &refused),
            Err(ERR_NOT_IN_FOLDER.to_string()),
        );
    }
}

#[test]
fn the_picked_file_is_made_empty_and_may_be_opened() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    set_workspace_root_from_path(&state, ws.path()).expect("set root");

    let made = make_picked_file(&state, &ws.path().join("plan.md")).expect("made");

    assert!(!made.existed);
    assert_eq!(std::fs::read(ws.path().join("plan.md")).unwrap(), b"");
    let opened = open_file_from_path(&state, &made.path).expect("the file opens");
    assert_eq!(
        opened.doc.and_then(|doc| doc.source_path).as_deref(),
        Some(made.path.as_str())
    );
}

#[test]
fn a_file_already_at_the_picked_place_keeps_its_text() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    set_workspace_root_from_path(&state, ws.path()).expect("set root");
    let taken = ws.path().join("plan.md");
    std::fs::write(&taken, "kept").unwrap();

    let made = make_picked_file(&state, &taken).expect("answered");

    assert!(made.existed);
    assert_eq!(std::fs::read_to_string(&taken).unwrap(), "kept");
}

#[test]
fn a_picked_place_that_takes_no_file_makes_none_and_opens_nothing() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    set_workspace_root_from_path(&state, ws.path()).expect("set root");
    std::fs::create_dir(ws.path().join("folder")).unwrap();

    assert!(make_picked_file(&state, &ws.path().join("folder")).is_err());
    let missing = ws.path().join("gone").join("plan.md");
    assert!(make_picked_file(&state, &missing).is_err());
    assert!(!missing.exists());
    assert!(open_file_from_path(&state, &missing.to_string_lossy()).is_err());
}

#[test]
fn a_new_file_picked_inside_the_notes_folder_is_indexed_and_announced() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let (tx, rx) = mpsc::channel();
    state.event_bus.subscribe(move |event| {
        if let JotraEvent::NotesIndexed { paths, .. } = event {
            let _ = tx.send(paths.clone());
        }
    });

    let made = make_picked_file(&state, &notes.join("picked.md")).expect("made");

    let announced = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the tree and search hear of it");
    assert!(
        announced.iter().any(|path| path.ends_with("picked.md")),
        "{announced:?}"
    );
    assert!(!made.existed);
}

/// What the bus says about the opened folder from here on: the folder each
/// change leaves open.
fn root_changes(state: &AppState) -> mpsc::Receiver<Option<String>> {
    let (tx, rx) = mpsc::channel();
    state.event_bus.subscribe(move |event| {
        if let JotraEvent::WorkspaceRootChanged { root } = event {
            let _ = tx.send(root.clone());
        }
    });
    rx
}

fn open_root(state: &AppState) -> Option<String> {
    state
        .workspace_root
        .lock()
        .unwrap()
        .as_ref()
        .map(|root| root.to_string_lossy().into_owned())
}

fn saved_root(state: &AppState) -> Option<String> {
    state
        .config_store
        .read()
        .expect("read config back")
        .workspace
        .root
}

fn is_watched(state: &AppState) -> bool {
    state.workspace_watcher.lock().unwrap().is_some()
}

/// Waits until an open running on another thread has recorded its folder in
/// the settings.
fn wait_until_recorded(state: &AppState) {
    let deadline = Instant::now() + DELIVERY_BOUND;
    while state.config.lock().unwrap().workspace.root.is_none() {
        assert!(Instant::now() < deadline, "the folder was never recorded");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A folder's path as Jotra spells it once it is open.
fn spelled(folder: &Path) -> String {
    canonicalize_root(folder)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

#[test]
fn opening_and_closing_a_folder_each_say_which_folder_is_open_now() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    let heard = root_changes(&state);

    let opened = set_workspace_root_from_path(&state, ws.path()).expect("open");
    clear_workspace_root_inner(&state).expect("close");

    assert_eq!(heard.try_iter().collect::<Vec<_>>(), [Some(opened), None]);
}

/// The change is raised while the folder is still held, so a second open
/// cannot be heard before the one it replaces.
#[test]
fn a_folder_change_is_raised_before_another_open_can_start() {
    let dir = TempDir::new().unwrap();
    let state = Arc::new(make_state(&dir));
    let ws = TempDir::new().unwrap();
    let (tx, held) = mpsc::channel();
    let raised_on = Arc::downgrade(&state);
    state.event_bus.subscribe(move |event| {
        if let JotraEvent::WorkspaceRootChanged { .. } = event {
            let state = raised_on.upgrade().expect("the state");
            let _ = tx.send(state.workspace_root.try_lock().is_err());
        }
    });

    set_workspace_root_from_path(&state, ws.path()).expect("open");
    clear_workspace_root_inner(&state).expect("close");

    assert_eq!(held.try_iter().collect::<Vec<_>>(), [true, true]);
}

/// The first open waits here for the file-name index, past the settings and
/// short of the folder. The second waits behind it, and a reader of the open
/// folder for neither.
#[test]
fn opens_that_meet_take_turns_and_end_on_one_folder_everywhere() {
    let dir = TempDir::new().unwrap();
    let state = Arc::new(make_state(&dir));
    let (first, second) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let heard = root_changes(&state);
    let open = |folder: &TempDir| {
        let (state, folder) = (Arc::clone(&state), folder.path().to_path_buf());
        std::thread::spawn(move || hold_workspace_root(&state, &folder))
    };

    let index = state.workspace_index.write().unwrap();
    let opening_first = open(&first);
    wait_until_recorded(&state);
    let opening_second = open(&second);
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        state.workspace_root.try_lock().is_ok(),
        "a reader of the open folder waits for the one being opened"
    );
    assert_eq!(
        state.config.lock().unwrap().workspace.root,
        Some(spelled(first.path())),
        "the second did not wait its turn"
    );
    drop(index);
    let first = opening_first.join().expect("the first").expect("open");
    let second = opening_second.join().expect("the second").expect("open");

    assert_eq!(
        heard.try_iter().collect::<Vec<_>>(),
        [Some(first), Some(second.clone())]
    );
    assert_eq!(open_root(&state), Some(second.clone()));
    assert_eq!(saved_root(&state), Some(second));
}

/// Opening the folder that is open already is how its section comes back into
/// the sidebar, so the window hears of it.
#[test]
fn opening_the_open_folder_again_says_so_and_keeps_it_watched() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    let opened = set_workspace_root_from_path(&state, ws.path()).expect("open");
    let heard = root_changes(&state);

    let again = set_workspace_root_from_path(&state, ws.path()).expect("open again");

    assert_eq!(again, opened);
    assert_eq!(heard.try_iter().collect::<Vec<_>>(), [Some(opened.clone())]);
    assert_eq!(open_root(&state), Some(opened.clone()));
    assert_eq!(saved_root(&state), Some(opened.clone()));
    let rx = workspace_reports(&state);
    let file = Path::new(&opened).join("after.md");
    std::fs::write(&file, "written after").unwrap();
    deliver_to_workspace(&state, &[file]);
    assert!(reports_through(&rx, |report| report.ends_with("after.md")).is_some());
}

/// What changes before the next watch runs is still heard by the one before.
#[test]
fn the_open_folder_opened_again_is_never_left_unwatched() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    set_workspace_root_from_path(&state, ws.path()).expect("open");

    hold_workspace_root(&state, ws.path()).expect("open again");

    assert!(is_watched(&state));
}

#[test]
fn a_folder_that_is_gone_leaves_the_open_one_as_it_was() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    let opened = set_workspace_root_from_path(&state, ws.path()).expect("open");
    let heard = root_changes(&state);

    assert!(set_workspace_root_from_path(&state, &ws.path().join("gone")).is_err());

    assert_eq!(heard.try_iter().next(), None, "nothing changed");
    assert_eq!(open_root(&state), Some(opened.clone()));
    assert_eq!(saved_root(&state), Some(opened));
    assert!(is_watched(&state));
}

#[test]
fn a_folder_the_settings_cannot_record_leaves_the_open_one_as_it_was() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (ws, other) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let opened = set_workspace_root_from_path(&state, ws.path()).expect("open");
    let heard = root_changes(&state);
    // A folder where config.toml goes, so the next write to it fails.
    let config = dir.path().join("config.toml");
    std::fs::remove_file(&config).unwrap();
    std::fs::create_dir_all(config.join("held")).unwrap();

    assert!(set_workspace_root_from_path(&state, other.path()).is_err());
    assert!(clear_workspace_root_inner(&state).is_err());

    assert_eq!(heard.try_iter().next(), None, "nothing changed");
    assert_eq!(open_root(&state), Some(opened));
    assert!(is_watched(&state));
}

/// A folder inside the notes folder is a folder like any other: it opens, its
/// files open, and the notes folder stays where it is.
#[test]
fn a_folder_inside_the_notes_folder_opens_as_any_other() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let notes = state.notes_root();
    let projects = notes.join("Projects");
    std::fs::create_dir(&projects).unwrap();
    std::fs::write(projects.join("Plan.md"), "plan").unwrap();
    let heard = root_changes(&state);

    let opened = set_workspace_root_from_path(&state, &projects).expect("open");

    assert_eq!(heard.try_iter().collect::<Vec<_>>(), [Some(opened.clone())]);
    assert_eq!(opened, spelled(&projects));
    assert_eq!(state.notes_root(), notes);
    let entries = list_workspace_dir_inner(&state, &opened)
        .expect("list")
        .entries;
    assert_eq!(entries.len(), 1);
    assert!(open_file_from_path(&state, &entries[0].path)
        .expect("its file opens")
        .doc
        .is_some());
}

#[test]
fn a_folder_is_open_before_its_watch_starts() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (first, second) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    set_workspace_root_from_path(&state, first.path()).expect("the folder before");

    let opened = hold_workspace_root(&state, second.path()).expect("open");

    assert_eq!(open_root(&state), Some(opened.clone()));
    assert_eq!(saved_root(&state), Some(opened));
    assert!(!is_watched(&state), "the folder before is still watched");

    rewatch_workspace(&state);
    assert!(is_watched(&state));
}

/// The folder goes between being opened and being watched, which every
/// platform's watcher refuses as Linux refuses a folder past its watch limit.
#[test]
fn a_folder_that_cannot_be_watched_still_opens() {
    let dir = TempDir::new().unwrap();
    let state = Arc::new(make_state(&dir));
    let ws = TempDir::new().unwrap();
    let folder = ws.path().join("project");
    std::fs::create_dir(&folder).unwrap();
    let expected = spelled(&folder);

    // The open waits here for the file-name index, before it starts the watch.
    let index = state.workspace_index.write().unwrap();
    let opening = {
        let (state, folder) = (Arc::clone(&state), folder.clone());
        std::thread::spawn(move || set_workspace_root_from_path(&state, &folder))
    };
    wait_until_recorded(&state);
    std::fs::remove_dir(&folder).unwrap();
    drop(index);

    assert_eq!(
        opening.join().expect("the open"),
        Ok(expected.clone()),
        "a refused watch failed the open"
    );
    assert_eq!(open_root(&state), Some(expected));
    assert!(!is_watched(&state));
}

/// inotify refuses a folder it may not read.
#[cfg(target_os = "linux")]
#[test]
fn a_folder_linux_refuses_to_watch_still_opens() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let ws = TempDir::new().unwrap();
    let folder = ws.path().join("project");
    std::fs::create_dir(&folder).unwrap();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o300)).unwrap();
    if std::fs::read_dir(&folder).is_ok() {
        // Running as root reads through the mode; there is nothing to assert.
        return;
    }

    let opened = set_workspace_root_from_path(&state, &folder);
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(opened, Ok(spelled(&folder)));
    assert_eq!(open_root(&state), Some(spelled(&folder)));
    assert!(!is_watched(&state));
}

/// On Linux a watch walks its whole folder before it is ready, and another
/// folder may be opened meanwhile.
#[test]
fn a_watch_ready_after_another_folder_opened_is_let_go() {
    let dir = TempDir::new().unwrap();
    let state = Arc::new(make_state(&dir));
    let (first, second) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    hold_workspace_root(&state, first.path()).expect("the first");

    // The watch reads where the notes folder is once it has read which folder
    // is open, and waits here.
    let notes = state.notes_root.write().unwrap();
    let watching = {
        let state = Arc::clone(&state);
        std::thread::spawn(move || rewatch_workspace(&state))
    };
    std::thread::sleep(Duration::from_millis(200));
    let (answer, answered) = mpsc::channel();
    {
        let (state, folder) = (Arc::clone(&state), second.path().to_path_buf());
        std::thread::spawn(move || {
            let _ = answer.send(hold_workspace_root(&state, &folder));
        });
    }
    let opened = answered
        .recv_timeout(DELIVERY_BOUND)
        .expect("the open waited for a watch")
        .expect("the second");
    drop(notes);
    watching.join().expect("the watch");

    // A watch that started late read the second folder and watches that one.
    let rx = workspace_reports(&state);
    let watcher = state.workspace_watcher.lock().unwrap();
    if let Some(watcher) = watcher.as_ref() {
        watcher.deliver_rescan().expect("the watcher is running");
        assert_eq!(
            rx.recv_timeout(DELIVERY_BOUND),
            Ok(format!("swept:{opened}")),
            "the folder that was closed is still the one watched"
        );
    }
}

#[test]
fn a_change_made_before_the_frontend_listens_is_said_again_once_it_does() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (first, second) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    set_workspace_root_from_path(&state, first.path()).expect("open");
    let opened = set_workspace_root_from_path(&state, second.path()).expect("open another");
    let heard = root_changes(&state);

    mark_frontend_ready(&state);

    assert_eq!(heard.try_iter().collect::<Vec<_>>(), [Some(opened)]);
}

/// macOS loads the page again when its web process ends. The page reads which
/// folder is open as it starts, and a folder said to have changed would open
/// the sidebar on it.
#[test]
fn a_page_that_loads_again_hears_no_change_made_before() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (given, later) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    set_workspace_root_from_path(&state, given.path()).expect("open");
    mark_frontend_ready(&state);
    set_workspace_root_from_path(&state, later.path()).expect("open another");
    let heard = root_changes(&state);

    mark_frontend_ready(&state);

    assert_eq!(heard.try_iter().next(), None);
}

/// The same, for what arrives between the two pages.
#[test]
fn what_is_opened_while_the_page_loads_again_waits_for_it() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let (given, later) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    set_workspace_root_from_path(&state, given.path()).expect("open");
    mark_frontend_ready(&state);

    page_gone(&state);
    let file = "/a.md".to_string();
    let passed = park_or_pass_opens(
        &state.pending_opens,
        &state.frontend_ready,
        vec![file.clone()],
    );
    assert_eq!(passed, None, "the file was sent to a page that is gone");
    let opened = set_workspace_root_from_path(&state, later.path()).expect("open another");
    let heard = root_changes(&state);

    assert_eq!(mark_frontend_ready(&state), [file]);
    assert_eq!(heard.try_iter().collect::<Vec<_>>(), [Some(opened)]);
}

#[test]
fn a_page_loading_again_hears_no_change_the_last_one_heard() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let given = TempDir::new().unwrap();
    mark_frontend_ready(&state);
    set_workspace_root_from_path(&state, given.path()).expect("open");
    let heard = root_changes(&state);

    page_gone(&state);
    mark_frontend_ready(&state);

    assert_eq!(heard.try_iter().next(), None);
}

/// The load of the first page: a folder opened before it listened is told.
#[test]
fn the_first_load_of_the_page_keeps_what_came_before_it() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let given = TempDir::new().unwrap();
    let opened = set_workspace_root_from_path(&state, given.path()).expect("open");
    let heard = root_changes(&state);

    page_gone(&state);
    mark_frontend_ready(&state);

    assert_eq!(heard.try_iter().collect::<Vec<_>>(), [Some(opened)]);
}

/// Nobody asked for a folder the last session left open, so the sidebar keeps
/// the shape it was left in.
#[test]
fn a_folder_restored_at_launch_is_not_said_to_have_changed() {
    let dir = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    let state = AppStateBuilder::new(dir.path())
        .workspace_root(Some(canonicalize_root(ws.path()).unwrap()))
        .build();
    let heard = root_changes(&state);

    assert!(open_launch_folder(&state, None));
    mark_frontend_ready(&state);

    assert_eq!(heard.try_iter().next(), None);
    assert_eq!(open_root(&state), Some(spelled(ws.path())));
}

#[test]
fn the_files_of_a_folder_restored_at_launch_are_found_by_name() {
    let dir = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join("plan.md"), "plan").unwrap();
    let state = AppStateBuilder::new(dir.path())
        .workspace_root(Some(canonicalize_root(ws.path()).unwrap()))
        .build();

    assert!(open_launch_folder(&state, None));

    let deadline = Instant::now() + DELIVERY_BOUND;
    while search_workspace_files_inner(&state, "plan").is_empty() {
        assert!(Instant::now() < deadline, "the folder was never read");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_launch_opens_the_folder_it_was_given_over_the_saved_one() {
    let dir = TempDir::new().unwrap();
    let (saved, given) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let state = AppStateBuilder::new(dir.path())
        .workspace_root(Some(canonicalize_root(saved.path()).unwrap()))
        .build();

    assert!(open_launch_folder(&state, Some(given.path().to_path_buf())));
    let heard = root_changes(&state);
    mark_frontend_ready(&state);

    let given = spelled(given.path());
    assert_eq!(open_root(&state), Some(given.clone()));
    assert_eq!(saved_root(&state), Some(given.clone()));
    assert_eq!(heard.try_iter().collect::<Vec<_>>(), [Some(given)]);
}

/// `jotra .` in the folder the last session left open asks to see it.
#[test]
fn a_launch_given_the_saved_folder_says_so() {
    let dir = TempDir::new().unwrap();
    let saved = TempDir::new().unwrap();
    let state = AppStateBuilder::new(dir.path())
        .workspace_root(Some(canonicalize_root(saved.path()).unwrap()))
        .build();
    let heard = root_changes(&state);

    assert!(open_launch_folder(&state, Some(saved.path().to_path_buf())));

    let saved = spelled(saved.path());
    assert_eq!(open_root(&state), Some(saved.clone()));
    assert_eq!(heard.try_iter().collect::<Vec<_>>(), [Some(saved)]);
}

#[test]
fn a_launch_given_a_folder_that_is_gone_keeps_the_saved_one() {
    let dir = TempDir::new().unwrap();
    let saved = TempDir::new().unwrap();
    let state = AppStateBuilder::new(dir.path())
        .workspace_root(Some(canonicalize_root(saved.path()).unwrap()))
        .build();

    assert!(open_launch_folder(&state, Some(saved.path().join("gone"))));
    assert_eq!(open_root(&state), Some(spelled(saved.path())));
}

/// While there is no config.toml the next launch asks its question again
/// (ADR-041 section 3), so the file waits for the answer.
#[test]
fn a_folder_given_to_a_first_launch_is_saved_with_its_answer() {
    let dir = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    let state = AppStateBuilder::new(dir.path()).first_launch().build();

    assert!(open_launch_folder(&state, Some(ws.path().to_path_buf())));

    let folder = spelled(ws.path());
    assert_eq!(open_root(&state), Some(folder.clone()));
    assert!(
        !dir.path().join("config.toml").exists(),
        "the next launch would not ask its question"
    );

    finish_first_run_inner(&state, FileExtension::Md, &[]).expect("the answer");
    let saved = state.config_store.read().expect("read config back");
    assert_eq!(saved.workspace.root, Some(folder));
    assert_eq!(saved.files.default_extension, FileExtension::Md);
}

#[test]
fn a_folder_closed_before_the_first_answer_is_not_saved_with_it() {
    let dir = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    let state = AppStateBuilder::new(dir.path()).first_launch().build();

    set_workspace_root_from_path(&state, ws.path()).expect("open");
    clear_workspace_root_inner(&state).expect("close");

    assert!(!dir.path().join("config.toml").exists());
    finish_first_run_inner(&state, FileExtension::Txt, &[]).expect("the answer");
    assert_eq!(saved_root(&state), None);
}

/// Another program can make the file while the question is up. The open folder
/// is a change that file has not seen.
#[test]
fn a_config_file_made_before_the_first_answer_takes_in_the_open_folder() {
    let dir = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    let state = AppStateBuilder::new(dir.path()).first_launch().build();
    let opened = set_workspace_root_from_path(&state, ws.path()).expect("open");
    let config = dir.path().join("config.toml");
    assert!(!config.exists());

    std::fs::write(&config, "[editor]\nfont_size = 20\n").unwrap();
    assert!(state.reload_config_from_disk());

    let saved = state.config_store.read().expect("read config back");
    assert_eq!(saved.workspace.root, Some(opened));
    assert_eq!(saved.editor.font_size, 20);
}

/// The answer is in config.toml before its first file is made, and the question
/// stays up when that file cannot be made.
#[test]
fn a_folder_opened_once_the_first_answer_is_saved_is_saved_at_once() {
    let dir = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    let state = AppStateBuilder::new(dir.path()).first_launch().build();
    let notes = state.notes_root();
    std::fs::remove_dir(&notes).unwrap();
    std::fs::write(&notes, "a file where the folder was").unwrap();
    finish_first_run_inner(&state, FileExtension::Txt, &[]).expect_err("no first file");

    let opened = set_workspace_root_from_path(&state, ws.path()).expect("open");

    assert_eq!(saved_root(&state), Some(opened));
}

/// The arguments of the process that replaces one launched with `given`. After
/// an update the restart and the Windows installer both read them from the
/// environment tauri manages.
fn arguments_after_an_update(given: &[OsString]) -> Vec<OsString> {
    let mut launched = tauri::Env::default();
    launched.args_os = vec![OsString::from("jotra-tauri")];
    launched.args_os.extend_from_slice(given);
    let app = mock_builder()
        .manage(restart_environment(launched))
        .build(mock_context(noop_assets()))
        .expect("mock app");
    app.env().args_os
}

#[test]
fn a_restart_after_an_update_keeps_the_folder_opened_since_the_launch() {
    let dir = TempDir::new().unwrap();
    let (given, since) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let next = AppStateBuilder::new(dir.path())
        .workspace_root(Some(canonicalize_root(since.path()).unwrap()))
        .build();

    let arguments = arguments_after_an_update(&[given.path().into()]);
    let folder = arg_folder_from_iter(arguments.into_iter().skip(1));

    assert!(open_launch_folder(&next, folder));
    assert_eq!(open_root(&next), Some(spelled(since.path())));
}

/// The updater reads the arguments from the second on, and stops the app when
/// there is no first.
#[test]
fn a_restart_after_an_update_is_given_the_program_alone() {
    let arguments = arguments_after_an_update(&[
        "--login".into(),
        "/home/me/Plan.md".into(),
        "jotra://new?name=Plan".into(),
    ]);

    assert_eq!(arguments, ["jotra-tauri"]);
}

/// What the launch does, read from its source: running it needs an app.
const LIB_RS: &str = include_str!("../src/lib.rs");

#[test]
fn a_launch_opens_its_own_folder_before_it_takes_the_requests_that_wait() {
    let (before, _) = LIB_RS
        .split_once("instance::start_open_request_watcher(")
        .expect("the requests are taken");

    assert!(
        before.contains("open_launch_arguments(&handle, "),
        "the folder of an earlier command opens over the one asked for last"
    );
}

#[test]
fn a_ready_report_goes_through_mark_frontend_ready() {
    let (_, handler) = LIB_RS
        .split_once("app.listen(\"frontend-ready\"")
        .expect("the app listens for it");
    let (_, first_call) = handler.split_once("startup::").expect("what it calls");

    assert!(first_call.starts_with("mark_frontend_ready(&state)"));
}

#[test]
fn a_main_page_that_starts_to_load_goes_through_page_gone() {
    let (_, handler) = LIB_RS
        .split_once(".on_page_load(|webview, payload| {")
        .expect("the app watches its pages load");
    let (condition, rest) = handler.split_once('{').expect("a condition");

    assert_eq!(
        condition.split_whitespace().collect::<Vec<_>>().join(" "),
        "if webview.label() == \"main\" && payload.event() == PageLoadEvent::Started"
    );
    assert!(rest.trim_start().starts_with("startup::page_gone("));
}

#[test]
fn the_app_is_built_on_the_environment_it_restarts_from() {
    let (before, _) = LIB_RS
        .split_once("builder.build(context)")
        .expect("the app is built");

    assert!(before.contains(".manage(startup::restart_environment(tauri::Env::default()))"));
}

#[test]
fn a_launch_with_no_folder_opens_none() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);

    assert!(!open_launch_folder(&state, None));
    assert_eq!(open_root(&state), None);
}

/// A watch on Linux walks the whole folder before it is ready, and neither the
/// sidebar nor the next pick waits for it. The tree was listed before anything
/// watched it, so it is told to read its folders again.
#[test]
fn a_pick_is_answered_before_its_watch_is_ready() {
    let dir = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    let app = mock_builder()
        .manage(make_state(&dir))
        .build(mock_context(noop_assets()))
        .expect("mock app");
    let state = app.state::<AppState>();
    let (sweep, swept) = mpsc::channel();
    app.listen_any("jotra://workspace-swept", move |event| {
        let _ = sweep.send(event.payload().to_string());
    });

    // The watch reads where the notes folder is before it starts, and waits
    // here.
    let notes = state.notes_root.write().unwrap();
    let (answer, answered) = mpsc::channel();
    let (handle, folder) = (app.handle().clone(), ws.path().to_path_buf());
    std::thread::spawn(move || {
        let opened = tauri::async_runtime::block_on(open_picked_folder(handle, folder));
        let _ = answer.send(opened);
    });
    let opened = answered
        .recv_timeout(DELIVERY_BOUND)
        .expect("the pick waited for the watch")
        .expect("open");
    assert_eq!(open_root(&state), Some(opened.clone()));
    assert!(!is_watched(&state));

    drop(notes);
    let swept = swept
        .recv_timeout(DELIVERY_BOUND)
        .expect("the tree was not told to read again");
    let swept: serde_json::Value = serde_json::from_str(&swept).expect("json");
    assert_eq!(swept["payload"]["root"], opened);
    assert!(is_watched(&state));
}

#[test]
fn the_close_command_closes_the_open_folder() {
    let dir = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    let app = mock_builder()
        .manage(make_state(&dir))
        .build(mock_context(noop_assets()))
        .expect("mock app");
    let state = app.state::<AppState>();
    set_workspace_root_from_path(&state, ws.path()).expect("open");

    tauri::async_runtime::block_on(clear_workspace_root(app.handle().clone())).expect("close");

    assert_eq!(open_root(&state), None);
    assert_eq!(saved_root(&state), None);
    assert!(!is_watched(&state));
}

#[test]
fn a_pick_that_cannot_open_says_why() {
    let dir = TempDir::new().unwrap();
    let app = mock_builder()
        .manage(make_state(&dir))
        .build(mock_context(noop_assets()))
        .expect("mock app");

    let refused = tauri::async_runtime::block_on(open_picked_folder(
        app.handle().clone(),
        dir.path().join("gone"),
    ));

    assert!(refused.is_err());
    assert_eq!(open_root(&app.state::<AppState>()), None);
}
