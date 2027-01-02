//! The listing of a notes folder on an exFAT disk. A Mac lists the names on one
//! in a spelling of its own, whichever the files were made in, and the index
//! and every other answer have the name their path resolves to.
#![cfg(target_os = "macos")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use jotra_core::config::FileExtension;
use jotra_core::notes::host::{Capability, NoteHost};
use jotra_core::workspace::is_mac_attributes_name;
use jotra_storage::note_host::NoteHostImpl;
use jotra_storage::notes_index::index_key;
use jotra_storage::paths::relative_slug;
use tempfile::TempDir;

/// How often a step is tried: `hdiutil` answers "Resource busy" while the
/// system is still looking at a disk it just mounted.
const ATTEMPTS: u32 = 10;

/// A small exFAT disk, mounted in a folder of its own out of Finder's sight.
struct ExfatDisk {
    root: PathBuf,
    _files: TempDir,
}

impl ExfatDisk {
    fn mounted() -> Self {
        let files = TempDir::new().expect("temp dir");
        let folder = files.path().canonicalize().expect("canonical temp dir");
        let image = folder.join("disk.dmg");
        let disk = Self {
            root: folder.join("disk"),
            _files: files,
        };
        std::fs::create_dir(&disk.root).expect("the mount point");
        hdiutil(
            Command::new("hdiutil")
                .args(["create", "-ov", "-size", "16m", "-fs", "ExFAT", "-quiet"])
                .args(["-volname", "jotra-test"])
                .arg(&image),
        );
        hdiutil(
            Command::new("hdiutil")
                .args(["attach", "-nobrowse", "-quiet", "-mountpoint"])
                .arg(&disk.root)
                .arg(&image),
        );
        disk
    }
}

impl Drop for ExfatDisk {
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

/// The Markdown files under `folder`, at any depth, as it lists them, without
/// the files a Mac writes beside them on this disk.
fn notes_in(folder: &Path) -> Vec<PathBuf> {
    let mut notes = Vec::new();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(folder) = folders.pop() {
        // The system keeps folders of its own on a disk, closed to the rest.
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries {
            let entry = entry.expect("an entry");
            let path = entry.path();
            if is_mac_attributes_name(&entry.file_name().to_string_lossy()) {
                continue;
            }
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|extension| extension == "md") {
                notes.push(path);
            }
        }
    }
    notes
}

#[test]
fn a_listing_spells_and_orders_the_notes_as_the_index_does() {
    let disk = ExfatDisk::mounted();
    for name in [
        "Zebra.md",
        "\u{c9}clair.md",
        "Re\u{301}sume\u{301}.md",
        "\u{623}\u{641}\u{643}\u{627}\u{631}.md",
        "R\u{e9}union/Plan.md",
        "R\u{e9}union/\u{c9}t\u{e9}.md",
        // The sign that doubles an Arabic letter, typed before its vowel and
        // listed after it.
        "\u{645}\u{62d}\u{645}\u{651}\u{64e}\u{62f}.md",
        // A Greek stop, listed as the dot it looks like, and a sign made of two
        // characters, listed as one.
        "\u{3ba}\u{3b1}\u{387}.md",
        "a =\u{338} b.md",
    ] {
        let file = disk.root.join(name);
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("a folder");
        std::fs::write(&file, "text").expect("a file");
    }
    let host = NoteHostImpl::open(
        &disk.root,
        None,
        [Capability::ListNotes, Capability::ReadNote]
            .into_iter()
            .collect(),
        FileExtension::Md,
    )
    .expect("open the host");
    let in_folder = |path: &str| {
        relative_slug(host.notes_root(), Path::new(path)).expect("a path in the folder")
    };
    let listed = |prefix: Option<&str>, after: Option<&str>, limit: usize| -> Vec<String> {
        let notes = host.list_notes(prefix, after, limit).expect("list");
        notes.iter().map(|note| in_folder(&note.path)).collect()
    };
    let mut indexed: Vec<String> = notes_in(&disk.root)
        .iter()
        .map(|note| in_folder(&index_key(note)))
        .collect();
    indexed.sort_unstable();

    assert_eq!(listed(None, None, usize::MAX), indexed);
    for (at, path) in indexed.iter().enumerate() {
        // The system does not find every file by the name it lists.
        if disk.root.join(path).exists() {
            let asked = host.note_summary(path).expect("a note");
            assert_eq!(in_folder(&asked.path), *path);
        }
        let rest = &indexed[at + 1..];
        assert_eq!(
            listed(None, Some(path), 2),
            rest[..rest.len().min(2)],
            "after {path}"
        );
    }

    let folder = index_key(&disk.root.join("R\u{e9}union"));
    let as_listed = std::fs::read_dir(&disk.root)
        .expect("the disk")
        .map(|entry| entry.expect("an entry").path())
        .find(|path| index_key(path) == folder)
        .expect("the folder");
    let inside: Vec<&String> = indexed
        .iter()
        .filter(|path| path.starts_with(&format!("{}/", in_folder(&folder))))
        .collect();
    assert!(inside.len() >= 2, "{inside:?}");
    for spelling in [folder.as_str(), as_listed.to_str().expect("UTF-8")] {
        let prefix = in_folder(spelling) + "/";
        let scoped = listed(Some(&prefix), None, usize::MAX);
        assert_eq!(scoped.iter().collect::<Vec<_>>(), inside, "{prefix}");
    }
}
