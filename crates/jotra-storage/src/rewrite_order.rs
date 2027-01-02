//! The files a rewrite travels in between `jotra rewrite` and the app.
//!
//! The command leaves the order in `<data dir>/rewrite-orders/<token>.json` and
//! an `OpenRequest` carrying a `RewriteAsk` in `open-requests/`. The app takes
//! the order, removing it, and leaves its answer in
//! `rewrite-answers/<token>.json`, which the command takes, removing it. Both
//! are written whole under names nothing else holds and readable by their owner
//! only.
//!
//! Each side also holds an empty file of its own beside the order
//! ([`HeldFile`]): the command `<token>.command` for as long as it is there, the
//! app `<token>.app` for as long as it works on the text. The system frees
//! either one however its process ends, so neither side waits for one that is
//! gone. The app holds its file before it takes the order and frees it after it
//! has left the answer.
//!
//! What a text leaves on disk lives as long as its command. The app removes it
//! once the command has ended, and sweeps what is left of any other when it
//! quits and when it starts ([`clear_orders`]).

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use jotra_core::instance::is_wait_token;
use jotra_core::rewrite_order::{RewriteAnswer, RewriteOrder};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::atomic::{persist_retry_delay, retry_while_in_use, write_new_private};
use crate::errors::StorageResult;
use crate::instance::{is_locked, HeldFile};

/// The folder orders wait in.
const ORDERS_DIR: &str = "rewrite-orders";

/// The folder answers land in.
const ANSWERS_DIR: &str = "rewrite-answers";

/// What the name of an order or an answer ends in.
const TEXT: &str = "json";

/// What the name of the file the command holds ends in.
const COMMAND: &str = "command";

/// What the name of the file the app holds ends in.
const APP: &str = "app";

/// Where orders wait inside `jotra_dir`.
pub fn orders_dir(jotra_dir: &Path) -> PathBuf {
    jotra_dir.join(ORDERS_DIR)
}

/// Where answers land inside `jotra_dir`.
pub fn answers_dir(jotra_dir: &Path) -> PathBuf {
    jotra_dir.join(ANSWERS_DIR)
}

fn named(dir: &Path, token: &str, kind: &str) -> Option<PathBuf> {
    is_wait_token(token).then(|| dir.join(format!("{token}.{kind}")))
}

/// The token `path` is named by, or `None` for a file no text has.
fn token_of(path: &Path) -> Option<&str> {
    let (token, kind) = path.file_name()?.to_str()?.rsplit_once('.')?;
    ([TEXT, COMMAND, APP].contains(&kind) && is_wait_token(token)).then_some(token)
}

fn not_a_token() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "not a rewrite token")
}

/// Runs `op`, trying again for a moment while Windows says another program has
/// the file open.
fn while_in_use<T>(op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retry_while_in_use(op, |attempt| {
        std::thread::sleep(persist_retry_delay(attempt))
    })
}

fn leave(dir: &Path, token: &str, value: &impl Serialize) -> StorageResult<()> {
    let path = named(dir, token, TEXT).ok_or_else(not_a_token)?;
    std::fs::create_dir_all(dir)?;
    write_new_private(&path, &serde_json::to_vec(value)?)?;
    Ok(())
}

/// Reads and removes the file for `token`: `None` when there is none or it
/// cannot be read, and the parse failure as an inner `None`.
fn take<T: DeserializeOwned>(dir: &Path, token: &str) -> Option<Option<T>> {
    let path = named(dir, token, TEXT)?;
    let bytes = match while_in_use(|| std::fs::read(&path)) {
        Ok(bytes) => bytes,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(%error, "a rewrite file could not be read");
            }
            return None;
        }
    };
    remove(&path);
    Some(serde_json::from_slice(&bytes).ok())
}

fn remove(path: &Path) {
    if let Err(error) = while_in_use(|| std::fs::remove_file(path)) {
        if error.kind() != io::ErrorKind::NotFound {
            tracing::warn!(%error, "a rewrite file could not be removed");
        }
    }
}

fn hold(jotra_dir: &Path, token: &str, kind: &str) -> StorageResult<HeldFile> {
    let dir = orders_dir(jotra_dir);
    let path = named(&dir, token, kind).ok_or_else(not_a_token)?;
    std::fs::create_dir_all(&dir)?;
    Ok(HeldFile::hold(&path)?)
}

fn is_held(jotra_dir: &Path, token: &str, kind: &str) -> bool {
    named(&orders_dir(jotra_dir), token, kind).is_some_and(|path| is_locked(&path))
}

/// Holds the file that says the command waiting on `token` is there. Taken
/// before the order is left, and let go of last.
///
/// # Errors
///
/// [`crate::errors::StorageError`] when the token could name another file, or
/// the file cannot be created and held.
pub fn hold_command(jotra_dir: &Path, token: &str) -> StorageResult<HeldFile> {
    hold(jotra_dir, token, COMMAND)
}

/// Holds the file that says the app is at work on the text of `token`. Taken
/// before the order is, and let go of once the answer is left.
///
/// # Errors
///
/// As [`hold_command`].
pub fn hold_app(jotra_dir: &Path, token: &str) -> StorageResult<HeldFile> {
    hold(jotra_dir, token, APP)
}

/// Whether the command waiting on `token` is still there.
pub fn is_command_there(jotra_dir: &Path, token: &str) -> bool {
    is_held(jotra_dir, token, COMMAND)
}

/// Whether an app is at work on the text of `token`.
pub fn is_app_working(jotra_dir: &Path, token: &str) -> bool {
    is_held(jotra_dir, token, APP)
}

/// Leaves `order` for the app under `token`.
///
/// # Errors
///
/// [`crate::errors::StorageError`] when the token could name another file, or
/// the folder or the file cannot be written.
pub fn write_order(jotra_dir: &Path, token: &str, order: &RewriteOrder) -> StorageResult<()> {
    leave(&orders_dir(jotra_dir), token, order)
}

/// Takes the order for `token`, removing it, or `None` when there is none, it
/// cannot be read or it does not parse. One that is read and cannot be removed
/// is taken all the same: it goes with [`withdraw`].
pub fn take_order(jotra_dir: &Path, token: &str) -> Option<RewriteOrder> {
    take(&orders_dir(jotra_dir), token).flatten()
}

/// Whether the order for `token` is still waiting to be taken.
pub fn is_order_waiting(jotra_dir: &Path, token: &str) -> bool {
    named(&orders_dir(jotra_dir), token, TEXT).is_some_and(|path| path.exists())
}

/// Leaves `answer` for the command holding `token`.
///
/// # Errors
///
/// [`crate::errors::StorageError`] when the token could name another file, or
/// the folder or the file cannot be written.
pub fn write_answer(jotra_dir: &Path, token: &str, answer: &RewriteAnswer) -> StorageResult<()> {
    leave(&answers_dir(jotra_dir), token, answer)
}

/// Takes the answer for `token`, removing it, or `None` while there is none
/// that can be read.
///
/// An answer that does not parse is a refusal: no text is made up for it.
pub fn take_answer(jotra_dir: &Path, token: &str) -> Option<RewriteAnswer> {
    take(&answers_dir(jotra_dir), token).map(|answer| {
        answer.unwrap_or_else(|| {
            RewriteAnswer::refused("Jotra's answer could not be read. Run this again")
        })
    })
}

/// Whether an answer for `token` is there, whether or not it can be read yet.
pub fn is_answer_waiting(jotra_dir: &Path, token: &str) -> bool {
    named(&answers_dir(jotra_dir), token, TEXT).is_some_and(|path| path.exists())
}

/// Removes every file `token` names.
pub fn withdraw(jotra_dir: &Path, token: &str) {
    remove_texts(jotra_dir, token);
    if let Some(path) = named(&orders_dir(jotra_dir), token, COMMAND) {
        remove(&path);
    }
}

/// Removes every file `token` names but the one its command holds.
fn remove_texts(jotra_dir: &Path, token: &str) {
    let (orders, answers) = (orders_dir(jotra_dir), answers_dir(jotra_dir));
    for (dir, kind) in [(&orders, TEXT), (&answers, TEXT), (&orders, APP)] {
        if let Some(path) = named(dir, token, kind) {
            remove(&path);
        }
    }
}

/// Removes the files of every text whose command has ended, and leaves the
/// rest: a command still there takes the answer an app that ended left it, and
/// the next app takes its text.
///
/// A file no token names is half a text or half an answer. It goes once no
/// command is there that it could belong to.
pub fn clear_orders(jotra_dir: &Path) {
    let files = || {
        [orders_dir(jotra_dir), answers_dir(jotra_dir)]
            .into_iter()
            .filter_map(|dir| std::fs::read_dir(dir).ok())
            .flat_map(|entries| entries.flatten().map(|entry| entry.path()))
    };
    // Listed before the tokens: a command holds its own file before it writes
    // anything, so the second list names the writer of whatever is in the first.
    let unnamed: Vec<PathBuf> = files().filter(|path| token_of(path).is_none()).collect();
    let tokens: BTreeSet<String> = files()
        .filter_map(|path| token_of(&path).map(str::to_string))
        .collect();

    let mut is_any_command_there = false;
    for token in tokens {
        if is_command_there(jotra_dir, &token) || !clear_ended(jotra_dir, &token) {
            is_any_command_there = true;
        }
    }
    if !is_any_command_there {
        unnamed.iter().for_each(|path| remove(path));
    }
}

/// Removes the files of `token`, whose command was not there, and answers
/// whether it did. A command that was only starting has its file by now and
/// keeps them; one that starts meanwhile finds its file held and waits.
fn clear_ended(jotra_dir: &Path, token: &str) -> bool {
    let Some(path) = named(&orders_dir(jotra_dir), token, COMMAND) else {
        return false;
    };
    match HeldFile::hold(&path) {
        // Letting go of it removes the command's file. Once that name is free,
        // the next file under it is one a command has just started to hold.
        Ok(_held) => remove_texts(jotra_dir, token),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return false,
        Err(_) => withdraw(jotra_dir, token),
    }
    true
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    fn order() -> RewriteOrder {
        RewriteOrder {
            instruction: "shorten".to_string(),
            text: "a long line\n".to_string(),
        }
    }

    fn rewritten() -> RewriteAnswer {
        RewriteAnswer::Rewritten {
            text: "a line\n".to_string(),
        }
    }

    fn files_left(jotra_dir: &Path) -> Vec<String> {
        let mut left: Vec<String> = [orders_dir(jotra_dir), answers_dir(jotra_dir)]
            .iter()
            .filter_map(|dir| std::fs::read_dir(dir).ok())
            .flatten()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        left
    }

    #[test]
    fn an_order_and_its_answer_are_each_taken_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_order(dir.path(), "t-1", &order()).expect("order");
        assert!(is_order_waiting(dir.path(), "t-1"));
        assert_eq!(take_order(dir.path(), "t-1"), Some(order()));
        assert!(!is_order_waiting(dir.path(), "t-1"));
        assert_eq!(take_order(dir.path(), "t-1"), None);

        assert_eq!(take_answer(dir.path(), "t-1"), None);
        assert!(!is_answer_waiting(dir.path(), "t-1"));
        write_answer(dir.path(), "t-1", &rewritten()).expect("answer");
        assert!(is_answer_waiting(dir.path(), "t-1"));
        assert_eq!(take_answer(dir.path(), "t-1"), Some(rewritten()));
        assert!(!is_answer_waiting(dir.path(), "t-1"));
        assert_eq!(take_answer(dir.path(), "t-1"), None);
    }

    #[test]
    fn a_token_that_names_another_file_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        for token in ["../config", "", "a/b"] {
            assert!(write_order(dir.path(), token, &order()).is_err());
            assert!(write_answer(dir.path(), token, &rewritten()).is_err());
            assert_eq!(take_order(dir.path(), token), None);
            assert!(hold_command(dir.path(), token).is_err());
            assert!(hold_app(dir.path(), token).is_err());
            assert!(!is_command_there(dir.path(), token));
            assert!(!is_app_working(dir.path(), token));
        }
    }

    #[test]
    fn an_answer_that_does_not_parse_is_a_refusal_that_says_what_to_do() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(answers_dir(dir.path())).expect("dir");
        std::fs::write(answers_dir(dir.path()).join("t-1.json"), "{").expect("file");
        let Some(RewriteAnswer::NotRewritten { reason }) = take_answer(dir.path(), "t-1") else {
            panic!("half an answer was printed as a text");
        };
        assert!(reason.contains("Run this again"), "{reason}");
    }

    #[test]
    fn each_side_is_there_for_as_long_as_it_holds_its_own_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!is_command_there(dir.path(), "t-1"));
        assert!(!is_app_working(dir.path(), "t-1"));

        let command = hold_command(dir.path(), "t-1").expect("command");
        assert!(is_command_there(dir.path(), "t-1"));
        assert!(!is_app_working(dir.path(), "t-1"));
        assert!(!is_command_there(dir.path(), "t-2"));

        let app = hold_app(dir.path(), "t-1").expect("app");
        drop(command);
        assert!(!is_command_there(dir.path(), "t-1"));
        assert!(is_app_working(dir.path(), "t-1"));

        drop(app);
        assert!(!is_app_working(dir.path(), "t-1"));
        assert_eq!(files_left(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn withdrawing_and_clearing_leave_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        for token in ["t-1", "t-2"] {
            write_order(dir.path(), token, &order()).expect("order");
            write_answer(dir.path(), token, &rewritten()).expect("answer");
            // What a process that was killed leaves: its file, held by nobody.
            for kind in [COMMAND, APP] {
                std::fs::write(orders_dir(dir.path()).join(format!("{token}.{kind}")), "")
                    .expect("held file");
            }
        }
        withdraw(dir.path(), "t-1");
        assert_eq!(
            files_left(dir.path()),
            ["t-2.app", "t-2.command", "t-2.json", "t-2.json"]
        );
        clear_orders(dir.path());
        assert_eq!(files_left(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn clearing_keeps_the_files_of_a_command_that_is_still_there() {
        let dir = tempfile::tempdir().expect("tempdir");
        let command = hold_command(dir.path(), "t-1").expect("command");
        for token in ["t-1", "t-2"] {
            write_order(dir.path(), token, &order()).expect("order");
            write_answer(dir.path(), token, &rewritten()).expect("answer");
        }
        // Half an order, which may be the one the command there is writing.
        std::fs::write(orders_dir(dir.path()).join(".jotra-tmp-half"), "{").expect("half");

        clear_orders(dir.path());
        assert_eq!(
            files_left(dir.path()),
            [".jotra-tmp-half", "t-1.command", "t-1.json", "t-1.json"]
        );
        assert_eq!(take_answer(dir.path(), "t-1"), Some(rewritten()));

        drop(command);
        clear_orders(dir.path());
        assert_eq!(files_left(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn a_command_that_starts_while_the_files_are_cleared_keeps_its_own() {
        let dir = tempfile::tempdir().expect("tempdir");
        let is_done = AtomicBool::new(false);
        let lost: Vec<String> = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !is_done.load(Ordering::Relaxed) {
                    clear_orders(dir.path());
                }
            });
            let lost = (0..300)
                .map(|round| format!("t-{round}"))
                .filter(|token| {
                    let held = hold_command(dir.path(), token);
                    std::thread::yield_now();
                    held.is_err() || !is_command_there(dir.path(), token)
                })
                .collect();
            is_done.store(true, Ordering::Relaxed);
            lost
        });
        assert_eq!(lost, Vec::<String>::new());
    }

    #[test]
    fn a_command_that_takes_a_name_as_it_is_cleared_keeps_its_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let orders = orders_dir(dir.path());
        std::fs::create_dir_all(&orders).expect("folder");
        let clear_and_start = |token: &str| {
            let name = orders.join(format!("{token}.{COMMAND}"));
            std::fs::write(&name, "").expect("what an ended command left");
            let is_cleared = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let starting = scope.spawn(|| {
                    while name.exists() && !is_cleared.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                    hold_command(dir.path(), token)
                });
                clear_ended(dir.path(), token);
                is_cleared.store(true, Ordering::Relaxed);
                let held = starting.join().expect("start");
                held.is_ok() && is_command_there(dir.path(), token)
            })
        };
        // Several at once, so each removal has others to wait for.
        let lost: Vec<String> = std::thread::scope(|scope| {
            let pairs: Vec<_> = (0..4)
                .map(|pair| {
                    scope.spawn(move || {
                        (0..250)
                            .map(|round| format!("t-{pair}-{round}"))
                            .filter(|token| !clear_and_start(token))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            pairs
                .into_iter()
                .flat_map(|pair| pair.join().expect("pair"))
                .collect()
        });
        assert_eq!(lost, Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn an_order_that_cannot_be_removed_is_taken_and_one_that_cannot_be_read_is_left() {
        use std::os::unix::fs::PermissionsExt;
        let set_mode = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("mode");
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let orders = orders_dir(dir.path());
        write_order(dir.path(), "t-1", &order()).expect("order");

        set_mode(&orders, 0o500);
        let taken = take_order(dir.path(), "t-1");
        set_mode(&orders, 0o700);
        assert_eq!(taken, Some(order()));
        assert!(is_order_waiting(dir.path(), "t-1"));

        set_mode(&orders.join("t-1.json"), 0o000);
        assert_eq!(take_order(dir.path(), "t-1"), None);
        assert!(is_order_waiting(dir.path(), "t-1"));

        withdraw(dir.path(), "t-1");
        assert_eq!(files_left(dir.path()), Vec::<String>::new());
    }

    /// Windows refuses to remove a file another program opened without sharing
    /// that, which a scanner does for a few milliseconds.
    #[cfg(windows)]
    #[test]
    fn an_order_another_program_has_open_is_taken_and_removed_once_it_lets_go() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().expect("tempdir");
        write_order(dir.path(), "t-1", &order()).expect("order");
        let scanner = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(orders_dir(dir.path()).join("t-1.json"))
            .expect("the other program opens it");
        let ender = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(scanner);
        });
        assert_eq!(take_order(dir.path(), "t-1"), Some(order()));
        ender.join().expect("ender");
        assert!(!is_order_waiting(dir.path(), "t-1"));
    }

    #[cfg(unix)]
    #[test]
    fn both_files_are_readable_by_their_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        write_order(dir.path(), "t-1", &order()).expect("order");
        write_answer(dir.path(), "t-1", &rewritten()).expect("answer");
        for folder in [orders_dir(dir.path()), answers_dir(dir.path())] {
            let mode = std::fs::metadata(folder.join("t-1.json"))
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn both_files_are_readable_by_their_owner_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_order(dir.path(), "t-1", &order()).expect("order");
        write_answer(dir.path(), "t-1", &rewritten()).expect("answer");
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let icacls = Path::new(&system).join("System32").join("icacls.exe");
        for folder in [orders_dir(dir.path()), answers_dir(dir.path())] {
            let output = std::process::Command::new(&icacls)
                .arg(folder.join("t-1.json"))
                .output()
                .expect("icacls");
            let listed = String::from_utf8_lossy(&output.stdout);
            let entries: Vec<&str> = listed.lines().filter(|line| line.contains(":(")).collect();
            assert_eq!(
                entries.len(),
                1,
                "one entry, for the current user: {listed}"
            );
            assert!(!entries[0].contains("(I)"), "nothing inherited: {listed}");
        }
    }
}
