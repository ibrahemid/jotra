//! Handing files to the running app through `<data dir>/open-requests/`, the
//! folder a second launch leaves its paths in (ADR-033), and waiting for their
//! tabs to close (ADR-017).
//!
//! A path carrying a line, and an open that waits, cannot travel through the
//! operating system's open-files path, which carries a path and nothing else.
//! They travel as an [`OpenRequest`] instead, which the app authorizes and
//! resolves path by path exactly as it does a launch argument. A plain open
//! still goes the operating system's way, as `jotra <path>` always has, unless
//! that way could reach another running copy than the one on this data folder.
//!
//! The answer to a wait is the removal of an empty marker this process left in
//! `<data dir>/waits/`. Nothing listens for it at rest: this process looks
//! while it waits, and stops looking when the marker is gone or the app holding
//! the data folder has ended.
//!
//! `get_context` asks the same way (ADR-053): a request carrying a context ask,
//! answered by a file the app leaves in `<data dir>/context-answers/`, which
//! this process looks for only while that one call waits. So does a write held
//! for the person's answer: the proposal waits in `write-reviews/`, and the
//! answer lands in `review-answers/`. One whose program gives up is taken back
//! with a request of its own. And so does a text `jotra rewrite` hands
//! over: it waits in `rewrite-orders/`, and the rewritten one lands in
//! `rewrite-answers/`. That wait has no clock: each side holds a file the other
//! looks at, and the system lets go of it when the process that held it ends
//! ([`rewrite_order`]).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use jotra_core::instance::{ContextAsk, OpenRequest, ReviewAsk, RewriteAsk, OPEN_REQUEST_FRESH_MS};
use jotra_core::open_context::OpenContext;
use jotra_core::rewrite_order::{RewriteAnswer, RewriteOrder, RewriteUnavailable};
use jotra_core::write_review::{Cancelled, ReviewAnswer, ReviewUnavailable, WriteProposal};
use jotra_storage::instance::{create_wait_marker, new_wait_token, send_request};
use jotra_storage::open_context::{take_answer, withdraw_answer};
use jotra_storage::{rewrite_order, write_review};

use crate::output::system_words;
use crate::verbs::OpenPlan;

/// How long a running app has to take a request before the open is called
/// unanswered.
pub const TAKE_WAIT_RUNNING: Duration = Duration::from_secs(10);

/// How long an app this command started has to take a request: as long as a
/// request stays worth acting on.
pub const TAKE_WAIT_LAUNCHED: Duration = Duration::from_millis(OPEN_REQUEST_FRESH_MS as u64);

/// How often the command looks while it waits.
pub const POLL: Duration = Duration::from_millis(100);

/// How long each step of a hand-over may take.
#[derive(Debug, Clone, Copy)]
pub struct Timings {
    /// For a request to a running app to be taken.
    pub running: Duration,
    /// For a request to an app this command started to be taken.
    pub launched: Duration,
    /// Between two looks.
    pub poll: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            running: TAKE_WAIT_RUNNING,
            launched: TAKE_WAIT_LAUNCHED,
            poll: POLL,
        }
    }
}

/// What came of handing files to the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivered {
    /// The app has the files.
    Opened,
    /// The app had the files and every tab they opened has closed.
    Closed,
    /// The app had the files and has ended since, closing their tabs.
    AppEnded,
}

/// Why nothing was handed over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffError {
    /// There is nothing to open at a path, in the system's words.
    CannotOpen(PathBuf, String),
    /// A path the request would carry is not UTF-8, which the request cannot
    /// spell.
    NotUtf8(PathBuf),
    /// The request or the marker could not be written.
    NotSent(String),
    /// The app did not take the request in time. It was withdrawn.
    Unanswered,
}

impl std::fmt::Display for HandoffError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HandoffError::CannotOpen(path, reason) => {
                write!(f, "{} cannot be opened: {reason}", path.display())
            }
            HandoffError::NotUtf8(path) => write!(
                f,
                "{} cannot be handed to Jotra, because its name is not UTF-8",
                path.display()
            ),
            HandoffError::NotSent(reason) => write!(f, "could not reach Jotra: {reason}"),
            HandoffError::Unanswered => write!(f, "Jotra did not answer, so nothing was opened"),
        }
    }
}

/// Whether an app holds the data folder at `jotra_dir`
/// ([`jotra_storage::instance::is_held`]).
pub fn is_app_running(jotra_dir: &Path) -> bool {
    jotra_storage::instance::is_held(jotra_dir)
}

/// Opens `plan` in the app holding `jotra_dir`, starting it through `launch`
/// when none does.
///
/// With nothing but paths to open, `launch` is handed the paths and the
/// operating system's open-files path carries them, as `jotra <path>` always
/// has. Otherwise the request goes to the folder the app takes requests from,
/// and `launch` is handed nothing, and only when no app holds the folder: the
/// app it starts takes the request on its first look, and a running app
/// brings itself forward when it takes one.
///
/// `names_folder` says that the person named the data folder and that `launch`
/// reaches a running app by its name alone, so of two copies it could reach the
/// one on another folder. Whatever the plan then holds, an app on this folder
/// is sent it as a request.
///
/// A path with nothing at it stops the whole open before any of this: the app
/// leaves such a path out, and brings no word of that back.
///
/// # Errors
///
/// [`HandoffError`]: nothing was opened, and no request or marker is left.
pub fn deliver(
    jotra_dir: &Path,
    plan: &OpenPlan,
    names_folder: bool,
    launch: impl FnOnce(&[PathBuf]),
    timings: Timings,
) -> Result<Delivered, HandoffError> {
    for path in &plan.paths {
        std::fs::metadata(path)
            .map_err(|error| HandoffError::CannotOpen(path.clone(), system_words(&error)))?;
    }
    let is_plain = plan.lines.is_empty() && !plan.wait;
    if is_plain && !names_folder {
        launch(&plan.paths);
        return Ok(Delivered::Opened);
    }
    let running = is_app_running(jotra_dir);
    if is_plain && !running {
        launch(&plan.paths);
        return Ok(Delivered::Opened);
    }

    let mut paths = Vec::with_capacity(plan.paths.len());
    for path in &plan.paths {
        let spelled = path
            .to_str()
            .ok_or_else(|| HandoffError::NotUtf8(path.clone()))?;
        paths.push(spelled.to_string());
    }
    let wait = if plan.wait {
        let token = new_wait_token();
        let marker = create_wait_marker(jotra_dir, &token)
            .map_err(|error| HandoffError::NotSent(error.to_string()))?;
        Some((token, marker))
    } else {
        None
    };
    let request = OpenRequest {
        paths,
        sent_at_ms: now_ms(),
        lines: plan.lines.clone(),
        wait: wait.as_ref().map(|(token, _)| token.clone()),
        links: Vec::new(),
        context: None,
        review: None,
        rewrite: None,
    };
    let withdraw_marker = |wait: &Option<(String, PathBuf)>| {
        if let Some((_, marker)) = wait {
            let _ = std::fs::remove_file(marker);
        }
    };
    let sent = match send_request(jotra_dir, &request) {
        Ok(sent) => sent,
        Err(error) => {
            withdraw_marker(&wait);
            return Err(HandoffError::NotSent(error.to_string()));
        }
    };
    if !running {
        launch(&[]);
    }
    let allowed = if running {
        timings.running
    } else {
        timings.launched
    };
    if !is_taken(&sent, allowed, timings.poll) {
        let _ = std::fs::remove_file(&sent);
        withdraw_marker(&wait);
        return Err(HandoffError::Unanswered);
    }
    match wait {
        None => Ok(Delivered::Opened),
        Some((_, marker)) => Ok(wait_for_close(jotra_dir, &marker, timings.poll)),
    }
}

/// How far a link handed with [`deliver_link`] got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkDelivery {
    /// The app took the link.
    Taken,
    /// The app was started and had not taken the link when the wait ran out.
    /// The request is left for it to take as it opens.
    Starting,
}

/// Hands the `jotra://` link `link` to the app holding `jotra_dir`, starting it
/// through `launch` when none does, and returns once the app has taken it, or,
/// for an app it started, once `timings.launched` has passed.
///
/// The link travels as a request and the app reads it through the same
/// grammar as a clicked link (ADR-052), so `jotra mcp` can ask for nothing a
/// link on a web page could not. `launch` answers whether it started the app.
///
/// # Errors
///
/// [`HandoffError`]: the link was not taken by a running app, or the app
/// could not be started, and no request is left.
pub fn deliver_link(
    jotra_dir: &Path,
    link: &str,
    launch: impl FnOnce() -> bool,
    timings: Timings,
) -> Result<LinkDelivery, HandoffError> {
    let running = is_app_running(jotra_dir);
    let request = OpenRequest {
        sent_at_ms: now_ms(),
        links: vec![link.to_string()],
        ..OpenRequest::default()
    };
    let sent = send_request(jotra_dir, &request)
        .map_err(|error| HandoffError::NotSent(error.to_string()))?;
    if !running && !launch() {
        let _ = std::fs::remove_file(&sent);
        return Err(HandoffError::NotSent(
            "Jotra could not be started".to_string(),
        ));
    }
    let allowed = if running {
        timings.running
    } else {
        timings.launched
    };
    if is_taken(&sent, allowed, timings.poll) {
        return Ok(LinkDelivery::Taken);
    }
    if !running {
        return Ok(LinkDelivery::Starting);
    }
    let _ = std::fs::remove_file(&sent);
    Err(HandoffError::Unanswered)
}

/// Asks the app holding `jotra_dir` which file is open and what is selected in
/// it, for `program`, and returns its answer.
///
/// Answers [`OpenContext::nothing_open`] at once when no app holds the folder:
/// a Jotra that is not running has no file open, and this never starts one.
/// Otherwise the ask waits in `open-requests/` and its answer is looked for
/// every `poll` until `allowed` has passed.
///
/// # Errors
///
/// [`HandoffError`]: the ask could not be written, or the app did not answer
/// in time. The ask and any answer that lands later are removed.
pub fn ask_context(
    jotra_dir: &Path,
    program: &str,
    allowed: Duration,
    poll: Duration,
) -> Result<OpenContext, HandoffError> {
    if !is_app_running(jotra_dir) {
        return Ok(OpenContext::nothing_open());
    }
    let token = new_wait_token();
    let request = OpenRequest {
        sent_at_ms: now_ms(),
        context: Some(ContextAsk {
            token: token.clone(),
            program: program.to_string(),
        }),
        ..OpenRequest::default()
    };
    let sent = send_request(jotra_dir, &request)
        .map_err(|error| HandoffError::NotSent(error.to_string()))?;
    let deadline = Instant::now() + allowed;
    loop {
        if let Some(answer) = take_answer(jotra_dir, &token) {
            return Ok(answer);
        }
        if Instant::now() >= deadline {
            let _ = std::fs::remove_file(&sent);
            withdraw_answer(jotra_dir, &token);
            return Err(HandoffError::Unanswered);
        }
        std::thread::sleep(poll);
    }
}

/// Shows `proposal` in the app holding `jotra_dir` and returns the person's
/// answer.
///
/// [`ReviewUnavailable::NotRunning`] at once when no app holds the folder:
/// this never starts one. Otherwise the proposal waits in `write-reviews/`
/// beside a request carrying its token, and the answer is looked for every
/// `poll` until `allowed` has passed, the app ends or the program gives up.
/// Whatever happens, the request, the proposal and any answer are gone when
/// this returns. A program that gave up leaves a withdrawal in their place,
/// which closes the app's question.
///
/// # Errors
///
/// [`ReviewUnavailable`]: no app to ask, the proposal could not be left,
/// nobody answered in time, or `cancelled` came first.
pub fn ask_review(
    jotra_dir: &Path,
    proposal: &WriteProposal,
    allowed: Duration,
    poll: Duration,
    cancelled: Cancelled<'_>,
) -> Result<ReviewAnswer, ReviewUnavailable> {
    if !is_app_running(jotra_dir) {
        return Err(ReviewUnavailable::NotRunning);
    }
    let token = new_wait_token();
    // Before the proposal is left: an answer is refused when nobody holds this.
    let held =
        write_review::hold_server(jotra_dir, &token).map_err(|_| ReviewUnavailable::NotShown)?;
    write_review::write_proposal(jotra_dir, &token, proposal)
        .map_err(|_| ReviewUnavailable::NotShown)?;
    let request = |withdrawn| OpenRequest {
        sent_at_ms: now_ms(),
        review: Some(ReviewAsk {
            token: token.clone(),
            program: proposal.program.clone(),
            withdrawn,
        }),
        ..OpenRequest::default()
    };
    let sent = match send_request(jotra_dir, &request(false)) {
        Ok(sent) => sent,
        Err(_) => {
            write_review::withdraw(jotra_dir, &token);
            return Err(ReviewUnavailable::NotShown);
        }
    };
    let deadline = Instant::now() + allowed;
    let outcome = loop {
        let answer = write_review::take_answer(jotra_dir, &token);
        // Asked after the look: an Apply given once the program had given up
        // is found here and not used.
        if cancelled() {
            break Err(ReviewUnavailable::Cancelled);
        }
        if let Some(answer) = answer {
            break Ok(answer);
        }
        if Instant::now() >= deadline {
            break Err(ReviewUnavailable::Unanswered);
        }
        if !is_app_running(jotra_dir) {
            break Err(ReviewUnavailable::NotRunning);
        }
        std::thread::sleep(poll);
    };
    let _ = std::fs::remove_file(&sent);
    write_review::withdraw(jotra_dir, &token);
    drop(held);
    if outcome == Err(ReviewUnavailable::Cancelled) {
        // Sent once the proposal is gone. Lost, it costs the question staying
        // open until its time is up: an answer to it is refused.
        let _ = send_request(jotra_dir, &request(true));
    }
    outcome
}

/// How long an app that has taken a rewrite's request has to start on its text.
/// One that knows the ask starts in the pass that takes the request, and an
/// older one never does.
pub const START_WAIT: Duration = Duration::from_secs(2);

/// How long the steps of a rewrite may take. The rewrite itself has no limit.
#[derive(Debug, Clone, Copy)]
pub struct RewriteTimings {
    /// For the running app to start on the text.
    pub taken: Duration,
    /// For it to start on the text once it has taken the request.
    pub started: Duration,
    /// Before the person is told that the answer is still awaited.
    pub notice_after: Duration,
    /// Between two looks.
    pub poll: Duration,
}

impl Default for RewriteTimings {
    fn default() -> Self {
        Self {
            taken: TAKE_WAIT_RUNNING,
            started: START_WAIT,
            notice_after: crate::PIPE_FIRST_BYTE_WAIT,
            poll: POLL,
        }
    }
}

/// Hands `order` to the app holding `jotra_dir` and returns its answer.
///
/// [`RewriteUnavailable::NotRunning`] at once when no app holds the folder:
/// this never starts one, and never makes the request itself. An app at work on
/// the text is waited for however long it takes, and `on_wait` runs once when
/// `timings.notice_after` has passed with no answer. Whatever happens, the
/// request, the order and any answer are gone when this returns. A command that
/// is killed first leaves them to the app, which sees its file let go.
///
/// # Errors
///
/// [`RewriteUnavailable`]: no app to ask, the order could not be left, or the
/// app did not take it or let go of it with no answer.
pub fn ask_rewrite(
    jotra_dir: &Path,
    order: &RewriteOrder,
    timings: RewriteTimings,
    on_wait: impl FnOnce(),
) -> Result<RewriteAnswer, RewriteUnavailable> {
    if !is_app_running(jotra_dir) {
        return Err(RewriteUnavailable::NotRunning);
    }
    let token = new_wait_token();
    // Before the text is left: an app takes none whose command is not there.
    let held =
        rewrite_order::hold_command(jotra_dir, &token).map_err(|_| RewriteUnavailable::NotSent)?;
    let request = OpenRequest {
        sent_at_ms: now_ms(),
        rewrite: Some(RewriteAsk {
            token: token.clone(),
        }),
        ..OpenRequest::default()
    };
    let sent = rewrite_order::write_order(jotra_dir, &token, order)
        .and_then(|()| send_request(jotra_dir, &request));
    let outcome = match sent {
        Ok(sent) => {
            let outcome = await_answer(jotra_dir, &token, &sent, timings, on_wait);
            let _ = std::fs::remove_file(&sent);
            outcome
        }
        Err(_) => Err(RewriteUnavailable::NotSent),
    };
    rewrite_order::withdraw(jotra_dir, &token);
    drop(held);
    outcome
}

/// Looks for the answer to `token` until it comes or cannot come any more.
/// `request` is the file the app takes to hear of the text.
fn await_answer(
    jotra_dir: &Path,
    token: &str,
    request: &Path,
    timings: RewriteTimings,
    on_wait: impl FnOnce(),
) -> Result<RewriteAnswer, RewriteUnavailable> {
    let asked = Instant::now();
    let mut request_taken: Option<Instant> = None;
    let mut on_wait = Some(on_wait);
    loop {
        if let Some(answer) = rewrite_order::take_answer(jotra_dir, token) {
            return Ok(answer);
        }
        if request_taken.is_none() && !request.exists() {
            request_taken = Some(Instant::now());
        }
        // In this order: the app holds its file before it takes the text, so a
        // text that is gone with nobody at work on it is done with.
        let is_text_waiting = rewrite_order::is_order_waiting(jotra_dir, token);
        let look = Look {
            is_text_waiting,
            is_worked_on: rewrite_order::is_app_working(jotra_dir, token),
            is_app_running: is_app_running(jotra_dir),
            waited: asked.elapsed(),
            since_request_taken: request_taken.map(|at| at.elapsed()),
        };
        if let Some(why) = why_no_answer_can_come(look, timings) {
            return last_answer(jotra_dir, token, timings).ok_or(why);
        }
        if look.waited >= timings.notice_after {
            if let Some(on_wait) = on_wait.take() {
                on_wait();
            }
        }
        std::thread::sleep(timings.poll);
    }
}

/// What one look found of a text that has no answer yet.
#[derive(Debug, Clone, Copy)]
struct Look {
    /// The text is still where the command left it.
    is_text_waiting: bool,
    /// The app holds its file for the text.
    is_worked_on: bool,
    /// An app holds the data folder.
    is_app_running: bool,
    /// Since the text was handed over.
    waited: Duration,
    /// Since the app took the request, once it has.
    since_request_taken: Option<Duration>,
}

/// Why no answer can come any more, or `None` while one still can.
///
/// What says that a text was taken is the app's file, never the missing text:
/// Windows can keep the app from removing a text it has read.
fn why_no_answer_can_come(look: Look, timings: RewriteTimings) -> Option<RewriteUnavailable> {
    if look.is_worked_on {
        return None;
    }
    if !look.is_text_waiting {
        return Some(RewriteUnavailable::NoAnswer);
    }
    if !look.is_app_running {
        return Some(RewriteUnavailable::NotRunning);
    }
    let is_ignored = look.waited >= timings.taken
        || look
            .since_request_taken
            .is_some_and(|since| since >= timings.started);
    is_ignored.then_some(RewriteUnavailable::NotTaken)
}

/// The answer that landed since the last look, if one did. One that is there
/// and that another program keeps from being read is tried until
/// `timings.taken` has passed.
fn last_answer(jotra_dir: &Path, token: &str, timings: RewriteTimings) -> Option<RewriteAnswer> {
    let deadline = Instant::now() + timings.taken;
    loop {
        if let Some(answer) = rewrite_order::take_answer(jotra_dir, token) {
            return Some(answer);
        }
        if !rewrite_order::is_answer_waiting(jotra_dir, token) || Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(timings.poll);
    }
}

/// Whether the request at `sent` is taken within `allowed`.
fn is_taken(sent: &Path, allowed: Duration, poll: Duration) -> bool {
    let deadline = Instant::now() + allowed;
    loop {
        if !sent.exists() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(poll);
    }
}

/// Returns once the app removes `marker`, or once no app holds `jotra_dir`.
///
/// An app that ended has closed every tab it had, which is what the wait was
/// for; the marker it never removed is removed here.
pub fn wait_for_close(jotra_dir: &Path, marker: &Path, poll: Duration) -> Delivered {
    loop {
        if !marker.exists() {
            return Delivered::Closed;
        }
        if !is_app_running(jotra_dir) {
            let _ = std::fs::remove_file(marker);
            return Delivered::AppEnded;
        }
        std::thread::sleep(poll);
    }
}

/// Milliseconds since the Unix epoch, the stamp a request carries.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| i64::try_from(since.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jotra_core::instance::Ask;
    use jotra_storage::instance::{acquire, clear_waits, release_wait, take_requests, waits_dir};
    use std::cell::RefCell;
    use std::sync::Mutex;

    fn quick() -> Timings {
        Timings {
            running: Duration::from_secs(5),
            launched: Duration::from_millis(200),
            poll: Duration::from_millis(10),
        }
    }

    fn plan(paths: &[&str], line: Option<u32>, wait: bool) -> OpenPlan {
        let mut plan = OpenPlan {
            paths: paths.iter().map(PathBuf::from).collect(),
            wait,
            ..OpenPlan::default()
        };
        if let (Some(line), Some(first)) = (line, paths.first()) {
            plan.lines.insert((*first).to_string(), line);
        }
        plan
    }

    /// A file in `dir` to open, by its whole path.
    fn file_in(dir: &Path, name: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, "").expect("file");
        path.to_str().expect("UTF-8").to_string()
    }

    /// Plays the running app: takes the first request that arrives and hands
    /// it to `answer`.
    fn app(jotra_dir: PathBuf, answer: impl FnOnce(&Path, OpenRequest) + Send + 'static) {
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if let Some(request) = take_requests(&jotra_dir).into_iter().next() {
                    answer(&jotra_dir, request);
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
    }

    #[test]
    fn with_no_app_running_plain_paths_go_to_the_launcher() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = file_in(dir.path(), "a.md");
        let launched = RefCell::new(None);
        let delivered = deliver(
            dir.path(),
            &plan(&[&file], None, false),
            false,
            |paths| *launched.borrow_mut() = Some(paths.to_vec()),
            quick(),
        );
        assert_eq!(delivered, Ok(Delivered::Opened));
        assert_eq!(launched.into_inner(), Some(vec![PathBuf::from(file)]));
        assert!(take_requests(dir.path()).is_empty());
    }

    #[test]
    fn plain_paths_go_to_the_launcher_while_the_app_runs_too() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _app = acquire(dir.path()).expect("the app holds the folder");
        let file = file_in(dir.path(), "a.md");
        let launched = RefCell::new(None);
        let delivered = deliver(
            dir.path(),
            &plan(&[&file], None, false),
            false,
            |paths| *launched.borrow_mut() = Some(paths.to_vec()),
            quick(),
        );
        assert_eq!(delivered, Ok(Delivered::Opened));
        assert_eq!(launched.into_inner(), Some(vec![PathBuf::from(file)]));
        assert!(take_requests(dir.path()).is_empty());
    }

    #[test]
    fn an_app_on_a_folder_named_by_the_person_is_sent_every_open_as_a_request() {
        let notes = tempfile::tempdir().expect("tempdir");
        let file = file_in(notes.path(), "a.md");
        let folder = notes.path().to_str().expect("UTF-8");
        for paths in [&[file.as_str()][..], &[folder], &[]] {
            let dir = tempfile::tempdir().expect("tempdir");
            let _app = acquire(dir.path()).expect("the app holds the folder");
            let (tx, rx) = std::sync::mpsc::channel();
            app(dir.path().to_path_buf(), move |_, request| {
                tx.send(request).expect("send");
            });
            let delivered = deliver(
                dir.path(),
                &plan(paths, None, false),
                true,
                |_| panic!("a launch could reach another copy of the app"),
                quick(),
            );
            assert_eq!(delivered, Ok(Delivered::Opened));
            let request = rx.recv().expect("taken");
            assert_eq!(request.paths, paths);
            assert!(request.shows_the_window());
            assert!(take_requests(dir.path()).is_empty());
        }
    }

    #[test]
    fn a_folder_named_by_the_person_that_no_app_is_on_gets_one_started_for_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = file_in(dir.path(), "a.md");
        let launched = RefCell::new(None);
        let delivered = deliver(
            dir.path(),
            &plan(&[&file], None, false),
            true,
            |paths| *launched.borrow_mut() = Some(paths.to_vec()),
            quick(),
        );
        assert_eq!(delivered, Ok(Delivered::Opened));
        assert_eq!(launched.into_inner(), Some(vec![PathBuf::from(file)]));
        assert!(take_requests(dir.path()).is_empty());
    }

    #[test]
    fn a_running_app_is_handed_the_request_and_nothing_is_launched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _app = acquire(dir.path()).expect("the app holds the folder");
        let (tx, rx) = std::sync::mpsc::channel();
        app(dir.path().to_path_buf(), move |_, request| {
            tx.send(request).expect("send");
        });
        let file = file_in(dir.path(), "a.md");
        let delivered = deliver(
            dir.path(),
            &plan(&[&file], Some(12), false),
            false,
            |_| panic!("nothing is launched while the app runs"),
            quick(),
        );
        assert_eq!(delivered, Ok(Delivered::Opened));
        let request = rx.recv().expect("taken");
        assert_eq!(request.lines.get(&file), Some(&12));
        assert_eq!(request.paths, vec![file]);
        assert_eq!(request.wait, None);
    }

    #[test]
    fn a_wait_returns_when_the_app_answers_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _app = acquire(dir.path()).expect("the app holds the folder");
        app(dir.path().to_path_buf(), |jotra_dir, request| {
            std::thread::sleep(Duration::from_millis(50));
            release_wait(jotra_dir, request.wait_token().expect("a token"));
        });
        let delivered = deliver(
            dir.path(),
            &plan(&[&file_in(dir.path(), "msg.txt")], None, true),
            false,
            |_| panic!("nothing is launched while the app runs"),
            quick(),
        );
        assert_eq!(delivered, Ok(Delivered::Closed));
        assert_eq!(
            std::fs::read_dir(waits_dir(dir.path()))
                .expect("waits")
                .count(),
            0
        );
    }

    #[test]
    fn a_wait_returns_when_the_app_ends() {
        let dir = tempfile::tempdir().expect("tempdir");
        let held = acquire(dir.path()).expect("the app holds the folder");
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        app(dir.path().to_path_buf(), move |_, _| {
            tx.send(()).expect("send");
        });
        let ender = std::thread::spawn(move || {
            rx.recv().expect("taken");
            std::thread::sleep(Duration::from_millis(50));
            drop(held);
        });
        let delivered = deliver(
            dir.path(),
            &plan(&[&file_in(dir.path(), "msg.txt")], None, true),
            false,
            |_| panic!("nothing is launched while the app runs"),
            quick(),
        );
        ender.join().expect("ender");
        assert_eq!(delivered, Ok(Delivered::AppEnded));
        assert_eq!(
            std::fs::read_dir(waits_dir(dir.path()))
                .expect("waits")
                .count(),
            0
        );
    }

    #[test]
    fn with_no_app_running_a_line_starts_it_empty_handed_and_leaves_the_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        let launched = RefCell::new(None);
        let jotra_dir = dir.path().to_path_buf();
        let file = file_in(dir.path(), "a.md");
        let delivered = deliver(
            dir.path(),
            &plan(&[&file], Some(3), false),
            false,
            |paths| {
                *launched.borrow_mut() = Some(paths.to_vec());
                // The app this started takes the request on its first look.
                let request = take_requests(&jotra_dir).into_iter().next();
                assert_eq!(request.and_then(|r| r.lines.get(&file).copied()), Some(3));
            },
            quick(),
        );
        assert_eq!(delivered, Ok(Delivered::Opened));
        assert_eq!(launched.into_inner(), Some(Vec::new()));
    }

    #[test]
    fn a_wait_that_starts_the_app_lasts_until_the_tab_closes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let jotra_dir = dir.path().to_path_buf();
        let tab_open_for = Duration::from_millis(200);
        let started = Instant::now();
        let delivered = deliver(
            dir.path(),
            &plan(&[&file_in(dir.path(), "msg.txt")], None, true),
            false,
            |_| {
                // A cold start as the app makes it: claim the folder, clear
                // what an earlier run left, then take the request and close
                // the tab a moment later.
                let jotra_dir = jotra_dir.clone();
                std::thread::spawn(move || {
                    let _lock = acquire(&jotra_dir).expect("the app claims the folder");
                    clear_waits(&jotra_dir);
                    let request = take_requests(&jotra_dir)
                        .into_iter()
                        .next()
                        .expect("the request");
                    std::thread::sleep(tab_open_for);
                    release_wait(&jotra_dir, request.wait_token().expect("a token"));
                    std::thread::sleep(Duration::from_millis(100));
                });
            },
            quick(),
        );
        assert_eq!(delivered, Ok(Delivered::Closed));
        assert!(
            started.elapsed() >= tab_open_for,
            "the wait ended before the tab closed"
        );
    }

    #[test]
    fn an_unanswered_request_is_withdrawn_with_its_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let delivered = deliver(
            dir.path(),
            &plan(&[&file_in(dir.path(), "a.md")], None, true),
            false,
            |_| {},
            quick(),
        );
        assert_eq!(delivered, Err(HandoffError::Unanswered));
        assert!(take_requests(dir.path()).is_empty());
        assert_eq!(
            std::fs::read_dir(waits_dir(dir.path()))
                .expect("waits")
                .count(),
            0
        );
    }

    #[test]
    fn a_path_with_nothing_at_it_is_named_and_nothing_is_opened() {
        for (line, wait, names_folder) in [
            (None, false, false),
            (None, false, true),
            (Some(12), false, false),
            (None, true, false),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let _app = acquire(dir.path()).expect("the app holds the folder");
            app(dir.path().to_path_buf(), |jotra_dir, request| {
                // It opens nothing, so a wait is over at once.
                if let Some(token) = request.wait_token() {
                    release_wait(jotra_dir, token);
                }
            });
            let missing = dir.path().join("Missing.md");
            let refused = deliver(
                dir.path(),
                &plan(
                    &[
                        &file_in(dir.path(), "a.md"),
                        missing.to_str().expect("UTF-8"),
                    ],
                    line,
                    wait,
                ),
                names_folder,
                |_| panic!("nothing is launched"),
                quick(),
            )
            .expect_err("nothing is there to open");
            let said = refused.to_string();
            assert!(
                said.starts_with(&format!("{} cannot be opened: ", missing.display())),
                "{said}"
            );
            assert!(take_requests(dir.path()).is_empty());
            assert_eq!(left_in(waits_dir(dir.path())), 0);
        }
    }

    #[test]
    fn a_link_is_handed_to_the_running_app_as_it_was_given() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _app = acquire(dir.path()).expect("the app holds the folder");
        let (tx, rx) = std::sync::mpsc::channel();
        app(dir.path().to_path_buf(), move |_, request| {
            tx.send(request).expect("send");
        });
        let link = "jotra://open?path=Plan.md&line=12";
        let delivered = deliver_link(
            dir.path(),
            link,
            || panic!("nothing is launched while the app runs"),
            quick(),
        );
        assert_eq!(delivered, Ok(LinkDelivery::Taken));
        let request = rx.recv().expect("taken");
        assert_eq!(request.links, vec![link.to_string()]);
        assert!(request.paths.is_empty());
    }

    #[test]
    fn a_link_starts_the_app_when_none_holds_the_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let launched = RefCell::new(false);
        let jotra_dir = dir.path().to_path_buf();
        let delivered = deliver_link(
            dir.path(),
            "jotra://open?path=Plan.md",
            || {
                *launched.borrow_mut() = true;
                app(jotra_dir.clone(), |_, _| {});
                true
            },
            quick(),
        );
        assert_eq!(delivered, Ok(LinkDelivery::Taken));
        assert!(launched.into_inner());
    }

    #[test]
    fn a_link_for_an_app_still_starting_is_left_for_it_once_the_wait_runs_out() {
        let dir = tempfile::tempdir().expect("tempdir");
        let starting = Timings {
            launched: Duration::from_millis(50),
            ..quick()
        };
        assert_eq!(
            deliver_link(dir.path(), "jotra://open?path=Plan.md", || true, starting),
            Ok(LinkDelivery::Starting)
        );
        let waiting = take_requests(dir.path());
        assert_eq!(waiting.len(), 1);
        assert_eq!(
            waiting[0].links,
            vec!["jotra://open?path=Plan.md".to_string()]
        );
    }

    #[test]
    fn a_link_nobody_takes_is_withdrawn() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            deliver_link(dir.path(), "jotra://open?path=Plan.md", || false, quick()),
            Err(HandoffError::NotSent(
                "Jotra could not be started".to_string()
            ))
        );
        assert!(take_requests(dir.path()).is_empty());

        let _app = acquire(dir.path()).expect("an app that never answers");
        let slow = Timings {
            running: Duration::from_millis(50),
            ..quick()
        };
        assert_eq!(
            deliver_link(dir.path(), "jotra://open?path=Plan.md", || true, slow),
            Err(HandoffError::Unanswered)
        );
        assert!(take_requests(dir.path()).is_empty());
    }

    #[test]
    fn with_no_app_running_nothing_is_open_and_nothing_is_asked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let answer = ask_context(
            dir.path(),
            "Claude Code",
            Duration::from_secs(1),
            Duration::from_millis(5),
        );
        assert_eq!(answer, Ok(OpenContext::nothing_open()));
        assert!(take_requests(dir.path()).is_empty());
    }

    #[test]
    fn a_running_app_is_asked_for_the_open_file_and_its_answer_is_taken_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _app = acquire(dir.path()).expect("the test plays the running app");
        let open = OpenContext {
            path: Some("/notes/Plan.md".to_string()),
            unsaved: true,
            ..OpenContext::default()
        };
        let written = open.clone();
        app(dir.path().to_path_buf(), move |jotra_dir, request| {
            assert!(request.paths.is_empty() && request.links.is_empty());
            let ask = request.context.expect("a context ask");
            assert_eq!(ask.program, "Claude Code");
            jotra_storage::open_context::write_answer(jotra_dir, &ask.token, &written)
                .expect("answer");
        });

        let answer = ask_context(
            dir.path(),
            "Claude Code",
            Duration::from_secs(5),
            Duration::from_millis(5),
        );

        assert_eq!(answer, Ok(open));
        let left = std::fs::read_dir(jotra_storage::open_context::answers_dir(dir.path()))
            .expect("the answers folder")
            .count();
        assert_eq!(left, 0, "the answer is removed once read");
    }

    fn proposal() -> WriteProposal {
        WriteProposal {
            program: "claude-code".to_string(),
            path: "/notes/Plan.md".to_string(),
            change: jotra_core::write_review::ProposedChange::Edit {
                before: "one\n".to_string(),
                after: "one\ntwo\n".to_string(),
            },
        }
    }

    fn left_in(dir: PathBuf) -> usize {
        std::fs::read_dir(dir).map_or(0, |entries| entries.count())
    }

    #[test]
    fn with_no_app_running_a_held_write_asks_nobody() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            ask_review(
                dir.path(),
                &proposal(),
                Duration::from_secs(1),
                Duration::from_millis(5),
                &|| false
            ),
            Err(ReviewUnavailable::NotRunning)
        );
        assert!(take_requests(dir.path()).is_empty());
        assert_eq!(left_in(write_review::proposals_dir(dir.path())), 0);
    }

    #[test]
    fn a_running_app_is_shown_the_change_and_its_answer_is_returned() {
        for given in [ReviewAnswer::Apply, ReviewAnswer::Discard] {
            let dir = tempfile::tempdir().expect("tempdir");
            let _app = acquire(dir.path()).expect("the test plays the running app");
            app(dir.path().to_path_buf(), move |jotra_dir, request| {
                assert!(request.paths.is_empty() && request.context.is_none());
                assert!(!request.shows_the_window());
                let ask = request.review.expect("a review ask");
                assert_eq!(ask.program, "claude-code");
                assert_eq!(
                    write_review::read_proposal(jotra_dir, &ask.token),
                    Some(proposal()),
                    "the app reads what would change"
                );
                write_review::write_answer(jotra_dir, &ask.token, given).expect("answer");
            });

            let answer = ask_review(
                dir.path(),
                &proposal(),
                Duration::from_secs(5),
                Duration::from_millis(5),
                &|| false,
            );

            assert_eq!(answer, Ok(given));
            assert_eq!(left_in(write_review::proposals_dir(dir.path())), 0);
            assert_eq!(left_in(write_review::answers_dir(dir.path())), 0);
        }
    }

    #[test]
    fn a_held_write_nobody_answers_is_withdrawn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _app = acquire(dir.path()).expect("the test plays the running app");
        let answer = ask_review(
            dir.path(),
            &proposal(),
            Duration::from_millis(100),
            Duration::from_millis(5),
            &|| false,
        );
        assert_eq!(answer, Err(ReviewUnavailable::Unanswered));
        assert!(take_requests(dir.path()).is_empty());
        assert_eq!(left_in(write_review::proposals_dir(dir.path())), 0);
    }

    #[test]
    fn an_apply_found_once_the_program_gave_up_is_not_used_and_the_question_is_taken_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _app = acquire(dir.path()).expect("the test plays the running app");
        let asked = Mutex::new(None);
        let applied_then_given_up = || {
            let mut asked = asked.lock().expect("asked");
            if asked.is_some() {
                return true;
            }
            let request = take_requests(dir.path()).pop().expect("a request");
            let ask = request.review.expect("a review ask");
            assert!(write_review::is_waited_on(dir.path(), &ask.token));
            write_review::write_answer(dir.path(), &ask.token, ReviewAnswer::Apply)
                .expect("answer");
            *asked = Some(ask);
            false
        };

        let answer = ask_review(
            dir.path(),
            &proposal(),
            Duration::from_secs(5),
            Duration::from_millis(5),
            &applied_then_given_up,
        );

        assert_eq!(answer, Err(ReviewUnavailable::Cancelled));
        let asked = asked.into_inner().expect("asked").expect("a review ask");
        assert!(!asked.withdrawn);
        let left = take_requests(dir.path());
        assert_eq!(left.len(), 1);
        assert_eq!(
            left[0].asks(now_ms()),
            [Ask::ReviewWithdrawn(&ReviewAsk {
                withdrawn: true,
                ..asked
            })]
        );
        assert_eq!(left_in(write_review::proposals_dir(dir.path())), 0);
        assert_eq!(left_in(write_review::answers_dir(dir.path())), 0);
    }

    #[test]
    fn a_held_write_given_up_on_before_the_app_looked_leaves_no_question() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _app = acquire(dir.path()).expect("the test plays the running app");
        let answer = ask_review(
            dir.path(),
            &proposal(),
            Duration::from_secs(5),
            Duration::from_millis(5),
            &|| true,
        );
        assert_eq!(answer, Err(ReviewUnavailable::Cancelled));
        let left = take_requests(dir.path());
        assert!(
            matches!(left[0].asks(now_ms())[..], [Ask::ReviewWithdrawn(_)]),
            "{left:?}"
        );
        assert_eq!(left.len(), 1);
        assert_eq!(left_in(write_review::proposals_dir(dir.path())), 0);
    }

    #[test]
    fn a_held_write_stops_waiting_when_the_app_ends() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_lock = acquire(dir.path()).expect("the test plays the running app");
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(app_lock);
        });
        let answer = ask_review(
            dir.path(),
            &proposal(),
            Duration::from_secs(5),
            Duration::from_millis(5),
            &|| false,
        );
        assert_eq!(answer, Err(ReviewUnavailable::NotRunning));
    }

    #[test]
    fn an_app_that_does_not_answer_leaves_no_ask_behind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _app = acquire(dir.path()).expect("the test plays the running app");
        let answer = ask_context(
            dir.path(),
            "Claude Code",
            Duration::from_millis(100),
            Duration::from_millis(5),
        );
        assert_eq!(answer, Err(HandoffError::Unanswered));
        assert!(take_requests(dir.path()).is_empty());
    }

    fn order() -> RewriteOrder {
        RewriteOrder {
            instruction: "shorten".to_string(),
            text: "a long line\n".to_string(),
        }
    }

    fn rewritten() -> RewriteAnswer {
        RewriteAnswer::Rewritten {
            text: "a line\n".to_string(),
        }
    }

    /// Limits no test here is meant to reach.
    fn patient() -> RewriteTimings {
        RewriteTimings {
            taken: Duration::from_secs(30),
            started: Duration::from_secs(30),
            notice_after: Duration::from_secs(30),
            poll: Duration::from_millis(5),
        }
    }

    fn ask(jotra_dir: &Path, timings: RewriteTimings) -> Result<RewriteAnswer, RewriteUnavailable> {
        ask_rewrite(jotra_dir, &order(), timings, || {
            panic!("nobody is told to wait")
        })
    }

    /// Plays the app from the request on: holds its file for the text, as the
    /// app does, and hands the token to `work`, which the file outlives.
    fn rewriting_app(jotra_dir: PathBuf, work: impl FnOnce(&Path, &str) + Send + 'static) {
        app(jotra_dir, move |jotra_dir, request| {
            assert!(!request.shows_the_window());
            let token = request.rewrite.expect("a rewrite ask").token;
            assert!(rewrite_order::is_command_there(jotra_dir, &token));
            let _working = rewrite_order::hold_app(jotra_dir, &token).expect("held");
            work(jotra_dir, &token);
        });
    }

    fn rewrite_files_left(jotra_dir: &Path) -> usize {
        left_in(rewrite_order::orders_dir(jotra_dir))
            + left_in(rewrite_order::answers_dir(jotra_dir))
    }

    #[test]
    fn with_no_app_running_nothing_is_rewritten_and_no_text_is_left() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            ask(dir.path(), patient()),
            Err(RewriteUnavailable::NotRunning)
        );
        assert!(take_requests(dir.path()).is_empty());
        assert_eq!(rewrite_files_left(dir.path()), 0);
    }

    #[test]
    fn a_running_app_is_handed_the_text_and_its_answer_is_returned() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _app = acquire(dir.path()).expect("the test plays the running app");
        rewriting_app(dir.path().to_path_buf(), |jotra_dir, token| {
            assert_eq!(rewrite_order::take_order(jotra_dir, token), Some(order()));
            rewrite_order::write_answer(jotra_dir, token, &rewritten()).expect("answer");
        });
        assert_eq!(ask(dir.path(), patient()), Ok(rewritten()));
        assert!(take_requests(dir.path()).is_empty());
        assert_eq!(rewrite_files_left(dir.path()), 0);
    }

    /// What comes of an app that works for twice as long as it has to take a
    /// text, after doing `first` with the one it was handed.
    fn answer_after_every_limit(
        first: impl FnOnce(&Path, &str) + Send + 'static,
    ) -> Result<RewriteAnswer, RewriteUnavailable> {
        let limits = RewriteTimings {
            taken: Duration::from_secs(1),
            started: Duration::from_secs(1),
            ..patient()
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let _app = acquire(dir.path()).expect("the test plays the running app");
        rewriting_app(dir.path().to_path_buf(), move |jotra_dir, token| {
            first(jotra_dir, token);
            std::thread::sleep(limits.taken * 2);
            rewrite_order::write_answer(jotra_dir, token, &rewritten()).expect("answer");
        });
        let answer = ask(dir.path(), limits);
        assert_eq!(rewrite_files_left(dir.path()), 0);
        answer
    }

    #[test]
    fn an_app_at_work_is_waited_for_past_every_limit() {
        let answer = answer_after_every_limit(|jotra_dir, token| {
            rewrite_order::take_order(jotra_dir, token).expect("order");
        });
        assert_eq!(answer, Ok(rewritten()));
    }

    #[test]
    fn a_text_the_app_could_not_remove_is_not_one_it_did_not_take() {
        assert_eq!(answer_after_every_limit(|_, _| {}), Ok(rewritten()));
    }

    #[test]
    fn an_app_that_lets_go_of_the_text_with_no_answer_ends_the_wait() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _app = acquire(dir.path()).expect("the test plays the running app");
        rewriting_app(dir.path().to_path_buf(), |jotra_dir, token| {
            rewrite_order::take_order(jotra_dir, token).expect("order");
        });
        let asked = Instant::now();
        assert_eq!(
            ask(dir.path(), patient()),
            Err(RewriteUnavailable::NoAnswer)
        );
        assert!(asked.elapsed() < patient().taken);
        assert_eq!(rewrite_files_left(dir.path()), 0);
    }

    #[test]
    fn an_app_that_ends_before_it_takes_the_text_ends_the_wait() {
        let dir = tempfile::tempdir().expect("tempdir");
        let held = acquire(dir.path()).expect("the test plays the running app");
        let ender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(held);
        });
        assert_eq!(
            ask(dir.path(), patient()),
            Err(RewriteUnavailable::NotRunning)
        );
        ender.join().expect("ender");
        assert!(take_requests(dir.path()).is_empty());
        assert_eq!(rewrite_files_left(dir.path()), 0);
    }

    #[test]
    fn a_text_the_app_does_not_take_is_withdrawn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _app = acquire(dir.path()).expect("the test plays the running app");
        let impatient = RewriteTimings {
            taken: Duration::from_millis(50),
            ..patient()
        };
        assert_eq!(
            ask(dir.path(), impatient),
            Err(RewriteUnavailable::NotTaken)
        );
        assert!(take_requests(dir.path()).is_empty());
        assert_eq!(rewrite_files_left(dir.path()), 0);
    }

    #[test]
    fn an_older_app_that_drops_the_ask_ends_the_wait_well_before_the_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _app = acquire(dir.path()).expect("the test plays the running app");
        // It takes the request, comes forward, and leaves the text.
        app(dir.path().to_path_buf(), |_, _| {});
        let asked = Instant::now();
        let why = ask_rewrite(dir.path(), &order(), RewriteTimings::default(), || {})
            .expect_err("nobody rewrote it");
        assert_eq!(why, RewriteUnavailable::NotTaken);
        assert!(why.to_string().contains("restart"), "{why}");
        assert!(
            asked.elapsed() < RewriteTimings::default().taken / 2,
            "{:?}",
            asked.elapsed()
        );
        assert_eq!(rewrite_files_left(dir.path()), 0);
    }

    #[test]
    fn a_wait_ends_only_when_no_answer_can_come() {
        use RewriteUnavailable::{NoAnswer, NotRunning, NotTaken};
        let timings = RewriteTimings::default();
        let seconds = Duration::from_secs;
        let look = |is_worked_on, is_text_waiting| Look {
            is_text_waiting,
            is_worked_on,
            is_app_running: true,
            waited: Duration::ZERO,
            since_request_taken: None,
        };
        let at_work = Look {
            waited: seconds(60 * 60),
            since_request_taken: Some(seconds(60 * 60)),
            ..look(true, false)
        };
        let handed_over = look(false, true);
        let done_with = look(false, false);
        for (case, look, expected) in [
            ("at work for an hour", at_work, None),
            (
                "at work on a text it could not remove",
                Look {
                    is_text_waiting: true,
                    ..at_work
                },
                None,
            ),
            ("just handed over", handed_over, None),
            (
                "the request taken a moment ago",
                Look {
                    waited: seconds(9),
                    since_request_taken: Some(seconds(1)),
                    ..handed_over
                },
                None,
            ),
            (
                "the request taken and the text left",
                Look {
                    waited: seconds(2),
                    since_request_taken: Some(seconds(2)),
                    ..handed_over
                },
                Some(NotTaken),
            ),
            (
                "the request never taken",
                Look {
                    waited: seconds(10),
                    ..handed_over
                },
                Some(NotTaken),
            ),
            (
                "the app gone before it took the text",
                Look {
                    is_app_running: false,
                    ..handed_over
                },
                Some(NotRunning),
            ),
            ("taken and let go of", done_with, Some(NoAnswer)),
            (
                "taken, and the app gone",
                Look {
                    is_app_running: false,
                    ..done_with
                },
                Some(NoAnswer),
            ),
        ] {
            assert_eq!(why_no_answer_can_come(look, timings), expected, "{case}");
        }
    }

    #[test]
    fn the_person_is_told_once_that_the_answer_is_still_awaited() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _app = acquire(dir.path()).expect("the test plays the running app");
        let (tell, told) = std::sync::mpsc::channel();
        rewriting_app(dir.path().to_path_buf(), move |jotra_dir, token| {
            rewrite_order::take_order(jotra_dir, token).expect("order");
            told.recv().expect("the person is told");
            // Several looks later, so a second notice would have its chance.
            std::thread::sleep(Duration::from_millis(100));
            rewrite_order::write_answer(jotra_dir, token, &rewritten()).expect("answer");
        });
        let soon = RewriteTimings {
            notice_after: Duration::from_millis(50),
            ..patient()
        };
        let mut notices = 0;
        let answer = ask_rewrite(dir.path(), &order(), soon, || {
            notices += 1;
            tell.send(()).expect("the app waits for it");
        });
        assert_eq!(answer, Ok(rewritten()));
        assert_eq!(notices, 1);
    }

    /// Stands in for a program that keeps the answer from being read on
    /// Windows for a moment.
    #[cfg(unix)]
    #[test]
    fn an_answer_that_cannot_be_read_yet_is_waited_for() {
        use std::os::unix::fs::PermissionsExt;
        let set_mode = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("mode");
        };
        for is_let_go in [true, false] {
            let dir = tempfile::tempdir().expect("tempdir");
            let _app = acquire(dir.path()).expect("the test plays the running app");
            rewriting_app(dir.path().to_path_buf(), move |jotra_dir, token| {
                let folder = rewrite_order::answers_dir(jotra_dir);
                let (staged, answer) = (
                    folder.join("staged.json"),
                    folder.join(format!("{token}.json")),
                );
                rewrite_order::write_answer(jotra_dir, "staged", &rewritten()).expect("answer");
                set_mode(&staged, 0o000);
                std::fs::rename(&staged, &answer).expect("land");
                rewrite_order::take_order(jotra_dir, token).expect("order");
                if is_let_go {
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(200));
                        set_mode(&answer, 0o600);
                    });
                }
            });
            let (timings, expected) = if is_let_go {
                (patient(), Ok(rewritten()))
            } else {
                let brief = RewriteTimings {
                    taken: Duration::from_secs(1),
                    ..patient()
                };
                (brief, Err(RewriteUnavailable::NoAnswer))
            };
            assert_eq!(ask(dir.path(), timings), expected, "let go: {is_let_go}");
            assert_eq!(rewrite_files_left(dir.path()), 0);
        }
    }
}
