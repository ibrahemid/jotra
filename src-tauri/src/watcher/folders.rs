//! Which folder is at a path the notes watcher hears of.
//!
//! A folder that is renamed, moved in or put back is named by its own path, and
//! the files it brought are named by nothing. The same path is named when
//! something was only done to the folder: Windows names a folder whenever an
//! entry in it changes, every save in it included, and a folder given a tag or
//! other permissions is named everywhere. The folder itself tells the two
//! apart: one that was not at that path before, or that the disk has under
//! another name now, brought files with it.

use std::collections::HashMap;
use std::fs::{Metadata, ReadDir};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::handler::ignore_key_path;
use super::spelling::is_at_or_below;

/// What a folder keeps while entries in it come, change and go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FolderId {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    /// `None` on a volume that records none.
    created: Option<SystemTime>,
}

impl FolderId {
    fn of(folder: &Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            #[cfg(unix)]
            device: folder.dev(),
            #[cfg(unix)]
            inode: folder.ino(),
            created: folder.created().ok(),
        }
    }
}

/// A folder as it was when its path was named.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    folder: FolderId,
    /// The path as the disk spelled it. The name a folder lost in a rename that
    /// changed only its case goes on leading to it.
    spelled: PathBuf,
}

/// The folder last seen at each path that was named.
#[derive(Debug, Default)]
pub struct FoldersSeen(HashMap<PathBuf, Seen>);

impl FoldersSeen {
    /// Whether a folder is at `path` that was not there, or had another name,
    /// when this was last asked, or that this was never asked about.
    ///
    /// A folder closed to Jotra is not seen: it comes each time it is named,
    /// and once more when it opens, which brings its files back.
    ///
    /// A link to a folder is none: no walk of the notes folder goes through
    /// one.
    pub fn came(&mut self, path: &Path) -> bool {
        let folder = std::fs::symlink_metadata(path)
            .ok()
            .filter(Metadata::is_dir);
        let Some(folder) = folder else {
            return false;
        };
        if entries_of(path).is_err() {
            self.0.remove(path);
            return true;
        }
        let now = Seen {
            folder: FolderId::of(&folder),
            spelled: ignore_key_path(path),
        };
        if self.0.get(path) == Some(&now) {
            return false;
        }
        self.0.insert(path.to_path_buf(), now);
        true
    }

    /// Records that no folder is at `path` any more, however its name was
    /// typed, and so none below it. The same folder put back is one that came.
    pub fn went(&mut self, path: &Path) {
        self.0.retain(|seen, _| !is_at_or_below(path, seen));
    }

    /// Forgets every folder, once changes were lost that may have been about
    /// any of them.
    pub fn forget_all(&mut self) {
        self.0.clear();
    }
}

/// What is in `folder`, for one Jotra may look into.
///
/// On Unix a folder can be listed and still be closed: with no right to go
/// through it, nothing in it can be looked at, and a walk takes every file for
/// gone. Windows asks for that right of nobody.
pub fn entries_of(folder: &Path) -> std::io::Result<ReadDir> {
    let entries = std::fs::read_dir(folder)?;
    #[cfg(unix)]
    std::fs::metadata(folder.join("."))?;
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;
    use tempfile::TempDir;

    fn made(dir: &TempDir, name: &str) -> PathBuf {
        let folder = dir.path().join(name);
        std::fs::create_dir(&folder).expect("make a folder");
        folder
    }

    #[test]
    fn a_folder_comes_once_however_often_it_is_named() {
        let dir = TempDir::new().expect("temp dir");
        let projects = made(&dir, "Projects");
        let mut seen = FoldersSeen::default();

        assert!(seen.came(&projects));
        assert!(!seen.came(&projects));
        std::fs::write(projects.join("Plan.md"), "a save in it").expect("write");
        std::fs::create_dir(projects.join("2026")).expect("a folder in it");
        assert!(
            !seen.came(&projects),
            "what is in it changed, not the folder"
        );
    }

    #[test]
    fn a_folder_put_back_came_again() {
        let dir = TempDir::new().expect("temp dir");
        let (projects, away) = (made(&dir, "Projects"), dir.path().join("Away"));
        let inside = projects.join("2026");
        std::fs::create_dir(&inside).expect("a folder in it");
        let mut seen = FoldersSeen::default();
        assert!(seen.came(&projects));
        assert!(seen.came(&inside));

        std::fs::rename(&projects, &away).expect("move away");
        seen.went(&projects);
        std::fs::rename(&away, &projects).expect("put back");

        assert!(seen.came(&projects));
        assert!(seen.came(&inside), "it went with the folder above it");
    }

    #[test]
    fn another_folder_at_the_same_path_came() {
        let dir = TempDir::new().expect("temp dir");
        let projects = made(&dir, "Projects");
        let mut seen = FoldersSeen::default();
        assert!(seen.came(&projects));

        // Windows tells two folders apart by when they were made.
        std::thread::sleep(Duration::from_millis(30));
        let other = made(&dir, "Other");
        std::fs::rename(&projects, dir.path().join("Away")).expect("move away");
        std::fs::rename(&other, &projects).expect("move in");

        assert!(seen.came(&projects));
        assert!(!seen.came(&projects));
    }

    #[test]
    fn a_folder_that_went_leaves_its_neighbours_seen() {
        let dir = TempDir::new().expect("temp dir");
        let (projects, neighbour) = (made(&dir, "Projects"), made(&dir, "Projects 2"));
        let mut seen = FoldersSeen::default();
        assert!(seen.came(&projects));
        assert!(seen.came(&neighbour));

        seen.went(&projects);

        assert!(!seen.came(&neighbour));
        assert!(seen.came(&projects));
        seen.forget_all();
        assert!(seen.came(&neighbour));
    }

    /// Whether the disk takes two cases of a name for one.
    fn ignores_case(dir: &TempDir) -> bool {
        let made = made(dir, "case");
        let ignores = dir.path().join("CASE").exists();
        std::fs::remove_dir(made).expect("remove it");
        ignores
    }

    #[test]
    fn a_folder_renamed_in_case_came_again_and_so_it_does_when_that_is_undone() {
        let dir = TempDir::new().expect("temp dir");
        if !ignores_case(&dir) {
            return;
        }
        let (small, large) = (made(&dir, "projects"), dir.path().join("Projects"));
        let mut seen = FoldersSeen::default();
        assert!(seen.came(&small));

        for (from, to) in [(&small, &large), (&large, &small), (&small, &large)] {
            std::fs::rename(from, to).expect("rename to another case");
            assert!(seen.came(from), "the old name reaches it under a new one");
            assert!(seen.came(to));
            assert!(!seen.came(from), "named twice, renamed once");
            assert!(!seen.came(to));
        }
    }

    #[test]
    fn a_folder_that_went_by_another_spelling_of_its_name_came_again() {
        let dir = TempDir::new().expect("temp dir");
        if !ignores_case(&dir) {
            return;
        }
        let (projects, away) = (made(&dir, "Projects"), dir.path().join("Away"));
        let inside = projects.join("2026");
        std::fs::create_dir(&inside).expect("a folder in it");
        let mut seen = FoldersSeen::default();
        assert!(seen.came(&projects));
        assert!(seen.came(&inside));

        std::fs::rename(&projects, &away).expect("move away");
        seen.went(&dir.path().join("projects"));
        std::fs::rename(&away, &projects).expect("put back");

        assert!(seen.came(&projects));
        assert!(seen.came(&inside));
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_closed_to_jotra_comes_until_it_opens() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("temp dir");
        let projects = made(&dir, "Projects");
        let allow = |mode| {
            std::fs::set_permissions(&projects, std::fs::Permissions::from_mode(mode))
                .expect("set the permissions");
        };
        let mut seen = FoldersSeen::default();
        assert!(seen.came(&projects));

        // What is in it can be listed with the second and not looked at.
        for closed in [0o000, 0o600] {
            allow(closed);
            let named = [seen.came(&projects), seen.came(&projects)];
            let is_closed = std::fs::metadata(projects.join(".")).is_err();
            allow(0o755);
            // No folder is closed to root.
            if !is_closed {
                return;
            }
            assert_eq!(named, [true, true], "nothing of it was seen");
            assert!(seen.came(&projects), "it opened after {closed:o}");
            assert!(!seen.came(&projects));
        }
    }

    #[test]
    fn a_file_and_a_path_holding_nothing_are_no_folder() {
        let dir = TempDir::new().expect("temp dir");
        let file = dir.path().join("Plan.md");
        std::fs::write(&file, "text").expect("write");
        let mut seen = FoldersSeen::default();

        assert!(!seen.came(&file));
        assert!(!seen.came(&dir.path().join("Gone")));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_folder_is_no_folder() {
        let dir = TempDir::new().expect("temp dir");
        let (projects, link) = (made(&dir, "Projects"), dir.path().join("Link"));
        std::os::unix::fs::symlink(&projects, &link).expect("a link");

        assert!(!FoldersSeen::default().came(&link));
    }
}
