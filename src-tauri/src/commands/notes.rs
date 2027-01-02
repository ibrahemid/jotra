//! Creating, renaming, trashing and copying notes.
//!
//! Notes are managed from inside Jotra and the files follow (ADR-028 §3). Each
//! command here moves a real file first and touches the row second, so a
//! failure leaves the note on disk rather than leaving a row pointing at
//! nothing. The disk half is [`jotra_storage::note_ops`]; the policy half —
//! what a typed name becomes — is [`jotra_core::notes`].

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use jotra_core::buffer::document::{BufferDocument, BufferStatus};
use jotra_core::buffer::manager::BufferManager;
use jotra_core::config::FileExtension;
use jotra_core::notes::containment::lookup;
use jotra_core::notes::file_name::{is_kept_as_typed, typed_file_name};
use jotra_core::notes::guard::{is_not_downloaded, DiskState};
use jotra_core::notes::links;
use jotra_core::notes::{
    first_line_file_name, name_is_taken, rename_stem, requested_note_name, NotesRootRefusal,
    WriteOrigin, NAME_IS_EMPTY,
};
use jotra_core::serial::Turn;
use jotra_core::text_encoding::TextEncoding;
use jotra_storage::atomic::CarriedMetadata;
use jotra_storage::buffer_store::{
    dataless_flags, indexable_text_at, indexable_text_of, BeforeWrite, BufferStore, MovedFile,
    OpenFileEncodings,
};
use jotra_storage::chat_store::ChatStore;
use jotra_storage::errors::{StorageError, StorageResult, TrashRefusal};
use jotra_storage::guarded::{create_note_guarded, CreateNote, TakenName};
use jotra_storage::note_ops::{
    self, HandToTrash, HoldingTab, KeptCopy, LinkRewrite, PreparedRename, TrashedFile,
};
use jotra_storage::notes_index;
use jotra_storage::notes_migration::{self, MigrationReport};
use jotra_storage::notes_move;
use jotra_storage::paths::{file_name_only, strip_verbatim_prefix};
use jotra_storage::workspace_store;
use jotra_storage::write_lock::WriteLock;
use serde::Serialize;
use tauri::{AppHandle, Manager, Runtime, State};
use tracing::{info, warn};

use crate::commands::buffer::{
    ignore_stamper, reindex_buffer_now, remember_copied_text, save_failure_message,
    ERR_FILE_CHANGED_ON_DISK, ERR_WRITE_FAILED, FIRST_FILE_ATTEMPTS,
};
use crate::commands::inbox::PausedInbox;
use crate::commands::note_index::{announce_indexed, holds_own_write, index_copy};
use crate::commands::offload::{run_blocking, ERR_COMMAND_STOPPED};
use crate::poison::recover_poison;
use crate::security::{
    canonicalize_for_authorization, resolve_for_containment, RenameUndo, TrashUndo,
};
use crate::state::{AppState, NotesRootFallback};
use crate::watcher::open_files::OpenNotes;
use crate::watcher::spelling::is_same_path;

/// The name a note is known by: the file's own name, extension included, which
/// is what Finder shows and what the tab shows.
pub(crate) fn note_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// The file the note lives in, or the failure to hand back when it has none.
fn note_path(doc: &BufferDocument) -> Result<String, String> {
    doc.source_path
        .clone()
        .ok_or_else(|| format!("file {} is on disk nowhere yet", doc.id))
}

/// Renders a note operation's failure for the editor.
///
/// The two the user can act on get a sentence naming what to do about them.
/// A stopped rename carries the same stable code a stopped save does, so the
/// editor has one place that answers "the file changed underneath you".
fn note_failure_message(error: &StorageError) -> String {
    match error {
        StorageError::NoteNameEmpty => NAME_IS_EMPTY.to_string(),
        StorageError::NoteNameTaken { name, .. } => name_is_taken(name),
        StorageError::NotAFile { .. } => FOLDER_IN_ITS_PLACE.to_string(),
        other => save_failure_message(other),
    }
}

/// What a rename or a delete says when its file's path holds a folder now.
const FOLDER_IN_ITS_PLACE: &str = "A folder has taken this file's place, so nothing was moved.";

/// Creates a note, file first, and opens it.
///
/// The file exists in the notes folder before this returns, which is what
/// `New Note` promises: it is in Finder immediately, not on the first
/// keystroke and not at quit (ADR-028 §3). The first-keystroke mint stays for
/// a tab with no file, as the one a launch with nothing to restore opens with.
pub fn new_note_inner(state: &AppState) -> Result<BufferDocument, String> {
    new_note_named_inner(state, "")
}

/// Creates a note called `name`, file first, and opens it.
///
/// `name` is a title, never a path:
/// [`jotra_core::notes::note_file_stem_from_link`] sanitises it, which maps `/`
/// and `\` to spaces, so a name carrying `..` or a separator loses what would
/// make it walk anywhere and the note lands in the notes folder. A name
/// nothing survives from falls back to the dated stem, so this never fails
/// for want of a name; a name nobody typed at all is a minted one
/// ([`new_unnamed_note`]).
///
/// A name ending in a text extension is minted in that format rather than the
/// configured one: `Notes.md` asks for Markdown, and the config is the rule
/// for a file nobody named a format for (ADR-041 §2).
///
/// A link target is not a title and does not come here:
/// [`new_note_from_link_inner`] reads the folder a target names rather than
/// flattening it.
pub fn new_note_named_inner(state: &AppState, name: &str) -> Result<BufferDocument, String> {
    let typed = name.trim();
    if typed.is_empty() {
        return new_unnamed_note(state, &state.notes_root());
    }
    let named = jotra_core::notes::explicit_extension(typed);
    let stem = if let Some((stem, _)) = named {
        // The extension the name spelled is already off, so the strip
        // `note_file_stem_from_link` does would take `Log.md.md` to `Log`.
        jotra_core::notes::note_file_stem(stem, Utc::now())
    } else {
        jotra_core::notes::note_file_stem_from_link(typed, Utc::now())
    };
    let extension = match named {
        Some((_, extension)) => extension,
        None => state.default_extension().as_str(),
    };
    create_note_at_in(state, &state.notes_root(), &stem, extension)
}

/// Makes a file nobody has named in `folder`, in the configured format, and
/// opens it. Its name is the one the file's own first line may replace without
/// being asked (ADR-041 §3).
///
/// A name a row has in `folder` is taken, whether or not its file is there: a
/// first save puts it on the row before it makes the file. A file no row names
/// is found when its name is refused, and the next name is counted past
/// everything the folder lists.
fn new_unnamed_note(state: &AppState, folder: &Path) -> Result<BufferDocument, String> {
    let extension = state.default_extension().as_str();
    let mut taken = HashSet::new();
    let mut attempts = 1;
    let path = loop {
        let stem = {
            let store = state.lock_store();
            let mut in_use = store.file_names_in(folder).map_err(|e| e.to_string())?;
            in_use.extend(taken.iter().cloned());
            free_minted_stem(&store, in_use)?
        };
        match make_empty_file(state, folder, &stem, extension) {
            Err(StorageError::NoteNameTaken { name, .. }) if attempts < FIRST_FILE_ATTEMPTS => {
                attempts += 1;
                taken.extend(crate::notes::taken_names(folder));
                taken.insert(name);
            }
            made => break made.map_err(|e| note_failure_message(&e))?,
        }
    };
    let doc = open_made_note(state, &path)?;
    watch_for_retitle(state, &doc);
    Ok(doc)
}

/// The name of a file nobody has named ([`jotra_core::notes::minted_stem`]),
/// counted past the file names `in_use` and past the tabs with no file, whose
/// first saves make one under the name they show (ADR-041 §2).
///
/// Names compare without their formats, as the tabs show them.
pub(crate) fn free_minted_stem(
    store: &BufferStore,
    mut in_use: HashSet<String>,
) -> Result<String, String> {
    let open = store
        .list_by_status(BufferStatus::Active)
        .map_err(|e| e.to_string())?;
    let with_no_file = open.into_iter().filter(|row| row.source_path.is_none());
    in_use.extend(with_no_file.map(|row| row.title));
    let stems = in_use
        .iter()
        .filter_map(|name| Path::new(name).file_stem())
        .map(|stem| stem.to_string_lossy().into_owned())
        .collect();
    let minted = jotra_core::notes::minted_stem(Utc::now());
    Ok(jotra_core::notes::dedupe_file_name(&minted, "", &stems))
}

/// Creates a note in `folder`, a folder inside the notes folder, and opens it:
/// the file tree's New file on a folder row.
///
/// The note is named as an unnamed new note is ([`new_unnamed_note`]). A folder
/// the notes folder does not hold, or a path that is not a folder, answers
/// [`ERR_NOT_A_NOTE`]: the entry is drawn only on the notes folder's own
/// folders.
pub fn new_note_in_folder_inner(state: &AppState, folder: &str) -> Result<BufferDocument, String> {
    let resolved = crate::security::resolve_for_containment(Path::new(folder))
        .ok_or_else(|| ERR_NOT_A_NOTE.to_string())?;
    let target = PathBuf::from(&resolved);
    if !state.is_within_notes(&resolved) || !target.is_dir() {
        return Err(ERR_NOT_A_NOTE.to_string());
    }
    new_unnamed_note(state, &target)
}

/// IPC: [`new_note_in_folder_inner`].
#[tauri::command]
pub async fn new_note_in_folder<R: Runtime>(
    app: AppHandle<R>,
    folder: String,
) -> Result<BufferDocument, String> {
    run_blocking(app, ERR_WRITE_FAILED, move |state| {
        new_note_in_folder_inner(state, &folder)
    })
    .await
}

/// Creates the note named for today, file first, and opens it.
///
/// The file name is [`jotra_core::startup::dated_note_name`] — the one date
/// rule — so the note the first launch opens and the note `Today's Note`
/// opens are the same note.
///
/// The retitle watch is armed by the caller rather than here. A note the
/// first launch minted may take its name from its own first line; a note
/// `Today's Note` minted may not, because a rename would leave the day
/// without a note under its date and the next call would make a second one.
pub fn new_dated_note_inner(
    state: &AppState,
    now: DateTime<Utc>,
) -> Result<BufferDocument, String> {
    let stem = jotra_core::notes::date_stem(now);
    create_note_at(state, &state.notes_root(), &stem)
}

/// What Today's File answers: the dated file's path, and what opening it came
/// to, as any open answers.
///
/// A file over the size Jotra opens without asking is a question the frontend
/// asks before the confirmed open reads it, one over the size Jotra opens is a
/// refusal, and one whose bytes are elsewhere is downloaded first. A file a
/// tab already shows answers that tab.
#[derive(Debug, Clone, Serialize)]
pub struct TodaysFile {
    /// The dated file, found or made.
    pub path: String,
    /// The open's answer.
    pub opened: crate::commands::file::FileOpenResult,
}

/// Opens `<notes>/<YYYY-MM-DD>.<ext>`, creating it only when it is not there
/// (spec D1).
///
/// One file a day. Both formats the dated name may be written in are looked
/// for, the configured one first, so a day that already has a note keeps it
/// whatever the format was when it was made; the mint runs only when neither
/// is there, and it mints in the configured format. A file that is already
/// there is opened through the ordinary open, so nothing it holds is
/// rewritten and a note already in a tab keeps that tab; the mint goes through
/// [`create_note_at`], so the guard and the index see the file the same way
/// they see every other new note.
pub fn open_or_mint_dated_note(state: &AppState, now: DateTime<Utc>) -> Result<TodaysFile, String> {
    let minting = match find_todays_file(state, now)? {
        TodaysFileAt::Existing(path) => {
            let path = path.to_string_lossy().into_owned();
            let opened = crate::commands::file::open_file_from_path(state, &path)?;
            return Ok(TodaysFile { path, opened });
        }
        TodaysFileAt::Missing(minting) => minting,
    };
    let doc = match tab_without_its_file(state, &minting)? {
        Some(doc) => doc,
        None => new_dated_note_inner(state, now)?,
    };
    let path = doc
        .source_path
        .clone()
        .unwrap_or_else(|| minting.to_string_lossy().into_owned());
    let opened = crate::commands::file::FileOpenResult {
        mode: jotra_core::file_ops::classify_file(doc.size_bytes, doc.read_only),
        size_bytes: doc.size_bytes,
        doc: Some(doc),
    };
    Ok(TodaysFile { path, opened })
}

pub use jotra_storage::note_ops::TodaysFileAt;

/// Finds Today's File without opening or minting it
/// ([`jotra_storage::note_ops::find_todays_file`]).
///
/// # Errors
///
/// The configured name is already on something that is not a note file.
pub fn find_todays_file(state: &AppState, now: DateTime<Utc>) -> Result<TodaysFileAt, String> {
    jotra_storage::note_ops::find_todays_file(&state.notes_root(), now, state.default_extension())
        .map_err(|error| match error {
            jotra_storage::errors::StorageError::NoteNameTaken { name, .. } => name_is_taken(&name),
            other => other.to_string(),
        })
}

/// [`open_or_mint_dated_note`] for the menu item and the command that share it.
pub fn todays_note_inner(state: &AppState, now: DateTime<Utc>) -> Result<TodaysFile, String> {
    open_or_mint_dated_note(state, now)
}

/// The tab on `path`, when the file is not there any more. The tab holds its
/// text, so what would make the file goes to the tab: an empty file beside it
/// would be a second tab on the same path.
fn tab_without_its_file(state: &AppState, path: &Path) -> Result<Option<BufferDocument>, String> {
    if path.symlink_metadata().is_ok() {
        return Ok(None);
    }
    state
        .lock_store()
        .find_active_by_source_path(&path_text(path))
        .map_err(|e| e.to_string())
}

/// Starts watching a freshly minted note, so its first line can be answered
/// for once.
fn watch_for_retitle(state: &AppState, doc: &BufferDocument) {
    if let Some(path) = doc.source_path.as_deref() {
        state.retitle_watch.watch(Path::new(path));
    }
}

/// Creates the note a `[[…]]` target names, in the folder that target names,
/// and opens it.
///
/// This is what an editor offers on a `[[…]]` that names no note, so what it
/// creates has to be what the target resolves to afterwards. Two halves of
/// that: a target written with an extension keeps it, because the one strip
/// happens here and stripping it in the editor too named a file the link does
/// not reach; and a target that names a folder is created in that folder,
/// because a target carrying a `/` only resolves to a note whose own folders
/// end the same way. The folders are created on the way, as `create_note`
/// already creates the notes folder itself.
///
/// `target` arrives from the editor already parsed once — no alias, no
/// heading, the extension left on — which is the shape
/// [`jotra_core::notes::note_location_from_link`] reads.
///
/// The one mint that does not follow the configured format: a link resolves to
/// Markdown, so the note it makes is Markdown (ADR-041 §2).
pub fn new_note_from_link_inner(state: &AppState, target: &str) -> Result<BufferDocument, String> {
    let now = Utc::now();
    let location = jotra_core::notes::note_location_from_link(target, now);
    let root = state.notes_root();
    let mut folder = root.clone();
    for part in &location.folder {
        folder.push(part);
    }
    let folder = folder_inside_notes(&root, folder)?;
    let extension = FileExtension::Md.as_str();
    let path = folder.join(format!("{}.{extension}", location.stem));
    match tab_without_its_file(state, &path)? {
        Some(doc) => Ok(doc),
        None => create_note_at_in(state, &folder, &location.stem, extension),
    }
}

/// What a target is answered with when the folder it names is not in the notes
/// folder after all.
const FOLDER_IS_OUTSIDE: &str = "That link points outside your folder.";

/// `folder` if it is inside the notes folder, refused otherwise.
///
/// The segments are already sanitised names with no separator and no `..` in
/// them, so the only way out of the folder is a symlink standing where one of
/// them lands. [`resolve_for_containment`] resolves the deepest part of the
/// path that exists, symlinks included, and leaves the names nothing has
/// created yet, which is what makes the answer honest for a folder that is
/// about to be created.
fn folder_inside_notes(root: &Path, folder: PathBuf) -> Result<PathBuf, String> {
    if folder == root {
        return Ok(folder);
    }
    let inside = match (
        resolve_for_containment(&folder),
        resolve_for_containment(root),
    ) {
        (Some(candidate), Some(root)) => Path::new(&candidate).starts_with(Path::new(&root)),
        _ => false,
    };
    if inside {
        Ok(folder)
    } else {
        warn!(
            folder = %file_name_only(&folder.to_string_lossy()),
            "refused a note folder outside the notes folder"
        );
        Err(FOLDER_IS_OUTSIDE.to_string())
    }
}

/// Mints `stem` as a note in `folder`, records it and opens it.
///
/// The file exists on disk before this returns, which is what `New Note`
/// promises: it is in Finder immediately, not on the first keystroke and not
/// at quit (ADR-028 §3).
fn create_note_at(state: &AppState, folder: &Path, stem: &str) -> Result<BufferDocument, String> {
    create_note_at_in(state, folder, stem, state.default_extension().as_str())
}

/// [`create_note_at`] in a format the caller names rather than the configured
/// one, `extension` without its dot.
///
/// Two callers name one: the note a `[[…]]` makes is Markdown, because links
/// resolve to Markdown and a `.txt` target would be unreachable from the link
/// that made it; and a typed name that spells its own extension is minted in
/// that format (ADR-041 §2).
fn create_note_at_in(
    state: &AppState,
    folder: &Path,
    stem: &str,
    extension: &str,
) -> Result<BufferDocument, String> {
    let stamp = ignore_stamper(state);
    let lock = WriteLock::in_data_folder(&state.jotra_dir);
    let path = note_ops::create_note(
        folder,
        stem,
        extension,
        WriteOrigin::Editor,
        Some(&stamp),
        Some(&lock),
    )
    .map_err(|e| note_failure_message(&e))?;
    open_made_note(state, &path)
}

/// Makes an empty file called exactly `stem` in `folder`, in the format
/// `extension` names. A name the folder holds already is refused.
fn make_empty_file(
    state: &AppState,
    folder: &Path,
    stem: &str,
    extension: &str,
) -> StorageResult<PathBuf> {
    let stamp = ignore_stamper(state);
    let lock = WriteLock::in_data_folder(&state.jotra_dir);
    create_note_guarded(
        CreateNote {
            notes_root: folder,
            stem,
            extension,
            content: "",
            origin: WriteOrigin::Editor,
            on_taken_name: TakenName::Refuse,
            history: None,
            lock: Some(&lock),
        },
        Some(&stamp),
    )
}

/// Opens the empty file just made at `path` in a tab of its own.
fn open_made_note(state: &AppState, path: &Path) -> Result<BufferDocument, String> {
    let canonical = canonicalize_for_authorization(path).map_err(|e| e.to_string())?;

    let mut mgr = BufferManager::new().with_event_bus(state.event_bus.clone());
    let doc = mgr
        .open_external(canonical.clone())
        .map_err(|e| e.to_string())?;
    let inserted = state.lock_store().open_from_path_unindexed(&doc);
    inserted.map_err(|e| e.to_string())?;

    state.authorized_paths.record_blessed_source(canonical);
    state.record_disk_state_bytes(&doc.id, path, b"");
    state.follow_note_file(&doc);

    // The write is stamped into the watcher's ignore set, so the watcher never
    // reports the file Jotra itself just made and the index would not hear of
    // the note until the next walk of the folder. It is indexed here instead,
    // after the lock on the note rows has gone, and announced for the same
    // reason: nothing else tells the sidebar the file exists.
    if holds_own_write(state, path) {
        if let Err(error) = state.notes_index.index_path(path) {
            warn!(
                path = %file_name_only(&path.to_string_lossy()),
                %error,
                "a new note could not be indexed"
            );
        }
        announce_indexed(&state.event_bus, [notes_index::index_key(path)]);
    }
    Ok(doc)
}

/// IPC: [`new_note_inner`].
#[tauri::command]
pub async fn new_note<R: Runtime>(app: AppHandle<R>) -> Result<BufferDocument, String> {
    run_blocking(app, ERR_WRITE_FAILED, new_note_inner).await
}

/// IPC: [`todays_note_inner`].
#[tauri::command]
pub async fn todays_note<R: Runtime>(app: AppHandle<R>) -> Result<TodaysFile, String> {
    run_blocking(app, ERR_WRITE_FAILED, |state| {
        todays_note_inner(state, Utc::now())
    })
    .await
}

/// IPC: [`new_note_from_link_inner`].
#[tauri::command]
pub async fn new_note_from_link<R: Runtime>(
    app: AppHandle<R>,
    target: String,
) -> Result<BufferDocument, String> {
    run_blocking(app, ERR_WRITE_FAILED, move |state| {
        new_note_from_link_inner(state, &target)
    })
    .await
}

/// Renames a note's file and the row that points at it.
///
/// The move goes through the same guard a save does, so a rename cannot carry
/// a file another process rewrote out from under Jotra
/// ([`note_ops::rename_note`]). The row's file and title are then written
/// together, and the tab keeps its content, cursor and undo history because
/// the note's id never changes and the editor is never reloaded.
///
/// In the notes folder the name is a title, cleaned as every title is, but for
/// the name the note has already and one dotfile's for another
/// ([`is_kept_as_typed`]). Anywhere else it is the file's whole name, taken as
/// it was typed ([`typed_file_name`]). A note with no file yet gets one under
/// the name ([`make_named_file`]).
///
/// The row write moves the note's index row with it, and a file in the notes
/// folder is announced under both names once it has: the watcher drops the
/// rename, so this is how the graph and the backlinks hear of it. The tree of
/// the opened folder hears of both names too ([`announce_opened_folder`]).
pub fn rename_note_inner(
    state: &AppState,
    id: &str,
    title: &str,
) -> Result<BufferDocument, String> {
    rename_and_announce(state, id, NewName::Typed(title)).map(|renamed| renamed.doc)
}

/// What a rename of a tab's file answers.
#[derive(Debug, Clone, Serialize)]
pub struct RenamedFile {
    /// Where the file is now.
    pub path: String,
    /// The row that follows the file, which a rename asked for by its id has.
    pub doc: Option<BufferDocument>,
    /// What `Undo rename` hands back to put this rename back, or `None` when
    /// nothing moved. The path the undo touches stays in Rust
    /// ([`crate::security::AuthorizedPaths::hold_rename_undo`]).
    pub undo_token: Option<String>,
}

/// [`rename_note_inner`], held as the rename `Undo rename` puts back.
pub fn rename_note_with_undo(
    state: &AppState,
    id: &str,
    title: &str,
) -> Result<RenamedFile, String> {
    let renamed = rename_and_announce(state, id, NewName::Typed(title))?;
    let path = note_path(&renamed.doc)?;
    let undo_token = match &renamed.was {
        Some(was) => hold_undo(state, &was.path, &path, &[]),
        None => {
            state.authorized_paths.clear_rename_undo();
            None
        }
    };
    Ok(RenamedFile {
        path,
        doc: Some(renamed.doc),
        undo_token,
    })
}

/// What a rename calls the file.
#[derive(Debug, Clone, Copy)]
enum NewName<'a> {
    /// What a person typed, which becomes a title in the notes folder and is
    /// the whole file name outside it.
    Typed(&'a str),
    /// The first line of the file's own text, a title wherever the file is
    /// ([`first_line_file_name`]).
    FirstLine(&'a str),
    /// The whole file name, which an undo restores as Rust recorded it.
    Exactly(&'a str),
}

/// A rename that landed.
struct RenamedRow {
    /// Where the file was, or `None` for a file made under the name.
    was: Option<EarlierPlace>,
    /// The row, following the file.
    doc: BufferDocument,
}

/// Where a renamed file was.
struct EarlierPlace {
    path: PathBuf,
    /// The key the notes index had it under, read while it was still there.
    key: String,
}

/// A rename of a row's file, announced once nothing is held.
fn rename_and_announce(
    state: &AppState,
    id: &str,
    name: NewName<'_>,
) -> Result<RenamedRow, String> {
    let renamed = rename_row(state, id, name, &record_rename)?;
    announce_rename(state, &renamed)?;
    Ok(renamed)
}

/// Renames the file Jotra minted at `minted` for note `id`, whose turn this is,
/// to `title`, the first line of its text. `None` when the row names another
/// file by now: the name a person typed while the line was read stays.
pub(crate) fn rename_unnamed_note(
    state: &AppState,
    turn: Turn,
    minted: &Path,
    title: &str,
) -> Result<Option<BufferDocument>, String> {
    let row = state.lock_store().get(turn.key());
    let path = row.map_err(|e| e.to_string())?.source_path;
    if path.as_deref().map(Path::new) != Some(minted) {
        return Ok(None);
    }
    let renamed = rename_row_in_turn(state, &turn, NewName::FirstLine(title), &record_rename)?;
    drop(turn);
    announce_rename(state, &renamed)?;
    Ok(Some(renamed.doc))
}

/// Tells the sidebar, the graph and the tree of the opened folder what became
/// of a renamed file. Called with no lock held, as [`announce_opened_folder`].
fn announce_rename(state: &AppState, renamed: &RenamedRow) -> Result<(), String> {
    let to = note_path(&renamed.doc)?;
    if path_is_inside_notes(state, &to) {
        let was = renamed.was.as_ref().map(|was| was.key.clone());
        let now = notes_index::index_key(Path::new(&to));
        announce_indexed(&state.event_bus, was.into_iter().chain([now]));
    }
    let was = renamed.was.as_ref().map(|was| was.path.as_path());
    let paths: Vec<&Path> = was.into_iter().chain([Path::new(&to)]).collect();
    announce_opened_folder(state, &paths);
    Ok(())
}

/// Tells the tree and the file search of the opened folder what became of
/// `paths`, rather than leaving it to that folder's watcher, which waits for
/// the folder to go quiet and may not be running. A path the folder does not
/// hold, or one its tree leaves out, says nothing.
///
/// Called with no lock held: the subscribers read the store and the disk.
fn announce_opened_folder(state: &AppState, paths: &[&Path]) {
    let root = crate::poison::recover_poison(
        state.workspace_root.lock(),
        "commands::notes::announce_opened_folder",
    )
    .clone();
    let Some(root) = root else {
        return;
    };
    let kind = crate::commands::workspace::workspace_kind(state, &root);
    for event in paths
        .iter()
        .filter_map(|path| crate::watcher::handler::classify_workspace_event(path, &root, kind))
    {
        state.event_bus.emit(event);
    }
}

/// How a rename records itself on the row.
///
/// A seam, so the compensating rename-back can be exercised: the failure it
/// answers is a database write failing between the file moving and the row
/// following it, which nothing else can provoke. Its arguments are the row,
/// the file's new path, the new title, and what the index needs to know of the
/// two paths and of the file's text ([`BufferStore::move_to_file`]).
pub type RecordRename<'a> =
    &'a dyn Fn(&BufferStore, &str, &str, &str, &MovedFile, &str) -> StorageResult<()>;

/// The real recording: the row's file and title in one write.
fn record_rename(
    store: &BufferStore,
    id: &str,
    source_path: &str,
    title: &str,
    moved: &MovedFile,
    text: &str,
) -> StorageResult<()> {
    store.move_to_file(id, source_path, title, moved, text)
}

/// [`rename_note_inner`] with the row write handed in.
///
/// The file moves before the row does, so there is a moment where the row
/// names a file that is no longer there. If the row write fails, the file is
/// renamed back: leaving it moved would leave a note whose row points at
/// nothing, which is a note nobody can open again. The compensating move is
/// stamped like any other, and a failure of *it* is reported alongside the
/// original, because at that point the two disagree and only a person can say
/// which is right.
///
/// Runs in the note's turn ([`AppState::buffer_writes`]): a save of the note
/// still landing finishes at the old path before the file moves, and the next
/// one finds the row on the new path. The guard, the stamps and the index's
/// text share one read of the file. The file is read and moved with the store
/// free, and only the row is written under it (ADR-047).
pub fn rename_note_recording(
    state: &AppState,
    id: &str,
    title: &str,
    record: RecordRename<'_>,
) -> Result<BufferDocument, String> {
    rename_row(state, id, NewName::Typed(title), record).map(|renamed| renamed.doc)
}

/// [`rename_note_recording`] for a name typed or restored.
fn rename_row(
    state: &AppState,
    id: &str,
    name: NewName<'_>,
    record: RecordRename<'_>,
) -> Result<RenamedRow, String> {
    rename_row_in_turn(state, &state.buffer_writes.turn(id), name, record)
}

/// [`rename_row`] for a caller already holding the note's turn.
fn rename_row_in_turn(
    state: &AppState,
    turn: &Turn,
    name: NewName<'_>,
    record: RecordRename<'_>,
) -> Result<RenamedRow, String> {
    let id = turn.key();
    let doc = state.lock_store().get(id).map_err(|e| e.to_string())?;
    let Some(from) = doc.source_path.clone() else {
        return make_named_file(state, id, name, record);
    };
    // A rename rewrites where the file is, so it passes the gate a save does:
    // a file in the notes folder, or one an open tab holds. The id comes from
    // the webview, and a closed tab's file is not one it may move.
    crate::commands::file::authorize_source_write(state, &from)?;
    let from = PathBuf::from(from);
    let from_key = notes_index::index_key(&from);

    let rename = StampedRename::prepare(state, &from, name, state.disk_state(id))?;
    let text = rename
        .prepared
        .bytes()
        .map(|bytes| {
            let encoding = state.open_tabs().encoding_of(id, bytes);
            indexable_text_of(&doc, encoding.unwrap_or_else(TextEncoding::utf8), bytes)
        })
        .unwrap_or_default();
    // The store is waited for before the file moves, so that the row goes with
    // it at once.
    row_may_go(&state.lock_store(), id, &from, rename.prepared.to())?;
    let to = rename.commit(state)?;
    let doc = row_follows(state, turn, &from, &to, &text, record)?;
    forget_old_spelling(state, &from, &from_key, &to);
    Ok(RenamedRow {
        was: Some(EarlierPlace {
            path: from,
            key: from_key,
        }),
        doc,
    })
}

/// Puts the row of the note whose turn this is on `to`, where its file went
/// from `from`, the rows closed tabs left on that file with it, and then the
/// tab. `text` is what the index records for the file.
///
/// The file moved with the store free, so what the rows name is looked at once
/// more in the hold that writes them. A row that cannot go gets its file back
/// under the name it has.
fn row_follows(
    state: &AppState,
    turn: &Turn,
    from: &Path,
    to: &Path,
    text: &str,
    record: RecordRename<'_>,
) -> Result<BufferDocument, String> {
    let id = turn.key();
    let moved = MovedFile::between(&state.notes_root(), Some(from), to);
    let recorded = {
        let store = state.lock_store();
        row_may_go(&store, id, from, to)
            .and_then(|()| {
                record(&store, id, &path_text(to), &note_name(to), &moved, text)
                    .map_err(|e| e.to_string())
            })
            .map(|()| {
                closed_rows_follow(&store, from, to);
                store.get(id).map_err(|e| e.to_string())
            })
    };
    let renamed = recorded.map_err(|cause| undo_rename(to, from, &ignore_stamper(state), cause))?;

    crate::commands::buffer::versions_follow(state, from, to);
    crate::commands::buffer::release_left_path(state, from);
    if let Ok(canonical) = canonicalize_for_authorization(to) {
        state.authorized_paths.record_blessed_source(canonical);
    }
    // The bytes did not move, so the digest still describes the file; only the
    // metadata around it is re-read. Nothing is recorded for a note Jotra has
    // not read this launch, which leaves its first save to read the file.
    if let Some(previous) = state.disk_state(id) {
        state.record_disk_state(id, to, previous.hash, previous.size);
    }
    // The tab follows the file to its new name. Without this the registry
    // keeps answering for the old one: changes to the renamed file reach no
    // tab, and a later note taking the old name has them delivered to this
    // one instead.
    state.follow_note_path(id, to);
    // Whoever looked for the file between the move and the row write found it
    // gone and marked the tab.
    state.observe_source_file(id, to);
    crate::instance::tab_moved(state, from, to);
    renamed
}

/// Whether the row of note `id` can go to `to`, where its file goes from
/// `from`: it is still on that file, or a watcher took it along already, and no
/// other tab is on `to`, where the two would each save over the other. Names the
/// platform takes for one are one.
fn row_may_go(store: &BufferStore, id: &str, from: &Path, to: &Path) -> Result<(), String> {
    let row = store.get(id).map_err(|e| e.to_string())?;
    let at = row.source_path.as_deref().map(Path::new);
    if at != Some(from) && at != Some(to) {
        return Err(format!(
            "{ERR_FILE_CHANGED_ON_DISK}: the file went elsewhere while it was renamed"
        ));
    }
    let open = store
        .list_by_status(BufferStatus::Active)
        .map_err(|e| e.to_string())?;
    let is_taken = open
        .iter()
        .filter(|row| row.id != id)
        .filter_map(|row| row.source_path.as_deref())
        .any(|held| is_same_path(Path::new(held), to));
    match is_taken {
        true => Err(name_is_in_a_tab(to)),
        false => Ok(()),
    }
}

/// What a name the file of another tab has is answered with.
fn name_is_in_a_tab(path: &Path) -> String {
    format!(
        "Pick another name: \"{}\" is open in a tab.",
        note_name(path)
    )
}

/// Refuses `path` for a file made for note `id` while another tab is on it. A
/// tab whose file is gone keeps the name, and two tabs on one file would each
/// save over the other.
///
/// The names compare as the ones in the folder do when a file is made there,
/// in any case and any Unicode form.
fn refuse_name_in_a_tab(store: &BufferStore, id: &str, path: &Path) -> Result<(), String> {
    let asked_for = links::name_key(&path_text(path));
    let open = store
        .list_by_status(BufferStatus::Active)
        .map_err(|e| e.to_string())?;
    let held = open
        .into_iter()
        .filter(|row| row.id != id)
        .filter_map(|row| row.source_path)
        .find(|held| links::name_key(held) == asked_for);
    match held {
        Some(held) => Err(name_is_in_a_tab(Path::new(&held))),
        None => Ok(()),
    }
}

/// Takes `from_key` out of the index after a rename that only spelled the name
/// differently: the old name leads to the file under its new one there, so the
/// move of its row never meets the entry the old one was kept under.
fn forget_old_spelling(state: &AppState, from: &Path, from_key: &str, to: &Path) {
    let key = notes_index::index_key(to);
    if key == from_key || notes_index::index_key(from) != key {
        return;
    }
    if let Err(error) = state.notes_index.forget_key(from_key) {
        warn!(
            path = %file_name_only(from_key),
            %error,
            "the notes index kept a renamed note's old spelling"
        );
    }
}

/// Makes the file of note `id`, which has none yet, under the name typed for
/// its tab, and puts the row on it.
///
/// The name becomes what it would for a new file: cleaned, in the format it
/// spells or else the configured one ([`requested_note_name`]), in the notes
/// folder. One the folder or another tab already has is refused, as it is for
/// a rename.
///
/// The file is empty. What was typed before it was made reaches it with the
/// note's next save, which waits for this turn and then finds the row on it.
fn make_named_file(
    state: &AppState,
    id: &str,
    name: NewName<'_>,
    record: RecordRename<'_>,
) -> Result<RenamedRow, String> {
    let (NewName::Typed(typed) | NewName::FirstLine(typed) | NewName::Exactly(typed)) = name;
    let (stem, extension) = requested_note_name(typed, state.default_extension().as_str())
        .ok_or_else(|| NAME_IS_EMPTY.to_string())?;
    let root = state.notes_root();
    let asked_for = root.join(format!("{stem}.{extension}"));
    refuse_name_in_a_tab(&state.lock_store(), id, &asked_for)?;
    let made =
        make_empty_file(state, &root, &stem, extension).map_err(|e| note_failure_message(&e))?;
    let path = canonicalize_for_authorization(&made).map_err(|e| e.to_string())?;
    let moved = MovedFile::between(&root, None, Path::new(&path));

    let recorded = {
        let store = state.lock_store();
        // A tab that opened the file since it was made keeps it.
        refuse_name_in_a_tab(&store, id, Path::new(&path))?;
        record(&store, id, &path, &note_name(&made), &moved, "").and_then(|()| store.get(id))
    };
    let doc = recorded.map_err(|error| {
        take_back_empty(&made);
        error.to_string()
    })?;
    state.record_disk_state_bytes(id, &made, b"");
    state.follow_note_path(id, Path::new(&path));
    state.authorized_paths.record_blessed_source(path);
    Ok(RenamedRow { was: None, doc })
}

/// Removes the file just made at `path`, which no row came to name, so that
/// asking again finds the name free. One something has been written to since
/// stays.
fn take_back_empty(path: &Path) {
    if !std::fs::metadata(path).is_ok_and(|file| file.len() == 0) {
        return;
    }
    if let Err(error) = std::fs::remove_file(path) {
        warn!(
            path = %file_name_only(&path_text(path)),
            %error,
            "a file no tab took is still in the folder"
        );
    }
}

/// A rename that passed its checks and stamped both names, up to the move.
struct StampedRename {
    prepared: PreparedRename,
    /// The digest and the two keys it was stamped under, to stamp them again.
    /// `None` when nothing was stamped.
    stamps: Option<(jotra_core::hash::Sha256Digest, [String; 2])>,
}

impl StampedRename {
    /// Reads the file, so it runs before the store is taken (ADR-047).
    fn prepare(
        state: &AppState,
        from: &Path,
        name: NewName<'_>,
        last_known: Option<DiskState>,
    ) -> Result<Self, String> {
        let stamp = ignore_stamper(state);
        let prepared = prepare_named(state, from, name, last_known, Some(&stamp))?;
        let stamps = prepared
            .stamped_digest()
            .map(|digest| (digest, [ignore_key(from), ignore_key(prepared.to())]));
        Ok(Self { prepared, stamps })
    }

    /// Moves the file and answers where it is.
    ///
    /// The wait for the store before it can outlast the stamps, so both names
    /// are stamped again first with the digest already taken.
    fn commit(self, state: &AppState) -> Result<PathBuf, String> {
        let asked_for = self.prepared.to().to_path_buf();
        let digest = self.prepared.stamped_digest();
        if let Some((digest, keys)) = self.stamps {
            stamp_digest(state, keys, digest);
        }
        let to = self
            .prepared
            .commit()
            .map_err(|e| note_failure_message(&e))?;
        // The watcher names the file as the disk spells it.
        if let Some(digest) = digest.filter(|_| to != asked_for) {
            stamp_digest(state, [ignore_key(&to)], digest);
        }
        Ok(to)
    }
}

/// Takes the rows of closed tabs along with the file they name. The file has
/// its new name by then, so a row that cannot be written is logged and the
/// rename stands.
fn closed_rows_follow(store: &BufferStore, from: &Path, to: &Path) {
    if let Err(error) = note_ops::move_closed_rows(store, from, to) {
        warn!(
            path = %file_name_only(&path_text(to)),
            %error,
            "a closed tab still names a renamed file by its old name"
        );
    }
}

/// The checks and the stamps of a rename of `from` to `name`, up to the move.
fn prepare_named(
    state: &AppState,
    from: &Path,
    name: NewName<'_>,
    last_known: Option<DiskState>,
    before_write: BeforeWrite<'_>,
) -> Result<PreparedRename, String> {
    let whole_name = match name {
        NewName::Exactly(name) => name.to_string(),
        NewName::FirstLine(title) => {
            first_line_file_name(from, title).ok_or_else(|| NAME_IS_EMPTY.to_string())?
        }
        NewName::Typed(title)
            if path_is_inside_notes(state, &path_text(from)) && !is_kept_as_typed(from, title) =>
        {
            let stem = rename_stem(from, title).ok_or_else(|| NAME_IS_EMPTY.to_string())?;
            return note_ops::prepare_rename(
                from,
                &stem,
                last_known,
                WriteOrigin::Editor,
                before_write,
            )
            .map_err(|e| note_failure_message(&e));
        }
        NewName::Typed(name) => {
            typed_file_name(from, name, cfg!(windows)).map_err(|refusal| refusal.to_string())?
        }
    };
    note_ops::prepare_rename_to(
        from,
        &whole_name,
        last_known,
        WriteOrigin::Editor,
        before_write,
    )
    .map_err(|e| note_failure_message(&e))
}

/// The watcher's key for the file at `path`.
fn ignore_key(path: &Path) -> String {
    jotra_core::watcher::ignore::source_key(&crate::watcher::handler::ignore_key_path(path))
}

/// Stamps `keys` with `digest` now: no read and no hash, so it may run under
/// the store.
fn stamp_digest(
    state: &AppState,
    keys: impl IntoIterator<Item = String>,
    digest: jotra_core::hash::Sha256Digest,
) {
    let now = std::time::Instant::now();
    let mut ignore =
        crate::poison::recover_poison(state.watcher_ignore.lock(), "commands::notes::stamp_digest");
    for key in keys {
        ignore.record_digest(key, digest, now);
    }
}

/// Puts a renamed file back under the name its row still holds, and answers
/// `cause` with what became of the file when it could not be put back.
fn undo_rename(to: &Path, from: &Path, stamp: &impl Fn(&Path, &[u8]), cause: String) -> String {
    if to == from {
        return cause;
    }
    let bytes = std::fs::read(to).unwrap_or_default();
    stamp(to, &bytes);
    stamp(from, &bytes);
    match note_ops::rename_file(to, from) {
        Ok(()) => {
            tracing::warn!(
                path = %file_name_only(&to.to_string_lossy()),
                error = %cause,
                "the row could not follow the rename; the file was put back"
            );
            cause
        }
        Err(undo) => {
            tracing::error!(
                path = %file_name_only(&to.to_string_lossy()),
                error = %cause,
                undo = %undo,
                "the row could not follow the rename and the file could not be put back"
            );
            format!("{cause}; the file is now at {}", to.display())
        }
    }
}

/// IPC: [`rename_note_with_undo`].
#[tauri::command]
pub async fn rename_note<R: Runtime>(
    app: AppHandle<R>,
    id: String,
    title: String,
) -> Result<RenamedFile, String> {
    run_blocking(app, ERR_WRITE_FAILED, move |state| {
        rename_note_with_undo(state, &id, &title)
    })
    .await
}

/// One note a rename left exactly as it was, and the code saying why.
///
/// A file the rewrite could not take is named rather than dropped: a link
/// still pointing at a name no note answers to is the thing the person has to
/// be told about, and told about once, in a list they can act on (spec 627).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SkippedFile {
    /// The file, as the editor spells paths.
    pub path: String,
    /// One of the save failure codes ([`crate::commands::buffer::failure_code`]),
    /// [`ERR_LINK_NOT_FOUND`], [`ERR_LINK_NAME_NOT_UNIQUE`] or
    /// [`ERR_NOT_A_NOTE`].
    pub reason: String,
    /// The other file the reason is about, for a reason that is about one:
    /// [`ERR_LINK_NAME_NOT_UNIQUE`] names the note a link could have meant
    /// instead. A file the app does not list is not a reason anybody can act
    /// on until it is named.
    pub other_path: Option<String>,
}

/// The reason for a file the index named that holds no link to the renamed
/// note. Not a save failure: nothing was refused, there was nothing to write.
/// It is still reported, because from the outside a file left as it was is a
/// file left as it was, whichever of the two happened.
pub const ERR_LINK_NOT_FOUND: &str = "ERR_LINK_NOT_FOUND";

/// The reason for a file holding a link that names the renamed note and a note
/// the index has not heard of. Which of the two the link means is the question
/// the index exists to answer, and it cannot: the file is left as it is and
/// named, rather than rewritten on a guess (ADR-034).
pub const ERR_LINK_NAME_NOT_UNIQUE: &str = "ERR_LINK_NAME_NOT_UNIQUE";

/// What a rename did to the notes that link to the renamed one.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RenamePropagationDto {
    /// Where the renamed note is now.
    pub renamed_path: String,
    /// How many notes were rewritten.
    pub updated: u32,
    /// Which notes were rewritten, in the order they were written. This is
    /// what `Undo rename` runs back over: the undo touches the files the
    /// rename touched and no others.
    pub updated_paths: Vec<String>,
    /// The notes that were left as they were, each with its reason.
    pub skipped: Vec<SkippedFile>,
    /// What `Undo rename` hands back to put this rename back, or `None` when
    /// there is nothing to undo. The paths the undo touches stay in Rust
    /// ([`crate::security::AuthorizedPaths::hold_rename_undo`]).
    pub undo_token: Option<String>,
}

/// What a rename with links says about a file the notes folder does not hold.
/// A file opened from elsewhere has no links to rewrite and is renamed by its
/// tab instead.
pub const NOT_IN_FOLDER_TO_RENAME: &str =
    "Only files in your folder can be renamed with their links.";

/// What an undo says when the token names no rename it can put back.
pub const NO_RENAME_TO_UNDO: &str = "There is no rename to undo.";

/// The notes that link to the note at `path`, each once, in path order.
///
/// Only links the index resolved to this note. A link that names this note and
/// another resolves to neither and is never rewritten: picking one is what
/// silently rewrites the wrong file (ADR-034). The renamed note is in the list
/// when it links to itself, and the caller decides what that means.
///
/// Only files of the folder Jotra uses, whatever the index names: a file of a
/// folder Jotra left can still have a row, and a rename writes to every file
/// named here. The path is compared before it is resolved, so a folder left on
/// a disk that no longer answers is not asked.
fn linking_notes(state: &AppState, path: &Path) -> Result<Vec<PathBuf>, String> {
    let key = notes_index::index_key(path);
    let rows = state
        .notes_index
        .links_to(&key)
        .map_err(|e| e.to_string())?;
    let linking: std::collections::BTreeSet<String> =
        rows.into_iter().map(|row| row.from_path).collect();
    Ok(linking
        .into_iter()
        .filter(|from| state.is_within_notes(from) && path_is_inside_notes(state, from))
        .map(PathBuf::from)
        .collect())
}

/// Every note of the folder Jotra uses that a link could reach. A file of a
/// folder Jotra left never decides what a link means, as [`linking_notes`]
/// never names one.
fn notes_in_folder(state: &AppState) -> StorageResult<Vec<String>> {
    let mut notes = state.notes_index.note_paths()?;
    notes.retain(|path| state.is_within_notes(path));
    Ok(notes)
}

/// How many notes link to the note at `path`, the note itself left out.
///
/// Shown before the rename, so the offer to update them names a number the
/// person can check against the backlink list.
pub fn count_links_to_inner(state: &AppState, path: &str) -> Result<u32, String> {
    let key = notes_index::index_key(Path::new(path));
    let others = linking_notes(state, Path::new(path))?
        .into_iter()
        .filter(|from| notes_index::index_key(from) != key)
        .count();
    Ok(others as u32)
}

/// IPC: [`count_links_to_inner`]. Off the main thread, because every file that
/// links to the note is looked up on disk.
#[tauri::command]
pub async fn count_links_to<R: Runtime>(app: AppHandle<R>, path: String) -> Result<u32, String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        count_links_to_inner(state, &path)
    })
    .await
}

/// Renames the note at `path` and rewrites the notes that link to it.
///
/// The list of linking notes is read before the file moves, because the index
/// keys those rows on the path the note has now. The rename itself is S1 U7's:
/// the file moves through the same guard a save does, and the row and the tab
/// follow it. Only then does anything else get rewritten, so a refused rename
/// leaves every other note untouched.
///
/// A rewrite that fails leaves the rename standing and the file it could not
/// take in `skipped`. The alternative — putting the rename back — would undo
/// something that worked because something else did not.
///
/// `update_links` answers for the other notes only. A note that links to
/// itself follows its own rename either way: leaving that one behind would
/// break a link inside the very file the person just renamed, and the offer
/// they turned down never mentioned it — the count is of other notes.
pub fn rename_note_with_links_inner(
    state: &AppState,
    path: &str,
    new_name: &str,
    update_links: bool,
) -> Result<RenamePropagationDto, String> {
    if !path_is_inside_notes(state, path) {
        return Err(NOT_IN_FOLDER_TO_RENAME.to_string());
    }
    let from = Path::new(path);
    let from_key = notes_index::index_key(from);
    let linking: Vec<PathBuf> = linking_notes(state, from)?
        .into_iter()
        .filter(|link_from| update_links || notes_index::index_key(link_from) == from_key)
        .collect();
    let candidates = notes_in_folder(state).map_err(|e| e.to_string())?;
    let mut outcome =
        rename_and_propagate(state, from, NewName::Typed(new_name), linking, candidates)?;
    outcome.undo_token = hold_undo(state, from, &outcome.renamed_path, &outcome.updated_paths);
    Ok(outcome)
}

/// Records what an undo of a rename may touch, and answers its token: the file
/// `from`, now at `renamed`, and the files in `updated`, which the rename
/// rewrote. A rename that moved nothing and rewrote nothing has nothing to
/// undo, and clears any earlier one: the undo on offer is always the last
/// rename's.
fn hold_undo(state: &AppState, from: &Path, renamed: &str, updated: &[String]) -> Option<String> {
    let previous_name = from
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    match previous_name {
        Some(previous_name) if !updated.is_empty() || renamed != path_text(from) => {
            state.authorized_paths.hold_rename_undo(RenameUndo {
                renamed: PathBuf::from(renamed),
                previous_name,
                updated: updated.to_vec(),
            })
        }
        _ => {
            state.authorized_paths.clear_rename_undo();
            None
        }
    }
}

/// IPC: [`rename_note_with_links_inner`].
#[tauri::command]
pub async fn rename_note_with_links<R: Runtime>(
    app: AppHandle<R>,
    path: String,
    new_name: String,
    update_links: bool,
) -> Result<RenamePropagationDto, String> {
    run_blocking(app, ERR_WRITE_FAILED, move |state| {
        rename_note_with_links_inner(state, &path, &new_name, update_links)
    })
    .await
}

/// Puts a propagated rename back: the note takes its previous name again and
/// the notes the rename rewrote are rewritten in the opposite direction.
///
/// `token` is the `undo_token` of the rename being undone. It stands for what
/// Rust recorded when the rename ran, so the undo touches the files the rename
/// rewrote and no others, whatever the webview asks; it is spent here, once.
/// Each file goes through the same guarded write, so a file that changed since
/// the rename is refused here exactly as it would have been refused there, and
/// lands in `skipped` rather than losing the edit somebody made in between.
///
/// A rewritten file the folder in use does not hold is left as it is and named
/// in `skipped`.
///
/// The name comes back as Rust recorded it, whatever a typed one would have
/// become. A file outside the notes folder gets its name back and nothing else
/// ([`undo_rename_outside_notes`]).
pub fn undo_rename_with_links_inner(
    state: &AppState,
    token: &str,
) -> Result<RenamePropagationDto, String> {
    let undo = state
        .authorized_paths
        .take_rename_undo(token)
        .ok_or_else(|| NO_RENAME_TO_UNDO.to_string())?;
    if !path_is_inside_notes(state, &path_text(&undo.renamed)) {
        return undo_rename_outside_notes(state, &undo);
    }
    let from = undo.renamed.as_path();
    let previous_name = undo.previous_name.as_str();
    let (linking, elsewhere): (Vec<&String>, Vec<&String>) = undo
        .updated
        .iter()
        .partition(|path| path_is_inside_notes(state, path));
    let linking: Vec<PathBuf> = linking.into_iter().map(PathBuf::from).collect();
    // The undo already knows which files the rename rewrote and where the note
    // is, so it names them itself rather than asking the index again. An index
    // that lost the renamed note — a reindex that failed after the rename —
    // would otherwise answer that no link reaches it and put nothing back.
    let mut candidates = notes_in_folder(state).unwrap_or_default();
    candidates.extend(linking.iter().map(|file| notes_index::index_key(file)));
    let mut outcome = rename_and_propagate(
        state,
        from,
        NewName::Exactly(previous_name),
        linking,
        candidates,
    )?;
    outcome
        .skipped
        .extend(elsewhere.into_iter().map(|path| SkippedFile {
            path: path.clone(),
            reason: ERR_NOT_A_NOTE.to_string(),
            other_path: None,
        }));
    Ok(outcome)
}

/// Puts back the name of a file the notes folder does not hold.
///
/// Refused when the rename rewrote links. Jotra used another folder then, links
/// are written only in the one in use, and the old name alone would leave them
/// naming nothing.
///
/// The path is the one Rust recorded with the token. It is written while an
/// open tab may write it or the opened folder still holds it, and refused once
/// neither does: the folder can have been closed since, or have moved.
fn undo_rename_outside_notes(
    state: &AppState,
    undo: &RenameUndo,
) -> Result<RenamePropagationDto, String> {
    if !undo.updated.is_empty() {
        return Err(NOT_IN_FOLDER_TO_RENAME.to_string());
    }
    let from = undo.renamed.as_path();
    let text = path_text(from);
    if crate::commands::file::authorize_source_write(state, &text).is_err()
        && !path_is_inside_workspace(state, &text)
    {
        return Err(NOT_IN_FOLDER_TO_RENAME.to_string());
    }
    let to = rename_file_of(state, from, NewName::Exactly(&undo.previous_name))?;
    announce_opened_folder(state, &[from, &to]);
    Ok(RenamePropagationDto {
        renamed_path: path_text(&to),
        updated: 0,
        updated_paths: Vec::new(),
        skipped: Vec::new(),
        undo_token: None,
    })
}

/// IPC: [`undo_rename_with_links_inner`].
#[tauri::command]
pub async fn undo_rename_with_links<R: Runtime>(
    app: AppHandle<R>,
    token: String,
) -> Result<RenamePropagationDto, String> {
    run_blocking(app, ERR_WRITE_FAILED, move |state| {
        undo_rename_with_links_inner(state, &token)
    })
    .await
}

/// The path a link has to write to reach `file`, spelled the way the index
/// spells paths.
///
/// [`notes_index::index_key`] answers which file this is, and follows a
/// symlink to answer it. That is the wrong name for a link and the wrong name
/// to show: the target sits outside the notes folder, under a name no link in
/// the folder resolves to and no surface in the app displays. So the folder is
/// canonical and the file keeps the name it carries there.
fn in_folder_key(file: &Path) -> String {
    match (file.parent(), file.file_name()) {
        (Some(parent), Some(name)) => Path::new(&notes_index::index_key(parent))
            .join(name)
            .to_string_lossy()
            .into_owned(),
        _ => notes_index::index_key(file),
    }
}

/// The rename, then the rewrites, then the index.
///
/// The candidate list is read before the file moves, because it is what the
/// links meant while it was still where it was: a link is rewritten only when
/// it resolves to *this* note against the whole folder, so a bare `[[Note]]`
/// that reaches a second note of that name is left where it points.
fn rename_and_propagate(
    state: &AppState,
    from: &Path,
    new_name: NewName<'_>,
    linking: Vec<PathBuf>,
    mut candidates: Vec<String>,
) -> Result<RenamePropagationDto, String> {
    let from_key = notes_index::index_key(from);
    if !candidates.contains(&from_key) {
        candidates.push(from_key.clone());
    }
    candidates.sort_unstable();
    candidates.dedup();
    // What the index does not hold and a link could still mean. The index is a
    // record of the folder, not the folder itself: a note over the size it
    // takes, one written a moment ago, one behind a symlink it will not
    // follow. The walk reads the folder under the index's own rules, so a file
    // the index would never call a note cannot make a name ambiguous either.
    // The notes folder is the whole of it: the linking notes and the candidates
    // are its files alone, and a note renamed from anywhere else has none to
    // rewrite. Which file each one is is the canonical path's question, so a
    // symlink pointing at the note being renamed is that note rather than a
    // second one; what a link writes to reach it is the name it carries in the
    // folder, and that is what is carried on.
    let unindexed = walk_for_links(&linking, || {
        note_ops::files_named(&state.notes_root(), &links::candidate_name_keys(&from_key))
            .into_iter()
            .filter(|file| {
                let key = notes_index::index_key(file);
                key != from_key && !candidates.contains(&key)
            })
            .map(|file| in_folder_key(&file))
            .collect()
    });
    let renamed = rename_file_of(state, from, new_name)?;
    let new_name = jotra_core::notes::note_display_name(&path_text(&renamed));

    let stamp = ignore_stamper(state);
    let lock = WriteLock::in_data_folder(&state.jotra_dir);
    let mut updated_paths = Vec::new();
    let mut skipped = Vec::new();
    for file in linking {
        // The renamed note links to itself, and its file is not where it was
        // when the index named it.
        let is_self = notes_index::index_key(&file) == from_key;
        let file = match is_self {
            true => renamed.clone(),
            false => file,
        };
        let tab = open_note_id(state, &file);
        let _turn = tab.as_deref().map(|id| state.buffer_writes.turn(id));
        let tab = tab.as_deref().map(|id| TabOnFile { state, id });
        match note_ops::rewrite_links_in_file(
            &file,
            &note_ops::RewriteTarget {
                target: &from_key,
                new_name: &new_name,
                candidates: &candidates,
                unindexed: &unindexed,
            },
            tab.as_ref().map(TabOnFile::holding),
            None,
            Some(&stamp),
            Some(&state.note_history),
            Some(&lock),
        ) {
            Ok(LinkRewrite::Written) => updated_paths.push(path_text(&file)),
            // The index named the file, its text did not: a link that reads
            // like this note but reaches another one, or an index a moment
            // behind the folder. Either way the file was not rewritten, and a
            // file left holding its old links is the one thing this must not
            // keep to itself. The renamed note is not one of those files: the
            // list names the other notes, and naming itself there would put a
            // note in its own "left unchanged" line.
            Ok(LinkRewrite::NoLink) if is_self => {}
            Ok(LinkRewrite::NoLink) => skipped.push(SkippedFile {
                path: path_text(&file),
                reason: ERR_LINK_NOT_FOUND.to_string(),
                other_path: None,
            }),
            // A note of this name that the index does not hold: the file keeps
            // every link it has, and is named, because a link that might mean
            // the other note is not one to rewrite on a guess.
            Ok(LinkRewrite::NameNotUnique(other)) => skipped.push(SkippedFile {
                path: path_text(&file),
                reason: ERR_LINK_NAME_NOT_UNIQUE.to_string(),
                other_path: Some(other),
            }),
            Err(error) => {
                warn!(
                    path = %file_name_only(&file.to_string_lossy()),
                    error = %error,
                    "a note linking to the renamed one was left as it was"
                );
                skipped.push(SkippedFile {
                    path: path_text(&file),
                    reason: crate::commands::buffer::failure_code(&error).to_string(),
                    other_path: None,
                });
            }
        }
    }

    reindex_after_rename(state, &from_key, &renamed, &updated_paths);
    announce_opened_folder(state, &[from, &renamed]);
    Ok(RenamePropagationDto {
        renamed_path: path_text(&renamed),
        updated: updated_paths.len() as u32,
        updated_paths,
        skipped,
        undo_token: None,
    })
}

/// Open note `id`'s tab, as the rewrite of the links in its file asks about it.
struct TabOnFile<'a> {
    state: &'a AppState,
    id: &'a str,
}

impl TabOnFile<'_> {
    fn holding(&self) -> HoldingTab<'_> {
        HoldingTab {
            last_known: self.state.disk_state(self.id),
            encodings: self,
        }
    }
}

impl OpenFileEncodings for TabOnFile<'_> {
    fn encoding_of(&self, _file: &Path, bytes: &[u8]) -> Option<TextEncoding> {
        self.state.open_tabs().encoding_of(self.id, bytes)
    }

    fn wrote(&self, _file: &Path, bytes: &[u8], encoding: TextEncoding) {
        self.state.open_tabs().wrote(self.id, bytes, encoding);
    }
}

/// What `walk` answers when a link is going to be rewritten, and nothing
/// otherwise: it reads the whole folder, and only a rewrite asks what it finds.
fn walk_for_links(linking: &[PathBuf], walk: impl FnOnce() -> Vec<String>) -> Vec<String> {
    match linking.is_empty() {
        true => Vec::new(),
        false => walk(),
    }
}

/// Renames the file at `from`, taking its row and its tab with it when it has
/// one.
///
/// A file no tab has open moves with the rows its closed tabs left, or alone
/// when nothing ever opened it. Everything else goes through [`rename_row`],
/// so one rename is one code path however it was asked for. Nothing is
/// announced here: the caller announces the rename with the notes it rewrote,
/// as one event.
fn rename_file_of(state: &AppState, from: &Path, name: NewName<'_>) -> Result<PathBuf, String> {
    let open_row = |store: &BufferStore| {
        store
            .find_active_by_source_path(&path_text(from))
            .map_err(|e| e.to_string())
    };
    let existing = open_row(&state.lock_store())?;
    if let Some(doc) = existing {
        let renamed = rename_row(state, &doc.id, name, &record_rename)?;
        return Ok(PathBuf::from(note_path(&renamed.doc)?));
    }
    let rename = StampedRename::prepare(state, from, name, None)?;
    // A tab can open on the file while it is read, and then its row moves too.
    let opened = open_row(&state.lock_store())?;
    if opened.is_some() {
        return rename_file_of(state, from, name);
    }
    let to = rename.commit(state)?;
    crate::commands::buffer::versions_follow(state, from, &to);
    let opened = {
        let store = state.lock_store();
        let opened = open_row(&store).unwrap_or_else(|error| {
            warn!(%error, "the tabs could not be asked about a renamed file");
            None
        });
        if opened.is_none() {
            closed_rows_follow(&store, from, &to);
        }
        opened
    };
    // So does the row of one that opened as the file moved.
    if let Some(doc) = opened {
        let turn = state.buffer_writes.turn(&doc.id);
        let text = indexable_text_at(&doc, &to);
        row_follows(state, &turn, from, &to, &text, &record_rename)?;
    }
    Ok(to)
}

/// The tab holding `path`, when one has it open.
///
/// A file nothing has opened has no record of what Jotra last saw it hold,
/// and "has this changed since Jotra last looked" has no answer for a file
/// Jotra has not looked at.
fn open_note_id(state: &AppState, path: &Path) -> Option<String> {
    let store = state.lock_store();
    let doc = store.find_active_by_source_path(&path_text(path)).ok()??;
    Some(doc.id)
}

/// Puts the index back in step with what the rename wrote.
///
/// Every write here is stamped, so the watcher suppresses it and the
/// subscriber that keeps the index honest never hears about it. Without this
/// the `links` rows keep the old target text: the backlink list of the renamed
/// note would be empty and an undo would find nothing to put back. A row that
/// cannot be written is logged and not fatal — a rename that landed on disk is
/// not undone because an index lagged.
///
/// A walk under way keeps running. The index records these writes, and the
/// walk leaves alone every path written after it looked (ADR-036 section 7),
/// so retiring it would only leave the rest of the folder unread.
///
/// The rename and every note it rewrote are then announced as one event, the
/// old name first: however many links it carried, a rename is one change to
/// what the graph, the backlinks and the tags show.
///
/// A file a tab has open is indexed in the encoding its tab reads it in
/// (ADR-049).
fn reindex_after_rename(state: &AppState, from_key: &str, to: &Path, updated: &[String]) {
    let index = &state.notes_index;
    if from_key != notes_index::index_key(to) {
        if let Err(error) = index.forget_key(from_key) {
            warn!(
                path = %file_name_only(from_key),
                error = %error,
                "the notes index kept a renamed note's old path"
            );
        }
    }
    for path in std::iter::once(path_text(to)).chain(updated.iter().cloned()) {
        if !holds_own_write(state, Path::new(&path)) {
            continue;
        }
        if reindex_open_file(state, Path::new(&path)) {
            continue;
        }
        if let Err(error) = index.index_path(Path::new(&path)) {
            warn!(
                path = %file_name_only(&path),
                error = %error,
                "the notes index was not updated after a rename"
            );
        }
    }
    announce_indexed(
        &state.event_bus,
        std::iter::once(from_key.to_string())
            .chain(std::iter::once(notes_index::index_key(to)))
            .chain(
                updated
                    .iter()
                    .map(|path| notes_index::index_key(Path::new(path))),
            ),
    );
}

/// Indexes the file at `path` as the tab that has it open reads it. `false` for
/// a file no tab has open, one the index takes no text from, and one that is
/// not downloaded, which is not read.
fn reindex_open_file(state: &AppState, path: &Path) -> bool {
    if is_not_downloaded(dataless_flags(path)) {
        return false;
    }
    open_note_id(state, path).is_some_and(|id| reindex_buffer_now(state, &id).is_some())
}

/// What the editor says when a delete names a file neither the notes folder nor
/// the opened folder holds.
const NOT_YOURS_TO_DELETE: &str =
    "Only files in your folder or the folder you opened can be moved to the Trash from here.";
const NOTHING_TO_PUT_BACK: &str = "There is nothing to put back.";
/// What an undo says when neither the notes folder nor the opened one holds the
/// file's path any more.
pub const FOLDER_GONE_SINCE: &str =
    "That folder is no longer open in Jotra, so the file stays in the Trash.";

/// Code a delete carries when the trash did not take the file and did not name
/// one of the causes a person can act on ([`trash_failure_message`]).
pub const ERR_TRASH_FAILED: &str = "ERR_TRASH_FAILED";

/// The most the Undo after Move to Trash keeps in memory of one file: its bytes
/// and its attributes. A larger file has an Undo while its place in the Trash
/// is known, and none where it is not.
pub const TRASH_UNDO_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Moves a note to the operating system's trash and drops its row.
///
/// Only a file inside the notes folder, or one inside the folder opened in the
/// sidebar that an open tab holds ([`may_trash`]). A tab can hold a file opened
/// from anywhere else, a mounted volume or an attachment being read, and a
/// Delete on the tab bar never reaches those. The containment check is the same
/// resolution the write gate runs, so a symlink cannot carry a delete out of
/// either folder. A folder that took the file's place since is left alone.
///
/// The row goes only after the file has gone, so a platform that will not take
/// the file leaves the note both on disk and in Jotra rather than leaving a row
/// pointing at a file nobody can reach. Once the file has gone nothing turns
/// the answer into an error: a row that cannot be deleted is logged, and an
/// undo brings its file back. A note with no file yet has nothing to trash and
/// only loses its row.
///
/// Runs in the note's turn, so a save still landing cannot put the file back
/// after it went to the Trash.
///
/// Answers the token [`undo_delete_note_inner`] takes to put the file back.
/// `None` for a note with no file, and for a file the undo could not bring
/// back: Jotra kept no copy of it ([`kept_for_undo`]) and the trash does not
/// say where it is.
///
/// # Errors
///
/// The reason alone, for the caller to put after what it asked for:
/// [`NOT_YOURS_TO_DELETE`], what [`trash_failure_message`] answers, or the row
/// that could not be read or, with no file behind it, deleted.
pub fn delete_note_inner(state: &AppState, id: &str) -> Result<Option<String>, String> {
    delete_note_handing(state, id, &note_ops::system_trash)
}

/// [`delete_note_inner`] with the trash handed in, so a test can use one that
/// is not the user's.
pub fn delete_note_handing(
    state: &AppState,
    id: &str,
    hand_over: HandToTrash<'_>,
) -> Result<Option<String>, String> {
    let turn = state.buffer_writes.turn(id);
    let source_path = {
        let store = state.lock_store();
        let doc = store.get(id).map_err(|e| e.to_string())?;
        doc.source_path
    };
    let Some(text) = source_path else {
        return crate::commands::buffer::delete_buffer_in_turn(state, &turn).map(|()| None);
    };

    let indexed = path_is_inside_notes(state, &text);
    if !indexed && !may_trash(state, &text) {
        return Err(NOT_YOURS_TO_DELETE.to_string());
    }
    let path = Path::new(&text);
    let key = notes_index::index_key(path);
    let kept = kept_for_undo(path);
    let trashed = note_ops::move_to_trash(path, hand_over).map_err(|error| {
        warn!(
            path = %file_name_only(&text),
            %error,
            "a file did not go to the Trash"
        );
        trash_failure_message(&error)
    })?;
    let undo = hold_undo_of_trash(state, trashed, kept);

    // The index forgets the file here rather than when the watcher reports it,
    // so the announcement below is never read against a row for a file that is
    // already in the Trash.
    if let Err(error) = state.notes_index.forget_path(path) {
        warn!(
            path = %file_name_only(&text),
            %error,
            "the notes index kept a deleted note"
        );
    }
    if let Err(error) = crate::commands::buffer::delete_buffer_in_turn(state, &turn) {
        warn!(
            path = %file_name_only(&text),
            %error,
            "the row of a file that went to the Trash could not be deleted"
        );
    }
    drop(turn);
    if indexed {
        announce_indexed(&state.event_bus, [key]);
    }
    announce_opened_folder(state, &[path]);
    Ok(undo)
}

/// Why a file did not go to the Trash, as the reason alone. The window says
/// what was asked for in front of it, and leaves a code out.
fn trash_failure_message(error: &StorageError) -> String {
    let reason = match error {
        StorageError::NotAFile { .. } => FOLDER_IN_ITS_PLACE,
        StorageError::TrashRefused { refusal, .. } => match refusal {
            TrashRefusal::NoTrash => "This drive has no Trash.",
            TrashRefusal::InUse => "Another program has this file open.",
            TrashRefusal::NotPermitted => "Jotra may not change this folder.",
        },
        _ => ERR_TRASH_FAILED,
    };
    reason.to_string()
}

/// Whether `path`, a file outside the notes folder, may go to the Trash: the
/// folder opened in the sidebar holds it, and an open tab may write it.
fn may_trash(state: &AppState, path: &str) -> bool {
    path_is_inside_workspace(state, path)
        && crate::commands::file::authorize_source_write(state, path).is_ok()
}

/// What the Undo writes again when the Trash will not give the file back: its
/// bytes and what it carried beside them, both read before it goes.
///
/// `None` for a file over [`TRASH_UNDO_MAX_BYTES`], one that cannot be read, and
/// one whose bytes are not on this machine, which a read would download.
fn kept_for_undo(path: &Path) -> Option<(Vec<u8>, CarriedMetadata)> {
    let file = std::fs::metadata(path).ok().filter(|file| file.is_file())?;
    if file.len() > TRASH_UNDO_MAX_BYTES || is_not_downloaded(dataless_flags(path)) {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let metadata = CarriedMetadata::of(path);
    let held = bytes.len() as u64 + metadata.attribute_bytes() as u64;
    (held <= TRASH_UNDO_MAX_BYTES).then_some((bytes, metadata))
}

/// Holds a trashed file for its Undo and answers the token, or `None` when
/// nothing could bring the file back.
fn hold_undo_of_trash(
    state: &AppState,
    trashed: TrashedFile,
    kept: Option<(Vec<u8>, CarriedMetadata)>,
) -> Option<String> {
    if kept.is_none() && !trashed.is_in_trash() {
        return None;
    }
    let (bytes, metadata) = match kept {
        Some((bytes, metadata)) => (Some(bytes), metadata),
        None => (None, CarriedMetadata::default()),
    };
    state.authorized_paths.hold_trash_undo(TrashUndo {
        trashed,
        bytes,
        metadata,
    })
}

/// IPC: [`delete_note_inner`].
#[tauri::command]
pub async fn delete_note<R: Runtime>(
    app: AppHandle<R>,
    id: String,
) -> Result<Option<String>, String> {
    run_blocking(app, ERR_WRITE_FAILED, move |state| {
        delete_note_inner(state, &id)
    })
    .await
}

/// Puts back a note a Move to Trash took, at the path it had, and answers that
/// path for the caller to open.
///
/// The file itself comes back out of the Trash, with everything it carried.
/// Where the system will not give it back, or it is not there any more, the
/// bytes kept when it went are written again with what it carried
/// ([`note_ops::put_back`]).
///
/// `token` is what [`delete_note_inner`] answered; each of the last few stands
/// for its own file. A token that is not held, a path no longer inside the
/// notes folder or the opened one, and a path something else now holds are each
/// refused, and the file there is left alone.
pub fn undo_delete_note_inner(state: &AppState, token: &str) -> Result<String, String> {
    let undo = state
        .authorized_paths
        .take_trash_undo(token)
        .ok_or_else(|| NOTHING_TO_PUT_BACK.to_string())?;
    let path = undo.trashed.path.as_path();
    let text = path_text(path);
    let indexed = path_is_inside_notes(state, &text);
    if !indexed && !path_is_inside_workspace(state, &text) {
        return Err(FOLDER_GONE_SINCE.to_string());
    }
    let stamp = ignore_stamper(state);
    let lock = WriteLock::in_data_folder(&state.jotra_dir);
    let kept = undo.bytes.as_deref().map(|bytes| KeptCopy {
        bytes,
        metadata: &undo.metadata,
    });
    let has_copy = kept.is_some();
    note_ops::put_back(&undo.trashed, kept, Some(&stamp), Some(&lock)).map_err(|error| {
        warn!(
            path = %file_name_only(&text),
            %error,
            "a file in the Trash was not put back"
        );
        put_back_failure_message(&error, has_copy)
    })?;
    if indexed {
        announce_indexed(&state.event_bus, index_copy(state, path));
    }
    announce_opened_folder(state, &[path]);
    Ok(text)
}

/// Why a trashed file did not come back. With no copy of its own to write, a
/// move that failed left the file where it was.
fn put_back_failure_message(error: &StorageError, has_copy: bool) -> String {
    match error {
        StorageError::NotInTrash { .. } => "The file is no longer in the Trash.".to_string(),
        StorageError::Io(_) if !has_copy => "The file is still in the Trash.".to_string(),
        other => note_failure_message(other),
    }
}

/// IPC: [`undo_delete_note_inner`].
#[tauri::command]
pub async fn undo_delete_note<R: Runtime>(
    app: AppHandle<R>,
    token: String,
) -> Result<String, String> {
    run_blocking(app, ERR_WRITE_FAILED, move |state| {
        undo_delete_note_inner(state, &token)
    })
    .await
}

/// Writes `content` into the notes folder as a new note, leaving the file it
/// came from untouched, and returns the path written.
///
/// This is how a file opened from anywhere else earns a place among the notes
/// without moving. The caller opens the returned path, which is inside the
/// notes folder and so needs no further permission.
pub fn save_note_copy_inner(state: &AppState, id: &str, content: &str) -> Result<String, String> {
    // Read before the store lock: the config lock is never taken under a held
    // store lock, and a copy of a note with no file of its own is the only
    // case that reads it.
    let default_extension = state.default_extension();
    let doc = {
        let store = state.lock_store();
        store.get(id).map_err(|e| e.to_string())?
    };
    let stem = jotra_core::notes::note_file_stem(&copy_stem(&doc), chrono::Utc::now());
    let extension = copy_extension(&doc, default_extension);

    let stamp = ignore_stamper(state);
    let lock = WriteLock::in_data_folder(&state.jotra_dir);
    let path = note_ops::save_copy(
        &state.notes_root(),
        &stem,
        &extension,
        content,
        WriteOrigin::Editor,
        Some(&stamp),
        Some(&lock),
    )
    .map_err(|e| note_failure_message(&e))?;
    announce_indexed(&state.event_bus, index_copy(state, &path));
    remember_copied_text(state, id, content);
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| format!("the file name {} cannot be recorded", path.display()))
}

/// The extension a copy carries: the file's own, so a copy reads the way the
/// file it came from did. A note with no file yet has no extension to keep and
/// takes the configured one.
fn copy_extension(doc: &BufferDocument, configured: FileExtension) -> String {
    doc.source_path
        .as_deref()
        .map(Path::new)
        .and_then(Path::extension)
        .map(|ext| ext.to_string_lossy().into_owned())
        .unwrap_or_else(|| configured.as_str().to_string())
}

/// The name a copy starts from: the file's own stem when it has one, so
/// `report.md` copies to `report.md` and not `report.md.md`, and the title
/// otherwise.
fn copy_stem(doc: &BufferDocument) -> String {
    doc.source_path
        .as_deref()
        .map(Path::new)
        .and_then(|path| path.file_stem())
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| doc.title.clone())
}

/// IPC: [`save_note_copy_inner`].
#[tauri::command]
pub async fn save_note_copy<R: Runtime>(
    app: AppHandle<R>,
    id: String,
    content: String,
) -> Result<String, String> {
    run_blocking(app, ERR_WRITE_FAILED, move |state| {
        save_note_copy_inner(state, &id, &content)
    })
    .await
}

/// The notes folder as text.
pub fn notes_root_text(state: &AppState) -> String {
    state.notes_root().to_string_lossy().into_owned()
}

/// IPC: the absolute path of the notes folder.
///
/// The sidebar reads it to know which rows are notes, and Settings shows it as
/// the answer to "where are my notes".
#[tauri::command]
pub fn get_notes_root(state: State<'_, AppState>) -> String {
    notes_root_text(&state)
}

/// The entries of `dir_path`, a folder inside the notes folder, for the tree
/// the sidebar shows when no other folder is open: folders first, then files,
/// each group by name, with a count of the entries that could not be read.
///
/// The notes folder is the boundary, the way the folder opened by hand is the
/// boundary of [`workspace_store::list_dir`]: a folder outside it, or a
/// symlink leading out of it, is refused. What is hidden is what the notes
/// index skips ([`workspace_store::list_notes_dir`]), so the tree shows every
/// file a tag or a link can name, and a conflict copy is listed and marked.
pub fn list_notes_dir_inner(
    state: &AppState,
    dir_path: &str,
) -> Result<jotra_core::workspace::DirListing, String> {
    workspace_store::list_notes_dir(&state.notes_root(), Path::new(dir_path))
        .map_err(|e| e.to_string())
}

/// IPC: [`list_notes_dir_inner`].
#[tauri::command]
pub async fn list_notes_dir<R: Runtime>(
    app: AppHandle<R>,
    dir_path: String,
) -> Result<jotra_core::workspace::DirListing, String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        list_notes_dir_inner(state, &dir_path)
    })
    .await
}

/// The file note `id` lives in, as its row records it.
pub fn note_path_for_id(state: &AppState, id: &str) -> Result<String, String> {
    let store = state.lock_store();
    let doc = store.get(id).map_err(|e| e.to_string())?;
    note_path(&doc)
}

/// IPC: shows a note in the platform's file manager.
///
/// The folder is the product's answer to "where are my notes", so getting to
/// it has to be one click from the note itself.
#[tauri::command]
pub async fn show_note_in_file_manager<R: Runtime>(
    app: AppHandle<R>,
    id: String,
) -> Result<(), String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        let path = note_path_for_id(state, &id)?;
        crate::commands::storage::show_in_file_manager(Path::new(&path))
    })
    .await
}

/// IPC: shows a file inside the notes folder in the platform's file manager.
///
/// The sidebar names a path rather than a note, because a row it lists need
/// not be open. Only a path the notes folder contains is accepted: the webview
/// picks the argument, and a file manager launched on any path it names is a
/// way out of the app's own boundaries. Containment is decided on the resolved
/// path, so a symlink cannot carry the answer out of the folder, which is the
/// same resolution the write gate runs.
///
/// A folder is opened rather than selected, which is what the report's link to
/// `Recovered/` wants: the point of that link is the files inside it.
#[tauri::command]
pub async fn show_notes_file_in_file_manager<R: Runtime>(
    app: AppHandle<R>,
    path: String,
) -> Result<(), String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        if !path_is_inside_notes(state, &path) {
            return Err(ERR_NOT_A_NOTE.to_string());
        }
        let path = Path::new(&path);
        if path.is_dir() {
            return crate::commands::storage::open_folder_in_file_manager(path);
        }
        crate::commands::storage::show_in_file_manager(path)
    })
    .await
}

/// Code a request carries when it names a path the notes folder does not hold,
/// and the reason an undone rename left such a file as it was.
///
/// The frontend never shows a request's: the entry it comes from is only drawn
/// on a row inside the folder, so reaching it means something else asked.
pub const ERR_NOT_A_NOTE: &str = "ERR_NOT_A_NOTE";

/// Whether `path` is a file the notes folder contains.
///
/// Resolution is the write gate's: every existing part of the path is
/// canonicalised first, so neither the file nor a linked directory above it
/// can carry an answer out of the folder.
pub fn path_is_inside_notes(state: &AppState, path: &str) -> bool {
    match crate::security::resolve_for_containment(Path::new(path)) {
        Some(resolved) => state.is_within_notes(&resolved),
        None => false,
    }
}

/// Whether `path` is a file the folder opened in the sidebar contains, resolved
/// as [`path_is_inside_notes`] resolves it.
pub fn path_is_inside_workspace(state: &AppState, path: &str) -> bool {
    match crate::security::resolve_for_containment(Path::new(path)) {
        Some(resolved) => state.is_within_workspace(&resolved),
        None => false,
    }
}

/// Where the notes folder is, what to call it, and whether it is the one the
/// user asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotesFolderInfo {
    /// The absolute path, which is what `Copy path` puts on the clipboard.
    pub path: String,
    /// The same path with the home folder collapsed to `~`, which is what
    /// Settings shows (ADR-028 section 2).
    pub display_path: String,
    /// The folder the settings named and why the notes are not in it, when
    /// startup fell back to the default. `None` on every ordinary launch.
    pub fallback: Option<NotesRootFallback>,
    /// The sync service whose folder the notes are in, as the user knows it,
    /// or `None` when they are not in one. Jotra syncs nothing itself, so this
    /// is the whole answer to "are my notes on my other machine".
    pub sync_provider: Option<String>,
}

/// [`get_notes_folder`] without the IPC wrapper.
pub fn notes_folder_info(state: &AppState) -> NotesFolderInfo {
    let root = state.notes_root();
    let home = dirs::home_dir();
    NotesFolderInfo {
        display_path: jotra_core::notes::display_path(&root, home.as_deref()),
        sync_provider: crate::startup::sync_provider_for(&root, home.as_deref()),
        path: root.to_string_lossy().into_owned(),
        fallback: state.notes_root_fallback(),
    }
}

/// IPC: [`notes_folder_info`].
#[tauri::command]
pub async fn get_notes_folder<R: Runtime>(app: AppHandle<R>) -> Result<NotesFolderInfo, String> {
    run_blocking(app, ERR_COMMAND_STOPPED, |state| {
        Ok(notes_folder_info(state))
    })
    .await
}

/// IPC: opens the notes folder in the platform's file manager.
#[tauri::command]
pub async fn show_notes_folder_in_finder<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    run_blocking(app, ERR_COMMAND_STOPPED, |state| {
        crate::commands::storage::open_folder_in_file_manager(&state.notes_root())
    })
    .await
}

/// What moving the notes folder did.
///
/// `collided` is non-empty only when nothing moved and `new_root` is still the
/// old folder: the destination already held those names, and a note is never
/// written over to make room for another (ADR-028 section 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MoveNotesOutcome {
    /// The notes folder in force after the call.
    pub new_root: String,
    /// Entries moved out of the old folder.
    pub moved: usize,
    /// Names the destination already held.
    pub collided: Vec<String>,
    /// Entries copied to another disk whose originals could not all be
    /// removed from the old folder.
    pub left_behind: Vec<String>,
}

/// What Jotra says when the folder picked would swallow its own data folder.
const WOULD_HOLD_JOTRA_DATA: &str =
    "Jotra keeps its own data in that folder, so it cannot also hold your files.";

/// What Jotra says when the folder picked is inside the one being moved.
const WOULD_HOLD_ITSELF: &str = "Pick a folder outside your current one.";

/// What Jotra says when no file can be made in the folder picked: it takes no
/// new file, or it is a path that names no folder.
const CANNOT_HOLD_FILES: &str = "That folder cannot hold your files.";

/// What Jotra says when config.toml cannot name the folder picked
/// ([`jotra_core::notes::recorded_root`]).
const NAME_CANNOT_BE_SAVED: &str =
    "Jotra can't save that folder's name. Rename the folder, then pick it again.";

/// What Jotra says when the chats about the folder in use could not record that
/// they are about it, so it goes on using it ([`ChatStore::stamp_turns`]).
const CHATS_NOT_SAVED: &str = "Jotra could not save your chats, so the folder was not changed.";

/// What Jotra says for a move of a folder it cannot read: one that is gone, one
/// closed to it, or one on a disk that stopped answering.
const FOLDER_NOT_READ: &str = "Jotra could not read your folder, so nothing moved.";

/// What Jotra says for a move while the save of an open file does not land.
const STILL_SAVING: &str = "A file is still being saved, so nothing moved. Try again in a moment.";

/// What Jotra says while an earlier move is under way.
const STILL_MOVING: &str = "Jotra is still moving your files. Try again when they are in place.";

/// How long a switch waits, in all, for the saves that are landing. One on a
/// disk that stopped answering never lands, and must not keep Jotra in the
/// folder on that disk.
const SAVES_LANDING: Duration = Duration::from_secs(2);

/// How long a move waits for its folder to be listed. What it waits for after
/// that, and what waits for it, gets [`MOVE_PATIENCE`].
const FOLDER_ANSWERS: Duration = Duration::from_secs(2);

/// How long a move waits for the saves that are landing, and another move for
/// this one: both end with a sentence, where a disk that stopped answering
/// would keep the person waiting for good.
const MOVE_PATIENCE: Duration = Duration::from_secs(10);

/// Jotra's own data folder in the spelling a canonical path can be compared
/// against.
///
/// `jotra_dir` is kept as it was configured, which on macOS means `/var/...`
/// where the resolved path is `/private/var/...`. Comparing the two forms
/// answers "no" for a folder that does hold the database, so the refusal below
/// would never fire. A folder that cannot be resolved falls back to its own
/// spelling: it does not exist yet, so it holds nothing either way.
fn canonical_jotra_dir(state: &AppState) -> PathBuf {
    crate::security::canonicalize_root(&state.jotra_dir).unwrap_or_else(|_| state.jotra_dir.clone())
}

/// Applies [`jotra_core::notes::refuse_notes_root`]. The home folder is
/// canonical for the same reason the data folder is.
fn notes_root_refusal(state: &AppState, from: &Path, candidate: &Path) -> Option<NotesRootRefusal> {
    let in_force = canonical_jotra_dir(state);
    let home =
        dirs::home_dir().map(|home| crate::security::canonicalize_root(&home).unwrap_or(home));
    let guard = jotra_core::notes::DataFolderGuard {
        in_force: &in_force,
        home: home.as_deref(),
    };
    jotra_core::notes::refuse_notes_root(candidate, from, guard)
}

/// `folder` as `config.notes.root` holds it.
fn recorded_folder(folder: &Path) -> Result<String, String> {
    jotra_core::notes::recorded_root(folder).ok_or_else(|| NAME_CANNOT_BE_SAVED.to_string())
}

/// Turns down a folder that takes no new file, asked with the hidden file every
/// save starts with.
fn refuse_unwritable(folder: &Path) -> Result<(), String> {
    jotra_storage::atomic::temp_sibling(folder)
        .map(drop)
        .map_err(|error| {
            info!(%error, "the folder picked takes no new file");
            CANNOT_HOLD_FILES.to_string()
        })
}

/// [`notes_root_refusal`] in the words Settings shows for a move.
fn refuse_destination(state: &AppState, from: &Path, candidate: &Path) -> Result<(), String> {
    match notes_root_refusal(state, from, candidate) {
        Some(NotesRootRefusal::HoldsJotraData) => Err(WOULD_HOLD_JOTRA_DATA.to_string()),
        Some(NotesRootRefusal::InsideNotesFolder) => Err(WOULD_HOLD_ITSELF.to_string()),
        None => Ok(()),
    }
}

/// Moves the notes folder to `destination` and points Jotra at it.
///
/// One operation, in the order that leaves nothing half done: the files move
/// first, then everything that names one of them learns where it went
/// ([`adopt_move`]), and what was copied from another disk is removed there last
/// ([`notes_move::PlacedMove::clear_out`]), so an app that is quit at any
/// moment opens again on a whole folder. A move that collides moves nothing and
/// says which names clashed, and so does one whose old folder cannot be read.
///
/// While the files move, the turn of every open note of the folder is held, so
/// no save lands there behind the move, and neither the folder nor one opened
/// or watched inside it is watched ([`PausedWatches`]). A move that does not
/// happen watches them again; one that could not be adopted moves the files back
/// first, and the old folder is read again. What cannot go back stays whole in
/// the new folder, and the answer names it ([`files_that_stay`]).
///
/// What is re-recorded is the write guard's memory of each open note: its key
/// is the note, but the record describes a file at a path that no longer
/// exists, so it is dropped and taken again from the file in its new home.
pub fn move_notes_folder_to(
    state: &AppState,
    destination: &Path,
) -> Result<MoveNotesOutcome, String> {
    let _one_move = one_move()?;
    let from = state.notes_root();
    refuse_unreadable(&from)?;

    // Asked first of the folder the pick will resolve to, so a pick Jotra turns
    // down does not leave an empty folder behind at the path it named. A path
    // that will not resolve is turned down here rather than created and asked
    // about afterwards: the answer would arrive one folder too late.
    let planned = jotra_core::notes::containment::resolve_for_containment(destination)
        .map(strip_verbatim_prefix)
        .ok_or_else(|| CANNOT_HOLD_FILES.to_string())?;
    refuse_destination(state, &from, &planned)?;
    // The files move before the config learns where they went, so a config
    // that could not take the path is found out while nothing has moved.
    crate::commands::config::check_notes_root_writable(state, &recorded_folder(&planned)?)?;

    std::fs::create_dir_all(destination).map_err(|e| move_failure(&e.into()))?;
    let to = crate::security::canonicalize_root(destination).map_err(|e| e.to_string())?;
    let text = recorded_folder(&to)?;

    if to == from {
        keep_folder_in_use(state, &to, &text)?;
        return Ok(MoveNotesOutcome {
            new_root: text,
            moved: 0,
            collided: Vec::new(),
            left_behind: Vec::new(),
        });
    }
    refuse_destination(state, &from, &to)?;
    refuse_unwritable(&to)?;

    let turns = open_note_turns(state)?;
    work_outside(state, &from);
    let watches = PausedWatches::stop(state, &from);
    stamp_moving_notes(state, &from, &to);

    let placed = notes_move::place_notes_folder(&from, &to).map_err(|e| move_failure(&e))?;
    if let Some(told) = files_that_stay(&to, &placed.outcome().stay) {
        read_old_folder_again(state, &from, watches);
        return Err(told);
    }
    if !placed.outcome().collided.is_empty() {
        return Ok(MoveNotesOutcome {
            new_root: path_text(&from),
            moved: 0,
            collided: placed.outcome().collided.clone(),
            left_behind: Vec::new(),
        });
    }

    // Before any row moves, so no walk that started against the old folder is
    // still running when they do: it would finish and prune every row this
    // move re-keys.
    state.notes_index.bump_generation();

    if let Err(error) = adopt_move(state, &from, &to, &placed.outcome().entries, &text) {
        let stay = placed.take_back();
        info!(
            stay = stay.len(),
            "a move that was not adopted was put back"
        );
        read_old_folder_again(state, &from, watches);
        return Err(files_that_stay(&to, &stay).unwrap_or(error));
    }
    let inbox = watches.moved();
    follow_notes_root(state, &from, &to);
    if let Some(inbox) = inbox {
        let moved = notes_move::FolderMove::new(&from, &to, &placed.outcome().entries, []);
        inbox.follow(state, &moved);
    }
    // Every open note is in its new home and can save there while the old
    // folder is emptied, which a slow disk takes its time over.
    drop(turns);
    let outcome = placed.clear_out();
    follow_late(state, &from, &to, &outcome.late);

    Ok(MoveNotesOutcome {
        new_root: text,
        moved: outcome.moved,
        collided: Vec::new(),
        left_behind: outcome.left_behind,
    })
}

/// Points everything that names a file of the old folder, `from`, at the new
/// one, `to`, which has its `entries` by now: the versions, the config and this
/// process, then every row, then the chats.
///
/// What was done is undone when one of them refuses, so all that is left to
/// the caller is to put the files back.
fn adopt_move(
    state: &AppState,
    from: &Path,
    to: &Path,
    entries: &[String],
    text: &str,
) -> Result<(), String> {
    let chats = ChatStore::new(&state.jotra_dir);
    let moved = notes_move::FolderMove::new(from, to, entries, files_named(state, &chats, from)?);

    let rekeyed = state
        .note_history
        .rekey_root(&moved)
        .map_err(|e| e.to_string())?;
    let before = FolderInUse::of(state);
    let adopted = adopt_notes_root(state, to, text).and_then(|()| {
        let repointed = repoint_notes(state, &moved);
        if repointed.is_err() {
            before.put_back(state);
        }
        repointed
    });
    if adopted.is_err() {
        if let Err(error) = state.note_history.undo_rekey(rekeyed) {
            warn!(%error, "the versions of a move that was not adopted could not be put back");
        }
        return adopted;
    }
    // Last, because nothing here stops a move: a chat that could not follow
    // names files that are gone, and every note is in its new home.
    match chats.rekey_root(&moved) {
        Ok(followed) => info!(followed, "chats followed the folder"),
        Err(error) => warn!(kind = error.kind(), "chats could not follow the folder"),
    }
    Ok(())
}

/// Every file the rows, the versions and the chats name, for a move of the
/// folder `from`.
fn files_named(state: &AppState, chats: &ChatStore, from: &Path) -> Result<Vec<String>, String> {
    let mut named =
        notes_move::files_named_by_rows(&state.lock_store()).map_err(|e| e.to_string())?;
    named.extend(state.note_history.files().map_err(|e| e.to_string())?);
    match chats.files(from) {
        Ok(files) => named.extend(files),
        Err(error) => warn!(kind = error.kind(), "the files of the chats were not read"),
    }
    Ok(named)
}

/// Has what names a file of `late` ([`notes_move::MoveOutcome::late`]), made in
/// the old folder while the new one was recorded, follow it there.
fn follow_late(state: &AppState, from: &Path, to: &Path, late: &[String]) {
    if late.is_empty() {
        return;
    }
    let chats = ChatStore::new(&state.jotra_dir);
    let followed = files_named(state, &chats, from).and_then(|named| {
        let moved = notes_move::FolderMove::new(from, to, late, named);
        state
            .note_history
            .rekey_root(&moved)
            .map_err(|e| e.to_string())?;
        repoint_notes(state, &moved)?;
        if let Err(error) = chats.rekey_root(&moved) {
            warn!(kind = error.kind(), "chats could not follow the folder");
        }
        Ok(())
    });
    match followed {
        Ok(()) => refollow_open_tabs(state, to),
        Err(error) => warn!(%error, "what names a file moved last could not follow it"),
    }
}

/// The notes folder as this process and the config name it, for a move that
/// has to be undone.
struct FolderInUse {
    root: PathBuf,
    configured: Option<String>,
    fallback: Option<NotesRootFallback>,
}

impl FolderInUse {
    fn of(state: &AppState) -> Self {
        Self {
            root: state.notes_root(),
            configured: recover_poison(state.config.lock(), "commands::notes::FolderInUse::of")
                .notes
                .root
                .clone(),
            fallback: state.notes_root_fallback(),
        }
    }

    /// Names this folder again wherever [`adopt_notes_root`] named another.
    ///
    /// The running copy of the config names it whatever becomes of the write,
    /// so the next one that lands carries it.
    fn put_back(self, state: &AppState) {
        const LOCATION: &str = "commands::notes::FolderInUse::put_back";
        let written = match &self.configured {
            Some(folder) => crate::commands::config::record_notes_root(state, folder),
            // A file with values Jotra could not read takes a folder's path and
            // nothing else, so there the folder is named rather than left out.
            None => crate::commands::config::mutate_config_on_disk(state, |config| {
                config.notes.root = None;
                true
            })
            .map(|_| ())
            .or_else(|_| crate::commands::config::record_notes_root(state, &path_text(&self.root))),
        };
        if let Err(error) = written {
            warn!(%error, "config.toml still names the folder of a move that was undone");
            recover_poison(state.config.lock(), LOCATION).notes.root = self.configured;
        }
        state.set_notes_root(self.root.clone());
        state.lock_store().set_notes_root(self.root);
        *recover_poison(state.notes_root_fallback.write(), LOCATION) = self.fallback;
    }
}

/// Records `folder`, which Jotra already uses, as the folder to use, when it is
/// one a launch fell back to: the next launch then does not leave it for the
/// one that was not there.
fn keep_folder_in_use(state: &AppState, folder: &Path, text: &str) -> Result<(), String> {
    if state.notes_root_fallback().is_none() {
        return Ok(());
    }
    adopt_notes_root(state, folder, text)
}

/// Points Jotra at `destination`, a folder that is already there, and answers
/// the folder in force. No file moves, and the folder is left as it was: the
/// hidden file it is asked with ([`refuse_unwritable`]) is gone again.
///
/// The turn of every open note of the folder is held until the new one is in
/// force, so a save under way lands while its file is still in the notes
/// folder; one that does not land in [`SAVES_LANDING`] is left to itself. A tab
/// on a file of the old folder keeps that file: it is no longer inside the
/// notes folder, so it stays writable as any file opened from elsewhere is,
/// while its tab is open.
///
/// Nothing here reads the folder being left. It can be on a disk that stopped
/// answering, which is a reason to leave it, so its index rows go without a
/// look at the files ([`leave_index`]) and the tabs still open in it are
/// watched afterwards, by a thread nobody waits for ([`watch_folders_left`]).
pub fn use_notes_folder_at(state: &AppState, destination: &Path) -> Result<String, String> {
    let _one_move = one_move()?;
    let from = state.notes_root();
    let to = crate::security::canonicalize_root(destination)
        .map_err(|_| CANNOT_HOLD_FILES.to_string())?;
    if !to.is_dir() {
        return Err(CANNOT_HOLD_FILES.to_string());
    }
    let text = recorded_folder(&to)?;
    if to == from {
        keep_folder_in_use(state, &to, &text)?;
        return Ok(text);
    }
    // A folder inside the old one is a folder like any other when nothing moves.
    if notes_root_refusal(state, &from, &to) == Some(NotesRootRefusal::HoldsJotraData) {
        return Err(WOULD_HOLD_JOTRA_DATA.to_string());
    }
    refuse_unwritable(&to)?;
    crate::commands::config::check_notes_root_writable(state, &text)?;
    ChatStore::new(&state.jotra_dir)
        .stamp_turns(&from)
        .map_err(|error| {
            warn!(kind = error.kind(), "the chats did not record their folder");
            CHATS_NOT_SAVED.to_string()
        })?;

    let turns = open_note_turns_within(state, SAVES_LANDING)?;
    bless_open_tabs(state)?;
    adopt_notes_root(state, &to, &text)?;
    drop(turns);

    leave_index(state);
    if let Err(error) = notes_migration::record_files_folder(&state.lock_store(), &from) {
        warn!(%error, "the folder the upgrade placed files in was not kept");
    }
    watch_new_root(state, &to);
    ask_for_walk(state, &to);
    Ok(text)
}

/// Empties the index of the folder Jotra left, once another is in force: a
/// switch that does not happen leaves the walk under way running, because
/// nothing would start it again.
///
/// The watcher goes first, so it reports nothing more of that folder, and the
/// walk reading it is retired before the rows go: what it wrote afterwards
/// would stand beside the new folder's. That walk can be waiting for a disk
/// that never answers, so its gate is given back for the one asked for next.
fn leave_index(state: &AppState) {
    let watcher = recover_poison(state.notes_watcher.lock(), "commands::notes::leave_index").take();
    drop(watcher);
    state.notes_index.bump_generation();
    if let Err(error) = state.notes_index.start_over() {
        warn!(%error, "the index still holds the folder Jotra left");
    }
    state.notes_reconcile.release();
}

/// Records the file of every open tab as one its tab may write.
///
/// The path is taken as its row has it and not looked up: it is what a save
/// presents, and the write gate resolves it then
/// ([`crate::commands::file::authorize_source_write`]). The file may be gone,
/// with the tab holding the last copy of its text, or on a disk that no longer
/// answers.
fn bless_open_tabs(state: &AppState) -> Result<(), String> {
    // Held to the end: a tab that closes takes its file's permission away, and
    // must not have it given back here.
    let store = state.lock_store();
    let docs = store
        .list_by_status(jotra_core::buffer::document::BufferStatus::Active)
        .map_err(|e| e.to_string())?;
    for path in docs.into_iter().filter_map(|doc| doc.source_path) {
        state.authorized_paths.record_blessed_source(path);
    }
    Ok(())
}

/// Works in Jotra's data folder from here on when the process works inside
/// `folder`, which is about to move: Windows renames no folder a process works
/// in.
fn work_outside(state: &AppState, folder: &Path) {
    let works_inside = std::env::current_dir()
        .ok()
        .and_then(|current| crate::security::canonicalize_root(&current).ok())
        .is_some_and(|current| current.starts_with(folder));
    if !works_inside {
        return;
    }
    if let Err(error) = std::env::set_current_dir(&state.jotra_dir) {
        warn!(%error, "Jotra still works inside the folder it is about to move");
    }
}

/// Watches the old folder `from` again, which Jotra still uses, and has it read
/// once more: files have left it, and not all of them may be back.
fn read_old_folder_again(state: &AppState, from: &Path, watches: PausedWatches<'_>) {
    // Both folders are watched again before the old one is read: a tab can be
    // open in the one the files went to.
    drop(watches);
    watch_folders_left(state);
    ask_for_walk(state, from);
}

/// What Settings shows for a move that was put back while the files `stay` are
/// still in `to`, or `None` when none are.
fn files_that_stay(to: &Path, stay: &[PathBuf]) -> Option<String> {
    const NAMED: usize = 5;
    let mut files: Vec<String> = stay
        .iter()
        .take(NAMED)
        .map(|file| format!("\"{}\"", file.display()))
        .collect();
    if stay.len() > NAMED {
        files.push(format!("{} more", stay.len() - NAMED));
    }
    let last = files.pop()?;
    let files = match files.is_empty() {
        true => last,
        false => format!("{} and {last}", files.join(", ")),
    };
    let verb = if stay.len() == 1 { "is" } else { "are" };
    let place = jotra_core::notes::display_path(to, dirs::home_dir().as_deref());
    Some(format!(
        "Jotra could not move your folder. {files} {verb} still in {place}."
    ))
}

/// One move at a time, of the notes folder or of the archive into it: two moves
/// of the folder would each hold open notes' turns and each stop the other's
/// watcher, and the archive's files need the folder to stay where it is.
// Singleton state — Jotra is single-window
static NOTES_MOVE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The hold of [`NOTES_MOVE`], or what Jotra says when a move keeps it for
/// longer than [`MOVE_PATIENCE`].
fn one_move() -> Result<std::sync::MutexGuard<'static, ()>, String> {
    use std::sync::TryLockError;
    let started = Instant::now();
    loop {
        match NOTES_MOVE.try_lock() {
            Ok(held) => return Ok(held),
            Err(TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) if started.elapsed() < MOVE_PATIENCE => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(TryLockError::WouldBlock) => return Err(STILL_MOVING.to_string()),
        }
    }
}

/// Refuses a move of `folder`, or into it, when it cannot be read: a folder that
/// is away must not pass for one without files, and one that does not answer
/// would keep [`NOTES_MOVE`], which the way out of it needs.
fn refuse_unreadable(folder: &Path) -> Result<(), String> {
    let asked = folder.to_path_buf();
    let read = lookup::ask(Instant::now() + FOLDER_ANSWERS, move || {
        lookup::about_to_ask(&asked);
        crate::watcher::folders::entries_of(&asked).map(drop)
    });
    match read {
        Some(Ok(())) => return Ok(()),
        Some(Err(error)) => warn!(%error, "the notes folder could not be read for a move"),
        None => warn!("the notes folder did not answer for a move"),
    }
    Err(FOLDER_NOT_READ.to_string())
}

/// What Settings shows for a move that did not happen.
fn move_failure(error: &StorageError) -> String {
    use std::io::ErrorKind;
    match error {
        StorageError::NotesFolderUnreadable { .. } => FOLDER_NOT_READ.to_string(),
        StorageError::FolderNotDownloaded { count: 1, .. } => {
            "Your folder has 1 file that is not downloaded yet. Download it, then move the folder."
                .to_string()
        }
        StorageError::FolderNotDownloaded { count, .. } => format!(
            "Your folder has {count} files that are not downloaded yet. Download them, then move the folder."
        ),
        StorageError::Io(error)
            if matches!(
                error.kind(),
                ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            "Jotra cannot write to that folder.".to_string()
        }
        StorageError::Io(error) if error.kind() == ErrorKind::ResourceBusy => {
            "Another program has something in your folder open. Close it, then move the folder."
                .to_string()
        }
        StorageError::NoteNameTaken { name, .. } => format!(
            "Two names in your folder are both \"{name}\" in the new location. Rename one of them, then move the folder."
        ),
        StorageError::NotEnoughSpace { .. } => {
            "The new location does not have enough free space for your files.".to_string()
        }
        other => other.to_string(),
    }
}

/// The open notes whose saves land in the notes folder, in the one order their
/// turns are taken in ([`crate::commands::buffer::close_buffers_inner`] takes
/// them the same way), with the store let go before the first. One with no file
/// yet is among them: its first save makes one there.
fn notes_saving_in_folder(state: &AppState) -> Result<Vec<String>, String> {
    let docs = {
        state
            .lock_store()
            .list_by_status(jotra_core::buffer::document::BufferStatus::Active)
            .map_err(|e| e.to_string())?
    };
    let mut ids: Vec<String> = docs
        .into_iter()
        .filter(|doc| {
            doc.source_path
                .as_deref()
                .is_none_or(|path| state.is_within_notes(path))
        })
        .map(|doc| doc.id)
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

/// The turn of every open note whose saves land in the notes folder, or what
/// Jotra says when one does not come within [`MOVE_PATIENCE`].
fn open_note_turns(state: &AppState) -> Result<Vec<Turn>, String> {
    let saving = notes_saving_in_folder(state)?;
    let turns = turns_within(state, &saving, MOVE_PATIENCE);
    match turns.len() == saving.len() {
        true => Ok(turns),
        false => Err(STILL_SAVING.to_string()),
    }
}

/// [`open_note_turns`] for a caller that waits no longer than `limit` for all
/// of them, and goes on without a note whose turn did not come.
fn open_note_turns_within(state: &AppState, limit: Duration) -> Result<Vec<Turn>, String> {
    let saving = notes_saving_in_folder(state)?;
    Ok(turns_within(state, &saving, limit))
}

/// The turns of the notes `ids` that come within `limit`, for all of them.
fn turns_within(state: &AppState, ids: &[String], limit: Duration) -> Vec<Turn> {
    let started = Instant::now();
    ids.iter()
        .filter_map(|id| {
            let left = limit.saturating_sub(started.elapsed());
            let turn = state.buffer_writes.turn_within(id, left);
            if turn.is_none() {
                warn!(note = %id, "a save did not land before the folder was to change");
            }
            turn
        })
        .collect()
}

/// The watches of the old folder, of one opened inside it and of one watched
/// for new files there, stopped for a move and started again unless the move
/// happened.
struct PausedWatches<'a> {
    state: &'a AppState,
    from: PathBuf,
    is_opened_folder_paused: bool,
    inbox: Option<PausedInbox>,
    moved: bool,
}

impl<'a> PausedWatches<'a> {
    /// Stops them. Dropping a handle ends its stream, so nothing the move does
    /// to the old folder reaches a tab as a deletion.
    ///
    /// Windows renames no folder while something below it is open, and a watch
    /// keeps its folder open. It closes that a moment after its handle is
    /// dropped, which the move's own retries wait for.
    fn stop(state: &'a AppState, from: &Path) -> Self {
        const LOCATION: &str = "commands::notes::PausedWatches::stop";
        let notes = recover_poison(state.notes_watcher.lock(), LOCATION).take();
        drop(notes);
        let opened = {
            let mut watch = recover_poison(state.workspace_watcher.lock(), LOCATION);
            let is_inside = recover_poison(state.workspace_root.lock(), LOCATION)
                .as_deref()
                .is_some_and(|open| open.starts_with(from));
            is_inside.then(|| watch.take()).flatten()
        };
        let is_opened_folder_paused = opened.is_some();
        drop(opened);
        Self {
            state,
            from: from.to_path_buf(),
            is_opened_folder_paused,
            inbox: PausedInbox::stop(state, from),
            moved: false,
        }
    }

    /// The notes are in the new folder, where [`follow_notes_root`] starts the
    /// first two and [`PausedInbox::follow`] the folder watched for new files.
    fn moved(mut self) -> Option<PausedInbox> {
        self.moved = true;
        self.inbox.take()
    }
}

impl Drop for PausedWatches<'_> {
    fn drop(&mut self) {
        if self.moved {
            return;
        }
        start_notes_watcher_at(self.state, &self.from);
        if self.is_opened_folder_paused {
            resume_opened_folder(self.state);
        }
        if let Some(inbox) = self.inbox.take() {
            inbox.resume(self.state);
        }
    }
}

/// Watches the opened folder again and has it read once more: what changed in
/// it while nothing watched was reported by nothing.
fn resume_opened_folder(state: &AppState) {
    crate::commands::workspace::rewatch_workspace(state);
    let open = recover_poison(
        state.workspace_root.lock(),
        "commands::notes::resume_opened_folder",
    )
    .clone();
    if let Some(root) = open {
        state
            .event_bus
            .emit(jotra_core::events::bus::JotraEvent::WorkspaceSwept {
                root: path_text(&root),
                paths: None,
            });
    }
}

/// Starts the notes watcher on `root`, replacing any running one.
fn start_notes_watcher_at(state: &AppState, root: &Path) {
    match crate::watcher::handler::start_notes_watcher(
        state.event_bus.clone(),
        root.to_path_buf(),
        state.watcher_ignore.clone(),
        state.open_notes(),
        state.file_tracking(),
    ) {
        Ok(handle) => {
            let mut slot = state
                .notes_watcher
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // Assigning drops the old handle, which closes its channel and
            // ends the thread watching the folder Jotra left.
            *slot = Some(handle);
        }
        Err(e) => warn!(error = %e, "notes watcher could not start"),
    }
}

/// Stamps where each open note's file lands with what Jotra last recorded it
/// holding, so a watcher still covering the destination reads the arrival as
/// Jotra's own. Only notes Jotra holds a record of: reading a file to stamp it
/// would download it.
fn stamp_moving_notes(state: &AppState, from: &Path, to: &Path) {
    let docs = state
        .lock_store()
        .list_by_status(jotra_core::buffer::document::BufferStatus::Active);
    let Ok(docs) = docs else {
        return;
    };
    let now = std::time::Instant::now();
    let mut ignore = state
        .watcher_ignore
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for doc in docs {
        let Some(source) = doc.source_path.as_deref() else {
            continue;
        };
        let Ok(inside) = Path::new(source).strip_prefix(from) else {
            continue;
        };
        let Some(disk) = state.disk_state(&doc.id) else {
            continue;
        };
        let key = jotra_core::watcher::ignore::source_key(
            &crate::watcher::handler::ignore_key_path(&to.join(inside)),
        );
        ignore.record_digest(key, disk.hash, now);
    }
}

/// Writes the new folder into the config and into this process.
///
/// The config is written first: a folder Jotra forgets on the next launch is
/// worse than one it has not started using yet, and every note is already in
/// it by the time this runs. It is written while the launch holds values it
/// could not read too, as the one value in the file that changes.
fn adopt_notes_root(state: &AppState, root: &Path, text: &str) -> Result<(), String> {
    crate::commands::config::record_notes_root(state, text)?;

    state.set_notes_root(root.to_path_buf());
    // The store decides on its own whether a save belongs to the notes folder,
    // so it needs the same answer as the state: a root captured at startup
    // would stop indexing the moment the folder moved.
    state.lock_store().set_notes_root(root.to_path_buf());
    Ok(())
}

/// Brings the notes index and the watchers to the folder the notes moved to.
///
/// Nothing here can fail the move: the files are already in their new home, so
/// a failure is logged and left to the walk this asks for. The order matters.
/// The index is re-keyed first, which is what makes the following walk read
/// nothing; a folder opened inside the old one is opened in the new one before
/// it is watched again; the open tabs are pointed at their new files next, so
/// the watcher that starts after them can find the tab a change belongs to; the
/// watcher is armed before the walk, so a file that lands while the walk runs
/// is still seen; the walk goes last and covers everything that preceded it.
fn follow_notes_root(state: &AppState, from: &Path, to: &Path) {
    match state.notes_index.rekey_root(from, to) {
        Ok(rekeyed) => info!(rekeyed, "notes index followed the folder"),
        Err(e) => warn!(error = %e, "notes index could not follow the folder"),
    }
    crate::commands::workspace::follow_moved_folder(state, from, to);
    refollow_open_tabs(state, to);
    watch_folders_left(state);
    watch_new_root(state, to);
    crate::commands::workspace::rewatch_workspace(state);
    ask_for_walk(state, to);
}

/// Says that the index changed for the whole folder now in force, and watches
/// that folder.
fn watch_new_root(state: &AppState, to: &Path) {
    // Every row changed at once, so the folder is named rather than each file
    // in it.
    announce_indexed(&state.event_bus, [notes_index::index_key(to)]);
    start_notes_watcher_at(state, to);
}

/// Asks for a walk of `root` through the gate every other walk of the notes
/// folder takes (`crate::spawn_notes_reconcile`), which reads the folder Jotra
/// holds when it starts. A walk still running against another folder retires on
/// the generation bumped before this, and the one it owes, or the one that
/// starts at once when its gate was given back, reads this one.
fn ask_for_walk(state: &AppState, root: &Path) {
    state
        .event_bus
        .emit(jotra_core::events::bus::JotraEvent::NotesSwept {
            root: path_text(root),
        });
}

/// Watches the folders outside the notes folder that open tabs were left in
/// ([`crate::watcher::open_files::OpenFileWatcher::watch_left`]).
pub fn watch_folders_left(state: &AppState) {
    let watcher = recover_poison(
        state.open_file_watcher.lock(),
        "commands::notes::watch_folders_left",
    )
    .clone();
    if let Some(watcher) = watcher {
        watcher.watch_left();
    }
}

/// Points every open tab on a file of `to`, the folder the notes moved to, at
/// the file its row now names.
///
/// The rows moved with the folder, and the registry still holds the paths the
/// tabs had before it. Only open tabs: following a closed note would leave the
/// registry answering for a note nothing has on screen, and its entry would
/// have no tab close to release it. Only files of `to`: the others kept their
/// paths, and one of them can be on a disk that no longer answers.
fn refollow_open_tabs(state: &AppState, to: &Path) {
    let docs = {
        state
            .lock_store()
            .list_by_status(jotra_core::buffer::document::BufferStatus::Active)
    };
    match docs {
        Ok(docs) => {
            let moved = |doc: &&BufferDocument| {
                let file = doc.source_path.as_deref().map(Path::new);
                file.is_some_and(|file| file.starts_with(to))
            };
            for doc in docs.iter().filter(moved) {
                state.follow_note_file(doc);
            }
        }
        Err(e) => warn!(error = %e, "open tabs could not follow the folder"),
    }
}

/// Points every row and every disk-state record at the moved files.
///
/// Fails only while no row has moved: the rows move together, and nothing after
/// them can stop.
fn repoint_notes(state: &AppState, moved: &notes_move::FolderMove<'_>) -> Result<(), String> {
    let repointed = {
        let store = state.lock_store();
        notes_move::repoint_rows(&store, moved).map_err(|e| e.to_string())?
    };

    // The new paths are writable by being inside the folder, and the old ones
    // name nothing of Jotra's any more.
    let left: Vec<String> = repointed.iter().map(|row| row.from.clone()).collect();
    state.authorized_paths.revoke_blessed_sources(&left);

    for row in repointed {
        let path = PathBuf::from(&row.to);
        crate::instance::tab_moved(state, Path::new(&row.from), &path);
        state.retitle_watch.moved(Path::new(&row.from), &path);
        // Only a note Jotra has read or written this launch has a record to
        // move. Reading every file in the folder to make one would be the one
        // thing this operation must not do: in a sync folder it pulls down
        // every note that is not on this machine (ADR-028 section 7).
        let Some(previous) = state.disk_state(&row.id) else {
            continue;
        };
        state.forget_disk_state(&row.id);
        state.forget_source_record(&row.id);
        // Bytes that are not the ones on record were changed by another
        // program before the move, and no tab has them: the old record stays,
        // for the tab's next save and its switch back to find the change.
        if let Ok(bytes) = std::fs::read(&path) {
            let digest = jotra_core::hash::sha256_bytes(&bytes);
            if digest == previous.hash {
                state.record_disk_state(&row.id, &path, digest, bytes.len() as u64);
            } else {
                state.set_disk_state(&row.id, previous);
            }
        }
    }
    // For the tabs alone: a closed file is writable while the folder holds it,
    // and not once Jotra uses another.
    if let Err(error) = bless_open_tabs(state) {
        warn!(%error, "the open tabs of a moved folder are not recorded");
    }
    Ok(())
}

/// IPC: asks for a folder and moves the notes into it.
///
/// `Ok(None)` when the dialog was dismissed.
#[tauri::command]
pub async fn pick_notes_folder(app: tauri::AppHandle) -> Result<Option<MoveNotesOutcome>, String> {
    let Some(destination) = ask_for_folder(&app).await? else {
        return Ok(None);
    };
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        move_notes_folder_to(state, &destination).map(Some)
    })
    .await
}

/// IPC: asks for a folder and uses it as it is ([`use_notes_folder_at`]),
/// answering the folder in force. The folder comes from the dialog and never
/// from the webview.
///
/// `Ok(None)` when the dialog was dismissed.
#[tauri::command]
pub async fn pick_other_notes_folder(app: tauri::AppHandle) -> Result<Option<String>, String> {
    let Some(destination) = ask_for_folder(&app).await? else {
        return Ok(None);
    };
    let in_force = run_blocking(app.clone(), ERR_COMMAND_STOPPED, move |state| {
        use_notes_folder_at(state, &destination)
    })
    .await?;
    spawn_watches_after_a_switch(&app);
    Ok(Some(in_force))
}

/// Watches what stays open from the folder Jotra left, and the folder opened in
/// the sidebar, whose tree leaves out something else once the notes folder is
/// it or no longer is.
///
/// Each runs on a thread of its own and nobody waits for either: both read a
/// folder that can be on a disk that no longer answers.
fn spawn_watches_after_a_switch<R: Runtime>(app: &AppHandle<R>) {
    let left = app.clone();
    tauri::async_runtime::spawn_blocking(move || watch_folders_left(&left.state::<AppState>()));
    crate::commands::workspace::spawn_folder_watch(app);
}

/// The folder picked in the OS dialog, or `None` when it was dismissed.
async fn ask_for_folder(app: &tauri::AppHandle) -> Result<Option<PathBuf>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<Option<tauri_plugin_dialog::FilePath>>();
    crate::commands::storage::file_panel(app)
        .set_title("Choose a folder")
        .pick_folder(move |path| {
            let _ = tx.send(path);
        });

    match rx.await.map_err(|e| e.to_string())? {
        Some(picked) => picked.into_path().map(Some).map_err(|e| e.to_string()),
        None => Ok(None),
    }
}

/// The report the notes migration left, while it still has one to show.
pub fn notes_migration_report(state: &AppState) -> Result<Option<MigrationReport>, String> {
    let store = state.lock_store();
    notes_migration::report_to_show(&store).map_err(|e| e.to_string())
}

/// The report the notes migration left, and where to find its files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotesMigrationNotice {
    /// The report itself.
    #[serde(flatten)]
    pub report: MigrationReport,
    /// The folder the files it counts are in, spelled the way Settings spells
    /// the notes folder.
    pub files_display_path: String,
}

/// [`get_notes_migration_report`] without the IPC wrapper.
pub fn notes_migration_notice(state: &AppState) -> Result<Option<NotesMigrationNotice>, String> {
    let notice = notes_migration_report(state)?.map(|report| NotesMigrationNotice {
        files_display_path: jotra_core::notes::display_path(
            &migrated_files_folder(state, Some(&report)),
            dirs::home_dir().as_deref(),
        ),
        report,
    });
    Ok(notice)
}

/// The folder the files `report` counts are in: the one they were placed in
/// once Jotra uses another, and the one it uses until then.
fn migrated_files_folder(state: &AppState, report: Option<&MigrationReport>) -> PathBuf {
    report
        .and_then(|report| report.files_folder.as_deref())
        .map_or_else(|| state.notes_root(), PathBuf::from)
}

/// IPC: [`notes_migration_notice`], while there still is one to show.
#[tauri::command]
pub fn get_notes_migration_report(
    state: State<'_, AppState>,
) -> Result<Option<NotesMigrationNotice>, String> {
    notes_migration_notice(&state)
}

/// What [`show_migrated_files`] opens: the folder the migration's files are in,
/// or the one inside it that holds the recovered ones, when `recovered` asks
/// for it and it is there.
pub fn migrated_files_to_show(state: &AppState, recovered: bool) -> Result<PathBuf, String> {
    let folder = migrated_files_folder(state, notes_migration_report(state)?.as_ref());
    let inside = folder.join(notes_migration::RECOVERED_FOLDER);
    Ok(if recovered && inside.is_dir() {
        inside
    } else {
        folder
    })
}

/// IPC: opens the folder the notes migration placed files in in the platform's
/// file manager ([`migrated_files_to_show`]).
#[tauri::command]
pub async fn show_migrated_files<R: Runtime>(
    app: AppHandle<R>,
    recovered: bool,
) -> Result<(), String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        let folder = migrated_files_to_show(state, recovered)?;
        crate::commands::storage::open_folder_in_file_manager(&folder)
    })
    .await
}

/// [`dismiss_notes_migration_report`] without the IPC wrapper.
pub fn dismiss_notes_migration_report_inner(state: &AppState) -> Result<(), String> {
    let store = state.lock_store();
    notes_migration::dismiss_report(&store, chrono::Utc::now()).map_err(|e| e.to_string())
}

/// IPC: [`dismiss_notes_migration_report_inner`]. The report is shown once.
#[tauri::command]
pub fn dismiss_notes_migration_report(state: State<'_, AppState>) -> Result<(), String> {
    dismiss_notes_migration_report_inner(&state)
}

/// What emptying the archive into the notes folder did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MoveArchiveOutcome {
    /// Notes that arrived in the notes folder.
    pub moved: usize,
    /// The names that were already taken, so the note arrived under a
    /// numbered one.
    pub collided: Vec<String>,
}

/// [`move_archived_notes`] without the IPC wrapper.
pub fn move_archived_notes_inner(state: &AppState) -> Result<MoveArchiveOutcome, String> {
    let _one_move = one_move()?;
    let archive = state.jotra_dir.join("archive");
    let notes = state.notes_root();
    refuse_unreadable(&notes)?;

    let outcome = notes_move::move_archive_into_notes(
        || state.lock_store(),
        &archive,
        &notes,
        chrono::Utc::now(),
    )
    .map_err(|e| e.to_string())?;

    Ok(MoveArchiveOutcome {
        moved: outcome.moved,
        collided: outcome.collided,
    })
}

/// IPC: moves the notes the migration archived into the notes folder.
///
/// The archive is where a closed note's text waited until the user asked for
/// it, because writing a hundred of them into a folder that may be syncing is
/// the user's call to make (ADR-028 section 4 step 3). This is that answer.
#[tauri::command]
pub async fn move_archived_notes<R: Runtime>(
    app: AppHandle<R>,
) -> Result<MoveArchiveOutcome, String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move_archived_notes_inner).await
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_taken_name_is_named_back() {
        let error = StorageError::NoteNameTaken {
            name: "Grocery list.md".to_string(),
            folder: std::path::PathBuf::from("/notes"),
        };
        assert_eq!(
            note_failure_message(&error),
            "A file named \"Grocery list.md\" is already there."
        );
        // The command line says the same thing by reading the same function.
        assert_eq!(
            note_failure_message(&error),
            name_is_taken("Grocery list.md")
        );
    }

    #[test]
    fn an_empty_name_is_said_plainly() {
        assert_eq!(
            note_failure_message(&StorageError::NoteNameEmpty),
            NAME_IS_EMPTY
        );
    }

    #[test]
    fn a_folder_in_the_files_place_is_said_plainly() {
        let error = StorageError::NotAFile {
            path: PathBuf::from("/project/config"),
        };
        assert_eq!(
            note_failure_message(&error),
            "A folder has taken this file's place, so nothing was moved."
        );
    }

    #[test]
    fn the_folder_is_walked_only_when_a_link_will_be_rewritten() {
        let walks = std::cell::Cell::new(0);
        let walk = || {
            walks.set(walks.get() + 1);
            vec!["/notes/Plan.md".to_string()]
        };

        assert!(walk_for_links(&[], walk).is_empty());
        assert_eq!(walks.get(), 0, "no link asks what the folder holds");

        let found = walk_for_links(&[PathBuf::from("/notes/First.md")], walk);
        assert_eq!(found, ["/notes/Plan.md"]);
        assert_eq!(walks.get(), 1);
    }

    /// Whether the window shows `text`: it leaves out what does not read as a
    /// sentence.
    fn reads_as_a_sentence(text: &str) -> bool {
        text.starts_with(|c: char| c.is_ascii_uppercase())
            && text.ends_with('.')
            && !text.contains("io error")
            && !text.contains("os error")
    }

    #[test]
    fn a_folder_that_could_not_be_moved_says_what_to_do() {
        let waiting = |count| StorageError::FolderNotDownloaded {
            count,
            first: "Plan.md".to_string(),
        };
        let refused = |kind| StorageError::Io(std::io::Error::from(kind));

        for (error, said) in [
            (
                waiting(1),
                "Your folder has 1 file that is not downloaded yet. Download it, then move the folder.",
            ),
            (
                waiting(3),
                "Your folder has 3 files that are not downloaded yet. Download them, then move the folder.",
            ),
            (
                refused(std::io::ErrorKind::PermissionDenied),
                "Jotra cannot write to that folder.",
            ),
            (
                refused(std::io::ErrorKind::ReadOnlyFilesystem),
                "Jotra cannot write to that folder.",
            ),
            (
                refused(std::io::ErrorKind::ResourceBusy),
                "Another program has something in your folder open. Close it, then move the folder.",
            ),
            (
                StorageError::NoteNameTaken {
                    name: "Plan.md".to_string(),
                    folder: PathBuf::from("/new/.jotra-move-x"),
                },
                "Two names in your folder are both \"Plan.md\" in the new location. Rename one of them, then move the folder.",
            ),
        ] {
            let message = move_failure(&error);
            assert_eq!(message, said);
            assert!(reads_as_a_sentence(&message), "{message}");
        }
    }
}
