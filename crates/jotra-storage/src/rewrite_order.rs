//! The files a rewrite travels in between `jotra rewrite` and the app.
//!
//! The command leaves the order in `<data dir>/rewrite-orders/<token>.json` and
//! an `OpenRequest` carrying a `RewriteAsk` in `open-requests/`. The app takes
//! the order, removing it, and leaves its answer in
//! `rewrite-answers/<token>.json`, which the command takes, removing it. Both
//! are written whole under names nothing else holds and readable by their owner
//! only. Anything left behind is removed at the app's next start
//! ([`clear_orders`]).

use std::io;
use std::path::{Path, PathBuf};

use jotra_core::instance::is_wait_token;
use jotra_core::rewrite_order::{RewriteAnswer, RewriteOrder};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::atomic::write_new_private;
use crate::errors::StorageResult;

/// The folder orders wait in.
const ORDERS_DIR: &str = "rewrite-orders";

/// The folder answers land in.
const ANSWERS_DIR: &str = "rewrite-answers";

/// Where orders wait inside `jotra_dir`.
pub fn orders_dir(jotra_dir: &Path) -> PathBuf {
    jotra_dir.join(ORDERS_DIR)
}

/// Where answers land inside `jotra_dir`.
pub fn answers_dir(jotra_dir: &Path) -> PathBuf {
    jotra_dir.join(ANSWERS_DIR)
}

fn named(dir: &Path, token: &str) -> Option<PathBuf> {
    is_wait_token(token).then(|| dir.join(format!("{token}.json")))
}

fn leave(dir: &Path, token: &str, value: &impl Serialize) -> StorageResult<()> {
    let path = named(dir, token)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a rewrite token"))?;
    std::fs::create_dir_all(dir)?;
    write_new_private(&path, &serde_json::to_vec(value)?)?;
    Ok(())
}

/// Reads and removes the file for `token`: `None` when there is none, and the
/// parse failure as an inner `None`.
fn take<T: DeserializeOwned>(dir: &Path, token: &str) -> Option<Option<T>> {
    let path = named(dir, token)?;
    let bytes = std::fs::read(&path).ok()?;
    if let Err(error) = std::fs::remove_file(&path) {
        tracing::warn!(%error, "a rewrite file could not be removed after reading");
    }
    Some(serde_json::from_slice(&bytes).ok())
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

/// Takes the order for `token`, removing it, or `None` when there is none or it
/// does not parse.
pub fn take_order(jotra_dir: &Path, token: &str) -> Option<RewriteOrder> {
    take(&orders_dir(jotra_dir), token).flatten()
}

/// Whether the order for `token` is still waiting to be taken.
pub fn is_order_waiting(jotra_dir: &Path, token: &str) -> bool {
    named(&orders_dir(jotra_dir), token).is_some_and(|path| path.exists())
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

/// Takes the answer for `token`, removing it, or `None` while there is none.
///
/// An answer that does not parse is a refusal: no text is made up for it.
pub fn take_answer(jotra_dir: &Path, token: &str) -> Option<RewriteAnswer> {
    take(&answers_dir(jotra_dir), token).map(|answer| {
        answer.unwrap_or_else(|| RewriteAnswer::NotRewritten {
            reason: "Jotra's answer could not be read".to_string(),
        })
    })
}

/// Removes the order and any answer for `token`.
pub fn withdraw(jotra_dir: &Path, token: &str) {
    for dir in [orders_dir(jotra_dir), answers_dir(jotra_dir)] {
        if let Some(path) = named(&dir, token) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Removes every order and answer left from an earlier run.
///
/// Called once the app holds the data folder: the commands they were for
/// stopped waiting when the app before this one ended.
pub fn clear_orders(jotra_dir: &Path) {
    for dir in [orders_dir(jotra_dir), answers_dir(jotra_dir)] {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Err(error) = std::fs::remove_file(entry.path()) {
                tracing::warn!(%error, "an old rewrite file could not be removed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn an_order_and_its_answer_are_each_taken_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_order(dir.path(), "t-1", &order()).expect("order");
        assert!(is_order_waiting(dir.path(), "t-1"));
        assert_eq!(take_order(dir.path(), "t-1"), Some(order()));
        assert!(!is_order_waiting(dir.path(), "t-1"));
        assert_eq!(take_order(dir.path(), "t-1"), None);

        assert_eq!(take_answer(dir.path(), "t-1"), None);
        write_answer(dir.path(), "t-1", &rewritten()).expect("answer");
        assert_eq!(take_answer(dir.path(), "t-1"), Some(rewritten()));
        assert_eq!(take_answer(dir.path(), "t-1"), None);
    }

    #[test]
    fn a_token_that_names_another_file_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        for token in ["../config", "", "a/b"] {
            assert!(write_order(dir.path(), token, &order()).is_err());
            assert!(write_answer(dir.path(), token, &rewritten()).is_err());
            assert_eq!(take_order(dir.path(), token), None);
        }
    }

    #[test]
    fn an_answer_that_does_not_parse_is_a_refusal() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(answers_dir(dir.path())).expect("dir");
        std::fs::write(answers_dir(dir.path()).join("t-1.json"), "{").expect("file");
        assert!(matches!(
            take_answer(dir.path(), "t-1"),
            Some(RewriteAnswer::NotRewritten { .. })
        ));
    }

    #[test]
    fn withdrawing_and_clearing_leave_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let held = || {
            [orders_dir(dir.path()), answers_dir(dir.path())]
                .iter()
                .map(|dir| std::fs::read_dir(dir).map_or(0, Iterator::count))
                .sum::<usize>()
        };
        for token in ["t-1", "t-2"] {
            write_order(dir.path(), token, &order()).expect("order");
            write_answer(dir.path(), token, &rewritten()).expect("answer");
        }
        withdraw(dir.path(), "t-1");
        assert_eq!(held(), 2);
        clear_orders(dir.path());
        assert_eq!(held(), 0);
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
}
