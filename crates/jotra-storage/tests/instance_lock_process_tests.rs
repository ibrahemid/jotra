//! The locks between two processes: the data folder's, and a held file's.
//!
//! A test binary of its own: a process started while another test in the same
//! binary holds a lock could share that lock's open file until it execs, and
//! make the other test's release look as if it never happened.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use jotra_storage::instance::{acquire, is_locked, HeldFile, InstanceLockError};

/// Set on the child process the tests here start: the folder it holds.
const HOLDER_DIR_ENV: &str = "JOTRA_INSTANCE_LOCK_HOLDER_DIR";

/// What the holder prints once it holds both locks.
const HELD: &str = "instance-lock-held";

/// The file the holder holds beside the folder's lock.
fn held_file(dir: &Path) -> PathBuf {
    dir.join("t-1.command")
}

/// Holds the lock on [`HOLDER_DIR_ENV`] and [`held_file`] in it until its stdin
/// closes. Run only as the child [`Holder::start`] starts.
#[test]
#[ignore = "a helper process, started by the other tests in this file"]
fn instance_lock_holder_process() {
    let Some(dir) = std::env::var_os(HOLDER_DIR_ENV) else {
        return;
    };
    let dir = Path::new(&dir);
    let _lock = acquire(dir).expect("holder claim");
    let _held = HeldFile::hold(&held_file(dir)).expect("holder holds the file");
    println!("{HELD}");
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
}

/// The other process, holding both locks.
struct Holder {
    child: Child,
    stdout: BufReader<ChildStdout>,
}

impl Holder {
    /// Starts the holder on `dir` and returns once it holds both.
    fn start(dir: &Path) -> Self {
        let mut child = Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "instance_lock_holder_process",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(HOLDER_DIR_ENV, dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the holder");
        let mut stdout = BufReader::new(child.stdout.take().expect("holder stdout"));
        let held = stdout
            .by_ref()
            .lines()
            .map_while(Result::ok)
            .any(|line| line.contains(HELD));
        assert!(held, "the holder never claimed the folder");
        Self { child, stdout }
    }
}

/// Waits until `is_so`, for the moment Windows takes to free what a process
/// that has ended held.
fn soon(is_so: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if is_so() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_second_process_on_one_folder_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut holder = Holder::start(dir.path());

    let refused = acquire(dir.path());
    drop(holder.child.stdin.take());
    // Read to the end, so the holder's last lines never meet a closed pipe.
    holder.stdout.lines().for_each(drop);
    let status = holder.child.wait().expect("holder exits");
    assert!(
        matches!(refused, Err(InstanceLockError::Held)),
        "a second process claimed a folder another process holds"
    );
    assert!(status.success());
    acquire(dir.path()).expect("the folder is free once the holder exits");
}

#[test]
fn a_killed_process_leaves_the_folder_free() {
    let dir = tempfile::tempdir().expect("tempdir");
    let held = held_file(dir.path());
    let mut holder = Holder::start(dir.path());
    assert!(matches!(acquire(dir.path()), Err(InstanceLockError::Held)));
    assert!(is_locked(&held));

    // Kept open until the kill has landed: `wait` closes a stdin it finds, and
    // a holder that reads the end of its own lets go by itself.
    let stdin = holder.child.stdin.take();
    holder.child.kill().expect("kill the holder");
    holder.child.wait().expect("the holder has ended");
    drop(stdin);

    assert!(
        soon(|| acquire(dir.path()).is_ok()),
        "the folder is still held by a process that was killed"
    );
    assert!(
        soon(|| !is_locked(&held)),
        "the file is still held by a process that was killed"
    );
    assert!(held.exists(), "a killed process removes nothing");
}
