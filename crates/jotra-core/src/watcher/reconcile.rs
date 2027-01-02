//! Keeping one folder walk running at a time without losing the requests
//! that arrive while it does.
//!
//! Walking the notes folder reads every note in it, so two walks over one
//! folder read everything twice for one answer. Only one runs, and a request
//! that arrives while it does is remembered rather than started: whatever it
//! was about either lands in the walk already running, or in exactly one walk
//! after it.
//!
//! Policy only: no thread, no clock, no filesystem. The caller runs the walk
//! and reports back.

use std::sync::{Mutex, MutexGuard, PoisonError};

/// Whether a walk may start, and whether one is owed when the current walk
/// ends.
///
/// The pair of flags is what closes the hole a single "one at a time" flag
/// leaves. A request that lands while a walk is running used to be dropped
/// outright, on the reasoning that the walk reads the folder as it finds it.
/// That is true only for changes the walk has not reached yet: a file rewritten
/// behind the walk's back was read before it changed, and nothing was left to
/// go and read it again.
#[derive(Debug, Default)]
pub struct ReconcileGate {
    walks: Mutex<Walks>,
}

#[derive(Debug, Default)]
struct Walks {
    /// The turn the gate was last given to.
    turn: u64,
    is_walking: bool,
    is_owed: bool,
}

/// One caller's hold on the gate, for the walk it asked for and the ones that
/// walk is owed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkTurn(u64);

impl ReconcileGate {
    /// A gate with nothing running and nothing owed.
    pub fn new() -> Self {
        Self::default()
    }

    /// Asks for a walk. The turn to walk in when the caller should start one
    /// now; `None` when one is already running, in which case it is now owed a
    /// successor.
    pub fn request(&self) -> Option<WalkTurn> {
        let mut walks = self.lock();
        if walks.is_walking {
            walks.is_owed = true;
            return None;
        }
        walks.is_walking = true;
        walks.turn += 1;
        Some(WalkTurn(walks.turn))
    }

    /// Reports the walk of `turn` finished. `true` when a request arrived while
    /// it ran and the caller should walk once more; `false` when the caller is
    /// done.
    ///
    /// A turn the gate took back ([`Self::release`]) changes nothing: the gate
    /// can be another walk's by then.
    pub fn finished(&self, turn: WalkTurn) -> bool {
        let mut walks = self.lock();
        if !walks.is_walking || WalkTurn(walks.turn) != turn {
            return false;
        }
        walks.is_walking = std::mem::take(&mut walks.is_owed);
        walks.is_walking
    }

    /// Takes the gate back from whichever walk holds it, and forgets anything
    /// owed.
    ///
    /// For shutdown, where a walk asked for during the last one is not a reason
    /// to keep reading the folder, and for a change of folder, where the walk
    /// that holds the gate may be waiting for a disk that never answers.
    /// Everywhere else, end a walk with [`Self::finished`].
    pub fn release(&self) {
        let mut walks = self.lock();
        walks.is_walking = false;
        walks.is_owed = false;
    }

    /// Whether a walk is running. For logs and tests; a caller deciding
    /// anything on this would be racing it.
    pub fn is_walking(&self) -> bool {
        self.lock().is_walking
    }

    fn lock(&self) -> MutexGuard<'_, Walks> {
        self.walks.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_request_walks() {
        let gate = ReconcileGate::new();
        assert!(gate.request().is_some());
        assert!(gate.is_walking());
    }

    #[test]
    fn a_request_while_a_walk_runs_starts_nothing() {
        let gate = ReconcileGate::new();
        assert!(gate.request().is_some());
        assert_eq!(gate.request(), None);
        assert_eq!(gate.request(), None);
    }

    #[test]
    fn a_burst_during_one_walk_costs_exactly_one_more() {
        // The storm case: a sweep marker per cooldown for as long as a sync
        // client runs, every one of them landing on a walk already going.
        let gate = ReconcileGate::new();
        let turn = gate.request().expect("the first walk");
        for _ in 0..50 {
            assert_eq!(gate.request(), None);
        }

        assert!(gate.finished(turn), "the walk owes the burst one more");
        assert!(!gate.finished(turn), "and only one");
        assert!(!gate.is_walking());
    }

    #[test]
    fn a_walk_nothing_interrupted_leaves_the_gate_open() {
        let gate = ReconcileGate::new();
        let turn = gate.request().expect("the first walk");
        assert!(!gate.finished(turn));
        assert!(!gate.is_walking());
        assert!(gate.request().is_some(), "the next request walks again");
    }

    #[test]
    fn a_gate_given_back_owes_nothing_and_lets_the_next_walk_in() {
        let gate = ReconcileGate::new();
        assert!(gate.request().is_some());
        assert_eq!(gate.request(), None);

        gate.release();

        assert!(!gate.is_walking());
        let turn = gate.request().expect("the gate was not given back");
        assert!(!gate.finished(turn), "the abandoned walk is still owed");
    }

    #[test]
    fn a_walk_whose_gate_was_given_back_leaves_the_next_one_running() {
        let gate = ReconcileGate::new();
        let first = gate.request().expect("the first walk");
        gate.release();
        let second = gate.request().expect("the second walk");

        assert!(
            !gate.finished(first),
            "the first walk owes nothing any more"
        );

        assert!(gate.is_walking(), "the second one still runs");
        assert_eq!(gate.request(), None, "a walk started beside it");
        assert!(
            !gate.finished(first),
            "nor is it owed what is asked for now"
        );
        assert!(gate.finished(second), "the running one is");
    }

    #[test]
    fn a_walk_that_ends_after_its_gate_was_given_back_leaves_it_open() {
        let gate = ReconcileGate::new();
        let turn = gate.request().expect("the first walk");
        gate.release();

        assert!(!gate.finished(turn));
        assert!(!gate.is_walking());
        assert!(gate.request().is_some());
    }

    #[test]
    fn a_request_between_two_walks_is_not_swallowed_by_the_first() {
        let gate = ReconcileGate::new();
        let turn = gate.request().expect("the first walk");
        assert_eq!(gate.request(), None);
        assert!(gate.finished(turn));

        // The follow-up is running now, and what arrives during it is owed
        // the same way: nothing is special about being a follow-up.
        assert_eq!(gate.request(), None);
        assert!(gate.finished(turn));
        assert!(!gate.finished(turn));
    }
}
