//! How the editor panes were left, in the one row of the `pane_layout` table
//! (migration 054, ADR-056).
//!
//! The layout names tabs by the ids of their buffers, so it is kept in the
//! database they are in: an app on another data folder has tabs, and a
//! layout, of its own. The store holds its own connection, like
//! [`crate::command_usage`], so a change of tab never queues behind a save on
//! the buffer store's.

use std::sync::{LockResult, Mutex, MutexGuard};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::errors::StorageResult;

fn recover_conn(result: LockResult<MutexGuard<'_, Connection>>) -> MutexGuard<'_, Connection> {
    result.unwrap_or_else(|poisoned| {
        tracing::error!(location = "pane_layout", "recovered poisoned mutex");
        poisoned.into_inner()
    })
}

/// One of the two editor panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneId {
    /// The pane every window has.
    Left,
    /// The pane a split adds.
    Right,
}

/// The tab in front in each pane, by the id of its buffer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabsInFront {
    /// The left pane's, `None` with no tab in front.
    pub left: Option<String>,
    /// The right pane's, `None` while there is one pane.
    pub right: Option<String>,
}

/// The panes as they are kept between launches (`StoredPanes` in
/// `src/lib/pane-layout.ts`). The window reads them against the tabs open by
/// then, so a tab that has closed since is left out there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredPanes {
    /// Which reading of the other fields this is.
    pub v: u32,
    /// The left pane's share of the width while both show.
    pub ratio: f64,
    /// The pane with the focus.
    pub focused: PaneId,
    /// The tabs the right pane alone shows.
    pub right: Vec<String>,
    /// The tabs both panes show. A tab in neither list is the left pane's.
    pub both: Vec<String>,
    /// The tab in front in each pane.
    pub active: TabsInFront,
}

/// Repository for the `pane_layout` table.
pub struct PaneLayoutStore {
    conn: Mutex<Connection>,
}

impl PaneLayoutStore {
    /// Wraps an open connection to a database migrations have run on.
    pub fn new(conn: Connection) -> Self {
        Self {
            conn: Mutex::new(conn),
        }
    }

    /// The layout last kept, or `None` before there is one. A row that does
    /// not read as a layout counts as none, so the next [`Self::set`] takes
    /// its place.
    pub fn get(&self) -> StorageResult<Option<StoredPanes>> {
        let kept: Option<String> = {
            let conn = recover_conn(self.conn.lock());
            conn.query_row("SELECT layout FROM pane_layout WHERE id = 1", [], |row| {
                row.get(0)
            })
            .optional()?
        };
        Ok(kept.and_then(|json| {
            serde_json::from_str(&json)
                .inspect_err(|error| {
                    tracing::warn!(
                        line = error.line(),
                        column = error.column(),
                        "the kept pane layout does not read as one"
                    );
                })
                .ok()
        }))
    }

    /// Keeps `layout` in place of the one before.
    pub fn set(&self, layout: &StoredPanes) -> StorageResult<()> {
        let json = serde_json::to_string(layout)?;
        let conn = recover_conn(self.conn.lock());
        conn.execute(
            "INSERT INTO pane_layout (id, layout) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET layout = excluded.layout",
            params![json],
        )?;
        Ok(())
    }
}
