use std::path::{Path, PathBuf};

use jotra_core::buffer::document::BufferStatus;
use jotra_core::notes::containment::lookup;

use crate::buffer_store::BufferStore;
use crate::errors::StorageResult;

/// What the startup check found that does not line up.
pub struct ConsistencyReport {
    /// Files still sitting in the retired mirror directory. After the notes
    /// migration this is empty; anything left is text the migration could not
    /// place, kept rather than deleted.
    pub orphan_files: Vec<String>,
    /// Ids of notes whose file is missing: either the row never reached one,
    /// or the path it names is gone.
    pub missing_files: Vec<String>,
}

/// Compares the database against the files the notes live in and reports
/// anything that does not line up.
///
/// This is used at startup to detect corruption from partial writes, manual
/// file edits, or an interrupted migration. The check is read-only; callers
/// decide how to repair.
pub struct ConsistencyChecker<'a> {
    store: &'a BufferStore,
}

impl<'a> ConsistencyChecker<'a> {
    /// Borrows an existing [`BufferStore`] for inspection. Borrowing (rather
    /// than owning) lets the boot path run the check and keep using the store.
    pub fn new(store: &'a BufferStore) -> Self {
        Self { store }
    }

    /// Runs the check and returns a [`ConsistencyReport`].
    pub fn check(&self) -> StorageResult<ConsistencyReport> {
        self.on_record()?.check()
    }

    /// What the database says of every note, for a caller that lets the store
    /// go before [`FilesOnRecord::check`] asks the disk about all of them.
    pub fn on_record(&self) -> StorageResult<FilesOnRecord> {
        let mut rows = self.store.list_by_status(BufferStatus::Active)?;
        rows.extend(self.store.list_by_status(BufferStatus::History)?);
        Ok(FilesOnRecord {
            buffers_dir: self.store.buffers_dir().to_path_buf(),
            notes: rows
                .into_iter()
                .map(|row| (row.id, row.source_path.map(PathBuf::from)))
                .collect(),
        })
    }
}

/// Every note and the file its row names, copied off the store
/// ([`ConsistencyChecker::on_record`]).
pub struct FilesOnRecord {
    buffers_dir: PathBuf,
    notes: Vec<(String, Option<PathBuf>)>,
}

impl FilesOnRecord {
    /// Compares the rows with the disk. A file on a share that stopped
    /// answering holds this up for as long as the share does, so nobody waits
    /// for it.
    pub fn check(&self) -> StorageResult<ConsistencyReport> {
        let mut orphan_files = Vec::new();
        if self.buffers_dir.exists() {
            for entry in std::fs::read_dir(&self.buffers_dir)? {
                let entry = entry?;
                orphan_files.push(entry.file_name().to_string_lossy().into_owned());
            }
        }

        let is_there = |path: &Path| lookup::metadata(path).is_ok();
        let missing_files = self
            .notes
            .iter()
            .filter(|(_, path)| !path.as_deref().is_some_and(is_there))
            .map(|(id, _)| id.clone())
            .collect();

        Ok(ConsistencyReport {
            orphan_files,
            missing_files,
        })
    }
}
