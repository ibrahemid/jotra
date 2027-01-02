//! IPC surface for the chat pane.
//!
//! The pane's request, stream, context and apply are [`jotra_ai::chat`]. These
//! commands read the config and the open tabs, hand them over, deliver each
//! [`PaneFrame`] as `jotra://ai-chat`, and do the two things that need an open
//! tab's buffer: an apply to a file outside the notes folder goes through that
//! tab's save path, and a tab holding a file a proposal changed is told so.

use std::cell::Cell;
use std::path::Path;

use jotra_ai::chat::{self, PaneFrame, TabLookup};
use jotra_core::chat::ChatError;
use jotra_core::config::AiConfig;
use jotra_core::hash::Sha256Digest;
use jotra_core::polish;
use jotra_core::serial::Turn;
use jotra_core::text_encoding::TextEncoding;
use jotra_storage::chat_store::{ChatStore, ConversationSummary};
use jotra_storage::paths::file_name_only;
use tauri::{AppHandle, Manager, Runtime, State};
use tokio_util::sync::CancellationToken;

pub use jotra_ai::chat::{
    apply_permissions, begin_request, chat_delete_inner, context_permissions, endpoint_state_from,
    note_file_in, prepare_chat, stop_live_chats, AttachedSize, ChatEndpointState, ChatSendAccepted,
    ChatState, ConversationDto, EarlierTexts, LiveGuard, PreparedChat, ProposalDto,
    ProposalOutcome, TurnDto, UndoSources, CHAT_SHUTDOWN_BUDGET, REPLY_IN_FLIGHT,
};

use crate::events::{emit_event, JotraFrontendEvent};
use crate::poison::recover_poison;
use crate::state::AppState;
use crate::watcher::open_files::OpenNotes;

/// The open tabs, as the chat module asks about them.
struct Tabs<'a>(&'a dyn OpenNotes);

impl TabLookup for Tabs<'_> {
    fn tab_at(&self, file: &Path) -> Option<String> {
        self.0.note_at(file)
    }

    fn encoding_of(&self, tab_id: &str, bytes: &[u8]) -> Option<TextEncoding> {
        self.0.encoding_of(tab_id, bytes)
    }

    fn wrote(&self, tab_id: &str, bytes: &[u8], encoding: TextEncoding) {
        self.0.wrote(tab_id, bytes, encoding);
    }
}

/// The frame the pane receives on `jotra://ai-chat`.
fn pane_event(frame: PaneFrame) -> JotraFrontendEvent {
    JotraFrontendEvent::AiChat {
        conversation_id: frame.conversation_id,
        request_id: frame.request_id,
        kind: frame.kind,
        text: frame.text,
        proposals: frame.proposals,
        identity: frame.identity,
        error: frame.error.map(Box::new),
        dropped: frame.dropped,
        truncated: frame.truncated,
    }
}

/// One reply, from the request to the turn it leaves in the file, with each
/// frame handed over as the event the pane receives ([`chat::run_reply`]).
pub async fn run_reply(
    client: &reqwest::Client,
    prepared: &PreparedChat,
    cancel: &CancellationToken,
    store: &ChatStore,
    conversation_id: &str,
    request_id: &str,
    mut emit: impl FnMut(JotraFrontendEvent),
) {
    chat::run_reply(
        client,
        prepared,
        cancel,
        store,
        conversation_id,
        request_id,
        |frame| emit(pane_event(frame)),
    )
    .await;
}

/// The sizes of the notes the call named ([`chat::attached_sizes_in`]).
pub fn attached_sizes_in(
    notes_root: &Path,
    open_notes: &dyn OpenNotes,
    paths: &[String],
) -> Result<Vec<AttachedSize>, String> {
    chat::attached_sizes_in(notes_root, &Tabs(open_notes), paths)
}

/// Reads the notes the call named, in the order it named them
/// ([`chat::read_attached_in`]).
pub fn read_attached_in(
    notes_root: &Path,
    open_notes: &dyn OpenNotes,
    paths: &[String],
) -> Result<Vec<jotra_core::chat::AttachedNote>, String> {
    chat::read_attached_in(notes_root, &Tabs(open_notes), paths)
}

/// Writes one proposal and records what became of it
/// ([`chat::apply_proposal_inner`]).
#[allow(clippy::too_many_arguments)]
pub fn apply_proposal_inner(
    notes_root: &Path,
    open_notes: &dyn OpenNotes,
    jotra_dir: &Path,
    host: &str,
    path: &str,
    new_content: &str,
    before_hash: &str,
    history: Option<&jotra_storage::note_history::NoteHistoryStore>,
    write_tab: impl FnOnce(&str, &str, &[u8]) -> Result<(), String>,
) -> Result<ProposalOutcome, String> {
    chat::apply_proposal_inner(
        notes_root,
        &Tabs(open_notes),
        jotra_dir,
        host,
        path,
        new_content,
        before_hash,
        history,
        write_tab,
    )
}

/// Puts back what a note held before a proposal was applied to it
/// ([`chat::undo_proposal_inner`]).
#[allow(clippy::too_many_arguments)]
pub fn undo_proposal_inner(
    notes_root: &Path,
    open_notes: &dyn OpenNotes,
    jotra_dir: &Path,
    host: &str,
    path: &str,
    before_hash: &str,
    applied_hash: &str,
    history: Option<&jotra_storage::note_history::NoteHistoryStore>,
) -> Result<ProposalOutcome, String> {
    chat::undo_proposal_inner(
        notes_root,
        &Tabs(open_notes),
        jotra_dir,
        host,
        path,
        before_hash,
        applied_hash,
        history,
    )
}

/// Records that a proposal was read and not applied
/// ([`chat::discard_proposal_inner`]).
pub fn discard_proposal_inner(
    notes_root: &Path,
    open_notes: &dyn OpenNotes,
    jotra_dir: &Path,
    host: &str,
    path: &str,
) {
    chat::discard_proposal_inner(notes_root, &Tabs(open_notes), jotra_dir, host, path);
}

/// The stored conversation as the pane reads it ([`chat::conversation_dto`]).
fn conversation_dto(
    notes_root: &Path,
    open_notes: &dyn OpenNotes,
    undo: UndoSources<'_>,
    conversation: jotra_core::chat::Conversation,
) -> ConversationDto {
    chat::conversation_dto(notes_root, &Tabs(open_notes), undo, conversation)
}

/// Where a card's Undo finds the text it puts back: the folder's versions and
/// this session's earlier texts of files outside it.
fn undo_sources<'a>(state: &'a AppState, chat: &'a ChatState) -> UndoSources<'a> {
    UndoSources {
        history: Some(&state.note_history),
        session: Some(chat.earlier_texts()),
    }
}

fn chat_config<R: Runtime>(app: &AppHandle<R>) -> AiConfig {
    let state = app.state::<AppState>();
    let guard = recover_poison(state.config.lock(), "commands::chat::config");
    guard.ai.clone()
}

/// Reports where the chat endpoint points and what it still needs, so the pane
/// can ask for consent or a key before a note is sent rather than after.
#[tauri::command]
pub async fn chat_state<R: Runtime>(app: AppHandle<R>) -> Result<ChatEndpointState, String> {
    let task_app = app.clone();
    crate::commands::offload::run_blocking(
        app,
        crate::commands::offload::ERR_COMMAND_STOPPED,
        move |state| {
            let cfg = chat_config(&task_app);
            let ai = task_app.state::<super::ai::AiState>();
            let key_state = super::ai::connection_key_state(&ai, state, &cfg);
            Ok(endpoint_state_from(&cfg, key_state))
        },
    )
    .await
}

/// The sizes the send dialog must state, read off disk at the moment it asks.
///
/// Off the main thread: a file outside the notes folder is looked for among the
/// open tabs, which waits for the store, and each one named is asked of its
/// disk (ADR-047).
#[tauri::command]
pub async fn chat_attached_sizes<R: Runtime>(
    app: AppHandle<R>,
    paths: Vec<String>,
) -> Result<Vec<AttachedSize>, String> {
    crate::commands::offload::run_detached(
        crate::commands::offload::ERR_COMMAND_STOPPED,
        move || {
            let state = app.state::<AppState>();
            attached_sizes_in(&state.notes_root(), &state.open_tabs(), &paths)
        },
    )
    .await
}

/// The conversation folder under this instance's data directory.
fn chat_store<R: Runtime>(app: &AppHandle<R>) -> ChatStore {
    ChatStore::new(&app.state::<AppState>().jotra_dir)
}

/// The conversations the folder holds, most recently changed first.
///
/// This and the commands that change a conversation run off the main thread:
/// each waits for the writes of the chat files before it (ADR-047).
#[tauri::command]
pub async fn chat_list(app: AppHandle) -> Result<Vec<ConversationSummary>, String> {
    crate::commands::offload::run_detached(
        crate::commands::offload::ERR_COMMAND_STOPPED,
        move || {
            chat_store(&app)
                .list()
                .map_err(|error| chat::missing_or(error, "Jotra could not read your chats."))
        },
    )
    .await
}

/// One conversation, with every pending proposal read against the note as it
/// stands now ([`chat::open_conversation`]).
///
/// Off the main thread: the pane opens a conversation again on each save of a
/// note an open offer names, and each open reads and diffs every such note
/// (ADR-047).
#[tauri::command]
pub async fn chat_open(app: AppHandle, id: String) -> Result<ConversationDto, String> {
    crate::commands::offload::run_detached(
        crate::commands::offload::ERR_COMMAND_STOPPED,
        move || open_in_state(&app.state::<AppState>(), &app.state::<ChatState>(), &id),
    )
    .await
}

/// [`chat_open`] against the app's state.
pub fn open_in_state(
    state: &AppState,
    chat: &ChatState,
    id: &str,
) -> Result<ConversationDto, String> {
    let open_tabs = state.open_tabs();
    chat::open_conversation(
        &ChatStore::new(&state.jotra_dir),
        &state.notes_root(),
        &Tabs(&open_tabs),
        undo_sources(state, chat),
        id,
    )
}

/// An empty conversation, on disk before the pane sees it.
#[tauri::command]
pub async fn chat_new(app: AppHandle) -> Result<ConversationDto, String> {
    crate::commands::offload::run_detached(
        crate::commands::offload::ERR_COMMAND_STOPPED,
        move || {
            let cfg = chat_config(&app);
            let made = chat_store(&app)
                .create(&cfg.provider, cfg.chat_model())
                .map_err(|error| chat::missing_or(error, "Jotra could not start a chat."))?;
            let state = app.state::<AppState>();
            Ok(conversation_dto(
                &state.notes_root(),
                &state.open_tabs(),
                UndoSources::NONE,
                made,
            ))
        },
    )
    .await
}

/// Names a conversation. A title that holds nothing leaves the name it has.
#[tauri::command]
pub async fn chat_rename(
    app: AppHandle,
    id: String,
    title: String,
) -> Result<ConversationDto, String> {
    crate::commands::offload::run_detached(
        crate::commands::offload::ERR_COMMAND_STOPPED,
        move || {
            let renamed = chat_store(&app)
                .rename(&id, &title)
                .map_err(|error| chat::missing_or(error, "Jotra could not rename this chat."))?;
            let state = app.state::<AppState>();
            Ok(conversation_dto(
                &state.notes_root(),
                &state.open_tabs(),
                undo_sources(&state, &app.state::<ChatState>()),
                renamed,
            ))
        },
    )
    .await
}

/// Unlinks a conversation. There is no trash for one, because it is not a note.
#[tauri::command]
pub async fn chat_delete(app: AppHandle, id: String) -> Result<(), String> {
    crate::commands::offload::run_detached(
        crate::commands::offload::ERR_COMMAND_STOPPED,
        move || chat_delete_inner(&chat_store(&app), &app.state::<ChatState>(), &id),
    )
    .await
}

/// Renders one reply to the fragment the pane inserts into its own DOM.
///
/// The untrusted variant: a model's reply is untrusted input (ADR-031 rule
/// 4.1), so raw HTML is dropped rather than passed through, and the pane loads
/// neither the diagram runtime nor the math one. A panic in the renderer fails
/// this reply's render instead of the app (ADR-045). Off the main thread, as a
/// long reply takes as long to render as a long note (ADR-047).
#[tauri::command]
pub async fn chat_render_reply(markdown: String) -> Result<String, String> {
    crate::commands::offload::run_detached(
        crate::commands::offload::ERR_COMMAND_STOPPED,
        move || {
            render_reply_with(&markdown, |markdown| {
                jotra_render::render_markdown_fragment_untrusted(markdown).html
            })
        },
    )
    .await
}

fn render_reply_with(
    markdown: &str,
    render: impl FnOnce(&str) -> String,
) -> Result<String, String> {
    // The closure never returns an error of its own: an `Err` is a panic.
    jotra_core::preview::render_contained(|| Ok(render(markdown)))
        .map_err(|_| jotra_core::preview::RENDERER_PANICKED.to_string())
}

/// What the card reads when the tab's own save path refused the write.
///
/// The save answers in stable codes, which are not sentences a card may show,
/// and a card that says only that nothing was written leaves a person with
/// nowhere to go. The two refusals a person can act on get their own sentence;
/// anything else says which file and stops, because a code invented for
/// another surface is not a sentence.
fn save_error_sentence(name: &str, error: &str) -> String {
    use crate::commands::buffer::{ERR_FILE_REMOVED_ON_DISK, ERR_NOTE_READ_ONLY};
    if error.starts_with(ERR_NOTE_READ_ONLY) {
        return format!("{name} is read-only and was not written.");
    }
    if error.starts_with(ERR_FILE_REMOVED_ON_DISK) {
        return format!("{name} is no longer there and was not written.");
    }
    format!("{name} was not written.")
}

/// Tells the tab holding `file` that an applied proposal changed it.
///
/// The write carries no ignore stamp, because ADR-033 is right that the folder
/// watcher is the channel a write Jotra did not make reaches a tab through. That
/// channel is slow and, on a loaded machine, late. This is the same event the
/// watcher would build, delivered by the write itself; recording the written
/// bytes as the tab's disk state in the same step is what makes the watcher's
/// own delivery silent at
/// [`jotra_core::watcher::change_event::modification_is_news`], so the tab gets
/// one event rather than two.
///
/// A note nobody has open is told nothing, and answers `None`.
pub fn announce_applied_note(state: &AppState, file: &Path, bytes: &[u8]) -> Option<String> {
    let note_id = state.open_notes().note_at(file)?;
    announce_note_change(state, &note_id, file, bytes);
    Some(note_id)
}

/// The same notice, for a caller that already knows which tab holds the file.
///
/// A proposal applied to a file outside the notes folder took that tab's id
/// from the resolver rather than from the folder watch, and the watch is the
/// one thing that can be missing for such a file (see
/// [`crate::state::AppState::open_tabs`]). Splitting the lookup off is what
/// lets the tab be told either way.
pub fn announce_note_change(state: &AppState, note_id: &str, file: &Path, bytes: &[u8]) {
    state.record_disk_state_bytes(note_id, file, bytes);
    // The pane's write is not the editor's, so an opted-in file's scripts go
    // with it (ADR-043). An open-tab apply saves through the editor's path,
    // which carries the opt-in over its own write; this is what takes it back.
    crate::commands::preview::lapse_scripts_opt_in_now(state, note_id);
    // The digest the tab is handed is of the text it is about to read.
    let encoding = state
        .open_tabs()
        .encoding_of(note_id, bytes)
        .unwrap_or_else(TextEncoding::utf8);
    state
        .event_bus
        .emit(crate::watcher::open_files::open_note_modified(
            note_id,
            file,
            Some(bytes),
            encoding,
            Some(jotra_core::notes::Writer::Chat),
        ));
}

/// Sends one frame to the pane. A frame that cannot be delivered is a warning:
/// the reply is already in the file, and there is nothing a second attempt
/// would reach.
fn emit_to_pane<R: Runtime>(app: &AppHandle<R>, event: JotraFrontendEvent) {
    if let Err(error) = emit_event(app, event) {
        tracing::warn!(error = %error, "failed to emit chat frame");
    }
}

/// Starts a streaming reply, appending the user's turn to the conversation
/// first ([`chat::prepare_send`]).
///
/// `conversation_id` names the file the turns live in and keys the
/// `jotra://ai-chat` frames; `request_id` names this send among the sends that
/// conversation has had, so a stop and a frame both say which reply they mean.
///
/// Everything before the reply runs on the blocking pool: it reads the notes
/// and the key, and a locked key store waits for its password (ADR-047).
#[tauri::command]
pub async fn chat_send<R: Runtime>(
    app: AppHandle<R>,
    conversation_id: String,
    text: String,
    context_paths: Vec<String>,
    truncate_to: Option<usize>,
    request_id: String,
) -> Result<ChatSendAccepted, String> {
    let cfg = chat_config(&app);
    if text.trim().is_empty() {
        return Err(ChatError::EmptyMessage.to_string());
    }
    // Two streams on one conversation are two tasks appending to one file, so
    // the conversation is claimed before anything is read, in one lock, and
    // the guard hands it back on every path out of here — a refusal below as
    // surely as the end of the stream.
    let (cancel, guard) = begin_request(&app.state::<ChatState>(), &conversation_id, &request_id)?;

    let task_app = app.clone();
    let task_id = conversation_id.clone();
    // The claim goes with the work, which reads and writes the file it is on.
    let (prepared, guard) = crate::commands::offload::run_blocking(
        app.clone(),
        crate::commands::offload::ERR_COMMAND_STOPPED,
        move |state| {
            let catalog = task_app
                .state::<super::ai::AiState>()
                .live_catalog(&cfg.provider);
            let open_tabs = state.open_tabs();
            let prepared = chat::prepare_send(
                &cfg,
                &chat_store(&task_app),
                &state.notes_root(),
                &Tabs(&open_tabs),
                catalog.as_ref(),
                |account| super::ai::key_for(&task_app, account),
                &task_id,
                text,
                &context_paths,
                truncate_to,
            )?;
            Ok((prepared, guard))
        },
    )
    .await
    .map_err(super::ai::send_refusal)?;

    let client = super::ai::build_client_for(prepared.goes_direct())?;

    let attached = prepared.context.clone();
    let accepted_identity = prepared.identity.clone();
    let store = chat_store(&app);
    let task_app = app.clone();
    let task_id = conversation_id.clone();
    let task_request_id = request_id.clone();
    tauri::async_runtime::spawn(async move {
        // The conversation is this request's until the task ends, however it
        // ends: the guard is dropped by a return, by a panic in the stream or
        // in the save, and by the end of the reply alike.
        let _live = guard;
        chat::run_reply(
            &client,
            &prepared,
            &cancel,
            &store,
            &task_id,
            &task_request_id,
            |frame| emit_to_pane(&task_app, pane_event(frame)),
        )
        .await;
    });

    Ok(ChatSendAccepted {
        conversation_id,
        attached,
        identity: accepted_identity,
        request_id,
    })
}

/// Signals a live reply to stop. Further deltas are dropped and no proposal is
/// read out of half a reply: the text already on screen is the reply, and the
/// task saves it and emits `stopped` so the pane can render it.
///
/// The stop names the request it means. A pane that sent, was answered and
/// sent again would otherwise stop the second reply with the first one's
/// button; `None` is the blunt form shutdown uses, which stops whatever that
/// conversation is running.
#[tauri::command]
pub fn chat_stop(chat: State<'_, ChatState>, conversation_id: String, request_id: Option<String>) {
    chat.cancel(&conversation_id, request_id.as_deref());
}

/// Writes a proposal the user applied ([`apply_card`]).
///
/// Off the main thread: the write reads and writes the note's file, and waits
/// for any save of an open tab on it that is still landing (ADR-047).
#[tauri::command]
pub async fn chat_apply_proposal(
    app: AppHandle,
    conversation_id: String,
    turn: usize,
    path: String,
    new_content: String,
    before_hash: String,
) -> Result<ProposalOutcome, String> {
    crate::commands::offload::run_detached(crate::commands::buffer::ERR_WRITE_FAILED, move || {
        let card = Card {
            conversation_id: &conversation_id,
            turn,
            path: &path,
        };
        let outcome = apply_card(
            &app.state::<AppState>(),
            app.state::<ChatState>().earlier_texts(),
            &chat_host(&app),
            card,
            &new_content,
            &before_hash,
        );
        announce_activity(&app);
        outcome
    })
    .await
}

/// The file `path` names, and the turn ([`AppState::buffer_writes`]) of the
/// tab holding it when one does.
///
/// The file is resolved again once the turn is held: a write that landed
/// while the turn was awaited can have moved the tab, and the write is judged
/// against the file as the tabs hold it now. A tab that changed hands in that
/// wait is waited for in its turn.
fn context_in_turn(
    state: &AppState,
    notes_root: &Path,
    path: &str,
) -> (Option<chat::ContextFile>, Option<Turn>) {
    let open_tabs = state.open_tabs();
    let resolve = || chat::resolve_context_file(notes_root, &Tabs(&open_tabs), path).ok();
    let holder = |context: &chat::ContextFile| match &context.scope {
        chat::ContextScope::OpenTab { tab_id } => Some(tab_id.clone()),
        chat::ContextScope::Notes => open_tabs.note_at(&context.file),
    };
    let mut wanted = resolve().as_ref().and_then(holder);
    for _ in 0..CONTEXT_TURN_ATTEMPTS {
        let turn = wanted.as_deref().map(|id| state.buffer_writes.turn(id));
        let context = resolve();
        let holding = context.as_ref().and_then(holder);
        if holding == wanted {
            return (context, turn);
        }
        drop(turn);
        wanted = holding;
    }
    (None, None)
}

/// How many times [`context_in_turn`] follows a file from tab to tab before
/// it gives up on writing it.
const CONTEXT_TURN_ATTEMPTS: usize = 3;

/// Writes one proposal against the app's state, and tells the tab holding the
/// file what it now holds.
///
/// The turn of the tab holding the file ([`AppState::buffer_writes`]) is held
/// from the read that checks the offer to the notice that follows the write,
/// for a file only that tab reaches and for a note in the folder alike. A save
/// of the tab is then either landed before the check, which refuses the
/// offer, or waits until the write is told. A file only an open tab reaches is
/// written through that tab's save, and what it held before the write is kept
/// in `earlier` for its card's Undo.
pub fn apply_proposal_to_state(
    state: &AppState,
    earlier: &EarlierTexts,
    host: &str,
    path: &str,
    new_content: &str,
    before_hash: &str,
) -> Result<ProposalOutcome, String> {
    let notes_root = state.notes_root();
    let target = CardTarget::resolve(state, &notes_root, path);
    let open_tabs = state.open_tabs();
    let outcome = chat::apply_proposal_in_session(
        earlier,
        &notes_root,
        &Tabs(&open_tabs),
        &state.jotra_dir,
        host,
        path,
        new_content,
        before_hash,
        Some(&state.note_history),
        |tab_id, content, verified| target.write_tab(state, tab_id, content, verified),
    )
    .map(|applied| target.holding(applied));
    // Only a write that moved bytes has something to tell a tab. An apply of
    // the text the note already holds leaves the file exactly as the tab has
    // it, so an event about it would be a notice about nothing.
    if outcome.as_ref().is_ok_and(|applied| applied.changed) {
        target.announce(state, Some(new_content));
    }
    drop(target);
    outcome
}

/// A card in the pane: the change one stored turn offers, by the name the pane
/// has for its file.
#[derive(Debug, Clone, Copy)]
pub struct Card<'a> {
    /// The conversation the card is in.
    pub conversation_id: &'a str,
    /// The turn that offers the change.
    pub turn: usize,
    /// The file the change is for.
    pub path: &'a str,
}

impl Card<'_> {
    /// The file the card is for, in full ([`chat::card_file`]).
    fn file(&self, state: &AppState, chats: &ChatStore) -> Result<String, String> {
        chat::card_file(
            chats,
            &state.notes_root(),
            self.conversation_id,
            self.turn,
            self.path,
        )
    }
}

/// Writes the change a card offers, and records what became of it.
///
/// The status reaches the conversation whichever way the write went: a
/// proposal the guard refused is as decided as one it wrote, and a card that
/// still offered its two buttons after a refusal would offer a write that
/// cannot happen.
pub fn apply_card(
    state: &AppState,
    earlier: &EarlierTexts,
    host: &str,
    card: Card<'_>,
    new_content: &str,
    before_hash: &str,
) -> Result<ProposalOutcome, String> {
    let chats = ChatStore::new(&state.jotra_dir);
    let file = card.file(state, &chats)?;
    let outcome = apply_proposal_to_state(state, earlier, host, &file, new_content, before_hash);
    chat::record_apply(&chats, card.conversation_id, card.turn, card.path, &outcome);
    outcome
}

/// Puts back what a card's file held before its change was applied, and records
/// that in the conversation.
pub fn undo_card(
    state: &AppState,
    earlier: &EarlierTexts,
    host: &str,
    card: Card<'_>,
    before_hash: &str,
    applied_hash: &str,
) -> Result<ProposalOutcome, String> {
    let chats = ChatStore::new(&state.jotra_dir);
    let file = card.file(state, &chats)?;
    let outcome = undo_proposal_to_state(state, earlier, host, &file, before_hash, applied_hash);
    if outcome.is_ok() {
        chat::record_undo(&chats, card.conversation_id, card.turn, card.path);
    }
    outcome
}

/// Records that a card's change was read and turned down.
pub fn discard_card(state: &AppState, host: &str, card: Card<'_>) -> Result<(), String> {
    let chats = ChatStore::new(&state.jotra_dir);
    let file = card.file(state, &chats)?;
    chat::record_discard(&chats, card.conversation_id, card.turn, card.path)?;
    discard_proposal_inner(
        &state.notes_root(),
        &state.open_tabs(),
        &state.jotra_dir,
        host,
        &file,
    );
    Ok(())
}

/// The file a card's Apply or Undo writes, resolved in the turn of the tab
/// holding it ([`context_in_turn`]), which is held from here to the notice
/// that follows the write.
///
/// A file only an open tab reaches is written through that tab's save.
struct CardTarget {
    context: Option<chat::ContextFile>,
    tab_turn: Option<Turn>,
    name: String,
    /// The digest of the bytes the tab's save wrote, once it has.
    written: Cell<Option<Sha256Digest>>,
}

impl CardTarget {
    fn resolve(state: &AppState, notes_root: &Path, path: &str) -> Self {
        let (context, tab_turn) = context_in_turn(state, notes_root, path);
        let name = context
            .as_ref()
            .map_or_else(|| file_name_only(path), chat::context_name);
        Self {
            context,
            tab_turn,
            name,
            written: Cell::new(None),
        }
    }

    /// `outcome` naming what the file holds once the tab's save wrote it.
    ///
    /// The save keeps the file's line ending, byte order mark and encoding, so
    /// the bytes that landed are not the text the write was handed, and the
    /// digest Undo checks the file against has to be of the bytes.
    fn holding(&self, outcome: ProposalOutcome) -> ProposalOutcome {
        match self.written.get() {
            Some(digest) => ProposalOutcome {
                hash: jotra_core::hash::digest_hex(digest),
                ..outcome
            },
            None => outcome,
        }
    }

    /// Saves `content` through the tab, in the turn taken at [`Self::resolve`].
    fn write_tab(
        &self,
        state: &AppState,
        tab_id: &str,
        content: &str,
        verified: &[u8],
    ) -> Result<(), String> {
        let Some(turn) = self.tab_turn.as_ref().filter(|turn| turn.key() == tab_id) else {
            return Err(format!("{} was not written.", self.name));
        };
        // The write has just read this file and found it holding what the card
        // expected, and those are the bytes handed here. Recording them as the
        // tab's disk state is what stops the buffer store's own guard reading
        // the write as one landing over a change Jotra never saw, which for a
        // file outside the folder would leave a dated copy beside it.
        if let Some(context) = self.context.as_ref() {
            crate::commands::buffer::record_read_for_write(state, tab_id, &context.file, verified);
        }
        crate::commands::buffer::write_through_tab(state, turn, content)
            .map_err(|error| save_error_sentence(&self.name, &error))?;
        // The save recorded the state it wrote, and the turn held here keeps
        // any other record of this tab from landing before it is read.
        self.written
            .set(state.disk_state(tab_id).map(|disk| disk.hash));
        Ok(())
    }

    /// Tells the tab holding the file what it now holds.
    ///
    /// The write keeps the line ending and the encoding the file keeps, so
    /// what landed is not always the string that was written, and the tab is
    /// told what the file holds. `written` stands in for a file that cannot be
    /// read back.
    fn announce(&self, state: &AppState, written: Option<&str>) {
        let Some(context) = self.context.as_ref() else {
            return;
        };
        let Some(bytes) = std::fs::read(&context.file)
            .ok()
            .or_else(|| written.map(|text| text.as_bytes().to_vec()))
        else {
            return;
        };
        match &context.scope {
            chat::ContextScope::OpenTab { tab_id } => {
                announce_note_change(state, tab_id, &context.file, &bytes);
            }
            chat::ContextScope::Notes => {
                announce_applied_note(state, &context.file, &bytes);
            }
        }
    }
}

/// Undoes a proposal the user applied ([`undo_card`]).
///
/// Undo is a second write the activity log records on its own line. Off the
/// main thread, like the apply it undoes (ADR-047).
#[tauri::command]
pub async fn chat_undo_proposal(
    app: AppHandle,
    conversation_id: String,
    turn: usize,
    path: String,
    before_hash: String,
    applied_hash: String,
) -> Result<ProposalOutcome, String> {
    crate::commands::offload::run_detached(crate::commands::buffer::ERR_WRITE_FAILED, move || {
        let card = Card {
            conversation_id: &conversation_id,
            turn,
            path: &path,
        };
        let outcome = undo_card(
            &app.state::<AppState>(),
            app.state::<ChatState>().earlier_texts(),
            &chat_host(&app),
            card,
            &before_hash,
            &applied_hash,
        );
        announce_activity(&app);
        outcome
    })
    .await
}

/// Undoes one proposal against the app's state
/// ([`chat::undo_proposal_in_session`]).
///
/// A note goes back through the note host to the version its history kept. A
/// file outside the folder goes back through its tab's save to the text
/// `earlier` kept when the card applied.
pub fn undo_proposal_to_state(
    state: &AppState,
    earlier: &EarlierTexts,
    host: &str,
    path: &str,
    before_hash: &str,
    applied_hash: &str,
) -> Result<ProposalOutcome, String> {
    let notes_root = state.notes_root();
    let target = CardTarget::resolve(state, &notes_root, path);
    let open_tabs = state.open_tabs();
    let mut put_back = String::new();
    let outcome = chat::undo_proposal_in_session(
        earlier,
        &notes_root,
        &Tabs(&open_tabs),
        &state.jotra_dir,
        host,
        path,
        before_hash,
        applied_hash,
        Some(&state.note_history),
        |tab_id, content, verified| {
            put_back = content.to_string();
            target.write_tab(state, tab_id, content, verified)
        },
    )
    .map(|undone| target.holding(undone));
    if outcome.as_ref().is_ok_and(|undone| undone.changed) {
        // A note was written by the note host, not through `put_back`.
        let written = match target.context.as_ref() {
            Some(context) if matches!(context.scope, chat::ContextScope::Notes) => None,
            _ => Some(put_back.as_str()),
        };
        target.announce(state, written);
    }
    drop(target);
    outcome
}

/// Records that a proposal was read and not applied ([`discard_card`]).
#[tauri::command]
pub async fn chat_discard_proposal(
    app: AppHandle,
    conversation_id: String,
    turn: usize,
    path: String,
) -> Result<(), String> {
    crate::commands::offload::run_detached(
        crate::commands::offload::ERR_COMMAND_STOPPED,
        move || {
            let card = Card {
                conversation_id: &conversation_id,
                turn,
                path: &path,
            };
            discard_card(&app.state::<AppState>(), &chat_host(&app), card)?;
            announce_activity(&app);
            Ok(())
        },
    )
    .await
}

/// The host the pane is talking to, which is how the log names it.
fn chat_host(app: &AppHandle) -> String {
    let cfg = chat_config(app);
    polish::resolve_endpoint(&cfg.effective_base_url())
        .map(|target| target.host)
        .unwrap_or_default()
}

/// Tells any open activity view that the log grew.
fn announce_activity(app: &AppHandle) {
    if let Err(error) = emit_event(app, JotraFrontendEvent::ActivityChanged {}) {
        tracing::warn!(error = %error, "failed to emit activity event");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::buffer::{ERR_FILE_REMOVED_ON_DISK, ERR_NOTE_READ_ONLY};

    #[test]
    fn a_save_refusal_says_why_the_file_was_not_written() {
        assert_eq!(
            save_error_sentence(
                "README.md",
                &format!("{ERR_NOTE_READ_ONLY}: note tab-1 is read-only")
            ),
            "README.md is read-only and was not written."
        );
        assert_eq!(
            save_error_sentence(
                "README.md",
                &format!("{ERR_FILE_REMOVED_ON_DISK}: note tab-1 has no file on disk any more")
            ),
            "README.md is no longer there and was not written."
        );
    }

    #[test]
    fn a_save_refusal_with_no_known_code_still_names_the_file() {
        assert_eq!(
            save_error_sentence("README.md", "ERR_PERMISSION_DENIED: the filesystem said no"),
            "README.md was not written."
        );
        assert_eq!(
            save_error_sentence("README.md", ""),
            "README.md was not written.",
            "a code the card has no sentence for still says which file, never the code"
        );
    }
}

#[cfg(test)]
mod render_reply_tests {
    use super::*;

    #[test]
    fn a_reply_renders_to_its_fragment() {
        assert_eq!(
            tauri::async_runtime::block_on(chat_render_reply("**bold**".to_string()))
                .unwrap()
                .trim(),
            "<p><strong>bold</strong></p>"
        );
    }

    #[test]
    fn a_renderer_panic_fails_the_reply_without_quoting_it() {
        let failed = render_reply_with("a private reply", |text| panic!("renderer bug on {text}"));

        assert_eq!(
            failed,
            Err(jotra_core::preview::RENDERER_PANICKED.to_string())
        );
    }
}
