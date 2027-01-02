//! A launch whose folders and files are on a share that stopped answering,
//! driven through `AppState::initialize`: no window is up before it returns.
//!
//! One test in its own binary, because `initialize` reads `JOTRA_DATA_DIR` and
//! `JOTRA_NOTES_DIR` from the process environment and a second test in the same
//! binary would race it.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use jotra_core::buffer::document::BufferStatus;
use jotra_core::buffer::manager::BufferManager;
use jotra_core::notes::containment::lookup;
use jotra_storage::buffer_store::BufferStore;
use jotra_storage::database::connection::open_database;
use jotra_storage::database::migrations::run_migrations;
use jotra_tauri_lib::security::canonicalize_root;
use jotra_tauri_lib::state::{AppState, NotesRootFallback, NotesRootFallbackReason};
use tempfile::TempDir;

/// A launch that waits for the share never ends.
const IN_TIME: Duration = Duration::from_secs(30);

/// What a session left behind: every folder in the settings on the share, a tab
/// on the share and one on this machine, both with text no save wrote, a file of
/// the share in Recent, and a new note with no file yet.
struct LastSession {
    data: PathBuf,
    share: PathBuf,
    here: PathBuf,
    there: String,
}

fn folder(parent: &Path, name: &str) -> PathBuf {
    let folder = parent.join(name);
    std::fs::create_dir_all(&folder).expect("a folder");
    folder
}

impl LastSession {
    fn in_folder(root: &Path) -> Self {
        let (data, share) = (folder(root, "data"), folder(root, "share"));
        let config = format!(
            "[notes]\nroot = {:?}\n\n[workspace]\nroot = {:?}\n\n[inbox]\npath = {:?}\n",
            folder(&share, "Notes"),
            folder(&share, "Project"),
            folder(&share, "Inbox"),
        );
        std::fs::write(data.join("config.toml"), config).expect("the settings");
        let conn = open_database(&data.join("jotra.db")).expect("open db");
        run_migrations(&conn).expect("migrations");
        let store = BufferStore::new(conn, folder(&data, "buffers"));

        let (here, there) = (root.join("Here.md"), share.join("There.md"));
        for path in [&here, &there, &share.join("Old.md")] {
            std::fs::write(path, "as it was\n").expect("a file");
        }
        let tab_on = |path: &Path| {
            let doc = BufferManager::new()
                .open_external(path.to_string_lossy().into_owned())
                .expect("a row");
            store.open_from_path_unindexed(&doc).expect("the row");
            doc.id
        };
        let old = tab_on(&share.join("Old.md"));
        store.close(&old).expect("put away");
        let new = BufferManager::new().create_buffer(None).expect("a note");
        store.insert(&new).expect("the row");
        let there = [
            (tab_on(&here), "here"),
            (new.id, "new"),
            (tab_on(&there), "there"),
        ]
        .map(|(id, text)| {
            store
                .record_unsaved_text(&id, &format!("typed {text}\n"), chrono::Utc::now())
                .expect("kept");
            id
        })[2]
            .clone();
        Self {
            data,
            share,
            here,
            there,
        }
    }
}

fn journaled(state: &AppState) -> Vec<String> {
    let store = state.store.lock().expect("store");
    let journal = store.unsaved_text().expect("read the journal");
    journal.entries.into_iter().map(|e| e.buffer_id).collect()
}

#[test]
fn a_launch_goes_on_without_a_share_that_stopped_answering() {
    let dir = TempDir::new().expect("temp dir");
    let root = canonicalize_root(dir.path()).expect("canonical");
    let left = LastSession::in_folder(&root);
    std::env::remove_var("JOTRA_NOTES_DIR");
    std::env::set_var("JOTRA_DATA_DIR", &left.data);
    let launch = || AppState::initialize().map_err(|e| e.to_string());

    let stopped = lookup::stop_answering(&left.share);
    let (done, launched) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(launch());
    });
    let launched = launched.recv_timeout(IN_TIME);
    drop(stopped);
    let state = launched
        .expect("the launch waited for the share")
        .expect("the launch");

    let configured = left.share.join("Notes");
    assert!(state.notes_root().starts_with(&left.data));
    assert_eq!(
        state.notes_root_fallback(),
        Some(NotesRootFallback {
            from: configured.to_string_lossy().into_owned(),
            reason: NotesRootFallbackReason::Unusable,
        })
    );
    assert_eq!(*state.workspace_root.lock().expect("workspace"), None);
    assert_eq!(*state.inbox_root.lock().expect("inbox"), None);
    assert_eq!(
        journaled(&state),
        std::slice::from_ref(&left.there),
        "the text for the share waits for a launch it answers, and no other does"
    );
    let there = left.share.join("There.md");
    assert!(
        state
            .authorized_paths
            .is_blessed_source(&there.to_string_lossy()),
        "the tab on the share may write its file once the share is back"
    );
    let named = {
        let config = state.config.lock().expect("config");
        (config.workspace.root.clone(), config.inbox.path.clone())
    };
    assert!(named.0.is_some() && named.1.is_some(), "{named:?}");
    drop(state);

    let state = launch();
    std::env::remove_var("JOTRA_DATA_DIR");
    let state = state.expect("the launch after it");

    assert_eq!(state.notes_root(), configured);
    assert_eq!(
        *state.workspace_root.lock().expect("workspace"),
        Some(left.share.join("Project"))
    );
    assert_eq!(
        *state.inbox_root.lock().expect("inbox"),
        Some(left.share.join("Inbox"))
    );
    assert!(journaled(&state).is_empty());
    for path in [&left.here, &there] {
        assert_eq!(std::fs::read_to_string(path).expect("read"), "as it was\n");
    }
    let recovered = std::fs::read_dir(&left.share)
        .expect("list")
        .filter_map(|entry| std::fs::read_to_string(entry.ok()?.path()).ok())
        .filter(|text| text == "typed there\n")
        .count();
    assert_eq!(recovered, 1, "one launch wrote the text, beside the file");
    let open = state
        .store
        .lock()
        .expect("store")
        .list_by_status(BufferStatus::Active)
        .expect("rows");
    assert_eq!(open.len(), 3, "every tab is still there");
}
