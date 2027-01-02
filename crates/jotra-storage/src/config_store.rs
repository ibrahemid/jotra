use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use jotra_core::config::{ConfigText, JotraConfig, LenientConfig};
use jotra_core::hash::{digest_hex, sha256_bytes, Sha256Digest};
use jotra_core::text_encoding::TextEncoding;

use crate::atomic::{persist_retry_delay, prepare_replacement, retry_while_in_use, PlaceFailure};
use crate::errors::{StorageError, StorageResult};

/// Most links a config write follows before it calls the chain a loop. macOS
/// resolves at most 32 links in a path (`MAXSYMLINKS`) and Linux 40, so a
/// chain the write follows is one a read can follow on both.
const MAX_LINK_HOPS: usize = 32;

/// What the store last saw config.toml hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Known {
    /// It has not looked.
    Nothing,
    NoFile,
    Bytes(Sha256Digest),
}

/// TOML-backed configuration store.
///
/// The store reads and writes [`JotraConfig`] at a single path. A missing
/// file is treated as "use defaults" to keep fresh installs friction-free.
///
/// It keeps the digest of the bytes it last read or wrote, so an edit another
/// program made is told from its own write ([`Self::read_edit`]) and is never
/// written over unread ([`Self::write_serialized`]).
pub struct ConfigStore {
    path: PathBuf,
    known: Mutex<Known>,
    unsaved_from: Mutex<Option<JotraConfig>>,
}

impl ConfigStore {
    /// Constructs a store rooted at `path`.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            known: Mutex::new(Known::Nothing),
            unsaved_from: Mutex::new(None),
        }
    }

    /// Reads the configuration file, returning defaults if it does not
    /// exist. An edit read here is still one to [`Self::read_edit`].
    ///
    /// # Errors
    ///
    /// [`StorageError::TomlParse`] when the file does not read in full, as one
    /// that is not saved as UTF-8 never does, and [`StorageError::Io`] when it
    /// is there and cannot be read.
    pub fn read(&self) -> StorageResult<JotraConfig> {
        match self.read_bytes()? {
            Some(bytes) => Ok(ConfigText::decode(&bytes).parse()?),
            None => Ok(JotraConfig::default()),
        }
    }

    /// Reads the configuration for the running app: every value that reads is
    /// kept and each one that does not is named
    /// ([`JotraConfig::parse_lenient`], ADR-048). Answers the file's text as
    /// well, empty when there is no file, for the other things a launch reads
    /// out of it.
    ///
    /// # Errors
    ///
    /// [`StorageError::Io`] when the file is there and cannot be read.
    pub fn read_lenient(&self) -> StorageResult<(LenientConfig, String)> {
        let bytes = self.read_bytes()?;
        self.note(bytes.as_deref());
        let Some(bytes) = bytes else {
            let fresh = LenientConfig {
                config: JotraConfig::default(),
                diagnostics: Vec::new(),
            };
            return Ok((fresh, String::new()));
        };
        let text = ConfigText::decode(&bytes);
        Ok((text.parse_lenient(), text.into_text()))
    }

    /// Reads the file as [`Self::read_lenient`] does when another program has
    /// written it since this store last read or wrote it. `None` when none has,
    /// or there is no file.
    ///
    /// # Errors
    ///
    /// [`StorageError::SourceChangedOnDisk`] when the file was emptied, which
    /// is how a program that writes in place starts: what it saves is still to
    /// come. [`StorageError::Io`] when the file is there and cannot be read.
    pub fn read_edit(&self) -> StorageResult<Option<LenientConfig>> {
        let Some((bytes, digest)) = self.read_unknown()? else {
            return Ok(None);
        };
        if bytes.is_empty() {
            return Err(self.changed_on_disk(digest));
        }
        self.note(Some(&bytes));
        Ok(Some(ConfigText::decode(&bytes).parse_lenient()))
    }

    /// The file's text as it stands, empty when there is no file.
    ///
    /// # Errors
    ///
    /// [`StorageError::NotInEncoding`] when the file is not UTF-8, and
    /// [`StorageError::Io`] when it is there and cannot be read.
    pub fn read_text(&self) -> StorageResult<String> {
        let Some(bytes) = self.read_bytes()? else {
            return Ok(String::new());
        };
        String::from_utf8(bytes).map_err(|_| StorageError::NotInEncoding {
            encoding: TextEncoding::utf8(),
        })
    }

    /// Keeps `before`, the settings as they were, when a change to them stays
    /// out of the file. The first one kept stands until
    /// [`Self::take_unsaved_from`].
    pub fn keep_unsaved_from(&self, before: &JotraConfig) {
        self.unsaved_from
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(|| before.clone());
    }

    /// Takes what [`Self::keep_unsaved_from`] kept: what the running copy holds
    /// differently from it is not in the file. `None` when nothing is missing
    /// there.
    pub fn take_unsaved_from(&self) -> Option<JotraConfig> {
        self.unsaved_from
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// The file's bytes, or `None` when there is no file.
    fn read_bytes(&self) -> StorageResult<Option<Vec<u8>>> {
        if !self.path.exists() {
            return Ok(None);
        }
        let read = || std::fs::read(&self.path);
        let bytes = if cfg!(windows) {
            retry_while_in_use(read, |attempt| {
                std::thread::sleep(persist_retry_delay(attempt))
            })
        } else {
            read()
        };
        match bytes {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// The file's bytes and their digest, when they are not the ones this store
    /// last read or wrote.
    fn read_unknown(&self) -> StorageResult<Option<(Vec<u8>, Sha256Digest)>> {
        let Some(bytes) = self.read_bytes()? else {
            return Ok(None);
        };
        let digest = sha256_bytes(&bytes);
        Ok((self.known() != Known::Bytes(digest)).then_some((bytes, digest)))
    }

    fn known(&self) -> Known {
        *self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes `bytes`, or no file, as what the file is known to hold.
    fn note(&self, bytes: Option<&[u8]>) {
        let known = bytes.map_or(Known::NoFile, |bytes| Known::Bytes(sha256_bytes(bytes)));
        *self.known.lock().unwrap_or_else(PoisonError::into_inner) = known;
    }

    fn changed_on_disk(&self, digest: Sha256Digest) -> StorageError {
        StorageError::SourceChangedOnDisk {
            path: self.path.to_string_lossy().into_owned(),
            disk_hash: digest_hex(digest),
            conflict_copy: None,
        }
    }

    /// Serializes `config` to the exact TOML bytes that [`write`] will
    /// persist to disk.
    ///
    /// Exposed so callers can fingerprint the bytes for the file
    /// watcher's ignore set before the write hits disk, guaranteeing the
    /// fingerprint matches what the watcher later reads back.
    ///
    /// [`write`]: Self::write
    pub fn serialize(&self, config: &JotraConfig) -> StorageResult<String> {
        Ok(toml::to_string(config)?)
    }

    /// Writes already-serialized config `contents` to disk, creating the
    /// folder that holds it if needed.
    ///
    /// The bytes go to a sibling temp file that is renamed over the config, as
    /// [`write_atomic`] does, so a crash or a reader in the middle of a write
    /// finds the previous settings or the new ones, never an empty or partial
    /// file. The file is looked at once more right before the rename, and one
    /// that holds an edit this store has not read is left as it is. A
    /// `config.toml` that is a symlink, such as one into a dotfiles
    /// checkout, is followed to the file at the end of its links and that
    /// file replaced, so every link survives. A hard-linked one is refused
    /// rather than split from its other name ([`AtomicWriteError::HardLinked`]).
    ///
    /// The rename gives the config a new inode, which is why the app's
    /// watcher follows the folder rather than the file. It fingerprints this
    /// exact `contents` before the write and reads the file back after the
    /// debounce window, so it recognises the write as Jotra's own and never
    /// echoes it as an external change (`commands::config::persist_config`
    /// and the watcher handler in the app crate).
    ///
    /// # Errors
    ///
    /// [`StorageError::SourceChangedOnDisk`] when the file holds an edit to
    /// read first, [`StorageError::AtomicWrite`] when the config cannot be
    /// replaced in one step, and [`StorageError::Io`] when it cannot be read,
    /// its folder cannot be created, a link on the way cannot be read, or the
    /// links loop. The file on disk is unchanged in every case.
    ///
    /// [`AtomicWriteError::HardLinked`]: crate::atomic::AtomicWriteError::HardLinked
    /// [`write_atomic`]: crate::atomic::write_atomic
    pub fn write_serialized(&self, contents: &str) -> StorageResult<()> {
        let target = self.write_target()?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut prepared = prepare_replacement(&target, contents.as_bytes())?;
        let mut attempt = 0;
        let placed = loop {
            self.refuse_over_an_edit()?;
            match prepared.try_place(&target, attempt) {
                Ok(placed) => break placed,
                Err(PlaceFailure::Failed(error)) => return Err(error.into()),
                Err(PlaceFailure::InUse(back)) => {
                    std::thread::sleep(persist_retry_delay(attempt));
                    prepared = back;
                    attempt += 1;
                }
            }
        };
        placed.finish();
        self.note(Some(contents.as_bytes()));
        Ok(())
    }

    /// A store that never read the file has nothing to tell an edit by.
    fn refuse_over_an_edit(&self) -> StorageResult<()> {
        if self.known() == Known::Nothing {
            return Ok(());
        }
        match self.read_unknown()? {
            Some((_, digest)) => Err(self.changed_on_disk(digest)),
            None => Ok(()),
        }
    }

    /// The file a write replaces: the config path itself, or the file at the
    /// end of the links it leads through.
    ///
    /// The rename replaces a symlink rather than writing through it, so every
    /// link on the way is followed here and the first path that is not a
    /// link is the one replaced. Each hop is joined onto the canonical path of
    /// the folder holding the link it came from, which is how the OS reads a
    /// relative link: a `..` in it steps out of the folder the link really sits
    /// in, even when that folder was reached through a directory link or a
    /// junction. Joined onto the path as written, Windows would collapse the
    /// `..` against that path instead.
    /// Following the chain hop by hop rather than canonicalising it treats a
    /// target that exists and one not written yet alike: a chain that ends in
    /// nothing has the file created at its end, and no link in it is replaced.
    /// A chain of more than [`MAX_LINK_HOPS`] links is a loop and is refused.
    fn write_target(&self) -> StorageResult<PathBuf> {
        let mut current = self.path.clone();
        let mut hops = 0;
        while current.is_symlink() {
            if hops == MAX_LINK_HOPS {
                // `ErrorKind::FilesystemLoop` is not stable at this crate's
                // rust-version, so a loop reads as a config path that leads to
                // no file.
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "{} leads through more than {MAX_LINK_HOPS} links without reaching a file",
                        self.path.display()
                    ),
                )
                .into());
            }
            let link = std::fs::read_link(&current)?;
            let folder = current
                .parent()
                .filter(|folder| !folder.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            current = std::fs::canonicalize(folder)?.join(link);
            hops += 1;
        }
        Ok(current)
    }

    /// Serializes and atomically writes `config` to disk.
    pub fn write(&self, config: &JotraConfig) -> StorageResult<()> {
        let contents = self.serialize(config)?;
        self.write_serialized(&contents)
    }

    /// Returns the filesystem path this store reads from and writes to.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn write_then_read_round_trips() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("nested").join("config.toml"));
        let config = JotraConfig::default();

        store.write(&config).unwrap();
        let read_back = store.read().unwrap();

        assert_eq!(read_back, config);
    }

    #[test]
    fn serialize_matches_bytes_written_to_disk() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.toml"));
        let config = JotraConfig::default();

        let serialized = store.serialize(&config).unwrap();
        store.write(&config).unwrap();
        let on_disk = std::fs::read_to_string(store.path()).unwrap();

        assert_eq!(serialized, on_disk);
    }

    const EDIT: &str = "[editor]\nfont_size = 20\n";

    fn font_size(read: Option<LenientConfig>) -> Option<u32> {
        read.map(|read| read.config.editor.font_size)
    }

    #[test]
    fn an_edit_is_what_the_store_has_neither_read_nor_written() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.toml"));
        store.read_lenient().unwrap();
        assert!(store.read_edit().unwrap().is_none(), "no file");

        std::fs::write(store.path(), EDIT).unwrap();
        assert_eq!(store.read().unwrap().editor.font_size, 20);
        assert_eq!(font_size(store.read_edit().unwrap()), Some(20));
        assert!(store.read_edit().unwrap().is_none(), "read already");

        store.write(&JotraConfig::default()).unwrap();
        assert!(store.read_edit().unwrap().is_none(), "the store's own");

        std::fs::write(store.path(), EDIT).unwrap();
        store.read_lenient().unwrap();
        std::fs::write(store.path(), EDIT).unwrap();
        assert!(store.read_edit().unwrap().is_none(), "the same bytes");

        std::fs::write(store.path(), "[editor\n").unwrap();
        let broken = store.read_edit().unwrap().expect("an edit");
        assert_eq!(broken.diagnostics.len(), 1);

        std::fs::remove_file(store.path()).unwrap();
        assert!(store.read_edit().unwrap().is_none(), "removed");
    }

    #[test]
    fn no_write_lands_on_an_edit_the_store_has_not_read() {
        for at_first in [None, Some("[editor]\nfont_size = 14\n")] {
            let dir = tempdir().unwrap();
            let store = ConfigStore::new(dir.path().join("config.toml"));
            if let Some(text) = at_first {
                std::fs::write(store.path(), text).unwrap();
            }
            store.read_lenient().unwrap();

            std::fs::write(store.path(), EDIT).unwrap();
            let refused = store.write(&JotraConfig::default());
            assert!(
                matches!(refused, Err(StorageError::SourceChangedOnDisk { .. })),
                "{refused:?}"
            );
            assert_eq!(std::fs::read_to_string(store.path()).unwrap(), EDIT);
            let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
            assert_eq!(left.len(), 1, "no temp file is left: {left:?}");

            store.read_edit().unwrap().expect("an edit");
            store.write(&JotraConfig::default()).unwrap();
            assert_eq!(store.read().unwrap(), JotraConfig::default());

            // A file that went away is written again.
            std::fs::remove_file(store.path()).unwrap();
            store.write(&JotraConfig::default()).unwrap();
            assert!(store.path().exists());
        }
    }

    #[test]
    fn an_emptied_file_is_no_edit_until_it_is_read_for_what_it_is() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.toml"));
        store.write(&JotraConfig::default()).unwrap();

        std::fs::write(store.path(), "").unwrap();
        for _ in 0..2 {
            let refused = store.read_edit();
            assert!(
                matches!(refused, Err(StorageError::SourceChangedOnDisk { .. })),
                "{refused:?}"
            );
        }

        let (read, _) = store.read_lenient().unwrap();
        assert!(read.diagnostics.is_empty());
        assert!(store.read_edit().unwrap().is_none());
        store.write(&JotraConfig::default()).unwrap();
    }

    #[test]
    fn a_file_that_is_not_utf_8_is_read_as_one_that_is_not_toml() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.toml"));
        let text = "[editor]\nfont_size = 20\n\n[notes]\nroot = '/Notes'\n";
        let units = text.encode_utf16().flat_map(u16::to_le_bytes);
        let bytes: Vec<u8> = [0xFF, 0xFE].into_iter().chain(units).collect();
        std::fs::write(store.path(), &bytes).unwrap();

        assert!(matches!(store.read(), Err(StorageError::TomlParse(_))));
        assert!(matches!(
            store.read_text(),
            Err(StorageError::NotInEncoding { .. })
        ));
        let edit = store.read_edit().unwrap().expect("an edit");
        let (read, raw) = store.read_lenient().unwrap();
        assert_eq!(edit, read);
        assert_eq!(raw, text);
        assert_eq!(read.diagnostics.len(), 1);
        assert!(read.diagnostics[0].encoding.is_some());
        assert_eq!(read.config.notes.root.as_deref(), Some("/Notes"));
        assert_eq!(read.config.editor, JotraConfig::default().editor);
        assert_eq!(std::fs::read(store.path()).unwrap(), bytes);
    }

    #[test]
    fn what_the_file_misses_is_told_from_the_first_settings_kept() {
        let store = ConfigStore::new(PathBuf::from("config.toml"));
        assert_eq!(store.take_unsaved_from(), None);
        let first = JotraConfig::default();
        let mut second = first.clone();
        second.editor.font_size = 20;

        store.keep_unsaved_from(&first);
        store.keep_unsaved_from(&second);

        assert_eq!(store.take_unsaved_from(), Some(first));
        assert_eq!(store.take_unsaved_from(), None);
    }
}
