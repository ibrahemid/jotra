//! The shutdown handshake between the frontend and the exit path.
//!
//! Quitting inside the autosave debounce window used to lose whatever was
//! typed in it: nothing asks the webview to write before the process goes
//! away. The exit path now asks, and waits — but only as far as
//! [`jotra_core::recovery::QUIT_FLUSH_TIMEOUT`], because a quit that hangs on
//! an unresponsive webview is a worse failure than a quit that loses the last
//! debounce window. While something is dictated it waits five seconds longer
//! ([`flush_limit`]), for the window to insert what was already said.
//!
//! A quit request is not a single event. The user can press Cmd+Q again while
//! the first request is still writing, and `AppHandle::exit` raises a request
//! of its own on the way out. [`QuitState`] is the phase that keeps those from
//! racing: the first request does the work, the ones that follow hold the exit
//! until it is finished, and only then does the exit go through.
//!
//! Text that neither its file nor the unsaved-text journal took is the
//! person's to lose, so the window may hold a quit while it asks them
//! ([`QuitState::hold`]). Their answer lets the quit go on or calls it off.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use jotra_core::recovery::{quit_flush_limit, should_force_exit};
use tauri::{AppHandle, Manager, Runtime};

use crate::dictation::DictationState;

/// How often the wait re-reads the flag. Short enough that a confirmation
/// costs the user no perceptible part of the quit.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

const IDLE: u8 = 0;
const FLUSHING: u8 = 1;
const COMPLETE: u8 = 2;
/// The window asks the person a question, and no limit runs.
const HELD: u8 = 3;
/// The person stays. The path that began the quit takes back what it did.
const CALLED_OFF: u8 = 4;
/// The wait for the frontend is over and the shutdown work runs.
const WRITING: u8 = 5;

/// How long the exit path waits for the frontend's answer. Read it before
/// asking: the answer comes once the dictation session it looks for has ended.
pub fn flush_limit<R: Runtime>(app: &AppHandle<R>) -> Duration {
    let dictating = app
        .try_state::<DictationState>()
        .is_some_and(|dictation| dictation.is_busy());
    quit_flush_limit(dictating)
}

/// What the exit path should do with the quit request it just received.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuitDecision {
    /// Nothing has been written yet. Hold the exit, ask the frontend to flush,
    /// and run the shutdown work.
    StartFlush,
    /// A request arrived while the first one is still working. Hold the exit
    /// too: the request in flight will exit once its writes are on disk.
    Wait,
    /// The shutdown work is done. Let the exit through.
    Proceed,
}

/// The shutdown phase and the frontend's answer to the flush request.
pub struct QuitState {
    phase: AtomicU8,
    flush_confirmed: AtomicBool,
    refuses_holds: AtomicBool,
    exit_code: AtomicI32,
}

impl Default for QuitState {
    fn default() -> Self {
        Self::new()
    }
}

impl QuitState {
    pub fn new() -> Self {
        Self {
            phase: AtomicU8::new(IDLE),
            flush_confirmed: AtomicBool::new(false),
            refuses_holds: AtomicBool::new(false),
            exit_code: AtomicI32::new(0),
        }
    }

    /// Takes up a quit request, recording the code it asked to exit with.
    ///
    /// Only the first request carries a code: a Cmd+Q pressed on top of a
    /// programmatic `exit(7)` must not turn that 7 into a 0.
    pub fn begin(&self, code: Option<i32>) -> QuitDecision {
        match self
            .phase
            .compare_exchange(IDLE, FLUSHING, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => {
                // An answer to a quit that was called off says nothing of this
                // one.
                self.flush_confirmed.store(false, Ordering::SeqCst);
                self.exit_code.store(code.unwrap_or(0), Ordering::SeqCst);
                QuitDecision::StartFlush
            }
            Err(COMPLETE) => QuitDecision::Proceed,
            Err(_) => QuitDecision::Wait,
        }
    }

    /// Holds the quit while the window asks the person something: no limit
    /// ends the wait from here, only the answer ([`Self::confirm_flush`],
    /// [`Self::call_off`]) or the window going away ([`Self::let_go`]).
    ///
    /// False when no quit waits for the window any more, and for an exit that
    /// nothing can stop ([`Self::refuse_holds`]).
    pub fn hold(&self) -> bool {
        if self.refuses_holds.load(Ordering::SeqCst) {
            return false;
        }
        matches!(
            self.phase
                .compare_exchange(FLUSHING, HELD, Ordering::SeqCst, Ordering::SeqCst),
            Ok(_) | Err(HELD)
        )
    }

    /// Marks the exit under way as one that comes whatever the person answers,
    /// so nothing is asked of them.
    pub fn refuse_holds(&self) {
        self.refuses_holds.store(true, Ordering::SeqCst);
    }

    /// Ends a hold whose window went away with its question. The limit counts
    /// again.
    pub fn let_go(&self) {
        let _ = self
            .phase
            .compare_exchange(HELD, FLUSHING, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// Ends a held quit because the person stays. False when there was no
    /// question left to answer.
    pub fn call_off(&self) -> bool {
        self.phase
            .compare_exchange(HELD, CALLED_OFF, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// Whether the person called off the quit [`Self::wait_for_flush`] waited
    /// for. The path that began it takes back what it did and then makes room
    /// for the next one ([`Self::resume`]).
    pub fn is_called_off(&self) -> bool {
        self.phase.load(Ordering::SeqCst) == CALLED_OFF
    }

    /// Lets the next quit begin, after one that was called off.
    pub fn resume(&self) {
        let _ = self
            .phase
            .compare_exchange(CALLED_OFF, IDLE, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// Marks the shutdown work finished. Call it after the last write lands,
    /// never before: a repeat request reads this to decide it may exit.
    pub fn finish(&self) {
        self.phase.store(COMPLETE, Ordering::SeqCst);
    }

    /// The code the exit should carry.
    pub fn exit_code(&self) -> i32 {
        self.exit_code.load(Ordering::SeqCst)
    }

    /// Takes up the shutdown work for a termination that never raised a
    /// request — on macOS, `NSApp terminate:` from the Dock or an Apple Event.
    ///
    /// Returns false when a request path already has the work, so the writes
    /// happen once whichever way the process is going down.
    pub fn claim_final_shutdown(&self) -> bool {
        self.phase
            .compare_exchange(IDLE, WRITING, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// Whether a quit, a relaunch or a final shutdown has started, so the
    /// process is on its way out, unless the person calls it off.
    pub fn has_begun(&self) -> bool {
        self.phase.load(Ordering::SeqCst) != IDLE
    }

    /// Whether the shutdown work has finished and the process may go.
    pub fn is_complete(&self) -> bool {
        self.phase.load(Ordering::SeqCst) == COMPLETE
    }

    /// Blocks until the shutdown work has finished, until `limit` runs out, or
    /// until the quit is called off. Returns whether it finished. The limit
    /// does not run while the quit is held: the person takes the time they
    /// take.
    ///
    /// For a path that ends the process without going through the exit
    /// request, which the Windows update installer does from inside the
    /// updater plugin: if a quit is already writing when it arrives, letting
    /// it go at once would end the process in the middle of that quit's
    /// writes.
    pub fn wait_until_complete(&self, limit: Duration) -> bool {
        let mut since = Instant::now();
        loop {
            match self.phase.load(Ordering::SeqCst) {
                COMPLETE => return true,
                IDLE | CALLED_OFF => return false,
                HELD => since = Instant::now(),
                _ => {}
            }
            if since.elapsed() >= limit {
                return false;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Records that the frontend has flushed every pending save, or that the
    /// person leaves without the text nothing could keep.
    ///
    /// Idempotent: the frontend may confirm twice, or after the wait has
    /// already given up, and neither changes what the exit path does next.
    pub fn confirm_flush(&self) {
        self.flush_confirmed.store(true, Ordering::SeqCst);
        self.let_go();
    }

    /// Blocks until the frontend confirms it has flushed, until `limit`
    /// ([`flush_limit`]) runs out, or until the person calls the quit off
    /// ([`Self::is_called_off`]). Returns whether the confirmation arrived.
    /// The limit ends nothing while the quit is held.
    ///
    /// Polls rather than parking on a condition variable: a wakeup that lands
    /// between the flag check and the wait is lost, and the one thing this
    /// must never do is outlive the limit.
    pub fn wait_for_flush(&self, limit: Duration) -> bool {
        let started = Instant::now();
        loop {
            let flushed = self.flush_confirmed.load(Ordering::SeqCst);
            let is_over = should_force_exit(started.elapsed(), limit, flushed);
            match self.phase.load(Ordering::SeqCst) {
                CALLED_OFF => return false,
                HELD => {}
                _ if is_over && self.stop_waiting() => return flushed,
                _ => {}
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Ends the wait for the frontend. False when a question went up since the
    /// phase was read, which has the quit wait on.
    fn stop_waiting(&self) -> bool {
        !matches!(
            self.phase
                .compare_exchange(FLUSHING, WRITING, Ordering::SeqCst, Ordering::SeqCst),
            Err(HELD | CALLED_OFF)
        )
    }
}
