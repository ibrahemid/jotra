//! What search finds after another program renames, moves, deletes or puts back
//! a folder inside the notes folder (ADR-028 section 7).
//!
//! The platform names such a folder and none of the files in it. Each test
//! makes the change on disk, hands the notes watcher the paths the platform
//! names for it, and asks the index once the walks that led to are over.

#[path = "support/app_state.rs"]
mod app_state;

use app_state::AppStateBuilder;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jotra_core::events::bus::JotraEvent;
use jotra_core::watcher::sighting::DEFAULT_SIGHTING_TTL;
use jotra_storage::notes_index;
use jotra_tauri_lib::bus_subscribers::{attach_bus_subscribers, BusHost};
use jotra_tauri_lib::events::JotraFrontendEvent;
use jotra_tauri_lib::state::AppState;
use jotra_tauri_lib::watcher::handler::NotesDeliveries;
use jotra_tauri_lib::watcher::moves::FileTracking;
use jotra_tauri_lib::watcher::open_files::NoOpenNotes;
use notify_debouncer_mini::{DebouncedEvent, DebouncedEventKind};
use tempfile::TempDir;

/// The application as its subscribers reach it, with no window behind it.
#[derive(Clone)]
struct Headless(Arc<AppState>);

impl BusHost for Headless {
    fn app_state(&self) -> &AppState {
        &self.0
    }

    fn to_frontend(&self, _event: JotraFrontendEvent) {}

    fn redraw_menu_bar(&self) {}

    fn announce_waiting_clients(&self) {}

    fn reconcile_login_item(&self) {}
}

/// Names as they are stored, each with one a program can type for it. macOS
/// names what was renamed, moved or deleted by the name that was typed, and
/// Foundation types every letter taken apart.
const TYPED_OTHERWISE: [(&str, &str); 3] = [
    ("Caf\u{e9}", "Cafe\u{301}"),
    (
        "\u{623}\u{641}\u{643}\u{627}\u{631}",
        "\u{627}\u{654}\u{641}\u{643}\u{627}\u{631}",
    ),
    ("Projects", "projects"),
];

/// A notes folder the app has indexed and watches, and a folder beside it.
struct Folder {
    state: Arc<AppState>,
    watcher: NotesDeliveries,
    root: PathBuf,
    beside: PathBuf,
    /// How far the watcher's clock is ahead of the real one.
    ahead: Duration,
    _dir: TempDir,
}

impl Folder {
    /// The notes folder holding `files`, each of them in the index.
    fn holding(files: &[&str]) -> Self {
        let dir = TempDir::new().expect("temp dir");
        let state = Arc::new(
            AppStateBuilder::new(dir.path())
                .shared_notes_index()
                .build(),
        );
        attach_bus_subscribers(&Headless(Arc::clone(&state)));
        let root = state.notes_root();
        let beside = dir.path().join("Beside");
        std::fs::create_dir(&beside).expect("a folder beside");
        for file in files {
            write(&root.join(file));
        }
        state
            .notes_index
            .reconcile(&root, &|| false, &|_| false)
            .expect("the walk a launch makes");
        let watcher = NotesDeliveries::new(
            root.clone(),
            state.watcher_ignore.clone(),
            Arc::new(NoOpenNotes),
            FileTracking::untracked(),
        );
        Self {
            state,
            watcher,
            root,
            beside,
            ahead: Duration::ZERO,
            _dir: dir,
        }
    }

    /// Moves `from` to `to`, both named inside the notes folder.
    fn rename(&self, from: &str, to: &str) {
        std::fs::rename(self.root.join(from), self.root.join(to)).expect("rename");
    }

    /// Moves the folder `name` out of the notes folder, as the Trash does.
    fn throw_out(&self, name: &str) {
        std::fs::rename(self.root.join(name), self.beside.join(name)).expect("move out");
    }

    /// Moves the folder `name` beside the notes folder into it.
    fn bring_in(&self, name: &str) {
        std::fs::rename(self.beside.join(name), self.root.join(name)).expect("move in");
    }

    /// Hands the watcher `named` as one delivery, and waits for the walks it
    /// leads to.
    fn platform_names(&mut self, named: &[&str]) {
        self.deliver(named);
        self.walks_end();
    }

    fn deliver(&mut self, named: &[&str]) {
        let events: Vec<DebouncedEvent> = named
            .iter()
            .map(|name| DebouncedEvent::new(self.root.join(name), DebouncedEventKind::Any))
            .collect();
        let bus = Arc::clone(&self.state.event_bus);
        let ahead = self.ahead;
        self.watcher
            .deliver(&events, || Instant::now() + ahead, |event| bus.emit(event));
    }

    fn walks_end(&self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.state.notes_reconcile.is_walking() {
            assert!(Instant::now() < deadline, "a walk never ended");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Whether a delivery of `named` has the whole folder read again.
    fn is_read_again_for(&mut self, named: &[&str]) -> bool {
        let gate = Arc::clone(&self.state.notes_reconcile);
        let turn = gate
            .request()
            .expect("a walk under way, which a request is owed after");
        self.deliver(named);
        let is_owed = gate.finished(turn);
        gate.release();
        is_owed
    }

    /// The files search finds by name, as they are named inside the notes
    /// folder.
    fn found(&self) -> Vec<String> {
        let prefix = notes_index::index_key(&self.root);
        let mut found: Vec<String> = self
            .state
            .notes_index
            .search_names("plan", &self.root, 50)
            .expect("search")
            .into_iter()
            .map(|hit| {
                hit.path
                    .strip_prefix(&prefix)
                    .expect("a file of the notes folder")
                    .trim_start_matches(['/', '\\'])
                    .replace('\\', "/")
            })
            .collect();
        found.sort();
        found
    }
}

/// Writes a file another program made at `path`.
fn write(path: &Path) {
    std::fs::create_dir_all(path.parent().expect("a folder")).expect("make the folder");
    std::fs::write(path, "# Plan\n").expect("write");
}

/// Whether the disk `folder` is on finds what is stored as `stored` when asked
/// for `typed`.
fn takes_for_one(folder: &Path, stored: &str, typed: &str) -> bool {
    let probe = folder.join(format!("probe {stored}"));
    std::fs::write(&probe, b"").expect("write");
    let finds = folder.join(format!("probe {typed}")).exists();
    std::fs::remove_file(&probe).expect("remove");
    finds
}

/// A folder nothing may look into until this is dropped.
#[cfg(unix)]
struct ClosedFolder(PathBuf);

#[cfg(unix)]
impl ClosedFolder {
    /// `None` where no folder can be closed, which is how root runs.
    fn with_mode(folder: PathBuf, mode: u32) -> Option<Self> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).expect("close");
        let closed = Self(folder);
        std::fs::metadata(closed.0.join("Plan.md"))
            .is_err()
            .then_some(closed)
    }
}

#[cfg(unix)]
impl Drop for ClosedFolder {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755)).expect("open");
    }
}

#[test]
fn a_renamed_folder_is_found_under_its_new_name_and_no_other() {
    let mut folder = Folder::holding(&["Projects/Plan.md", "Projects/2026/Plan B.md", "Plan.md"]);

    folder.rename("Projects", "Work");
    folder.platform_names(&["Projects", "Work"]);

    assert_eq!(
        folder.found(),
        ["Plan.md", "Work/2026/Plan B.md", "Work/Plan.md"]
    );
}

#[test]
fn a_rename_whose_halves_come_in_two_deliveries_is_found_all_the_same() {
    let mut folder = Folder::holding(&["Projects/Plan.md"]);

    folder.rename("Projects", "Work");
    folder.platform_names(&["Work"]);
    folder.platform_names(&["Projects"]);

    assert_eq!(folder.found(), ["Work/Plan.md"]);
}

#[test]
fn a_folder_moved_in_is_found() {
    let mut folder = Folder::holding(&["Plan.md"]);
    write(&folder.beside.join("Archive").join("Old plan.md"));

    folder.bring_in("Archive");
    folder.platform_names(&["Archive"]);

    assert_eq!(folder.found(), ["Archive/Old plan.md", "Plan.md"]);
}

#[test]
fn a_folder_thrown_out_is_found_no_more() {
    let mut folder = Folder::holding(&["Projects/Plan.md", "Projects 2/Plan.md"]);

    folder.throw_out("Projects");
    folder.platform_names(&["Projects"]);

    assert_eq!(folder.found(), ["Projects 2/Plan.md"]);
}

#[test]
fn a_folder_put_back_is_found_again() {
    let mut folder = Folder::holding(&["Projects/Plan.md"]);
    folder.platform_names(&["Projects"]);

    folder.throw_out("Projects");
    folder.platform_names(&["Projects"]);
    assert_eq!(folder.found(), Vec::<String>::new());
    folder.bring_in("Projects");
    folder.platform_names(&["Projects"]);

    assert_eq!(folder.found(), ["Projects/Plan.md"]);
}

#[test]
fn a_folder_swapped_for_another_of_its_name_is_found_as_it_is_now() {
    let mut folder = Folder::holding(&["Projects/Plan.md"]);
    folder.platform_names(&["Projects"]);

    std::fs::rename(folder.root.join("Projects"), folder.beside.join("Old")).expect("move out");
    // Windows tells two folders apart by when they were made.
    std::thread::sleep(Duration::from_millis(30));
    write(&folder.beside.join("Projects").join("Plan B.md"));
    folder.bring_in("Projects");
    folder.platform_names(&["Projects"]);

    assert_eq!(folder.found(), ["Projects/Plan B.md"]);
}

#[test]
fn a_file_and_a_folder_that_take_each_others_place_leave_nothing_behind() {
    let mut folder = Folder::holding(&["Plan A/Plan.md", "Plan B", "Plan C.md"]);

    std::fs::remove_file(folder.root.join("Plan B")).expect("remove the file");
    std::fs::create_dir(folder.root.join("Plan B")).expect("a folder in its place");
    folder.platform_names(&["Plan B"]);
    assert_eq!(folder.found(), ["Plan A/Plan.md", "Plan C.md"]);

    std::fs::remove_dir_all(folder.root.join("Plan A")).expect("remove the folder");
    std::fs::write(folder.root.join("Plan A"), "# Plan\n").expect("a file in its place");
    folder.platform_names(&["Plan A"]);
    assert_eq!(folder.found(), ["Plan A", "Plan C.md"]);
}

#[test]
fn a_folder_whose_name_changed_only_in_case_is_found_under_the_new_one() {
    let mut folder = Folder::holding(&["projects/Plan.md"]);

    folder.rename("projects", "Projects");
    folder.platform_names(&["projects", "Projects"]);

    assert_eq!(folder.found(), ["Projects/Plan.md"]);
}

/// A walk reads the size and time of every file in the folder, so what names a
/// folder and brought no file leads to none: a file changed or gone, a folder
/// just made, and the folder a file was saved in, which Windows names each time.
#[test]
fn only_a_folder_that_came_or_went_with_files_has_everything_read_again() {
    let mut folder = Folder::holding(&["Plan.md", "Old plan.md", "Projects/Plan.md"]);
    let changed = folder.root.join("Plan.md");
    std::fs::write(&changed, "# Plan\n\nmore\n").expect("rewrite");
    assert!(!folder.is_read_again_for(&["Plan.md"]), "a file changed");
    std::fs::remove_file(folder.root.join("Old plan.md")).expect("remove");
    assert!(!folder.is_read_again_for(&["Old plan.md"]), "a file went");
    std::fs::create_dir(folder.root.join("New")).expect("make a folder");
    assert!(!folder.is_read_again_for(&["New"]), "an empty folder");
    std::fs::remove_dir(folder.root.join("New")).expect("remove it");
    assert!(
        !folder.is_read_again_for(&["New"]),
        "it went, and held nothing"
    );

    assert!(
        folder.is_read_again_for(&["Projects"]),
        "seen for the first time"
    );
    write(&folder.root.join("Projects").join("Plan B.md"));
    assert!(
        !folder.is_read_again_for(&["Projects", "Projects/Plan B.md"]),
        "a file was saved in it"
    );

    folder.throw_out("Projects");
    assert!(folder.is_read_again_for(&["Projects"]), "it went");
    assert_eq!(
        folder.found(),
        ["Plan.md", "Projects/Plan B.md", "Projects/Plan.md"]
    );
}

/// A disk that was ejected reads as a folder with nothing in it, and the files
/// are all there once it is back.
#[test]
fn a_notes_folder_that_is_away_keeps_its_files_in_the_index() {
    let mut folder = Folder::holding(&["Plan.md", "Projects/Plan.md"]);
    let away = folder.beside.join("Ejected");
    std::fs::rename(&folder.root, &away).expect("eject");

    folder.platform_names(&[""]);
    assert_eq!(folder.found(), ["Plan.md", "Projects/Plan.md"]);
    folder.state.event_bus.emit(JotraEvent::NotesSwept {
        root: folder.root.to_string_lossy().into_owned(),
    });
    folder.walks_end();
    assert_eq!(folder.found(), ["Plan.md", "Projects/Plan.md"]);

    std::fs::rename(&away, &folder.root).expect("put it back");
    std::fs::remove_file(folder.root.join("Plan.md")).expect("remove");
    folder.state.event_bus.emit(JotraEvent::NotesSwept {
        root: folder.root.to_string_lossy().into_owned(),
    });
    folder.walks_end();
    assert_eq!(folder.found(), ["Projects/Plan.md"]);
}

/// The same holds while the folder is there and Jotra may not look into it.
#[cfg(unix)]
#[test]
fn a_notes_folder_closed_to_jotra_keeps_its_files_in_the_index() {
    for mode in [0o000, 0o600] {
        let folder = Folder::holding(&["Plan.md", "Projects/Plan.md"]);
        let all = folder.found();
        let Some(closed) = ClosedFolder::with_mode(folder.root.clone(), mode) else {
            return;
        };
        folder.state.event_bus.emit(JotraEvent::NotesSwept {
            root: folder.root.to_string_lossy().into_owned(),
        });
        folder.walks_end();
        drop(closed);

        assert_eq!(folder.found(), all, "closed with {mode:o}");
    }
}

#[test]
fn a_file_whose_name_changed_only_in_case_is_found_once() {
    for named in [["plan.md", "Plan.md"], ["Plan.md", "plan.md"]] {
        let mut folder = Folder::holding(&["plan.md"]);
        if !takes_for_one(&folder.beside, "plan", "Plan") {
            return;
        }

        folder.rename("plan.md", "Plan.md");
        folder.platform_names(&named);

        assert_eq!(folder.found(), ["Plan.md"], "named in the order {named:?}");
    }
}

#[test]
fn a_folder_that_went_is_found_no_more_however_its_name_was_typed() {
    for (stored, typed) in TYPED_OTHERWISE {
        let inside = format!("{stored}/Plan.md");
        let mut folder = Folder::holding(&[&inside, "Plan.md"]);
        if !takes_for_one(&folder.beside, stored, typed) {
            continue;
        }
        let all = folder.found();
        folder.platform_names(&[stored]);

        folder.throw_out(stored);
        folder.platform_names(&[typed]);
        assert_eq!(folder.found(), ["Plan.md"], "{typed}");
        folder.bring_in(stored);
        folder.platform_names(&[stored]);

        assert_eq!(folder.found(), all, "{stored} put back");
    }
}

#[test]
fn a_file_that_went_is_found_no_more_however_its_name_was_typed() {
    for (stored, typed) in TYPED_OTHERWISE {
        let (stored, typed) = (format!("{stored} plan.md"), format!("{typed} plan.md"));
        let mut folder = Folder::holding(&[&stored, "Plan.md"]);
        if !takes_for_one(&folder.beside, &stored, &typed) {
            continue;
        }

        std::fs::remove_file(folder.root.join(&stored)).expect("remove");
        folder.platform_names(&[&typed]);

        assert_eq!(folder.found(), ["Plan.md"], "{typed}");
    }
}

/// Every spelling finds the file, so the names of a rename need not hold the
/// one the file was indexed under.
#[test]
fn a_file_renamed_by_a_third_spelling_of_its_name_is_found_once() {
    let mut folder = Folder::holding(&["old plan.md"]);
    if !takes_for_one(&folder.beside, "old", "OLD") {
        return;
    }

    folder.rename("OLD PLAN.md", "Old Plan.md");
    folder.platform_names(&["OLD PLAN.md", "Old Plan.md"]);

    assert_eq!(folder.found(), ["Old Plan.md"]);
}

/// Both names of a rename in case go on reaching the folder, and it is the same
/// folder all along.
#[test]
fn a_folder_renamed_in_case_and_back_is_found_under_its_first_name() {
    for later in [Duration::ZERO, DEFAULT_SIGHTING_TTL * 2] {
        let mut folder = Folder::holding(&["projects/Plan.md"]);
        if !takes_for_one(&folder.beside, "projects", "Projects") {
            return;
        }
        folder.rename("projects", "Projects");
        folder.platform_names(&["projects", "Projects"]);
        assert_eq!(folder.found(), ["Projects/Plan.md"]);

        folder.ahead += later;
        folder.rename("Projects", "projects");
        folder.platform_names(&["Projects", "projects"]);

        assert_eq!(folder.found(), ["projects/Plan.md"], "{later:?} later");
    }
}

/// The file has the size and time it had, so only its name says that anything
/// happened.
#[test]
fn a_file_renamed_in_case_and_back_is_found_under_its_first_name() {
    for later in [Duration::ZERO, DEFAULT_SIGHTING_TTL * 2] {
        let mut folder = Folder::holding(&["plan.md"]);
        if !takes_for_one(&folder.beside, "plan", "Plan") {
            return;
        }
        folder.rename("plan.md", "Plan.md");
        folder.platform_names(&["plan.md", "Plan.md"]);
        assert_eq!(folder.found(), ["Plan.md"]);

        folder.ahead += later;
        folder.rename("Plan.md", "plan.md");
        folder.platform_names(&["Plan.md", "plan.md"]);

        assert_eq!(folder.found(), ["plan.md"], "{later:?} later");
    }
}

/// A folder is named when its permissions change, and one Jotra may not look
/// into is not known to have lost its files.
#[cfg(unix)]
#[test]
fn a_folder_closed_for_a_moment_keeps_its_files() {
    for mode in [0o000, 0o600] {
        let mut folder = Folder::holding(&["Projects/Plan.md", "Plan.md"]);
        let all = folder.found();
        let Some(closed) = ClosedFolder::with_mode(folder.root.join("Projects"), mode) else {
            return;
        };

        folder.platform_names(&["Projects/Plan.md", "Projects"]);
        assert_eq!(folder.found(), all, "closed with {mode:o}");
        drop(closed);
        folder.platform_names(&["Projects"]);

        assert_eq!(folder.found(), all, "open again after {mode:o}");
    }
}

#[cfg(unix)]
#[test]
fn a_folder_that_was_closed_during_a_walk_is_read_once_it_opens() {
    for later in [Duration::ZERO, DEFAULT_SIGHTING_TTL * 2] {
        let mut folder = Folder::holding(&["Projects/Plan.md", "Plan.md"]);
        let all = folder.found();
        folder.platform_names(&["Projects"]);
        let Some(closed) = ClosedFolder::with_mode(folder.root.join("Projects"), 0o000) else {
            return;
        };
        folder.platform_names(&["Projects"]);
        folder.state.event_bus.emit(JotraEvent::NotesSwept {
            root: folder.root.to_string_lossy().into_owned(),
        });
        folder.walks_end();

        drop(closed);
        folder.ahead += later;
        folder.platform_names(&["Projects"]);

        assert_eq!(folder.found(), all, "open again {later:?} later");
    }
}
