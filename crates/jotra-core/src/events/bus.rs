use crate::watcher::change_event::ExternalChange;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, MutexGuard};

/// Domain events emitted by `jotra-core`.
///
/// All variants are `Serialize` / `Deserialize` so the Tauri adapter can
/// forward them to the frontend without re-encoding.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum JotraEvent {
    /// A buffer transitioned to [`crate::buffer::document::BufferStatus::Active`].
    ///
    /// Emitted by [`crate::buffer::manager::BufferManager`] for both
    /// scratch buffers and externally-opened files. The bridge in the
    /// host adapter translates this into a frontend-visible event.
    BufferOpened {
        /// Identifier of the buffer that became active.
        id: String,
        /// Human-readable title at the moment of opening.
        title: String,
    },
    /// The user's configuration changed. `keys` lists the dotted paths
    /// that changed, so listeners can respond selectively.
    ConfigChanged {
        /// Dotted config paths that changed (for example `editor.font_size`).
        keys: Vec<String>,
    },
    /// An open note's file was changed or removed by something other than
    /// Jotra.
    ///
    /// It carries what the file now holds rather than the file's text: the
    /// editor decides whether to take the change, and reads the bytes itself
    /// if it does. It must never route into a reload of the document
    /// registry, which recreates a loaded `jotra-preview://` iframe and
    /// hard-freezes the macOS webview (PR #127).
    BufferExternal {
        /// Identifier of the note that observed the change.
        buffer_id: String,
        /// The file the change was seen on.
        path: String,
        /// Nature of the external change.
        change: ExternalChange,
        /// Where the file went, for a move: the path it already had when it
        /// holds again what the tab read. For a removal, the path of the tab
        /// whose file it was moved onto.
        new_path: Option<String>,
        /// The digest of what the file holds now, in the form the editor
        /// compares its document against
        /// ([`crate::hash::comparison_digest_hex`]). Absent when there was
        /// nothing to read: the file is gone, or its bytes are not on this
        /// machine.
        disk_hash: Option<String>,
        /// What wrote the text the file holds now, when Jotra knows: a
        /// connected program's write keeps that text as the note's newest
        /// version under the program's name before the watcher reports it.
        /// `None` for every other change, and for a removal or a move.
        writer: Option<crate::notes::Writer>,
    },
    /// A file or directory inside the open workspace folder changed on
    /// disk. Listeners refresh the affected directory listing; the event
    /// carries no content.
    WorkspaceChanged {
        /// Absolute path of the changed entry.
        path: String,
        /// `true` when the entry no longer exists on disk.
        removed: bool,
    },
    /// More changed in the open workspace folder in one window than was worth
    /// listing ([`crate::watcher::budget::EmissionBudget`]). The tree reloads
    /// the folders it has loaded; the file-name index patches `paths`, or
    /// walks again when there were more than a sweep carries.
    WorkspaceSwept {
        /// Absolute path of the workspace folder.
        root: String,
        /// Absolute paths of the changes the sweep stands for, or `None` past
        /// [`crate::watcher::budget::MAX_SWEPT_PATHS`].
        paths: Option<Vec<String>>,
    },
    /// The folder opened as the workspace was replaced, opened again or closed,
    /// whoever asked for it.
    ///
    /// Raised under the lock that holds the folder, so the last one heard names
    /// the folder that is open. A subscriber that took that lock would wait on
    /// its own thread for good.
    WorkspaceRootChanged {
        /// Absolute path of the folder now open, or `None` when none is.
        root: Option<String>,
    },
    /// A file inside the notes folder was created, changed or removed on
    /// disk by something other than Jotra. Listeners refresh the notes tree
    /// and the index patches the one path; the event carries no content.
    ///
    /// A folder that came or went is named the same way and stands for the
    /// files in it, which nothing else names. The index walks the notes folder
    /// for one with files in it, and [`Self::NotesIndexed`] follows when that
    /// changed rows.
    ///
    /// It must never route into a reload of the document registry. Recreating
    /// a loaded `jotra-preview://` iframe hard-freezes the macOS webview
    /// (PR #127), and a blanket reload does exactly that.
    NotesChanged {
        /// Absolute path of the changed file or folder, as the platform named
        /// it: a name that was renamed or deleted can be in another case or
        /// Unicode form than the disk had it in.
        path: String,
        /// `true` when nothing is at the path any more.
        removed: bool,
    },
    /// More changed in the notes folder in one window than was worth listing.
    /// Nothing is named; everything holding a copy of what the folder contains
    /// re-checks instead. The index walks the folder and the editor asks after
    /// each open file.
    ///
    /// A distinct event rather than a [`Self::NotesChanged`] carrying the root
    /// path. The root served while the only listener sat beside the sender in
    /// Rust; a listener across the IPC boundary would have to fetch the notes
    /// root and normalise it the same way to recognise one, which is several
    /// chances to drift for a distinction a type can make once.
    ///
    /// Like [`Self::NotesChanged`], it must never route into a reload of the
    /// document registry (PR #127).
    NotesSwept {
        /// Absolute path of the notes folder that changed faster than it could
        /// be listed.
        root: String,
    },
    /// Jotra wrote rows of the notes index itself, after a write of its own:
    /// a save's deferred reindex, a file it created, renamed, deleted,
    /// restored or copied, a walk of the folder, or the folder moving.
    ///
    /// The notes watcher drops Jotra's own writes, so none of these ever
    /// raises [`Self::NotesChanged`]; this is how everything holding a read
    /// of the index hears that the rows moved. It is emitted after the index
    /// call returns, so a reader asking again reads the new rows. One
    /// operation is one event, however many files it touched.
    ///
    /// Like [`Self::NotesChanged`], it must never route into a reload of the
    /// document registry (PR #127).
    NotesIndexed {
        /// The files whose rows changed, each once, spelled the way the index
        /// keys them. A walk or a folder move names the notes folder itself,
        /// standing for every file under it.
        paths: Vec<String>,
        /// Only the text of these files changed, in files that were there
        /// before: the reindex of a save.
        is_save: bool,
    },
    /// A qualifying new file appeared inside the watched inbox folder
    /// (ADR-018). The frontend opens it through the normal open path.
    InboxFileArrived {
        /// Absolute path of the file that arrived.
        path: String,
    },
    /// The global toggle hotkey was pressed.
    HotkeyToggle,
    /// A native menu item was activated. Originates in the host shell;
    /// routed through the bus so the frontend has a single path to
    /// observe menu activations.
    MenuAction {
        /// Stable identifier of the menu item, matching the
        /// `command.id` registered in the frontend command palette.
        action: String,
    },
    /// The list of programs waiting to be approved, `mcp-pending.json` in
    /// Jotra's data folder, changed on disk. A `jotra mcp` process writes it the
    /// moment a program nobody has decided on first calls. Carries nothing:
    /// the host reads the file whole when it answers.
    McpPendingChanged,
    /// A program called while Connected programs was off: a `jotra mcp`
    /// process wrote `mcp-off-call.json` in Jotra's data folder. Carries
    /// nothing: the host reads the record when it answers.
    McpCalledWhileOff,
    /// The application is shutting down and the frontend may still be holding
    /// text inside the autosave debounce window. Listeners write everything
    /// pending and confirm; the shutdown path waits for that confirmation, but
    /// only as far as [`crate::recovery::quit_flush_limit`].
    FlushBeforeQuit,
    /// A plugin-defined event payload.
    PluginEvent {
        /// Identifier of the plugin that emitted the event.
        plugin_id: String,
        /// Opaque payload; interpretation is plugin-specific.
        data: serde_json::Value,
    },
}

type Subscriber = Arc<dyn Fn(&JotraEvent) + Send + Sync>;

/// Fan-out event bus for [`JotraEvent`] payloads.
///
/// Subscribers are invoked synchronously in the order they subscribed.
/// The bus is internally synchronized and may be shared across threads.
pub struct EventBus {
    subscribers: Arc<Mutex<Vec<Subscriber>>>,
    last_root_change: Mutex<Option<JotraEvent>>,
}

impl EventBus {
    /// Creates an empty bus with no subscribers.
    pub fn new() -> Self {
        Self {
            subscribers: Arc::new(Mutex::new(Vec::new())),
            last_root_change: Mutex::new(None),
        }
    }

    /// Registers a handler to be invoked for every subsequent event.
    pub fn subscribe<F>(&self, handler: F)
    where
        F: Fn(&JotraEvent) + Send + Sync + 'static,
    {
        self.subscribers
            .lock()
            .unwrap_or_else(|poisoned| {
                tracing::error!(
                    location = "events::bus::subscribe",
                    "recovered poisoned mutex"
                );
                poisoned.into_inner()
            })
            .push(Arc::new(handler));
    }

    /// Delivers `event` to every current subscriber.
    ///
    /// Subscribers added after this call returns will not receive the
    /// event. Poisoned locks are recovered transparently so a panicking
    /// subscriber cannot take the bus down with it.
    pub fn emit(&self, event: JotraEvent) {
        if matches!(event, JotraEvent::WorkspaceRootChanged { .. }) {
            *self.root_change("events::bus::emit") = Some(event.clone());
        }
        let subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| {
                tracing::error!(location = "events::bus::emit", "recovered poisoned mutex");
                poisoned.into_inner()
            })
            .clone();
        for subscriber in subscribers {
            subscriber(&event);
        }
    }

    /// The last [`JotraEvent::WorkspaceRootChanged`] delivered, for a listener
    /// that came after it. `None` while the folder open at launch still stands.
    pub fn last_root_change(&self) -> Option<JotraEvent> {
        self.root_change("events::bus::last_root_change").clone()
    }

    /// Drops what [`Self::last_root_change`] answers, for a listener that will
    /// read the open folder itself.
    pub fn forget_root_change(&self) {
        *self.root_change("events::bus::forget_root_change") = None;
    }

    fn root_change(&self, location: &'static str) -> MutexGuard<'_, Option<JotraEvent>> {
        self.last_root_change.lock().unwrap_or_else(|poisoned| {
            tracing::error!(location, "recovered poisoned mutex");
            poisoned.into_inner()
        })
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root_change(root: Option<&str>) -> JotraEvent {
        JotraEvent::WorkspaceRootChanged {
            root: root.map(str::to_string),
        }
    }

    /// The folder a root change names, or `None` for no event and any other.
    fn named(event: Option<JotraEvent>) -> Option<Option<String>> {
        match event {
            Some(JotraEvent::WorkspaceRootChanged { root }) => Some(root),
            _ => None,
        }
    }

    #[test]
    fn a_listener_that_came_late_reads_the_last_root_change() {
        let bus = EventBus::new();
        assert_eq!(named(bus.last_root_change()), None);

        bus.emit(root_change(Some("/a")));
        bus.emit(root_change(Some("/b")));
        bus.emit(JotraEvent::HotkeyToggle);

        assert_eq!(
            named(bus.last_root_change()),
            Some(Some("/b".to_string())),
            "another event took its place"
        );
        bus.emit(root_change(None));
        assert_eq!(named(bus.last_root_change()), Some(None));
    }

    #[test]
    fn a_forgotten_root_change_is_not_read_back() {
        let bus = EventBus::new();
        bus.emit(root_change(Some("/a")));
        bus.forget_root_change();
        assert_eq!(named(bus.last_root_change()), None);

        bus.emit(root_change(Some("/b")));
        assert!(bus.last_root_change().is_some());
    }

    #[test]
    fn a_root_change_can_be_read_back_while_it_is_delivered() {
        let bus = Arc::new(EventBus::new());
        let read = Arc::new(Mutex::new(Vec::new()));
        let (inner, log) = (Arc::downgrade(&bus), Arc::clone(&read));
        bus.subscribe(move |_| {
            let bus = inner.upgrade().expect("the bus");
            log.lock().unwrap().push(named(bus.last_root_change()));
        });

        bus.emit(root_change(Some("/a")));

        assert_eq!(*read.lock().unwrap(), [Some(Some("/a".to_string()))]);
    }
}
