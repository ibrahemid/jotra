//! A folder standing in for the system's Trash, so that no test reaches the
//! user's.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use jotra_storage::errors::StorageResult;
use jotra_tauri_lib::commands::notes::delete_note_handing;
use jotra_tauri_lib::state::AppState;
use tempfile::TempDir;

pub struct StandInTrash {
    folder: TempDir,
}

impl StandInTrash {
    pub fn new() -> Self {
        Self {
            folder: TempDir::new().expect("temp dir"),
        }
    }

    /// Takes a file and says where it put it, as the Trash of macOS does.
    pub fn take(&self, path: &Path) -> StorageResult<Option<PathBuf>> {
        let place = self.place_of(path);
        std::fs::rename(path, &place)?;
        Ok(Some(place))
    }

    /// Takes a file and says nothing, as the trash of Windows and Linux does.
    pub fn take_silently(&self, path: &Path) -> StorageResult<Option<PathBuf>> {
        self.take(path).map(|_| None)
    }

    /// [`delete_note_handing`] with this trash.
    pub fn delete(&self, state: &AppState, id: &str) -> Result<Option<String>, String> {
        delete_note_handing(state, id, &|path| self.take(path))
    }

    /// [`StandInTrash::delete`] with a trash that says nothing.
    pub fn delete_silently(&self, state: &AppState, id: &str) -> Result<Option<String>, String> {
        delete_note_handing(state, id, &|path| self.take_silently(path))
    }

    /// The names it holds, in order.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.folder.path())
            .expect("read the trash")
            .map(|entry| {
                let name = entry.expect("an entry").file_name();
                name.to_string_lossy().into_owned()
            })
            .collect();
        names.sort();
        names
    }

    fn place_of(&self, path: &Path) -> PathBuf {
        let name = path.file_name().expect("a file name");
        self.folder.path().join(name)
    }
}
