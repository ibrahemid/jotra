//! What the app does with a program's held write (ADR-053): it shows only a
//! write the settings hold for the person, answers only from the main window
//! while the write still waits, turns an Apply into a discard for a program
//! that may no longer write, and closes the question of one that gave up.

#[path = "support/app_state.rs"]
mod app_state;

use app_state::AppStateBuilder;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use jotra_core::config::mcp::ClientApproval;
use jotra_core::instance::ReviewAsk;
use jotra_core::write_review::{ProposedChange, ReviewAnswer, WriteProposal, REVIEW_WAIT};
use jotra_storage::write_review::{answers_dir, take_answer, withdraw, write_proposal};
use jotra_tauri_lib::state::AppState;
use jotra_tauri_lib::write_review::{
    answer_inner, route_review, withdraw_review, ReviewAnswerError, ReviewAsks, ReviewRoute,
};
use tauri::test::{mock_builder, mock_context, noop_assets};
use tauri::{Listener, Manager};
use tempfile::TempDir;

fn make_state(dir: &TempDir) -> AppState {
    AppStateBuilder::new(dir.path()).build()
}

fn set(state: &AppState, program: &str, write: bool, review: bool) {
    let mut config = state.config.lock().expect("config");
    config.mcp.enabled = true;
    config.mcp.approved_clients = vec![ClientApproval {
        name: program.to_string(),
        first_seen: chrono::Utc::now(),
        read: true,
        write,
        context: false,
        review,
    }];
}

fn ask(token: &str, program: &str) -> ReviewAsk {
    ReviewAsk {
        token: token.to_string(),
        program: program.to_string(),
        ..ReviewAsk::default()
    }
}

/// A write of Claude Code held under `token`: its server waits, and the main
/// window owes it an answer.
fn hold(state: &AppState, asks: &ReviewAsks, token: &str) {
    let proposal = WriteProposal {
        program: "Claude Code".to_string(),
        path: "/notes/Plan.md".to_string(),
        change: ProposedChange::Edit {
            before: "one\n".to_string(),
            after: "one\ntwo\n".to_string(),
        },
    };
    write_proposal(&state.jotra_dir, token, &proposal).expect("proposal");
    asks.hold(token, "Claude Code", REVIEW_WAIT, Instant::now());
}

#[test]
fn a_held_write_is_shown_only_for_a_program_set_to_ask_first() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    state.frontend_ready.store(true, Ordering::SeqCst);

    assert_eq!(
        route_review(&state, &ask("r-1", "Claude Code")),
        ReviewRoute::NotHeld
    );

    set(&state, "Claude Code", true, false);
    assert_eq!(
        route_review(&state, &ask("r-1", "Claude Code")),
        ReviewRoute::NotHeld
    );

    set(&state, "Claude Code", false, true);
    assert_eq!(
        route_review(&state, &ask("r-1", "Claude Code")),
        ReviewRoute::NotHeld,
        "a program that cannot write has nothing to hold"
    );

    set(&state, "Claude Code", true, true);
    assert_eq!(
        route_review(&state, &ask("r-1", "Claude Code")),
        ReviewRoute::Show
    );
    assert_eq!(
        route_review(&state, &ask("r-1", "Codex")),
        ReviewRoute::NotHeld
    );
    assert_eq!(
        route_review(&state, &ask("../config", "Claude Code")),
        ReviewRoute::NotHeld
    );

    state.frontend_ready.store(false, Ordering::SeqCst);
    assert_eq!(
        route_review(&state, &ask("r-1", "Claude Code")),
        ReviewRoute::NotReady
    );

    state.frontend_ready.store(true, Ordering::SeqCst);
    state.config.lock().unwrap().mcp.enabled = false;
    assert_eq!(
        route_review(&state, &ask("r-1", "Claude Code")),
        ReviewRoute::NotHeld
    );
}

#[test]
fn only_the_main_window_answers_and_only_a_write_still_waiting() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    set(&state, "Claude Code", true, true);
    let asks = ReviewAsks::default();
    hold(&state, &asks, "r-2");

    assert_eq!(
        answer_inner(&state, &asks, "capture", "r-2", true),
        Err(ReviewAnswerError::NotMainWindow)
    );
    assert_eq!(
        answer_inner(&state, &asks, "main", "r-9", true),
        Err(ReviewAnswerError::NotAsked)
    );
    assert_eq!(take_answer(&state.jotra_dir, "r-2"), None);

    answer_inner(&state, &asks, "main", "r-2", true).expect("applied");
    assert_eq!(
        take_answer(&state.jotra_dir, "r-2"),
        Some(ReviewAnswer::Apply)
    );
    assert_eq!(
        answer_inner(&state, &asks, "main", "r-2", true),
        Err(ReviewAnswerError::NotAsked),
        "answered once"
    );

    hold(&state, &asks, "r-3");
    answer_inner(&state, &asks, "main", "r-3", false).expect("discarded");
    assert_eq!(
        take_answer(&state.jotra_dir, "r-3"),
        Some(ReviewAnswer::Discard)
    );
}

#[test]
fn an_apply_for_a_program_that_may_no_longer_write_is_a_discard() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    set(&state, "Claude Code", true, true);
    let asks = ReviewAsks::default();
    hold(&state, &asks, "r-4");

    set(&state, "Claude Code", false, true);
    answer_inner(&state, &asks, "main", "r-4", true).expect("answered");
    assert_eq!(
        take_answer(&state.jotra_dir, "r-4"),
        Some(ReviewAnswer::Discard)
    );
}

#[test]
fn an_answer_whose_program_gave_up_is_refused_and_written_nowhere() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    set(&state, "Claude Code", true, true);
    let asks = ReviewAsks::default();
    hold(&state, &asks, "r-5");

    withdraw(&state.jotra_dir, "r-5");

    assert_eq!(
        answer_inner(&state, &asks, "main", "r-5", true),
        Err(ReviewAnswerError::NotAsked)
    );
    assert!(!answers_dir(&state.jotra_dir).join("r-5.json").exists());
}

#[test]
fn a_write_taken_back_is_owed_no_answer_and_the_window_closes_its_question() {
    let dir = TempDir::new().unwrap();
    let app = mock_builder()
        .manage(make_state(&dir))
        .manage(ReviewAsks::default())
        .build(mock_context(noop_assets()))
        .expect("mock app");
    let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .expect("main window");
    let (tell, told) = mpsc::channel();
    window.listen("jotra://review-withdrawn", move |event| {
        let _ = tell.send(event.payload().to_string());
    });
    let asks = app.state::<ReviewAsks>();
    hold(&app.state::<AppState>(), &asks, "r-6");

    let taken_back = ReviewAsk {
        withdrawn: true,
        ..ask("r-6", "Claude Code")
    };
    withdraw_review(app.handle(), &taken_back);

    let event = told
        .recv_timeout(Duration::from_secs(5))
        .expect("the window is told");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&event).expect("json"),
        serde_json::json!({ "kind": "review:withdrawn", "payload": { "token": "r-6" } })
    );
    assert_eq!(asks.take("r-6", Instant::now()), None);
}
