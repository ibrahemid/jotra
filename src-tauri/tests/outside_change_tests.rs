//! What another program does to a file that is open in a tab, and what the tab
//! is told: the folder above it renamed, its name changed only in case, the
//! file moved over another open one, put back as it was, written again while
//! its removal was still being looked into, or opened again after it was
//! deleted, and the three answers of the bar over a file whose encoding changed
//! (ADR-033, ADR-049).
//!
//! The app's own two watchers run over real folders with the deliveries handed
//! to them, so nothing here waits on the platform.

#[path = "support/app_state.rs"]
mod app_state;
#[path = "support/fed_watchers.rs"]
mod fed_watchers;

use app_state::AppStateBuilder;
use fed_watchers::{resolved, FedWatchers};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use jotra_core::buffer::document::{BufferDocument, BufferStatus};
use jotra_core::events::bus::JotraEvent;
use jotra_core::hash::comparison_digest_hex;
use jotra_core::notes::reload::ChangeChoice;
use jotra_core::text_encoding::TextEncoding;
use jotra_core::watcher::change_event::ExternalChange;
use jotra_storage::notes_index;
use jotra_tauri_lib::commands::buffer::{
    close_buffer_inner, list_active_buffers_inner, note_disk_state_inner,
    note_file_unchanged_inner, read_buffer_content_inner, reopen_with_encoding_inner,
    resolve_external_change_inner, save_buffer_content_inner, NoteDiskAnswer,
    ERR_FILE_CHANGED_ON_DISK, ERR_FILE_MISSING, ERR_FILE_REMOVED_ON_DISK, ERR_READ_FILE_MISSING,
    ERR_READ_NOT_IN_ENCODING, ERR_READ_NOT_UTF8,
};
use jotra_tauri_lib::commands::file::open_file_from_path;
use jotra_tauri_lib::commands::first_run::{auto_retitle_note_inner, RetitleOutcome};
use jotra_tauri_lib::commands::notes::new_note_in_folder_inner;
use jotra_tauri_lib::commands::preview::{preview_get_scripts_inner, preview_set_scripts_inner};
use jotra_tauri_lib::security::canonicalize_for_authorization;
use jotra_tauri_lib::state::{bless_persisted_sources, AppState};
use jotra_tauri_lib::watcher::handler::start_notes_watcher;
use jotra_tauri_lib::watcher::moves::FileTracking;
use jotra_tauri_lib::watcher::open_files::start_open_file_watcher;
use tempfile::TempDir;

/// One message a tab was given about its file.
#[derive(Debug, Clone, PartialEq)]
struct Told {
    id: String,
    change: ExternalChange,
    path: PathBuf,
    new_path: Option<PathBuf>,
    disk_hash: Option<String>,
}

impl Told {
    fn of(event: &JotraEvent) -> Option<Self> {
        match event {
            JotraEvent::BufferExternal {
                buffer_id,
                path,
                change,
                new_path,
                disk_hash,
                ..
            } => Some(Self {
                id: buffer_id.clone(),
                change: change.clone(),
                path: PathBuf::from(path),
                new_path: new_path.as_deref().map(PathBuf::from),
                disk_hash: disk_hash.clone(),
            }),
            _ => None,
        }
    }

    /// The message without the digest it carries.
    fn said(&self) -> (&str, ExternalChange, &Path, Option<&Path>) {
        (
            self.id.as_str(),
            self.change.clone(),
            self.path.as_path(),
            self.new_path.as_deref(),
        )
    }
}

/// An app with its two watchers, its notes folder, and a folder outside it.
struct Desk {
    _data: TempDir,
    _elsewhere: TempDir,
    state: Arc<AppState>,
    fed: FedWatchers,
    notes: PathBuf,
    outside: PathBuf,
}

impl Desk {
    fn new() -> Self {
        Self::launched_over(
            TempDir::new().expect("data folder"),
            TempDir::new().expect("a folder outside the notes folder"),
        )
    }

    /// The app quit and launched again over the same folders, its tabs listed
    /// the way the window lists them and none of them shown yet.
    fn relaunch(self) -> Self {
        self.relaunch_after(|| {})
    }

    /// [`Self::relaunch`], with `away` done while the app is not running.
    fn relaunch_after(self, away: impl FnOnce()) -> Self {
        let Self {
            _data: data,
            _elsewhere: elsewhere,
            state,
            fed,
            ..
        } = self;
        drop((fed, state));
        away();
        let desk = Self::launched_over(data, elsewhere);
        bless_persisted_sources(&desk.state.lock_store(), &desk.state.authorized_paths);
        list_active_buffers_inner(&desk.state).expect("the tabs are listed");
        desk
    }

    fn launched_over(data: TempDir, elsewhere: TempDir) -> Self {
        let state = Arc::new(
            AppStateBuilder::new(data.path())
                .shared_notes_index()
                .recorded_history()
                .build(),
        );
        let fed = FedWatchers::install(&state);
        Self {
            notes: resolved(&state.notes_root()),
            outside: resolved(elsewhere.path()),
            state,
            fed,
            _data: data,
            _elsewhere: elsewhere,
        }
    }

    /// Opens `path` holding `bytes` in a tab that reads it, and delivers the
    /// platform's report of that apart from what the test goes on to do.
    fn open(&mut self, path: &Path, bytes: &[u8]) -> String {
        let folder = path.parent().expect("a folder");
        std::fs::create_dir_all(folder).expect("make the folder");
        std::fs::write(path, bytes).expect("write the file");
        let id = self.open_as_it_is(path);
        read_buffer_content_inner(&self.state, &id).expect("the tab reads its file");
        self.settle(folder);
        id
    }

    /// [`Self::open`], for a file the person reopened in `encoding`.
    fn open_in(&mut self, path: &Path, bytes: &[u8], encoding: &str) -> String {
        std::fs::write(path, bytes).expect("write the file");
        let id = self.open_as_it_is(path);
        reopen_with_encoding_inner(&self.state, &id, encoding).expect("reopen in the encoding");
        self.read(&id).expect("the tab reads its file");
        self.settle(path.parent().expect("a folder"));
        id
    }

    fn open_as_it_is(&self, path: &Path) -> String {
        open_as_it_is(&self.state, path)
    }

    /// Opens a file in the folder the notes folder is in, which puts that
    /// folder under the open-file watcher, and answers the folder.
    fn open_beside_the_notes(&mut self) -> PathBuf {
        let above = self.notes.parent().expect("a folder above").to_path_buf();
        self.open(&above.join("beside.md"), b"beside the notes\n");
        assert!(self.fed.watches(&above));
        above
    }

    /// Delivers the report of `folder` as it stands, which says nothing new.
    fn settle(&mut self, folder: &Path) {
        let told = tabs_told(&self.fed.platform_reports(&[folder], &[]));
        assert_eq!(told, [], "what Jotra did itself was reported");
    }

    /// What the tabs hear when the platform names exactly `paths`.
    fn reports(&mut self, paths: &[&Path]) -> Vec<Told> {
        tabs_told(&self.fed.reports(paths))
    }

    /// What the tabs hear when nothing answers a held removal in time.
    fn holds_pass(&mut self) -> Vec<Told> {
        tabs_told(&self.fed.holds_pass())
    }

    /// Everything the app says to its tabs on its own from here on.
    fn listen(&self) -> Arc<Mutex<Vec<Told>>> {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let sink = heard.clone();
        self.state.event_bus.subscribe(move |event| {
            if let Some(told) = Told::of(event) {
                sink.lock().expect("heard").push(told);
            }
        });
        heard
    }

    fn row(&self, id: &str) -> BufferDocument {
        self.state
            .store
            .lock()
            .expect("store")
            .get(id)
            .expect("row")
    }

    /// The file the tab is on, as its row records it.
    fn file_of(&self, id: &str) -> PathBuf {
        PathBuf::from(self.row(id).source_path.expect("the tab has a file"))
    }

    fn encoding_of(&self, id: &str) -> String {
        self.row(id).encoding.expect("the row's encoding").label()
    }

    fn save(&self, id: &str, text: &str) -> Result<Option<String>, String> {
        save_buffer_content_inner(&self.state, id, text)
    }

    fn read(&self, id: &str) -> Result<String, String> {
        read_buffer_content_inner(&self.state, id)
            .map(|bytes| String::from_utf8(bytes).expect("the tab is given UTF-8"))
    }

    fn open_tabs_on(&self, path: &Path) -> Vec<String> {
        self.state
            .store
            .lock()
            .expect("store")
            .list_by_status(BufferStatus::Active)
            .expect("the open tabs")
            .into_iter()
            .filter(|doc| doc.source_path.as_deref().map(Path::new) == Some(path))
            .map(|doc| doc.id)
            .collect()
    }
}

/// The tab an open of the file at `path` answers with.
fn open_as_it_is(state: &AppState, path: &Path) -> String {
    let canonical = canonicalize_for_authorization(path).expect("canonical");
    state.authorized_paths.record_for_open(canonical.clone());
    open_file_from_path(state, &canonical)
        .expect("open")
        .doc
        .expect("the file opened")
        .id
}

fn tabs_told(events: &[JotraEvent]) -> Vec<Told> {
    events.iter().filter_map(Told::of).collect()
}

fn said(told: &[Told]) -> Vec<(&str, ExternalChange, &Path, Option<&Path>)> {
    told.iter().map(Told::said).collect()
}

/// Writes `bytes` the way a careful program does: beside the file, then
/// renamed over it.
fn rewrite(path: &Path, bytes: &[u8]) {
    let temp = path.with_extension("jotra-test-tmp");
    std::fs::write(&temp, bytes).expect("write beside");
    std::fs::rename(&temp, path).expect("rename over");
}

/// The dated copies an answer or a stopped save left in `folder`.
fn copies_in(folder: &Path) -> Vec<PathBuf> {
    let mut copies: Vec<PathBuf> = std::fs::read_dir(folder)
        .expect("list the folder")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| path.to_string_lossy().contains("(conflict "))
        .collect();
    copies.sort();
    copies
}

fn text_of(path: &Path) -> String {
    std::fs::read_to_string(path).expect("read the file")
}

/// `text` as a file in `encoding` holds it.
fn in_encoding(encoding: &str, text: &str) -> Vec<u8> {
    TextEncoding::from_label(encoding)
        .expect("an encoding")
        .encode(text)
        .expect("the encoding has the characters")
        .into_owned()
}

/// Whether the volume under `folder` keeps two names that differ only in case
/// as one file.
fn ignores_case(folder: &Path) -> bool {
    let probe = folder.join("case-probe");
    std::fs::write(&probe, b"").expect("write the probe");
    let ignores = folder.join("CASE-PROBE").exists();
    std::fs::remove_file(&probe).expect("remove the probe");
    ignores
}

/// Names the volume under `folder` keeps as they are given, each with one a
/// program can type for it and the volume takes for the same. macOS names what
/// was renamed, moved or deleted by the name that was typed, and Foundation
/// types every letter taken apart.
fn typed_otherwise(folder: &Path) -> Vec<(&'static str, &'static str)> {
    let names = [
        ("Caf\u{e9}", "Cafe\u{301}"),
        (
            "\u{623}\u{641}\u{643}\u{627}\u{631}",
            "\u{627}\u{654}\u{641}\u{643}\u{627}\u{631}",
        ),
        ("Plan", "plan"),
    ];
    names
        .into_iter()
        .filter(|(stored, typed)| {
            let probe = folder.join(format!("{stored}-probe"));
            std::fs::write(&probe, b"").expect("write the probe");
            let is_kept = resolved(&probe) == probe;
            let is_found = folder.join(format!("{typed}-probe")).exists();
            std::fs::remove_file(&probe).expect("remove the probe");
            is_kept && is_found
        })
        .collect()
}

// The folder above an open file is renamed.

#[test]
fn a_renamed_folder_in_the_notes_folder_takes_its_tab_along() {
    let mut desk = Desk::new();
    let (before, after) = (desk.notes.join("Projects"), desk.notes.join("Work"));
    let id = desk.open(&before.join("plan.md"), b"the plan\n");

    std::fs::rename(&before, &after).expect("rename the folder");
    let told = desk.reports(&[&before, &after]);

    assert_eq!(
        said(&told),
        [(
            id.as_str(),
            ExternalChange::Moved,
            before.join("plan.md").as_path(),
            Some(after.join("plan.md").as_path())
        )]
    );
    assert_eq!(
        told[0].disk_hash,
        Some(comparison_digest_hex(b"the plan\n"))
    );
    assert_eq!(desk.file_of(&id), after.join("plan.md"));
    assert!(
        note_file_unchanged_inner(&desk.state, &id),
        "the tab is on the file it read, so switching to it reads nothing"
    );
    desk.save(&id, "the plan, edited\n")
        .expect("the next save lands");
    assert_eq!(text_of(&after.join("plan.md")), "the plan, edited\n");
    assert!(!before.exists(), "the save put the old folder back");

    let keys = desk.state.notes_index.note_paths().expect("the index");
    assert!(
        keys.contains(&notes_index::index_key(&after.join("plan.md"))),
        "{keys:?}"
    );
    assert!(
        !keys.iter().any(|key| Path::new(key).starts_with(&before)),
        "{keys:?}"
    );
}

/// The open-file watcher hears of its own folder by the name that went, and by
/// nothing else, on macOS and Linux alike.
#[test]
fn a_renamed_folder_outside_the_notes_folder_takes_every_tab_in_it_along() {
    let mut desk = Desk::new();
    let (before, after) = (desk.outside.join("Projects"), desk.outside.join("Work"));
    let one = desk.open(&before.join("one.md"), b"one\n");
    let two = desk.open(&before.join("two.md"), b"two\n");
    assert!(desk.fed.watches(&before));

    std::fs::rename(&before, &after).expect("rename the folder");
    let mut told = desk.reports(&[&before]);
    told.sort_by(|left, right| left.path.cmp(&right.path));

    assert_eq!(
        said(&told),
        [
            (
                one.as_str(),
                ExternalChange::Moved,
                before.join("one.md").as_path(),
                Some(after.join("one.md").as_path())
            ),
            (
                two.as_str(),
                ExternalChange::Moved,
                before.join("two.md").as_path(),
                Some(after.join("two.md").as_path())
            ),
        ]
    );
    assert!(
        desk.fed.watches(&after) && !desk.fed.watches(&before),
        "the folder the files are in now is the one to watch"
    );
    desk.save(&one, "one, edited\n")
        .expect("the next save lands");
    assert_eq!(text_of(&after.join("one.md")), "one, edited\n");

    rewrite(&after.join("two.md"), b"two, by another program\n");
    let later = desk.reports(&[&after.join("two.md")]);
    assert_eq!(
        said(&later),
        [(
            two.as_str(),
            ExternalChange::Modified,
            after.join("two.md").as_path(),
            None
        )],
        "the tab still hears of its file at the new path"
    );
}

#[test]
fn a_rename_further_up_takes_the_tabs_at_every_depth_along() {
    let mut desk = Desk::new();
    let (before, after) = (desk.notes.join("Area"), desk.notes.join("Fields"));
    let deep = desk.open(&before.join("Projects").join("plan.md"), b"deep\n");
    let near = desk.open(&before.join("list.md"), b"near\n");
    let apart = desk.open(&desk.notes.join("apart.md"), b"apart\n");

    std::fs::rename(&before, &after).expect("rename the folder");
    let mut told = desk.reports(&[&before, &after]);
    told.sort_by(|left, right| left.path.cmp(&right.path));

    assert_eq!(
        said(&told),
        [
            (
                deep.as_str(),
                ExternalChange::Moved,
                before.join("Projects").join("plan.md").as_path(),
                Some(after.join("Projects").join("plan.md").as_path())
            ),
            (
                near.as_str(),
                ExternalChange::Moved,
                before.join("list.md").as_path(),
                Some(after.join("list.md").as_path())
            ),
        ]
    );
    assert_eq!(desk.file_of(&apart), desk.notes.join("apart.md"));
}

/// Nothing beside the old folder can answer for a folder that moved deeper, so
/// the folder the delivery names is where the file is looked for.
#[test]
fn a_folder_moved_into_another_is_followed_by_the_folder_the_delivery_names() {
    let mut desk = Desk::new();
    let before = desk.notes.join("Projects");
    let after = desk.notes.join("Archive").join("2026").join("Projects");
    let id = desk.open(&before.join("sub").join("plan.md"), b"the plan\n");
    std::fs::create_dir_all(after.parent().expect("a parent")).expect("make the archive");

    std::fs::rename(&before, &after).expect("move the folder");
    let told = desk.reports(&[&before, &after]);

    assert_eq!(
        said(&told),
        [(
            id.as_str(),
            ExternalChange::Moved,
            before.join("sub").join("plan.md").as_path(),
            Some(after.join("sub").join("plan.md").as_path())
        )]
    );
}

#[test]
fn a_folder_rename_whose_halves_come_in_two_deliveries_is_one_move() {
    let mut desk = Desk::new();
    let before = desk.notes.join("Projects");
    let after = desk.notes.join("Archive").join("2026").join("Projects");
    let id = desk.open(&before.join("plan.md"), b"the plan\n");
    std::fs::create_dir_all(after.parent().expect("a parent")).expect("make the archive");

    std::fs::rename(&before, &after).expect("move the folder");
    assert_eq!(
        desk.reports(&[&before]),
        [],
        "the other half may still be on its way"
    );
    assert!(desk.state.removal_holds.holds(&id));
    let told = desk.reports(&[&after]);

    assert_eq!(
        said(&told),
        [(
            id.as_str(),
            ExternalChange::Moved,
            before.join("plan.md").as_path(),
            Some(after.join("plan.md").as_path())
        )]
    );
    assert_eq!(desk.holds_pass(), []);
    assert_eq!(desk.file_of(&id), after.join("plan.md"));
}

#[test]
fn a_deleted_folder_takes_the_files_of_its_tabs_with_it() {
    let mut desk = Desk::new();
    let gone = desk.notes.join("Projects");
    let id = desk.open(&gone.join("plan.md"), b"the plan\n");
    // Another folder holding another file of the same name.
    let other = desk.notes.join("Work");
    std::fs::create_dir_all(&other).expect("make the other folder");
    std::fs::write(other.join("plan.md"), b"somebody else's plan\n").expect("write");

    std::fs::remove_dir_all(&gone).expect("delete the folder");
    assert_eq!(desk.reports(&[&gone, &other]), []);
    let told = desk.holds_pass();

    assert_eq!(
        said(&told),
        [(
            id.as_str(),
            ExternalChange::Removed,
            gone.join("plan.md").as_path(),
            None
        )]
    );
    assert!(desk.state.is_removed_on_disk(&id));
    let refused = desk.save(&id, "typed\n").expect_err("refused");
    assert!(refused.starts_with(ERR_FILE_REMOVED_ON_DISK), "{refused}");
    assert_eq!(text_of(&other.join("plan.md")), "somebody else's plan\n");
}

/// A folder that changed while its files stayed is no news about them.
#[test]
fn a_folder_the_delivery_names_says_nothing_about_files_still_in_it() {
    let mut desk = Desk::new();
    let folder = desk.notes.join("Projects");
    let id = desk.open(&folder.join("plan.md"), b"the plan\n");
    std::fs::write(folder.join("another.md"), b"new\n").expect("a new file beside it");

    assert_eq!(desk.reports(&[&folder]), []);
    assert_eq!(desk.holds_pass(), []);
    assert_eq!(desk.file_of(&id), folder.join("plan.md"));
}

/// A folder put back from the Trash is reported by its own path, and nothing
/// names the files in it.
#[test]
fn a_folder_put_back_gives_its_tab_the_file_again() {
    let mut desk = Desk::new();
    let folder = desk.notes.join("Projects");
    let path = folder.join("plan.md");
    let id = desk.open(&path, b"the plan\n");
    let trash = desk.outside.join("Projects");
    std::fs::rename(&folder, &trash).expect("move the folder to the trash");
    assert_eq!(desk.reports(&[&folder]), []);
    assert_eq!(desk.holds_pass().len(), 1);
    assert!(desk.state.is_removed_on_disk(&id));

    std::fs::rename(&trash, &folder).expect("put the folder back");
    let told = desk.reports(&[&folder]);

    assert_eq!(
        said(&told),
        [(id.as_str(), ExternalChange::Modified, path.as_path(), None)]
    );
    assert!(!desk.state.is_removed_on_disk(&id));
    desk.save(&id, "the plan, edited\n")
        .expect("the next save lands");
    assert_eq!(text_of(&path), "the plan, edited\n");
}

#[test]
fn a_folder_swapped_for_another_tells_its_tab_what_the_file_holds_now() {
    let mut desk = Desk::new();
    let folder = desk.notes.join("Projects");
    let path = folder.join("plan.md");
    let id = desk.open(&path, b"the plan\n");
    let incoming = desk.outside.join("incoming");
    std::fs::create_dir(&incoming).expect("make the other folder");
    std::fs::write(incoming.join("plan.md"), b"another plan\n").expect("write");

    std::fs::rename(&folder, desk.outside.join("aside")).expect("set the folder aside");
    std::fs::rename(&incoming, &folder).expect("move the other one in");
    let told = desk.reports(&[&folder]);

    assert_eq!(
        said(&told),
        [(id.as_str(), ExternalChange::Modified, path.as_path(), None)]
    );
    assert_eq!(
        told[0].disk_hash,
        Some(comparison_digest_hex(b"another plan\n"))
    );
    assert_eq!(desk.holds_pass(), []);
    assert_eq!(desk.read(&id).expect("the reload"), "another plan\n");
}

/// Windows reports nothing when a folder being watched is itself renamed, and
/// no platform reports a rename further up, so the tab finds its file when it
/// asks for it.
#[test]
fn a_tab_switched_back_to_follows_a_folder_rename_nothing_reported() {
    let mut desk = Desk::new();
    let (before, after) = (desk.outside.join("Projects"), desk.outside.join("Work"));
    let id = desk.open(&before.join("plan.md"), b"the plan\n");
    let heard = desk.listen();

    std::fs::rename(&before, &after).expect("rename the folder");

    assert!(
        note_file_unchanged_inner(&desk.state, &id),
        "the file is the one the tab read, at another path"
    );
    assert_eq!(
        said(&heard.lock().expect("heard")),
        [(
            id.as_str(),
            ExternalChange::Moved,
            before.join("plan.md").as_path(),
            Some(after.join("plan.md").as_path())
        )]
    );
    assert_eq!(desk.file_of(&id), after.join("plan.md"));
    assert_eq!(desk.read(&id).expect("the read"), "the plan\n");
    assert_eq!(heard.lock().expect("heard").len(), 1, "told once");
    assert!(desk.fed.watches(&after));
}

#[test]
fn every_way_a_tab_reaches_its_file_follows_a_folder_rename_nothing_reported() {
    /// One way a tab reaches its file.
    type Reach = fn(&Desk, &str);
    let ways: [(&str, Reach); 4] = [
        ("read", |desk, id| {
            assert_eq!(desk.read(id).expect("the read"), "the plan\n");
        }),
        ("save", |desk, id| {
            desk.save(id, "the plan, edited\n").expect("the save");
        }),
        ("answer", |desk, id| {
            resolve_external_change_inner(&desk.state, id, ChangeChoice::KeepMine, "mine\n")
                .expect("the answer");
        }),
        ("disk state", |desk, id| {
            let answer = note_disk_state_inner(&desk.state, id).expect("the state");
            assert!(
                matches!(answer, NoteDiskAnswer::Described { .. }),
                "{answer:?}"
            );
        }),
    ];
    for (way, reach) in ways {
        let mut desk = Desk::new();
        let root = desk.outside.join("Client");
        let (before, after) = (root.join("Area"), root.join("Fields"));
        let path = before.join("Projects").join("plan.md");
        let id = desk.open(&path, b"the plan\n");
        let heard = desk.listen();

        std::fs::rename(&before, &after).expect("rename the folder above");
        reach(&desk, &id);

        let moved_to = after.join("Projects").join("plan.md");
        assert_eq!(desk.file_of(&id), moved_to, "{way}");
        assert_eq!(
            said(&heard.lock().expect("heard")),
            [(
                id.as_str(),
                ExternalChange::Moved,
                path.as_path(),
                Some(moved_to.as_path())
            )],
            "{way}"
        );
        assert!(!before.exists(), "{way} put the old folder back");
    }
}

#[test]
fn a_tab_whose_folder_was_renamed_finds_its_file_open_in_another_tab() {
    let mut desk = Desk::new();
    let (before, after) = (desk.outside.join("Projects"), desk.outside.join("Work"));
    let (from, to) = (before.join("plan.md"), after.join("plan.md"));
    let left = desk.open(&from, b"the plan\n");
    std::fs::rename(&before, &after).expect("rename the folder");
    let kept = desk.open_as_it_is(&to);
    assert_ne!(kept, left);
    let heard = desk.listen();

    assert!(!note_file_unchanged_inner(&desk.state, &left));

    assert_eq!(
        said(&heard.lock().expect("heard")),
        [(
            left.as_str(),
            ExternalChange::Removed,
            from.as_path(),
            Some(to.as_path())
        )]
    );
    assert_eq!(desk.open_tabs_on(&to), [kept]);
    let refused = desk.save(&left, "typed\n").expect_err("refused");
    assert!(refused.starts_with(ERR_FILE_REMOVED_ON_DISK), "{refused}");
    assert_eq!(text_of(&to), "the plan\n");
}

/// Long enough for a loaded machine; only a failing run waits it out.
const DELIVERY_BOUND: Duration = Duration::from_secs(15);

/// The next message that says `change` to tab `id`.
fn next_told(heard: &mpsc::Receiver<Told>, id: &str, change: ExternalChange) -> Option<Told> {
    let deadline = Instant::now() + DELIVERY_BOUND;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match heard.recv_timeout(left) {
            Ok(told) if told.id == id && told.change == change => return Some(told),
            Ok(_) => {}
            Err(_) => return None,
        }
    }
    None
}

/// The one test here that runs the platform's watchers: what they name when a
/// folder is renamed is what the deliveries above stand in for. Windows names
/// nothing when that folder is the one being watched, and there the tab asks.
/// macOS names a folder in the notes folder as its old name was typed. Delivery
/// lags on a loaded machine, so what was not heard is done again.
#[test]
fn the_platform_watchers_take_a_tab_along_with_its_renamed_folder() {
    let data = TempDir::new().expect("data folder");
    let elsewhere = TempDir::new().expect("a folder outside the notes folder");
    let state = Arc::new(
        AppStateBuilder::new(data.path())
            .shared_notes_index()
            .build(),
    );
    let (tx, heard) = mpsc::channel();
    state.event_bus.subscribe(move |event| {
        if let Some(told) = Told::of(event) {
            let _ = tx.send(told);
        }
    });
    *state.file_tracking.lock().expect("tracking slot") = Some(FileTracking::of_state(&state));
    let open_files = start_open_file_watcher(
        state.event_bus.clone(),
        state.watcher_ignore.clone(),
        &state.notes_root(),
        state.file_tracking(),
    )
    .expect("start the open file watcher");
    *state.open_file_watcher.lock().expect("watcher slot") = Some(open_files);
    let notes = start_notes_watcher(
        state.event_bus.clone(),
        state.notes_root(),
        state.watcher_ignore.clone(),
        state.open_notes(),
        state.file_tracking(),
    )
    .expect("start the notes watcher");
    *state.notes_watcher.lock().expect("notes watcher slot") = Some(notes);

    let (notes, outside) = (resolved(&state.notes_root()), resolved(elsewhere.path()));
    let mut renames = vec![
        (&notes, "Projects", "Projects", true),
        (&outside, "Projects", "Projects", !cfg!(windows)),
    ];
    let respelled = typed_otherwise(&outside);
    if let Some((stored, typed)) = respelled.first().filter(|_| cfg!(target_os = "macos")) {
        renames.push((&notes, stored, typed, true));
    }
    for (round, (root, stored, typed, is_named)) in renames.into_iter().enumerate() {
        let (before, after) = (root.join(stored), root.join(format!("Work {round}")));
        let (from, to) = (before.join("plan.md"), after.join("plan.md"));
        std::fs::create_dir(&before).expect("make the folder");
        std::fs::write(&from, b"the plan\n").expect("write the file");
        let id = open_as_it_is(&state, &from);
        read_buffer_content_inner(&state, &id).expect("the tab reads its file");
        // A rewrite that is heard says the folder is being watched by now.
        let is_watched = (0..4).any(|take| {
            rewrite(&from, format!("the plan, take {take}\n").as_bytes());
            next_told(&heard, &id, ExternalChange::Modified).is_some()
        });
        assert!(is_watched, "no rewrite in {} was heard", before.display());
        read_buffer_content_inner(&state, &id).expect("the tab takes the rewrite");

        let told = (0..4).find_map(|_| {
            std::fs::rename(root.join(typed), &after).expect("rename the folder");
            if !is_named {
                note_file_unchanged_inner(&state, &id);
            }
            let told = next_told(&heard, &id, ExternalChange::Moved);
            if told.is_none() {
                std::fs::rename(&after, &before).expect("give the folder its name back");
            }
            told
        });

        let told = told.unwrap_or_else(|| panic!("no rename of {} was heard", before.display()));
        assert_eq!(told.path, from);
        assert_eq!(told.new_path, Some(to.clone()));
        let row = state.store.lock().expect("store").get(&id).expect("row");
        assert_eq!(row.source_path.map(PathBuf::from), Some(to));
    }
}

/// Nothing here says whether the folder was deleted or is on a disk that went,
/// so the tab is told what its save met and is not taken off its file.
#[test]
fn a_folder_that_is_found_nowhere_leaves_the_tab_on_its_path() {
    let mut desk = Desk::new();
    let folder = desk.outside.join("Projects");
    let id = desk.open(&folder.join("plan.md"), b"the plan\n");
    let heard = desk.listen();

    std::fs::remove_dir_all(&folder).expect("delete the folder");

    let refused = desk.save(&id, "typed\n").expect_err("nowhere to save");
    assert!(refused.starts_with(ERR_FILE_MISSING), "{refused}");
    assert_eq!(desk.file_of(&id), folder.join("plan.md"));
    assert!(!desk.state.is_removed_on_disk(&id));
    assert_eq!(*heard.lock().expect("heard"), []);
}

/// A file that is gone from a folder that is still there was deleted or moved
/// by somebody, and only a watcher says which.
#[test]
fn a_file_gone_from_a_folder_that_is_there_is_not_looked_for_by_a_save() {
    let mut desk = Desk::new();
    let path = desk.outside.join("plan.md");
    let id = desk.open(&path, b"the plan\n");
    let heard = desk.listen();
    std::fs::rename(&path, desk.outside.join("renamed.md")).expect("rename the file");

    assert!(!note_file_unchanged_inner(&desk.state, &id));

    assert_eq!(*heard.lock().expect("heard"), []);
    assert_eq!(desk.file_of(&id), path);
}

// A file edited on its way to another path.

/// The tab of a file that was renamed and edited hears both, in that order, and
/// shows the edit at the new path.
fn assert_moved_and_edited(desk: &Desk, told: &[Told], id: &str, from: &Path, to: &Path) {
    assert_eq!(
        said(told),
        [
            (id, ExternalChange::Moved, from, Some(to)),
            (id, ExternalChange::Modified, to, None),
        ]
    );
    let edited = text_of(to);
    assert_eq!(
        told[1].disk_hash,
        Some(comparison_digest_hex(edited.as_bytes()))
    );
    assert_eq!(desk.read(id).expect("the reload"), edited);
    desk.save(id, "typed after the reload\n")
        .expect("the next save lands");
    assert_eq!(text_of(to), "typed after the reload\n");
}

#[test]
fn a_rename_and_an_edit_in_one_delivery_both_reach_the_tab() {
    let mut desk = Desk::new();
    for root in [desk.notes.clone(), desk.outside.clone()] {
        for (before, after, inside) in [
            ("draft.md", "final.md", None),
            ("Projects", "Work", Some("plan.md")),
        ] {
            let (before, after) = (root.join(before), root.join(after));
            let file_at = |renamed: &Path| match inside {
                Some(name) => renamed.join(name),
                None => renamed.to_path_buf(),
            };
            let (from, to) = (file_at(&before), file_at(&after));
            let id = desk.open(&from, b"the plan\n");

            std::fs::rename(&before, &after).expect("rename");
            std::fs::write(&to, b"the plan, and more\n").expect("edit it");
            let told = desk.reports(&[&before, &after, &to]);

            assert_moved_and_edited(&desk, &told, &id, &from, &to);
        }
    }
}

/// Windows goes on naming the files of a renamed folder by the name it had.
#[test]
fn an_edit_named_by_the_path_its_folder_had_reaches_the_tab() {
    let mut desk = Desk::new();
    for root in [desk.outside.clone(), desk.notes.clone()] {
        let (before, after) = (root.join("Projects"), root.join("Work"));
        let (from, to) = (before.join("plan.md"), after.join("plan.md"));
        let id = desk.open(&from, b"the plan\n");

        std::fs::rename(&before, &after).expect("rename the folder");
        std::fs::write(&to, b"the plan, and more\n").expect("edit it");
        let told = desk.reports(&[&from]);

        assert_moved_and_edited(&desk, &told, &id, &from, &to);
    }
}

#[test]
fn an_edit_that_comes_with_the_second_half_of_a_rename_reaches_the_tab() {
    let mut desk = Desk::new();
    let before = desk.notes.join("Projects");
    let after = desk.notes.join("Archive").join("2026").join("Projects");
    let (from, to) = (before.join("plan.md"), after.join("plan.md"));
    let id = desk.open(&from, b"the plan\n");
    std::fs::create_dir_all(after.parent().expect("a parent")).expect("make the archive");

    std::fs::rename(&before, &after).expect("move the folder");
    assert_eq!(desk.reports(&[&before]), []);
    std::fs::write(&to, b"the plan, and more\n").expect("edit it");
    let told = desk.reports(&[&after]);

    assert_moved_and_edited(&desk, &told, &id, &from, &to);
}

// A note that moved on while a watcher was still holding its removal.

/// Windows names a folder when an entry in it changes, so the watcher of the
/// folder above the notes folder looks at every open note.
#[test]
fn a_note_moved_inside_the_notes_folder_is_not_called_deleted_from_above() {
    let mut desk = Desk::new();
    desk.open_beside_the_notes();
    let notes = desk.notes.clone();
    let (from, to) = (notes.join("plan.md"), notes.join("Archive").join("plan.md"));
    let id = desk.open(&from, b"the plan\n");
    std::fs::create_dir(notes.join("Archive")).expect("make the archive");

    std::fs::rename(&from, &to).expect("move the note");
    assert_eq!(tabs_told(&desk.fed.open_files_hear(&[&notes])), []);
    let told = tabs_told(&desk.fed.notes_hear(&[&from, &to]));
    assert_eq!(
        said(&told),
        [(
            id.as_str(),
            ExternalChange::Moved,
            from.as_path(),
            Some(to.as_path())
        )]
    );

    assert_eq!(desk.holds_pass(), []);
    assert!(!desk.state.is_removed_on_disk(&id));
    desk.save(&id, "the plan, edited\n")
        .expect("the next save lands");
    assert_eq!(text_of(&to), "the plan, edited\n");
}

/// Another program deletes a note by moving it into a trash it keeps in the
/// folder, by itself or with the folder it is in.
#[test]
fn a_note_put_in_a_trash_inside_the_notes_folder_is_deleted_and_not_followed() {
    for (trash, folder) in [(".trash", false), (".stversions", false), (".trash", true)] {
        let mut desk = Desk::new();
        let (projects, trash) = (desk.notes.join("Projects"), desk.notes.join(trash));
        let from = projects.join("plan.md");
        let id = desk.open(&from, b"the plan\n");
        std::fs::create_dir(&trash).expect("make the trash");

        let (left, to) = if folder {
            (projects.clone(), trash.join("Projects"))
        } else {
            (from.clone(), trash.join("plan.md"))
        };
        std::fs::rename(&left, &to).expect("throw it away");
        let mut told = desk.reports(&[&left, &to]);
        told.extend(desk.holds_pass());

        assert_eq!(
            said(&told),
            [(id.as_str(), ExternalChange::Removed, from.as_path(), None)],
            "{}",
            to.display()
        );
        assert_eq!(desk.file_of(&id), from);
        assert!(desk.state.is_removed_on_disk(&id));
        desk.save(&id, "the plan, edited\n")
            .expect_err("nothing is written until the person asks");
    }
}

/// The notes watcher hears a note leave its folder and never where it went.
#[test]
fn a_note_moved_out_of_the_notes_folder_is_not_called_deleted_from_inside() {
    let mut desk = Desk::new();
    let above = desk.open_beside_the_notes();
    let notes = desk.notes.clone();
    let (from, to) = (notes.join("plan.md"), above.join("plan.md"));
    let id = desk.open(&from, b"the plan\n");

    std::fs::rename(&from, &to).expect("move the note out");
    assert_eq!(tabs_told(&desk.fed.notes_hear(&[&from])), []);
    let told = tabs_told(&desk.fed.open_files_hear(&[&to, &notes]));
    assert_eq!(
        said(&told),
        [(
            id.as_str(),
            ExternalChange::Moved,
            from.as_path(),
            Some(to.as_path())
        )]
    );

    assert_eq!(desk.holds_pass(), []);
    assert!(!desk.state.is_removed_on_disk(&id));
    desk.save(&id, "the plan, edited\n")
        .expect("the next save lands");
    assert_eq!(text_of(&to), "the plan, edited\n");
}

/// The deletion its tab hears of is the one at the path the note was last on.
#[test]
fn a_note_moved_and_then_deleted_is_called_deleted_where_it_was_last() {
    let mut desk = Desk::new();
    desk.open_beside_the_notes();
    let notes = desk.notes.clone();
    let (from, to) = (notes.join("plan.md"), notes.join("Archive").join("plan.md"));
    let id = desk.open(&from, b"the plan\n");
    std::fs::create_dir(notes.join("Archive")).expect("make the archive");

    std::fs::rename(&from, &to).expect("move the note");
    assert_eq!(tabs_told(&desk.fed.open_files_hear(&[&notes])), []);
    desk.fed.notes_hear(&[&from, &to]);
    assert_eq!(desk.file_of(&id), to);
    std::fs::remove_file(&to).expect("delete");
    assert_eq!(tabs_told(&desk.fed.notes_hear(&[&to])), []);
    let told = desk.holds_pass();

    assert_eq!(
        said(&told),
        [(id.as_str(), ExternalChange::Removed, to.as_path(), None)]
    );
    assert!(desk.state.is_removed_on_disk(&id));
}

#[test]
fn a_tab_closed_before_its_files_removal_is_settled_is_told_nothing() {
    let mut desk = Desk::new();
    let path = desk.outside.join("plan.md");
    let id = desk.open(&path, b"the plan\n");
    std::fs::remove_file(&path).expect("delete");
    assert_eq!(desk.reports(&[&path]), []);

    close_buffer_inner(&desk.state, &id).expect("close the tab");

    assert_eq!(desk.holds_pass(), []);
}

/// One watcher can follow the file between the other's last look for it and the
/// mark that look ends in.
#[test]
fn a_removal_is_not_recorded_on_a_tab_that_followed_its_file() {
    let mut desk = Desk::new();
    let (from, to) = (
        desk.outside.join("plan.md"),
        desk.outside.join("the plan.md"),
    );
    let id = desk.open(&from, b"the plan\n");
    std::fs::rename(&from, &to).expect("rename the file");
    desk.reports(&[&from, &to]);
    assert_eq!(desk.file_of(&id), to);

    let files = FileTracking::of_state(&desk.state).files;
    assert!(!files.note_file_removed(&id, &from));

    assert!(!desk.state.is_removed_on_disk(&id));
    desk.save(&id, "the plan, edited\n")
        .expect("the next save lands");
    assert_eq!(text_of(&to), "the plan, edited\n");
}

/// A note in a notes folder that is a link is named through the link, which
/// leads nowhere once the folder behind it is gone.
#[cfg(unix)]
#[test]
fn a_file_named_through_a_link_that_leads_nowhere_by_now_is_called_deleted() {
    let mut desk = Desk::new();
    let (folder, link) = (desk.outside.join("Notes"), desk.outside.join("linked"));
    let path = folder.join("plan.md");
    let id = desk.open(&path, b"the plan\n");
    std::os::unix::fs::symlink(&folder, &link).expect("link to the folder");
    let through_link = link.join("plan.md");
    let moved = jotra_storage::buffer_store::MovedFile::between(
        &desk.state.notes_root(),
        Some(&path),
        &through_link,
    );
    desk.state
        .lock_store()
        .move_to_file(
            &id,
            through_link.to_str().expect("utf-8"),
            "plan.md",
            &moved,
            "the plan\n",
        )
        .expect("name the file through the link");

    std::fs::remove_dir_all(&folder).expect("delete the folder");
    assert_eq!(desk.reports(&[&folder]), []);
    let told = desk.holds_pass();

    assert_eq!(
        said(&told),
        [(id.as_str(), ExternalChange::Removed, path.as_path(), None)]
    );
    assert!(desk.state.is_removed_on_disk(&id));
}

// A rename that changes only the case of a name.

#[test]
fn a_rename_that_changes_only_case_is_followed() {
    let mut desk = Desk::new();
    if !ignores_case(&desk.outside) {
        return;
    }
    let (before, after) = (desk.outside.join("note.md"), desk.outside.join("Note.md"));
    let id = desk.open(&before, b"a note\n");

    std::fs::rename(&before, &after).expect("rename to another case");
    let told = desk.reports(&[&before, &after]);

    assert_eq!(
        said(&told),
        [(
            id.as_str(),
            ExternalChange::Moved,
            before.as_path(),
            Some(after.as_path())
        )]
    );
    assert_eq!(desk.file_of(&id), after);

    rewrite(&after, b"rewritten by another program\n");
    let later = desk.reports(&[&after]);
    assert_eq!(
        said(&later),
        [(id.as_str(), ExternalChange::Modified, after.as_path(), None)],
        "the tab still hears of its file under the new spelling"
    );
}

#[test]
fn a_rename_that_changes_only_case_leaves_one_name_in_the_index() {
    let mut desk = Desk::new();
    if !ignores_case(&desk.notes) {
        return;
    }
    let (before, after) = (desk.notes.join("note.md"), desk.notes.join("Note.md"));
    let id = desk.open(&before, b"# A note\n");
    desk.save(&id, "# A note, edited\n").expect("save");
    jotra_tauri_lib::commands::buffer::reindex_settled_buffer(&desk.state, &id);
    desk.settle(&desk.notes.clone());

    std::fs::rename(&before, &after).expect("rename to another case");
    let told = desk.reports(&[&after]);

    assert_eq!(
        said(&told),
        [(
            id.as_str(),
            ExternalChange::Moved,
            before.as_path(),
            Some(after.as_path())
        )]
    );
    assert_eq!(
        desk.state.notes_index.note_paths().expect("the index"),
        [after.to_string_lossy().into_owned()],
        "the old spelling is no note any more"
    );
}

#[test]
fn a_file_renamed_to_another_case_and_rewritten_tells_its_tab_both() {
    let mut desk = Desk::new();
    if !ignores_case(&desk.notes) {
        return;
    }
    for folder in [desk.notes.clone(), desk.outside.clone()] {
        let (before, after) = (folder.join("draft.md"), folder.join("Draft.md"));
        let id = desk.open(&before, b"a draft\n");

        std::fs::rename(&before, &after).expect("rename to another case");
        std::fs::write(&after, b"a draft, rewritten\n").expect("rewrite");
        let told = desk.reports(&[&before, &after]);

        assert_eq!(
            said(&told),
            [
                (
                    id.as_str(),
                    ExternalChange::Moved,
                    before.as_path(),
                    Some(after.as_path())
                ),
                (id.as_str(), ExternalChange::Modified, after.as_path(), None),
            ]
        );
    }
}

/// An open of the new name before any watcher has said so finds no tab on it.
#[test]
fn a_file_renamed_to_another_case_and_opened_again_is_left_to_one_tab() {
    let mut desk = Desk::new();
    if !ignores_case(&desk.outside) {
        return;
    }
    let (before, after) = (desk.outside.join("note.md"), desk.outside.join("Note.md"));
    let left = desk.open(&before, b"a note\n");
    std::fs::rename(&before, &after).expect("rename to another case");
    let kept = desk.open_as_it_is(&after);
    desk.read(&kept).expect("the tab reads its file");

    let told = desk.reports(&[&before, &after]);

    assert_eq!(
        said(&told),
        [(
            left.as_str(),
            ExternalChange::Removed,
            before.as_path(),
            Some(after.as_path())
        )]
    );
    assert!(desk.state.is_removed_on_disk(&left));
    assert_eq!(desk.open_tabs_on(&after), [kept]);
}

#[test]
fn a_folder_renamed_to_another_case_takes_its_tab_along() {
    let mut desk = Desk::new();
    if !ignores_case(&desk.notes) {
        return;
    }
    for root in [desk.notes.clone(), desk.outside.clone()] {
        let (before, after) = (root.join("projects"), root.join("Projects"));
        let id = desk.open(&before.join("plan.md"), b"the plan\n");

        std::fs::rename(&before, &after).expect("rename to another case");
        let told = desk.reports(&[&before, &after]);

        assert_eq!(
            said(&told),
            [(
                id.as_str(),
                ExternalChange::Moved,
                before.join("plan.md").as_path(),
                Some(after.join("plan.md").as_path())
            )]
        );
        assert_eq!(desk.file_of(&id), after.join("plan.md"));
    }
}

/// Its first line still names it, and asks first, since another program moved
/// it. A file that got a name of its own there was named by somebody.
#[test]
fn a_file_nobody_named_is_offered_its_first_line_after_its_folder_was_renamed() {
    let mut desk = Desk::new();
    let (before, after) = (desk.notes.join("plans"), desk.notes.join("Next year"));
    std::fs::create_dir(&before).expect("make the folder");
    let folder = before.to_str().expect("a name in UTF-8");
    let [kept, named] = [(); 2].map(|()| {
        let made = new_note_in_folder_inner(&desk.state, folder).expect("a new file");
        save_buffer_content_inner(&desk.state, &made.id, "Budget").expect("save");
        made.id
    });
    desk.settle(&before);

    std::fs::rename(&before, &after).expect("rename the folder");
    desk.reports(&[&before, &after]);
    let renamed = desk.file_of(&named);
    std::fs::rename(&renamed, after.join("Mine.txt")).expect("rename the file");
    desk.reports(&[&renamed, &after.join("Mine.txt")]);

    for id in [&kept, &named] {
        save_buffer_content_inner(&desk.state, id, "Budget\n").expect("save");
    }
    let outcome = auto_retitle_note_inner(&desk.state, &kept).expect("the first line");
    assert!(
        matches!(&outcome, RetitleOutcome::Ask { title } if title == "Budget"),
        "{outcome:?}"
    );
    let outcome = auto_retitle_note_inner(&desk.state, &named).expect("the first line");
    assert!(matches!(outcome, RetitleOutcome::Skipped), "{outcome:?}");
}

/// The folder's new name says where the file would be, and the file is not
/// there.
#[test]
fn a_file_deleted_from_a_folder_renamed_to_another_case_is_gone_for_its_tab() {
    let mut desk = Desk::new();
    if !ignores_case(&desk.notes) {
        return;
    }
    let (before, after) = (desk.notes.join("projects"), desk.notes.join("Projects"));
    let path = before.join("plan.md");
    let id = desk.open(&path, b"the plan\n");

    std::fs::rename(&before, &after).expect("rename to another case");
    std::fs::remove_file(after.join("plan.md")).expect("delete the file");
    assert_eq!(desk.reports(&[&before, &after, &after.join("plan.md")]), []);
    let told = desk.holds_pass();

    assert_eq!(
        said(&told),
        [(id.as_str(), ExternalChange::Removed, path.as_path(), None)]
    );
    assert!(desk.state.is_removed_on_disk(&id));
}

// A file or a folder that went is named in another spelling than its own.

#[test]
fn a_deleted_file_is_gone_for_its_tab_however_its_name_was_typed() {
    let mut desk = Desk::new();
    for folder in [desk.notes.clone(), desk.outside.clone()] {
        for (stored, typed) in typed_otherwise(&folder) {
            let path = folder.join(format!("{stored}.md"));
            let id = desk.open(&path, b"a note\n");

            std::fs::remove_file(&path).expect("delete the file");
            assert_eq!(desk.reports(&[&folder.join(format!("{typed}.md"))]), []);
            let told = desk.holds_pass();

            assert_eq!(
                said(&told),
                [(id.as_str(), ExternalChange::Removed, path.as_path(), None)],
                "named as {typed}"
            );
            assert!(desk.state.is_removed_on_disk(&id));
        }
    }
}

#[test]
fn a_renamed_file_takes_its_tab_along_however_its_old_name_was_typed() {
    let mut desk = Desk::new();
    for folder in [desk.notes.clone(), desk.outside.clone()] {
        for (stored, typed) in typed_otherwise(&folder) {
            let (from, to) = (
                folder.join(format!("{stored}.md")),
                folder.join(format!("{stored} 2.md")),
            );
            let id = desk.open(&from, b"a note\n");

            std::fs::rename(&from, &to).expect("rename the file");
            let told = desk.reports(&[&folder.join(format!("{typed}.md")), &to]);

            assert_eq!(
                said(&told),
                [(
                    id.as_str(),
                    ExternalChange::Moved,
                    from.as_path(),
                    Some(to.as_path())
                )],
                "named as {typed}"
            );
            assert_eq!(desk.file_of(&id), to);
        }
    }
}

/// What is put back gets the name it was typed by this time.
#[test]
fn a_file_put_back_under_a_name_typed_otherwise_is_its_tabs_again() {
    let mut desk = Desk::new();
    let trash = TempDir::new().expect("a trash");
    let trashed = trash.path().join("trashed");
    for folder in [desk.notes.clone(), desk.outside.clone()] {
        for (stored, typed) in typed_otherwise(&folder) {
            let path = folder.join(format!("{stored}.md"));
            let back = folder.join(format!("{typed}.md"));
            let id = desk.open(&path, b"a note\n");
            std::fs::rename(&path, &trashed).expect("move the file to the trash");
            assert_eq!(desk.reports(&[&back]), []);
            assert_eq!(desk.holds_pass().len(), 1, "{typed}");

            std::fs::rename(&trashed, &back).expect("put the file back");
            let told = desk.reports(&[&back]);

            assert_eq!(
                said(&told),
                [(
                    id.as_str(),
                    ExternalChange::Moved,
                    path.as_path(),
                    Some(back.as_path())
                )],
                "named as {typed}"
            );
            assert!(!desk.state.is_removed_on_disk(&id));
            desk.save(&id, "a note, edited\n").expect("the save lands");
            assert_eq!(text_of(&back), "a note, edited\n");
        }
    }
}

#[test]
fn a_folder_that_went_takes_its_tab_along_however_its_name_was_typed() {
    let mut desk = Desk::new();
    for root in [desk.notes.clone(), desk.outside.clone()] {
        for (round, (stored, typed)) in typed_otherwise(&root).into_iter().enumerate() {
            let (before, after) = (root.join(stored), root.join(format!("Work {round}")));
            let id = desk.open(&before.join("plan.md"), b"the plan\n");

            std::fs::rename(&before, &after).expect("rename the folder");
            let told = if root == desk.notes {
                desk.reports(&[&root.join(typed), &after])
            } else {
                // Named by the watch of a folder above it, which says nothing
                // of the folder it became.
                tabs_told(&desk.fed.open_files_hear(&[&root.join(typed)]))
            };

            assert_eq!(
                said(&told),
                [(
                    id.as_str(),
                    ExternalChange::Moved,
                    before.join("plan.md").as_path(),
                    Some(after.join("plan.md").as_path())
                )],
                "named as {typed}"
            );
        }
    }
}

// A file deleted and written again before its removal is settled.

#[test]
fn a_file_written_again_before_its_removal_is_settled_is_a_change() {
    let mut desk = Desk::new();
    for folder in [desk.notes.clone(), desk.outside.clone()] {
        let path = folder.join("plan.md");
        let id = desk.open(&path, b"the plan\n");
        std::fs::remove_file(&path).expect("delete");
        assert_eq!(desk.reports(&[&path]), []);
        assert!(desk.state.removal_holds.holds(&id));

        std::fs::write(&path, b"another plan\n").expect("write it again");
        let told = desk.reports(&[&path]);

        assert_eq!(
            said(&told),
            [(id.as_str(), ExternalChange::Modified, path.as_path(), None)]
        );
        assert_eq!(
            told[0].disk_hash,
            Some(comparison_digest_hex(b"another plan\n"))
        );
        assert!(
            !desk.state.removal_holds.holds(&id),
            "a save of a file that is there has nothing to wait for"
        );
        assert_eq!(desk.read(&id).expect("the reload"), "another plan\n");
        assert_eq!(desk.holds_pass(), []);
        assert!(!desk.state.is_removed_on_disk(&id));
        desk.save(&id, "another plan, edited\n")
            .expect("the next save lands");
        assert_eq!(text_of(&path), "another plan, edited\n");
    }
}

#[test]
fn a_file_put_back_unchanged_before_its_removal_is_settled_is_no_news() {
    let mut desk = Desk::new();
    for folder in [desk.notes.clone(), desk.outside.clone()] {
        for (name, keeps_its_time) in [("plan.md", false), ("list.md", true)] {
            let path = folder.join(name);
            let id = desk.open(&path, b"as read\n");
            let read_at = std::fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .expect("the time");
            std::fs::remove_file(&path).expect("delete");
            assert_eq!(desk.reports(&[&path]), []);

            std::fs::write(&path, b"as read\n").expect("put it back");
            if keeps_its_time {
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .and_then(|file| file.set_modified(read_at))
                    .expect("put the time back");
            }
            assert_eq!(desk.reports(&[&path]), []);
            assert_eq!(desk.holds_pass(), []);
            assert!(!desk.state.is_removed_on_disk(&id));

            // The tab is on the file that is there now, so it follows it.
            let renamed = folder.join(format!("renamed-{name}"));
            std::fs::rename(&path, &renamed).expect("rename it");
            let told = desk.reports(&[&path, &renamed]);
            assert_eq!(
                said(&told),
                [(
                    id.as_str(),
                    ExternalChange::Moved,
                    path.as_path(),
                    Some(renamed.as_path())
                )]
            );
            desk.save(&id, "edited\n").expect("the next save lands");
            assert_eq!(text_of(&renamed), "edited\n");
        }
    }
}

#[test]
fn a_removal_is_not_announced_over_a_file_that_is_there_again() {
    for (back, is_news) in [("another plan\n", true), ("the plan\n", false)] {
        let mut desk = Desk::new();
        for folder in [desk.notes.clone(), desk.outside.clone()] {
            let path = folder.join("plan.md");
            let id = desk.open(&path, b"the plan\n");
            std::fs::remove_file(&path).expect("delete");
            assert_eq!(desk.reports(&[&path]), []);

            std::fs::write(&path, back).expect("write it again");
            let told = desk.holds_pass();

            let change = (id.as_str(), ExternalChange::Modified, path.as_path(), None);
            assert_eq!(said(&told), Vec::from_iter(is_news.then_some(change)));
            assert!(!desk.state.is_removed_on_disk(&id));
            assert!(!desk.state.removal_holds.holds(&id));
        }
    }
}

/// A tab shown while its file is missing says so in place of the text, and has
/// nothing but the report to tell it that the file is back.
#[test]
fn a_tab_that_found_its_file_missing_hears_that_it_is_back_as_it_was() {
    let mut desk = Desk::new();
    for folder in [desk.notes.clone(), desk.outside.clone()] {
        for hears_of_it in [true, false] {
            let path = folder.join(format!("plan-{hears_of_it}.md"));
            let id = desk.open(&path, b"as read\n");
            std::fs::remove_file(&path).expect("delete");
            assert_eq!(desk.reports(&[&path]), []);
            let refused = desk.read(&id).expect_err("there is no file to show");
            assert!(refused.starts_with(ERR_READ_FILE_MISSING), "{refused}");

            std::fs::write(&path, b"as read\n").expect("put it back");
            let told = if hears_of_it {
                desk.reports(&[&path])
            } else {
                desk.holds_pass()
            };

            assert_eq!(told, back_as_read(&id, &path));
            assert_eq!(desk.read(&id).expect("the tab is shown"), "as read\n");
            assert_eq!(desk.holds_pass(), []);
        }
    }
}

#[test]
fn a_tab_that_found_its_file_moved_away_hears_that_it_is_back() {
    let mut desk = Desk::new();
    let elsewhere = TempDir::new().expect("a folder nothing watches");
    let parked = elsewhere.path().join("parked.md");
    for folder in [desk.notes.clone(), desk.outside.clone()] {
        let path = folder.join("plan.md");
        let id = desk.open(&path, b"as read\n");
        std::fs::rename(&path, &parked).expect("move it away");
        assert_eq!(desk.reports(&[&path]), []);
        desk.read(&id).expect_err("there is no file to show");

        std::fs::rename(&parked, &path).expect("and back");

        assert_eq!(desk.reports(&[&path]), back_as_read(&id, &path));
        assert_eq!(desk.holds_pass(), []);
        desk.save(&id, "edited\n").expect("the next save lands");
    }
}

/// What a save of `text` comes back with when it is waiting on `id`'s held
/// removal before `then` runs. Only an answer to the hold lets it go in time.
fn saved_through_the_hold(
    desk: &mut Desk,
    id: &str,
    text: &str,
    then: impl FnOnce(&mut Desk),
) -> Result<Option<String>, String> {
    let holds = desk.state.removal_holds.clone();
    holds.hold(id, Instant::now() + DELIVERY_BOUND * 4);
    let (tx, saved) = mpsc::channel();
    let (state, note, text) = (desk.state.clone(), id.to_string(), text.to_string());
    std::thread::spawn(move || {
        let _ = tx.send(save_buffer_content_inner(&state, &note, &text));
    });
    let deadline = Instant::now() + DELIVERY_BOUND;
    while holds.waiting_on(id) == 0 {
        assert!(Instant::now() < deadline, "the save never waited");
        std::thread::sleep(Duration::from_millis(1));
    }
    then(desk);
    saved
        .recv_timeout(DELIVERY_BOUND)
        .expect("the answer lets the save go")
}

#[test]
fn a_save_waiting_on_a_removal_goes_on_once_the_file_is_written_again() {
    for (back, lands) in [("the plan\n", true), ("another plan\n", false)] {
        let mut desk = Desk::new();
        let path = desk.outside.join("plan.md");
        let id = desk.open(&path, b"the plan\n");
        std::fs::remove_file(&path).expect("delete");
        assert_eq!(desk.reports(&[&path]), []);

        let saved = saved_through_the_hold(&mut desk, &id, "typed\n", |desk| {
            std::fs::write(&path, back).expect("write it again");
            desk.reports(&[&path]);
        });

        if lands {
            saved.expect("the file is the one the tab read");
            assert_eq!(text_of(&path), "typed\n");
        } else {
            let refused = saved.expect_err("another program's text is not written over");
            assert!(refused.starts_with(ERR_FILE_CHANGED_ON_DISK), "{refused}");
            assert_eq!(text_of(&path), back);
        }
    }
}

// A tab nobody has shown since the launch, which has read nothing of its file.

/// A page in a folder of its own, its scripts allowed, left open over a
/// relaunch.
fn page_left_open(in_the_notes: bool) -> (Desk, PathBuf, String) {
    let mut desk = Desk::new();
    let root = if in_the_notes {
        desk.notes.clone()
    } else {
        desk.outside.clone()
    };
    let page = root.join("site").join("page.html");
    let id = desk.open(&page, b"<p>one</p>\n");
    preview_set_scripts_inner(&desk.state, &id, true).expect("turn the scripts on");
    (desk.relaunch(), page, id)
}

/// Whether the page's scripts are still allowed once its tab is shown.
fn allows_scripts_once_shown(desk: &Desk, id: &str) -> bool {
    assert_eq!(desk.read(id).expect("the tab is shown"), "<p>one</p>\n");
    preview_get_scripts_inner(&desk.state, id).expect("the scripts")
}

#[test]
fn a_folder_named_for_another_file_is_no_news_to_a_tab_nobody_has_shown() {
    for in_the_notes in [true, false] {
        let (mut desk, page, id) = page_left_open(in_the_notes);
        let folder = page.parent().expect("a folder");
        std::fs::write(folder.join("style.css"), b"p {}\n").expect("another file changes");

        assert_eq!(desk.reports(&[folder]), []);

        assert!(allows_scripts_once_shown(&desk, &id));
    }
}

#[test]
fn lost_changes_are_no_news_to_a_tab_nobody_has_shown() {
    for in_the_notes in [true, false] {
        let (mut desk, _page, id) = page_left_open(in_the_notes);

        assert_eq!(tabs_told(&desk.fed.changes_are_lost()), []);

        assert!(allows_scripts_once_shown(&desk, &id));
    }
}

#[test]
fn a_file_deleted_among_lost_changes_is_news_to_a_tab_nobody_has_shown() {
    for in_the_notes in [true, false] {
        let (mut desk, page, id) = page_left_open(in_the_notes);
        std::fs::remove_file(&page).expect("delete");

        assert_eq!(tabs_told(&desk.fed.changes_are_lost()), []);
        let told = desk.holds_pass();

        assert_eq!(
            said(&told),
            [(id.as_str(), ExternalChange::Removed, page.as_path(), None)]
        );
    }
}

#[test]
fn a_renamed_folder_is_only_a_move_to_a_tab_nobody_has_shown() {
    for in_the_notes in [true, false] {
        for name in ["pages", "Site"] {
            let (mut desk, page, id) = page_left_open(in_the_notes);
            let before = page.parent().expect("a folder").to_path_buf();
            let root = before.parent().expect("a folder above").to_path_buf();
            if name == "Site" && !ignores_case(&root) {
                continue;
            }
            let after = root.join(name);

            std::fs::rename(&before, &after).expect("rename the folder");
            let told = desk.reports(&[&before, &after]);

            assert_eq!(
                said(&told),
                [(
                    id.as_str(),
                    ExternalChange::Moved,
                    page.as_path(),
                    Some(after.join("page.html").as_path())
                )]
            );
            assert!(allows_scripts_once_shown(&desk, &id));
        }
    }
}

/// A tab the launch listed without its file waits to hear that the file is
/// back, shown or not.
#[test]
fn a_folder_put_back_after_a_launch_without_it_is_news_to_its_tab() {
    let mut desk = Desk::new();
    let folder = desk.notes.join("Projects");
    let path = folder.join("plan.md");
    let id = desk.open(&path, b"the plan\n");
    let aside = desk.outside.join("aside");
    let mut desk = desk.relaunch_after(|| {
        std::fs::rename(&folder, &aside).expect("the folder goes while the app is closed");
    });
    assert!(desk.state.is_removed_on_disk(&id));

    std::fs::rename(&aside, &folder).expect("put the folder back");
    let told = desk.reports(&[&folder]);

    assert_eq!(
        said(&told),
        [(id.as_str(), ExternalChange::Modified, path.as_path(), None)]
    );
    assert!(!desk.state.is_removed_on_disk(&id));
}

#[test]
fn a_file_renamed_outside_lists_its_own_versions_and_not_those_of_a_deleted_one() {
    let mut desk = Desk::new();
    let (from, to) = (desk.notes.join("plan.md"), desk.notes.join("plan b.md"));
    let gone = desk.open(&to, b"another plan\n");
    close_buffer_inner(&desk.state, &gone).expect("close");
    std::fs::remove_file(&to).expect("delete");
    desk.reports(&[&to]);
    let id = desk.open(&from, b"the plan\n");

    std::fs::rename(&from, &to).expect("rename it outside");
    assert_eq!(
        said(&desk.reports(&[&from, &to])),
        [(
            id.as_str(),
            ExternalChange::Moved,
            from.as_path(),
            Some(to.as_path())
        )]
    );
    desk.save(&id, "the plan, edited\n").expect("save");

    let history = &desk.state.note_history;
    let key = history.key_for(&to).expect("a file of the folder");
    let texts: Vec<Vec<u8>> = history
        .versions(&key)
        .expect("versions")
        .into_iter()
        .map(|entry| history.content(entry.id).expect("the text of an entry"))
        .collect();
    assert_eq!(
        texts,
        [b"the plan, edited\n".to_vec(), b"the plan\n".to_vec()]
    );
}

/// Nothing reports a disk that comes back, so its tab finds the file when it
/// reads it, and is followed from there on.
#[test]
fn a_tab_whose_disk_came_back_after_the_launch_saves_once_it_read_its_file() {
    let mut desk = Desk::new();
    let disk = desk.outside.join("Disk");
    let path = disk.join("plan.md");
    let id = desk.open(&path, b"the plan\n");
    let aside = desk.notes.join("aside");
    let mut desk = desk.relaunch_after(|| {
        std::fs::rename(&disk, &aside).expect("the disk goes while the app is closed");
    });
    assert!(desk.state.is_removed_on_disk(&id));
    std::fs::rename(&aside, &disk).expect("the disk comes back");

    assert_eq!(desk.read(&id).as_deref(), Ok("the plan\n"));

    desk.save(&id, "the plan, edited\n")
        .expect("the file is there and unchanged");
    assert_eq!(text_of(&path), "the plan, edited\n");
    std::fs::write(&path, b"another program's\n").expect("edit it outside");
    assert_eq!(
        said(&desk.reports(&[&path])),
        [(id.as_str(), ExternalChange::Modified, path.as_path(), None)]
    );
}

// A file deleted, put back and opened again.

#[test]
fn opening_a_deleted_file_that_is_back_gives_its_tab_the_file_again() {
    let mut desk = Desk::new();
    let path = desk.outside.join("plan.md");
    let id = desk.open(&path, b"the plan\n");
    std::fs::remove_file(&path).expect("delete");
    assert_eq!(desk.reports(&[&path]), []);
    assert_eq!(desk.holds_pass().len(), 1);
    assert!(desk.state.is_removed_on_disk(&id));

    // Back as it was, and no watcher has said so yet.
    std::fs::write(&path, b"the plan\n").expect("put it back");
    let heard = desk.listen();

    assert_eq!(desk.open_as_it_is(&path), id);
    let told = heard.lock().expect("heard").clone();
    assert_eq!(
        said(&told),
        [(id.as_str(), ExternalChange::Modified, path.as_path(), None)]
    );
    assert_eq!(
        told[0].disk_hash,
        Some(comparison_digest_hex(b"the plan\n"))
    );
    assert!(!desk.state.is_removed_on_disk(&id));
    desk.save(&id, "the plan, edited\n")
        .expect("the save lands");
    assert_eq!(text_of(&path), "the plan, edited\n");
}

/// A file in the tier Jotra asks about is not read to answer for its tab.
#[test]
fn opening_a_deleted_large_file_that_is_back_gives_its_tab_the_file_again() {
    let mut desk = Desk::new();
    let path = desk.outside.join("server.log");
    let id = desk.open(&path, b"a line\n");
    std::fs::remove_file(&path).expect("delete");
    assert_eq!(desk.reports(&[&path]), []);
    assert_eq!(desk.holds_pass().len(), 1);

    // Text for as far as the sniff for a binary file reads.
    std::fs::write(&path, [b'a'; jotra_core::file_ops::BINARY_CHECK_BYTES])
        .expect("put a file back");
    std::fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|file| file.set_len(jotra_core::file_ops::THRESHOLD_LARGE_BYTES + 1))
        .expect("grow it");
    let heard = desk.listen();

    assert_eq!(desk.open_as_it_is(&path), id);
    let told = heard.lock().expect("heard").clone();
    assert_eq!(
        said(&told),
        [(id.as_str(), ExternalChange::Modified, path.as_path(), None)]
    );
    assert_eq!(told[0].disk_hash, None, "nothing read it");
    assert!(!desk.state.is_removed_on_disk(&id));
}

#[test]
fn opening_a_file_its_tab_already_shows_says_nothing() {
    let mut desk = Desk::new();
    let path = desk.outside.join("plan.md");
    desk.open(&path, b"the plan\n");
    let heard = desk.listen();

    desk.open_as_it_is(&path);

    assert_eq!(*heard.lock().expect("heard"), []);
}

/// A page's scripts are allowed for the bytes the page held.
#[test]
fn a_deleted_page_that_is_back_keeps_its_scripts_when_it_is_the_same_page() {
    let page = b"<p>one</p>\n".as_slice();
    for (back, kept) in [(page, true), (b"<p>another</p>\n".as_slice(), false)] {
        let mut desk = Desk::new();
        let path = desk.outside.join("page.html");
        let id = desk.open(&path, page);
        preview_set_scripts_inner(&desk.state, &id, true).expect("turn the scripts on");
        std::fs::remove_file(&path).expect("delete");
        assert_eq!(desk.reports(&[&path]), []);
        assert_eq!(desk.holds_pass().len(), 1);
        std::fs::write(&path, back).expect("put a page back");

        assert_eq!(desk.open_as_it_is(&path), id);

        assert_eq!(
            preview_get_scripts_inner(&desk.state, &id).expect("the scripts"),
            kept
        );
    }
}

// A file moved onto another that is open.

#[test]
fn a_file_moved_over_another_open_one_leaves_one_tab_on_it() {
    for root in [true, false] {
        let mut desk = Desk::new();
        let folder = if root {
            desk.notes.clone()
        } else {
            desk.outside.clone()
        };
        let (a, b) = (folder.join("a.md"), folder.join("b.md"));
        let moved = desk.open(&a, b"from a\n");
        let kept = desk.open(&b, b"from b\n");

        std::fs::rename(&a, &b).expect("mv a.md b.md");
        let mut told = desk.reports(&[&a, &b]);
        told.extend(desk.holds_pass());

        assert_eq!(
            said(&told),
            [
                (
                    moved.as_str(),
                    ExternalChange::Removed,
                    a.as_path(),
                    Some(b.as_path())
                ),
                (kept.as_str(), ExternalChange::Modified, b.as_path(), None),
            ]
        );
        assert_eq!(told[1].disk_hash, Some(comparison_digest_hex(b"from a\n")));
        assert_eq!(
            desk.open_tabs_on(&b),
            std::slice::from_ref(&kept),
            "one open note on b.md"
        );
        assert_eq!(desk.file_of(&moved), a);

        let refused = desk.save(&moved, "typed in a\n").expect_err("refused");
        assert!(refused.starts_with(ERR_FILE_REMOVED_ON_DISK), "{refused}");
        assert_eq!(text_of(&b), "from a\n");
        assert!(!a.exists());
    }
}

/// The delivery that answers a held removal meets the same open note.
#[test]
fn a_file_moved_over_another_open_one_in_two_deliveries_leaves_one_tab_on_it() {
    let mut desk = Desk::new();
    let a = desk.notes.join("a.md");
    let b = desk.notes.join("Archive").join("b.md");
    let moved = desk.open(&a, b"from a\n");
    let kept = desk.open(&b, b"from b\n");

    std::fs::rename(&a, &b).expect("mv a.md Archive/b.md");
    assert_eq!(desk.reports(&[&a]), []);
    let told = desk.reports(&[&b]);

    assert_eq!(
        said(&told),
        [
            (
                moved.as_str(),
                ExternalChange::Removed,
                a.as_path(),
                Some(b.as_path())
            ),
            (kept.as_str(), ExternalChange::Modified, b.as_path(), None),
        ]
    );
    assert_eq!(desk.open_tabs_on(&b), [kept]);
}

// The copy beside a note that already holds the text an answer sets aside.

/// A tab on `path` whose save was stopped by another program's change, which
/// left `mine` in a copy beside the file.
fn stopped_save(desk: &mut Desk, path: &Path, read: &[u8], theirs: &[u8], mine: &str) -> String {
    let id = desk.open(path, read);
    rewrite(path, theirs);
    let refused = desk.save(&id, mine).expect_err("the guard stops the save");
    assert!(refused.starts_with(ERR_FILE_CHANGED_ON_DISK), "{refused}");
    assert_eq!(copies_in(path.parent().expect("a folder")).len(), 1);
    id
}

#[test]
fn taking_the_file_after_a_stopped_save_leaves_one_copy_of_my_text() {
    for choice in [ChangeChoice::UseDisk, ChangeChoice::KeepBoth] {
        let mut desk = Desk::new();
        let path = desk.notes.join("plan.md");
        let id = stopped_save(&mut desk, &path, b"read\n", b"theirs\n", "mine\n");
        let copy = copies_in(&desk.notes).remove(0);

        let outcome =
            resolve_external_change_inner(&desk.state, &id, choice, "mine\n").expect("the answer");

        assert_eq!(
            copies_in(&desk.notes),
            std::slice::from_ref(&copy),
            "{choice:?}"
        );
        assert_eq!(text_of(&copy), "mine\n");
        assert_eq!(
            outcome.conflict_copy_path.as_deref().map(Path::new),
            Some(copy.as_path()),
            "{choice:?}: the answer names the copy that is there"
        );
        assert_eq!(outcome.content.as_deref(), Some("theirs\n"));
    }
}

/// The stopped save wrote the copy as it would have written the file: in the
/// note's line ending and its encoding.
#[test]
fn a_copy_in_the_notes_own_ending_and_encoding_is_still_my_text() {
    let mut desk = Desk::new();
    let path = desk.outside.join("lettre.txt");
    let id = stopped_save(
        &mut desk,
        &path,
        b"d\xE9j\xE0 vu \xE0 No\xEBl\r\n",
        b"Another program\r\n",
        "déjà lu à Noël\nencore\n",
    );
    let copy = copies_in(&desk.outside).remove(0);
    assert_eq!(
        std::fs::read(&copy).expect("read the copy"),
        b"d\xE9j\xE0 lu \xE0 No\xEBl\r\nencore\r\n"
    );

    let outcome = resolve_external_change_inner(
        &desk.state,
        &id,
        ChangeChoice::UseDisk,
        "déjà lu à Noël\nencore\n",
    )
    .expect("the answer");

    assert_eq!(copies_in(&desk.outside), std::slice::from_ref(&copy));
    assert_eq!(
        outcome.conflict_copy_path.as_deref().map(Path::new),
        Some(copy.as_path())
    );
}

#[test]
fn text_typed_since_the_stopped_save_gets_a_copy_of_its_own() {
    let mut desk = Desk::new();
    let path = desk.notes.join("plan.md");
    let id = stopped_save(&mut desk, &path, b"read\n", b"theirs\n", "mine\n");

    let outcome =
        resolve_external_change_inner(&desk.state, &id, ChangeChoice::UseDisk, "mine, and more\n")
            .expect("the answer");

    let copies = copies_in(&desk.notes);
    assert_eq!(copies.len(), 2, "{copies:?}");
    let named = PathBuf::from(outcome.conflict_copy_path.expect("a copy"));
    assert_eq!(text_of(&named), "mine, and more\n");
}

#[test]
fn a_copy_edited_since_does_not_stand_in_for_my_text() {
    let mut desk = Desk::new();
    let path = desk.notes.join("plan.md");
    let id = stopped_save(&mut desk, &path, b"read\n", b"theirs\n", "mine\n");
    let edited = copies_in(&desk.notes).remove(0);
    std::fs::write(&edited, b"mine, cut short").expect("the copy is edited");

    let outcome = resolve_external_change_inner(&desk.state, &id, ChangeChoice::UseDisk, "mine\n")
        .expect("the answer");

    let named = PathBuf::from(outcome.conflict_copy_path.expect("a copy"));
    assert_ne!(named, edited);
    assert_eq!(text_of(&named), "mine\n");
    assert_eq!(text_of(&edited), "mine, cut short");
}

/// An answer whose write does not land is pressed again, and the file's text
/// is beside the note already.
#[test]
fn keeping_mine_a_second_time_leaves_one_copy_of_the_file() {
    let mut desk = Desk::new();
    let path = desk.notes.join("plan.md");
    let id = desk.open(&path, b"read\n");
    rewrite(&path, b"theirs\n");
    let read_only = |on: bool| {
        let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
        permissions.set_readonly(on);
        std::fs::set_permissions(&path, permissions).expect("permissions");
    };
    read_only(true);
    resolve_external_change_inner(&desk.state, &id, ChangeChoice::KeepMine, "mine\n")
        .expect_err("a read-only file takes no write");
    read_only(false);
    let copy = copies_in(&desk.notes).remove(0);
    assert_eq!(text_of(&copy), "theirs\n");

    let outcome = resolve_external_change_inner(&desk.state, &id, ChangeChoice::KeepMine, "mine\n")
        .expect("the answer");

    assert_eq!(copies_in(&desk.notes), std::slice::from_ref(&copy));
    assert_eq!(
        outcome.conflict_copy_path.as_deref().map(Path::new),
        Some(copy.as_path())
    );
    assert_eq!(text_of(&path), "mine\n");
}

// A file put back as the tab read it.

/// The report of a file that holds again what its tab read: the file is where
/// it was, so the path it names as new is the path it has.
fn back_as_read(id: &str, path: &Path) -> Vec<Told> {
    vec![Told {
        id: id.to_string(),
        change: ExternalChange::Moved,
        path: path.to_path_buf(),
        new_path: Some(path.to_path_buf()),
        disk_hash: Some(comparison_digest_hex(b"as read\n")),
    }]
}

#[test]
fn a_file_put_back_as_the_tab_read_it_is_reported_once() {
    let mut desk = Desk::new();
    for folder in [desk.notes.clone(), desk.outside.clone()] {
        let path = folder.join("plan.md");
        let id = desk.open(&path, b"as read\n");

        rewrite(&path, b"another branch\n");
        let changed = desk.reports(&[&path]);
        assert_eq!(
            said(&changed),
            [(id.as_str(), ExternalChange::Modified, path.as_path(), None)]
        );

        rewrite(&path, b"as read\n");
        assert_eq!(desk.reports(&[&path]), back_as_read(&id, &path));

        rewrite(&path, b"as read\n");
        assert_eq!(
            desk.reports(&[&path]),
            [],
            "the tab has been told its file is as it read it"
        );
    }
}

/// A restore that puts the modification time back too, as `cp -p` does, leaves
/// a file whose metadata is the one on record.
#[test]
fn a_file_put_back_with_its_old_time_is_reported_too() {
    let mut desk = Desk::new();
    let path = desk.outside.join("plan.md");
    let id = desk.open(&path, b"as read\n");
    let read_at = std::fs::metadata(&path)
        .and_then(|metadata| metadata.modified())
        .expect("the time");

    std::fs::write(&path, b"another branch\n").expect("change it");
    assert_eq!(desk.reports(&[&path]).len(), 1);

    std::fs::write(&path, b"as read\n").expect("put it back");
    std::fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|file| file.set_modified(read_at))
        .expect("put the time back");
    assert_eq!(desk.reports(&[&path]), back_as_read(&id, &path));
}

#[test]
fn a_change_the_tab_took_is_what_later_ones_are_measured_against() {
    let mut desk = Desk::new();
    let path = desk.outside.join("plan.md");
    let id = desk.open(&path, b"as read\n");
    rewrite(&path, b"another branch\n");
    assert_eq!(desk.reports(&[&path]).len(), 1);
    assert_eq!(desk.read(&id).expect("the reload"), "another branch\n");

    rewrite(&path, b"as read\n");
    let told = desk.reports(&[&path]);

    assert_eq!(
        said(&told),
        [(id.as_str(), ExternalChange::Modified, path.as_path(), None)],
        "the tab shows the other branch, so its first text is a change"
    );
}

#[test]
fn a_change_found_by_opening_the_file_again_is_taken_back_too() {
    let mut desk = Desk::new();
    let path = desk.outside.join("plan.md");
    let id = desk.open(&path, b"as read\n");
    rewrite(&path, b"another branch\n");
    let heard = desk.listen();
    desk.open_as_it_is(&path);
    assert_eq!(heard.lock().expect("heard").len(), 1);

    rewrite(&path, b"as read\n");

    assert_eq!(desk.reports(&[&path]), back_as_read(&id, &path));
}

#[test]
fn a_change_a_stopped_save_met_is_taken_back_too() {
    let mut desk = Desk::new();
    let path = desk.outside.join("plan.md");
    let id = stopped_save(
        &mut desk,
        &path,
        b"as read\n",
        b"another branch\n",
        "mine\n",
    );

    rewrite(&path, b"as read\n");

    assert_eq!(desk.reports(&[&path]), back_as_read(&id, &path));
}

// The three answers over a file saved in another encoding.

#[test]
fn keeping_mine_over_another_encoding_sets_the_files_own_bytes_aside() {
    for theirs in [
        b"caf\xE9\n".as_slice(),
        b"\xFF\xFEc\0a\0f\0\xE9\0\n\0".as_slice(),
        b"caf\xC3\xA9 \xC3\xA0 No\xC3\xABl \xFF\n".as_slice(),
        b"\x89PNG\0\0\0\x0D".as_slice(),
    ] {
        let mut desk = Desk::new();
        let path = desk.notes.join("note.md");
        let id = desk.open(&path, "café\n".as_bytes());
        std::fs::write(&path, theirs).expect("another program saves it");

        let outcome =
            resolve_external_change_inner(&desk.state, &id, ChangeChoice::KeepMine, "café noir\n")
                .expect("the answer");

        assert_eq!(text_of(&path), "café noir\n");
        let copies = copies_in(&desk.notes);
        assert_eq!(copies.len(), 1, "{theirs:?}: {copies:?}");
        assert_eq!(std::fs::read(&copies[0]).expect("the copy"), theirs);
        assert_eq!(
            outcome.conflict_copy_path.as_deref().map(Path::new),
            Some(copies[0].as_path())
        );
        assert_eq!(outcome.content, None);
        assert_eq!(desk.encoding_of(&id), "UTF-8");
        desk.save(&id, "café serré\n").expect("the next save lands");
        assert_eq!(text_of(&path), "café serré\n");
    }
}

#[test]
fn taking_a_file_saved_in_another_encoding_shows_its_text_and_keeps_its_encoding() {
    let latin = b"d\xE9j\xE0 vu \xE0 No\xEBl\r\n".as_slice();
    let utf16 = b"\xFF\xFEd\0\xE9\0j\0\xE0\0\r\0\n\0".as_slice();
    for (theirs, text, label, next) in [
        (
            latin,
            "déjà vu à Noël\r\n",
            "windows-1252",
            b"d\xE9j\xE0 lu\r\n".as_slice(),
        ),
        (
            utf16,
            "déjà\r\n",
            "UTF-16LE BOM",
            b"\xFF\xFEd\0\xE9\0j\0\xE0\0 \0l\0u\0\r\0\n\0".as_slice(),
        ),
    ] {
        for choice in [ChangeChoice::UseDisk, ChangeChoice::KeepBoth] {
            let mut desk = Desk::new();
            let path = desk.notes.join("note.md");
            let id = desk.open(&path, "café\n".as_bytes());
            std::fs::write(&path, theirs).expect("another program saves it");

            let outcome = resolve_external_change_inner(&desk.state, &id, choice, "café noir\n")
                .expect("the answer");

            assert_eq!(outcome.content.as_deref(), Some(text), "{label} {choice:?}");
            assert_eq!(
                outcome.disk_hash,
                comparison_digest_hex(text.as_bytes()),
                "{label} {choice:?}"
            );
            assert_eq!(std::fs::read(&path).expect("the file"), theirs);
            let copies = copies_in(&desk.notes);
            assert_eq!(copies.len(), 1, "{copies:?}");
            assert_eq!(text_of(&copies[0]), "café noir\n");
            assert_eq!(desk.encoding_of(&id), label);

            desk.save(&id, "déjà lu\n").expect("the next save lands");
            assert_eq!(
                std::fs::read(&path).expect("the file"),
                next,
                "{label}: the file keeps its encoding and its line ending"
            );
        }
    }
}

#[test]
fn taking_a_file_converted_to_utf8_shows_its_text() {
    let mut desk = Desk::new();
    let path = desk.outside.join("lettre.txt");
    let id = desk.open(&path, b"d\xE9j\xE0 vu \xE0 No\xEBl\n");
    assert_eq!(desk.encoding_of(&id), "windows-1252");
    std::fs::write(&path, "déjà vu à Noël, converti\n").expect("iconv");

    let outcome =
        resolve_external_change_inner(&desk.state, &id, ChangeChoice::UseDisk, "mon texte\n")
            .expect("the answer");

    assert_eq!(
        outcome.content.as_deref(),
        Some("déjà vu à Noël, converti\n")
    );
    desk.save(&id, "déjà lu\n").expect("the next save lands");
    assert_eq!(text_of(&path), "déjà lu\n");
}

#[test]
fn taking_a_file_takes_its_line_ending_too() {
    let mut desk = Desk::new();
    let path = desk.notes.join("note.md");
    let id = desk.open(&path, b"one\n");
    std::fs::write(&path, b"one\r\ntwo\r\n").expect("another program saves it");

    resolve_external_change_inner(&desk.state, &id, ChangeChoice::UseDisk, "one, mine\n")
        .expect("the answer");
    desk.save(&id, "one\ntwo\nthree\n")
        .expect("the next save lands");

    assert_eq!(
        std::fs::read(&path).expect("the file"),
        b"one\r\ntwo\r\nthree\r\n"
    );
}

/// A file that is no text in any encoding cannot be shown, and the answer that
/// would show it changes nothing.
#[test]
fn taking_a_file_that_is_not_text_is_refused_and_touches_nothing() {
    for (theirs, code) in [
        (
            b"\x89PNG\0\0\0\x0D".as_slice(),
            [ERR_READ_NOT_UTF8, ERR_READ_NOT_IN_ENCODING],
        ),
        (
            b"caf\xC3\xA9 \xC3\xA0 No\xC3\xABl \xFF\n".as_slice(),
            [ERR_READ_NOT_UTF8, ERR_READ_NOT_UTF8],
        ),
    ] {
        for choice in [ChangeChoice::UseDisk, ChangeChoice::KeepBoth] {
            let mut desk = Desk::new();
            let path = desk.notes.join("note.md");
            let id = desk.open(&path, "café\n".as_bytes());
            std::fs::write(&path, theirs).expect("another program saves it");

            let refused = resolve_external_change_inner(&desk.state, &id, choice, "café noir\n")
                .expect_err("there is no text to show");

            assert!(
                code.iter().any(|code| refused.starts_with(code)),
                "{choice:?}: {refused}"
            );
            assert_eq!(copies_in(&desk.notes), [] as [PathBuf; 0]);
            assert_eq!(std::fs::read(&path).expect("the file"), theirs);
            assert_eq!(desk.encoding_of(&id), "UTF-8");
        }
    }
}

/// The digest a report carries is of the text the tab is about to read.
#[test]
fn the_report_of_a_converted_file_carries_the_digest_of_its_text() {
    let mut desk = Desk::new();
    for folder in [desk.notes.clone(), desk.outside.clone()] {
        let path = folder.join("lettre.txt");
        let id = desk.open(&path, b"d\xE9j\xE0 vu \xE0 No\xEBl\n");

        rewrite(&path, "déjà vu à Noël\n".as_bytes());
        let told = desk.reports(&[&path]);

        assert_eq!(
            told,
            [Told {
                id: id.clone(),
                change: ExternalChange::Modified,
                path: path.clone(),
                new_path: None,
                disk_hash: Some(comparison_digest_hex("déjà vu à Noël\n".as_bytes())),
            }]
        );
        assert_eq!(desk.read(&id).expect("the reload"), "déjà vu à Noël\n");
    }
}

/// A file in a legacy encoding whose bytes are UTF-8 too, some of them or by
/// chance all of them, is read in the encoding its tab is in.
#[test]
fn an_edit_of_a_legacy_file_that_reads_as_utf8_is_shown_in_its_own_encoding() {
    let appended = [b"caf\xE9\n".as_slice(), "thé, naïve\n".as_bytes()].concat();
    for (encoding, read, theirs, text) in [
        (
            "GBK",
            in_encoding("GBK", "默认模式=1\n"),
            in_encoding("GBK", "默认模式=2\n"),
            "默认模式=2\n",
        ),
        (
            "GBK",
            in_encoding("GBK", "[目录]\nwidth=1\n"),
            in_encoding("GBK", "[目录]\nwidth=2\n"),
            "[目录]\nwidth=2\n",
        ),
        (
            "windows-1252",
            b"caf\xE9\n".to_vec(),
            appended,
            "café\nthÃ©, naÃ¯ve\n",
        ),
    ] {
        for (in_the_notes, choice) in [
            (true, ChangeChoice::UseDisk),
            (false, ChangeChoice::KeepBoth),
        ] {
            let mut desk = Desk::new();
            let folder = if in_the_notes {
                desk.notes.clone()
            } else {
                desk.outside.clone()
            };
            let path = folder.join("note.txt");
            let id = desk.open_in(&path, &read, encoding);

            rewrite(&path, &theirs);
            let told = desk.reports(&[&path]);
            assert_eq!(
                told,
                [Told {
                    id: id.clone(),
                    change: ExternalChange::Modified,
                    path: path.clone(),
                    new_path: None,
                    disk_hash: Some(comparison_digest_hex(text.as_bytes())),
                }],
                "{encoding} {text:?}: the digest is of the text the tab reads"
            );

            let outcome = resolve_external_change_inner(&desk.state, &id, choice, "mine\n")
                .expect("the answer");
            assert_eq!(outcome.content.as_deref(), Some(text), "{encoding}");
            assert_eq!(desk.encoding_of(&id), encoding);
            assert_eq!(desk.read(&id).expect("the read"), text);
            assert_eq!(std::fs::read(&path).expect("the file"), theirs);
        }
    }
}
