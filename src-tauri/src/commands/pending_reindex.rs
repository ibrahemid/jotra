//! Bringing the notes index up to the last saves before a command answers from
//! it: the index trails a save by the deferred reindex's debounce window
//! (ADR-020).

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tauri::{AppHandle, Manager, Runtime};
use tokio::sync::watch;

use crate::commands::buffer::reindex_settled_buffer;
use crate::state::AppState;

/// How long a command waits for the notes still to be reindexed. A save to a
/// share that stopped answering keeps its note's turn for as long as the share
/// stays that way.
pub const PENDING_REINDEX_LIMIT: Duration = Duration::from_millis(500);

/// One channel for each reindex started here that has not ended. Nothing is
/// sent on it: it closes when the reindex ends, a panic included.
#[derive(Default)]
struct UnderWay(Mutex<Vec<watch::Receiver<()>>>);

/// Reindexes every note whose deferred reindex has not run yet, and returns
/// once they are all in the index or `limit` has passed. A reindex an earlier
/// call started is waited for with them, and not started again. One still out
/// at the limit goes on without the caller, which answers from the index as it
/// stands.
///
/// Each file is read in a turn on its note, so a write of it still landing
/// lands first, and by a worker of its own, so a note whose save is stalled
/// holds back no other.
pub async fn reindex_pending_within<R: Runtime>(app: &AppHandle<R>, limit: Duration) {
    let under_way = start_pending(app);
    let all_landed = async {
        for mut reindex in under_way {
            let _ = reindex.changed().await;
        }
    };
    if tokio::time::timeout(limit, all_landed).await.is_err() {
        tracing::warn!(
            limit_ms = limit.as_millis() as u64,
            "a command answers from the index with a pending reindex still out"
        );
    }
}

/// Starts the reindex of every note still waiting for one, and returns every
/// reindex now under way, those an earlier call started included.
fn start_pending<R: Runtime>(app: &AppHandle<R>) -> Vec<watch::Receiver<()>> {
    // Does nothing once it is managed.
    app.manage(UnderWay::default());
    let registry = app.state::<UnderWay>();
    // Held while the notes are taken: a call in between would find them neither
    // waiting nor under way.
    let mut under_way = registry.0.lock().unwrap_or_else(PoisonError::into_inner);
    under_way.retain(|reindex| !reindex.is_closed());
    for id in app.state::<AppState>().fts_scheduler.take_pending() {
        let (ends, reindex) = watch::channel(());
        under_way.push(reindex);
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            reindex_note(&app.state::<AppState>(), &id);
            drop(ends);
        });
    }
    under_way.clone()
}

/// Reindexes note `id`, and returns once its rows are in the index. A busy
/// index has them left to the write holding it, which is waited for with the
/// note's turn over, so a save of the note goes on.
fn reindex_note(state: &AppState, id: &str) {
    let turn = state.buffer_writes.turn(id);
    reindex_settled_buffer(state, id);
    drop(turn);
    state.notes_index.holding_writes(|| ());
}
