//! A write held for the person's answer, through the built `jotra mcp`
//! (ADR-053), with the test playing the running app: it holds the data folder,
//! takes what the server leaves in `open-requests/` and answers in
//! `review-answers/`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use jotra_core::instance::ReviewAsk;
use jotra_core::write_review::ReviewAnswer;
use jotra_storage::instance::{acquire, take_requests};
use jotra_storage::write_review::{is_waited_on, write_answer};
use serde_json::{json, Value};
use tempfile::TempDir;

const CLIENT: &str = "Smoke Client";

/// How long a test waits for what the server is about to do.
const PATIENCE: Duration = Duration::from_secs(20);

struct Fixture {
    _dir: TempDir,
    data: PathBuf,
    notes: PathBuf,
}

impl Fixture {
    /// A folder holding `Plan.md`, and settings that hold each write of the
    /// client for the person.
    fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        let data = dir.path().join("data");
        let notes = dir.path().join("notes");
        std::fs::create_dir_all(&data).expect("data");
        std::fs::create_dir_all(&notes).expect("notes");
        std::fs::write(
            data.join("config.toml"),
            format!(
                "[mcp]\nenabled = true\n\n[[mcp.approved_clients]]\nname = \"{CLIENT}\"\nread = true\nwrite = true\nreview = true\n"
            ),
        )
        .expect("config");
        std::fs::write(notes.join("Plan.md"), "one\n").expect("plan");
        Self {
            _dir: dir,
            data,
            notes,
        }
    }

    fn plan(&self) -> String {
        std::fs::read_to_string(self.notes.join("Plan.md")).expect("plan")
    }
}

/// What `look` finds, looked for until it does.
fn wait_for<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < deadline, "no {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The ask the server leaves for the app when it holds a write.
fn held_ask(data: &Path) -> ReviewAsk {
    wait_for("held write", || {
        take_requests(data)
            .into_iter()
            .find_map(|request| request.review)
    })
}

/// The token of the ask the server takes back.
fn withdrawn_token(data: &Path) -> String {
    wait_for("withdrawal", || {
        take_requests(data)
            .into_iter()
            .filter_map(|request| request.review)
            .find(|ask| ask.withdrawn)
            .map(|ask| ask.token)
    })
}

/// Waits until the call that held the write is over: its line is in the
/// activity log once the write has run or was refused.
fn until_the_call_is_over(data: &Path) {
    wait_for("line for the call", || {
        let log = std::fs::read_to_string(data.join("activity.jsonl")).ok()?;
        log.contains("append_note").then_some(())
    });
}

struct Server {
    child: Child,
    /// Gone once the client has closed the connection.
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Server {
    fn start(fixture: &Fixture) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_jotra"))
            .arg("mcp")
            .env_remove("JOTRA_GUI_BIN")
            .env("JOTRA_DATA_DIR", &fixture.data)
            .env("JOTRA_NOTES_DIR", &fixture.notes)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start jotra mcp");
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let mut server = Self {
            child,
            stdin,
            stdout,
        };
        let initialized = server.call(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": CLIENT, "version": "1.0.0" }
            }
        }));
        assert_eq!(initialized["result"]["serverInfo"]["name"], "jotra");
        server.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        server
    }

    fn send(&mut self, message: Value) {
        let mut line = serde_json::to_vec(&message).expect("json");
        line.push(b'\n');
        let stdin = self.stdin.as_mut().expect("the connection is open");
        stdin.write_all(&line).expect("write");
        stdin.flush().expect("flush");
    }

    fn call(&mut self, message: Value) -> Value {
        self.send(message);
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("a reply");
        serde_json::from_str(&line).expect("json")
    }

    /// Asks for a line at the end of `Plan.md` as call `id`, which is answered
    /// once the person is.
    fn append_two(&mut self, id: u64) {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "append_note", "arguments": { "path": "Plan.md", "text": "two" } }
        }));
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn an_apply_that_comes_after_the_program_cancelled_the_call_writes_nothing() {
    let fixture = Fixture::new();
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    let mut server = Server::start(&fixture);
    server.append_two(2);
    let asked = held_ask(&fixture.data);

    server.send(json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 2, "reason": "the call timed out" }
    }));
    // Answered only once the server has read the cancellation before it.
    server.call(json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }));
    write_answer(&fixture.data, &asked.token, ReviewAnswer::Apply).expect("the person applies it");

    until_the_call_is_over(&fixture.data);
    assert_eq!(fixture.plan(), "one\n");
    assert_eq!(withdrawn_token(&fixture.data), asked.token);
}

#[test]
fn an_apply_that_comes_after_the_program_closed_the_connection_writes_nothing() {
    let fixture = Fixture::new();
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    let mut server = Server::start(&fixture);
    server.append_two(2);
    let asked = held_ask(&fixture.data);

    server.stdin = None;
    assert_eq!(withdrawn_token(&fixture.data), asked.token);
    write_answer(&fixture.data, &asked.token, ReviewAnswer::Apply).expect("the person applies it");

    server
        .child
        .wait()
        .expect("the server ends with its client");
    assert_eq!(fixture.plan(), "one\n");
}

#[test]
fn an_answer_to_a_server_that_was_killed_has_nobody_waiting_for_it() {
    let fixture = Fixture::new();
    let _app = acquire(&fixture.data).expect("the test plays the running app");
    let mut server = Server::start(&fixture);
    server.append_two(2);
    let asked = held_ask(&fixture.data);
    assert!(is_waited_on(&fixture.data, &asked.token));

    server.child.kill().expect("kill the server");
    wait_for("end of the wait", || {
        (!is_waited_on(&fixture.data, &asked.token)).then_some(())
    });
    assert_eq!(fixture.plan(), "one\n");
}
