//! Everything the application hangs on its event bus.
//!
//! [`EventBus::emit`] runs every subscriber on the emitting thread before it
//! returns, and some emitters hold the buffer store's lock while they emit: a
//! reopen of a tab whose file changed announces the change from under it. A
//! subscriber that took the store would wait on its own thread for good, with
//! every later save behind it. So no subscriber takes the store or reaches
//! anything that does; what an event needs done to the store is done by the
//! code that emits it, under the lock it holds (ADR-043 §1). The same goes for
//! the open folder and its watch, whose locks are held while its change is
//! announced.
//!
//! The application subscribes here and nowhere else, so a test can hang the
//! same subscribers on a state it built, hold the store and emit every event
//! (`src-tauri/tests/event_bus_store_lock_tests.rs`).

use std::path::Path;

use jotra_core::events::bus::{EventBus, JotraEvent};
use jotra_storage::notes_index::NotesIndexStore;
use jotra_storage::paths::file_name_only;
use tauri::{AppHandle, Manager};
use tracing::{info, warn};

use crate::events::{bus_bridge, emit_event, JotraFrontendEvent};
use crate::state::AppState;
use crate::watcher::folders::entries_of;

/// What the subscribers reach the running application through.
///
/// The application is the [`AppHandle`]; a test supplies a state of its own.
/// No method may take the buffer store's lock, the open folder's or its
/// watch's, for the reason the module gives.
pub trait BusHost: Clone + Send + Sync + 'static {
    /// The state every subscriber acts on.
    fn app_state(&self) -> &AppState;
    /// Hands an event to the frontend.
    fn to_frontend(&self, event: JotraFrontendEvent);
    /// Redraws the menu bar after the configuration was read again.
    fn redraw_menu_bar(&self);
    /// Tells the frontend the programs waiting for approval changed.
    fn announce_waiting_clients(&self);
    /// Brings the OS login item in line with a config read again.
    fn reconcile_login_item(&self);
}

impl BusHost for AppHandle {
    fn app_state(&self) -> &AppState {
        self.state::<AppState>().inner()
    }

    fn to_frontend(&self, event: JotraFrontendEvent) {
        let _ = emit_event(self, event);
    }

    fn redraw_menu_bar(&self) {
        crate::app_menu::sync(self);
    }

    fn announce_waiting_clients(&self) {
        crate::commands::activity::announce_waiting(self);
    }

    fn reconcile_login_item(&self) {
        crate::commands::login_item::spawn_reconcile(self);
    }
}

/// Subscribes everything the application listens for on its bus, in the
/// order it has to hear it.
pub fn attach_bus_subscribers<H: BusHost>(host: &H) {
    let bus: &EventBus = &host.app_state().event_bus;

    // An edit to config.toml from outside Jotra is read back into the copy
    // every command answers from. Subscribed ahead of the bridge, so by the
    // time the frontend hears the file changed and asks for the config, the
    // answer is the file's.
    {
        let host = host.clone();
        bus.subscribe(move |event| {
            if let JotraEvent::ConfigChanged { .. } = event {
                if host.app_state().reload_config_from_disk() {
                    host.redraw_menu_bar();
                    host.reconcile_login_item();
                }
            }
        });
    }

    {
        let host = host.clone();
        bus_bridge::attach_bridge_behind_notes_index(
            bus,
            host.app_state().notes_index.clone(),
            move |frontend_event| host.to_frontend(frontend_event),
        );
        info!("event bus bridge attached");
    }

    {
        let host = host.clone();
        bus.subscribe(move |event| {
            if let JotraEvent::McpPendingChanged = event {
                host.announce_waiting_clients();
            }
        });
    }

    {
        let host = host.clone();
        bus.subscribe(move |event| {
            if let JotraEvent::McpCalledWhileOff = event {
                if let Some(offer) =
                    crate::commands::mcp_connect::off_call_event(&host.app_state().jotra_dir)
                {
                    host.to_frontend(offer);
                }
            }
        });
    }

    // Maintain the workspace file-name index from watcher events (ADR-026). A
    // separate subscriber from the frontend bridge, so both observe every
    // WorkspaceChanged.
    {
        let index = host.app_state().workspace_index.clone();
        bus.subscribe(move |event| match event {
            JotraEvent::WorkspaceChanged { path, removed } => {
                crate::workspace_index::on_workspace_changed(&index, path, *removed);
            }
            JotraEvent::WorkspaceSwept { paths, .. } => {
                crate::workspace_index::on_workspace_swept(&index, paths.as_deref());
            }
            _ => {}
        });
    }

    // Keep the notes index honest when more changed than the watcher listed
    // (ADR-028 section 7). A file another program wrote is patched in ahead of
    // the bridge instead (`bus_bridge::attach_bridge_behind_notes_index`).
    {
        let state = host.app_state();
        let index = state.notes_index.clone();
        let cancel = state.notes_index_cancel.clone();
        let reconcile_gate = state.notes_reconcile.clone();
        let host = host.clone();
        bus.subscribe(move |event| {
            // More changed in one window than was worth listing, or a folder
            // came or went and nothing named the files in it, so the index
            // walks the notes folder instead of patching a path.
            let is_walk_due = match event {
                JotraEvent::NotesSwept { .. } => true,
                JotraEvent::NotesChanged { path, .. } => stands_for_files(&index, Path::new(path)),
                _ => false,
            };
            if !is_walk_due {
                return;
            }
            // The root is read live rather than captured: moving the notes
            // folder restarts the watcher, and the walk has to follow.
            let root_host = host.clone();
            crate::spawn_notes_reconcile(
                index.clone(),
                cancel.clone(),
                reconcile_gate.clone(),
                move || root_host.app_state().notes_root(),
                host.app_state().event_bus.clone(),
            );
        });
    }

    // A rename the note's own first line asks for is only safe while nothing
    // outside Jotra has looked at the note. The bus is where that is seen:
    // every write Jotra made has already been dropped by the watcher's ignore
    // set before an event reaches here.
    {
        let watch = host.app_state().retitle_watch.clone();
        bus.subscribe(move |event| {
            if let JotraEvent::NotesChanged { path, .. } = event {
                watch.changed_outside(Path::new(path));
            }
        });
    }
}

/// Whether a change at `path` is one to the files below it: there are entries
/// there now, or the index holds files that were.
///
/// A folder that came or went is named by its own path alone. Both halves are
/// asked because one swapped for another has files on either side. A folder
/// closed to Jotra is not known to have lost any, and is named again when it
/// opens.
fn stands_for_files(index: &NotesIndexStore, path: &Path) -> bool {
    let is_folder = std::fs::symlink_metadata(path).is_ok_and(|found| found.is_dir());
    let holds_entries = match is_folder.then(|| entries_of(path)) {
        Some(Ok(mut entries)) => entries.next().is_some(),
        Some(Err(_)) => return false,
        None => false,
    };
    holds_entries
        || index.holds_files_in(path).unwrap_or_else(|error| {
            warn!(
                path = %file_name_only(&path.to_string_lossy()),
                %error,
                "the files below a changed path could not be looked up"
            );
            // The walk puts right whatever they were.
            true
        })
}
