//! A launch whose config.toml holds a value Jotra cannot read starts on the
//! rest of the file, names the value, and writes nothing until the file reads
//! in full again (ADR-048), apart from a moved folder's path. A hand edit that
//! breaks the file while Jotra runs is named and left alone the same way. A
//! decision about a connected program is turned down until then. Command usage a
//! file written before ADR-048 carries moves into the database once.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use jotra_core::config::mcp::McpConfig;
use jotra_core::config::{AppId, FileExtension, JotraConfig};
use jotra_mcp::consent::{ClientId, ConfigGate, ConsentGate, Verdict};
use jotra_tauri_lib::commands::activity::{
    deny_client_inner, forget_client_inner, record_approvals, return_to_waiting_inner,
    set_client_context_inner, set_client_permission_inner, set_client_review_inner, ApprovalError,
};
use jotra_tauri_lib::commands::ai::{
    key_inner, set_api_key_inner, AiState, KeyStore, MemoryKeyStore,
};
use jotra_tauri_lib::commands::command_usage::{
    clear_command_usage_inner, get_command_usage_inner,
};
use jotra_tauri_lib::commands::config::{config_diagnostics, update_config_inner};
use jotra_tauri_lib::commands::notes::move_notes_folder_to;
use jotra_tauri_lib::first_run::finish_first_run_inner;
use jotra_tauri_lib::state::AppState;
use tempfile::TempDir;

// `AppState::initialize` reads `JOTRA_DATA_DIR` and `JOTRA_NOTES_DIR`; the tests
// in this file all set them, so they take turns.
static ENV_LOCK: StdMutex<()> = StdMutex::new(());

fn launch(data_dir: &std::path::Path, notes_dir: &std::path::Path) -> AppState {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("JOTRA_DATA_DIR", data_dir);
    std::env::set_var("JOTRA_NOTES_DIR", notes_dir);
    let state = AppState::initialize();
    std::env::remove_var("JOTRA_DATA_DIR");
    std::env::remove_var("JOTRA_NOTES_DIR");
    state.expect("a bad value in config.toml must not stop the launch")
}

/// A launch whose notes folder comes from config.toml, as on a person's
/// machine: `JOTRA_NOTES_DIR` would win over the file.
fn launch_on_configured_root(data_dir: &Path) -> AppState {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("JOTRA_DATA_DIR", data_dir);
    std::env::remove_var("JOTRA_NOTES_DIR");
    let state = AppState::initialize();
    std::env::remove_var("JOTRA_DATA_DIR");
    state.expect("a bad value in config.toml must not stop the launch")
}

/// A config holding one value Jotra cannot read, with the notes folder at
/// `root`. A literal string, so a Windows path needs no escaping.
fn held_with_root(root: &Path) -> String {
    format!(
        "# mine\n[editor]\nfont_size = \"16\"\n\n[notes]\nroot = '{}'\n",
        root.display()
    )
}

/// Everything in [`held_with_root`] before the folder's path.
const HELD_BEFORE_ROOT: &str = "# mine\n[editor]\nfont_size = \"16\"\n\n[notes]\nroot = ";

fn live(state: &AppState) -> JotraConfig {
    state.config.lock().expect("config lock").clone()
}

/// A settings write from a window that shows what Jotra runs on.
fn write_settings(state: &AppState, change: impl FnOnce(&mut JotraConfig)) {
    let base = live(state);
    let mut changed = base.clone();
    change(&mut changed);
    update_config_inner(state, &changed, &base).expect("the change is taken");
}

fn on_disk(path: &Path) -> JotraConfig {
    let text = std::fs::read_to_string(path).expect("config written");
    JotraConfig::parse(&text).expect("config parses")
}

const BAD: &str = "[editor]\nfont_size = \"16\"\ntab_size = 4\n\n[sidebar]\nwidth = 300\n";

#[test]
fn an_invalid_value_starts_on_the_rest_of_the_file_and_names_it() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let path = data.path().join("config.toml");
    std::fs::write(&path, BAD).expect("write config");

    let state = launch(data.path(), notes.path());

    let config = live(&state);
    assert_eq!(config.editor.font_size, 16, "the default stands in");
    assert_eq!(config.editor.tab_size, 4);
    assert_eq!(config.sidebar.width, 300);
    let named = config_diagnostics(&state);
    assert_eq!(named.len(), 1);
    assert_eq!(named[0].key, "editor.font_size");
    assert_eq!(named[0].line, 2);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), BAD);
}

#[test]
fn nothing_is_written_until_the_file_reads_in_full() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let path = data.path().join("config.toml");
    std::fs::write(&path, BAD).expect("write config");
    let state = launch(data.path(), notes.path());

    // A settings change reaches the running copy and leaves the file alone.
    write_settings(&state, |config| config.sidebar.width = 280);
    assert_eq!(live(&state).sidebar.width, 280);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), BAD);

    // Fixed by hand, the file is read again and writes resume.
    std::fs::write(&path, "[editor]\nfont_size = 16\ntab_size = 4\n").expect("fix config");
    assert!(state.reload_config_from_disk());
    assert!(config_diagnostics(&state).is_empty());
    write_settings(&state, |config| config.sidebar.width = 260);
    assert_eq!(on_disk(&path).sidebar.width, 260);
    assert_eq!(on_disk(&path).editor.tab_size, 4);
}

/// What changed in Jotra while nothing was written is not undone by the read
/// that finds the file fixed.
#[test]
fn a_change_made_while_writes_were_held_is_written_once_the_file_is_fixed() {
    for is_broken_at_launch in [true, false] {
        let data = TempDir::new().expect("data dir");
        let notes = TempDir::new().expect("notes dir");
        let path = data.path().join("config.toml");
        let at_launch = if is_broken_at_launch {
            BAD
        } else {
            "[editor]\ntab_size = 4\n"
        };
        std::fs::write(&path, at_launch).expect("write config");
        let state = launch(data.path(), notes.path());
        std::fs::write(&path, BAD).expect("edit config");
        assert!(!state.reload_config_from_disk());

        write_settings(&state, |config| config.window.width = 900);
        write_settings(&state, |config| config.sidebar.width = 280);
        write_settings(&state, |config| config.editor.status_bar = false);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), BAD);

        let fixed = "[editor]\nfont_size = 18\n\n[sidebar]\nwidth = 320\n";
        std::fs::write(&path, fixed).expect("fix config");
        assert!(state.reload_config_from_disk());
        for config in [live(&state), on_disk(&path)] {
            assert_eq!(config.window.width, 900, "changed in Jotra");
            assert!(!config.editor.status_bar, "changed in Jotra");
            assert_eq!(config.editor.font_size, 18, "changed in the file");
            assert_eq!(config.sidebar.width, 320, "the file's, where both did");
        }

        // Written, it is a setting like any other to the next edit.
        std::fs::write(&path, fixed).expect("edit config");
        assert!(state.reload_config_from_disk());
        assert_eq!(live(&state).window.width, 1100);
    }
}

#[cfg(unix)]
#[test]
fn a_held_change_the_fixed_file_cannot_take_is_written_with_the_next() {
    use std::os::unix::fs::PermissionsExt;
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let path = data.path().join("config.toml");
    std::fs::write(&path, BAD).expect("write config");
    let state = launch(data.path(), notes.path());
    write_settings(&state, |config| config.window.width = 900);
    std::fs::write(&path, "[editor]\nfont_size = 18\n").expect("fix config");

    std::fs::set_permissions(data.path(), std::fs::Permissions::from_mode(0o555))
        .expect("read-only");
    let is_read = state.reload_config_from_disk();
    std::fs::set_permissions(data.path(), std::fs::Permissions::from_mode(0o755))
        .expect("writable again");
    assert!(is_read);
    assert_eq!(live(&state).window.width, 900);
    assert_eq!(on_disk(&path).window.width, 1100);

    std::fs::write(&path, "[editor]\nfont_size = 19\n").expect("edit config");
    write_settings(&state, |config| config.sidebar.width = 260);
    for config in [live(&state), on_disk(&path)] {
        assert_eq!(config.window.width, 900);
        assert_eq!(config.sidebar.width, 260);
        assert_eq!(config.editor.font_size, 19);
    }
}

/// A key store that outlives the process, as the keychain does.
#[derive(Clone, Default)]
struct KeptStore(Arc<MemoryKeyStore>);

impl KeyStore for KeptStore {
    fn get(&self, account: &str) -> Result<Option<String>, String> {
        self.0.get(account)
    }

    fn set(&self, account: &str, key: &str) -> Result<(), String> {
        self.0.set(account, key)
    }

    fn delete(&self, account: &str) -> Result<(), String> {
        self.0.delete(account)
    }

    fn is_persistent(&self) -> bool {
        true
    }
}

/// The next launch asks the key store about a local provider only when
/// config.toml names it, so a key it could not record is not put there.
#[test]
fn a_local_key_the_file_cannot_record_lasts_the_session_only() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let path = data.path().join("config.toml");
    std::fs::write(&path, BAD).expect("write config");
    let state = launch(data.path(), notes.path());
    let store = KeptStore::default();
    let ai = AiState::with_store(Box::new(store.clone()));

    let saved = set_api_key_inner(&ai, &state, "jan", "k").expect("held");
    assert!(saved.is_set && saved.memory_only);
    assert_eq!(store.get("jan"), Ok(None));
    assert!(live(&state).ai.local_keys.is_empty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), BAD);
    assert_eq!(key_inner(&ai, &state, "jan").as_deref(), Some("k"));

    // Any other provider's key is found without a record.
    let hosted = set_api_key_inner(&ai, &state, "groq", "k").expect("stored");
    assert!(hosted.is_set && !hosted.memory_only);
    assert_eq!(store.get("groq"), Ok(Some("k".to_string())));

    // Saved again once the file reads in full, it is kept for the next launch.
    std::fs::write(&path, "[editor]\nfont_size = 16\n").expect("fix config");
    assert!(state.reload_config_from_disk());
    assert_eq!(key_inner(&ai, &state, "jan").as_deref(), Some("k"));
    let saved = set_api_key_inner(&ai, &state, "jan", "k").expect("stored");
    assert!(saved.is_set && !saved.memory_only);
    drop(state);
    let relaunched = launch(data.path(), notes.path());
    let ai = AiState::with_store(Box::new(store));
    assert_eq!(key_inner(&ai, &relaunched, "jan").as_deref(), Some("k"));
}

#[test]
fn a_reload_that_fails_on_another_value_names_that_value() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let path = data.path().join("config.toml");
    std::fs::write(&path, BAD).expect("write config");
    let state = launch(data.path(), notes.path());

    std::fs::write(
        &path,
        "[editor]\nfont_size = 16\n\n[appearance]\npolarity = \"Dark\"\n",
    )
    .expect("edit config");
    assert!(!state.reload_config_from_disk());

    let named = config_diagnostics(&state);
    assert_eq!(named.len(), 1, "{named:?}");
    assert_eq!(named[0].key, "appearance.polarity");
    assert_eq!(named[0].line, 5);
    assert_eq!(live(&state).sidebar.width, 300, "the running config stays");
}

#[test]
fn a_hand_edit_that_breaks_the_file_is_named_and_kept_until_it_is_fixed() {
    for is_reloaded in [true, false] {
        let data = TempDir::new().expect("data dir");
        let notes = TempDir::new().expect("notes dir");
        let path = data.path().join("config.toml");
        std::fs::write(&path, "[sidebar]\nwidth = 300\n").expect("write config");
        let state = launch(data.path(), notes.path());

        let broken = "[sidebar]\nwidth = \"wide\"\n";
        std::fs::write(&path, broken).expect("edit config");
        if is_reloaded {
            assert!(!state.reload_config_from_disk());
        }
        write_settings(&state, |config| config.window.width = 900);

        let named = config_diagnostics(&state);
        assert_eq!(named.len(), 1, "{named:?}");
        assert_eq!(named[0].key, "sidebar.width");
        assert_eq!(named[0].line, 2);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        assert_eq!(live(&state).sidebar.width, 300, "the settings in use stay");
        assert_eq!(live(&state).window.width, 900);

        std::fs::write(&path, "[sidebar]\nwidth = 280\n").expect("fix config");
        assert!(state.reload_config_from_disk());
        assert!(config_diagnostics(&state).is_empty());
        assert_eq!(live(&state).sidebar.width, 280);
    }
}

type Decision = fn(&AppState) -> Result<(), String>;

/// A change to what a connected program may do, as its controls make it.
fn decide(
    state: &AppState,
    change: impl FnOnce(&mut McpConfig) -> Result<(), ApprovalError>,
) -> Result<(), String> {
    record_approvals(state, |mcp| change(mcp).map_err(|e| e.to_string())).map(|_| ())
}

fn switch_programs_off(state: &AppState) -> Result<(), String> {
    let base = live(state);
    let mut changed = base.clone();
    changed.mcp.enabled = false;
    changed.window.width = 800;
    update_config_inner(state, &changed, &base)
}

#[derive(Debug, Clone, Copy)]
enum Broken {
    BeforeLaunch,
    AndReloaded,
    AndNotReadYet,
}

/// `jotra mcp` reads `[mcp]` from the file, so a decision the file does not hold
/// would show in Settings while the program went on as before.
#[test]
fn a_decision_about_a_program_is_turned_down_while_the_file_cannot_take_it() {
    let decisions: [(&str, Decision); 7] = [
        ("don't allow", |s| {
            decide(s, |mcp| deny_client_inner(mcp, "Zed"))
        }),
        ("writing off", |s| {
            decide(s, |mcp| {
                set_client_permission_inner(mcp, "Zed", true, false)
            })
        }),
        ("ask first", |s| {
            decide(s, |mcp| set_client_review_inner(mcp, "Zed", true))
        }),
        ("forget", |s| {
            decide(s, |mcp| {
                forget_client_inner(mcp, "Zed");
                Ok(())
            })
        }),
        ("allow another", |s| {
            decide(s, |mcp| set_client_context_inner(mcp, "Codex", true))
        }),
        ("undo a denial", |s| {
            return_to_waiting_inner(s, "Cursor", || panic!("nothing was saved")).map(|_| ())
        }),
        ("switch off", switch_programs_off),
    ];
    for broken in [
        Broken::BeforeLaunch,
        Broken::AndReloaded,
        Broken::AndNotReadYet,
    ] {
        let data = TempDir::new().expect("data dir");
        let notes = TempDir::new().expect("notes dir");
        let path = data.path().join("config.toml");
        let text = "[sidebar]\nwidth = 300\n\n[mcp]\nenabled = true\n";
        std::fs::write(&path, text).expect("write config");
        let mut state = launch(data.path(), notes.path());
        decide(&state, |mcp| {
            set_client_permission_inner(mcp, "Zed", true, true)
        })
        .expect("allow");
        decide(&state, |mcp| deny_client_inner(mcp, "Cursor")).expect("don't allow");

        let good = std::fs::read_to_string(&path).unwrap();
        let bad = good.replace("width = 300", "width = \"wide\"");
        assert_ne!(bad, good);
        std::fs::write(&path, &bad).expect("edit config");
        match broken {
            Broken::BeforeLaunch => {
                drop(state);
                state = launch(data.path(), notes.path());
            }
            Broken::AndReloaded => assert!(!state.reload_config_from_disk()),
            Broken::AndNotReadYet => {}
        }
        let before = live(&state);
        let may_zed_write = || {
            let server = ConfigGate::new(data.path());
            server.decide(&ClientId::named("Zed"), "write_note") == Verdict::Allow
        };

        for (what, decision) in decisions {
            let error = decision(&state).expect_err(what);
            assert!(error.contains("config.toml"), "{broken:?}, {what}: {error}");
            assert_eq!(live(&state), before, "{broken:?}, {what}");
        }
        assert!(may_zed_write(), "{broken:?}");

        // Any other setting still changes here.
        write_settings(&state, |config| config.window.width = 900);
        assert_eq!(live(&state).window.width, 900);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);

        std::fs::write(&path, &good).expect("fix config");
        decide(&state, |mcp| deny_client_inner(mcp, "Zed")).expect("don't allow");
        for config in [live(&state), on_disk(&path)] {
            let zed = config.mcp.approval_for("Zed").expect("the decision");
            assert!(zed.grants_nothing(), "{broken:?}");
            assert_eq!(config.window.width, 900, "{broken:?}");
        }
        assert!(!may_zed_write(), "{broken:?}");
    }
}

#[test]
fn a_first_answer_that_turns_programs_on_is_turned_down_until_the_file_is_fixed() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let path = data.path().join("config.toml");
    let state = launch(data.path(), notes.path());
    let answer = || finish_first_run_inner(&state, FileExtension::Md, &[AppId::Programs]);

    let bad = "[sidebar]\nwidth = \"wide\"\n";
    std::fs::write(&path, bad).expect("write config");
    let error = answer().expect_err("the file takes no change");
    assert!(error.contains("config.toml"), "{error}");
    assert!(!live(&state).mcp.enabled);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);

    std::fs::write(&path, "[sidebar]\nwidth = 300\n").expect("fix config");
    answer().expect("the setup finishes");
    for config in [live(&state), on_disk(&path)] {
        assert!(config.mcp.enabled);
        assert_eq!(config.files.default_extension, FileExtension::Md);
        assert_eq!(config.sidebar.width, 300);
    }
}

/// `text` as `>` in Windows PowerShell saves it: UTF-16 with a byte order
/// mark.
fn utf16(text: &str) -> Vec<u8> {
    let units = text.encode_utf16().flat_map(u16::to_le_bytes);
    [0xFF, 0xFE].into_iter().chain(units).collect()
}

#[test]
fn a_file_that_is_not_utf_8_launches_on_the_notes_folder_it_names() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let elsewhere = TempDir::new().expect("destination parent");
    let path = data.path().join("config.toml");
    let text = format!(
        "[editor]\r\nfont_size = 20\r\n\r\n[notes]\r\nroot = '{}'\r\n",
        notes.path().display()
    );
    std::fs::write(&path, utf16(&text)).expect("write config");

    let state = launch_on_configured_root(data.path());

    let expected =
        jotra_tauri_lib::security::canonicalize_root(notes.path()).expect("canonical notes");
    assert_eq!(state.notes_root(), expected);
    assert_eq!(live(&state).editor.font_size, 16, "the default stands in");
    let named = config_diagnostics(&state);
    assert_eq!(named.len(), 1, "{named:?}");
    assert_eq!(named[0].key, "");
    let encoding = named[0].encoding.expect("what the file is saved in");
    assert_eq!(encoding.label(), "UTF-16LE BOM");

    // Nothing is written over it, a moved folder included.
    write_settings(&state, |config| config.sidebar.width = 280);
    let error = move_notes_folder_to(&state, &elsewhere.path().join("Moved"))
        .expect_err("the file takes no folder");
    assert!(error.contains("config.toml"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), utf16(&text));

    std::fs::write(&path, &text).expect("save it as UTF-8");
    assert!(state.reload_config_from_disk());
    assert!(config_diagnostics(&state).is_empty());
    assert_eq!(live(&state).editor.font_size, 20);
}

#[test]
fn a_file_saved_in_another_encoding_while_jotra_runs_keeps_the_settings_in_use() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let path = data.path().join("config.toml");
    std::fs::write(&path, "[sidebar]\nwidth = 300\n").expect("write config");
    let state = launch(data.path(), notes.path());

    let bytes = utf16("[sidebar]\nwidth = 280\n");
    std::fs::write(&path, &bytes).expect("edit config");
    assert!(!state.reload_config_from_disk());

    assert_eq!(live(&state).sidebar.width, 300);
    let named = config_diagnostics(&state);
    assert_eq!(named.len(), 1, "{named:?}");
    assert!(named[0].encoding.is_some());
    write_settings(&state, |config| config.window.width = 900);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[test]
fn command_usage_in_an_older_config_moves_into_the_database_once() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let path = data.path().join("config.toml");
    let text = "[commands.usage.\"palette.open\"]\ncount = 17\nlast_used_ms = 1715500000000\n";
    std::fs::write(&path, text).expect("write config");

    let state = launch(data.path(), notes.path());
    let usage = get_command_usage_inner(&state).expect("usage");
    assert_eq!(usage["palette.open"].count, 17);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        text,
        "the move reads only"
    );

    clear_command_usage_inner(&state).expect("clear");
    drop(state);
    let relaunched = launch(data.path(), notes.path());
    assert!(
        get_command_usage_inner(&relaunched)
            .expect("usage")
            .is_empty(),
        "a later launch does not bring cleared usage back"
    );
}

#[test]
fn a_folder_moved_while_values_are_unread_reaches_the_file_and_the_next_launch() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let elsewhere = TempDir::new().expect("destination parent");
    let path = data.path().join("config.toml");
    std::fs::write(&path, held_with_root(notes.path())).expect("write config");
    let state = launch_on_configured_root(data.path());
    std::fs::write(state.notes_root().join("Plan.md"), "mine").expect("seed");

    let outcome =
        move_notes_folder_to(&state, &elsewhere.path().join("Moved")).expect("the move runs");
    assert_eq!(outcome.moved, 1);

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert!(
        on_disk.starts_with(HELD_BEFORE_ROOT),
        "the value to fix and the comment keep their bytes: {on_disk}"
    );
    let read = JotraConfig::parse_lenient(&on_disk);
    assert_eq!(
        read.config.notes.root.as_deref(),
        Some(outcome.new_root.as_str())
    );
    assert_eq!(read.diagnostics[0].key, "editor.font_size");
    assert_eq!(config_diagnostics(&state)[0].key, "editor.font_size");

    drop(state);
    let relaunched = launch_on_configured_root(data.path());
    assert_eq!(relaunched.notes_root(), PathBuf::from(&outcome.new_root));
    assert!(relaunched.notes_root().join("Plan.md").exists());
}

#[test]
fn a_folder_moved_over_a_hand_edit_not_read_yet_keeps_the_edit() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let elsewhere = TempDir::new().expect("destination parent");
    let path = data.path().join("config.toml");
    let named = format!("[notes]\nroot = '{}'\n", notes.path().display());
    std::fs::write(&path, &named).expect("write config");
    let state = launch_on_configured_root(data.path());

    std::fs::write(&path, format!("[editor]\nfont_size = 20\n\n{named}")).expect("edit config");
    let outcome =
        move_notes_folder_to(&state, &elsewhere.path().join("Moved")).expect("the move runs");

    for config in [live(&state), on_disk(&path)] {
        assert_eq!(config.editor.font_size, 20);
        assert_eq!(
            config.notes.root.as_deref(),
            Some(outcome.new_root.as_str())
        );
    }
}

#[test]
fn a_move_after_a_hand_edit_broke_the_file_is_turned_down_before_anything_moves() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let elsewhere = TempDir::new().expect("destination parent");
    let path = data.path().join("config.toml");
    std::fs::write(&path, "[editor]\nfont_size = 16\n").expect("write config");
    let state = launch(data.path(), notes.path());
    let from = state.notes_root();
    std::fs::write(from.join("Plan.md"), "mine").expect("seed");

    let broken = "[editor\nfont_size = 16\n";
    std::fs::write(&path, broken).expect("edit config");
    let destination = elsewhere.path().join("Moved");
    let error = move_notes_folder_to(&state, &destination).expect_err("turned down");

    assert!(error.contains("config.toml"), "{error}");
    assert!(from.join("Plan.md").exists());
    assert!(!destination.exists(), "no folder is left behind");
    assert_eq!(state.notes_root(), from);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
}

#[test]
fn fixing_the_value_after_a_move_keeps_the_folder_the_files_went_to() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let elsewhere = TempDir::new().expect("destination parent");
    let path = data.path().join("config.toml");
    std::fs::write(&path, held_with_root(notes.path())).expect("write config");
    let state = launch_on_configured_root(data.path());
    let outcome =
        move_notes_folder_to(&state, &elsewhere.path().join("Moved")).expect("the move runs");

    let fixed = std::fs::read_to_string(&path)
        .unwrap()
        .replace("font_size = \"16\"", "font_size = 16");
    std::fs::write(&path, fixed).expect("fix config");
    assert!(state.reload_config_from_disk());
    assert!(config_diagnostics(&state).is_empty());
    assert_eq!(
        live(&state).notes.root.as_deref(),
        Some(outcome.new_root.as_str())
    );

    write_settings(&state, |config| config.sidebar.width = 260);
    let written = on_disk(&path);
    assert_eq!(
        written.notes.root.as_deref(),
        Some(outcome.new_root.as_str())
    );
    assert_eq!(written.sidebar.width, 260);
}

#[test]
fn a_move_the_file_cannot_record_is_turned_down_before_anything_moves() {
    for text in ["[editor\nfont_size = 16\n", "notes = 5\n"] {
        let data = TempDir::new().expect("data dir");
        let notes = TempDir::new().expect("notes dir");
        let elsewhere = TempDir::new().expect("destination parent");
        let path = data.path().join("config.toml");
        std::fs::write(&path, text).expect("write config");
        let state = launch(data.path(), notes.path());
        assert!(!config_diagnostics(&state).is_empty(), "{text}");
        let from = state.notes_root();
        std::fs::write(from.join("Plan.md"), "mine").expect("seed");
        let destination = elsewhere.path().join("Moved");

        let error = move_notes_folder_to(&state, &destination).expect_err("turned down");

        assert!(error.contains("config.toml"), "{error}");
        assert!(from.join("Plan.md").exists(), "{text}: nothing moved");
        assert!(!destination.exists(), "{text}: no folder is left behind");
        assert_eq!(state.notes_root(), from);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }
}

#[test]
fn a_file_that_is_not_toml_launches_on_the_notes_folder_it_names() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let path = data.path().join("config.toml");
    let text = format!(
        "[editor\nfont_size = 16\n\n[notes]\nroot = '{}'\n",
        notes.path().display()
    );
    std::fs::write(&path, &text).expect("write config");

    let state = launch_on_configured_root(data.path());

    let expected =
        jotra_tauri_lib::security::canonicalize_root(notes.path()).expect("canonical notes");
    assert_eq!(state.notes_root(), expected);
    assert_eq!(config_diagnostics(&state).len(), 1);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn command_usage_in_a_config_that_is_not_toml_moves_once_the_file_is_fixed() {
    let data = TempDir::new().expect("data dir");
    let notes = TempDir::new().expect("notes dir");
    let path = data.path().join("config.toml");
    let usage = "[commands.usage.\"palette.open\"]\ncount = 17\nlast_used_ms = 1715500000000\n";
    std::fs::write(&path, format!("[editor\n{usage}")).expect("write config");

    let state = launch(data.path(), notes.path());
    assert!(get_command_usage_inner(&state).expect("usage").is_empty());
    drop(state);

    std::fs::write(&path, usage).expect("fix config");
    let relaunched = launch(data.path(), notes.path());
    assert_eq!(
        get_command_usage_inner(&relaunched).expect("usage")["palette.open"].count,
        17
    );
}
