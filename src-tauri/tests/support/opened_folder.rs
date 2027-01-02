//! The folder opened in the sidebar, with no platform watch on it: what is
//! heard of it is what the commands say.

#![allow(dead_code)]

use std::path::Path;
use std::sync::{Arc, Mutex};

use jotra_core::events::bus::JotraEvent;
use jotra_tauri_lib::security::canonicalize_root;
use jotra_tauri_lib::state::AppState;

pub struct OpenedFolder {
    told: Arc<Mutex<Vec<(String, bool)>>>,
}

impl OpenedFolder {
    /// Opens `folder` on `state` and listens from here on.
    pub fn listening(state: &AppState, folder: &Path) -> Self {
        let root = canonicalize_root(folder).expect("canonical");
        *state.workspace_root.lock().expect("the open folder") = Some(root);
        let told = Arc::new(Mutex::new(Vec::new()));
        let heard = Arc::clone(&told);
        state.event_bus.subscribe(move |event| {
            if let JotraEvent::WorkspaceChanged { path, removed } = event {
                let name = Path::new(path).file_name().expect("a file name");
                heard
                    .lock()
                    .expect("what was heard")
                    .push((name.to_string_lossy().into_owned(), *removed));
            }
        });
        Self { told }
    }

    /// Every `workspace:changed` since the last ask, as the file's name and
    /// whether it went.
    pub fn take_news(&self) -> Vec<(String, bool)> {
        std::mem::take(&mut *self.told.lock().expect("what was heard"))
    }
}
