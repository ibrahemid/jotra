//! The first launch's IPC surface: what to show, what the screen's answer
//! records, and what a first line may do to the name of the file it was typed
//! in.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use jotra_core::buffer::document::{BufferDocument, BufferStatus};
use jotra_core::config::{AppId, FileExtension};
use jotra_core::notes::containment::lookup;
use jotra_core::notes::{first_line_file_name, first_line_of, FirstLine};
use jotra_core::serial::Turn;
use jotra_core::startup::{file_manager_name, RetitleAnswer};
use tauri::{AppHandle, Manager, Runtime, State};

use crate::commands::buffer::ERR_WRITE_FAILED;
use crate::commands::config::mutate_config;
use crate::commands::notes::{path_is_inside_notes, rename_unnamed_note};
use crate::commands::offload::run_blocking;
use crate::state::AppState;

/// What the frontend needs to know about this launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FirstRunState {
    /// Whether this launch found no config file.
    pub first_run: bool,
    /// Whether the one line under the cursor has already been dismissed.
    pub hint_dismissed: bool,
    /// What this platform calls the app that opens a folder, for the one word
    /// the line substitutes.
    pub file_manager: String,
}

/// [`first_run_state`] without the IPC wrapper.
pub fn first_run_state_inner(state: &AppState) -> Result<FirstRunState, String> {
    let hint_dismissed = {
        let config = state.config.lock().map_err(|e| e.to_string())?;
        config.first_run.hint_dismissed
    };
    Ok(FirstRunState {
        first_run: state.first_run,
        hint_dismissed,
        file_manager: host_file_manager().to_string(),
    })
}

/// IPC: [`first_run_state_inner`].
#[tauri::command]
pub fn first_run_state(state: State<'_, AppState>) -> Result<FirstRunState, String> {
    first_run_state_inner(&state)
}

/// [`dismiss_first_run_hint`] without the IPC wrapper.
pub fn dismiss_first_run_hint_inner(state: &AppState) -> Result<(), String> {
    mutate_config(state, |config| {
        if config.first_run.hint_dismissed {
            return false;
        }
        config.first_run.hint_dismissed = true;
        true
    })
    .map(|_| ())
}

/// IPC: the one line under the cursor goes and stays gone.
#[tauri::command]
pub fn dismiss_first_run_hint(state: State<'_, AppState>) -> Result<(), String> {
    dismiss_first_run_hint_inner(&state)
}

/// IPC: records the format and the apps the first-launch screens were
/// answered with and opens the file that launch shows.
///
/// The answer is written to the config before anything is minted, so the file
/// this hands back is in the format the config now names and a person who
/// quits on the screen is asked again ([`crate::first_run::finish_first_run_inner`],
/// ADR-041 §3). `None` on a launch that is not a first one, which writes
/// nothing.
#[tauri::command]
pub async fn finish_first_run(
    app: tauri::AppHandle,
    default_extension: FileExtension,
    apps: Vec<AppId>,
) -> Result<Option<BufferDocument>, String> {
    let finishing = {
        let state = app.state::<AppState>();
        state.first_run && !state.first_run_finished.load(Ordering::SeqCst)
    };
    let opened = run_blocking(app.clone(), ERR_WRITE_FAILED, move |state| {
        crate::first_run::finish_first_run_inner(state, default_extension, &apps)
    })
    .await?;
    crate::app_menu::sync(&app);
    if finishing {
        crate::commands::login_item::apply_first_run_choice_detached(app).await;
    }
    Ok(opened)
}

/// What the note's first line did to the note's file name.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RetitleOutcome {
    /// The file was renamed. The row that comes back is the note's new state.
    Renamed {
        /// The note, at its new path and under its new title.
        note: BufferDocument,
    },
    /// The rename was not safe to make unasked, so it is offered instead.
    Ask {
        /// The name the offer would apply: a title in the notes folder, the
        /// whole file name elsewhere.
        title: String,
    },
    /// The note is one this applies to, but nobody is done with its first line.
    /// A later save may still answer, and so may leaving the tab.
    NotYet,
    /// The note is not one this applies to: Jotra did not mint it this launch,
    /// or its first line has already been answered for.
    Skipped,
}

/// [`auto_retitle_note`] of a note whose tab is in front, without the IPC
/// wrapper.
pub fn auto_retitle_note_inner(state: &AppState, id: &str) -> Result<RetitleOutcome, String> {
    retitle_from_first_line(state, id, false)
}

/// [`auto_retitle_note`] of a note whose tab was left, without the IPC wrapper.
pub fn retitle_left_note_inner(state: &AppState, id: &str) -> Result<RetitleOutcome, String> {
    retitle_from_first_line(state, id, true)
}

fn retitle_from_first_line(
    state: &AppState,
    id: &str,
    has_left: bool,
) -> Result<RetitleOutcome, String> {
    let row = state.lock_store().get(id).map_err(|e| e.to_string())?;
    // The save that makes the file is the first one with a line to read.
    let Some(path) = row.source_path.map(PathBuf::from) else {
        return Ok(RetitleOutcome::NotYet);
    };
    let Some(answer) = state.retitle_watch.answer(&path) else {
        return Ok(RetitleOutcome::Skipped);
    };
    // The file, not the document: the save that led here has already landed,
    // and the file is the only copy of the text (ADR-028).
    let content = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let title = match first_line_of(&content, has_left) {
        FirstLine::Title(title) => title,
        // A frontmatter fence or a line that is only a link stays what it is,
        // so the note stops being asked about.
        FirstLine::NamesNothing => return Ok(RetitleOutcome::Skipped),
        FirstLine::Unfinished => return Ok(RetitleOutcome::NotYet),
    };

    // Once, whichever way it goes: a note whose first line has been answered
    // for is never answered for again, so an edit to the first line an hour
    // later does not move the file under the person a second time. Answered
    // is the file having moved or the question having been put — a rename the
    // guard refused answered nothing, and the next save may still ask.
    match answer {
        RetitleAnswer::Rename => {
            let turn = state.buffer_writes.turn(id);
            let renamed = rename_unnamed_note(state, turn, &path, title)?;
            state.retitle_watch.forget(&path);
            Ok(match renamed {
                Some(note) => RetitleOutcome::Renamed { note },
                None => RetitleOutcome::Skipped,
            })
        }
        RetitleAnswer::Ask => {
            state.retitle_watch.forget(&path);
            Ok(RetitleOutcome::Ask {
                title: offered_name(state, &path, title),
            })
        }
    }
}

/// The name to offer the file at `path` for `title`, its first line. Taking the
/// offer renames the file as a typed name does, which outside the notes folder
/// is the whole file name, taken as it is.
fn offered_name(state: &AppState, path: &Path, title: &str) -> String {
    if path_is_inside_notes(state, &path.to_string_lossy()) {
        return title.to_string();
    }
    first_line_file_name(path, title).unwrap_or_else(|| title.to_string())
}

/// IPC: renames a note Jotra minted from the note's own first line, or offers
/// to.
///
/// The rename goes through the same guarded path as the one in the menu, so it
/// is stamped into the watcher's ignore set and recorded on the row in one
/// write. Whether it may happen unasked is
/// [`jotra_core::startup::retitle_answer`], and the title is the note's own
/// first line, read from the file the save just wrote. `has_left` says the
/// person has left the note's tab, which finishes the line as a line break
/// does ([`first_line_of`]).
#[tauri::command]
pub async fn auto_retitle_note<R: Runtime>(
    app: AppHandle<R>,
    id: String,
    has_left: bool,
) -> Result<RetitleOutcome, String> {
    run_blocking(app, ERR_WRITE_FAILED, move |state| match has_left {
        true => retitle_left_note_inner(state, &id),
        false => auto_retitle_note_inner(state, &id),
    })
    .await
}

/// How long tabs on their way out wait for their files to name themselves. A
/// file on a share that stopped answering keeps the name it has.
const NAMING_LIMIT: Duration = Duration::from_secs(1);

/// How long the save of one of those files is waited for before the others are
/// asked about again.
const SAVE_PATIENCE: Duration = Duration::from_millis(25);

/// Names the files of the tabs `ids`, which are about to go, that nobody has
/// named: from their first lines, as they were left.
///
/// The tabs go whatever comes of it, so a file that cannot take its name keeps
/// the one it has. So does one that would be asked about: nobody is left to
/// answer.
///
/// A save can still be on its way to a file with the rest of its line, so each
/// is read once its turn has come. Every round names the files whose turn it is
/// by then, and one whose save does not land holds up no other.
pub(crate) fn name_files_left(state: &AppState, ids: &[String]) {
    let deadline = Instant::now() + NAMING_LIMIT;
    let mut waiting: Vec<&String> = ids
        .iter()
        .filter(|id| unnamed_file(state, id).is_some())
        .collect();
    let mut patience = Duration::ZERO;
    while !waiting.is_empty() {
        let mut turns = Vec::new();
        waiting.retain(|id| {
            let left = deadline.saturating_duration_since(Instant::now());
            let turn = state.buffer_writes.turn_within(id, left.min(patience));
            let is_saving = turn.is_none();
            turns.extend(turn);
            is_saving
        });
        name_in_turn(state, turns, deadline);
        if Instant::now() >= deadline {
            return;
        }
        patience = SAVE_PATIENCE;
    }
}

/// The file of note `id`, when nobody has named it and its first line may.
fn unnamed_file(state: &AppState, id: &str) -> Option<PathBuf> {
    let row = state.lock_store().find(id).ok()??;
    let path = PathBuf::from(row.source_path?);
    let answer = state.retitle_watch.answer(&path)?;
    (answer == RetitleAnswer::Rename).then_some(path)
}

/// Names the files of the notes whose `turns` these are from their first lines,
/// each in its turn from the look at the line to the rename.
///
/// The lines are read on other threads, so a disk that does not answer by
/// `deadline` keeps no turn.
fn name_in_turn(state: &AppState, turns: Vec<Turn>, deadline: Instant) {
    let unnamed: Vec<(Turn, PathBuf)> = turns
        .into_iter()
        .filter_map(|turn| unnamed_file(state, turn.key()).map(|path| (turn, path)))
        .collect();
    let paths = unnamed.iter().map(|(_, path)| path.clone()).collect();
    let titles = lookup::ask_each(paths, deadline, |path: PathBuf| title_left_in(&path));
    for ((turn, path), title) in unnamed.into_iter().zip(titles) {
        let Some(title) = title.flatten() else {
            continue;
        };
        let id = turn.key().to_string();
        // A refusal can repeat the first line, which is the note's text, so the
        // log says only that there was one.
        match rename_unnamed_note(state, turn, &path, &title) {
            Ok(_) => state.retitle_watch.forget(&path),
            Err(_) => tracing::warn!(buffer_id = %id, "a file left kept the name Jotra gave it"),
        }
    }
}

/// [`name_files_left`] for every open tab, as the app quits: no later launch
/// knows which files nobody named.
pub fn name_files_left_at_quit(state: &AppState) {
    let open = state.lock_store().list_by_status(BufferStatus::Active);
    match open {
        Ok(open) => {
            let ids: Vec<String> = open.into_iter().map(|row| row.id).collect();
            name_files_left(state, &ids);
        }
        Err(error) => {
            tracing::warn!(%error, "the open tabs could not be listed to name their files")
        }
    }
}

/// The title the first line of the file at `path` gives it once its tab is
/// left.
fn title_left_in(path: &Path) -> Option<String> {
    lookup::about_to_ask(path);
    let content = std::fs::read_to_string(path).ok()?;
    match first_line_of(&content, true) {
        FirstLine::Title(title) => Some(title.to_string()),
        FirstLine::Unfinished | FirstLine::NamesNothing => None,
    }
}

/// The word this host uses for the app that opens a folder.
///
/// Read from the host's own platform constant, so the frontend never guesses
/// it from the engine's `navigator`. Each host compiles only its own arm; the
/// other two are covered by [`file_manager_name`]'s own test.
pub fn host_file_manager() -> &'static str {
    file_manager_name(crate::startup::HOST_PLATFORM)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The arm this host compiles is the one it should have compiled. Each of
    /// the three runs on its own CI leg; the words themselves are
    /// [`file_manager_name`]'s test, which reaches all three from any host.
    #[test]
    fn the_host_names_its_own_file_manager() {
        #[cfg(target_os = "macos")]
        assert_eq!(host_file_manager(), "Finder");
        #[cfg(target_os = "windows")]
        assert_eq!(host_file_manager(), "File Explorer");
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        assert_eq!(host_file_manager(), "Files");
    }
}
