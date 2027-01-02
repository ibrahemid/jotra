use chrono::{DateTime, Utc};
use jotra_core::hash::{digest_from_hex, digest_hex, Sha256Digest};
use jotra_core::recovery::UnsavedText;
use rusqlite::{params, Connection, OptionalExtension};
use tracing::warn;

use crate::errors::{StorageError, StorageResult};

/// A journal row that could not be read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndecodableEntry {
    /// The row's SQLite rowid, which is what names it in the log.
    pub rowid: i64,
    /// Which column did not decode, and why.
    pub reason: String,
}

/// What the journal holds, as far as it could be read.
#[derive(Debug, Default)]
pub struct JournalRead {
    /// Every row that decoded, oldest first.
    pub entries: Vec<UnsavedText>,
    /// Every row that did not. Each was logged and is still in the table.
    pub undecodable: Vec<UndecodableEntry>,
}

/// Persistence facade over the unsaved-text journal (ADR-044).
///
/// An entry is text a note's save could not write. While the tab that typed it
/// is the note's tab, it is that tab's entry, one per note at most, which the
/// tab's next save replaces or clears. When the note's tab stops being that
/// tab, because the note came back from history or the app launched again, the
/// entry is released: no save touches it, and a launch puts its text on disk.
/// A note can hold any number of released entries. An entry keeps its own
/// lifetime: deleting the note's row leaves it, until a launch puts its text
/// on disk or the person discards it. Text that is only a part of a note's has
/// an entry under an id of its own ([`Self::record_apart`]).
pub struct UnsavedJournal<'a> {
    conn: &'a Connection,
}

impl<'a> UnsavedJournal<'a> {
    /// Constructs a journal over the given connection.
    pub fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    /// Keeps `text` as what note `buffer_id`'s tab holds that no file does,
    /// replacing what the tab's entry held before. Released entries are left
    /// as they are. Nothing is said about the bytes the text was typed over
    /// ([`Self::record_over`]).
    ///
    /// The write is made durable when it commits, rather than at the next
    /// checkpoint ([`with_full_sync`]): this is the record a power cut is
    /// for. Text is compared by its hash: when the tab's entry already holds
    /// text with the same hash, under the same path, nothing is written and
    /// the stored text is not read back, so a save retried with unchanged
    /// text costs one hash and one small read however long the text is.
    ///
    /// # Errors
    ///
    /// [`StorageError::Database`] when the note has no row (an entry starts
    /// from one) or the write fails.
    pub fn record(
        &self,
        buffer_id: &str,
        path: Option<&str>,
        text: &str,
        recorded_at: DateTime<Utc>,
    ) -> StorageResult<()> {
        self.record_over(buffer_id, path, None, text, recorded_at)
    }

    /// [`Self::record`], with `typed_over` the SHA-256 of the bytes the note's
    /// file held when the tab last read or wrote it
    /// ([`UnsavedText::typed_over`]). `None` leaves what the tab's entry says
    /// of them as it is.
    ///
    /// # Errors
    ///
    /// As [`Self::record`].
    pub fn record_over(
        &self,
        buffer_id: &str,
        path: Option<&str>,
        typed_over: Option<Sha256Digest>,
        text: &str,
        recorded_at: DateTime<Utc>,
    ) -> StorageResult<()> {
        self.conn.query_row(
            "SELECT 1 FROM buffers WHERE id = ?1",
            params![buffer_id],
            |_| Ok(()),
        )?;
        self.keep(buffer_id, path, typed_over, text, recorded_at)
    }

    /// Keeps `text` under `id`, which no note has: a part of a note's text, which
    /// no tab shows as the note and no save of the note settles. `path` is the
    /// file it was typed for. It is replaced and cleared as a tab's entry is, and
    /// a launch writes it out as it does the text of a note whose row was deleted.
    ///
    /// # Errors
    ///
    /// [`StorageError::Consistency`] when a note has the id, and
    /// [`StorageError::Database`] when the write fails.
    pub fn record_apart(
        &self,
        id: &str,
        path: Option<&str>,
        text: &str,
        recorded_at: DateTime<Utc>,
    ) -> StorageResult<()> {
        let of_a_note = self
            .conn
            .query_row("SELECT 1 FROM buffers WHERE id = ?1", params![id], |_| {
                Ok(())
            })
            .optional()?;
        if of_a_note.is_some() {
            return Err(StorageError::Consistency {
                message: format!("{id} is a file's, and its text cannot be kept apart"),
            });
        }
        self.keep(id, path, None, text, recorded_at)
    }

    fn keep(
        &self,
        buffer_id: &str,
        path: Option<&str>,
        typed_over: Option<Sha256Digest>,
        text: &str,
        recorded_at: DateTime<Utc>,
    ) -> StorageResult<()> {
        let hash = text_hash(text);
        let typed_over = typed_over.map(digest_hex);
        let held = self.tab_entry(buffer_id)?;
        let is_kept = held.is_some_and(|held| {
            held.hash == hash
                && held.path.as_deref() == path
                && (typed_over.is_none() || held.typed_over == typed_over)
        });
        if is_kept {
            return Ok(());
        }
        with_full_sync(self.conn, || {
            write_entry(
                self.conn,
                buffer_id,
                path,
                typed_over.as_deref(),
                text,
                &hash,
                recorded_at,
            )
        })
    }

    /// Whether note `buffer_id`'s tab entry holds `text`, compared by hash.
    pub fn tab_entry_holds(&self, buffer_id: &str, text: &str) -> StorageResult<bool> {
        let held = self.tab_entry(buffer_id)?;
        Ok(held.is_some_and(|held| held.hash == text_hash(text)))
    }

    /// What note `buffer_id`'s tab entry says of its text, which is not read.
    fn tab_entry(&self, buffer_id: &str) -> StorageResult<Option<TabEntry>> {
        let entry = self
            .conn
            .query_row(
                "SELECT text_hash, path, typed_over FROM unsaved_text
                 WHERE buffer_id = ?1 AND in_tab = 1",
                params![buffer_id],
                |row| {
                    Ok(TabEntry {
                        hash: row.get(0)?,
                        path: row.get(1)?,
                        typed_over: row.get(2)?,
                    })
                },
            )
            .optional()?;
        Ok(entry)
    }

    /// Drops the entry of note `buffer_id`'s tab, returning whether there was
    /// one. Released entries stay: no save of the tab carries their text.
    pub fn clear(&self, buffer_id: &str) -> StorageResult<bool> {
        let removed = self.conn.execute(
            "DELETE FROM unsaved_text WHERE buffer_id = ?1 AND in_tab = 1",
            params![buffer_id],
        )?;
        Ok(removed > 0)
    }

    /// Releases the entry of note `buffer_id`'s tab, returning whether there
    /// was one: the note's tab now shows something other than that text, so
    /// none of its saves may clear or replace it.
    pub fn release(&self, buffer_id: &str) -> StorageResult<bool> {
        let released = self.conn.execute(
            "UPDATE unsaved_text SET in_tab = 0 WHERE buffer_id = ?1 AND in_tab = 1",
            params![buffer_id],
        )?;
        Ok(released > 0)
    }

    /// Releases every tab's entry, returning how many there were. A launch
    /// starts here: each tab comes up showing its file.
    pub fn release_all(&self) -> StorageResult<usize> {
        Ok(self
            .conn
            .execute("UPDATE unsaved_text SET in_tab = 0 WHERE in_tab = 1", [])?)
    }

    /// Records that the person has been offered `text`
    /// ([`UnsavedText::offered`]) when note `buffer_id`'s tab entry holds it,
    /// compared by hash, returning whether it does. Other text kept for the tab
    /// later has not been offered.
    pub fn mark_offered(&self, buffer_id: &str, text: &str) -> StorageResult<bool> {
        let marked = self.conn.execute(
            "UPDATE unsaved_text SET offered = 1
             WHERE buffer_id = ?1 AND in_tab = 1 AND text_hash = ?2",
            params![buffer_id, text_hash(text)],
        )?;
        Ok(marked > 0)
    }

    /// Makes entry `entry_id` the tab entry of note `buffer_id`, a new one with
    /// no file, returning whether the entry was there. It is no longer text of
    /// the note or the file it was typed for.
    ///
    /// # Errors
    ///
    /// [`StorageError::Database`] when that note's tab has an entry or the
    /// write fails.
    pub fn give_to_new_note(&self, entry_id: i64, buffer_id: &str) -> StorageResult<bool> {
        let given = self.conn.execute(
            "UPDATE unsaved_text
             SET buffer_id = ?2, path = NULL, typed_over = NULL, in_tab = 1
             WHERE id = ?1",
            params![entry_id, buffer_id],
        )?;
        Ok(given > 0)
    }

    /// Makes entry `entry_id` its note's tab entry again, for text a launch
    /// hands to the tab, returning whether the entry was there.
    ///
    /// # Errors
    ///
    /// [`StorageError::Database`] when the note's tab already has an entry (a
    /// note has one at most) or the write fails.
    pub fn give_to_tab(&self, entry_id: i64) -> StorageResult<bool> {
        let given = self.conn.execute(
            "UPDATE unsaved_text SET in_tab = 1 WHERE id = ?1",
            params![entry_id],
        )?;
        Ok(given > 0)
    }

    /// Drops entry `entry_id`, whose text a launch has put on disk, returning
    /// whether it was there.
    pub fn remove(&self, entry_id: i64) -> StorageResult<bool> {
        let removed = self
            .conn
            .execute("DELETE FROM unsaved_text WHERE id = ?1", params![entry_id])?;
        Ok(removed > 0)
    }

    /// Whether note `buffer_id` has an entry, decodable or not.
    pub fn holds(&self, buffer_id: &str) -> StorageResult<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM unsaved_text WHERE buffer_id = ?1",
                params![buffer_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// How many entries the journal holds, decodable or not.
    pub fn count(&self) -> StorageResult<usize> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM unsaved_text", [], |row| row.get(0))?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// Reads every entry, oldest first.
    ///
    /// A row that does not decode (text that is not UTF-8, a time that does
    /// not parse) is logged by its rowid and left in the table. It holds text
    /// that reached no file, so removing it is the one thing that cannot be
    /// undone; the rest of the journal is read regardless.
    pub fn read(&self) -> StorageResult<JournalRead> {
        let mut stmt = self
            .conn
            .prepare(&format!("{SELECT_ENTRIES} ORDER BY recorded_at, id"))?;
        let mut rows = stmt.query([])?;
        let mut read = JournalRead::default();
        while let Some(row) = rows.next()? {
            let rowid: i64 = row.get(0)?;
            match decode(row) {
                Ok(entry) => read.entries.push(entry),
                Err(reason) => {
                    log_undecodable(rowid, &reason);
                    read.undecodable.push(UndecodableEntry { rowid, reason });
                }
            }
        }
        Ok(read)
    }

    /// The newest text kept for note `buffer_id`. One that does not decode is
    /// logged and passed over ([`Self::read`]).
    pub fn newest_of(&self, buffer_id: &str) -> StorageResult<Option<UnsavedText>> {
        let mut stmt = self.conn.prepare(&format!(
            "{SELECT_ENTRIES} WHERE buffer_id = ?1 ORDER BY recorded_at DESC, id DESC"
        ))?;
        let mut rows = stmt.query(params![buffer_id])?;
        while let Some(row) = rows.next()? {
            match decode(row) {
                Ok(entry) => return Ok(Some(entry)),
                Err(reason) => log_undecodable(row.get(0)?, &reason),
            }
        }
        Ok(None)
    }
}

/// Reads the columns [`decode`] takes, in its order.
const SELECT_ENTRIES: &str =
    "SELECT id, buffer_id, path, text, recorded_at, in_tab, typed_over, offered FROM unsaved_text";

fn log_undecodable(rowid: i64, reason: &str) {
    warn!(
        row = rowid,
        reason = %reason,
        "an unsaved-text journal entry could not be decoded; it was kept"
    );
}

/// What the entry of a note's tab says of the text it holds.
struct TabEntry {
    hash: String,
    path: Option<String>,
    typed_over: Option<String>,
}

/// Writes the note's tab entry, or replaces it when its text or path changed,
/// telling the texts apart by `hash` ([`text_hash`]). No durability setting
/// of its own: [`UnsavedJournal::record`] sets one, and a caller inside a
/// transaction has its commit to answer for it.
pub(crate) fn upsert(
    conn: &Connection,
    buffer_id: &str,
    path: Option<&str>,
    text: &str,
    hash: &str,
    recorded_at: DateTime<Utc>,
) -> rusqlite::Result<usize> {
    write_entry(conn, buffer_id, path, None, text, hash, recorded_at)
}

/// [`upsert`], with the digest in hex of the bytes the text was typed over.
/// Without one the entry keeps what it says of them. Other text than it held is
/// text nobody has been offered yet.
fn write_entry(
    conn: &Connection,
    buffer_id: &str,
    path: Option<&str>,
    typed_over: Option<&str>,
    text: &str,
    hash: &str,
    recorded_at: DateTime<Utc>,
) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT INTO unsaved_text
             (buffer_id, path, text, text_hash, recorded_at, in_tab, typed_over)
         VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)
         ON CONFLICT (buffer_id) WHERE in_tab = 1 DO UPDATE SET
             path = excluded.path,
             text = excluded.text,
             text_hash = excluded.text_hash,
             recorded_at = excluded.recorded_at,
             typed_over = COALESCE(excluded.typed_over, unsaved_text.typed_over),
             offered = CASE WHEN unsaved_text.text_hash IS excluded.text_hash
                            THEN unsaved_text.offered ELSE 0 END
         WHERE unsaved_text.text_hash IS NOT excluded.text_hash
            OR unsaved_text.path IS NOT excluded.path
            OR unsaved_text.typed_over IS NOT
                   COALESCE(excluded.typed_over, unsaved_text.typed_over)",
        params![
            buffer_id,
            path,
            text,
            hash,
            recorded_at.to_rfc3339(),
            typed_over
        ],
    )
}

/// The hash an entry's text is compared by: the SHA-256 of its UTF-8 bytes,
/// in hex.
pub(crate) fn text_hash(text: &str) -> String {
    jotra_core::hash::sha256_hex(text.as_bytes())
}

fn decode(row: &rusqlite::Row<'_>) -> Result<UnsavedText, String> {
    let entry_id: i64 = row.get(0).map_err(|e| format!("id: {e}"))?;
    let buffer_id: String = row.get(1).map_err(|e| format!("buffer_id: {e}"))?;
    let path: Option<String> = row.get(2).map_err(|e| format!("path: {e}"))?;
    let text: String = row.get(3).map_err(|e| format!("text: {e}"))?;
    let recorded_at: String = row.get(4).map_err(|e| format!("recorded_at: {e}"))?;
    let recorded_at = DateTime::parse_from_rfc3339(&recorded_at)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|e| format!("recorded_at: {e}"))?;
    let in_tab: i64 = row.get(5).map_err(|e| format!("in_tab: {e}"))?;
    let typed_over: Option<String> = row.get(6).map_err(|e| format!("typed_over: {e}"))?;
    let offered: i64 = row.get(7).map_err(|e| format!("offered: {e}"))?;
    Ok(UnsavedText {
        entry_id,
        buffer_id,
        path,
        text,
        recorded_at,
        in_tab: in_tab != 0,
        typed_over: typed_over.as_deref().and_then(digest_from_hex),
        offered: offered != 0,
    })
}

/// Runs `write` with the connection's `synchronous` level at FULL, then puts
/// the level back whatever the write did.
///
/// Jotra's connections run WAL at NORMAL (`database::connection`), where a
/// commit survives the process being killed but a power cut or an OS crash
/// can roll the last commits back, because the log is synced at checkpoints
/// rather than at every commit. FULL syncs the log as the write commits.
fn with_full_sync(
    conn: &Connection,
    write: impl FnOnce() -> rusqlite::Result<usize>,
) -> StorageResult<()> {
    let level: i64 = conn.pragma_query_value(None, "synchronous", |row| row.get(0))?;
    conn.pragma_update(None, "synchronous", "full")?;
    let written = write();
    let restored = conn.pragma_update(None, "synchronous", level);
    written?;
    restored?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::with_full_sync;

    fn synchronous(conn: &Connection) -> i64 {
        conn.pragma_query_value(None, "synchronous", |row| row.get(0))
            .expect("level")
    }

    #[test]
    fn the_write_runs_at_full_and_the_level_comes_back() {
        let conn = Connection::open_in_memory().expect("open");
        conn.pragma_update(None, "synchronous", "normal")
            .expect("normal");
        let mut during = None;
        with_full_sync(&conn, || {
            during = Some(synchronous(&conn));
            Ok(0)
        })
        .expect("write");
        assert_eq!(during, Some(2), "FULL is 2");
        assert_eq!(synchronous(&conn), 1, "NORMAL is 1");
    }
}
