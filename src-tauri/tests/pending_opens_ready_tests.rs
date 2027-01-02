//! Files opened from the OS while the frontend reports ready are opened, not
//! parked after the drain (TS-21): the ready flag is flipped and read under
//! the `pending_opens` lock.

#[path = "support/app_state.rs"]
mod app_state;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use app_state::AppStateBuilder;
use jotra_core::instance::OpenRequest;
use jotra_tauri_lib::instance::route_forwarded;
use jotra_tauri_lib::startup::{mark_ready_and_drain, park_or_pass_opens};

#[test]
fn files_opened_before_ready_wait_for_the_drain() {
    let pending = Mutex::new(Vec::new());
    let ready = AtomicBool::new(false);

    assert_eq!(
        park_or_pass_opens(&pending, &ready, vec!["a.md".into()]),
        None
    );
    assert_eq!(
        park_or_pass_opens(&pending, &ready, vec!["b.md".into()]),
        None
    );

    assert_eq!(mark_ready_and_drain(&pending, &ready), vec!["a.md", "b.md"]);
    assert!(pending.lock().unwrap().is_empty());
}

#[test]
fn files_opened_after_ready_go_straight_through() {
    let pending = Mutex::new(Vec::new());
    let ready = AtomicBool::new(false);
    assert!(mark_ready_and_drain(&pending, &ready).is_empty());

    assert_eq!(
        park_or_pass_opens(&pending, &ready, vec!["c.md".into()]),
        Some(vec!["c.md".to_string()])
    );
    assert!(pending.lock().unwrap().is_empty());
}

/// A request for one file, at line 3, as a `jotra` command leaves it.
fn forwarded(file: &std::path::Path) -> OpenRequest {
    let file = file.to_str().expect("a name in UTF-8").to_string();
    OpenRequest {
        lines: BTreeMap::from([(file.clone(), 3)]),
        paths: vec![file],
        ..OpenRequest::default()
    }
}

#[test]
fn a_file_forwarded_as_the_frontend_reports_ready_is_sent_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("plan.md");
    std::fs::write(&file, "plan").unwrap();
    let state = AppStateBuilder::new(&dir.path().join("data")).build();

    let sent = thread::scope(|scope| {
        // The drain holds the files while it flips the flag.
        let drain = state.pending_opens.lock().unwrap();
        let forward = scope.spawn(|| route_forwarded(&state, &forwarded(&file)));
        thread::sleep(Duration::from_millis(300));
        state.frontend_ready.store(true, Ordering::SeqCst);
        drop(drain);
        forward.join().unwrap()
    });

    assert!(sent.is_some(), "parked where nothing looks any more");
    assert!(state.pending_opens.lock().unwrap().is_empty());
    assert!(state.pending_lines.lock().unwrap().is_empty());
}

#[test]
fn a_parked_file_is_never_taken_without_its_line() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("plan.md");
    std::fs::write(&file, "plan").unwrap();
    let state = AppStateBuilder::new(&dir.path().join("data")).build();

    let has_file_alone = thread::scope(|scope| {
        let lines = state.pending_lines.lock().unwrap();
        scope.spawn(|| route_forwarded(&state, &forwarded(&file)));
        let limit = Instant::now() + Duration::from_secs(10);
        let has_file_alone = loop {
            match state.pending_opens.try_lock() {
                Ok(parked) if !parked.is_empty() => break true,
                // Held by the one who waits for the lines.
                Err(_) => break false,
                Ok(_) => assert!(Instant::now() < limit, "the file was never forwarded"),
            }
            thread::sleep(Duration::from_millis(1));
        };
        drop(lines);
        has_file_alone
    });

    assert!(!has_file_alone);
    assert_eq!(state.pending_opens.lock().unwrap().len(), 1);
    assert_eq!(state.pending_lines.lock().unwrap().len(), 1);
}

#[test]
fn an_open_racing_the_ready_signal_is_never_left_parked() {
    for round in 0..2000 {
        let pending = Arc::new(Mutex::new(Vec::new()));
        let ready = Arc::new(AtomicBool::new(false));
        let start = Arc::new(Barrier::new(2));

        let opener = {
            let (pending, ready, start) = (pending.clone(), ready.clone(), start.clone());
            thread::spawn(move || {
                start.wait();
                park_or_pass_opens(&pending, &ready, vec![format!("{round}.md")])
            })
        };
        let drainer = {
            let (pending, ready, start) = (pending.clone(), ready.clone(), start.clone());
            thread::spawn(move || {
                start.wait();
                mark_ready_and_drain(&pending, &ready)
            })
        };

        let passed = opener.join().unwrap().unwrap_or_default();
        let drained = drainer.join().unwrap();
        assert_eq!(
            passed.len() + drained.len(),
            1,
            "round {round} lost the file"
        );
        assert!(
            pending.lock().unwrap().is_empty(),
            "round {round} parked the file"
        );
    }
}
