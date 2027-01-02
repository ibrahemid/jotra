//! A database SQLite can no longer read.
//!
//! The database holds no file of anybody's, so a launch that finds it damaged
//! goes on with a new one (ADR-028 section 1). The damaged file stays beside it
//! under a dated name. What it held of text that reached no file goes into the
//! new one first, for the launch to put on disk (ADR-044 section 4).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, Utc};
use rusqlite::{params, Connection, ErrorCode, OpenFlags};
use tracing::{info, warn};

use crate::atomic::{persist_retry_delay, retry_while_in_use};
use crate::database::connection::open_database;
use crate::database::migrations::run_migrations;
use crate::errors::{StorageError, StorageResult};
use crate::paths::file_name_only;

/// What SQLite puts after a database's name for the files it keeps beside it,
/// and the database itself last. A log left behind at the path would be read
/// into the next database there.
const FILES_OF_A_DATABASE: [&str; 3] = ["-wal", "-shm", ""];

/// The app's database, open and with its schema up to date.
pub struct OpenedDatabase {
    /// The connection.
    pub conn: Connection,
    /// Where the file that was at the path is now, when it was damaged and a
    /// new one was made in its place.
    pub set_aside: Option<PathBuf>,
}

/// Opens the app's database at `path` and brings its schema up to date. One
/// that is damaged is set aside ([`set_aside`]), and a new one takes its place
/// with the unsaved text that could still be read out of it.
///
/// # Errors
///
/// What [`open_database`] and [`run_migrations`] report of a database that is
/// not damaged, and [`StorageError::Io`] when a damaged one cannot be moved.
pub fn open_or_replace(path: &Path, now: DateTime<Utc>) -> StorageResult<OpenedDatabase> {
    let damage = match open_up_to_date(path) {
        Ok(conn) => {
            return Ok(OpenedDatabase {
                conn,
                set_aside: None,
            })
        }
        Err(error) if is_damaged(&error) || stops_over_damage(path, &error) => error,
        Err(error) => return Err(error),
    };
    let aside = set_aside(path, now)?;
    warn!(
        error = %damage,
        database = %file_name_only(&path.to_string_lossy()),
        kept_as = %file_name_only(&aside.to_string_lossy()),
        "the database is damaged; it was set aside and a new one made"
    );
    let conn = open_up_to_date(path)?;
    let texts = read_unsaved_text(&aside);
    if !texts.is_empty() {
        let kept = texts.len();
        match keep_unsaved_text(&conn, &texts) {
            Ok(()) => info!(kept, "unsaved text was read out of the damaged database"),
            Err(error) => warn!(
                kept,
                %error,
                "unsaved text read out of the damaged database could not be kept in the new one"
            ),
        }
    }
    Ok(OpenedDatabase {
        conn,
        set_aside: Some(aside),
    })
}

fn open_up_to_date(path: &Path) -> StorageResult<Connection> {
    let conn = open_database(path)?;
    run_migrations(&conn)?;
    read_the_rows_of_a_launch(&conn)?;
    Ok(conn)
}

/// Reads what the launch and the window are about to: the rows of the open and
/// the closed files, and the unsaved text. A damaged page among them would
/// otherwise come up as a window with no tabs, and as text nobody is told of.
fn read_the_rows_of_a_launch(conn: &Connection) -> StorageResult<()> {
    conn.query_row("SELECT COUNT(*) FROM buffers NOT INDEXED", [], |_| Ok(()))?;
    conn.query_row(
        "SELECT MAX(LENGTH(text)) FROM unsaved_text NOT INDEXED",
        [],
        |_| Ok(()),
    )?;
    Ok(())
}

/// Whether `error` is SQLite saying that a file is no database, or that one is
/// damaged.
pub fn is_damaged(error: &StorageError) -> bool {
    matches!(
        error,
        StorageError::Database(error) if matches!(
            error.sqlite_error_code(),
            Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
        )
    )
}

/// Whether a schema change that failed with `error` did so over a damaged page.
/// The change reports in words alone, so the database is asked. Reading all of
/// it takes a while, and nothing can start without that change.
fn stops_over_damage(path: &Path, error: &StorageError) -> bool {
    if !matches!(
        error,
        StorageError::Migration { .. } | StorageError::IndexRepair { .. }
    ) {
        return false;
    }
    let answer = open_database(path).and_then(|conn| {
        let found: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
        Ok(found)
    });
    match answer {
        Ok(found) => found != "ok",
        Err(error) => is_damaged(&error),
    }
}

/// Moves the database at `path`, and the files SQLite keeps beside it, to a
/// dated name in the same folder, which is answered:
/// `<stem> (damaged YYYY-MM-DD HH.MM.SS).<extension>`. Nothing is written to
/// it or replaced by it.
///
/// # Errors
///
/// [`StorageError::Io`] when a file cannot be moved.
pub fn set_aside(path: &Path, now: DateTime<Utc>) -> StorageResult<PathBuf> {
    let aside = free_name(path, now);
    for suffix in FILES_OF_A_DATABASE {
        let (from, to) = (beside(path, suffix), beside(&aside, suffix));
        let moved = retry_while_in_use(
            || std::fs::rename(&from, &to),
            |attempt| std::thread::sleep(persist_retry_delay(attempt)),
        );
        match moved {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !suffix.is_empty() => {}
            moved => moved?,
        }
    }
    Ok(aside)
}

/// A dated name in the folder of `path` that no file has.
fn free_name(path: &Path, now: DateTime<Utc>) -> PathBuf {
    let part = |part: Option<&std::ffi::OsStr>| {
        part.map(|part| part.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let (stem, extension) = (part(path.file_stem()), part(path.extension()));
    let stamp = now.with_timezone(&Local).format("%Y-%m-%d %H.%M.%S");
    let mut taken = 1;
    loop {
        let counter = match taken {
            1 => String::new(),
            n => format!(" {n}"),
        };
        let name = format!("{stem} (damaged {stamp}){counter}.{extension}");
        let candidate = path.with_file_name(name);
        if std::fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
        taken += 1;
    }
}

/// The file SQLite keeps beside the database at `path` under `suffix`.
fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    PathBuf::from(name)
}

/// An entry of the unsaved-text journal, as the damaged database has it.
struct Entry {
    id: i64,
    buffer_id: String,
    path: Option<String>,
    text: String,
    text_hash: String,
    recorded_at: String,
}

/// Every unsaved text that can still be read out of the damaged database at
/// `path`, oldest first. Nothing is written to it.
fn read_unsaved_text(path: &Path) -> Vec<Entry> {
    let mut found: Vec<Entry> = Vec::new();
    // A damaged page ends a walk over the entries, and the ones behind it can
    // be met from the other end.
    for direction in ["ASC", "DESC"] {
        if let Err(error) = read_entries(path, direction, &mut found) {
            warn!(%error, direction, "the unsaved text of the damaged database could not all be read");
            continue;
        }
        break;
    }
    found.sort_by_key(|entry| entry.id);
    found
}

/// Adds the entries `found` does not hold yet, walking them in `direction`,
/// until the last one or the first that cannot be reached.
fn read_entries(path: &Path, direction: &str, found: &mut Vec<Entry>) -> StorageResult<()> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // Without this SQLite reads nothing out of a file shorter than its first
    // page says it is.
    conn.pragma_update(None, "writable_schema", "on")?;
    let mut statement = conn.prepare(&format!(
        "SELECT id, buffer_id, path, text, text_hash, recorded_at
         FROM unsaved_text ORDER BY id {direction}"
    ))?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let entry = (|| {
            Ok::<_, rusqlite::Error>(Entry {
                id: row.get(0)?,
                buffer_id: row.get(1)?,
                path: row.get(2)?,
                text: row.get(3)?,
                text_hash: row.get(4)?,
                recorded_at: row.get(5)?,
            })
        })();
        match entry {
            Ok(entry) if found.iter().all(|held| held.id != entry.id) => found.push(entry),
            Ok(_) => {}
            Err(error) => warn!(%error, "an unsaved text of the damaged database is not text"),
        }
    }
    Ok(())
}

/// Keeps `texts` in the new database as entries no tab holds: the notes they
/// were typed in have no row there, and the launch writes each to a file of its
/// own.
fn keep_unsaved_text(conn: &Connection, texts: &[Entry]) -> StorageResult<()> {
    let transaction = conn.unchecked_transaction()?;
    for entry in texts {
        transaction.execute(
            "INSERT INTO unsaved_text (buffer_id, path, text, text_hash, recorded_at, in_tab)
             VALUES (?1, ?2, ?3, ?4, ?5, 0)",
            params![
                entry.buffer_id,
                entry.path,
                entry.text,
                entry.text_hash,
                entry.recorded_at
            ],
        )?;
    }
    transaction.commit()?;
    Ok(())
}
