//! Asking the disk what is at a path, without everyone waiting for the answer.
//!
//! A share that stopped answering keeps whoever asks it waiting for as long as
//! the system holds on to the mount, which can be for good. Two rules follow
//! (ADR-047). Nobody asks while holding a lock every command waits for: such a
//! hold is marked on its thread ([`SharedHold`]), and the lookups here panic
//! inside one in debug builds. And work that cannot wait that long asks with a
//! deadline ([`ask_each`]) and goes on without the answers that did not come.

use std::collections::VecDeque;
use std::fs::Metadata;
use std::io;
use std::marker::PhantomData;
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// [`std::fs::canonicalize`].
///
/// # Panics
///
/// As [`about_to_ask`].
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    about_to_ask(path);
    std::fs::canonicalize(path)
}

/// [`std::fs::metadata`].
///
/// # Panics
///
/// As [`about_to_ask`].
pub fn metadata(path: &Path) -> io::Result<Metadata> {
    about_to_ask(path);
    std::fs::metadata(path)
}

/// [`std::fs::symlink_metadata`].
///
/// # Panics
///
/// As [`about_to_ask`].
pub fn symlink_metadata(path: &Path) -> io::Result<Metadata> {
    about_to_ask(path);
    std::fs::symlink_metadata(path)
}

/// Says that this thread is about to ask the disk about `path`, for a caller
/// that asks in a way of its own: listing a folder, reading a file.
///
/// # Panics
///
/// In debug builds, inside a [`SharedHold`].
#[inline]
pub fn about_to_ask(path: &Path) {
    #[cfg(debug_assertions)]
    {
        refuse_inside_a_hold(path);
        stand_in::wait_for_an_answer(path);
    }
    #[cfg(not(debug_assertions))]
    let _ = path;
}

#[cfg(debug_assertions)]
thread_local! {
    /// Where this thread took the lock it holds, for as long as it holds one.
    static HELD_SINCE: std::cell::Cell<Option<&'static Location<'static>>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(debug_assertions)]
fn refuse_inside_a_hold(path: &Path) {
    if let Some(taken_at) = HELD_SINCE.get() {
        panic!(
            "{} was asked about while the lock taken at {taken_at} was held; \
             a share that does not answer would keep everyone waiting for it",
            path.display()
        );
    }
}

/// A lock every command waits for, held by this thread until the value is
/// dropped. Costs nothing in release builds.
#[must_use = "the hold is over once this is dropped"]
pub struct SharedHold {
    #[cfg(debug_assertions)]
    outer: Option<&'static Location<'static>>,
    /// The mark is on one thread, so the value stays on it.
    _on_this_thread: PhantomData<*const ()>,
}

impl SharedHold {
    /// Marks this thread as holding the lock it took at `place`.
    pub fn taken_at(place: &'static Location<'static>) -> Self {
        #[cfg(not(debug_assertions))]
        let _ = place;
        Self {
            #[cfg(debug_assertions)]
            outer: HELD_SINCE.replace(Some(place)),
            _on_this_thread: PhantomData,
        }
    }
}

impl Drop for SharedHold {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        HELD_SINCE.set(self.outer);
    }
}

/// How long [`ask_each`] lets one question wait before another thread takes
/// the questions behind it.
const PATIENCE: Duration = Duration::from_millis(25);

/// Asks `question` of each of `items` and returns the answers that came before
/// `deadline`, in the order of `items`. `None` stands for one that did not.
///
/// The questions run on threads of their own, one at a time while the disk
/// answers. One that gets no answer keeps its thread, and another thread asks
/// the rest, so a share that stopped answering costs the answers about itself
/// alone. What it answers after the deadline is dropped.
pub fn ask_each<T, A>(
    items: Vec<T>,
    deadline: Instant,
    question: impl Fn(T) -> A + Send + Sync + 'static,
) -> Vec<Option<A>>
where
    T: Send + 'static,
    A: Send + 'static,
{
    let mut answers: Vec<Option<A>> = Vec::new();
    answers.resize_with(items.len(), || None);
    let waiting: Arc<Mutex<VecDeque<(usize, T)>>> =
        Arc::new(Mutex::new(items.into_iter().enumerate().collect()));
    let question = Arc::new(question);
    let (answered, answers_in) = mpsc::channel();

    let start_asking = || {
        let (waiting, question, answered) = (
            Arc::clone(&waiting),
            Arc::clone(&question),
            answered.clone(),
        );
        let started = std::thread::Builder::new()
            .name("jotra-lookup".into())
            .spawn(move || {
                while let Some((at, item)) = next_in(&waiting) {
                    if answered.send((at, question(item))).is_err() {
                        return;
                    }
                }
            });
        if let Err(error) = started {
            tracing::warn!(%error, "no thread could be started to ask the disk");
        }
    };

    let mut missing = answers.len();
    if missing > 0 {
        start_asking();
    }
    while missing > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        match answers_in.recv_timeout(left.min(PATIENCE)) {
            Ok((at, answer)) => {
                answers[at] = Some(answer);
                missing -= 1;
            }
            Err(RecvTimeoutError::Timeout) if left.is_zero() => break,
            Err(RecvTimeoutError::Timeout) => {
                let is_work_left = !lock(&waiting).is_empty();
                if is_work_left {
                    start_asking();
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    // A thread still out finds nothing more to ask.
    lock(&waiting).clear();
    answers
}

/// [`ask_each`] of one question.
pub fn ask<A>(deadline: Instant, question: impl FnOnce() -> A + Send + 'static) -> Option<A>
where
    A: Send + 'static,
{
    let question = Mutex::new(Some(question));
    ask_each(vec![()], deadline, move |()| {
        let question = lock(&question).take();
        question.map(|question| question())
    })
    .pop()
    .flatten()
    .flatten()
}

fn next_in<T>(waiting: &Mutex<VecDeque<T>>) -> Option<T> {
    lock(waiting).pop_front()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(debug_assertions)]
pub use stand_in::{stop_answering, StoppedShare};

/// A stand-in for a share that stopped answering, which no test machine can be
/// made to have. Debug builds alone carry it.
#[cfg(debug_assertions)]
mod stand_in {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Condvar, Mutex, PoisonError};

    use super::lock;

    static STOPPED: Mutex<Vec<Arc<Folder>>> = Mutex::new(Vec::new());

    struct Folder {
        path: PathBuf,
        asking: Mutex<Asking>,
        changed: Condvar,
    }

    #[derive(Default)]
    struct Asking {
        waiting: usize,
        answers_again: bool,
    }

    /// A folder whose lookups do not answer, until this is dropped.
    #[must_use = "the folder answers again once this is dropped"]
    pub struct StoppedShare(Arc<Folder>);

    /// From here on, a lookup of `folder` or of anything under it waits until
    /// the value returned is dropped. `folder` is compared as it is spelled.
    pub fn stop_answering(folder: &Path) -> StoppedShare {
        let folder = Arc::new(Folder {
            path: folder.to_path_buf(),
            asking: Mutex::default(),
            changed: Condvar::new(),
        });
        lock(&STOPPED).push(Arc::clone(&folder));
        StoppedShare(folder)
    }

    impl StoppedShare {
        /// How many lookups are waiting for the folder to answer.
        pub fn waiting(&self) -> usize {
            lock(&self.0.asking).waiting
        }
    }

    impl Drop for StoppedShare {
        fn drop(&mut self) {
            lock(&STOPPED).retain(|folder| !Arc::ptr_eq(folder, &self.0));
            lock(&self.0.asking).answers_again = true;
            self.0.changed.notify_all();
        }
    }

    pub(super) fn wait_for_an_answer(path: &Path) {
        let stopped = lock(&STOPPED)
            .iter()
            .find(|folder| path.starts_with(&folder.path))
            .cloned();
        let Some(stopped) = stopped else {
            return;
        };
        let mut asking = lock(&stopped.asking);
        asking.waiting += 1;
        while !asking.answers_again {
            asking = stopped
                .changed
                .wait(asking)
                .unwrap_or_else(PoisonError::into_inner);
        }
        asking.waiting -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn soon() -> Instant {
        Instant::now() + Duration::from_millis(200)
    }

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    #[test]
    fn a_lookup_with_nothing_held_answers_as_the_filesystem_does() {
        let dir = TempDir::new().expect("temp dir");
        let file = dir.path().join("Launch.md");
        std::fs::write(&file, "the text").expect("seed");

        assert_eq!(
            canonicalize(&file).expect("resolved"),
            std::fs::canonicalize(&file).expect("resolved")
        );
        assert_eq!(metadata(&file).expect("metadata").len(), 8);
        assert!(symlink_metadata(&dir.path().join("gone.md")).is_err());
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "was asked about while the lock taken at")]
    fn a_lookup_inside_a_hold_panics() {
        let _held = SharedHold::taken_at(Location::caller());
        let _ = metadata(Path::new("/notes/Launch.md"));
    }

    #[test]
    fn a_hold_bars_its_own_thread_until_it_is_dropped() {
        let dir = TempDir::new().expect("temp dir");
        let held = SharedHold::taken_at(Location::caller());
        let folder = dir.path().to_path_buf();
        let elsewhere = std::thread::spawn(move || canonicalize(&folder).is_ok());
        assert!(elsewhere.join().expect("another thread may ask"));
        drop(held);

        assert!(canonicalize(dir.path()).is_ok());
    }

    #[test]
    fn answers_come_back_in_the_order_they_were_asked_for() {
        let answers = ask_each((0..50).collect(), later(), |n: u32| n * 2);
        let doubled: Vec<Option<u32>> = (0..50).map(|n| Some(n * 2)).collect();
        assert_eq!(answers, doubled);
        assert!(ask_each(Vec::<u32>::new(), later(), |n| n).is_empty());
    }

    #[test]
    fn a_question_without_an_answer_costs_its_own_answer_alone() {
        let (keep_waiting, never) = mpsc::channel::<()>();
        let never = Mutex::new(never);
        let asked = Instant::now();
        let answers = ask_each(vec![1, 2, 3, 4], soon(), move |n: u32| {
            if n == 2 {
                let _ = lock(&never).recv();
            }
            n
        });

        assert_eq!(answers, vec![Some(1), None, Some(3), Some(4)]);
        assert!(asked.elapsed() < Duration::from_secs(5));
        drop(keep_waiting);
    }

    #[test]
    fn one_question_is_answered_or_given_up_at_its_deadline() {
        assert_eq!(ask(later(), || 7), Some(7));

        let (keep_waiting, never) = mpsc::channel::<()>();
        assert_eq!(
            ask(soon(), move || {
                let _ = never.recv();
                7
            }),
            None
        );
        drop(keep_waiting);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn a_stopped_share_holds_every_lookup_below_it_until_it_answers_again() {
        let dir = TempDir::new().expect("temp dir");
        let (share, local) = (dir.path().join("share"), dir.path().join("local"));
        std::fs::create_dir(&share).expect("seed");
        std::fs::create_dir(&local).expect("seed");
        let stopped = stop_answering(&share);

        let below = share.join("Note.md");
        let asking = std::thread::spawn(move || metadata(&below).is_err());
        let deadline = later();
        while stopped.waiting() == 0 {
            assert!(Instant::now() < deadline, "the lookup never waited");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(metadata(&local).is_ok(), "another folder answers");

        drop(stopped);
        assert!(asking.join().expect("the lookup went on"));
        assert!(metadata(&share).is_ok());
    }
}
