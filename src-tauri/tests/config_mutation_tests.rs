//! Two changes to the config made at the same time both land, in the running
//! copy and in config.toml (TS-29), and a change whose write fails leaves the
//! running copy as it was. The record of a local provider's saved key follows
//! the key store.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex as StdMutex};
use std::time::Duration;

use jotra_core::config::JotraConfig;
use jotra_core::events::bus::JotraEvent;
use jotra_tauri_lib::commands::activity::{
    deny_client_inner, record_approvals, return_to_waiting_inner, set_client_permission_inner,
};
use jotra_tauri_lib::commands::ai::{
    clear_api_key_inner, consent_host_inner, key_inner, record_local_key, seed_model_inner,
    set_api_key_inner, set_provider_inner, AiState, KeyStore, MemoryKeyStore,
};
use jotra_tauri_lib::commands::buffer::{save_failure_message, ERR_DISK_FULL};
use jotra_tauri_lib::commands::config::{record_notes_root, update_config_inner};
use jotra_tauri_lib::commands::first_run::dismiss_first_run_hint_inner;
use jotra_tauri_lib::commands::inbox::{clear_inbox_inner, set_inbox_path_from_path};
use jotra_tauri_lib::commands::spelling::add_ignored_word_to_state;
use jotra_tauri_lib::commands::workspace::{
    clear_workspace_root_inner, set_workspace_root_from_path,
};
use jotra_tauri_lib::state::AppState;
use tempfile::TempDir;

static ENV_LOCK: StdMutex<()> = StdMutex::new(());

fn launch(data_dir: &std::path::Path, notes_dir: &std::path::Path) -> AppState {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("JOTRA_DATA_DIR", data_dir);
    std::env::set_var("JOTRA_NOTES_DIR", notes_dir);
    let state = AppState::initialize().expect("app state");
    std::env::remove_var("JOTRA_DATA_DIR");
    std::env::remove_var("JOTRA_NOTES_DIR");
    // Until the first launch is answered a change stays out of config.toml.
    state.first_run_finished.store(true, Ordering::SeqCst);
    state
}

const ROUNDS: usize = 40;

#[test]
fn two_concurrent_mutations_both_land() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let state = Arc::new(launch(data.path(), notes.path()));

    for round in 0..ROUNDS {
        let barrier = Arc::new(Barrier::new(2));
        let first = {
            let (state, barrier) = (Arc::clone(&state), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                if round == 0 {
                    dismiss_first_run_hint_inner(&state).expect("dismiss");
                } else {
                    add_ignored_word_to_state(&state, format!("alpha{round}")).expect("add");
                }
            })
        };
        let second = {
            let (state, barrier) = (Arc::clone(&state), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                add_ignored_word_to_state(&state, format!("beta{round}")).expect("add");
            })
        };
        first.join().expect("first thread");
        second.join().expect("second thread");
    }

    let path = data.path().join("config.toml");
    let on_disk = JotraConfig::parse(&std::fs::read_to_string(path).expect("config written"))
        .expect("config parses");
    let in_memory = state.config.lock().expect("config lock").clone();
    for config in [&in_memory, &on_disk] {
        assert!(config.first_run.hint_dismissed);
        for round in 0..ROUNDS {
            let beta = format!("beta{round}");
            assert!(config.spelling.ignored_words.contains(&beta), "{beta} lost");
            if round > 0 {
                let alpha = format!("alpha{round}");
                assert!(
                    config.spelling.ignored_words.contains(&alpha),
                    "{alpha} lost"
                );
            }
        }
    }
}

fn live(state: &AppState) -> JotraConfig {
    state.config.lock().expect("config lock").clone()
}

/// Writes `text` over config.toml as another program does, with nothing telling
/// Jotra.
fn edit_by_hand(data_dir: &std::path::Path, text: &str) {
    std::fs::write(data_dir.join("config.toml"), text).expect("edit config");
}

fn on_disk(data_dir: &std::path::Path) -> JotraConfig {
    let text = std::fs::read_to_string(data_dir.join("config.toml")).expect("config written");
    JotraConfig::parse(&text).expect("config parses")
}

const HAND_EDIT: &str = "[editor]\nfont_size = 20\n\n[sidebar]\nwidth = 300\n";

fn assert_holds_the_hand_edit(config: &JotraConfig) {
    assert_eq!(config.editor.font_size, 20);
    assert_eq!(config.sidebar.width, 300);
}

#[test]
fn a_change_lands_on_a_hand_edit_not_read_yet() {
    for at_launch in [None, Some("[editor]\nfont_size = 14\n")] {
        let data = TempDir::new().expect("data dir");
        let notes = TempDir::new().expect("notes dir");
        if let Some(text) = at_launch {
            edit_by_hand(data.path(), text);
        }
        let state = launch(data.path(), notes.path());
        edit_by_hand(data.path(), HAND_EDIT);

        consent_host_inner(&state, "api.deepseek.com").expect("consent");

        for config in [live(&state), on_disk(data.path())] {
            assert_holds_the_hand_edit(&config);
            assert_eq!(config.ai.consented_hosts, ["api.deepseek.com"]);
        }
    }
}

#[test]
fn a_hand_edit_that_lands_under_a_write_is_kept() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let state = launch(data.path(), notes.path());
    deny(&state, "Cursor");

    // The file changes once Jotra has looked at it and before it writes.
    record_approvals(&state, |mcp| {
        edit_by_hand(data.path(), HAND_EDIT);
        deny_client_inner(mcp, "Zed").map_err(|e| e.to_string())
    })
    .expect("deny");

    for config in [live(&state), on_disk(data.path())] {
        assert_holds_the_hand_edit(&config);
        assert!(config.mcp.approval_for("Zed").is_some());
    }
}

#[test]
fn a_denial_is_turned_down_when_a_hand_edit_breaks_the_file_under_it() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let state = launch(data.path(), notes.path());
    deny(&state, "Cursor");
    let before = live(&state);

    let broken = "[editor]\nfont_size = \"20\"\n";
    let error = record_approvals(&state, |mcp| {
        edit_by_hand(data.path(), broken);
        deny_client_inner(mcp, "Zed").map_err(|e| e.to_string())
    })
    .expect_err("the file takes no change");

    assert!(error.contains("config.toml"), "{error}");
    assert_eq!(live(&state), before);
    let text = std::fs::read_to_string(data.path().join("config.toml")).expect("read");
    assert_eq!(text, broken);
}

#[test]
fn a_write_that_read_a_hand_edit_in_says_so_once_the_config_is_free() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let state = Arc::new(launch(data.path(), notes.path()));
    let heard = Arc::new(StdMutex::new(Vec::new()));
    let (running, log) = (Arc::downgrade(&state), Arc::clone(&heard));
    state.event_bus.subscribe(move |event| {
        if let JotraEvent::ConfigChanged { .. } = event {
            let state = running.upgrade().expect("the state");
            let is_free = state.config.try_lock().is_ok();
            log.lock().expect("log").push(is_free);
        }
    });

    add_ignored_word_to_state(&state, "alpha".to_string()).expect("add");
    assert!(heard.lock().expect("log").is_empty(), "Jotra's own write");

    edit_by_hand(data.path(), HAND_EDIT);
    add_ignored_word_to_state(&state, "beta".to_string()).expect("add");
    assert_eq!(*heard.lock().expect("log"), [true]);
}

#[test]
fn a_settings_write_made_from_an_older_copy_undoes_no_hand_edit() {
    for is_read in [true, false] {
        let data = TempDir::new().expect("data dir");
        let notes = TempDir::new().expect("notes dir");
        let state = launch(data.path(), notes.path());
        let held_by_the_window = live(&state);
        edit_by_hand(data.path(), HAND_EDIT);
        if is_read {
            assert!(state.reload_config_from_disk());
        }

        let mut changed = held_by_the_window.clone();
        changed.window.width = 900;
        update_config_inner(&state, &changed, &held_by_the_window).expect("settings write");

        for config in [live(&state), on_disk(data.path())] {
            assert_holds_the_hand_edit(&config);
            assert_eq!(config.window.width, 900);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Step {
    /// A hand edit leaves a value Jotra cannot read, and another mends it.
    Break,
    Mend,
    SettingsWrite,
    Command,
    Reload,
}

fn orders(steps: &[Step]) -> Vec<Vec<Step>> {
    if steps.is_empty() {
        return vec![Vec::new()];
    }
    let mut all = Vec::new();
    for first in 0..steps.len() {
        let mut rest = steps.to_vec();
        let step = rest.remove(first);
        all.extend(orders(&rest).into_iter().map(|mut order| {
            order.insert(0, step);
            order
        }));
    }
    all
}

#[test]
fn a_hand_edit_a_settings_write_and_a_command_all_land_in_any_order() {
    use Step::{Break, Command, Mend, Reload, SettingsWrite};
    let change_in_file = |folder: &std::path::Path, from: &str, to: &str| {
        let text = std::fs::read_to_string(folder.join("config.toml")).expect("read");
        assert!(text.contains(from), "{from} is gone: {text}");
        edit_by_hand(folder, &text.replace(from, to));
    };
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let start = "[editor]\nfont_size = 16\n\n[sidebar]\nwidth = 300\n";
    edit_by_hand(data.path(), start);
    let state = launch(data.path(), notes.path());
    let held_by_the_window = live(&state);

    for order in orders(&[Break, Mend, SettingsWrite, Command, Reload]) {
        let at = |step| order.iter().position(|other| *other == step);
        if at(Mend) < at(Break) {
            continue;
        }
        edit_by_hand(data.path(), start);
        assert!(state.reload_config_from_disk(), "{order:?}");
        assert_eq!(live(&state), held_by_the_window, "{order:?}");

        for step in &order {
            match step {
                Break => change_in_file(data.path(), "font_size = 16", "font_size = \"20\""),
                Mend => change_in_file(data.path(), "font_size = \"20\"", "font_size = 20"),
                SettingsWrite => {
                    let mut changed = held_by_the_window.clone();
                    changed.window.width = 900;
                    update_config_inner(&state, &changed, &held_by_the_window)
                        .expect("settings write");
                }
                Command => {
                    consent_host_inner(&state, "api.deepseek.com").expect("consent");
                }
                Reload => {
                    state.reload_config_from_disk();
                }
            }
        }

        assert!(state.reload_config_from_disk(), "{order:?}");
        for config in [live(&state), on_disk(data.path())] {
            assert_holds_the_hand_edit(&config);
            assert_eq!(config.window.width, 900, "{order:?}");
            assert_eq!(config.ai.consented_hosts, ["api.deepseek.com"], "{order:?}");
        }
    }
}

#[test]
fn a_recorded_notes_folder_lands_on_a_hand_edit_not_read_yet() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let state = launch(data.path(), notes.path());

    edit_by_hand(data.path(), HAND_EDIT);
    record_notes_root(&state, "/moved").expect("recorded");
    for config in [live(&state), on_disk(data.path())] {
        assert_holds_the_hand_edit(&config);
        assert_eq!(config.notes.root.as_deref(), Some("/moved"));
    }

    // One that holds a value to fix takes the folder and nothing else.
    let broken = "# mine\n[editor]\nfont_size = \"big\"\n";
    edit_by_hand(data.path(), broken);
    record_notes_root(&state, "/again").expect("recorded");
    let text = std::fs::read_to_string(data.path().join("config.toml")).expect("read");
    assert!(text.starts_with(broken), "{text}");
    let read = JotraConfig::parse_lenient(&text).config;
    assert_eq!(read.notes.root.as_deref(), Some("/again"));
    assert_holds_the_hand_edit(&live(&state));
    assert_eq!(live(&state).notes.root.as_deref(), Some("/again"));
}

/// A program that writes in place empties the file first. What it had emptied
/// is not an edit to put a change on.
#[test]
fn a_file_found_empty_takes_no_write_until_a_reload_has_read_it() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    edit_by_hand(data.path(), "[editor]\nfont_size = 14\n");
    let state = launch(data.path(), notes.path());

    edit_by_hand(data.path(), "");
    let error = consent_host_inner(&state, "api.deepseek.com").expect_err("half written");
    assert!(error.starts_with("ERR_"), "{error}");
    assert_eq!(live(&state).editor.font_size, 14);
    let text = std::fs::read_to_string(data.path().join("config.toml")).expect("read");
    assert!(text.is_empty(), "{text}");

    edit_by_hand(data.path(), HAND_EDIT);
    consent_host_inner(&state, "api.deepseek.com").expect("consent");
    assert_holds_the_hand_edit(&on_disk(data.path()));

    // Emptied for good, which is how every setting is put back.
    edit_by_hand(data.path(), "");
    assert!(state.reload_config_from_disk());
    consent_host_inner(&state, "api.deepseek.com").expect("consent");
    for config in [live(&state), on_disk(data.path())] {
        assert_eq!(config.editor.font_size, 16);
        assert_eq!(config.ai.consented_hosts, ["api.deepseek.com"]);
    }
}

/// Puts a folder where config.toml goes, so the next write to it fails.
fn block_config_writes(data_dir: &std::path::Path) {
    let path = data_dir.join("config.toml");
    let _ = std::fs::remove_file(&path);
    std::fs::create_dir_all(path.join("held")).expect("a folder where the config goes");
}

fn deny(state: &AppState, name: &str) {
    record_approvals(state, |mcp| {
        deny_client_inner(mcp, name).map_err(|e| e.to_string())
    })
    .expect("deny");
}

type ConfigChange<'a> = (
    &'static str,
    Box<dyn Fn(&AppState) -> Result<(), String> + 'a>,
);

#[test]
fn a_change_whose_write_fails_leaves_the_running_config_as_it_was() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let folder = TempDir::new().expect("a folder to open");
    let state = launch(data.path(), notes.path());
    set_provider_inner(&state, "deepseek", "").expect("provider");
    deny(&state, "Zed");
    block_config_writes(data.path());
    let before = live(&state);

    let changes: Vec<ConfigChange<'_>> = vec![
        (
            "workspace",
            Box::new(|s| set_workspace_root_from_path(s, folder.path()).map(|_| ())),
        ),
        (
            "inbox",
            Box::new(|s| set_inbox_path_from_path(s, folder.path()).map(|_| ())),
        ),
        (
            "consent",
            Box::new(|s| consent_host_inner(s, "api.deepseek.com").map(|_| ())),
        ),
        (
            "provider",
            Box::new(|s| set_provider_inner(s, "openai", "gpt").map(|_| ())),
        ),
        (
            "seed",
            Box::new(|s| seed_model_inner(s, "deepseek", "deepseek-chat").map(|_| ())),
        ),
        (
            "approval",
            Box::new(|s| {
                record_approvals(s, |mcp| {
                    set_client_permission_inner(mcp, "Cursor", true, false)
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                })
                .map(|_| ())
            }),
        ),
        (
            "undo denial",
            Box::new(|s| return_to_waiting_inner(s, "Zed", || {}).map(|_| ())),
        ),
    ];
    for (what, change) in changes {
        let error = change(&state).expect_err(what);
        assert!(
            error.starts_with("ERR_"),
            "{what}: the failure carries no code"
        );
        assert_eq!(live(&state), before, "{what} changed the running config");
    }
}

#[test]
fn a_cleared_folder_whose_write_fails_stays_set() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let folder = TempDir::new().expect("a folder to open");
    let state = launch(data.path(), notes.path());
    set_workspace_root_from_path(&state, folder.path()).expect("workspace");
    set_inbox_path_from_path(&state, folder.path()).expect("inbox");
    block_config_writes(data.path());
    let before = live(&state);

    assert!(clear_workspace_root_inner(&state).is_err());
    assert!(clear_inbox_inner(&state).is_err());
    assert_eq!(live(&state), before);
}

#[test]
fn a_provider_or_approval_change_and_a_settings_write_at_once_both_land() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let state = Arc::new(launch(data.path(), notes.path()));

    for round in 0..ROUNDS {
        let barrier = Arc::new(Barrier::new(2));
        let first = {
            let (state, barrier) = (Arc::clone(&state), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                if round % 2 == 0 {
                    set_provider_inner(&state, "deepseek", "").expect("provider");
                } else {
                    deny(&state, &format!("client{round}"));
                }
            })
        };
        let second = {
            let (state, barrier) = (Arc::clone(&state), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                add_ignored_word_to_state(&state, format!("gamma{round}")).expect("add");
            })
        };
        first.join().expect("first thread");
        second.join().expect("second thread");
    }

    let path = data.path().join("config.toml");
    let on_disk = JotraConfig::parse(&std::fs::read_to_string(path).expect("config written"))
        .expect("config parses");
    assert_eq!(on_disk.ai.provider, "deepseek");
    for round in 0..ROUNDS {
        let gamma = format!("gamma{round}");
        assert!(
            on_disk.spelling.ignored_words.contains(&gamma),
            "{gamma} lost"
        );
        if round % 2 == 1 {
            let client = format!("client{round}");
            assert!(on_disk.mcp.approval_for(&client).is_some(), "{client} lost");
        }
    }
}

#[test]
fn a_local_key_record_outlives_a_settings_write_and_a_relaunch() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let path = data.path().join("config.toml");
    let state = launch(data.path(), notes.path());
    let read_before = live(&state);

    assert_eq!(record_local_key(&state, "jan", true), Ok(true));
    assert_eq!(record_local_key(&state, "groq", true), Ok(false));
    let mut changed = read_before.clone();
    changed.sidebar.width = 280;
    update_config_inner(&state, &changed, &read_before).expect("settings write");
    drop(state);

    let state = launch(data.path(), notes.path());
    assert_eq!(live(&state).sidebar.width, 280);
    assert_eq!(live(&state).ai.local_keys, ["jan"]);

    assert_eq!(record_local_key(&state, "jan", true), Ok(false));
    assert_eq!(record_local_key(&state, "jan", false), Ok(true));
    assert!(live(&state).ai.local_keys.is_empty());
    let text = std::fs::read_to_string(&path).expect("config written");
    assert!(!text.contains("jan"), "{text}");

    block_config_writes(data.path());
    let before = live(&state);
    assert!(record_local_key(&state, "jan", true).is_err());
    assert_eq!(live(&state), before);
}

/// A key store that outlives the process, as the keychain does, and can be
/// told to turn a call down.
#[derive(Default)]
struct Kept {
    held: MemoryKeyStore,
    turns_down_set: AtomicBool,
    turns_down_delete: AtomicBool,
}

#[derive(Clone, Default)]
struct KeptStore(Arc<Kept>);

impl KeyStore for KeptStore {
    fn get(&self, account: &str) -> Result<Option<String>, String> {
        self.0.held.get(account)
    }

    fn set(&self, account: &str, key: &str) -> Result<(), String> {
        if self.0.turns_down_set.load(Ordering::SeqCst) {
            return Err("locked".to_string());
        }
        // Long enough on either side for a clear to run between the key and
        // its record.
        std::thread::sleep(Duration::from_millis(2));
        self.0.held.set(account, key)?;
        std::thread::sleep(Duration::from_millis(2));
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), String> {
        if self.0.turns_down_delete.load(Ordering::SeqCst) {
            return Err("locked".to_string());
        }
        self.0.held.delete(account)
    }

    fn is_persistent(&self) -> bool {
        true
    }
}

#[test]
fn a_key_the_store_does_not_take_leaves_no_record_this_save_added() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let state = launch(data.path(), notes.path());
    let store = KeptStore::default();
    let ai = AiState::with_store(Box::new(store.clone()));

    store.0.turns_down_set.store(true, Ordering::SeqCst);
    let held = set_api_key_inner(&ai, &state, "jan", "new").expect("held");
    assert!(held.is_set && held.memory_only);
    assert!(live(&state).ai.local_keys.is_empty());
    assert_eq!(key_inner(&ai, &state, "jan").as_deref(), Some("new"));

    // An earlier save's record stays: the store still holds that key.
    store.0.turns_down_set.store(false, Ordering::SeqCst);
    let stored = set_api_key_inner(&ai, &state, "jan", "old").expect("stored");
    assert!(stored.is_set && !stored.memory_only);
    store.0.turns_down_set.store(true, Ordering::SeqCst);
    let held = set_api_key_inner(&ai, &state, "jan", "newer").expect("held");
    assert!(held.memory_only);
    assert_eq!(live(&state).ai.local_keys, ["jan"]);
    assert_eq!(key_inner(&ai, &state, "jan").as_deref(), Some("newer"));

    assert!(set_api_key_inner(&ai, &state, "ollama", "").is_err());
    assert_eq!(live(&state).ai.local_keys, ["jan"]);
}

#[test]
fn a_key_the_store_keeps_stays_recorded_and_one_it_deletes_does_not() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let state = launch(data.path(), notes.path());
    let store = KeptStore::default();
    let ai = AiState::with_store(Box::new(store.clone()));
    set_api_key_inner(&ai, &state, "jan", "k").expect("stored");

    store.0.turns_down_delete.store(true, Ordering::SeqCst);
    assert!(clear_api_key_inner(&ai, &state, "jan").is_err());
    assert_eq!(live(&state).ai.local_keys, ["jan"]);
    assert_eq!(key_inner(&ai, &state, "jan").as_deref(), Some("k"));

    store.0.turns_down_delete.store(false, Ordering::SeqCst);
    let cleared = clear_api_key_inner(&ai, &state, "jan").expect("cleared");
    assert!(!cleared.is_set);
    assert!(live(&state).ai.local_keys.is_empty());
    assert_eq!(store.get("jan"), Ok(None));

    // A record that cannot be taken out of the file costs nothing: the key
    // is gone all the same.
    set_api_key_inner(&ai, &state, "jan", "k").expect("stored");
    block_config_writes(data.path());
    let cleared = clear_api_key_inner(&ai, &state, "jan").expect("cleared");
    assert!(!cleared.is_set);
    assert_eq!(store.get("jan"), Ok(None));
    assert_eq!(key_inner(&ai, &state, "jan"), None);
}

#[test]
fn a_key_saved_and_cleared_at_once_is_recorded_only_when_it_is_stored() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let state = Arc::new(launch(data.path(), notes.path()));
    let store = KeptStore::default();
    let ai = Arc::new(AiState::with_store(Box::new(store.clone())));

    for round in 0..ROUNDS {
        let barrier = Arc::new(Barrier::new(2));
        let save = {
            let (ai, state, barrier) = (Arc::clone(&ai), Arc::clone(&state), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                set_api_key_inner(&ai, &state, "jan", "k").expect("saved");
            })
        };
        let clear = {
            let (ai, state, barrier) = (Arc::clone(&ai), Arc::clone(&state), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                clear_api_key_inner(&ai, &state, "jan").expect("cleared");
            })
        };
        save.join().expect("saving thread");
        clear.join().expect("clearing thread");
        let stored = store.get("jan").expect("the store answers").is_some();
        let recorded = live(&state).ai.local_keys == ["jan"];
        assert_eq!(stored, recorded, "round {round}");
    }
}

#[test]
fn a_config_write_that_fails_names_why() {
    // The string the setup screen matches on, written out: the frontend holds
    // a copy of it.
    assert_eq!(ERR_DISK_FULL, "ERR_DISK_FULL");
    let full = jotra_storage::errors::StorageError::Io(std::io::Error::new(
        std::io::ErrorKind::StorageFull,
        "no space left on device",
    ));
    assert!(save_failure_message(&full).starts_with("ERR_DISK_FULL: "));
    let full = jotra_storage::errors::StorageError::AtomicWrite(
        jotra_storage::atomic::AtomicWriteError::Io(std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            "no space left on device",
        )),
    );
    assert!(save_failure_message(&full).starts_with("ERR_DISK_FULL: "));

    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let state = launch(data.path(), notes.path());
    block_config_writes(data.path());
    let held = live(&state);
    let error = update_config_inner(&state, &held, &held).expect_err("nowhere to write");
    assert!(error.starts_with("ERR_"), "{error}");
}

#[cfg(unix)]
#[test]
fn a_settings_folder_that_cannot_be_written_says_so() {
    use std::os::unix::fs::PermissionsExt;
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let state = launch(data.path(), notes.path());
    let held = live(&state);
    let _ = std::fs::remove_file(data.path().join("config.toml"));
    std::fs::set_permissions(data.path(), std::fs::Permissions::from_mode(0o555))
        .expect("read-only");

    let written = update_config_inner(&state, &held, &held);
    std::fs::set_permissions(data.path(), std::fs::Permissions::from_mode(0o755))
        .expect("writable again");

    let error = written.expect_err("the folder is read-only");
    assert!(error.starts_with("ERR_FOLDER_NOT_WRITABLE: "), "{error}");
}
