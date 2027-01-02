//! A small Mac OS Extended disk, mounted for one test.
//!
//! It stores names decomposed, which APFS does not show, and it has a Trash of
//! its own, so the system's own call runs without reaching the user's.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tempfile::TempDir;

/// How often a step is tried: `hdiutil` answers "Resource busy" while the
/// system is still looking at a disk it just mounted.
const ATTEMPTS: u32 = 10;

pub struct DiskImage {
    image: PathBuf,
    root: PathBuf,
    _files: TempDir,
}

impl DiskImage {
    /// Makes an empty disk and mounts it in a folder of its own, out of
    /// Finder's sight.
    pub fn mounted() -> Self {
        let files = TempDir::new().expect("temp dir");
        let folder = files.path().canonicalize().expect("canonical temp dir");
        let disk = Self {
            image: folder.join("disk.dmg"),
            root: folder.join("disk"),
            _files: files,
        };
        std::fs::create_dir(&disk.root).expect("the mount point");
        hdiutil(
            Command::new("hdiutil")
                .args(["create", "-ov", "-size", "8m", "-fs", "HFS+", "-quiet"])
                .args(["-volname", "jotra-test"])
                .arg(&disk.image),
        );
        disk.attach(&[]);
        disk
    }

    /// The disk's top folder.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Mounts the disk again so that nothing on it can be written.
    #[allow(dead_code)]
    pub fn remount_read_only(&self) {
        hdiutil(
            Command::new("hdiutil")
                .args(["detach", "-force", "-quiet"])
                .arg(&self.root),
        );
        self.attach(&["-readonly"]);
    }

    fn attach(&self, options: &[&str]) {
        hdiutil(
            Command::new("hdiutil")
                .args(["attach", "-nobrowse", "-quiet"])
                .args(options)
                .arg("-mountpoint")
                .arg(&self.root)
                .arg(&self.image),
        );
    }
}

impl Drop for DiskImage {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-force", "-quiet"])
            .arg(&self.root)
            .status();
    }
}

fn hdiutil(command: &mut Command) {
    for attempt in 1..=ATTEMPTS {
        let output = command.output().expect("run hdiutil");
        if output.status.success() {
            return;
        }
        assert!(
            attempt < ATTEMPTS,
            "{command:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}
