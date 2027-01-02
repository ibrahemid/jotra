//! Shell budgets (`docs/perf-budgets.md`, ADR-047): how long a command holds
//! the thread that dispatched it, which in the app is the main thread.
//!
//! Commands are dispatched through Tauri's mock runtime the way the webview
//! dispatches them (`Webview::on_message`), so a command that runs inline is
//! measured as running inline. The always-on tests block each command's work
//! and require the dispatch to return regardless. The commands that ask the key
//! store also have to leave the async workers free: this file runs on one, so a
//! command that holds it holds every other answer. The timed tests are skipped
//! unless `JOTRA_PERF_GATE` is set; `scripts/perf-gate.sh` runs them in release,
//! one at a time.

#[path = "support/app_state.rs"]
mod app_state;

use app_state::AppStateBuilder;
use std::net::TcpStream;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use jotra_core::ai::providers::PROVIDERS;
use jotra_core::dictation::key::own_account;
use jotra_core::dictation::{DictationConfig, DictationEngine, DictationProvider};
use jotra_storage::chat_store::ChatStore;
use jotra_storage::database::connection::{open_database_for_maintenance, yielding_to_writes};
use jotra_tauri_lib::commands::ai::{AiState, KeyStore};
use jotra_tauri_lib::commands::buffer::NOTE_ID_HEADER;
use jotra_tauri_lib::commands::chat::ChatState;
use jotra_tauri_lib::commands::file::open_file_from_path;
use jotra_tauri_lib::dictation::DictationState;
use jotra_tauri_lib::security::canonicalize_for_authorization;
use jotra_tauri_lib::state::AppState;
use serde_json::{json, Value};
use tauri::http::{HeaderMap, HeaderValue};
use tauri::ipc::{CallbackFn, InvokeBody, InvokeResponse, InvokeResponseBody};
use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime, INVOKE_KEY};
use tauri::webview::InvokeRequest;
use tauri::{Listener, Manager, WebviewWindow};
use tempfile::TempDir;

const MB: usize = 1024 * 1024;

/// The most a listed command may hold the dispatching thread: one frame at
/// 60 Hz. Only the release build under the perf gate is held to it.
const SHELL_BUDGET_MS: u128 = 16;

/// How long a dispatch that should return at once is given before the test
/// calls it inline.
const DISPATCH_PATIENCE: Duration = Duration::from_secs(5);

/// How long a command with little to do is given to answer before the test
/// takes the worker to be held.
const ANSWER_PATIENCE: Duration = Duration::from_secs(10);

fn perf_gate() -> bool {
    std::env::var("JOTRA_PERF_GATE").is_ok()
}

/// Gives Tauri a runtime with one worker, before anything else starts its own.
fn use_one_worker() {
    static RUNTIME: OnceLock<tauri::async_runtime::TokioRuntime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("a runtime");
        tauri::async_runtime::set(runtime.handle().clone());
        runtime
    });
}

fn make_state(dir: &TempDir) -> AppState {
    use_one_worker();
    AppStateBuilder::new(&dir.path().join("data"))
        .notes_dir(dir.path().join("Jotra"))
        .builtin_renderers()
        .build()
}

/// An app on the mock runtime holding `state`, with the budgeted commands
/// registered as the app registers them, and its window.
fn mock_app(state: AppState) -> (tauri::App<MockRuntime>, WebviewWindow<MockRuntime>) {
    let app = mock_builder()
        .manage(state)
        .manage(jotra_tauri_lib::open_context::ContextAsks::default())
        .manage(jotra_tauri_lib::write_review::ReviewAsks::default())
        .manage(ChatState::default())
        .manage(DictationState::default())
        .invoke_handler(tauri::generate_handler![
            jotra_tauri_lib::commands::file::open_file_confirmed,
            jotra_tauri_lib::commands::buffer::read_buffer_content,
            jotra_tauri_lib::commands::buffer::peek_buffer_content,
            jotra_tauri_lib::commands::buffer::save_buffer_content,
            jotra_tauri_lib::commands::buffer::save_buffer_changes,
            jotra_tauri_lib::commands::preview::preview_force_render,
            jotra_tauri_lib::commands::workspace::search_workspace_files,
            jotra_tauri_lib::commands::prompt::prompt_context_pack,
            jotra_tauri_lib::commands::workspace::list_workspace_dir,
            jotra_tauri_lib::commands::open_context::context_answer,
            jotra_tauri_lib::commands::write_review::review_answer,
            jotra_tauri_lib::commands::pane_layout::get_pane_layout,
            jotra_tauri_lib::commands::pane_layout::set_pane_layout,
            jotra_tauri_lib::commands::command_usage::record_command_uses,
            jotra_tauri_lib::commands::command_usage::get_command_usage,
            jotra_tauri_lib::commands::ai::ai_has_api_key,
            jotra_tauri_lib::commands::ai::ai_set_api_key,
            jotra_tauri_lib::commands::ai::ai_clear_api_key,
            jotra_tauri_lib::commands::ai::ai_endpoint_state,
            jotra_tauri_lib::commands::ai::ai_consent_host,
            jotra_tauri_lib::commands::ai::ai_check_connection,
            jotra_tauri_lib::commands::ai::ai_list_models,
            jotra_tauri_lib::commands::ai::ai_rewrite,
            jotra_tauri_lib::commands::notes::move_archived_notes,
            jotra_tauri_lib::commands::chat::chat_state,
            jotra_tauri_lib::commands::chat::chat_attached_sizes,
            jotra_tauri_lib::commands::chat::chat_send,
            jotra_tauri_lib::commands::dictation::dictation_endpoint_state,
            jotra_tauri_lib::commands::dictation::dictation_consent_host,
            jotra_tauri_lib::commands::dictation::dictation_set_key,
            jotra_tauri_lib::commands::dictation::dictation_clear_key,
            jotra_tauri_lib::commands::dictation::dictation_start,
        ])
        .build(mock_context(noop_assets()))
        .expect("mock app");
    let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .expect("window");
    (app, window)
}

/// A command sent and not yet answered.
struct Dispatched {
    /// How long the dispatching thread was held.
    held: Receiver<Duration>,
    answer: Receiver<InvokeResponse>,
}

impl Dispatched {
    fn held(&self) -> Duration {
        self.held
            .recv_timeout(DISPATCH_PATIENCE)
            .expect("the dispatch held its thread while the command's work waited")
    }

    fn answer(&self) -> Result<InvokeResponseBody, Value> {
        self.answer_within(Duration::from_secs(600))
            .expect("the command answered")
    }

    /// The answer, or `None` when there is none after `patience`.
    fn answer_within(&self, patience: Duration) -> Option<Result<InvokeResponseBody, Value>> {
        match self.answer.recv_timeout(patience).ok()? {
            InvokeResponse::Ok(body) => Some(Ok(body)),
            InvokeResponse::Err(error) => Some(Err(error.0)),
        }
    }
}

/// Sends `cmd` with `args` from a thread of its own, the way the webview
/// does: the time `on_message` holds that thread is what the main thread
/// would be held for.
fn dispatch(window: &WebviewWindow<MockRuntime>, cmd: &str, args: Value) -> Dispatched {
    send(window, cmd, InvokeBody::Json(args), HeaderMap::new())
}

/// Sends a save of note `id` the way the editor does: the text as the raw
/// body, the note in a header.
fn dispatch_save(window: &WebviewWindow<MockRuntime>, id: &str, text: &str) -> Dispatched {
    let mut headers = HeaderMap::new();
    headers.insert(NOTE_ID_HEADER, HeaderValue::from_str(id).expect("ascii id"));
    send(
        window,
        "save_buffer_content",
        InvokeBody::Raw(text.as_bytes().to_vec()),
        headers,
    )
}

fn send(
    window: &WebviewWindow<MockRuntime>,
    cmd: &str,
    body: InvokeBody,
    headers: HeaderMap,
) -> Dispatched {
    let (held_tx, held) = mpsc::channel();
    let (answer_tx, answer) = mpsc::channel();
    let webview = window.as_ref().clone();
    let request = InvokeRequest {
        cmd: cmd.into(),
        callback: CallbackFn(0),
        error: CallbackFn(1),
        url: if cfg!(windows) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        }
        .parse()
        .expect("url"),
        body,
        headers,
        invoke_key: INVOKE_KEY.to_string(),
    };
    std::thread::spawn(move || {
        let start = Instant::now();
        webview.on_message(
            request,
            Box::new(move |_webview, _cmd, response, _callback, _error| {
                let _ = answer_tx.send(response);
            }),
        );
        let _ = held_tx.send(start.elapsed());
    });
    Dispatched { held, answer }
}

fn opened_id(answer: Result<InvokeResponseBody, Value>) -> String {
    let Ok(InvokeResponseBody::Json(json)) = answer else {
        panic!("the open failed: {answer:?}");
    };
    let value: Value = serde_json::from_str(&json).expect("json");
    value["doc"]["id"]
        .as_str()
        .expect("an opened row")
        .to_string()
}

fn write_log(path: &Path, bytes: usize) {
    let line = "2026-10-14T09:00:00Z INFO jotra: a line of an ordinary log file\n";
    let mut text = String::with_capacity(bytes + line.len());
    while text.len() < bytes {
        text.push_str(line);
    }
    std::fs::write(path, text).expect("write fixture");
}

/// Authorizes `path` for one open, the way the picker does.
fn authorize(app: &tauri::App<MockRuntime>, path: &Path) -> String {
    let canonical = canonicalize_for_authorization(path).expect("canonical");
    app.state::<AppState>()
        .authorized_paths
        .record_for_open(canonical.clone());
    canonical
}

/// Opens `path` through the store, outside the budget.
fn open(app: &tauri::App<MockRuntime>, path: &Path) -> String {
    let canonical = authorize(app, path);
    open_file_from_path(&app.state::<AppState>(), &canonical)
        .expect("open")
        .doc
        .expect("a row")
        .id
}

#[test]
fn open_file_confirmed_returns_its_thread_while_its_work_waits() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let path = dir.path().join("a.log");
    write_log(&path, 4096);
    let canonical = authorize(&app, &path);

    let state = app.state::<AppState>();
    let store = state.store.lock().expect("store");
    let sent = dispatch(&window, "open_file_confirmed", json!({ "path": canonical }));
    sent.held();
    drop(store);
    assert!(!opened_id(sent.answer()).is_empty());
}

#[test]
fn read_buffer_content_returns_its_thread_while_its_work_waits() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let path = dir.path().join("a.md");
    std::fs::write(&path, "text\n").unwrap();
    let id = open(&app, &path);

    let turn = app.state::<AppState>().buffer_writes.turn(&id);
    let sent = dispatch(&window, "read_buffer_content", json!({ "id": id }));
    sent.held();
    drop(turn);
    match sent.answer() {
        Ok(InvokeResponseBody::Raw(bytes)) => assert_eq!(bytes, b"text\n"),
        other => panic!("the read failed: {other:?}"),
    }
}

#[test]
fn peek_buffer_content_returns_its_thread_while_its_work_waits() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let path = dir.path().join("a.md");
    std::fs::write(&path, "text\n").unwrap();
    let id = open(&app, &path);

    let turn = app.state::<AppState>().buffer_writes.turn(&id);
    let sent = dispatch(&window, "peek_buffer_content", json!({ "id": id }));
    sent.held();
    drop(turn);
    match sent.answer() {
        Ok(InvokeResponseBody::Raw(bytes)) => assert_eq!(bytes, b"text\n"),
        other => panic!("the read failed: {other:?}"),
    }
}

#[test]
fn save_buffer_content_returns_its_thread_while_its_work_waits() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let path = dir.path().join("a.md");
    std::fs::write(&path, "text\n").unwrap();
    let id = open(&app, &path);

    let turn = app.state::<AppState>().buffer_writes.turn(&id);
    let sent = dispatch_save(&window, &id, "saved\n");
    sent.held();
    drop(turn);
    assert!(sent.answer().is_ok());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "saved\n");
}

#[test]
fn save_buffer_changes_returns_its_thread_while_its_work_waits() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let path = dir.path().join("a.md");
    std::fs::write(&path, "text\n").unwrap();
    let id = open(&app, &path);
    let base = jotra_core::hash::comparison_digest_hex(b"text\n");

    let turn = app.state::<AppState>().buffer_writes.turn(&id);
    let sent = dispatch(
        &window,
        "save_buffer_changes",
        json!({ "id": id, "base": base, "changes": [[4, "saved"], 1], "length": 6 }),
    );
    sent.held();
    drop(turn);
    assert!(sent.answer().is_ok());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "saved\n");
}

#[test]
fn preview_force_render_returns_its_thread_while_its_work_waits() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let path = dir.path().join("a.md");
    std::fs::write(&path, "# Title\n").unwrap();
    let id = open(&app, &path);

    let turn = app
        .state::<AppState>()
        .preview_render_cache
        .render_ticket(&id)
        .wait();
    let sent = dispatch(
        &window,
        "preview_force_render",
        json!({
            "bufferId": id,
            "contentType": "markdown",
            "text": "# Title\n",
            "theme": "light",
            "zoom": 1.0,
        }),
    );
    sent.held();
    drop(turn);
    assert!(sent.answer().is_ok());
    assert!(app
        .state::<AppState>()
        .preview_render_cache
        .get(&id)
        .is_some());
}

#[test]
fn search_workspace_files_returns_its_thread_while_its_work_waits() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));

    let state = app.state::<AppState>();
    let index = state.workspace_index.write().expect("index");
    let sent = dispatch(&window, "search_workspace_files", json!({ "query": "a" }));
    sent.held();
    drop(index);
    assert!(sent.answer().is_ok());
}

#[test]
fn prompt_context_pack_returns_its_thread_while_its_work_waits() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let state = app.state::<AppState>();
    let notes_root = state.notes_root();
    std::fs::write(notes_root.join("Plan.md"), "# Plan\n").unwrap();

    let folder = state.notes_root.write().expect("folder");
    let sent = dispatch(
        &window,
        "prompt_context_pack",
        json!({
            "source": { "kind": "linked", "path": notes_root.join("Plan.md") },
            "live": [],
        }),
    );
    sent.held();
    drop(folder);
    assert!(sent.answer().is_ok());
}

#[test]
fn list_workspace_dir_returns_its_thread_while_its_work_waits() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let state = app.state::<AppState>();
    let folder = dir.path().join("workspace");
    std::fs::create_dir_all(&folder).unwrap();
    *state.workspace_root.lock().expect("root") = Some(folder.canonicalize().unwrap());

    let root = state.workspace_root.lock().expect("root");
    let sent = dispatch(
        &window,
        "list_workspace_dir",
        json!({ "dirPath": folder.canonicalize().unwrap() }),
    );
    sent.held();
    drop(root);
    assert!(sent.answer().is_ok());
}

#[test]
fn context_answer_returns_its_thread_while_its_work_waits() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    app.state::<jotra_tauri_lib::open_context::ContextAsks>()
        .hold("t-1", Instant::now());

    let state = app.state::<AppState>();
    let store = state.store.lock().expect("store");
    let sent = dispatch(
        &window,
        "context_answer",
        json!({
            "token": "t-1",
            "reply": { "buffer_id": "a-tab", "selections": [], "unsaved": false },
        }),
    );
    sent.held();
    drop(store);
    assert!(sent.answer().is_ok());
    assert_eq!(
        jotra_storage::open_context::take_answer(&state.jotra_dir, "t-1"),
        Some(jotra_core::open_context::OpenContext::nothing_open())
    );
}

#[test]
fn review_answer_returns_its_thread_while_its_work_waits() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    app.state::<jotra_tauri_lib::write_review::ReviewAsks>()
        .hold(
            "r-1",
            "Claude Code",
            jotra_core::write_review::REVIEW_WAIT,
            Instant::now(),
        );

    let state = app.state::<AppState>();
    let proposal = jotra_core::write_review::WriteProposal {
        program: "Claude Code".to_string(),
        path: "/notes/Plan.md".to_string(),
        change: jotra_core::write_review::ProposedChange::Create {
            after: "one\n".to_string(),
        },
    };
    jotra_storage::write_review::write_proposal(&state.jotra_dir, "r-1", &proposal)
        .expect("proposal");
    let config = state.config.lock().expect("config");
    let sent = dispatch(
        &window,
        "review_answer",
        json!({ "token": "r-1", "apply": true }),
    );
    sent.held();
    drop(config);
    assert!(sent.answer().is_ok());
    assert_eq!(
        jotra_storage::write_review::take_answer(&state.jotra_dir, "r-1"),
        Some(jotra_core::write_review::ReviewAnswer::Discard),
        "a program the settings do not hold is never applied"
    );
}

#[test]
fn move_archived_notes_returns_its_thread_while_its_work_waits() {
    let dir = TempDir::new().unwrap();
    let state = make_state(&dir);
    let archive = state.jotra_dir.join("archive");
    std::fs::create_dir_all(&archive).unwrap();
    std::fs::write(archive.join("Old.md"), "old\n").unwrap();
    let (app, window) = mock_app(state);

    let state = app.state::<AppState>();
    let store = state.store.lock().expect("store");
    let sent = dispatch(&window, "move_archived_notes", json!({}));
    sent.held();
    drop(store);
    assert!(sent.answer().is_ok());
}

/// Whether a file outside the notes folder may be read is asked of the open
/// tabs, which the store holds.
#[test]
fn chat_attached_sizes_returns_its_thread_while_its_work_waits() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let path = dir.path().join("a.md");
    std::fs::write(&path, "text\n").unwrap();
    open(&app, &path);

    let state = app.state::<AppState>();
    let store = state.store.lock().expect("store");
    let sent = dispatch(&window, "chat_attached_sizes", json!({ "paths": [path] }));
    sent.held();
    drop(store);
    assert!(sent.answer().is_ok());
}

/// The editor panes as the window sends them.
fn split_panes() -> Value {
    json!({
        "v": 1,
        "ratio": 0.25,
        "focused": "right",
        "right": ["c"],
        "both": ["b"],
        "active": { "left": "a", "right": "c" },
    })
}

/// Requires the dispatch to have returned before the command answered. Work
/// that waits for jotra.db gives up by itself, after as long as
/// [`Dispatched::held`] waits.
fn returned_before_the_answer(sent: &Dispatched) {
    sent.held();
    assert!(
        sent.answer_within(Duration::ZERO).is_none(),
        "the dispatch held its thread until the command's work gave up"
    );
}

#[test]
fn set_pane_layout_returns_its_thread_while_its_work_waits() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let state = app.state::<AppState>();

    let writer = open_database_for_maintenance(&state.jotra_dir.join("jotra.db"))
        .expect("a second connection");
    writer
        .execute_batch("BEGIN IMMEDIATE")
        .expect("the write lock");
    let sent = dispatch(
        &window,
        "set_pane_layout",
        json!({ "layout": split_panes() }),
    );
    returned_before_the_answer(&sent);
    writer.execute_batch("ROLLBACK").expect("the lock let go");
    assert!(sent.answer().is_ok());
    let kept = state.pane_layout.get().expect("a read");
    assert_eq!(serde_json::to_value(kept).expect("json"), split_panes());
}

/// The palette reads the counts while the write behind the last command can
/// still be waiting, on the connection both use.
#[test]
fn the_command_usage_commands_return_their_thread_while_a_write_waits() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let database = app.state::<AppState>().jotra_dir.join("jotra.db");

    let writer = open_database_for_maintenance(&database).expect("a second connection");
    writer
        .execute_batch("BEGIN IMMEDIATE")
        .expect("the write lock");
    let write = dispatch(
        &window,
        "record_command_uses",
        json!({ "uses": [{ "id": "palette.open", "count": 2, "last_used_ms": 10 }] }),
    );
    returned_before_the_answer(&write);
    yielding_to_writes(&writer, || writer.execute_batch(LONG_READ))
        .expect_err("the write never met the lock");
    let read = dispatch(&window, "get_command_usage", json!({}));
    returned_before_the_answer(&read);
    writer.execute_batch("ROLLBACK").expect("the lock let go");
    assert!(write.answer().is_ok());
    let Ok(InvokeResponseBody::Json(usage)) = read.answer() else {
        panic!("the read failed");
    };
    assert_eq!(
        serde_json::from_str::<Value>(&usage).expect("json")["palette.open"]["count"],
        2
    );
}

/// A statement that runs for seconds unless it is cut short.
const LONG_READ: &str = "WITH RECURSIVE n(i) AS
         (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 30000000)
     SELECT count(*) FROM n";

/// A page loaded again reads the panes while a write of the page before it can
/// still be waiting, on the connection both use.
#[test]
fn get_pane_layout_returns_its_thread_while_a_write_waits() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let database = app.state::<AppState>().jotra_dir.join("jotra.db");

    let writer = open_database_for_maintenance(&database).expect("a second connection");
    writer
        .execute_batch("BEGIN IMMEDIATE")
        .expect("the write lock");
    let write = dispatch(
        &window,
        "set_pane_layout",
        json!({ "layout": split_panes() }),
    );
    returned_before_the_answer(&write);
    // A refused write is what cuts this short, and it has the connection by then.
    yielding_to_writes(&writer, || writer.execute_batch(LONG_READ))
        .expect_err("the write never met the lock");
    let read = dispatch(&window, "get_pane_layout", json!({}));
    returned_before_the_answer(&read);
    writer.execute_batch("ROLLBACK").expect("the lock let go");
    assert!(write.answer().is_ok());
    let Ok(InvokeResponseBody::Json(panes)) = read.answer() else {
        panic!("the read failed");
    };
    assert_eq!(
        serde_json::from_str::<Value>(&panes).expect("json"),
        split_panes()
    );
}

/// What a key store answers: the key it holds, or why it was not opened.
type KeyAnswer = Result<Option<String>, String>;

fn a_key() -> KeyAnswer {
    Ok(Some("k".to_string()))
}

/// A key store that answers when the test does, as a locked keyring answers
/// once its password prompt is closed.
struct WaitingStore {
    asked: Sender<String>,
    answers: Mutex<Receiver<KeyAnswer>>,
}

impl WaitingStore {
    fn wait(&self, account: &str) -> KeyAnswer {
        let _ = self.asked.send(account.to_string());
        let answers = self.answers.lock().expect("answers");
        answers.recv().map_err(|error| error.to_string())?
    }
}

impl KeyStore for WaitingStore {
    fn get(&self, account: &str) -> KeyAnswer {
        self.wait(account)
    }

    fn set(&self, account: &str, _key: &str) -> Result<(), String> {
        self.wait(account).map(drop)
    }

    fn delete(&self, account: &str) -> Result<(), String> {
        self.wait(account).map(drop)
    }

    fn is_persistent(&self) -> bool {
        true
    }
}

/// An app whose keys are in a [`WaitingStore`], with the accounts the store was
/// asked for and the sender of its next answer.
///
/// Rewrite, Chat and Dictation are on, over two services the person allowed
/// that need a key, so a command that gets none sends nothing. Every provider on
/// this machine has a key saved.
fn app_with_a_locked_key(
    dir: &TempDir,
) -> (
    tauri::App<MockRuntime>,
    WebviewWindow<MockRuntime>,
    Receiver<String>,
    Sender<KeyAnswer>,
) {
    let state = make_state(dir);
    let mut config = state.config.lock().expect("config");
    for provider in PROVIDERS {
        config.ai.set_local_key(provider.id, true);
    }
    config.ai.provider = "groq".to_string();
    config.ai.model = "a-model".to_string();
    config.ai.consented_hosts = vec!["api.groq.com".to_string()];
    config.ai.rewrite.enabled = true;
    config.ai.chat.enabled = true;
    config.dictation = DictationConfig {
        enabled: true,
        engine: Some(DictationEngine::Api),
        provider: DictationProvider::OpenAi,
        consented_hosts: vec!["api.openai.com".to_string()],
        ..DictationConfig::default()
    };
    drop(config);
    let (app, window) = mock_app(state);
    let (asked, was_asked) = mpsc::channel();
    let (answer, answers) = mpsc::channel();
    app.manage(AiState::with_store(Box::new(WaitingStore {
        asked,
        answers: Mutex::new(answers),
    })));
    (app, window, was_asked, answer)
}

#[test]
fn ai_has_api_key_returns_its_thread_while_its_work_waits() {
    let dir = TempDir::new().unwrap();
    let (_app, window, was_asked, unlock) = app_with_a_locked_key(&dir);

    let sent = dispatch(&window, "ai_has_api_key", json!({ "provider": "jan" }));
    sent.held();
    assert_eq!(
        was_asked.recv_timeout(DISPATCH_PATIENCE).as_deref(),
        Ok("jan")
    );
    unlock.send(a_key()).expect("the read still waits");
    let Ok(InvokeResponseBody::Json(answer)) = sent.answer() else {
        panic!("the read failed");
    };
    assert_eq!(
        serde_json::from_str::<Value>(&answer).expect("json"),
        json!({ "is_set": true, "memory_only": false })
    );
}

/// Dictation keeps its keys in the same store, under names the provider table
/// does not list and config.toml can give as the provider.
#[test]
fn ai_has_api_key_asks_the_store_about_listed_providers_only() {
    let dir = TempDir::new().unwrap();
    let (app, window, was_asked, _unlock) = app_with_a_locked_key(&dir);
    let account = {
        let state = app.state::<AppState>();
        let config = state.config.lock().expect("config");
        own_account(&config.dictation).expect("the account of Dictation's key")
    };

    let sent = dispatch(&window, "ai_has_api_key", json!({ "provider": account }));
    let answer = sent.answer_within(ANSWER_PATIENCE);
    assert_eq!(was_asked.try_recv().ok(), None, "the store was asked");
    let Some(Ok(InvokeResponseBody::Json(answer))) = answer else {
        panic!("the read failed");
    };
    assert_eq!(
        serde_json::from_str::<Value>(&answer).expect("json"),
        json!({ "is_set": false, "memory_only": false })
    );
}

/// A provider on this machine that is not running, so what is sent to it is
/// refused at once and reaches nobody.
fn a_provider_that_is_not_running() -> &'static str {
    let is_closed = |port| TcpStream::connect(("127.0.0.1", port)).is_err();
    PROVIDERS
        .iter()
        .find(|provider| provider.probe_port.is_some_and(is_closed))
        .expect("a provider on this machine that is not running")
        .id
}

fn rewrite_of(request_id: &str) -> Value {
    json!({
        "requestId": request_id,
        "action": "proofread",
        "text": "words",
        "customInstruction": null,
    })
}

/// Every command that asks the key store, turned down each time, so none finds
/// a key and nothing leaves this machine. The two that save a key come last: one
/// the store does not take is kept in memory.
#[test]
fn a_command_waiting_for_the_key_store_leaves_the_worker_free() {
    let dir = TempDir::new().unwrap();
    let (app, window, was_asked, unlock) = app_with_a_locked_key(&dir);
    let state = app.state::<AppState>();
    let path = dir.path().join("a.md");
    std::fs::write(&path, "text\n").unwrap();
    let id = open(&app, &path);
    let conversation = ChatStore::new(&state.jotra_dir)
        .create("groq", "a-model")
        .expect("a conversation");
    let message = json!({
        "conversationId": conversation.id,
        "text": "words",
        "contextPaths": [],
        "truncateTo": null,
        "requestId": "r-2",
    });

    let local = a_provider_that_is_not_running();
    let mut held = Vec::new();
    for (command, args) in [
        ("ai_has_api_key", json!({ "provider": "groq" })),
        ("ai_endpoint_state", json!({})),
        ("ai_consent_host", json!({})),
        ("ai_check_connection", json!({})),
        ("ai_list_models", json!({})),
        ("ai_rewrite", rewrite_of("r-1")),
        ("chat_state", json!({})),
        ("chat_send", message),
        ("dictation_endpoint_state", json!({})),
        ("dictation_consent_host", json!({})),
        ("dictation_start", json!({ "onEvent": "__CHANNEL__:1" })),
        ("ai_clear_api_key", json!({ "provider": "groq" })),
        (
            "dictation_clear_key",
            json!({ "provider": "openai", "baseUrl": "" }),
        ),
        ("ai_set_api_key", json!({ "provider": "groq", "key": "k" })),
        (
            "dictation_set_key",
            json!({ "provider": "openai", "baseUrl": "", "key": "k" }),
        ),
    ] {
        // A list is asked for without a key too, so that one stays on this machine.
        let provider = match command {
            "ai_list_models" => local,
            _ => "groq",
        };
        state.config.lock().expect("config").ai.provider = provider.to_string();
        let waiting = dispatch(&window, command, args);
        waiting.held();
        assert!(
            was_asked.recv_timeout(DISPATCH_PATIENCE).is_ok(),
            "{command} did not ask the key store"
        );
        let other = dispatch(&window, "read_buffer_content", json!({ "id": id }));
        if other.answer_within(ANSWER_PATIENCE).is_none() {
            held.push(command);
        }
        unlock
            .send(Err("the keyring is locked".to_string()))
            .expect("the store still waits");
        let _ = waiting.answer();
    }
    assert!(
        held.is_empty(),
        "held the only worker while waiting for the key store: {held:?}"
    );
}

#[test]
fn a_rewrite_cancelled_while_the_key_store_waits_is_not_sent() {
    let dir = TempDir::new().unwrap();
    let (app, window, was_asked, unlock) = app_with_a_locked_key(&dir);
    let local = a_provider_that_is_not_running();
    let state = app.state::<AppState>();
    state.config.lock().expect("config").ai.provider = local.to_string();
    let (frame, frames) = mpsc::channel();
    app.listen("jotra://ai-rewrite", move |event| {
        let _ = frame.send(event.payload().to_string());
    });

    let cancelled = dispatch(&window, "ai_rewrite", rewrite_of("cancelled"));
    assert_eq!(
        was_asked.recv_timeout(DISPATCH_PATIENCE).as_deref(),
        Ok(local)
    );
    app.state::<AiState>().cancel_rewrite("cancelled");
    unlock.send(a_key()).expect("the read still waits");
    assert!(cancelled.answer().is_ok());

    // A rewrite that is sent always ends with a frame, here of its refusal, and
    // the cancelled one's would come first.
    let sent = dispatch(&window, "ai_rewrite", rewrite_of("sent"));
    assert!(sent.answer().is_ok());
    let first = frames
        .recv_timeout(Duration::from_secs(60))
        .expect("a frame of the rewrite that was sent");
    assert!(first.contains("\"sent\""), "{first}");
}

/// Saves of one note land in the order they took their places, even when all
/// of them are waiting on an earlier write of the note when they arrive.
#[test]
fn saves_to_one_note_land_in_the_order_they_took_their_places() {
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let path = dir.path().join("a.md");
    std::fs::write(&path, "start\n").unwrap();
    let id = open(&app, &path);
    let state = app.state::<AppState>();

    let earlier = state.buffer_writes.turn(&id);
    let mut sent = Vec::new();
    for (n, text) in ["one\n", "two\n", "three\n"].into_iter().enumerate() {
        sent.push(dispatch_save(&window, &id, text));
        let deadline = Instant::now() + DISPATCH_PATIENCE;
        while state.buffer_writes.outstanding(&id) < n as u64 + 2 {
            assert!(Instant::now() < deadline, "save {n} never took its place");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    drop(earlier);

    for save in &sent {
        assert!(save.answer().is_ok());
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "three\n");
    assert_eq!(state.buffer_writes.outstanding(&id), 0);
}

fn millis(duration: Duration) -> u128 {
    duration.as_millis()
}

#[test]
fn shell_budget_of_open_read_and_save_at_300_mb() {
    if !perf_gate() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let path = dir.path().join("big.log");
    write_log(&path, 300 * MB);
    let canonical = authorize(&app, &path);

    let start = Instant::now();
    let sent = dispatch(&window, "open_file_confirmed", json!({ "path": canonical }));
    let open_held = sent.held();
    let id = opened_id(sent.answer());
    let open_work = start.elapsed();

    let start = Instant::now();
    let sent = dispatch(&window, "read_buffer_content", json!({ "id": id }));
    let read_held = sent.held();
    let Ok(InvokeResponseBody::Raw(bytes)) = sent.answer() else {
        panic!("the read failed");
    };
    let read_work = start.elapsed();

    let mut text = String::from_utf8(bytes).expect("utf-8");
    text.replace_range(0..1, "3");
    let start = Instant::now();
    let sent = dispatch_save(&window, &id, &text);
    let save_held = sent.held();
    let Ok(InvokeResponseBody::Json(digest)) = sent.answer() else {
        panic!("the save failed");
    };
    let save_work = start.elapsed();

    let base: String = serde_json::from_str(&digest).expect("a digest");
    let start = Instant::now();
    let sent = dispatch(
        &window,
        "save_buffer_changes",
        json!({ "id": id, "base": base, "changes": [[1, "4"], text.len() - 1], "length": text.len() }),
    );
    let changes_held = sent.held();
    sent.answer().expect("changes");
    let changes_work = start.elapsed();

    eprintln!(
        "shell budget at 300 MB (held / work): open_file_confirmed {} / {} ms, read_buffer_content {} / {} ms, save_buffer_content {} / {} ms, save_buffer_changes {} / {} ms",
        millis(open_held),
        millis(open_work),
        millis(read_held),
        millis(read_work),
        millis(save_held),
        millis(save_work),
        millis(changes_held),
        millis(changes_work)
    );
    for (command, held) in [
        ("open_file_confirmed", open_held),
        ("read_buffer_content", read_held),
        ("save_buffer_content", save_held),
        ("save_buffer_changes", changes_held),
    ] {
        assert!(
            millis(held) <= SHELL_BUDGET_MS,
            "{command} held its thread {} ms (budget {SHELL_BUDGET_MS} ms)",
            millis(held)
        );
    }
}

#[test]
fn shell_budget_of_preview_render_of_a_long_note() {
    if !perf_gate() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let state = app.state::<AppState>();
    let notes_root = state.notes_root();
    for n in 0..200 {
        std::fs::write(notes_root.join(format!("Note {n}.md")), "# A note\n").unwrap();
    }
    state
        .notes_index
        .reconcile(&notes_root, &|| false, &|_| false)
        .expect("reconcile");
    let path = notes_root.join("Long.md");
    let mut text = String::new();
    let mut links = 0;
    while text.len() < 5 * MB {
        text.push_str("## Section\n\nA paragraph that links to ");
        text.push_str(&format!("[[Note {}]]", links % 200));
        text.push_str(" and goes on with ordinary words for a while.\n\n");
        links += 1;
    }
    std::fs::write(&path, &text).unwrap();
    let id = open(&app, &path);

    let start = Instant::now();
    let sent = dispatch(
        &window,
        "preview_force_render",
        json!({
            "bufferId": id,
            "contentType": "markdown",
            "text": text,
            "theme": "light",
            "zoom": 1.0,
        }),
    );
    let held = sent.held();
    sent.answer().expect("render");
    let work = start.elapsed();
    eprintln!(
        "shell budget: preview_force_render of 5 MB with {links} wikilinks (held / work) {} / {} ms",
        millis(held),
        millis(work)
    );
    assert!(millis(held) <= SHELL_BUDGET_MS);
}

#[test]
fn shell_budget_of_search_workspace_files_over_200k_files() {
    if !perf_gate() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let root = dir.path().join("workspace");
    for folder in 0..400 {
        let sub = root.join(format!("module-{folder}"));
        std::fs::create_dir_all(&sub).unwrap();
        for file in 0..500 {
            std::fs::write(sub.join(format!("source_file_{file}.rs")), b"").unwrap();
        }
    }
    let state = app.state::<AppState>();
    state
        .workspace_index
        .write()
        .expect("index")
        .set_root(Some(root));
    jotra_tauri_lib::workspace_index::rebuild_blocking(&state.workspace_index);
    let file_count = state
        .workspace_index
        .read()
        .expect("index")
        .status()
        .file_count;
    assert_eq!(file_count, 200_000);

    let mut slowest_held = Duration::ZERO;
    let mut slowest_work = Duration::ZERO;
    for query in ["s", "so", "sou", "sour", "source_f", "source_file_42"] {
        let start = Instant::now();
        let sent = dispatch(&window, "search_workspace_files", json!({ "query": query }));
        slowest_held = slowest_held.max(sent.held());
        sent.answer().expect("search");
        slowest_work = slowest_work.max(start.elapsed());
    }
    eprintln!(
        "shell budget: search_workspace_files over 200k files, slowest keystroke (held / work) {} / {} ms",
        millis(slowest_held),
        millis(slowest_work)
    );
    assert!(millis(slowest_held) <= SHELL_BUDGET_MS);
}

#[test]
fn shell_budget_of_prompt_context_pack_of_a_hundred_files() {
    if !perf_gate() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let state = app.state::<AppState>();
    let notes_root = state.notes_root();
    let body = "A line of an ordinary file, long enough to count.\n".repeat(800);
    let mut links = String::new();
    for n in 0..99 {
        std::fs::write(notes_root.join(format!("Part {n}.md")), &body).unwrap();
        links.push_str(&format!("[[Part {n}]]\n"));
    }
    std::fs::write(notes_root.join("Index.md"), &links).unwrap();
    state
        .notes_index
        .reconcile(&notes_root, &|| false, &|_| false)
        .expect("reconcile");

    let start = Instant::now();
    let sent = dispatch(
        &window,
        "prompt_context_pack",
        json!({
            "source": { "kind": "linked", "path": notes_root.join("Index.md") },
            "live": [],
        }),
    );
    let held = sent.held();
    sent.answer().expect("pack");
    let work = start.elapsed();
    eprintln!(
        "shell budget: prompt_context_pack of 100 files (held / work) {} / {} ms",
        millis(held),
        millis(work)
    );
    assert!(millis(held) <= SHELL_BUDGET_MS);
}

#[test]
fn shell_budget_of_ai_has_api_key_behind_a_locked_key_store() {
    if !perf_gate() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let (_app, window, _was_asked, unlock) = app_with_a_locked_key(&dir);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        let _ = unlock.send(a_key());
    });

    let start = Instant::now();
    let sent = dispatch(&window, "ai_has_api_key", json!({ "provider": "jan" }));
    let held = sent.held();
    sent.answer().expect("key state");
    let work = start.elapsed();
    eprintln!(
        "shell budget: ai_has_api_key behind a key store locked for 500 ms (held / work) {} / {} ms",
        millis(held),
        millis(work)
    );
    assert!(millis(held) <= SHELL_BUDGET_MS);
}

#[test]
fn shell_budget_of_list_workspace_dir_of_twenty_thousand_entries() {
    if !perf_gate() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let (app, window) = mock_app(make_state(&dir));
    let folder = dir.path().join("workspace").join("node_modules_sized");
    std::fs::create_dir_all(&folder).unwrap();
    for n in 0..20_000 {
        std::fs::write(folder.join(format!("entry-{n:05}.js")), b"").unwrap();
    }
    let root = dir.path().join("workspace").canonicalize().unwrap();
    *app.state::<AppState>().workspace_root.lock().expect("root") = Some(root.clone());

    let start = Instant::now();
    let sent = dispatch(
        &window,
        "list_workspace_dir",
        json!({ "dirPath": root.join("node_modules_sized") }),
    );
    let held = sent.held();
    sent.answer().expect("listing");
    let work = start.elapsed();
    eprintln!(
        "shell budget: list_workspace_dir of 20,000 entries (held / work) {} / {} ms",
        millis(held),
        millis(work)
    );
    assert!(millis(held) <= SHELL_BUDGET_MS);
}
