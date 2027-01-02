//! The shutdown handshake, driven through the flag rather than a real window.
//!
//! The end-to-end case — type, quit inside the debounce window, reopen the
//! note — is on the manual smoke list; what is worth pinning here is that the
//! wait ends on the confirmation, that it ends without one, and that a second
//! or late confirmation changes nothing.

use std::sync::Arc;
use std::time::{Duration, Instant};

use jotra_core::recovery::QUIT_FLUSH_TIMEOUT;
use jotra_tauri_lib::quit::{QuitDecision, QuitState};

#[test]
fn quit_waits_for_the_frontend_confirmation_before_snapshotting() {
    let quit = Arc::new(QuitState::new());
    let frontend = quit.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        frontend.confirm_flush();
    });

    let started = Instant::now();
    assert!(
        quit.wait_for_flush(QUIT_FLUSH_TIMEOUT),
        "the wait must report the confirmation it got"
    );
    let waited = started.elapsed();

    assert!(
        waited >= Duration::from_millis(80),
        "the shutdown path snapshotted before the frontend had flushed: {waited:?}"
    );
    assert!(
        waited < QUIT_FLUSH_TIMEOUT,
        "the wait ran on past the confirmation: {waited:?}"
    );
}

#[test]
fn quit_gives_up_on_a_webview_that_never_confirms() {
    let quit = QuitState::new();

    let started = Instant::now();
    assert!(
        !quit.wait_for_flush(QUIT_FLUSH_TIMEOUT),
        "an unanswered wait must report that it gave up"
    );
    let waited = started.elapsed();

    assert!(
        waited >= QUIT_FLUSH_TIMEOUT,
        "the wait ended before the timeout: {waited:?}"
    );
    assert!(
        waited < QUIT_FLUSH_TIMEOUT * 2,
        "the quit hung on an unresponsive webview: {waited:?}"
    );
}

#[test]
fn confirming_twice_or_after_the_wait_ended_changes_nothing() {
    let quit = QuitState::new();
    quit.confirm_flush();
    quit.confirm_flush();

    let started = Instant::now();
    assert!(quit.wait_for_flush(QUIT_FLUSH_TIMEOUT));
    assert!(
        started.elapsed() < QUIT_FLUSH_TIMEOUT,
        "a second confirmation made the wait sit through the timeout"
    );

    quit.confirm_flush();
    assert!(quit.wait_for_flush(QUIT_FLUSH_TIMEOUT));
}

// A quit request can arrive more than once: the user presses Cmd+Q again while
// the first one is still writing, and `AppHandle::exit` raises its own request
// on the way out. Only the first may start the work, only the last may exit.

#[test]
fn the_first_quit_request_starts_the_flush() {
    let quit = QuitState::new();
    assert_eq!(quit.begin(None), QuitDecision::StartFlush);
}

#[test]
fn a_second_quit_request_waits_for_the_one_already_running() {
    let quit = QuitState::new();
    quit.begin(None);
    assert_eq!(quit.begin(None), QuitDecision::Wait);
    assert_eq!(quit.begin(None), QuitDecision::Wait);
}

#[test]
fn a_quit_request_after_the_shutdown_work_proceeds() {
    let quit = QuitState::new();
    quit.begin(None);
    quit.finish();
    assert_eq!(quit.begin(None), QuitDecision::Proceed);
}

#[test]
fn the_requested_exit_code_survives_the_wait() {
    let quit = QuitState::new();
    quit.begin(Some(3));
    assert_eq!(quit.exit_code(), 3);
}

#[test]
fn a_request_without_a_code_exits_zero() {
    let quit = QuitState::new();
    quit.begin(None);
    assert_eq!(quit.exit_code(), 0);
}

#[test]
fn a_later_request_does_not_overwrite_the_code_the_first_one_carried() {
    let quit = QuitState::new();
    quit.begin(Some(7));
    quit.begin(Some(0));
    assert_eq!(quit.exit_code(), 7);
}

#[test]
fn the_final_shutdown_is_claimed_once() {
    let quit = QuitState::new();
    assert!(quit.claim_final_shutdown());
    assert!(!quit.claim_final_shutdown());
}

#[test]
fn a_termination_after_a_completed_shutdown_claims_nothing() {
    let quit = QuitState::new();
    quit.begin(None);
    quit.finish();
    assert!(!quit.claim_final_shutdown());
}

// Text that neither its file nor the journal took goes with the process, so the
// window asks first. The quit waits for the answer, however long it takes.

/// Waits for the frontend on another thread, and hands over what came of it.
fn waiting(quit: &Arc<QuitState>, limit: Duration) -> std::sync::mpsc::Receiver<bool> {
    let (tell, told) = std::sync::mpsc::channel();
    let quit = quit.clone();
    std::thread::spawn(move || {
        let _ = tell.send(quit.wait_for_flush(limit));
    });
    told
}

const SHORT: Duration = Duration::from_millis(60);
const LONG_ENOUGH: Duration = Duration::from_secs(5);

#[test]
fn a_held_quit_waits_past_its_limit_for_the_answer() {
    let quit = Arc::new(QuitState::new());
    quit.begin(Some(3));
    let told = waiting(&quit, SHORT);
    assert!(quit.hold());
    assert!(quit.hold(), "a second question is the same hold");
    assert!(
        told.recv_timeout(SHORT * 5).is_err(),
        "the quit went on under the question"
    );
    assert_eq!(quit.begin(None), QuitDecision::Wait);

    quit.confirm_flush();
    assert_eq!(told.recv_timeout(LONG_ENOUGH), Ok(true));
    assert!(!quit.is_called_off());
    quit.finish();
    assert_eq!(quit.begin(None), QuitDecision::Proceed);
    assert_eq!(quit.exit_code(), 3);
}

#[test]
fn a_quit_that_is_called_off_leaves_the_next_one_to_start_afresh() {
    let quit = Arc::new(QuitState::new());
    quit.begin(Some(3));
    let told = waiting(&quit, SHORT);
    assert!(quit.hold());
    assert!(quit.call_off());
    assert_eq!(told.recv_timeout(LONG_ENOUGH), Ok(false));
    assert!(quit.is_called_off());

    quit.resume();
    assert!(!quit.has_begun());
    assert_eq!(quit.begin(None), QuitDecision::StartFlush);
    assert_eq!(quit.exit_code(), 0);
    let told = waiting(&quit, SHORT);
    assert_eq!(
        told.recv_timeout(LONG_ENOUGH),
        Ok(false),
        "nobody has answered this one"
    );
    assert!(!quit.is_called_off());
}

#[test]
fn a_late_answer_to_a_quit_that_was_called_off_does_not_answer_the_next_one() {
    let quit = QuitState::new();
    quit.begin(None);
    assert!(quit.hold());
    assert!(quit.call_off());
    quit.resume();
    quit.confirm_flush();

    quit.begin(None);
    assert!(!quit.wait_for_flush(SHORT));
}

#[test]
fn nothing_is_held_or_called_off_once_the_wait_is_over() {
    let quit = QuitState::new();
    assert!(!quit.hold(), "no quit is under way");
    quit.begin(None);
    assert!(!quit.call_off(), "nothing was asked");
    assert!(!quit.wait_for_flush(Duration::ZERO));
    assert!(!quit.hold());
    assert!(!quit.call_off());
    assert!(!quit.is_called_off());

    let terminated = QuitState::new();
    assert!(terminated.claim_final_shutdown());
    assert!(!terminated.hold());
}

#[test]
fn a_window_that_goes_away_with_its_question_lets_the_quit_go_on() {
    let quit = Arc::new(QuitState::new());
    quit.begin(None);
    let told = waiting(&quit, SHORT);
    assert!(quit.hold());
    quit.let_go();
    assert_eq!(told.recv_timeout(LONG_ENOUGH), Ok(false));
    assert!(!quit.is_called_off());
}

#[test]
fn an_exit_nothing_can_stop_is_not_held() {
    let quit = QuitState::new();
    quit.refuse_holds();
    quit.begin(None);
    assert!(!quit.hold());
}

#[test]
fn waiting_for_completion_outlasts_a_question_and_ends_with_a_called_off_quit() {
    let quit = Arc::new(QuitState::new());
    quit.begin(None);
    assert!(quit.hold());
    let (tell, told) = std::sync::mpsc::channel();
    let waiter = quit.clone();
    std::thread::spawn(move || {
        let _ = tell.send(waiter.wait_until_complete(SHORT));
    });
    assert!(
        told.recv_timeout(SHORT * 5).is_err(),
        "gave up while the person was being asked"
    );
    assert!(quit.call_off());
    assert_eq!(told.recv_timeout(LONG_ENOUGH), Ok(false));
}

// A restart or an update install that arrives while a quit is writing must not
// let the process go before that quit's snapshot is on disk: the Windows
// installer exits the moment its hook returns.

#[test]
fn waiting_for_completion_ends_when_the_shutdown_work_finishes() {
    let quit = Arc::new(QuitState::new());
    quit.begin(None);
    let worker = quit.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        worker.finish();
    });

    let started = Instant::now();
    assert!(quit.wait_until_complete(Duration::from_secs(5)));
    let waited = started.elapsed();

    assert!(
        waited >= Duration::from_millis(80),
        "returned while the work was running: {waited:?}"
    );
    assert!(
        waited < Duration::from_secs(5),
        "ran on past the finish: {waited:?}"
    );
}

#[test]
fn waiting_for_completion_gives_up_at_its_limit() {
    let quit = QuitState::new();
    quit.begin(None);

    let started = Instant::now();
    assert!(!quit.wait_until_complete(Duration::from_millis(100)));
    let waited = started.elapsed();

    assert!(waited >= Duration::from_millis(100));
    assert!(
        waited < Duration::from_secs(2),
        "hung past its limit: {waited:?}"
    );
}

#[test]
fn waiting_for_completion_returns_at_once_when_it_is_already_complete() {
    let quit = QuitState::new();
    quit.begin(None);
    quit.finish();

    let started = Instant::now();
    assert!(quit.wait_until_complete(Duration::from_secs(5)));
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[test]
fn a_quit_or_a_final_shutdown_marks_the_process_as_leaving() {
    let idle = QuitState::new();
    assert!(!idle.has_begun());

    let quitting = QuitState::new();
    quitting.begin(None);
    assert!(quitting.has_begun());
    quitting.finish();
    assert!(quitting.has_begun());

    let terminated = QuitState::new();
    assert!(terminated.claim_final_shutdown());
    assert!(terminated.has_begun());
}
