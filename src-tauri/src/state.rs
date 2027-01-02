use jotra_core::buffer::document::BufferDocument;
use jotra_core::config::{ConfigDiagnostic, JotraConfig, LenientConfig};
use jotra_core::data_folder::{DataFolder, DataFolderError, DataFolderSources};
use jotra_core::events::bus::EventBus;
use jotra_core::notes::containment::lookup::{self, SharedHold};
use jotra_core::notes::identity::{identity_to_keep, observe_file, FileIdentity, SourceState};
use jotra_core::notes::DataFolderGuard;
use jotra_core::preview::ContentRendererRegistry;
use jotra_core::recovery::{
    last_seen_before, DatabaseContents, RecoveredBuffer, ReplacedDatabase, UnmadeFile, UnsavedText,
};
use jotra_core::serial::KeyedQueue;
use jotra_core::startup::FolderAsks;
use jotra_core::text_encoding::{KnownEncoding, TextEncoding};
use jotra_core::update::UpdatePhase;
use jotra_core::user_variables::{read_user_variable, UserVariable};
use jotra_core::watcher::pending::RemovalHolds;
use jotra_core::watcher::reconcile::ReconcileGate;
use jotra_plugin::transform::builtins::register_builtins;
use jotra_plugin::transform::TransformRegistry;
use jotra_storage::buffer_store::{BufferStore, RecoveredLanding, RecoveredText, RecoveredWrite};
use jotra_storage::chat_store::ChatStore;
use jotra_storage::command_usage::CommandUsageStore;
use jotra_storage::config_store::ConfigStore;
use jotra_storage::consistency::ConsistencyChecker;
use jotra_storage::database::connection::open_database;
use jotra_storage::database::damaged::{is_damaged, open_or_replace, set_aside};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};
use tracing::{info, warn};

use jotra_storage::errors::{StorageError, StorageResult};
use jotra_storage::layout_state::LayoutStateStore;
use jotra_storage::note_history::NoteHistoryStore;
use jotra_storage::notes_index::{self, NoteToIndex, NotesIndexStore};
use jotra_storage::pane_layout::PaneLayoutStore;
use jotra_storage::paths::file_name_only;
use jotra_storage::tab_rows::TabRowStore;
use jotra_storage::write_lock::WriteLock;

use crate::fts_scheduler::FtsScheduler;
use crate::poison::recover_poison;
use crate::preview::handler::RenderCache;
use crate::quit::QuitState;
use crate::security::{canonicalize_root, AuthorizedPaths};
use crate::watcher::handler::{IgnoreSet, InboxWatcher, WatcherHandle};
use crate::watcher::moves::FileTracking;
use crate::watcher::open_files::{NoOpenNotes, OpenFileRegistry, OpenFileWatcher, OpenNotes};

/// How long the launch waits, in all, for the folders and files outside its
/// data folder. No window is up yet, so one on a share that stopped answering
/// counts as not there.
const LAUNCH_ANSWER_LIMIT: Duration = Duration::from_secs(2);

/// How long what comes after one of those still gets, so a single silent share
/// does not cost the launch everything behind it.
const LAST_ANSWER_LIMIT: Duration = Duration::from_millis(500);

/// How long the launch waits for the default notes folder, whatever it waited
/// before. Nothing is left to fall back to, so Jotra does not start without it,
/// and a drive that has to wake up first gets the time for it.
const DEFAULT_FOLDER_LIMIT: Duration = Duration::from_secs(10);

/// When the launch stops waiting for its next question, with `deadline` the end
/// of [`LAUNCH_ANSWER_LIMIT`].
fn answer_by(deadline: Instant) -> Instant {
    deadline.max(Instant::now() + LAST_ANSWER_LIMIT)
}

/// How long a look at which tab a file is open in waits for the tabs on other
/// files to say where theirs are.
const OPEN_TABS_LIMIT: Duration = Duration::from_millis(500);

/// What Jotra last saw on disk for one note.
///
/// The record is the policy's ([`jotra_core::notes::guard`]); the map below is
/// where this process keeps one per open tab.
pub use jotra_core::notes::guard::DiskState;

/// Reads `path`'s metadata to complete a record around an already computed
/// digest, falling back to `size` when the metadata is gone.
fn disk_state_of(path: &Path, hash: jotra_core::hash::Sha256Digest, size: u64) -> DiskState {
    let metadata = lookup::metadata(path).ok();
    DiskState {
        hash,
        size: metadata.as_ref().map(|m| m.len()).unwrap_or(size),
        mtime: metadata.as_ref().and_then(|m| m.modified().ok()),
    }
}

/// What Jotra knows about the file behind one note, beyond its bytes.
///
/// The bytes are [`DiskState`]'s half; this is the file itself — what the
/// filesystem calls it, and whether it is still there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceRecord {
    /// What the filesystem calls the file, when it could be read. `None` for a
    /// file that is not there, and for a volume that has no id to give and no
    /// bytes that may be read (an undownloaded file).
    pub identity: Option<FileIdentity>,
    /// Whether the file is where the note says it is.
    pub state: SourceState,
}

/// Why startup could not keep the notes folder it was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NotesRootFallbackReason {
    /// The folder could not be created: it names a file, a volume that is not
    /// mounted, a path the OS denies, or one written relative to a working
    /// directory a launched app does not have.
    Unusable,
    /// The folder is Jotra's own data folder, holds it, or sits inside it, so
    /// the notes and the database would share a folder
    /// ([`jotra_core::notes::refuse_notes_root`]).
    HoldsJotraData,
}

/// Where a folder's text is searched from. Each place keeps its own content
/// search, so a query typed in one never stops the other's walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchLane {
    /// Search Everywhere.
    Palette,
    /// The sidebar's search field.
    Sidebar,
}

/// One content-search generation counter per [`SearchLane`] (ADR-026).
#[derive(Debug, Default)]
pub struct SearchGenerations {
    palette: Arc<AtomicU64>,
    sidebar: Arc<AtomicU64>,
}

impl SearchGenerations {
    /// The counter a search from `lane` bumps and is cancelled by.
    pub fn counter(&self, lane: SearchLane) -> Arc<AtomicU64> {
        match lane {
            SearchLane::Palette => self.palette.clone(),
            SearchLane::Sidebar => self.sidebar.clone(),
        }
    }
}

/// The notes folder startup was asked for and did not keep.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NotesRootFallback {
    /// The folder as it was configured, in its own spelling.
    pub from: String,
    /// Why the notes are somewhere else.
    pub reason: NotesRootFallbackReason,
}

pub struct AppState {
    pub store: Mutex<BufferStore>,
    pub config_store: ConfigStore,
    pub config: Mutex<JotraConfig>,
    /// The values in config.toml the last read could not use
    /// ([`JotraConfig::parse_lenient`], ADR-048). While any are held, nothing
    /// writes config.toml ([`crate::commands::config::persist_config`]): the
    /// running copy carries something else in place of each, a default after a
    /// launch and the last good value after a reload, and writing it would put
    /// that over the person's file. Cleared by a read of the file in full.
    pub config_diagnostics: Mutex<Vec<ConfigDiagnostic>>,
    /// How often each palette command ran, which ranks the palette (ADR-048).
    /// Holds its own connection, so a command run never waits on a save.
    pub command_usage: CommandUsageStore,
    /// How the editor panes were left, beside the tabs whose ids it names
    /// (ADR-056). Holds its own connection, so a change of tab never waits on
    /// a save.
    pub pane_layout: PaneLayoutStore,
    pub jotra_dir: PathBuf,
    pub buffers_dir: PathBuf,
    /// Canonical root of the notes folder. Always exists; created at startup.
    ///
    /// Replaced in place when the user moves the folder or picks another one
    /// in Settings; nothing else changes it while Jotra runs. Read it through
    /// [`AppState::notes_root`] rather than holding the guard: every write
    /// gate and every note command asks for it, and a held read guard would
    /// block the move for as long as the caller lives.
    pub notes_root: RwLock<PathBuf>,
    /// Whether this launch found no config file
    /// ([`jotra_core::startup::is_first_run`]). Read once at startup and never
    /// written: a launch is a first one or it is not, and the config file it
    /// goes on to write must not change the answer mid-session.
    pub first_run: bool,
    /// Whether the first launch's question has already been answered and acted
    /// on this session.
    ///
    /// [`AppState::first_run`] is read once at startup and never written, so it
    /// cannot say that the work is done. This can: it is set after a run that
    /// wrote the config and opened the file, which makes a second
    /// `finish_first_run` a no-op rather than a second mint. A run that failed
    /// leaves it clear, so the screen that is still up can be answered again.
    pub first_run_finished: AtomicBool,
    /// The plan (apps that are on, saved chords) the macOS menu bar was last
    /// drawn with, `None` before the first draw ([`crate::app_menu::sync`]).
    pub menu_plan: Mutex<Option<crate::menu::MenuPlan>>,
    /// What has happened to each note Jotra minted and has not yet retitled
    /// from its first line.
    pub retitle_watch: Arc<crate::first_run::RetitleWatch>,
    /// The configured notes folder startup could not use, when it fell back to
    /// the default one. `None` on every ordinary launch. The Settings surface
    /// reads this to tell the user which folder was turned down, why, and
    /// where the notes went instead.
    ///
    /// Behind a lock beside [`AppState::notes_root`] and cleared by
    /// [`AppState::set_notes_root`], because it describes the folder the
    /// settings name: once the user has moved the folder or picked another one,
    /// the settings name that folder and there is nothing left to say. Read it
    /// through [`AppState::notes_root_fallback`].
    pub notes_root_fallback: RwLock<Option<NotesRootFallback>>,
    pub watcher_ignore: IgnoreSet,
    pub watcher: Mutex<Option<WatcherHandle>>,
    /// The recursive watcher over the notes folder. Held here so it lives as
    /// long as the application; dropping it stops the watch.
    pub notes_watcher: Mutex<Option<WatcherHandle>>,
    /// The watcher over the folders holding files opened from outside the
    /// notes tree. Held here for the same reason, and reached through
    /// [`AppState::follow_note_file`] and [`AppState::stop_following_note`].
    pub open_file_watcher: Mutex<Option<OpenFileWatcher>>,
    /// How a watcher decides what a file leaving its path means, and where it
    /// records the answer. Set once at startup, and read by every watcher
    /// started after that — the notes watcher is restarted whenever the notes
    /// folder moves, and one started without this would classify every delete
    /// as a delete.
    pub file_tracking: Mutex<Option<FileTracking>>,
    /// The removals the watchers are holding, which is the one place a thread
    /// that is not a watcher can read them.
    ///
    /// A save waits here before it writes: inside a hold nobody knows yet
    /// whether the note still has a file, and a write in that window recreates
    /// a deleted file or leaves a renamed one behind
    /// ([`jotra_core::watcher::pending::RemovalHolds`], ADR-033 §14).
    pub removal_holds: Arc<RemovalHolds>,
    pub pending_opens: Mutex<Vec<String>>,
    /// The line to show for a parked open, keyed by the path as
    /// `pending_opens` holds it, for a `jotra` request that named one.
    pub pending_lines: Mutex<std::collections::BTreeMap<String, u32>>,
    /// The `jotra --wait` commands owed an answer when their tabs close
    /// ([`crate::instance::tabs_closed`]).
    pub cli_waits: Mutex<jotra_core::instance::WaitSet>,
    pub frontend_ready: AtomicBool,
    /// Claimed by whichever caller brings the main window up at startup.
    ///
    /// The frontend signals its first paint and a timer stands behind it, so
    /// both reach the window on a slow launch. The first to swap this owns the
    /// show; the second only shows again if the window disagrees that it is up
    /// ([`crate::window_state::decide_reveal`]).
    pub window_revealed: AtomicBool,
    /// Set when the user puts the window away, so the startup timer cannot
    /// pull back a window that was dismissed while it was still counting.
    pub window_dismissed: AtomicBool,
    pub transforms: RwLock<TransformRegistry>,
    pub event_bus: Arc<EventBus>,
    pub update_phase: Mutex<UpdatePhase>,
    pub authorized_paths: AuthorizedPaths,
    pub preview_registry: Arc<RwLock<ContentRendererRegistry>>,
    pub preview_render_cache: Arc<RenderCache>,
    /// Per-buffer preview layout persistence. Holds its own SQLite
    /// connection (WAL permits concurrent connections to the same file).
    pub layout_state: LayoutStateStore,
    /// A tab row's encoding and scripts opt-in, on a connection of its own, so
    /// a watcher thread reporting a change never waits on the store's lock.
    pub tab_rows: TabRowStore,
    /// The path-keyed index over the notes folder (ADR-028 section 7). Holds
    /// its own connection so the startup reconcile never queues behind a save
    /// and a keystroke never queues behind the reconcile.
    pub notes_index: Arc<NotesIndexStore>,
    /// The texts every note used to hold (spec H1). Its own database file and
    /// its own folder under the data directory, written by this process and
    /// no other.
    pub note_history: Arc<NoteHistoryStore>,
    /// Set when the reconcile thread should stop, which is shutdown. The
    /// thread polls it per entry, so a quit during a large walk does not wait
    /// for the walk.
    pub notes_index_cancel: Arc<AtomicBool>,
    /// Keeps one reconcile walk running at a time over the notes folder, and
    /// remembers a sweep that arrived while one was running so it gets a walk
    /// of its own afterwards. The watcher raises a sweep whenever more changed
    /// in one window than is worth listing, and a sync catch-up raises it
    /// again while the last walk is still reading; a change behind the walk's
    /// back is the one it cannot cover.
    pub notes_reconcile: Arc<ReconcileGate>,
    /// How far the shutdown path has got, and whether the frontend has
    /// answered [`jotra_core::events::bus::JotraEvent::FlushBeforeQuit`] by
    /// writing everything it was holding inside the autosave debounce window.
    /// The shutdown path waits on that answer, but only as far as
    /// [`jotra_core::recovery::quit_flush_limit`].
    pub quit: Arc<QuitState>,
    /// Notes whose text this launch took from the unsaved-text journal
    /// (ADR-044). Consumed by the `get_recovered_buffers` command and cleared.
    pub recovered_buffers: Mutex<Vec<RecoveredBuffer>>,
    /// The databases this launch found damaged and started anew
    /// ([`jotra_storage::database::damaged`]). Consumed by the
    /// `get_replaced_databases` command.
    pub replaced_databases: Mutex<Vec<ReplacedDatabase>>,
    /// `true` when the previous session ended without a clean marker. For
    /// diagnostics and test assertions: the journal is read on every launch,
    /// so nothing is restored on this flag's account.
    pub was_dirty_shutdown: bool,
    /// Canonical root of the open workspace folder, if any.
    pub workspace_root: Mutex<Option<PathBuf>>,
    /// Live workspace directory watcher; replaced when the root changes.
    pub workspace_watcher: Mutex<Option<WatcherHandle>>,
    /// The folders asked for from outside the window
    /// ([`crate::startup::open_asked_folder`]).
    pub folder_asks: FolderAsks,
    /// Canonical root of the watched inbox folder, if any (ADR-018).
    pub inbox_root: Mutex<Option<PathBuf>>,
    /// Live inbox watcher; replaced when the inbox path changes.
    pub inbox_watcher: Mutex<Option<InboxWatcher>>,
    /// Coalesces deferred FTS reindexes off the autosave path (ADR-020).
    pub fts_scheduler: FtsScheduler,
    /// In-memory workspace file-name index (ADR-026). Shared with the watcher
    /// subscriber and the background build thread.
    pub workspace_index: crate::workspace_index::SharedIndex,
    /// Monotonic content-search generations, one per [`SearchLane`]. Each
    /// `search_workspace_content` call bumps its lane's and captures the value;
    /// the walker's cancel closure compares against it so a newer query from
    /// the same place stops the older one (ADR-026).
    pub search_generations: SearchGenerations,
    /// What a buffer's file held at the moment Jotra last read or wrote it,
    /// keyed by buffer id.
    ///
    /// Kept here for now, in memory only: a relaunch starts blank, which is
    /// no worse than a relaunch already was. A later change moves this
    /// record into the store as `last_known_disk_hash` so it survives one,
    /// which is the name to reach for if this field is being generalised
    /// rather than just relocated. An entry lives as long as the tab does:
    /// closing or deleting a note drops it, so a note reopened weeks later
    /// is compared against the file, not against a stale record of it.
    pub last_disk_hash: Mutex<HashMap<String, DiskState>>,
    /// What the filesystem calls a buffer's file, and whether that file is
    /// still there, keyed by buffer id.
    ///
    /// The identity is what tells a move from a delete when the path stops
    /// holding anything ([`jotra_core::notes::identity`]). It is read at the
    /// moment a tab takes a file and again after every save, because an atomic
    /// replace writes a new file and renames it over the old one: a record
    /// taken before the save names an inode that no longer exists.
    ///
    /// In memory only, for the length of the session, because it describes the
    /// filesystem as it is now. A relaunch reads it back from the file when
    /// the tab is restored.
    pub source_records: Mutex<HashMap<String, SourceRecord>>,
    /// One queue per note for the commands that read and record, or write,
    /// that note's file: they run one at a time, in the order they began.
    ///
    /// They used to run on the main thread, which ordered them; off it, two
    /// saves of one note could otherwise pass each other and leave the older
    /// text on disk (ADR-047). Taken before the store lock, never under it.
    pub buffer_writes: KeyedQueue,
}

impl AppState {
    pub fn initialize() -> Result<Self, Box<dyn std::error::Error>> {
        let data_folder = locate_data_folder()?;
        let jotra_dir = data_folder.folder.clone();
        info!(
            lineage = ?data_folder.lineage,
            origin = ?data_folder.origin,
            index = %file_name_only(&data_folder.index.to_string_lossy()),
            "data folder chosen"
        );

        std::fs::create_dir_all(&jotra_dir)?;

        let buffers_dir = jotra_dir.join("buffers");
        std::fs::create_dir_all(&buffers_dir)?;

        let db_path = data_folder.index.clone();
        let opened = open_or_replace(&db_path, chrono::Utc::now()).map_err(as_launch_error)?;
        let conn = opened.conn;
        let replaced = |held| {
            move |kept_as: PathBuf| ReplacedDatabase {
                held,
                kept_as: file_name_only(&kept_as.to_string_lossy()),
            }
        };
        let mut replaced_databases =
            Vec::from_iter(opened.set_aside.map(replaced(DatabaseContents::Files)));
        info!(path = %file_name_only(&db_path.to_string_lossy()), "database initialized");

        // Second connection for layout-state persistence; migrations have
        // already created the table on the primary connection above.
        let layout_state = LayoutStateStore::new(open_database(&db_path)?);
        let tab_rows = TabRowStore::new(open_database(&db_path)?);
        let pane_layout = PaneLayoutStore::new(open_database(&db_path)?);
        // Third connection, for the notes index, on the same grounds.
        let notes_index = Arc::new(NotesIndexStore::open(&db_path)?);

        let config_path = jotra_dir.join("config.toml");
        // Asked before the config is read, because reading it is what a later
        // launch would have a file to read: the absence of the file is the
        // whole test (spec O1).
        let first_run = jotra_core::startup::is_first_run(config_path.exists());
        let config_store = ConfigStore::new(config_path);
        // One bad value no longer stops the launch: the rest of the file is
        // used, the default stands in for it, and nothing is written until the
        // file reads in full again (ADR-048).
        let (read, config_text) = config_store.read_lenient()?;
        let config = read.config;
        for diagnostic in &read.diagnostics {
            warn!(
                key = %diagnostic.key,
                line = diagnostic.line,
                message = %diagnostic.message,
                "config.toml value not used; running on its default"
            );
        }
        info!(
            first_run,
            unread_values = read.diagnostics.len(),
            "config loaded"
        );

        // Command usage moved out of config.toml (ADR-048). A file written
        // before that carries it; it is moved once, and a failed move costs
        // the palette its ordering, not the launch.
        let command_usage = CommandUsageStore::new(open_database(&db_path)?);
        if let Some(usage_in_config) =
            jotra_core::command::usage::usage_from_config_text(&config_text)
        {
            match command_usage.import_once(&usage_in_config) {
                Ok(true) => info!(
                    commands = usage_in_config.len(),
                    "command usage moved out of config.toml"
                ),
                Ok(false) => {}
                Err(error) => warn!(%error, "command usage could not be moved out of config.toml"),
            }
        }

        // The notes folder is where every note Jotra mints lands, and the file
        // it lands in is the only copy of the text (ADR-028). It is resolved,
        // created and canonicalised before anything can write into it, so the
        // containment check the write gate runs compares two canonical paths.
        // With nothing naming it, it is the data folder's notes default
        // (ADR-059 decision 4).
        let notes_env_override =
            read_user_variable(UserVariable::NotesDir, |name| std::env::var_os(name))
                .and_then(|value| value.into_string().ok());
        let home = dirs::home_dir();
        let deadline = Instant::now() + LAUNCH_ANSWER_LIMIT;
        let (notes_root, notes_root_fallback) = resolve_notes_root_by(
            jotra_core::notes::NotesRootSources {
                env_override: notes_env_override.as_deref(),
                configured: config.notes.root.as_deref(),
                default_root: Some(&data_folder.notes_default),
                home: home.as_deref(),
            },
            &jotra_dir,
            deadline,
        )?;
        info!(path = %file_name_only(&notes_root.to_string_lossy()), "notes folder ready");

        // The half of the data-folder guard that needs both paths. The sync
        // provider half already ran in `run()`, before the database was
        // opened; this one can only run once the notes folder is resolved.
        // `usable_notes_root` carries the same overlap rule and diverts first,
        // so this is the invariant behind that rule; `run()` reports the
        // refusal under `StartupStage::DataDirectoryLocation`.
        let verdict =
            crate::startup::data_dir_verdict(&jotra_dir, home.as_deref(), Some(&notes_root));
        if verdict != jotra_core::startup::DataDirVerdict::Ok {
            return Err(Box::new(jotra_core::startup::DataDirRefused(verdict)));
        }

        // The version store is opened before the buffer store is handed to
        // anything, so no save can land before there is somewhere to keep
        // what it replaced. A damaged one costs the versions it held and
        // nothing else: a new one takes its place.
        let (note_history, damaged_history) = open_note_history(&jotra_dir)?;
        let note_history = Arc::new(note_history);
        replaced_databases.extend(damaged_history.map(replaced(DatabaseContents::Versions)));
        note_history.set_notes_root(notes_root.clone());
        note_history.set_probe(Arc::new(crate::watcher::identity::PlatformIdentity));
        let kept_for = folder_versions_were_kept_for(
            &notes_root,
            notes_root_fallback.as_ref(),
            home.as_deref(),
        );
        match note_history.place_rows(&kept_for) {
            Ok(0) => {}
            Ok(placed) => info!(placed, "versions are kept by their files' whole paths"),
            Err(error) => warn!(%error, "versions an earlier build kept are not listed"),
        }
        // The chats it kept are about that folder too, which is not the one in
        // use when another stands in for it.
        if kept_for != notes_root {
            if let Err(error) = ChatStore::new(&jotra_dir).stamp_turns(&kept_for) {
                warn!(
                    kind = error.kind(),
                    "chats an earlier build kept did not record their folder"
                );
            }
        }

        let mut store = BufferStore::new(conn, buffers_dir.clone());
        store.set_history(Arc::clone(&note_history));
        // `jotra mcp` holds the same lock around a program's write, so a save
        // and that write never land between each other's compare and rename.
        store.set_write_lock(WriteLock::in_data_folder(&jotra_dir));
        // A save is stamped into the watcher's ignore set before it lands, so
        // the notes watcher never sees Jotra's own writes: the store indexes
        // them itself, and needs to know which folder is the notes folder to
        // tell a note from an external file someone opened.
        store.set_notes_root(notes_root.clone());
        store.set_notes_index(Arc::clone(&notes_index));

        // Normalize legacy mirror filenames to `{id}.txt` and install the
        // UNIQUE(filename) index before any other store operation reads or
        // writes a backing file (audit blocker #53.7).
        match store.reconcile_buffer_filenames() {
            Ok(0) => {}
            Ok(count) => info!(count, "reconciled legacy buffer filenames at startup"),
            Err(e) => warn!(error = %e, "failed to reconcile buffer filenames"),
        }

        // Recovery must run before reclaim_empty_scratch: a note whose first
        // file could not be made holds nothing on disk but has text in the
        // journal, and the restore is what gives it a file. A note that never
        // reached a file gets one here, minted by the same policy the first
        // keystroke would have used, because there is nowhere else the text
        // can go now (ADR-028 §1). The journal is read whatever the last
        // shutdown was: a quit with a failed save leaves entries behind as
        // surely as a crash does (ADR-044).
        let was_dirty_shutdown = store.is_dirty_shutdown().unwrap_or(false);
        if was_dirty_shutdown {
            info!("the last session did not shut down cleanly");
        }
        // What each recovered note's file holds once recovery is done, which
        // seeds the write guard. Without it the first save after a relaunch
        // would have nothing to compare against and would write over whatever
        // arrived while Jotra was down.
        let RestoredText {
            recovered: recovered_buffers,
            disk_states: recovered_disk_states,
        } = restore_unsaved_text_by(
            &store,
            &notes_root,
            config.files.default_extension,
            deadline,
        );

        // When this launch fell back from a folder, the files an earlier one
        // placed are in that folder, and one placed now is not.
        if kept_for != notes_root {
            if let Err(error) =
                jotra_storage::notes_migration::record_files_folder(&store, &kept_for)
            {
                warn!(%error, "the folder the upgrade placed files in was not kept");
            }
        }

        // Every note becomes a file (ADR-028 §4). After recovery, so the text
        // the last session never flushed is in place before the pass reads
        // it; before reclaim, so no row it is about to write gets deleted
        // underneath it.
        let archive_root = jotra_dir.join("archive");
        let piped_root = jotra_dir.join("piped");
        match jotra_storage::notes_migration::run_notes_migration(
            &store,
            jotra_storage::notes_migration::MigrationRoots {
                db_path: &db_path,
                notes: &notes_root,
                archive: &archive_root,
                piped: &piped_root,
            },
            chrono::Utc::now(),
            answer_by(deadline),
        ) {
            Ok(report) => info!(
                migrated = report.migrated,
                archived = report.archived,
                recovered = report.recovered,
                piped = report.piped,
                failed = report.failed,
                deleted_empty = report.deleted_empty,
                "notes migration finished"
            ),
            Err(e) => warn!(error = %e, "notes migration failed"),
        }

        // Counted on every launch, including the one that took the copy: the
        // counter starts at 0. A failure here is a line in the log, never a
        // reason a launch cannot open.
        match store.age_out_rollback_copy(jotra_storage::rollback::ROLLBACK_KEEP_LAUNCHES) {
            Ok(true) => info!("deleted the database copy taken before the notes migration"),
            Ok(false) => {}
            Err(e) => warn!(error = %e, "could not age out the pre-migration database copy"),
        }

        match store.reclaim_empty_scratch() {
            Ok(0) => {}
            Ok(count) => info!(count, "reclaimed empty scratch buffers at startup"),
            Err(e) => warn!(error = %e, "failed to reclaim empty scratch buffers"),
        }

        let watcher_ignore = crate::watcher::handler::create_ignore_set();

        let authorized_paths = AuthorizedPaths::new();
        let hydrated = bless_persisted_sources(&store, &authorized_paths);
        if hydrated > 0 {
            info!(
                hydrated,
                "rehydrated blessed source paths from persisted buffers"
            );
        }

        let mut answers = lookup::ask_each(
            vec![config.workspace.root.clone(), config.inbox.path.clone()],
            answer_by(deadline),
            |folder: Option<String>| folder.and_then(|folder| mounted_folder(Path::new(&folder))),
        )
        .into_iter();
        let mut next_folder = |name: &str| match answers.next() {
            Some(Some(folder)) => folder,
            _ => {
                warn!(
                    folder = name,
                    "the folder did not answer; it counts as not there"
                );
                None
            }
        };
        let workspace_root = next_folder("workspace");
        let inbox_root = next_folder("inbox");
        if let Some(root) = &workspace_root {
            info!(
                root = %file_name_only(&root.to_string_lossy()),
                "workspace root restored from config"
            );
        }

        if let Some(root) = &inbox_root {
            info!(
                root = %file_name_only(&root.to_string_lossy()),
                "inbox folder restored from config"
            );
        }

        let workspace_index = Arc::new(RwLock::new(crate::workspace_index::WorkspaceIndex::new(
            workspace_root.clone(),
        )));

        let mut transforms = TransformRegistry::new();
        register_builtins(&mut transforms)?;
        info!(count = transforms.len(), "transform registry initialized");

        let mut preview_registry = ContentRendererRegistry::new();
        crate::preview::renderers::register_builtins(&mut preview_registry, notes_index.clone())
            .map_err(|e| format!("failed to register preview renderers: {e}"))?;
        info!(
            count = preview_registry.len(),
            "preview renderer registry initialized"
        );

        Ok(Self {
            store: Mutex::new(store),
            config_store,
            config: Mutex::new(config),
            config_diagnostics: Mutex::new(read.diagnostics),
            command_usage,
            pane_layout,
            jotra_dir,
            buffers_dir,
            notes_root: RwLock::new(notes_root),
            first_run,
            first_run_finished: AtomicBool::new(false),
            menu_plan: Mutex::new(None),
            retitle_watch: Arc::new(crate::first_run::RetitleWatch::new()),
            notes_root_fallback: RwLock::new(notes_root_fallback),
            watcher_ignore,
            watcher: Mutex::new(None),
            notes_watcher: Mutex::new(None),
            open_file_watcher: Mutex::new(None),
            file_tracking: Mutex::new(None),
            removal_holds: Arc::new(RemovalHolds::new()),
            pending_opens: Mutex::new(Vec::new()),
            pending_lines: Mutex::new(std::collections::BTreeMap::new()),
            cli_waits: Mutex::new(jotra_core::instance::WaitSet::default()),
            frontend_ready: AtomicBool::new(false),
            window_revealed: AtomicBool::new(false),
            window_dismissed: AtomicBool::new(false),
            transforms: RwLock::new(transforms),
            event_bus: Arc::new(EventBus::new()),
            update_phase: Mutex::new(UpdatePhase::default()),
            authorized_paths,
            preview_registry: Arc::new(RwLock::new(preview_registry)),
            preview_render_cache: Arc::new(RenderCache::new()),
            layout_state,
            tab_rows,
            notes_index,
            note_history,
            notes_index_cancel: Arc::new(AtomicBool::new(false)),
            notes_reconcile: Arc::new(ReconcileGate::new()),
            quit: Arc::new(QuitState::new()),
            recovered_buffers: Mutex::new(recovered_buffers),
            replaced_databases: Mutex::new(replaced_databases),
            was_dirty_shutdown,
            workspace_root: Mutex::new(workspace_root),
            workspace_watcher: Mutex::new(None),
            folder_asks: FolderAsks::default(),
            inbox_root: Mutex::new(inbox_root),
            inbox_watcher: Mutex::new(None),
            fts_scheduler: FtsScheduler::new(),
            workspace_index,
            search_generations: SearchGenerations::default(),
            last_disk_hash: Mutex::new(recovered_disk_states),
            source_records: Mutex::new(HashMap::new()),
            buffer_writes: KeyedQueue::new(),
        })
    }

    /// Waits until the window has been shown, or for `longest` when nothing
    /// shows it, and answers whether it was shown. Polled rather than
    /// signalled: the flag is the reveal's own claim ([`crate::claim_reveal`]).
    pub fn wait_for_reveal(&self, longest: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + longest;
        loop {
            if self
                .window_revealed
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    /// Reclaims the space superseded rows left in the database, retires the
    /// note versions past what is kept and compares the rows with the files
    /// they name: once per launch, after the window has shown (TS-35).
    ///
    /// A `VACUUM` holds the database's write lock and can take seconds on a
    /// large file, so it runs on a connection of its own with the notes
    /// index's writer held, and the store stays free: a read of the store's
    /// rows answers at once, a row write that meets the `VACUUM` cuts it short
    /// and lands, and the notes walk waits at its next file. Nothing here is
    /// fatal; a database left unvacuumed is still a working one. The version
    /// store has a file and a lock of its own, kept on the same schedule and
    /// for the same reason: a table written on every save and pruned on a
    /// timer leaves a file of free pages behind, and a prune is never what a
    /// person is waiting on (`jotra_core::maintenance`).
    ///
    /// The comparison comes last. It asks about the file of every row, Recent's
    /// too, and one on a share that stopped answering keeps it for as long as
    /// the share does.
    pub fn run_startup_maintenance(&self) {
        let database = self.lock_store().database_path();
        if let Some(database) = database {
            let maintained = self
                .notes_index
                .holding_writes(|| jotra_storage::maintenance::run_maintenance_at(&database));
            match maintained {
                Ok(outcome) if outcome.vacuumed => info!(
                    before_bytes = outcome.before.file_bytes(),
                    after_bytes = outcome.after.file_bytes(),
                    "reclaimed database free space"
                ),
                Ok(_) => {}
                Err(e) => warn!(error = %e, "database maintenance failed"),
            }
        }
        match self.note_history.prune(std::time::SystemTime::now()) {
            Ok(outcome) if outcome.retired > 0 => info!(
                retired = outcome.retired,
                bytes_freed = outcome.bytes_freed,
                "retired versions of notes past what is kept"
            ),
            Ok(_) => {}
            Err(e) => warn!(error = %e, "note version retention failed"),
        }
        self.report_inconsistencies();
    }

    /// Logs the files in the retired mirror folder no row accounts for, and the
    /// rows whose file is gone. Nothing is repaired (recovery #71).
    fn report_inconsistencies(&self) {
        let on_record = ConsistencyChecker::new(&self.lock_store()).on_record();
        match on_record.and_then(|files| files.check()) {
            Ok(report) => {
                if !report.orphan_files.is_empty() || !report.missing_files.is_empty() {
                    warn!(
                        orphan_files = report.orphan_files.len(),
                        missing_files = report.missing_files.len(),
                        "storage consistency check found discrepancies at startup"
                    );
                }
            }
            Err(e) => warn!(error = %e, "storage consistency check failed"),
        }
    }

    /// The buffer store, held until the guard drops.
    ///
    /// A thread that panicked while it held the store leaves the lock
    /// poisoned; the store is taken back and the poison cleared, since a
    /// SQLite transaction the panic dropped has rolled back, so saves and
    /// closes keep working rather than failing until a restart. Before the
    /// poison is cleared the store is marked as held through a panic, so the
    /// preview keeps the closed answer the poison gave it
    /// ([`BufferStore::mark_held_through_a_panic`]), and the documents already
    /// rendered lose their scripts with it ([`RenderCache::close_scripts`]).
    ///
    /// Every command waits for the store, so this thread asks the disk about no
    /// path before the guard drops: a share that does not answer would keep the
    /// store with it. Debug builds panic at one that is asked about (ADR-047).
    #[track_caller]
    pub fn lock_store(&self) -> StoreGuard<'_> {
        let caller = std::panic::Location::caller();
        let store = self.store.lock().unwrap_or_else(|poisoned| {
            tracing::error!(
                file = caller.file(),
                line = caller.line(),
                "recovered the poisoned buffer store"
            );
            let mut store = poisoned.into_inner();
            store.mark_held_through_a_panic();
            self.preview_render_cache.close_scripts();
            self.store.clear_poison();
            store
        });
        StoreGuard {
            store,
            _held: SharedHold::taken_at(caller),
        }
    }

    /// The file at `path` as the notes index takes it
    /// ([`notes_index::note_to_index`]), asked with the store let go.
    pub(crate) fn note_to_index(&self, path: &Path) -> Option<NoteToIndex> {
        let notes_root = self.lock_store().notes_root()?.to_path_buf();
        notes_index::note_to_index(&notes_root, path)
    }

    /// The notes folder as it stands now.
    ///
    /// Cloned rather than borrowed so no caller holds the lock across the work
    /// it does with the path.
    pub fn notes_root(&self) -> PathBuf {
        recover_poison(self.notes_root.read(), "state::notes_root").clone()
    }

    /// The format every file Jotra mints carries, as the config stands now
    /// (ADR-041 §2).
    ///
    /// Copied rather than borrowed so no caller holds the config lock across
    /// the write it goes on to make.
    pub fn default_extension(&self) -> jotra_core::config::FileExtension {
        recover_poison(self.config.lock(), "state::default_extension")
            .files
            .default_extension
    }

    /// Reads config.toml again after another program wrote it, so the copy
    /// every command answers from is the file's and not the one from launch.
    ///
    /// The config is locked from the read to the swap, so a settings write
    /// lands before both or after both, and neither undoes the other. Returns
    /// whether the file read in full; one that did not leaves the running
    /// config alone, and so does one that is not there yet.
    pub fn reload_config_from_disk(&self) -> bool {
        let mut live = recover_poison(self.config.lock(), "state::reload_config_from_disk");
        if self.awaits_first_answer() {
            return false;
        }
        match self.config_store.read_lenient() {
            Ok((read, _)) => self.take_in_config(&mut live, read),
            Err(error) => {
                warn!(%error, "config.toml changed on disk but could not be read");
                false
            }
        }
    }

    /// Whether the first launch's question has no answer in config.toml yet.
    ///
    /// The next launch asks it again for as long as there is no such file
    /// (ADR-041 section 3), so until then only the answer writes one
    /// ([`crate::commands::config::write_first_answer`]), and what would be
    /// lost without it: a moved folder and a local key's mark.
    pub(crate) fn awaits_first_answer(&self) -> bool {
        self.first_run
            && !self
                .first_run_finished
                .load(std::sync::atomic::Ordering::SeqCst)
            && !self.config_store.path().exists()
    }

    /// Reads in an edit to config.toml no reload has read yet, as a reload
    /// would, so what the caller does next lands on it. `live` is the config
    /// behind the lock the caller holds. Returns whether there was one.
    ///
    /// # Errors
    ///
    /// As [`ConfigStore::read_edit`].
    pub(crate) fn read_config_edit(&self, live: &mut JotraConfig) -> StorageResult<bool> {
        let Some(read) = self.config_store.read_edit()? else {
            return Ok(false);
        };
        self.take_in_config(live, read);
        Ok(true)
    }

    /// Moves the running config to what config.toml was read to hold, and
    /// returns whether it read in full.
    ///
    /// A file that did not leaves `live` alone, so the person editing it gets
    /// the last good settings and never the defaults. What it holds that could
    /// not be read is kept in [`AppState::config_diagnostics`], which holds
    /// every write until the file reads in full. What changed here in the
    /// meantime is then written, apart from a value the file changed as well.
    fn take_in_config(&self, live: &mut JotraConfig, read: LenientConfig) -> bool {
        for diagnostic in &read.diagnostics {
            warn!(
                key = %diagnostic.key,
                line = diagnostic.line,
                message = %diagnostic.message,
                "config.toml value not read; the settings in use stay"
            );
        }
        let is_read_in_full = read.diagnostics.is_empty();
        *recover_poison(self.config_diagnostics.lock(), "state::take_in_config") = read.diagnostics;
        if !is_read_in_full {
            return false;
        }
        let on_file = read.config;
        let Some(before) = self.config_store.take_unsaved_from() else {
            *live = on_file;
            return true;
        };
        *live = live
            .with_changes(&before, &on_file)
            .unwrap_or_else(|error| {
                warn!(%error, "settings changed while config.toml could not be read were dropped");
                on_file.clone()
            });
        if *live != on_file {
            if let Err(error) = self.write_config(live) {
                warn!(%error, "settings changed while config.toml could not be read are not written yet");
                self.config_store.keep_unsaved_from(&on_file);
            }
        }
        true
    }

    /// Writes `config` to config.toml, and with it whatever the running copy
    /// held that the file did not.
    pub(crate) fn write_config(&self, config: &JotraConfig) -> StorageResult<()> {
        self.write_config_text(&self.config_store.serialize(config)?)?;
        self.config_store.take_unsaved_from();
        Ok(())
    }

    /// Writes `contents` over config.toml, recording them in the watcher
    /// ignore set first.
    ///
    /// The key is the config file's canonical path under the config namespace,
    /// which is what the config watcher looks up. The bare `config.toml` it used
    /// to be was shared with every note of that name (ADR-028 section 6).
    pub(crate) fn write_config_text(&self, contents: &str) -> StorageResult<()> {
        let key = jotra_core::watcher::ignore::config_key(
            &crate::watcher::handler::ignore_key_path(self.config_store.path()),
        );
        recover_poison(self.watcher_ignore.lock(), "state::write_config_text").record(
            key,
            contents.as_bytes(),
            std::time::Instant::now(),
        );
        self.config_store.write_serialized(contents)
    }

    /// Points Jotra at a different notes folder: one its files have been moved
    /// to, or one that was already there.
    ///
    /// `root` is expected to be canonical: it is compared against canonical
    /// paths by [`Self::is_within_notes`], and a spelling that differs would
    /// lock every note in the folder out of saving.
    pub fn set_notes_root(&self, root: PathBuf) {
        // Only files of this folder keep versions, so the store is told before
        // anything can be saved into it.
        self.note_history.set_notes_root(root.clone());
        let mut guard = recover_poison(self.notes_root.write(), "state::set_notes_root");
        *guard = root.clone();
        drop(guard);
        self.clear_notes_root_fallback();
        // The open-file watcher skips folders the notes watcher already
        // covers, so it has to be told where the notes are now.
        if let Some(registry) = self.open_file_registry() {
            registry.set_notes_root(&root);
        }
    }

    /// Where the open files are, or `None` while they are not followed.
    ///
    /// Handed out rather than held: watching a folder takes as long as its disk
    /// does to answer, and every opening and closing tab asks for this.
    pub(crate) fn open_file_registry(&self) -> Option<Arc<OpenFileRegistry>> {
        recover_poison(self.open_file_watcher.lock(), "state::open_file_registry")
            .as_ref()
            .map(|watcher| watcher.registry().clone())
    }

    /// Watches the folder holding `doc`'s file, so a change another program
    /// makes to it reaches the tab, and reads what the file is. A note with no
    /// file yet is skipped.
    ///
    /// This is also where a tab restored at launch learns that its file is not
    /// there any more. The record is not carried across a relaunch, so a note
    /// whose file was deleted while Jotra was closed would otherwise come back
    /// looking ordinary and recreate the file on its first save.
    pub fn follow_note_file(&self, doc: &BufferDocument) {
        let Some(path) = doc.source_path.as_deref() else {
            return;
        };
        let path = Path::new(path);
        self.follow_note_path(&doc.id, path);
        self.observe_source_file(&doc.id, path);
    }

    /// Records what the file at `path` is, and whether it is there at all.
    ///
    /// A file that is there clears a removed-on-disk mark: a note restored
    /// from the Trash re-attaches to it without the user doing anything, which
    /// is the whole of the restore case in spec W4.
    ///
    /// The identity is read outside the lock, because reading it can cost a
    /// whole file on a volume with no id to give, and holding the map while a
    /// sync provider answers would stall every other tab's save.
    /// [`observe_file`] decides what the answer means; a file that will not be
    /// described keeps the id already on record rather than losing it.
    ///
    /// Reading outside the lock means a save can land its own fresher id while
    /// the filesystem is answering, so what was on record before the read is
    /// carried to the write and [`identity_to_keep`] settles it. Without that
    /// the watcher thread writes a pre-save id back over a post-save one,
    /// which is the stale record this exists to prevent.
    pub fn observe_source_file(&self, note_id: &str, path: &Path) {
        let before = {
            let map = recover_poison(self.source_records.lock(), "state::observe_source_file");
            map.get(note_id).and_then(|record| record.identity.clone())
        };
        let seen = crate::watcher::identity::read_identity(path);
        let present = seen.is_some() || path.exists();
        let mut map = recover_poison(self.source_records.lock(), "state::observe_source_file");
        let recorded = map.get(note_id).and_then(|record| record.identity.clone());
        let seen = identity_to_keep(before.as_ref(), recorded.as_ref(), seen);
        let sighting = observe_file(recorded, seen, present);
        map.insert(
            note_id.to_string(),
            SourceRecord {
                identity: sighting.identity,
                state: sighting.state,
            },
        );
    }

    /// What is recorded about `note_id`'s file, for a test to read back.
    pub fn source_record(&self, note_id: &str) -> Option<SourceRecord> {
        let map = recover_poison(self.source_records.lock(), "state::source_record");
        map.get(note_id).cloned()
    }

    /// Re-reads the file's identity after a write, leaving its state alone.
    ///
    /// Every save writes a temporary file and renames it over the note, so the
    /// file behind a tab is a new file after each one. Without this the first
    /// delete after a save is measured against an identity nothing carries any
    /// more, and a move reads as a delete.
    pub fn refresh_source_identity(&self, note_id: &str, path: &Path) {
        let identity = crate::watcher::identity::read_identity(path);
        let mut map = recover_poison(self.source_records.lock(), "state::refresh_source_identity");
        match map.get_mut(note_id) {
            Some(record) => record.identity = identity,
            None => {
                map.insert(
                    note_id.to_string(),
                    SourceRecord {
                        identity,
                        state: SourceState::Present,
                    },
                );
            }
        }
    }

    /// What the filesystem last called `note_id`'s file.
    pub fn source_identity(&self, note_id: &str) -> Option<FileIdentity> {
        let map = recover_poison(self.source_records.lock(), "state::source_identity");
        map.get(note_id).and_then(|record| record.identity.clone())
    }

    /// Records that `note_id`'s file was deleted. `true` when this is news.
    ///
    /// The answer is what keeps a tab from being told twice about one delete:
    /// two watchers can see the same file leave a folder.
    pub fn mark_removed_on_disk(&self, note_id: &str) -> bool {
        let mut map = recover_poison(self.source_records.lock(), "state::mark_removed_on_disk");
        let record = map.entry(note_id.to_string()).or_insert(SourceRecord {
            identity: None,
            state: SourceState::Present,
        });
        let news = record.state != SourceState::RemovedOnDisk;
        record.state = SourceState::RemovedOnDisk;
        record.identity = None;
        news
    }

    /// Whether `note_id`'s file was deleted and not replaced.
    ///
    /// The save path asks this: a note in that state keeps its text in the tab
    /// and writes nothing, because recreating the file would put back what the
    /// user threw away, and in a synced folder it would put it back on every
    /// device (spec W4).
    pub fn is_removed_on_disk(&self, note_id: &str) -> bool {
        let map = recover_poison(self.source_records.lock(), "state::is_removed_on_disk");
        map.get(note_id)
            .is_some_and(|record| record.state == SourceState::RemovedOnDisk)
    }

    /// Drops what was recorded about `note_id`'s file, which the tab closing
    /// or the note being deleted is the end of.
    pub fn forget_source_record(&self, note_id: &str) {
        let mut map = recover_poison(self.source_records.lock(), "state::forget_source_record");
        map.remove(note_id);
    }

    /// The one place a tab's file starts being followed.
    ///
    /// Every path that gives a tab a file calls this, whatever the file's
    /// folder: opening one from outside the notes folder, restoring a tab at
    /// launch or from history, creating a note, giving a note its file on
    /// first save, renaming one, and moving the notes folder. A file inside
    /// the notes folder is recorded here too, without arming a second watch —
    /// the notes watcher covers the folder, and this is how it learns which
    /// tab a changed path belongs to. Skipping it there is what left a note
    /// created or renamed in the session unable to hear about its own file.
    ///
    /// Four paths deliberately do not call it. Three put no file behind a tab:
    /// `save_note_copy_inner` writes a copy the caller then opens through the
    /// open path, `create_buffer` makes a note with no file at all, and
    /// `get_buffer` only reads a row.
    ///
    /// The fourth is `open_generated_document`, which does give a tab a file
    /// and still does not follow it. The row is read-only, so no save of it can
    /// be lost; the file is under the data directory and holds Jotra's own
    /// output, rewritten from that output on every open; and the folder is one
    /// Jotra writes into, so a watch there would report Jotra's own writes
    /// (ADR-033 §9).
    ///
    /// Asking twice for the same note and file costs nothing, so a path that
    /// cannot tell whether the tab is new should call it anyway.
    ///
    /// Where the path leads is asked here, before the registry, which every
    /// opening and closing tab waits for.
    pub fn follow_note_path(&self, note_id: &str, path: &Path) {
        let resolved = crate::watcher::handler::ignore_key_path(path);
        if let Some(registry) = self.open_file_registry() {
            registry.watch_parent_of(note_id, &resolved);
        }
        // What the filesystem calls this file, taken at the moment the tab
        // takes it. Without it, the first time the path stops holding anything
        // there is nothing to compare against and a move reads as a delete.
        // Recorded whether or not a watcher is running, because the save path
        // reads it too.
        self.refresh_source_identity(note_id, path);
    }

    /// How this process decides what a file leaving its path means.
    ///
    /// Untracked before startup has set it, and in a test that builds a state
    /// with no application around it: every delete then reads as a delete,
    /// which is the pre-identity behaviour rather than a wrong answer.
    pub fn file_tracking(&self) -> FileTracking {
        recover_poison(self.file_tracking.lock(), "state::file_tracking")
            .clone()
            .unwrap_or_else(FileTracking::untracked)
    }

    /// Which note a path is open as, for a watcher routing a change to a tab.
    ///
    /// Answers nothing while the open-file watcher is not running, which reads
    /// the same as no file being open: nothing is routed.
    pub fn open_notes(&self) -> Arc<dyn OpenNotes> {
        let watcher = recover_poison(self.open_file_watcher.lock(), "state::open_notes");
        match watcher.as_ref() {
            Some(watcher) => watcher.open_notes(),
            None => Arc::new(NoOpenNotes),
        }
    }

    /// Which tab a path is open in, asked of the tabs themselves.
    ///
    /// [`AppState::open_notes`] answers the folder watch, and a folder no
    /// watcher backend would take is missing from it: a network mount, a
    /// folder the process cannot read, a platform watch limit already spent.
    /// It also answers nothing at all while the open-file watcher is not
    /// running. Routing a change has nowhere to go in those cases, so the
    /// watch is the right authority there. The chat's authority is that the
    /// user opened the file, which is a fact about the rows rather than the
    /// watch, so it asks the rows.
    pub fn open_tabs(&self) -> OpenTabs<'_> {
        OpenTabs(self)
    }

    /// Releases the folder watch a note was holding, which the last tab in a
    /// folder closing is the end of.
    pub fn stop_following_note(&self, note_id: &str) {
        if let Some(registry) = self.open_file_registry() {
            registry.unwatch_parent_of(note_id);
        }
    }

    /// The folder the settings named that startup could not use, or `None`.
    pub fn notes_root_fallback(&self) -> Option<NotesRootFallback> {
        recover_poison(
            self.notes_root_fallback.read(),
            "state::notes_root_fallback",
        )
        .clone()
    }

    /// Forgets that folder, which a move to one Jotra kept makes stale.
    fn clear_notes_root_fallback(&self) {
        let mut guard = recover_poison(
            self.notes_root_fallback.write(),
            "state::clear_notes_root_fallback",
        );
        *guard = None;
    }

    /// Returns `true` when `canonical_path` sits inside the open workspace
    /// folder. Used by the open-file origin gate: choosing a folder through
    /// the OS dialog expresses user intent for everything under it.
    pub fn is_within_workspace(&self, canonical_path: &str) -> bool {
        let guard = self
            .workspace_root
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .is_some_and(|root| std::path::Path::new(canonical_path).starts_with(root))
    }

    /// Returns `true` when `canonical_path` sits inside the watched inbox
    /// folder. Same origin-gate reasoning as [`Self::is_within_workspace`]:
    /// picking the inbox folder through the OS dialog expresses user intent
    /// for files under it (ADR-018).
    pub fn is_within_inbox(&self, canonical_path: &str) -> bool {
        let guard = self.inbox_root.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .is_some_and(|root| std::path::Path::new(canonical_path).starts_with(root))
    }

    /// Returns `true` when `canonical_path` sits inside the notes folder.
    ///
    /// The notes folder is a blessed containment root: a note that arrives
    /// from a sync client and is opened from the sidebar has to save without a
    /// dialog, and exact set membership cannot express that because nothing
    /// blessed the path at an open site (ADR-028 §2). The root is canonical
    /// and so is the candidate, so the two agree on symlinks and, on Windows,
    /// on the UNC prefix.
    ///
    /// The argument is expected to be canonical already. A `..` component
    /// means it is not, and is refused rather than compared: `starts_with`
    /// matches component by component, so `<root>/../elsewhere.md` would
    /// otherwise read as contained on its way out of the folder.
    pub fn is_within_notes(&self, canonical_path: &str) -> bool {
        jotra_core::notes::containment::is_inside(
            &self.notes_root(),
            std::path::Path::new(canonical_path),
        )
    }

    /// Records what a buffer's file held at the moment Jotra read or wrote it,
    /// reading the rest of the record from the file's metadata.
    ///
    /// `size` is what the caller believes the file's length to be, used only
    /// when the metadata cannot be read.
    pub fn record_disk_state(
        &self,
        buffer_id: &str,
        path: &Path,
        digest: jotra_core::hash::Sha256Digest,
        size: u64,
    ) {
        self.set_disk_state(buffer_id, disk_state_of(path, digest, size));
    }

    /// Records a state the caller already holds, which is what a save hands
    /// back: re-reading the file to learn what Jotra just wrote to it would
    /// read every note twice per keystroke window, and would record whatever
    /// arrived in between as Jotra's own.
    pub fn set_disk_state(&self, buffer_id: &str, state: DiskState) {
        let mut map = recover_poison(self.last_disk_hash.lock(), "state::set_disk_state");
        map.insert(buffer_id.to_string(), state);
    }

    /// [`Self::record_disk_state`] for a caller holding the file's bytes
    /// rather than an already-computed digest.
    pub fn record_disk_state_bytes(&self, buffer_id: &str, path: &Path, bytes: &[u8]) {
        self.record_disk_state(
            buffer_id,
            path,
            jotra_core::hash::sha256_bytes(bytes),
            bytes.len() as u64,
        );
    }

    /// Drops the record for `buffer_id`, which the tab closing or the note
    /// being deleted is the end of.
    pub fn forget_disk_state(&self, buffer_id: &str) {
        let mut map = recover_poison(self.last_disk_hash.lock(), "state::forget_disk_state");
        map.remove(buffer_id);
    }

    /// What was last recorded for `buffer_id`, if anything.
    pub fn disk_state(&self, buffer_id: &str) -> Option<DiskState> {
        let map = recover_poison(self.last_disk_hash.lock(), "state::disk_state");
        map.get(buffer_id).copied()
    }

    /// `true` when `bytes` hashes to the digest last recorded for
    /// `buffer_id`.
    ///
    /// `false` for a buffer with no recorded digest, which makes this a guard
    /// rather than a test for whether a file changed. A caller about to write,
    /// or about to trust bytes it is holding, wants that refusal. A caller
    /// deciding whether to tell the user their file moved underneath them does
    /// not: with nothing to compare against, reporting a change is a claim
    /// about bytes nobody read. Ask [`Self::disk_state`] and stay quiet when it
    /// answers `None`.
    pub fn disk_hash_matches(&self, buffer_id: &str, bytes: &[u8]) -> bool {
        let map = recover_poison(self.last_disk_hash.lock(), "state::disk_hash_matches");
        map.get(buffer_id).map(|state| state.hash) == Some(jotra_core::hash::sha256_bytes(bytes))
    }
}

/// The buffer store, held by this thread ([`AppState::lock_store`]).
///
/// Every command waits for the store, so nothing on the thread asks the disk
/// about a path before this is dropped ([`SharedHold`], ADR-047 rule 3).
pub struct StoreGuard<'a> {
    store: MutexGuard<'a, BufferStore>,
    _held: SharedHold,
}

impl std::ops::Deref for StoreGuard<'_> {
    type Target = BufferStore;

    fn deref(&self) -> &BufferStore {
        &self.store
    }
}

impl std::ops::DerefMut for StoreGuard<'_> {
    fn deref_mut(&mut self) -> &mut BufferStore {
        &mut self.store
    }
}

/// The version store's file in the data folder ([`NoteHistoryStore::open`]).
const HISTORY_DB_FILE: &str = "history.db";

/// Opens the version store. A damaged one is set aside, which the second
/// answer names, and a new one takes its place.
fn open_note_history(jotra_dir: &Path) -> StorageResult<(NoteHistoryStore, Option<PathBuf>)> {
    match NoteHistoryStore::open(jotra_dir) {
        Err(error) if is_damaged(&error) => {
            let aside = set_aside(&jotra_dir.join(HISTORY_DB_FILE), chrono::Utc::now())?;
            warn!(
                %error,
                kept_as = %file_name_only(&aside.to_string_lossy()),
                "the version store is damaged; it was set aside and a new one made"
            );
            Ok((NoteHistoryStore::open(jotra_dir)?, Some(aside)))
        }
        opened => Ok((opened?, None)),
    }
}

/// A database that did not open, as the error that stops the launch: one from a
/// newer Jotra has a remedy of its own
/// ([`jotra_core::startup::StartupFailure::of_app_state`]).
fn as_launch_error(error: StorageError) -> Box<dyn std::error::Error> {
    match error {
        StorageError::SchemaTooNew { .. } => {
            Box::new(jotra_core::startup::DatabaseTooNew(error.to_string()))
        }
        other => Box::new(other),
    }
}

/// What the launch did with the unsaved-text journal.
#[derive(Default)]
pub struct RestoredText {
    /// Every note whose text was written to disk, once however many of its
    /// texts were, or handed to its tab because its file is gone, could not be
    /// made, or took no text and nor did its folder. The frontend's restore
    /// toast counts the notes whose own file holds the text, and names the
    /// copies of the others. Text with no note that reached no file is listed
    /// under the tab opened for it.
    pub recovered: Vec<RecoveredBuffer>,
    /// What the write guard takes each restored note's file to hold, keyed by
    /// buffer id: what the launch found in it or wrote to it, or what the text
    /// was typed over, for text handed to a tab that reads no file first
    /// ([`last_seen_before`]).
    pub disk_states: HashMap<String, DiskState>,
}

/// Puts the text the unsaved-text journal holds where it belongs (ADR-044).
///
/// First the text a 0.5 snapshot was holding is moved into the journal, which
/// does nothing after the first launch of 0.6. Then every entry is released
/// from its tab: each tab comes up showing its file, so no save of a tab
/// carries any of this text, and none may clear it
/// ([`BufferStore::release_unsaved_text`]). Then the rows say where each
/// note's text goes ([`plan_restore`]), and it is written there newest first:
/// into the note's file, or beside it when the file moved on. What is on disk
/// leaves the journal ([`settle_restore`]). Newest first gives a note with no
/// file its newest text as that file, with any older text beside it.
///
/// An entry stays in the journal when its text reached no file, and the note's
/// newest such text is handed to its tab ([`hand_to_tab`]): a note whose file
/// was deleted outside Jotra, one whose first file the launch could not make,
/// and one whose file was not written, or did not answer, when nothing could be
/// written beside it either. The next save of the tab settles the entry. Older
/// text of that note stays released for a later launch. A note whose tab is
/// closed gets its tab back once for each text somebody typed
/// ([`UnsavedText::reopens_closed_tab`]), and the rest is kept for whoever
/// reopens it. A row that does not decode is logged and stays too
/// ([`BufferStore::unsaved_text`]).
///
/// An entry with no row, its note's deleted or never there, has no tab to go
/// back to. Nor has one whose note is read-only by now: its tab takes no text.
/// Such text is written to a dated copy of its own ([`restore_orphaned_text`]),
/// or gets a new tab when no folder takes one ([`open_tab_of_its_own`]).
///
/// The toast counts notes: a note restored from two texts is one note, so it
/// is listed once.
///
/// Nothing here fails the launch. Every failure is a line in the log, and the
/// text it concerns is still in the journal for the next one.
///
/// Nor does a file that does not answer hold the launch up. The rows say what
/// goes where, and the files are looked at, read and written on threads of
/// their own, which the launch waits for until [`LAUNCH_ANSWER_LIMIT`] has
/// passed. The text of a note whose file has not answered by then goes to its
/// tab.
pub fn restore_unsaved_text(
    store: &BufferStore,
    notes_root: &Path,
    default_extension: jotra_core::config::FileExtension,
) -> RestoredText {
    let deadline = Instant::now() + LAUNCH_ANSWER_LIMIT;
    restore_unsaved_text_by(store, notes_root, default_extension, deadline)
}

/// [`restore_unsaved_text`] for a launch that waits for its files until
/// `deadline` ([`answer_by`]).
fn restore_unsaved_text_by(
    store: &BufferStore,
    notes_root: &Path,
    default_extension: jotra_core::config::FileExtension,
    deadline: Instant,
) -> RestoredText {
    match store.carry_over_legacy_snapshots() {
        Ok(carried) if carried.journaled > 0 || carried.emptied > 0 => info!(
            journaled = carried.journaled,
            emptied = carried.emptied,
            "moved the text of the last 0.5 snapshot into the unsaved-text journal"
        ),
        Ok(_) => {}
        Err(e) => warn!(error = %e, "the 0.5 snapshots could not be read"),
    }
    if let Err(e) = store.release_unsaved_text() {
        warn!(error = %e, "the unsaved-text journal could not be released from its tabs");
    }

    let journal = match store.unsaved_text() {
        Ok(journal) => journal,
        Err(e) => {
            warn!(error = %e, "the unsaved-text journal could not be read");
            return RestoredText::default();
        }
    };
    if journal.entries.is_empty() {
        return RestoredText::default();
    }
    info!(
        count = journal.entries.len(),
        "restoring text the last session could not save"
    );

    let first_files = FirstFiles::new(notes_root, default_extension, answer_by(deadline));
    let (notes, work): (Vec<_>, Vec<_>) = by_note(journal.entries)
        .into_iter()
        .map(|entries| plan_restore(store, &first_files, entries))
        .unzip();
    let give_up_at = answer_by(deadline);
    let landed = lookup::ask_each(work, give_up_at, move |work: RestoreWork| {
        work.run(give_up_at)
    });
    let mut restored = RestoredText::default();
    for (note, landed) in notes.into_iter().zip(landed) {
        settle_restore(store, &first_files, note, landed, &mut restored);
    }
    restored
}

/// The journal's entries, newest first, each note's together.
fn by_note(entries: Vec<UnsavedText>) -> Vec<Vec<UnsavedText>> {
    let mut notes: Vec<Vec<UnsavedText>> = Vec::new();
    for entry in entries.into_iter().rev() {
        let of_its_note = |note: &&mut Vec<UnsavedText>| note[0].buffer_id == entry.buffer_id;
        match notes.iter_mut().find(of_its_note) {
            Some(note) => note.push(entry),
            None => notes.push(vec![entry]),
        }
    }
    notes
}

/// The names the launch gives the notes that never had a file.
struct FirstFiles<'a> {
    notes_root: &'a Path,
    /// What the notes folder holds, `None` when it did not answer.
    listed: std::cell::OnceCell<Option<HashSet<String>>>,
    answer_by: Instant,
    now: chrono::DateTime<chrono::Utc>,
    extension: jotra_core::config::FileExtension,
}

impl<'a> FirstFiles<'a> {
    fn new(
        notes_root: &'a Path,
        extension: jotra_core::config::FileExtension,
        answer_by: Instant,
    ) -> Self {
        Self {
            notes_root,
            listed: std::cell::OnceCell::new(),
            answer_by,
            now: chrono::Utc::now(),
            extension,
        }
    }

    fn listed(&self) -> Option<&HashSet<String>> {
        let list = || {
            let notes_root = self.notes_root.to_path_buf();
            lookup::ask(self.answer_by, move || {
                crate::notes::taken_names(&notes_root)
            })
        };
        self.listed.get_or_init(list).as_ref()
    }

    /// Gives the note the file its first save would have given it
    /// ([`crate::notes::attach_note_file`]), so a note recovered after a crash
    /// carries the name it would have had if the crash had not happened.
    fn attach(&self, store: &BufferStore, doc: &BufferDocument) -> Result<String, String> {
        let listed = self
            .listed()
            .ok_or_else(|| "the folder does not answer".to_string())?;
        crate::notes::attach_note_file(
            store,
            self.notes_root,
            listed.clone(),
            &doc.id,
            &doc.title,
            self.now,
            self.extension,
        )
    }

    /// That file as the tab names it when the launch could not make it.
    fn unmade(&self, doc: &BufferDocument, path: Option<&str>) -> UnmadeFile {
        let path = path.map(PathBuf::from).unwrap_or_else(|| {
            let none = HashSet::new();
            let listed = self.listed().unwrap_or(&none);
            crate::notes::free_note_path(
                self.notes_root,
                &doc.title,
                self.now,
                self.extension,
                listed,
            )
        });
        unmade_file(self.notes_root, &path)
    }
}

/// The file at `path` in `notes_root`, as a tab names it when it is not made.
fn unmade_file(notes_root: &Path, path: &Path) -> UnmadeFile {
    let name_of = |path: &Path| {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    };
    UnmadeFile {
        name: name_of(path).unwrap_or_default(),
        folder: name_of(notes_root).unwrap_or_else(|| notes_root.display().to_string()),
    }
}

/// One note's journaled texts, newest first.
struct NoteToRestore {
    entries: Vec<UnsavedText>,
    /// Where they go when no file takes them.
    otherwise: Otherwise,
    /// The note's row while it is in the history, so no tab shows it.
    closed: Option<BufferDocument>,
}

/// Where a note's texts go when no file takes them.
enum Otherwise {
    /// The newest to the note's tab, which saves it to the note's file.
    ItsTab,
    /// The same for a note that never had a file: its tab names the one the
    /// launch could not make.
    ItsTabWithNoFile(FirstFile),
    /// Each to a new tab. They have no row, or one that takes no text.
    ATabOfItsOwn,
    /// Nowhere. The note's row could not be read, and the next launch tries
    /// again.
    Nowhere,
}

struct FirstFile {
    /// The path on the row, `None` when none could be recorded.
    path: Option<String>,
    /// The same file as the tab names it when it is not made.
    unmade: UnmadeFile,
}

/// What the disk is asked to do with them. It owns all it needs, so a file that
/// does not answer keeps a thread and not the launch.
enum RestoreWork {
    /// Written into the file the note's row names, or beside it when the file
    /// moved on ([`RecoveredWrite::land`]).
    IntoItsFile(Vec<RecoveredWrite>),
    /// The same for a file the launch has just named, which the newest text
    /// makes. Nothing is written beside a file that was not made.
    IntoAFirstFile(Vec<RecoveredWrite>),
    /// Written to dated copies, for text with no row: its note's was deleted
    /// ("Remove from history", "Clear history"), or it was typed before its file
    /// opened ([`BufferStore::record_typed_ahead`]). The same for text whose row
    /// takes none by now.
    IntoCopies {
        notes_root: PathBuf,
        /// Each text with the file it was typed for.
        texts: Vec<(Option<String>, String)>,
        extension: jotra_core::config::FileExtension,
    },
    /// Nothing, for the reason given: the row could not be read.
    Refused(String),
}

/// Where one text ended up.
enum Landed {
    /// In the note's file, or a dated copy beside it.
    InItsFile(Box<RecoveredLanding>),
    /// In a dated copy of its own, at this path.
    InACopy(PathBuf),
    /// Nowhere: the note's file is gone.
    FileGone,
}

/// Settles from the rows what becomes of one note's texts, naming a first file
/// for a note that never had one.
///
/// The destination is the file the note's row names now, so a note moved since
/// its save failed keeps its new name.
fn plan_restore(
    store: &BufferStore,
    first_files: &FirstFiles<'_>,
    entries: Vec<UnsavedText>,
) -> (NoteToRestore, RestoreWork) {
    let id = entries[0].buffer_id.as_str();
    let doc = match store.find(id) {
        Ok(Some(doc)) if !doc.read_only => doc,
        Ok(takes_no_text) => {
            let its_file = takes_no_text.and_then(|doc| doc.source_path);
            let file_of = |entry: &UnsavedText| its_file.clone().or_else(|| entry.path.clone());
            let work = RestoreWork::IntoCopies {
                notes_root: first_files.notes_root.to_path_buf(),
                texts: entries
                    .iter()
                    .map(|entry| (file_of(entry), entry.text.clone()))
                    .collect(),
                extension: first_files.extension,
            };
            let otherwise = Otherwise::ATabOfItsOwn;
            return (NoteToRestore::with_no_tab(entries, otherwise), work);
        }
        Err(e) => {
            return (
                NoteToRestore::with_no_tab(entries, Otherwise::Nowhere),
                RestoreWork::Refused(e.to_string()),
            );
        }
    };
    let first_file = doc.source_path.is_none().then(|| {
        let path = first_files
            .attach(store, &doc)
            .inspect_err(|e| warn!(buffer_id = %id, error = %e, "the first file could not be named; its text goes to the tab"))
            .ok();
        FirstFile {
            unmade: first_files.unmade(&doc, path.as_deref()),
            path,
        }
    });
    let writes: Result<Vec<RecoveredWrite>, _> = entries
        .iter()
        .map(|entry| store.plan_recovered_write(id, &entry.text))
        .collect();
    let otherwise = match first_file {
        Some(first_file) => Otherwise::ItsTabWithNoFile(first_file),
        None => Otherwise::ItsTab,
    };
    let work = match (writes, &otherwise) {
        (Ok(writes), Otherwise::ItsTabWithNoFile(_)) => RestoreWork::IntoAFirstFile(writes),
        (Ok(writes), _) => RestoreWork::IntoItsFile(writes),
        (Err(e), _) => RestoreWork::Refused(e.to_string()),
    };
    let is_closed = doc.status == jotra_core::buffer::document::BufferStatus::History;
    (
        NoteToRestore {
            entries,
            otherwise,
            closed: is_closed.then_some(doc),
        },
        work,
    )
}

impl NoteToRestore {
    /// Texts that have no tab to come back to.
    fn with_no_tab(entries: Vec<UnsavedText>, otherwise: Otherwise) -> Self {
        Self {
            entries,
            otherwise,
            closed: None,
        }
    }

    /// Whether the note's tab shows `entry` when no file takes it: an open tab
    /// does, and a closed one when it opens again for it.
    fn tab_shows(&self, entry: &UnsavedText) -> bool {
        self.closed.as_ref().is_none_or(|row| {
            let encoding = row
                .encoding
                .unwrap_or_else(jotra_core::text_encoding::TextEncoding::utf8);
            entry.reopens_closed_tab(row.line_ending, encoding)
        })
    }
}

impl RestoreWork {
    /// What became of each text, newest first, or why it is in no file. Texts
    /// left out were not tried.
    ///
    /// Nothing is written once the launch has given up, at `give_up_at`: the
    /// text stays in the journal, and its tab may be saving by then. No stamp
    /// is passed to a write: this runs while the app state is still being
    /// built, so no watcher exists yet to mistake it for somebody else's.
    fn run(self, give_up_at: Instant) -> Vec<Result<Landed, String>> {
        let is_awaited = || Instant::now() < give_up_at;
        let land = |write: &RecoveredWrite| {
            let landed = write.land_while(&is_awaited, None, None);
            landed
                .map(|landed| Landed::InItsFile(Box::new(landed)))
                .map_err(|e| e.to_string())
        };
        match self {
            Self::IntoItsFile(writes) => writes
                .iter()
                .map(|write| {
                    let is_there = lookup::symlink_metadata(write.target()).is_ok();
                    match jotra_core::recovery::plan_recovery(true, is_there) {
                        jotra_core::recovery::RecoveryPlan::Withhold => Ok(Landed::FileGone),
                        jotra_core::recovery::RecoveryPlan::Write => land(write),
                    }
                })
                .collect(),
            Self::IntoAFirstFile(writes) => {
                let mut landed: Vec<Result<Landed, String>> = Vec::new();
                for write in &writes {
                    if landed.iter().any(Result::is_err) {
                        break;
                    }
                    landed.push(land(write));
                }
                landed
            }
            Self::IntoCopies {
                notes_root,
                texts,
                extension,
            } => texts
                .iter()
                .map(|(path, text)| {
                    let path = path.as_deref();
                    restore_orphaned_text(&notes_root, path, text, extension, give_up_at)
                        .map(Landed::InACopy)
                })
                .collect(),
            Self::Refused(error) => vec![Err(error)],
        }
    }
}

/// Records what became of `note`'s texts, `landed` in the order of its entries,
/// or `None` when its file has not answered.
///
/// The newest text decides what the window is told of the note. In a file, it
/// is restored. In none, it goes to the note's tab ([`hand_to_tab`]), and the
/// older texts that reached no file stay released. Of a closed note, that is the
/// newest its tab opens again for, and the window is told nothing when there is
/// none ([`NoteToRestore::tab_shows`]). Text with no tab to go to gets a new one
/// each ([`open_tab_of_its_own`]).
///
/// A path named for a first file that was not made comes back off the row, as a
/// refused first save's does, so the next launch names one again rather than
/// reading it as a file somebody deleted.
fn settle_restore(
    store: &BufferStore,
    first_files: &FirstFiles<'_>,
    note: NoteToRestore,
    landed: Option<Vec<Result<Landed, String>>>,
    restored: &mut RestoredText,
) {
    let id = note.entries[0].buffer_id.clone();
    let has_answered = landed.is_some();
    if !has_answered {
        warn!(buffer_id = %id, "a file did not answer; its text stays in the journal");
    }
    let landed = landed.unwrap_or_default();
    if let Otherwise::ItsTabWithNoFile(first_file) = &note.otherwise {
        if !matches!(landed.first(), Some(Ok(_))) {
            give_up_first_file(store, &id, first_file, has_answered);
        }
    }
    let mut landed = landed.into_iter();
    let mut told: Option<RecoveredBuffer> = None;
    for entry in &note.entries {
        let copy = match landed.next() {
            Some(Ok(Landed::InItsFile(landing))) => {
                store.settle_recovered_write(&id, &landing);
                // Nothing is recorded for a file that was never read, so the
                // note's first save reads it rather than trusting a record
                // nobody took. The record of a tab that was handed text stands.
                let is_handed = told.as_ref().is_some_and(|told| told.not_saved);
                if let Some(state) = landing.text.disk_state().filter(|_| !is_handed) {
                    restored.disk_states.insert(id.clone(), state);
                }
                match landing.text {
                    RecoveredText::SetAside { copy, .. } => Some(copy),
                    RecoveredText::Restored(_) => None,
                }
            }
            Some(Ok(Landed::InACopy(copy))) => Some(copy),
            unwritten => {
                if let Some(Err(e)) = &unwritten {
                    warn!(buffer_id = %id, error = %e, "recovery write failed; the text stays in the journal");
                }
                let is_gone = matches!(unwritten, Some(Ok(Landed::FileGone)));
                if matches!(note.otherwise, Otherwise::ATabOfItsOwn) {
                    let (notes_root, extension) = (first_files.notes_root, first_files.extension);
                    let opened = open_tab_of_its_own(store, entry, notes_root, extension);
                    restored.recovered.extend(opened);
                } else if told.is_none() && note.tab_shows(entry) {
                    told = hand_to_tab(store, &note, entry, is_gone, restored);
                }
                continue;
            }
        };
        if let Err(e) = store.remove_unsaved_text_entry(entry.entry_id) {
            warn!(buffer_id = %id, error = %e, "a restored journal entry could not be cleared");
        }
        let told = told.get_or_insert_with(|| RecoveredBuffer {
            id: id.clone(),
            content: entry.text.clone(),
            ..RecoveredBuffer::default()
        });
        told.copies
            .extend(copy.map(|copy| copy.to_string_lossy().into_owned()));
    }
    restored.recovered.extend(told);
}

/// Takes the path named for a first file that was not made back off the row.
/// One something is at stays, as far as a folder that answers can tell.
fn give_up_first_file(store: &BufferStore, id: &str, first: &FirstFile, has_answered: bool) {
    let Some(path) = first.path.as_deref() else {
        return;
    };
    let given_back = match has_answered {
        true => store.detach_source_path_with_no_file(id, path),
        false => store.detach_source_path(id, path),
    };
    if let Err(e) = given_back {
        warn!(buffer_id = %id, error = %e, "a minted path could not be taken back");
    }
}

/// Hands `entry`, the newest text of `note` that its tab is to show, to that tab,
/// and answers it as the window takes it. `None` for a note with no tab to hand
/// it to.
///
/// The window puts the text into the tab before anything loads it: a tab that
/// came up empty, or showing its file, would hide that there is any. The tab of
/// a closed note opens for it, last in the row, because nothing else would show
/// it. The entry is the tab's again and stays until a save of the text lands
/// ([`BufferStore::offer_unsaved_text`]).
///
/// A file that `is_gone` was deleted, and the tab offers the ways out of that
/// (ADR-033 decision 15). One that is there and took no text, or did not
/// answer, is saved to as it was when the text was typed: the record the write
/// guard starts from is the bytes the text was typed over, so a file that has
/// changed since is not written over.
fn hand_to_tab(
    store: &BufferStore,
    note: &NoteToRestore,
    entry: &UnsavedText,
    is_gone: bool,
    restored: &mut RestoredText,
) -> Option<RecoveredBuffer> {
    let id = entry.buffer_id.as_str();
    if note.closed.is_some() {
        if let Err(e) = store.restore(id) {
            warn!(buffer_id = %id, error = %e, "a closed note could not be opened for its text");
            return None;
        }
    }
    let mut handed = RecoveredBuffer {
        id: id.to_string(),
        content: entry.text.clone(),
        ..RecoveredBuffer::default()
    };
    match &note.otherwise {
        Otherwise::ATabOfItsOwn | Otherwise::Nowhere => return None,
        Otherwise::ItsTabWithNoFile(first_file) => {
            handed.removed_on_disk = true;
            handed.unmade_file = Some(first_file.unmade.clone());
        }
        Otherwise::ItsTab if is_gone => handed.removed_on_disk = true,
        Otherwise::ItsTab => {
            handed.not_saved = true;
            let last_seen = last_seen_before(entry.typed_over);
            restored.disk_states.insert(id.to_string(), last_seen);
        }
    }
    info!(buffer_id = %id, "text that reached no file goes to its tab");
    if let Err(e) = store.offer_unsaved_text(entry) {
        warn!(buffer_id = %id, error = %e, "a journal entry handed to its tab could not be marked as the tab's");
    }
    Some(handed)
}

/// Opens a new tab for `entry`, text with no note to go back to that no folder
/// took a file for, and answers it as the window takes it. `None` when there is
/// no tab, and the text is then the next launch's.
///
/// The tab is a note whose first file could not be made, in `notes_root` with
/// `extension`, so it comes up under the bar that names the file and offers
/// Save As…, and its next save or launch gives it that file
/// ([`jotra_core::recovery::orphan_title`]).
pub(crate) fn open_tab_of_its_own(
    store: &BufferStore,
    entry: &UnsavedText,
    notes_root: &Path,
    extension: jotra_core::config::FileExtension,
) -> Option<RecoveredBuffer> {
    let now = chrono::Utc::now();
    let title = jotra_core::recovery::orphan_title(entry.path.as_deref(), now);
    let opened = jotra_core::buffer::manager::BufferManager::new()
        .create_buffer(Some(title))
        .map_err(|e| e.to_string())
        .and_then(|tab| {
            store
                .open_tab_for_unsaved_text(entry, &tab)
                .map_err(|e| e.to_string())
        });
    let tab = match opened {
        Ok(tab) => tab?,
        Err(e) => {
            warn!(buffer_id = %entry.buffer_id, error = %e, "text with no note got no tab; it stays in the journal");
            return None;
        }
    };
    info!(buffer_id = %tab.id, "text with no note that reached no file has a tab of its own");
    let path =
        crate::notes::free_note_path(notes_root, &tab.title, now, extension, &HashSet::new());
    Some(RecoveredBuffer {
        id: tab.id.clone(),
        content: entry.text.clone(),
        removed_on_disk: true,
        unmade_file: Some(unmade_file(notes_root, &path)),
        tab: Some(tab),
        ..RecoveredBuffer::default()
    })
}

/// Writes journaled text that has no row to a dated copy of its own (ADR-044
/// §3), and answers where.
///
/// Its note's row was deleted, or it was typed before its file opened, so there
/// is no tab to hand the text to and no line ending on record: the copy holds
/// the editor's text as it was kept. It goes beside the file the entry names
/// while that file is there, and to the notes folder otherwise, named for that
/// file, or for the day when the note never had one
/// ([`jotra_core::recovery::plan_orphan_recovery`]). It goes there too when the
/// file's folder takes no new one, and when the file has not answered in half
/// the time left until `give_up_at`. A dated copy never replaces a file, so
/// nothing on disk is read or overwritten.
pub(crate) fn restore_orphaned_text(
    notes_root: &Path,
    path: Option<&str>,
    text: &str,
    default_extension: jotra_core::config::FileExtension,
    give_up_at: Instant,
) -> Result<PathBuf, String> {
    let now = chrono::Utc::now();
    let file_is_there = path.is_some_and(|path| {
        let path = PathBuf::from(path);
        let half = give_up_at.saturating_duration_since(Instant::now()) / 2;
        let is_there = move || lookup::symlink_metadata(&path).is_ok();
        lookup::ask(Instant::now() + half, is_there).unwrap_or(false)
    });
    let file_name = path.and_then(|path| Path::new(path).file_name());
    let write = |beside: &Path| {
        if Instant::now() >= give_up_at {
            return Err("nobody waits for the file any more".to_string());
        }
        jotra_storage::guarded::write_recovered_copy(beside, text.as_bytes(), now, None)
            .map_err(|e| e.to_string())
    };
    let write_in_notes_folder = || match file_name {
        Some(name) => write(&notes_root.join(name)),
        None => write(&crate::notes::mint_note_path(
            notes_root,
            "",
            now,
            default_extension,
        )),
    };
    let copy = match (
        jotra_core::recovery::plan_orphan_recovery(file_is_there),
        path,
    ) {
        (jotra_core::recovery::OrphanPlan::BesideItsFile, Some(path)) => write(Path::new(path))
            .or_else(|e| {
                info!(error = %e, "a folder took no copy; the text goes to the notes folder");
                write_in_notes_folder()
            }),
        _ => write_in_notes_folder(),
    }?;
    info!(
        recovered = %file_name_only(&copy.to_string_lossy()),
        "text with no tab to go to was written to a file of its own"
    );
    Ok(copy)
}

/// The open tab a path is loaded in, read off the buffer rows, and the encoding
/// it reads its file in.
///
/// The one authority the chat pane accepts for a file outside the notes
/// folder: a path is reachable because a tab has it open, and the tab set is
/// what says so. One row list per attach or per apply, which is a click rather
/// than a keystroke.
///
/// A row holds the spelling its tab was opened under, so where its path leads
/// is asked of the disk, with the store let go and for [`OPEN_TABS_LIMIT`] at
/// most. A tab on a share that stopped answering is then on the path its row
/// names, and the tabs on other files are found without it.
pub struct OpenTabs<'a>(&'a AppState);

impl OpenTabs<'_> {
    /// Each open tab's id, with the path its row names.
    fn rows(&self) -> Vec<(String, String)> {
        let rows = self
            .0
            .lock_store()
            .list_by_status(jotra_core::buffer::document::BufferStatus::Active);
        rows.unwrap_or_default()
            .into_iter()
            .filter_map(|doc| Some((doc.id, doc.source_path?)))
            .collect()
    }

    /// Each open tab's id, with the file it is on, as
    /// [`crate::security::resolve_for_containment`] spells it.
    pub(crate) fn on_files(&self) -> Vec<(String, String)> {
        resolved(self.rows())
    }
}

/// `tabs` with every path resolved that answers in [`OPEN_TABS_LIMIT`].
fn resolved(tabs: Vec<(String, String)>) -> Vec<(String, String)> {
    let paths = tabs.iter().map(|(_, path)| path.clone()).collect();
    let led_to = lookup::ask_each(paths, Instant::now() + OPEN_TABS_LIMIT, |path: String| {
        crate::security::resolve_for_containment(Path::new(&path))
    });
    tabs.into_iter()
        .zip(led_to)
        .map(|((id, path), led_to)| (id, led_to.flatten().unwrap_or(path)))
        .collect()
}

impl OpenNotes for OpenTabs<'_> {
    /// `path` is one the caller has been through
    /// [`crate::security::resolve_for_containment`] with. Nearly every row
    /// holds its path in that spelling, so the rows are compared as they stand
    /// before the disk is asked about any of them.
    fn note_at(&self, path: &Path) -> Option<String> {
        let wanted = path.to_string_lossy();
        let on = |tabs: &[(String, String)]| {
            let found = tabs.iter().find(|(_, path)| *path == wanted);
            found.map(|(id, _)| id.clone())
        };
        let rows = self.rows();
        on(&rows).or_else(|| on(&resolved(rows)))
    }

    fn open_files(&self) -> Vec<PathBuf> {
        self.on_files()
            .into_iter()
            .map(|(_, path)| PathBuf::from(path))
            .collect()
    }

    /// The row's encoding, weighed against `bytes` as the tab's own read weighs
    /// it ([`jotra_storage::buffer_store::EncodingEvidence`]).
    fn encoding_of(&self, note_id: &str, bytes: &[u8]) -> Option<TextEncoding> {
        let (doc, evidence) = {
            let store = self.0.lock_store();
            (store.get(note_id).ok()?, store.encoding_evidence(note_id))
        };
        if doc.read_only {
            return None;
        }
        let changed = doc
            .source_path
            .as_deref()
            .and_then(|path| lookup::metadata(Path::new(path)).ok())
            .and_then(|metadata| metadata.modified().ok());
        Some(evidence.encoding_of(&doc, changed, bytes))
    }

    fn wrote(&self, note_id: &str, bytes: &[u8], encoding: TextEncoding) {
        let digest = jotra_core::hash::sha256_bytes(bytes);
        let known = KnownEncoding::of(bytes, digest, encoding);
        self.0.lock_store().remember_known_encoding(note_id, known);
    }
}

/// Re-blesses the source paths of every open tab, returning how many.
///
/// Blessing normally happens when a file is opened, in memory. Tabs outlive
/// the process, though, and a save writes the file the buffer came from, so a
/// restored tab has to carry its permission across the restart or the first
/// keystroke after a relaunch fails as an unauthorized write.
///
/// Closed tabs are not blessed: a file the person put away is not one the
/// webview may write, and reopening it from the history list blesses it again
/// ([`crate::commands::history::restore_buffer_inner`]).
///
/// The path the row holds is the one a save presents, and the disk is not
/// asked where it leads: no window is up yet. That path is blessed once the
/// tabs are listed
/// ([`crate::commands::buffer::list_active_buffers_inner`]).
pub fn bless_persisted_sources(store: &BufferStore, authorized_paths: &AuthorizedPaths) -> usize {
    let Ok(buffers) = store.list_by_status(jotra_core::buffer::document::BufferStatus::Active)
    else {
        return 0;
    };
    let mut hydrated = 0usize;
    for doc in buffers {
        let Some(source_path) = doc.source_path else {
            continue;
        };
        authorized_paths.record_blessed_source(source_path);
        hydrated += 1;
    }
    hydrated
}

/// Resolves the notes folder, creates it, and returns it canonicalised.
///
/// A folder the user chose can fail: it points at a file, it sits on a volume
/// that is not mounted, it is written relative to a working directory that
/// means nothing to a launched app, the OS denies it. None of that is a reason
/// to refuse to launch, so each source is tried in turn — `JOTRA_NOTES_DIR`,
/// then `config.notes.root`, then the default — and the first that can be
/// created wins. A bad environment variable therefore falls through to the
/// folder the user actually chose in Settings rather than skipping past it to
/// the default, which is the order the CLI resolves in
/// (`jotra_cli::resolve_notes_dir`).
///
/// The value that failed comes back as the second element for the Settings
/// surface to show. Only the default failing is fatal, which is the existing
/// startup-failure path.
///
/// A folder on a share that stopped answering is one that cannot be created:
/// it is given up once [`LAUNCH_ANSWER_LIMIT`] has passed, and the default one
/// after [`DEFAULT_FOLDER_LIMIT`].
pub fn resolve_and_create_notes_root(
    sources: jotra_core::notes::NotesRootSources<'_>,
    jotra_dir: &Path,
) -> Result<(PathBuf, Option<NotesRootFallback>), Box<dyn std::error::Error>> {
    resolve_notes_root_by(sources, jotra_dir, Instant::now() + LAUNCH_ANSWER_LIMIT)
}

/// [`resolve_and_create_notes_root`] for a launch that waits for the folders
/// before the default one until `deadline` ([`answer_by`]).
fn resolve_notes_root_by(
    sources: jotra_core::notes::NotesRootSources<'_>,
    jotra_dir: &Path,
    deadline: Instant,
) -> Result<(PathBuf, Option<NotesRootFallback>), Box<dyn std::error::Error>> {
    // Both spellings of the data folders. On macOS `jotra_dir` is `/var/...`
    // where the resolved path is `/private/var/...`, so a candidate is
    // compared against the form it shares a prefix with: as spelled before it
    // exists, canonical once it does.
    let canonical_jotra_dir =
        canonicalize_root(jotra_dir).unwrap_or_else(|_| jotra_dir.to_path_buf());
    let canonical_home = sources
        .home
        .map(|home| canonicalize_root(home).unwrap_or_else(|_| home.to_path_buf()));
    let guards = [
        DataFolderGuard {
            in_force: jotra_dir,
            home: sources.home,
        },
        DataFolderGuard {
            in_force: &canonical_jotra_dir,
            home: canonical_home.as_deref(),
        },
    ];
    let mut fallback: Option<NotesRootFallback> = None;

    for candidate in [sources.env_override, sources.configured] {
        let Some(chosen) = candidate.map(str::trim).filter(|value| !value.is_empty()) else {
            continue;
        };
        match usable_notes_root(chosen, sources.home, &guards, deadline) {
            Ok(root) => return Ok((root, fallback)),
            Err((reason, error)) => {
                warn!(
                    folder = chosen,
                    error, "notes folder unusable; trying the next one"
                );
                // The first source that failed is the one in effect, and the
                // one the Settings surface has to name.
                fallback.get_or_insert_with(|| NotesRootFallback {
                    from: chosen.to_string(),
                    reason,
                });
            }
        }
    }

    let default =
        jotra_core::notes::resolve_notes_root_from(jotra_core::notes::NotesRootSources {
            env_override: None,
            configured: None,
            ..sources
        })?;
    let root = create_and_canonicalize(&default, Instant::now() + DEFAULT_FOLDER_LIMIT).map_err(
        |error| jotra_core::startup::NotesFolderUnusable {
            folder: default,
            reason: error.to_string(),
        },
    )?;
    Ok((root, fallback))
}

/// The folder the versions an earlier build named by their place inside the
/// notes folder were kept for, which [`NoteHistoryStore::place_rows`] puts them
/// in.
///
/// It is the folder in use, `in_use`, except on a launch that fell back from
/// one that is not there: the versions are of that folder's files, and nothing
/// of it is read here. A folder turned down for holding Jotra's own data was
/// never one Jotra kept versions for.
fn folder_versions_were_kept_for(
    in_use: &Path,
    fallback: Option<&NotesRootFallback>,
    home: Option<&Path>,
) -> PathBuf {
    fallback
        .filter(|fallback| fallback.reason == NotesRootFallbackReason::Unusable)
        .and_then(|fallback| jotra_core::notes::resolve_notes_root(Some(&fallback.from), home).ok())
        .unwrap_or_else(|| in_use.to_path_buf())
}

/// Resolves, creates and canonicalises one configured notes folder, or says
/// why it cannot be the one.
///
/// The data folder is asked about twice: of the path as spelled, before
/// anything is created, so a folder holding Jotra's own data is never minted;
/// and of the canonical path once it exists, which is the comparison that is
/// true about folders rather than about spellings.
fn usable_notes_root(
    chosen: &str,
    home: Option<&Path>,
    guards: &[DataFolderGuard<'_>],
    deadline: Instant,
) -> Result<PathBuf, (NotesRootFallbackReason, String)> {
    let unusable = |error: String| (NotesRootFallbackReason::Unusable, error);
    let holds = || {
        (
            NotesRootFallbackReason::HoldsJotraData,
            "the folder holds Jotra's own data".to_string(),
        )
    };

    let root = jotra_core::notes::resolve_notes_root_from(jotra_core::notes::NotesRootSources {
        env_override: Some(chosen),
        configured: None,
        default_root: None,
        home,
    })
    .map_err(|e| unusable(e.to_string()))?;
    if holds_jotra_data(&root, guards) {
        return Err(holds());
    }

    let root = create_and_canonicalize(&root, deadline).map_err(|e| unusable(e.to_string()))?;
    if holds_jotra_data(&root, guards) {
        return Err(holds());
    }
    Ok(root)
}

/// Whether `root` may not be the notes folder because of where Jotra's data is.
///
/// `root` is passed as both the candidate and the folder in force: startup has
/// no notes folder yet to be moved out of, so the only question
/// [`jotra_core::notes::refuse_notes_root`] can answer here is the data-folder
/// one, and a candidate compared against itself asks exactly that. Every
/// spelling of the data folders is asked, because a candidate matches the
/// prefix of only the one it was written in.
fn holds_jotra_data(root: &Path, guards: &[DataFolderGuard<'_>]) -> bool {
    guards
        .iter()
        .any(|guard| jotra_core::notes::refuse_notes_root(root, root, *guard).is_some())
}

fn create_and_canonicalize(root: &Path, deadline: Instant) -> std::io::Result<PathBuf> {
    let root = root.to_path_buf();
    lookup::ask(answer_by(deadline), move || {
        lookup::about_to_ask(&root);
        std::fs::create_dir_all(&root)?;
        canonicalize_root(&root)
    })
    .unwrap_or_else(|| {
        Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "the folder does not answer",
        ))
    })
}

/// The folder at `path` resolved, or `None` when no folder is there.
fn mounted_folder(path: &Path) -> Option<PathBuf> {
    let root = canonicalize_root(path).ok()?;
    lookup::metadata(&root).ok()?.is_dir().then_some(root)
}

/// The data folder for this launch: the data-folder variable under either
/// name, then the home data folders (ADR-059 decision 3).
///
/// A variable lets several development instances run side by side without
/// sharing one index, and keeps their notes beside their own data.
pub(crate) fn locate_data_folder() -> Result<DataFolder, DataFolderError> {
    let variable =
        read_user_variable(UserVariable::DataDir, |name| std::env::var_os(name)).map(PathBuf::from);
    let home = dirs::home_dir();
    jotra_storage::data_folder::locate_data_folder(DataFolderSources {
        variable: variable.as_deref(),
        home: home.as_deref(),
    })
}

#[cfg(test)]
mod tests {
    // `canonicalize_root`, not `std::fs::canonicalize`: on Windows the latter
    // returns a `\\?\` prefix that every path the resolver hands back has been
    // stripped of, and the two never compare equal.
    use super::{
        as_launch_error, canonicalize_root, folder_versions_were_kept_for,
        resolve_and_create_notes_root, NotesRootFallback, NotesRootFallbackReason, StorageError,
    };
    use jotra_core::notes::NotesRootSources;
    use std::path::PathBuf;
    use tempfile::TempDir;

    #[test]
    fn a_database_from_a_newer_jotra_stops_the_launch_as_one() {
        let newer = StorageError::SchemaTooNew {
            db_version: 60,
            binary_version: 55,
        };
        let locked = std::io::Error::from(std::io::ErrorKind::PermissionDenied);

        assert!(as_launch_error(newer).is::<jotra_core::startup::DatabaseTooNew>());
        assert!(as_launch_error(StorageError::Io(locked)).is::<StorageError>());
    }

    #[test]
    fn versions_were_kept_for_the_folder_the_settings_name() {
        let home = TempDir::new().unwrap();
        let in_use = home.path().join("Jotra");
        let away = home.path().join("Away");
        let fell_back = |from: &str, reason| {
            folder_versions_were_kept_for(
                &in_use,
                Some(&NotesRootFallback {
                    from: from.to_string(),
                    reason,
                }),
                Some(home.path()),
            )
        };
        let unusable = NotesRootFallbackReason::Unusable;

        assert_eq!(
            folder_versions_were_kept_for(&in_use, None, Some(home.path())),
            in_use
        );
        assert_eq!(fell_back(&away.to_string_lossy(), unusable), away);
        assert_eq!(
            fell_back("~/Away", unusable),
            away,
            "a folder typed by hand is the one a launch would have used"
        );
        assert_eq!(fell_back("Away", unusable), in_use, "it names no folder");
        assert_eq!(
            fell_back(
                &away.to_string_lossy(),
                NotesRootFallbackReason::HoldsJotraData
            ),
            in_use
        );
    }

    #[test]
    fn configured_notes_folder_is_created_and_used() {
        let home = TempDir::new().unwrap();
        let chosen = home.path().join("Documents").join("Notes");

        let (root, fallback) = resolve_and_create_notes_root(
            NotesRootSources {
                env_override: None,
                configured: Some(&chosen.to_string_lossy()),
                default_root: None,
                home: Some(home.path()),
            },
            &jotra_dir(home.path()),
        )
        .unwrap();

        assert!(root.is_dir());
        assert_eq!(root, canonicalize_root(&chosen).unwrap());
        assert_eq!(fallback, None);
    }

    #[test]
    fn unusable_configured_notes_folder_falls_back_to_the_default() {
        let home = TempDir::new().unwrap();
        // A regular file where a folder would have to be: create_dir_all
        // cannot make a folder under it, on any platform.
        let blocked = home.path().join("not-a-folder");
        std::fs::write(&blocked, "x").unwrap();
        let chosen = blocked.join("Notes");

        let (root, fallback) = resolve_and_create_notes_root(
            NotesRootSources {
                env_override: None,
                configured: Some(&chosen.to_string_lossy()),
                default_root: None,
                home: Some(home.path()),
            },
            &jotra_dir(home.path()),
        )
        .unwrap();

        assert!(root.is_dir());
        assert_eq!(root, canonicalize_root(&home.path().join("Jotra")).unwrap());
        assert_eq!(
            fallback,
            Some(NotesRootFallback {
                from: chosen.to_string_lossy().into_owned(),
                reason: NotesRootFallbackReason::Unusable,
            })
        );
    }

    #[test]
    fn a_relative_env_override_falls_through_to_the_configured_folder() {
        // A path relative to nothing in particular is what a shell profile that
        // exported `JOTRA_NOTES_DIR=Jotra` leaves behind, and a launched app has
        // no working directory worth anchoring it to. The folder the user chose
        // in Settings is a better answer than the default, and it is the answer
        // the CLI gives (`jotra_cli::resolve_notes_dir`).
        let home = TempDir::new().unwrap();
        let chosen = home.path().join("Documents").join("Notes");

        let (root, fallback) = resolve_and_create_notes_root(
            NotesRootSources {
                env_override: Some("Jotra"),
                configured: Some(&chosen.to_string_lossy()),
                default_root: None,
                home: Some(home.path()),
            },
            &jotra_dir(home.path()),
        )
        .unwrap();

        assert_eq!(root, canonicalize_root(&chosen).unwrap());
        assert_eq!(
            fallback,
            Some(NotesRootFallback {
                from: "Jotra".to_string(),
                reason: NotesRootFallbackReason::Unusable,
            }),
            "the value that was skipped is named for Settings"
        );
        assert!(
            !home.path().join("Jotra").exists(),
            "the default was created"
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    fn a_configured_folder_that_does_not_answer_falls_back_to_the_default() {
        use jotra_core::notes::containment::lookup;
        use std::time::Instant;

        let home = TempDir::new().unwrap();
        let share = canonicalize_root(home.path()).unwrap().join("share");
        // A file, so nothing is made there once it answers.
        std::fs::write(&share, "x").unwrap();
        let chosen = share.join("Notes").to_string_lossy().into_owned();
        let stopped = lookup::stop_answering(&share);

        let (root, fallback) = super::resolve_notes_root_by(
            NotesRootSources {
                env_override: None,
                configured: Some(&chosen),
                default_root: None,
                home: Some(home.path()),
            },
            &jotra_dir(home.path()),
            Instant::now(),
        )
        .unwrap();

        assert_eq!(stopped.waiting(), 1, "the folder is still being asked");
        assert_eq!(root, canonicalize_root(&home.path().join("Jotra")).unwrap());
        assert_eq!(
            fallback,
            Some(NotesRootFallback {
                from: chosen,
                reason: NotesRootFallbackReason::Unusable,
            })
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    fn a_default_folder_that_is_slow_to_answer_is_waited_for() {
        use jotra_core::notes::containment::lookup;
        use std::time::Duration;

        let dir = TempDir::new().unwrap();
        let home = canonicalize_root(dir.path()).unwrap();
        let (share, default) = (home.join("share"), home.join("Jotra"));
        std::fs::write(&share, "x").unwrap();
        let chosen = share.join("Notes").to_string_lossy().into_owned();
        let _silent = lookup::stop_answering(&share);
        let asleep = lookup::stop_answering(&default);
        let waking = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            drop(asleep);
        });

        let (root, fallback) = resolve_and_create_notes_root(
            NotesRootSources {
                env_override: None,
                configured: Some(&chosen),
                default_root: None,
                home: Some(&home),
            },
            &jotra_dir(&home),
        )
        .expect("nothing is left to fall back to, so the launch waits for it");

        waking.join().unwrap();
        assert_eq!(root, default);
        assert_eq!(fallback.map(|fallback| fallback.from), Some(chosen));
    }

    #[test]
    fn a_relative_env_override_alone_falls_through_to_the_default() {
        let home = TempDir::new().unwrap();

        let (root, fallback) = resolve_and_create_notes_root(
            NotesRootSources {
                env_override: Some("Jotra"),
                configured: None,
                default_root: None,
                home: Some(home.path()),
            },
            &jotra_dir(home.path()),
        )
        .unwrap();

        assert_eq!(root, canonicalize_root(&home.path().join("Jotra")).unwrap());
        assert_eq!(
            fallback,
            Some(NotesRootFallback {
                from: "Jotra".to_string(),
                reason: NotesRootFallbackReason::Unusable,
            })
        );
    }

    #[test]
    fn unusable_default_notes_folder_is_a_startup_failure() {
        let home = TempDir::new().unwrap();
        std::fs::write(home.path().join("Jotra"), "x").unwrap();

        let result = resolve_and_create_notes_root(
            NotesRootSources {
                env_override: None,
                configured: None,
                default_root: None,
                home: Some(home.path()),
            },
            &jotra_dir(home.path()),
        );

        assert!(result.is_err(), "nothing is left to fall back to");
        let error = result.unwrap_err();
        let default = home.path().join("Jotra");
        assert!(
            error.to_string().starts_with(&*default.to_string_lossy()),
            "the folder is not named: {error}"
        );
        let told = jotra_core::startup::StartupFailure::of_app_state(
            error.as_ref(),
            &jotra_dir(home.path()),
            "20260901-101500",
        );
        assert_eq!(told.path, Some(default));
    }

    fn jotra_dir(home: &std::path::Path) -> PathBuf {
        home.join(".jotra")
    }

    #[test]
    fn an_env_override_inside_the_data_folder_falls_back_to_the_default() {
        let home = TempDir::new().unwrap();
        let archive = jotra_dir(home.path()).join("archive");
        std::fs::create_dir_all(&archive).unwrap();

        let (root, fallback) = resolve_and_create_notes_root(
            NotesRootSources {
                env_override: Some(&archive.to_string_lossy()),
                configured: None,
                default_root: None,
                home: Some(home.path()),
            },
            &jotra_dir(home.path()),
        )
        .unwrap();

        assert_eq!(root, canonicalize_root(&home.path().join("Jotra")).unwrap());
        assert_eq!(
            fallback,
            Some(NotesRootFallback {
                from: archive.to_string_lossy().into_owned(),
                reason: NotesRootFallbackReason::HoldsJotraData,
            })
        );
    }

    #[test]
    fn a_configured_folder_inside_the_data_folder_is_not_created() {
        let home = TempDir::new().unwrap();
        std::fs::create_dir_all(jotra_dir(home.path())).unwrap();
        let chosen = jotra_dir(home.path()).join("Notes");

        let (root, fallback) = resolve_and_create_notes_root(
            NotesRootSources {
                env_override: None,
                configured: Some(&chosen.to_string_lossy()),
                default_root: None,
                home: Some(home.path()),
            },
            &jotra_dir(home.path()),
        )
        .unwrap();

        assert_eq!(root, canonicalize_root(&home.path().join("Jotra")).unwrap());
        assert_eq!(
            fallback.map(|fallback| fallback.reason),
            Some(NotesRootFallbackReason::HoldsJotraData)
        );
        assert!(!chosen.exists(), "the folder was not created to be checked");
    }

    #[test]
    fn the_default_beside_the_database_is_kept_when_it_is_named_outright() {
        // The one folder inside the data folder that is allowed, reached
        // through the candidate branch rather than the default one: a dev
        // instance may name it in `JOTRA_NOTES_DIR` instead of leaning on the
        // default (`jotra_core::notes::refuse_notes_root`).
        let home = TempDir::new().unwrap();
        let data = home.path().join("dev-instance");
        std::fs::create_dir_all(&data).unwrap();
        let chosen = data.join("Jotra");

        let (root, fallback) = resolve_and_create_notes_root(
            NotesRootSources {
                env_override: Some(&chosen.to_string_lossy()),
                configured: None,
                default_root: Some(&chosen),
                home: Some(home.path()),
            },
            &data,
        )
        .unwrap();

        assert_eq!(root, canonicalize_root(&chosen).unwrap());
        assert_eq!(fallback, None);
    }

    #[test]
    fn the_default_beside_the_database_is_kept_when_the_data_folder_is_overridden() {
        let home = TempDir::new().unwrap();
        let data = home.path().join("dev-instance");
        std::fs::create_dir_all(&data).unwrap();
        let notes_default = data.join("Jotra");

        let (root, fallback) = resolve_and_create_notes_root(
            NotesRootSources {
                env_override: None,
                configured: None,
                default_root: Some(&notes_default),
                home: Some(home.path()),
            },
            &data,
        )
        .unwrap();

        assert_eq!(root, canonicalize_root(&data.join("Jotra")).unwrap());
        assert_eq!(fallback, None);
    }

    #[test]
    fn a_configured_folder_inside_the_other_home_data_folder_falls_back() {
        // Whichever home data folder is in force, the other one may hold an
        // index too, so neither can take the notes (ADR-059 decision 3).
        let home = TempDir::new().unwrap();
        let in_force = jotra_dir(home.path());
        let other = home.path().join(jotra_core::legacy_names::DATA_FOLDER);
        std::fs::create_dir_all(&other).unwrap();
        let chosen = other.join("Notes");

        let (root, fallback) = resolve_and_create_notes_root(
            NotesRootSources {
                env_override: None,
                configured: Some(&chosen.to_string_lossy()),
                default_root: None,
                home: Some(home.path()),
            },
            &in_force,
        )
        .unwrap();

        assert_eq!(
            root,
            canonicalize_root(&home.path().join(jotra_core::notes::DEFAULT_NOTES_FOLDER)).unwrap()
        );
        assert_eq!(
            fallback.map(|fallback| fallback.reason),
            Some(NotesRootFallbackReason::HoldsJotraData)
        );
        assert!(!chosen.exists(), "the folder was not created to be checked");
    }
}
