use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::buffer::document::BufferDocument;
use crate::hash::{sha256_bytes, Sha256Digest};
use crate::notes::guard::DiskState;
use crate::notes::line_ending::LineEnding;
use crate::text_encoding::TextEncoding;

/// Maximum number of session markers retained per database.
///
/// A marker records whether a session is running or ended cleanly and holds
/// no text (ADR-044). Older markers are pruned on each write so the table
/// stays bounded.
pub const MAX_SNAPSHOTS: usize = 5;

/// How long the shutdown path waits for the frontend to confirm it flushed
/// before exiting anyway. A quit that hangs on an unresponsive webview is a
/// worse failure than a quit that loses the last debounce window.
pub const QUIT_FLUSH_TIMEOUT: Duration = Duration::from_millis(2000);

/// How much longer it waits while something is dictated: the frontend first
/// inserts what was already said, and transcribing that takes seconds.
pub const DICTATION_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the shutdown path waits for the frontend, by whether something is
/// dictated.
pub fn quit_flush_limit(dictating: bool) -> Duration {
    if dictating {
        QUIT_FLUSH_TIMEOUT + DICTATION_FLUSH_TIMEOUT
    } else {
        QUIT_FLUSH_TIMEOUT
    }
}

/// Whether the shutdown path should stop waiting and exit.
pub fn should_force_exit(waited: Duration, limit: Duration, flush_confirmed: bool) -> bool {
    flush_confirmed || waited >= limit
}

/// A note whose text came out of the unsaved-text journal, for the window: one
/// the launch restored, or one whose tab is handed its text.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecoveredBuffer {
    /// Buffer id.
    pub id: String,
    /// The text the journal held for it.
    pub content: String,
    /// Nothing was written, so this content is the last copy of it: the note's
    /// file was deleted, or the launch could not give a note with no file its
    /// first one. Set by the launch, not by the journal.
    #[serde(default)]
    pub removed_on_disk: bool,
    /// The first file the launch could not make for a note that never had
    /// one, which the tab names in place of a deleted file. Set with
    /// `removed_on_disk`, and `None` for a note whose file was deleted.
    #[serde(default)]
    pub unmade_file: Option<UnmadeFile>,
    /// The note's file is there and does not hold this text, and the text could
    /// be written nowhere. The tab shows it, and its next save tries again.
    #[serde(default)]
    pub not_saved: bool,
    /// The files the launch wrote this note's texts to instead of the note's
    /// own, newest text first.
    #[serde(default)]
    pub copies: Vec<String>,
    /// The row of the tab Jotra opened for text with no note, which a page that
    /// has listed its tabs does not know of yet.
    #[serde(default)]
    pub tab: Option<BufferDocument>,
}

/// The first file a launch could not make for a note: its name, and the
/// folder it was to be made in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnmadeFile {
    /// The file's name, as the note's first save would have given it.
    pub name: String,
    /// The name of the folder it was to be made in.
    pub folder: String,
}

/// A database of Jotra's own that a launch found damaged and started anew.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplacedDatabase {
    /// What it held, which starts empty now.
    pub held: DatabaseContents,
    /// The name of the file the damaged one is kept in, in the data folder.
    pub kept_as: String,
}

/// What one of Jotra's own databases holds. None of it is anybody's file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseContents {
    /// The open and the recent files, with the search index over them.
    Files,
    /// The earlier versions of them.
    Versions,
}

/// What a relaunch does with the text the journal kept for a note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryPlan {
    /// Write it into the note's file.
    Write,
    /// Leave the path alone. The text goes to the tab instead, which comes up
    /// removed on disk with the ways out of that state.
    Withhold,
}

/// Decides whether a relaunch may write a note's recovered text to its path.
///
/// A note that never had a file has one minted for it at the relaunch, and the
/// journal is the only place its text is, so the write is what saves it. A
/// note that had a file and no longer has one is a file somebody deleted, and
/// writing it back at the next launch puts back what was thrown away, on every
/// device in a synced folder. That is the harm ADR-033 decision 14 exists to
/// avoid, and a relaunch is no better a moment for it than a save is. Its text
/// is handed to the tab instead (decision 15).
pub fn plan_recovery(had_file: bool, file_is_there: bool) -> RecoveryPlan {
    if had_file && !file_is_there {
        RecoveryPlan::Withhold
    } else {
        RecoveryPlan::Write
    }
}

/// Whether a relaunch reads a note's file of `size_bytes` to compare it with
/// the text the journal kept for the note.
///
/// A file over the size Jotra opens without asking is read only once the person
/// says Open, and its tab comes up unread until then
/// ([`crate::file_ops::FileOpenMode::LargeFileConfirm`]). A relaunch that read
/// it to compare would be that read with nobody asked, so the text goes beside
/// the file and the file is left unread, as one whose bytes are not on this
/// machine is.
pub fn reads_file_to_restore(size_bytes: u64) -> bool {
    matches!(
        crate::file_ops::classify_size(size_bytes, false),
        crate::file_ops::FileOpenMode::Normal | crate::file_ops::FileOpenMode::LargeFile
    )
}

/// Where a launch writes journaled text that has no row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrphanPlan {
    /// Beside the file the entry names, as a dated copy.
    BesideItsFile,
    /// In the notes folder, as a dated copy named for the file the entry
    /// names, or for the day when it names none.
    InNotesFolder,
}

/// Decides where a launch writes text whose note's row was deleted
/// ("Remove from history", "Clear history"), or that was typed before its file
/// opened.
///
/// The entry keeps its own lifetime, so the text still reaches a file: there
/// is no row to hand it to a tab. A dated copy goes beside the file the
/// entry names while that file is there, which is where the person will look.
/// A file that is gone was deleted, and a copy in the folder somebody cleared
/// is a file they did not ask for (ADR-033 decision 15), so the text goes to
/// the notes folder instead, as it does for a note that never had a file. Text
/// that neither folder takes gets a tab of its own ([`orphan_title`]).
pub fn plan_orphan_recovery(file_is_there: bool) -> OrphanPlan {
    if file_is_there {
        OrphanPlan::BesideItsFile
    } else {
        OrphanPlan::InNotesFolder
    }
}

/// What the tab opened for journaled text that has no note is called, and the
/// file it gets after the tab: the name its dated copy would have had, without
/// the extension. `path` is the file the entry names.
///
/// Such text can be a part of that file's, so a tab called as the file is would
/// stand for the whole of it.
pub fn orphan_title(path: Option<&str>, now: DateTime<Utc>) -> String {
    let dated = crate::notes::date_stem(now);
    let name = path
        .and_then(|path| Path::new(path).file_name())
        .map(|name| name.to_string_lossy());
    let stem = match &name {
        Some(name) => {
            crate::notes::sanitize_title_or(crate::notes::copy_name_parts(name).0, &dated)
        }
        None => dated,
    };
    crate::notes::recovered_file_name(&stem, "", now)
}

/// Outcome of comparing an entry of a 0.5 session snapshot against the
/// persisted buffer state.
#[derive(Debug, Clone, PartialEq)]
pub enum RecoveryResolution {
    /// The snapshot is newer than the stored buffer; use snapshot content.
    Restore,
    /// The stored buffer is at least as recent; discard snapshot entry.
    Ignore,
    /// No snapshot entry exists for this buffer; nothing to do.
    NoSnapshot,
}

/// Compares timestamps to decide whether a snapshot entry should override
/// the stored buffer content.
///
/// The rule a 0.5 relaunch applied to its crash snapshot. It now decides only
/// which entries of a snapshot left by 0.5 move into the journal at the first
/// launch after the upgrade (ADR-044 §7).
///
/// `snapshot_created_at` and `buffer_updated_at` are ISO 8601 strings as
/// produced by SQLite's `datetime('now')`.
pub fn resolve_recovery(snapshot_created_at: &str, buffer_updated_at: &str) -> RecoveryResolution {
    if snapshot_created_at > buffer_updated_at {
        RecoveryResolution::Restore
    } else {
        RecoveryResolution::Ignore
    }
}

/// Text a note's save could not write, as the unsaved-text journal keeps it
/// (ADR-044).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsavedText {
    /// The entry's own id, which tells two entries of one note apart.
    pub entry_id: i64,
    /// The note's buffer id, or an id no note has for text typed before its file
    /// opened.
    pub buffer_id: String,
    /// The note's file when the entry was written, for the log. The launch
    /// writes to the file the note's row names now, which a move since then
    /// has changed.
    pub path: Option<String>,
    /// What the editor held.
    pub text: String,
    /// When the entry was written.
    pub recorded_at: DateTime<Utc>,
    /// Whether the entry is the text of the tab that typed it, which that
    /// tab's next landed save clears. An entry no tab holds is no save's to
    /// clear, and stays until a launch puts it on disk (ADR-044 §3).
    pub in_tab: bool,
    /// The SHA-256 of the bytes the note's file held when the tab last read or
    /// wrote it, which the text was typed over. `None` when that is not known.
    pub typed_over: Option<Sha256Digest>,
    /// Whether the person has been offered the text since it was typed: a tab a
    /// launch handed it to has shown it, or a file they picked holds it.
    pub offered: bool,
}

impl UnsavedText {
    /// Whether a launch that can put the text in no file opens the closed tab of
    /// its note again for it.
    ///
    /// Nothing else shows the text of a closed note, so its tab comes back, and
    /// only once: closing a tab that has shown the text is the answer to it
    /// ([`Self::offered`]). Text nobody typed brings none back. The tab of a
    /// deleted file leaves what it shows in the journal, typed in or not, and
    /// closing it is letting it go (ADR-033 decision 15).
    ///
    /// `line_ending` and `encoding` are how the note's file is written, which is
    /// what the text is compared with its bytes in. A file that mixed its line
    /// breaks is not matched, and its text counts as typed.
    pub fn reopens_closed_tab(&self, line_ending: LineEnding, encoding: TextEncoding) -> bool {
        let is_what_the_file_held = self.typed_over.is_some_and(|typed_over| {
            encoding
                .encode(&line_ending.apply(&self.text))
                .is_ok_and(|bytes| sha256_bytes(&bytes) == typed_over)
        });
        !self.offered && !is_what_the_file_held
    }
}

/// What the write guard takes as the last look at a file, for text handed back
/// to a tab that has not read it ([`UnsavedText::typed_over`]).
///
/// The tab's save goes through while the file holds the bytes the text was
/// typed over, and is stopped as one that changed once it holds others. With
/// no bytes on record every file but an empty one counts as changed: nobody
/// can say that nothing in it is newer. The time is left out, so no stat can
/// stand in for reading the file
/// ([`crate::notes::guard::metadata_matches_record`]).
pub fn last_seen_before(typed_over: Option<Sha256Digest>) -> DiskState {
    DiskState {
        hash: typed_over.unwrap_or_else(|| sha256_bytes(b"")),
        size: 0,
        mtime: None,
    }
}

/// What became of the text a save carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveLanding {
    /// The note's file holds the text. Also a note with no file and no text,
    /// which had nothing to write.
    Landed,
    /// The note's file was left alone and the text was written beside it, as
    /// the copy a refused save leaves.
    WrittenBeside,
    /// The text reached no file: the file is not downloaded, read-only,
    /// missing, deleted, on a volume that is gone or that stopped answering,
    /// or the note's first file could not be made.
    NotLanded,
    /// The note is read-only (a generated document, a binary file's view), so
    /// a refused write carried nothing the person typed.
    ReadOnlyNote,
}

/// What a save's outcome does to the journal entry of the tab it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalStep {
    /// Keep the text: nothing else holds it.
    Record,
    /// Drop the entry: the text it held has reached a file, or newer text has.
    Clear,
    /// Leave the entry as it is.
    Leave,
}

/// Decides what a save's outcome does to the journal.
///
/// The journal is the one copy of text outside a file ADR-028 §1 allows, and
/// only for text that has not reached one, so a tab's entry lives exactly from
/// the save that could not land to the next save of that tab that does. A copy
/// beside the note is a file holding the text, so it clears the entry as a
/// landed save does. An entry no tab holds is not touched by any save
/// (ADR-044 §3).
pub fn journal_step(landing: SaveLanding) -> JournalStep {
    match landing {
        SaveLanding::Landed | SaveLanding::WrittenBeside => JournalStep::Clear,
        SaveLanding::NotLanded => JournalStep::Record,
        SaveLanding::ReadOnlyNote => JournalStep::Leave,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_whose_file_was_deleted_is_not_written_back_at_the_next_launch() {
        assert_eq!(plan_recovery(true, false), RecoveryPlan::Withhold);
    }

    #[test]
    fn a_note_that_never_had_a_file_is_written_to_the_one_minted_for_it() {
        assert_eq!(plan_recovery(false, false), RecoveryPlan::Write);
    }

    #[test]
    fn a_note_whose_file_is_still_there_goes_through_the_ordinary_guard() {
        assert_eq!(plan_recovery(true, true), RecoveryPlan::Write);
    }

    #[test]
    fn a_file_jotra_opens_without_asking_is_read_to_restore() {
        assert!(reads_file_to_restore(0));
        assert!(reads_file_to_restore(
            crate::file_ops::THRESHOLD_LARGE_BYTES
        ));
    }

    #[test]
    fn a_file_over_the_size_jotra_opens_without_asking_is_left_unread() {
        assert!(!reads_file_to_restore(
            crate::file_ops::THRESHOLD_LARGE_BYTES + 1
        ));
        assert!(!reads_file_to_restore(
            crate::file_ops::THRESHOLD_MAX_BYTES + 1
        ));
    }

    #[test]
    fn text_whose_row_is_gone_goes_beside_its_file_while_the_file_is_there() {
        assert_eq!(plan_orphan_recovery(true), OrphanPlan::BesideItsFile);
    }

    #[test]
    fn text_whose_row_and_file_are_gone_goes_to_the_notes_folder() {
        assert_eq!(plan_orphan_recovery(false), OrphanPlan::InNotesFolder);
    }

    #[test]
    fn a_save_of_text_handed_back_lands_over_the_bytes_it_was_typed_over_alone() {
        use crate::notes::guard::{decide_save, metadata_matches_record, SaveDecision};
        let file = |bytes: &[u8]| DiskState {
            hash: sha256_bytes(bytes),
            size: bytes.len() as u64,
            mtime: Some(std::time::SystemTime::now()),
        };
        let typed = sha256_bytes(b"on disk, typed");
        let last = last_seen_before(Some(sha256_bytes(b"on disk")));
        assert_eq!(
            decide_save(Some(&last), Some(&file(b"on disk")), typed),
            SaveDecision::Proceed
        );
        assert_eq!(
            decide_save(Some(&last), Some(&file(b"theirs")), typed),
            SaveDecision::Refuse
        );
        let unchanged = file(b"on disk");
        assert!(
            !metadata_matches_record(&last, unchanged.size, unchanged.mtime),
            "the file is read, not measured"
        );

        let unknown = last_seen_before(None);
        assert_eq!(
            decide_save(Some(&unknown), Some(&file(b"on disk")), typed),
            SaveDecision::Refuse
        );
        assert_eq!(
            decide_save(Some(&unknown), Some(&file(b"")), typed),
            SaveDecision::Proceed
        );
    }

    #[test]
    fn a_closed_tab_comes_back_for_text_somebody_typed_and_nobody_was_offered() {
        let on_disk = b"caf\xe9\r\nna\xefve\r\n";
        let kept = |text: &str, typed_over: Option<&[u8]>, offered| UnsavedText {
            entry_id: 1,
            buffer_id: "n".to_string(),
            path: None,
            text: text.to_string(),
            recorded_at: Utc::now(),
            in_tab: false,
            typed_over: typed_over.map(sha256_bytes),
            offered,
        };
        let comes_back = |text: &UnsavedText| {
            text.reopens_closed_tab(LineEnding::CrLf, TextEncoding::windows_1252())
        };

        let untouched = "caf\u{e9}\nna\u{ef}ve\n";
        assert!(!comes_back(&kept(untouched, Some(on_disk), false)));
        assert!(comes_back(&kept("caf\u{e9}\n", Some(on_disk), false)));
        assert!(comes_back(&kept("\u{4e2d}", Some(on_disk), false)));
        assert!(comes_back(&kept(untouched, None, false)));
        assert!(!comes_back(&kept("caf\u{e9}\n", Some(on_disk), true)));
        assert!(!comes_back(&kept(untouched, None, true)));
    }

    #[test]
    fn a_tab_opened_for_text_with_no_note_is_named_as_its_copy_would_be() {
        let now = Utc::now();
        let recovered = |stem| crate::notes::recovered_file_name(stem, "", now);
        assert_eq!(
            orphan_title(Some("/notes/Slow plan.md"), now),
            recovered("Slow plan")
        );
        assert_eq!(
            orphan_title(Some("/home/me/.bashrc"), now),
            recovered("bashrc")
        );
        let today = crate::notes::date_stem(now);
        assert_eq!(orphan_title(None, now), recovered(&today));

        let mut buffers = crate::buffer::manager::BufferManager::new();
        for path in ["/notes/a\\b.md", "/notes/ .md", "/notes/CON.txt"] {
            let title = orphan_title(Some(path), now);
            assert!(buffers.create_buffer(Some(title)).is_ok(), "{path}");
        }
    }

    #[test]
    fn a_launch_record_without_an_unmade_file_still_reads() {
        let read: RecoveredBuffer =
            serde_json::from_str(r#"{"id":"n","content":"t","removed_on_disk":true}"#)
                .expect("decode");
        assert_eq!(read.unmade_file, None);
        assert!(!read.not_saved);
        assert!(read.copies.is_empty());
        assert!(read.tab.is_none());
        let unmade = RecoveredBuffer {
            unmade_file: Some(UnmadeFile {
                name: "2026-10-13.txt".to_string(),
                folder: "Jotra".to_string(),
            }),
            ..read
        };
        let json = serde_json::to_value(&unmade).expect("encode");
        assert_eq!(json["unmade_file"]["name"], "2026-10-13.txt");
        assert_eq!(json["unmade_file"]["folder"], "Jotra");
    }

    #[test]
    fn a_replaced_database_says_what_it_held_in_a_word_the_window_reads() {
        let replaced = |held| ReplacedDatabase {
            held,
            kept_as: "jotra (damaged 2027-01-02 10.00.00).db".to_string(),
        };
        let held = |held| serde_json::to_value(replaced(held)).expect("encode")["held"].clone();
        assert_eq!(held(DatabaseContents::Files), "files");
        assert_eq!(held(DatabaseContents::Versions), "versions");
    }

    #[test]
    fn a_save_that_landed_clears_the_journal_entry() {
        assert_eq!(journal_step(SaveLanding::Landed), JournalStep::Clear);
    }

    #[test]
    fn text_written_beside_the_note_has_reached_a_file_and_clears_the_entry() {
        assert_eq!(journal_step(SaveLanding::WrittenBeside), JournalStep::Clear);
    }

    #[test]
    fn text_that_reached_no_file_is_recorded() {
        assert_eq!(journal_step(SaveLanding::NotLanded), JournalStep::Record);
    }

    #[test]
    fn a_read_only_note_leaves_the_journal_alone() {
        assert_eq!(journal_step(SaveLanding::ReadOnlyNote), JournalStep::Leave);
    }

    #[test]
    fn a_snapshot_entry_newer_than_its_row_moves_into_the_journal() {
        assert_eq!(
            resolve_recovery("2024-01-01 12:00:01", "2024-01-01 12:00:00"),
            RecoveryResolution::Restore
        );
        assert_eq!(
            resolve_recovery("2024-01-01 12:00:00", "2024-01-01 12:00:00"),
            RecoveryResolution::Ignore
        );
    }
}
