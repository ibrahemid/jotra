//! Bringing the notes index up to the last saves before a command answers from
//! it, and before the app quits: the index trails a save by the deferred
//! reindex's debounce window (ADR-020).

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tauri::{AppHandle, Manager, Runtime};
use tokio::sync::watch;

use crate::commands::buffer::reindex_settled_buffer;
use crate::state::AppState;

/// How long a command waits for the notes still to be reindexed. A save to a
/// share that stopped answering keeps its note's turn for as long as the share
/// stays that way.
pub const PENDING_REINDEX_LIMIT: Duration = Duration::from_millis(500);

/// How long a quit waits for the same. A note left out is in the index after
/// the next launch, whose walk of the notes folder reads a file whose size or
/// date changed.
pub const QUIT_REINDEX_LIMIT: Duration = Duration::from_secs(1);

/// One channel for each reindex that has not ended. Nothing is sent on it: it
/// closes when the reindex ends, a panic included.
#[derive(Default)]
struct UnderWay(Mutex<Vec<watch::Receiver<()>>>);

impl UnderWay {
    /// Those still out. A reindex about to start is added to them.
    fn still_out(&self) -> MutexGuard<'_, Vec<watch::Receiver<()>>> {
        let mut out = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        out.retain(|reindex| !reindex.is_closed());
        out
    }
}

/// Reindexes every note whose deferred reindex has not run yet, and returns
/// once they are all in the index or `limit` has passed. A reindex already out,
/// an earlier call's or the deferred worker's, is waited for with them, and not
/// started again. One still out at the limit goes on without the caller, which
/// answers from the index as it stands.
///
/// Each file is read in a turn on its note, so a write of it still landing
/// lands first, and by a worker of its own, so a note whose save is stalled
/// holds back no other.
pub async fn reindex_pending_within<R: Runtime>(app: &AppHandle<R>, limit: Duration) {
    if !pending_land_within(app, limit).await {
        tracing::warn!(
            limit_ms = limit.as_millis() as u64,
            "a command answers from the index with a pending reindex still out"
        );
    }
}

/// [`reindex_pending_within`] as the app quits, for at most
/// [`QUIT_REINDEX_LIMIT`]: a file on a share that stopped answering would keep
/// the quit for as long as the share does.
///
/// Waited for on a thread of its own, since an update that installs quits from
/// a task of the async runtime, where waiting for another panics.
pub fn reindex_pending_at_quit<R: Runtime>(app: &AppHandle<R>) {
    let wait = || tauri::async_runtime::block_on(pending_land_within(app, QUIT_REINDEX_LIMIT));
    let all_landed = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .spawn_scoped(scope, wait)
            .is_ok_and(|waiting| waiting.join().unwrap_or(false))
    });
    if !all_landed {
        tracing::warn!("the app quits with a pending reindex still out");
    }
}

/// Whether every pending reindex landed before `limit`.
async fn pending_land_within<R: Runtime>(app: &AppHandle<R>, limit: Duration) -> bool {
    let under_way = start_pending(app);
    let all_landed = async {
        for mut reindex in under_way {
            let _ = reindex.changed().await;
        }
    };
    tokio::time::timeout(limit, all_landed).await.is_ok()
}

/// Runs `reindex`, the deferred worker's, with every call of
/// [`reindex_pending_within`] made in the meantime waiting for it. It is listed
/// before `reindex` takes the note off the scheduler's list, so a command finds
/// the note on one or the other.
pub fn reindex_waited_for<R: Runtime, T>(app: &AppHandle<R>, reindex: impl FnOnce() -> T) -> T {
    // Does nothing once it is managed.
    app.manage(UnderWay::default());
    let (_ends, under_way) = watch::channel(());
    app.state::<UnderWay>().still_out().push(under_way);
    reindex()
}

/// Starts the reindex of every note still waiting for one, and returns every
/// reindex now under way, those started elsewhere included.
fn start_pending<R: Runtime>(app: &AppHandle<R>) -> Vec<watch::Receiver<()>> {
    // Does nothing once it is managed.
    app.manage(UnderWay::default());
    let registry = app.state::<UnderWay>();
    // Held while the notes are taken: a call in between would find them neither
    // waiting nor under way.
    let mut under_way = registry.still_out();
    for id in app.state::<AppState>().fts_scheduler.take_pending() {
        let (ends, reindex) = watch::channel(());
        under_way.push(reindex);
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            reindex_settled_buffer(&app.state::<AppState>(), &id);
            drop(ends);
        });
    }
    under_way.clone()
}
