//! The pane layout IPC (ADR-056): a data folder's layout comes back at its next
//! launch, another data folder has none of it, and a layout that is not one is
//! refused.

use std::path::Path;
use std::sync::Mutex as StdMutex;

use jotra_storage::pane_layout::StoredPanes;
use jotra_tauri_lib::commands::pane_layout::{get_pane_layout_inner, set_pane_layout_inner};
use jotra_tauri_lib::state::AppState;
use serde_json::{json, Value};
use tempfile::TempDir;

static ENV_LOCK: StdMutex<()> = StdMutex::new(());

/// A launch on the data folder `dir`.
fn launch(dir: &Path) -> AppState {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("JOTRA_DATA_DIR", dir.join("data"));
    std::env::set_var("JOTRA_NOTES_DIR", dir.join("notes"));
    let state = AppState::initialize().expect("app state");
    std::env::remove_var("JOTRA_DATA_DIR");
    std::env::remove_var("JOTRA_NOTES_DIR");
    state
}

/// The argument as the window sends it (`toStored` in `src/lib/pane-layout.ts`).
fn split() -> Value {
    json!({
        "v": 1,
        "ratio": 0.25,
        "focused": "right",
        "right": ["c"],
        "both": ["b"],
        "active": { "left": "a", "right": "c" },
    })
}

fn read(sent: Value) -> StoredPanes {
    serde_json::from_value(sent).expect("a layout")
}

fn answered(state: &AppState) -> Value {
    serde_json::to_value(get_pane_layout_inner(state).expect("read")).expect("an answer")
}

#[test]
fn a_layout_comes_back_at_the_next_launch_of_its_own_data_folder() {
    let (daily, other) = (
        TempDir::new().expect("daily"),
        TempDir::new().expect("other"),
    );
    let state = launch(daily.path());
    assert_eq!(answered(&state), Value::Null);
    set_pane_layout_inner(&state, &read(split())).expect("kept");
    drop(state);

    let elsewhere = launch(other.path());
    assert_eq!(answered(&elsewhere), Value::Null);
    let one_pane = json!({
        "v": 1,
        "ratio": 0.5,
        "focused": "left",
        "right": [],
        "both": [],
        "active": { "left": "z", "right": null },
    });
    set_pane_layout_inner(&elsewhere, &read(one_pane.clone())).expect("kept");
    assert_eq!(answered(&elsewhere), one_pane);

    assert_eq!(answered(&launch(daily.path())), split());
}

#[test]
fn a_layout_that_is_not_one_is_refused_and_the_kept_one_stays() {
    let dir = TempDir::new().expect("data");
    let state = launch(dir.path());
    set_pane_layout_inner(&state, &read(split())).expect("kept");

    for ratio in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
        let mut wide = read(split());
        wide.ratio = ratio;
        assert!(set_pane_layout_inner(&state, &wide).is_err(), "{ratio}");
    }
    for bad in [String::new(), "x".repeat(257)] {
        for place in ["/right/0", "/both/0", "/active/left", "/active/right"] {
            let mut sent = split();
            *sent.pointer_mut(place).expect("a tab id") = json!(bad);
            let refused = set_pane_layout_inner(&state, &read(sent));
            assert!(refused.is_err(), "{} bytes at {place}", bad.len());
        }
    }
    assert_eq!(answered(&state), split());

    let mut longest = split();
    longest["right"][0] = json!("x".repeat(256));
    set_pane_layout_inner(&state, &read(longest)).expect("256 bytes is accepted");
}
