//! The verbs that run on the note host, and the opens that go to the running
//! app, driven through the built `jotra` binary.
//!
//! No test here starts the app. An open that would go through the operating
//! system is never asked for; an open carrying a line or a wait finds the data
//! folder held by the test, which plays the running app: it takes the request
//! from the folder and answers the wait.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use jotra_cli::PIPE_FIRST_BYTE_WAIT;
use jotra_core::instance::OpenRequest;
use jotra_core::rewrite_order::{RewriteAnswer, RewriteOrder};
use jotra_storage::database::connection::open_database;
use jotra_storage::database::migrations::run_migrations;
use jotra_storage::instance::{acquire, release_wait, take_requests};
use jotra_storage::note_history::NoteHistoryStore;
use jotra_storage::{notes_index, rewrite_order};
use serde_json::Value;
use tempfile::TempDir;

mod support;
use support::shut_stream;

/// A data folder whose config names the notes folder, so the notes folder is
/// the app's and a write keeps a version in the app's store.
struct Fixture {
    _dir: TempDir,
    data: PathBuf,
    notes: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        let data = dir.path().join("data");
        let notes = dir.path().join("notes");
        std::fs::create_dir_all(&data).expect("data");
        std::fs::create_dir_all(notes.join("projects")).expect("notes");
        std::fs::write(
            data.join("config.toml"),
            format!("[notes]\nroot = {:?}\n", notes.to_string_lossy()),
        )
        .expect("config");
        std::fs::write(notes.join("Plan.txt"), "launch the site\nthen the app\n").expect("plan");
        std::fs::write(
            notes.join("projects").join("Ideas.md"),
            "# Ideas\nlaunch party\n",
        )
        .expect("ideas");
        Self {
            _dir: dir,
            data,
            notes,
        }
    }

    fn indexed(self) -> Self {
        let conn = open_database(&self.data.join("jotra.db")).expect("db");
        run_migrations(&conn).expect("migrations");
        notes_index::reconcile(&conn, &self.notes, &|| false, &|_: &Path| false)
            .expect("reconcile");
        self
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_jotra"));
        command
            .args(args)
            .env_remove("JOTRA_GUI_BIN")
            .env("JOTRA_DATA_DIR", &self.data)
            .env("JOTRA_NOTES_DIR", &self.notes)
            .current_dir(&self.notes);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run jotra")
    }

    fn piped(&self, args: &[&str], input: &str) -> Output {
        let mut command = self.command(args);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("run jotra");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes())
            .expect("write stdin");
        child.wait_with_output().expect("wait for jotra")
    }

    /// The folder as the host resolves it, which is how every path it hands
    /// back is spelled.
    fn resolved(&self) -> PathBuf {
        std::fs::canonicalize(&self.notes).expect("canonical notes")
    }
}

/// A path resolved, so the path the command sends and the one the test builds
/// compare as one file however each is spelled.
fn canonical(path: impl AsRef<Path>) -> PathBuf {
    std::fs::canonicalize(path).expect("canonical path")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout is text")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("stderr is text")
}

fn code(output: &Output) -> i32 {
    output.status.code().expect("an exit code")
}

fn json(output: &Output) -> Value {
    serde_json::from_str(&stdout(output))
        .unwrap_or_else(|_| panic!("one JSON document: {}", stdout(output)))
}

/// A file on a disk with no room left.
#[cfg(target_os = "linux")]
fn full_disk() -> Stdio {
    let full = std::fs::File::options().write(true).open("/dev/full");
    full.expect("/dev/full").into()
}

/// What stderr says of a text one of [`UNWRITABLE`] did not take.
const NOT_WRITTEN: &str = "jotra: the output could not be written: ";

/// The streams of this system that take no text.
#[cfg(target_os = "linux")]
const UNWRITABLE: &[fn() -> Stdio] = &[shut_stream, full_disk];
#[cfg(not(target_os = "linux"))]
const UNWRITABLE: &[fn() -> Stdio] = &[shut_stream];

/// The test playing the running app, on a thread of its own.
struct RunningApp<T> {
    command_ended: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<Option<T>>,
}

impl<T> RunningApp<T> {
    /// What the app took, asked for once the command has ended; fails with
    /// `missing` when nothing came.
    fn took(self, missing: &str) -> T {
        self.command_ended.store(true, Ordering::SeqCst);
        self.thread.join().expect("app").expect(missing)
    }

    /// Whether nothing came, asked for once the command has ended.
    fn heard_nothing(self) -> bool {
        self.command_ended.store(true, Ordering::SeqCst);
        self.thread.join().expect("app").is_none()
    }

    /// [`Self::took`] from `child`, while it still runs.
    fn took_from(self, child: &mut Child, missing: &str) -> T {
        while !self.thread.is_finished() && child.try_wait().expect("poll jotra").is_none() {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.took(missing)
    }
}

/// Said when a command ended and the app playing along heard nothing of it.
const NO_REQUEST: &str = "the command ended without sending a request";
const NO_REWRITE: &str = "the command ended without asking for a rewrite";

/// Plays the running app: hands the first request that arrives to `answer` and
/// keeps what it returns. It looks until a request arrives or the command has
/// ended, however long the command takes to start.
fn running_app<T: Send + 'static>(
    data: &Path,
    answer: impl FnOnce(&Path, OpenRequest) -> T + Send + 'static,
) -> RunningApp<T> {
    let data = data.to_path_buf();
    let command_ended = Arc::new(AtomicBool::new(false));
    let ended = Arc::clone(&command_ended);
    let thread = std::thread::spawn(move || loop {
        let last_look = ended.load(Ordering::SeqCst);
        if let Some(request) = take_requests(&data).into_iter().next() {
            return Some(answer(&data, request));
        }
        if last_look {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    });
    RunningApp {
        command_ended,
        thread,
    }
}

/// Plays the running app for one rewrite: holds its file for the text, takes
/// the text, leaves what `answer` makes of it, and keeps what it was asked.
fn rewriting_app(
    data: &Path,
    answer: impl FnOnce(&RewriteOrder) -> RewriteAnswer + Send + 'static,
) -> RunningApp<RewriteOrder> {
    running_app(data, move |data, request| {
        let token = request.rewrite.expect("a rewrite ask").token;
        let _working = rewrite_order::hold_app(data, &token).expect("held");
        let order = rewrite_order::take_order(data, &token).expect("order");
        rewrite_order::write_answer(data, &token, &answer(&order)).expect("answer");
        order
    })
}

fn rewritten(text: &str) -> RewriteAnswer {
    RewriteAnswer::Rewritten {
        text: text.to_string(),
    }
}

// ------------------------------------------------------------------ search

#[test]
fn search_lists_the_files_that_match_with_their_lines() {
    let fixture = Fixture::new().indexed();
    let output = fixture.run(&["search", "launch", "--json"]);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["query"], "launch");
    let hits = document["hits"].as_array().expect("hits");
    let paths: Vec<&str> = hits
        .iter()
        .map(|hit| hit["path"].as_str().expect("path"))
        .collect();
    assert!(
        paths.iter().any(|path| path.ends_with("Plan.txt")),
        "{paths:?}"
    );
    assert!(
        paths.iter().any(|path| path.ends_with("Ideas.md")),
        "{paths:?}"
    );

    let plain = fixture.run(&["search", "launch", "--limit", "1"]);
    assert_eq!(code(&plain), 0);
    assert_eq!(stdout(&plain).lines().count(), 1);
    assert_eq!(
        stdout(&plain).lines().next().unwrap().split('\t').count(),
        3
    );
}

#[test]
fn search_with_no_index_says_why_and_exits_one() {
    let fixture = Fixture::new();
    let output = fixture.run(&["search", "launch", "--json"]);
    assert_eq!(code(&output), 1);
    assert!(
        stderr(&output).contains("there is no index"),
        "{}",
        stderr(&output)
    );
    assert!(
        stderr(&output).contains("Open Jotra once to build it."),
        "{}",
        stderr(&output)
    );
    assert!(stdout(&output).is_empty());
}

// --------------------------------------------------------------------- cat

#[test]
fn cat_prints_the_text_as_written() {
    let fixture = Fixture::new();
    let output = fixture.run(&["cat", "Plan"]);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    assert_eq!(stdout(&output), "launch the site\nthen the app\n");

    let output = fixture.run(&["cat", "Plan.txt", "--json"]);
    let document = json(&output);
    assert_eq!(document["text"], "launch the site\nthen the app\n");
    assert_eq!(document["bytes"], 29);
    assert_eq!(document["hash"].as_str().expect("hash").len(), 64);
    assert!(document["note"]
        .as_str()
        .expect("note")
        .ends_with("Plan.txt"));
}

#[test]
fn cat_refuses_a_file_outside_the_folder_and_a_missing_one() {
    let fixture = Fixture::new();
    let outside = fixture.data.join("config.toml");
    let output = fixture.run(&["cat", &outside.to_string_lossy()]);
    assert_eq!(code(&output), 1);
    assert!(
        stderr(&output).contains("is not in your folder"),
        "{}",
        stderr(&output)
    );

    let output = fixture.run(&["cat", "Nowhere", "--json"]);
    assert_eq!(code(&output), 1);
    assert!(stdout(&output).is_empty());
}

// ---------------------------------------------------------------------- ls

#[test]
fn ls_lists_every_file_or_one_folder_in_path_order() {
    let fixture = Fixture::new();
    let output = fixture.run(&["ls", "--json"]);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let document = json(&output);
    let notes = document["notes"].as_array().expect("notes");
    let names: Vec<&str> = notes
        .iter()
        .map(|note| note["name"].as_str().expect("name"))
        .collect();
    assert_eq!(names, vec!["Plan.txt", "Ideas"]);
    assert_eq!(notes[0]["bytes"], 29);

    let output = fixture.run(&["ls", "projects/"]);
    assert_eq!(code(&output), 0);
    let text = stdout(&output);
    let records: Vec<&str> = text.lines().collect();
    assert_eq!(records.len(), 1);
    assert!(records[0].contains("Ideas.md\tIdeas\t"), "{}", records[0]);
}

// ------------------------------------------------------------------ append

#[test]
fn append_adds_piped_text_through_the_guard_and_keeps_a_version() {
    let fixture = Fixture::new();
    let output = fixture.piped(&["append", "Plan.txt", "--json"], "hi\n");
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["changed"], true);
    assert_eq!(document["version_kept"], true);
    assert_eq!(
        std::fs::read_to_string(fixture.notes.join("Plan.txt")).expect("read"),
        "launch the site\nthen the app\nhi\n"
    );

    let store = NoteHistoryStore::open(&fixture.data).expect("store");
    store.set_notes_root(fixture.resolved());
    let key = store
        .key_for(&fixture.resolved().join("Plan.txt"))
        .expect("key");
    let kept: Vec<Vec<u8>> = store
        .versions(&key)
        .expect("versions")
        .into_iter()
        .map(|entry| store.content(entry.id).expect("content"))
        .collect();
    assert!(
        kept.contains(&b"launch the site\nthen the app\n".to_vec()),
        "{kept:?}"
    );
}

#[test]
fn append_to_a_name_nothing_has_creates_it() {
    let fixture = Fixture::new();
    let output = fixture.piped(&["append", "Log"], "first line\n");
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    assert!(
        stdout(&output).trim_end().ends_with("Log.txt"),
        "{}",
        stdout(&output)
    );
    assert_eq!(
        std::fs::read_to_string(fixture.notes.join("Log.txt")).expect("read"),
        "first line\n"
    );

    let output = fixture.piped(&["append", "Journal", "--json"], "first line\n");
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["changed"], true);
    assert_eq!(document["version_kept"], false);
}

#[test]
fn append_outside_the_app_folder_answers_that_no_version_was_kept() {
    let fixture = Fixture::new();
    let elsewhere = fixture.notes.parent().expect("parent").join("elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("elsewhere");
    std::fs::write(elsewhere.join("Log.txt"), "first\n").expect("log");
    let mut child = fixture
        .command(&["append", "Log.txt", "--json"])
        .env("JOTRA_NOTES_DIR", &elsewhere)
        .current_dir(&elsewhere)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run jotra");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"second\n")
        .expect("write stdin");
    let output = child.wait_with_output().expect("wait for jotra");
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["changed"], true);
    assert_eq!(document["version_kept"], false);
    assert_eq!(
        std::fs::read_to_string(elsewhere.join("Log.txt")).expect("read"),
        "first\nsecond\n"
    );
}

#[test]
fn blank_text_appended_to_a_name_nothing_has_creates_nothing() {
    let fixture = Fixture::new();
    for blank in ["", "   ", "\n\n", " \t\r\n  \n"] {
        let output = fixture.piped(&["append", "Log", "--json"], blank);
        assert_eq!(code(&output), 0, "{blank:?}: {}", stderr(&output));
        let document = json(&output);
        assert_eq!(document["changed"], false, "{blank:?}");
        assert_eq!(document["version_kept"], false, "{blank:?}");
        assert_eq!(document["bytes"], 0, "{blank:?}");
        assert!(
            document["note"]
                .as_str()
                .expect("note")
                .ends_with("Log.txt"),
            "{blank:?}: {document}"
        );
        assert!(!fixture.notes.join("Log.txt").exists(), "{blank:?}");
    }

    let output = fixture.piped(&["append", "Log"], "  \n");
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    assert!(!fixture.notes.join("Log.txt").exists());

    let existing = fixture.piped(&["append", "Plan.txt", "--json"], " \n\n");
    assert_eq!(json(&existing)["changed"], false);
    assert_eq!(
        std::fs::read_to_string(fixture.notes.join("Plan.txt")).expect("read"),
        "launch the site\nthen the app\n"
    );
}

#[test]
fn append_with_nothing_piped_is_a_usage_error() {
    let fixture = Fixture::new();
    let output = fixture.run(&["append", "Plan.txt"]);
    assert_eq!(code(&output), 2);
    assert!(
        stderr(&output).contains("nothing is piped"),
        "{}",
        stderr(&output)
    );
    assert_eq!(
        std::fs::read_to_string(fixture.notes.join("Plan.txt")).expect("read"),
        "launch the site\nthen the app\n"
    );
}

// -------------------------------------------------------------------- today

#[test]
fn today_mints_the_days_file_and_appends_to_it_without_opening() {
    let fixture = Fixture::new();
    let output = fixture.run(&["today", "--no-open", "--json"]);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["created"], true);
    assert_eq!(document["version_kept"], false);
    let note = PathBuf::from(document["note"].as_str().expect("note"));
    let name = note
        .file_name()
        .expect("name")
        .to_string_lossy()
        .into_owned();
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    assert_eq!(name, format!("{today}.txt"));

    let output = fixture.piped(&["today", "--append", "--no-open", "--json"], "- milk\n");
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["created"], false);
    assert_eq!(document["changed"], true);
    assert_eq!(document["version_kept"], true);
    assert_eq!(std::fs::read_to_string(&note).expect("read"), "- milk\n");
}

// --------------------------------------------------------------------- new

#[test]
fn new_holds_piped_text() {
    let fixture = Fixture::new();
    let output = fixture.piped(&["new", "Groceries", "--json"], "eggs\n");
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let note = PathBuf::from(json(&output)["note"].as_str().expect("note"));
    assert_eq!(std::fs::read_to_string(note).expect("read"), "eggs\n");
}

// -------------------------------------------------------- opening in the app

#[test]
fn open_by_name_at_a_line_hands_the_running_app_the_line() {
    let fixture = Fixture::new();
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    let app = running_app(&fixture.data, |_, request| request);
    let output = fixture.run(&["open", "Plan:2", "--json"]);
    let request = app.took(NO_REQUEST);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["line"], 2);
    let note = document["note"].as_str().expect("note").to_string();
    assert!(note.ends_with("Plan.txt"), "{note}");
    assert_eq!(request.paths, vec![note.clone()]);
    assert_eq!(request.lines.get(&note), Some(&2));
    assert_eq!(request.wait, None);
}

#[test]
fn open_of_a_name_nothing_has_exits_one_and_opens_nothing() {
    let fixture = Fixture::new();
    let output = fixture.run(&["open", "Nowhere:3", "--json"]);
    assert_eq!(code(&output), 1);
    assert!(stdout(&output).is_empty());
    assert!(take_requests(&fixture.data).is_empty());
}

#[test]
fn a_path_ending_in_a_line_opens_there() {
    let fixture = Fixture::new();
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    let app = running_app(&fixture.data, |_, request| request);
    let output = fixture.run(&["Plan.txt:2"]);
    let request = app.took(NO_REQUEST);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let [sent] = request.paths.as_slice() else {
        panic!("one path: {:?}", request.paths);
    };
    // Joined to the working folder as the command reads it: resolved on macOS
    // (`/private/var` for `/var`), as given on Windows (a `RUNNER~1` short name).
    assert!(Path::new(sent).is_absolute(), "{sent}");
    assert_eq!(canonical(sent), canonical(fixture.notes.join("Plan.txt")));
    assert_eq!(request.lines.get(sent), Some(&2));
}

/// `open` names the app and not one of its running copies, so with the
/// variable set the app on that folder is reached through its requests alone.
/// The command gets no PATH to find `open` on: a launch fails the test and
/// starts nothing.
#[cfg(target_os = "macos")]
#[test]
fn every_open_goes_to_the_app_on_the_folder_the_variable_names() {
    let fixture = Fixture::new();
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    for (args, opened) in [
        (&["Plan.txt"][..], Some("Plan.txt")),
        (&["projects"], Some("projects")),
        (&[], None),
    ] {
        let app = running_app(&fixture.data, |_, request| request);
        let output = fixture
            .command(args)
            .env("PATH", "")
            .output()
            .expect("run jotra");
        let request = app.took(NO_REQUEST);
        assert_eq!(code(&output), 0, "{args:?}: {}", stderr(&output));
        let sent: Vec<PathBuf> = request.paths.iter().map(canonical).collect();
        let named: Vec<PathBuf> = opened
            .iter()
            .map(|name| canonical(fixture.notes.join(name)))
            .collect();
        assert_eq!(sent, named, "{args:?}");
    }
}

#[test]
fn a_path_with_nothing_at_it_is_named_and_exits_one() {
    let fixture = Fixture::new();
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    for args in [
        &["Missing.txt"][..],
        &["Plan.txt", "Missing.txt"],
        &["Missing.txt:3"],
        &["--wait", "Missing.txt"],
    ] {
        let app = running_app(&fixture.data, |data, request| {
            if let Some(token) = request.wait_token() {
                release_wait(data, token);
            }
        });
        // No `open` to find, and a file that is no program as the app's: a
        // launch fails the test and starts nothing.
        let output = fixture
            .command(args)
            .env("PATH", "")
            .env("JOTRA_GUI_BIN", fixture.notes.join("Plan.txt"))
            .output()
            .expect("run jotra");
        assert!(app.heard_nothing(), "{args:?}: a request was sent");
        assert_eq!(code(&output), 1, "{args:?}: {}", stderr(&output));
        assert!(
            stderr(&output).contains("Missing.txt cannot be opened: "),
            "{args:?}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn wait_returns_when_the_tab_closes() {
    let fixture = Fixture::new();
    std::fs::write(fixture.notes.join("COMMIT_EDITMSG"), "\n").expect("message");
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    let app = running_app(&fixture.data, |data, request| {
        std::thread::sleep(Duration::from_millis(300));
        release_wait(data, request.wait_token().expect("a wait token"));
        request
    });
    let started = Instant::now();
    let output = fixture.run(&["--wait", "COMMIT_EDITMSG"]);
    let request = app.took(NO_REQUEST);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    assert!(request.wait_token().is_some());
    let [sent] = request.paths.as_slice() else {
        panic!("one path: {:?}", request.paths);
    };
    assert!(Path::new(sent).is_absolute(), "{sent}");
    assert_eq!(
        canonical(sent),
        canonical(fixture.notes.join("COMMIT_EDITMSG"))
    );
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "returned before the tab closed"
    );
}

#[test]
fn wait_returns_when_the_app_ends() {
    let fixture = Fixture::new();
    std::fs::write(fixture.notes.join("COMMIT_EDITMSG"), "\n").expect("message");
    let held = acquire(&fixture.data).expect("the test plays the running app");
    let app = running_app(&fixture.data, |_, _| ());
    let mut child = fixture
        .command(&["--wait", "COMMIT_EDITMSG"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run jotra");
    app.took_from(&mut child, NO_REQUEST);
    std::thread::sleep(Duration::from_millis(200));
    drop(held);
    let output = child.wait_with_output().expect("wait");
    assert_eq!(code(&output), 0, "{}", stderr(&output));
}

#[test]
fn wait_on_a_folder_is_a_usage_error() {
    let fixture = Fixture::new();
    let output = fixture.run(&["--wait", "projects"]);
    assert_eq!(code(&output), 2);
}

#[test]
fn no_open_saves_piped_text_and_prints_where() {
    let fixture = Fixture::new();
    let output = fixture.piped(&["--no-open", "--title", "build log"], "ok\n");
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let path = PathBuf::from(stdout(&output).trim_end());
    assert_eq!(path.file_name().expect("name"), "build log.txt");
    assert_eq!(std::fs::read_to_string(path).expect("read"), "ok\n");

    let given = fixture.run(&["--no-open", "Plan.txt"]);
    assert_eq!(code(&given), 2);
}

#[test]
fn a_saved_file_whose_path_cannot_be_printed_exits_one() {
    let fixture = Fixture::new();
    for stdout in UNWRITABLE {
        let mut child = fixture
            .command(&["--no-open", "--title", "build log"])
            .stdin(Stdio::piped())
            .stdout(stdout())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run jotra");
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(b"ok\n").expect("write stdin");
        drop(stdin);
        let output = child.wait_with_output().expect("wait for jotra");
        assert_eq!(code(&output), 1, "{}", stderr(&output));
        assert!(
            stderr(&output).starts_with(NOT_WRITTEN),
            "{}",
            stderr(&output)
        );
    }
    assert!(fixture.notes.join("build log.txt").exists());
}

// ------------------------------------------------------------------ rewrite

#[test]
fn rewrite_prints_what_the_running_app_made_of_a_file_and_leaves_the_file_alone() {
    let fixture = Fixture::new();
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    let app = rewriting_app(&fixture.data, |order| rewritten(&order.text.to_uppercase()));
    let output = fixture.run(&["rewrite", "--instruction", "shout", "Plan.txt"]);
    let order = app.took(NO_REWRITE);
    assert_eq!(order.instruction, "shout");
    assert_eq!(order.text, "launch the site\nthen the app\n");
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    assert_eq!(stdout(&output), "LAUNCH THE SITE\nTHEN THE APP\n");
    assert_eq!(
        std::fs::read_to_string(fixture.notes.join("Plan.txt")).expect("plan"),
        "launch the site\nthen the app\n"
    );
}

#[test]
fn rewrite_prints_one_json_document() {
    let fixture = Fixture::new();
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    let app = rewriting_app(&fixture.data, |order| rewritten(&order.text.to_uppercase()));
    let output = fixture.run(&["rewrite", "--instruction", "shout", "--json", "Plan.txt"]);
    app.took(NO_REWRITE);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "{\"text\":\"LAUNCH THE SITE\\nTHEN THE APP\\n\"}\n"
    );
}

/// U+009D begins the sequence an escape and `]` begin, and a JSON writer leaves
/// it as it is.
#[test]
fn rewrite_json_holds_no_control_character_a_terminal_acts_on() {
    let fixture = Fixture::new();
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    let answered = "a\u{1b}]52;c;eA==\u{7}b\u{9d}52;c;eA==\u{9c}c\u{7f} \u{200f}مرحبا\n";
    let app = rewriting_app(&fixture.data, move |_| rewritten(answered));
    let output = fixture.run(&["rewrite", "--instruction", "keep", "--json", "Plan.txt"]);
    app.took(NO_REWRITE);
    assert_eq!(json(&output)["text"], answered);
    let printed = stdout(&output);
    let document = printed.strip_suffix('\n').expect("one line");
    assert!(!document.contains(char::is_control), "{document:?}");
}

#[test]
fn rewrite_gives_a_file_back_in_its_own_line_endings_with_its_own_end() {
    for (held, answered, printed) in [
        ("one\r\ntwo\r\n", "ONE\nTWO\n", "ONE\r\nTWO\r\n"),
        ("one\r\ntwo", "ONE\nTWO\n", "ONE\r\nTWO"),
        ("one\ntwo", "ONE\r\nTWO\r\n", "ONE\nTWO"),
        ("one\ntwo\n", "ONE\nTWO", "ONE\nTWO\n"),
    ] {
        let fixture = Fixture::new();
        std::fs::write(fixture.notes.join("Plan.txt"), held).expect("plan");
        let _app = acquire(&fixture.data).expect("the test plays the running app");
        let app = rewriting_app(&fixture.data, move |_| rewritten(answered));
        let output = fixture.run(&["rewrite", "--instruction", "shout", "Plan.txt"]);
        assert_eq!(app.took(NO_REWRITE).text, held);
        assert_eq!(stdout(&output), printed, "{held:?}");
    }
}

#[test]
fn rewrite_takes_piped_text_and_says_why_the_app_refused() {
    let fixture = Fixture::new();
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    let app = rewriting_app(&fixture.data, |_| {
        RewriteAnswer::refused("Rewriting is turned off.")
    });
    let output = fixture.piped(&["rewrite", "--instruction", "shorten"], "piped text\n");
    assert_eq!(app.took(NO_REWRITE).text, "piped text\n");
    assert_eq!(code(&output), 1);
    assert_eq!(stdout(&output), "");
    assert!(
        stderr(&output).contains("jotra: Rewriting is turned off."),
        "{}",
        stderr(&output)
    );
}

#[test]
fn rewrite_says_it_is_waiting_when_the_answer_takes_a_while() {
    let fixture = Fixture::new();
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    let (tell, told) = mpsc::channel::<String>();
    let app = rewriting_app(&fixture.data, move |order| {
        let notice = told.recv_timeout(Duration::from_secs(60));
        rewritten(&format!("{}{}", order.text, notice.unwrap_or_default()))
    });
    let mut child = fixture
        .command(&["rewrite", "--instruction", "keep", "Plan.txt"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run jotra");
    let mut notice = String::new();
    BufReader::new(child.stderr.take().expect("stderr"))
        .read_line(&mut notice)
        .expect("a line");
    assert_eq!(notice, "jotra: waiting for the rewrite\n");
    tell.send(notice.clone()).expect("the app waits for it");
    let output = child.wait_with_output().expect("wait for jotra");
    app.took(NO_REWRITE);
    assert_eq!(
        stdout(&output),
        format!("launch the site\nthen the app\n{notice}"),
        "the notice is on stderr alone"
    );
}

#[test]
fn a_stderr_that_cannot_be_written_does_not_end_a_rewrite() {
    let fixture = Fixture::new();
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    let app = rewriting_app(&fixture.data, |order| {
        // Past the moment the command says that it is waiting.
        std::thread::sleep(PIPE_FIRST_BYTE_WAIT + Duration::from_secs(2));
        rewritten(&order.text.to_uppercase())
    });
    let output = fixture
        .command(&["rewrite", "--instruction", "shout", "Plan.txt"])
        .stderr(shut_stream())
        .output()
        .expect("run jotra");
    app.took(NO_REWRITE);
    assert_eq!(code(&output), 0);
    assert_eq!(stdout(&output), "LAUNCH THE SITE\nTHEN THE APP\n");
}

#[test]
fn a_message_nobody_can_read_leaves_the_exit_code_as_it_is() {
    let fixture = Fixture::new();
    for (args, stdin, expected) in [
        (
            &["rewrite", "--instruction", "shorten", "Plan.txt"][..],
            Stdio::null as fn() -> Stdio,
            1,
        ),
        (
            &["rewrite", "--instruction", "shorten", "-"],
            Stdio::null,
            2,
        ),
        (&["Missing.txt"], Stdio::null, 1),
        (&["--wait", "projects"], Stdio::null, 2),
        (&["--no-open", "Plan.txt"], Stdio::null, 2),
        (&["--no-open"], Stdio::piped, 0),
    ] {
        let output = fixture
            .command(args)
            .stdin(stdin())
            .stderr(shut_stream())
            .output()
            .expect("run jotra");
        assert_eq!(code(&output), expected, "{args:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_refusal_is_read_whole_from_a_full_stderr_that_will_not_block() {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let fixture = Fixture::new();
    let (mut read, mut written) = UnixStream::pair().expect("a pair");
    written.set_nonblocking(true).expect("nonblocking");
    for size in [1024, 1] {
        while written.write(&vec![b'.'; size]).is_ok() {}
    }
    let mut child = fixture
        .command(&["rewrite", "--instruction", "shorten", "Plan.txt"])
        .stderr(OwnedFd::from(written))
        .spawn()
        .expect("run jotra");
    // Long enough that the command has come to the refusal.
    std::thread::sleep(Duration::from_secs(1));
    let mut said = String::new();
    read.read_to_string(&mut said).expect("read");
    assert_eq!(child.wait().expect("wait for jotra").code(), Some(1));
    let refusal = said.trim_start_matches('.');
    assert!(
        refusal.starts_with("jotra: ") && refusal.ends_with("run this again\n"),
        "{refusal:?}"
    );
}

#[test]
fn a_rewrite_that_cannot_be_written_out_says_so_and_exits_one() {
    for stdout in UNWRITABLE {
        for (held, answered) in [("one line", "ONE LINE"), ("one\ntwo\n", "ONE\nTWO\n")] {
            let fixture = Fixture::new();
            std::fs::write(fixture.notes.join("Plan.txt"), held).expect("plan");
            let _app = acquire(&fixture.data).expect("the test plays the running app");
            let app = rewriting_app(&fixture.data, move |_| rewritten(answered));
            let output = fixture
                .command(&["rewrite", "--instruction", "shout", "Plan.txt"])
                .stdout(stdout())
                .output()
                .expect("run jotra");
            app.took(NO_REWRITE);
            assert_eq!(code(&output), 1, "{held:?}: {}", stderr(&output));
            assert!(
                stderr(&output).starts_with(NOT_WRITTEN),
                "{held:?}: {}",
                stderr(&output)
            );
        }
    }
}

/// The program that started the command can leave it a stdout that refuses a
/// write where another would wait for the reader.
#[cfg(unix)]
#[test]
fn a_rewrite_longer_than_a_stdout_that_will_not_block_holds_is_printed_whole() {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let fixture = Fixture::new();
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    let text = "a line of the answer\n".repeat(50_000);
    let answered = text.clone();
    let app = rewriting_app(&fixture.data, move |_| rewritten(&answered));
    let (mut read, written) = UnixStream::pair().expect("a pair");
    written.set_nonblocking(true).expect("nonblocking");
    let reader = std::thread::spawn(move || {
        let mut printed = String::new();
        read.read_to_string(&mut printed).map(|_| printed)
    });
    let output = fixture
        .command(&["rewrite", "--instruction", "shout", "Plan.txt"])
        .stdout(OwnedFd::from(written))
        .output()
        .expect("run jotra");
    app.took(NO_REWRITE);
    let printed = reader.join().expect("reader").expect("read");
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    assert!(
        printed == text,
        "{} of {} bytes came",
        printed.len(),
        text.len()
    );
}

#[test]
fn the_app_sees_a_rewrite_that_was_killed() {
    let fixture = Fixture::new();
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    let app = running_app(&fixture.data, |data, request| {
        let token = request.rewrite.expect("a rewrite ask").token;
        let working = rewrite_order::hold_app(data, &token).expect("held");
        rewrite_order::take_order(data, &token).expect("order");
        let was_there = rewrite_order::is_command_there(data, &token);
        (token, working, was_there)
    });
    let mut child = fixture
        .command(&["rewrite", "--instruction", "shorten", "Plan.txt"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run jotra");
    let (token, _working, was_there) = app.took_from(&mut child, NO_REWRITE);
    assert!(was_there);

    child.kill().expect("kill jotra");
    child.wait().expect("jotra has ended");
    // Windows frees what a process held a moment after it ends.
    let deadline = Instant::now() + Duration::from_secs(5);
    while rewrite_order::is_command_there(&fixture.data, &token) {
        assert!(Instant::now() < deadline, "a killed command is still there");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn rewrite_needs_jotra_running() {
    let fixture = Fixture::new();
    let output = fixture.run(&["rewrite", "--instruction", "shorten", "Plan.txt"]);
    assert_eq!(code(&output), 1);
    assert_eq!(
        stderr(&output),
        "jotra: Jotra is not running. Open it, then run this again\n"
    );
}

#[test]
fn rewrite_with_no_text_or_no_instruction_shows_a_line_to_try() {
    let fixture = Fixture::new();
    for args in [
        &["rewrite", "--instruction", "shorten"][..],
        &["rewrite", "--instruction", " ", "Plan.txt"],
    ] {
        let output = fixture.run(args);
        assert_eq!(code(&output), 2, "{args:?}");
        assert!(
            stderr(&output).contains("Try: jotra rewrite --instruction shorten Plan"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
    assert_eq!(code(&fixture.run(&["rewrite", "Plan.txt"])), 2);
}
