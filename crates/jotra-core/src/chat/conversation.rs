//! The document one conversation is saved as (ADR-040 section 8).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::*;

/// The schema every conversation file is written at (ADR-040 section 8).
pub const CONVERSATION_SCHEMA_VERSION: u32 = 1;

/// The largest a conversation file may become before a send is refused.
pub const MAX_CONVERSATION_BYTES: usize = 4 * 1024 * 1024;

/// How much of the first user turn names the conversation.
pub const TITLE_MAX_CHARS: usize = 60;

/// What a conversation is called until a turn or the user names it.
const DEFAULT_TITLE: &str = "New chat";

/// One conversation, which is what a chat file holds.
///
/// It carries the turns, the proposals with their status, and attachments by
/// path, size and digest. It carries no API key and no attached note's text:
/// the note is on disk, and a second copy here would be a copy ADR-028 forbids
/// (ADR-031 rule 5.2, as amended by ADR-040). A proposal's text is the one
/// exception, and only while nobody has decided on it
/// ([`Conversation::set_proposal_status`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversation {
    /// [`CONVERSATION_SCHEMA_VERSION`] at the time it was written.
    pub version: u32,
    /// The conversation's id, which is also its file name.
    pub id: String,
    /// What the pane calls it.
    pub title: String,
    /// When it was created, RFC 3339.
    pub created_at: String,
    /// When it last changed, RFC 3339.
    pub updated_at: String,
    /// The provider the turns were sent to.
    pub provider: String,
    /// The model the turns were sent to.
    pub model: String,
    /// The turns, oldest first.
    pub turns: Vec<StoredTurn>,
}

/// One turn as the file holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredTurn {
    /// Who said it.
    pub role: Role,
    /// What was said, with any proposal already removed (section 9).
    pub content: String,
    /// The folder the turn names its files in, in full: the notes folder it was
    /// sent from. Absent on a turn that names no file by its place in one, and
    /// in files written before the field existed, whose files are in the folder
    /// in use ([`Conversation::stamp_folder`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// The notes a user turn put in front of the model.
    #[serde(default)]
    pub attachments: Vec<AttachmentRef>,
    /// The changes an assistant turn asked for.
    #[serde(default)]
    pub proposals: Vec<StoredProposal>,
    /// Which connection answered, for an assistant turn. Absent in files
    /// written before the field existed, and on every user turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<RequestIdentity>,
    /// The blocks an assistant turn wrote that could not become a proposal.
    ///
    /// Defaulted on load, so a file written before this existed reads as a
    /// turn that dropped nothing.
    #[serde(default)]
    pub dropped: Vec<DroppedProposal>,
    /// The reply reached the model's token ceiling, so it is the start of an
    /// answer rather than the whole of one.
    #[serde(default)]
    pub truncated: bool,
}

/// An attached note, named rather than copied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    /// The note's place in [`StoredTurn::folder`], or the whole path of a file
    /// that was outside it.
    pub path: String,
    /// How large the note was when it was attached.
    pub bytes: u64,
    /// The digest of what was read, hex-encoded.
    pub hash: String,
}

/// What a finished reply produced, beside its text.
///
/// Held together because a turn is written once: the proposals a person can
/// apply, the blocks that could not become one, and whether the reply reached
/// the token ceiling before it finished.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssistantReply {
    /// The offers the card shows.
    pub proposals: Vec<StoredProposal>,
    /// The blocks that were dropped, with the reason.
    pub dropped: Vec<DroppedProposal>,
    /// The reply was cut off at the token ceiling.
    pub truncated: bool,
}

/// A proposal as the file holds it.
///
/// The hunks of [`Proposal`] are not written: they are a view of two texts,
/// one of which is the note on disk, and a note read now may have moved on.
/// They are computed again when the conversation is opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredProposal {
    /// The note it changes, named as [`AttachmentRef::path`] names one.
    pub path: String,
    /// The one line the model gave for it, empty when it gave none.
    pub summary: String,
    /// What the note held when the request was built.
    pub before_hash: String,
    /// The whole text the note would hold, until the proposal is applied or
    /// discarded. Empty after that: the note holds the text or the person
    /// turned it down, and a copy kept here would outlive the note.
    pub new_content: String,
    /// What became of it.
    pub status: ProposalStatus,
    /// What the note held once the proposal was applied, which is what Undo
    /// is judged against. Absent until then, and on a proposal an earlier
    /// build applied, which offers no Undo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_hash: Option<String>,
    /// Undo put back what the note held before the proposal was applied. The
    /// status stays `applied`, which a build without this field still reads.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undone: bool,
}

/// What became of one proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProposalStatus {
    /// Nobody has decided yet.
    Pending,
    /// The user wrote it to the note.
    Applied,
    /// The user turned it down.
    Discarded,
    /// Jotra turned it down, because the note had changed since it was read.
    Refused,
}

impl StoredTurn {
    /// The turn as it reads while Jotra uses `in_use`: a file is called by its
    /// place there when the turn was sent from that folder, and by its whole
    /// path when it was sent from another.
    pub fn seen_from(mut self, in_use: &Path) -> Self {
        let Some(folder) = self.folder.take().map(PathBuf::from) else {
            return self;
        };
        if folder != in_use {
            for name in self.names_mut() {
                *name = text(&in_full(&folder, name));
            }
        }
        self
    }

    /// The file this turn calls `name`, in full. `in_use` is the folder in use,
    /// which holds the files of a turn with no folder recorded.
    fn file(&self, name: &str, in_use: &Path) -> PathBuf {
        in_full(self.folder_or(in_use), name)
    }

    /// What the model is told the file this turn calls `name` is called: its
    /// place in the folder in use, with the name of its own folder before it
    /// when that is another one. No name tells where a folder is on this
    /// machine (ADR-031 rule 2.5).
    fn prompt_name(&self, name: &str, in_use: &Path) -> String {
        let folder = self.folder_or(in_use);
        if !is_place(name) {
            return outside_name(name);
        }
        match folder.file_name().filter(|_| folder != in_use) {
            Some(folder) => format!("{}/{name}", folder.to_string_lossy()),
            None => name.to_string(),
        }
    }

    /// The turn with `folder` recorded, when it names a file by its place.
    fn in_folder(mut self, folder: Option<String>) -> Self {
        self.folder = folder.filter(|_| self.has_places());
        self
    }

    fn folder_or<'a>(&'a self, in_use: &'a Path) -> &'a Path {
        self.folder.as_deref().map_or(in_use, Path::new)
    }

    fn has_places(&self) -> bool {
        self.names().any(is_place)
    }

    fn names(&self) -> impl Iterator<Item = &str> {
        let attached = self.attachments.iter().map(|note| note.path.as_str());
        attached.chain(self.proposals.iter().map(|item| item.path.as_str()))
    }

    fn names_mut(&mut self) -> impl Iterator<Item = &mut String> {
        let attached = self.attachments.iter_mut().map(|note| &mut note.path);
        attached.chain(self.proposals.iter_mut().map(|item| &mut item.path))
    }
}

/// Whether a stored name is a place in the turn's folder, rather than the whole
/// path of a file outside it.
fn is_place(name: &str) -> bool {
    Path::new(name).is_relative()
}

/// The file `name` is in `folder`, in full. A place has `/` between its
/// segments on every system.
fn in_full(folder: &Path, name: &str) -> PathBuf {
    if !is_place(name) {
        return PathBuf::from(name);
    }
    let mut file = folder.to_path_buf();
    file.extend(name.split('/'));
    file
}

/// The place of `file` in `folder`, or `None` when it is not inside it.
fn place_in(folder: &Path, file: &Path) -> Option<String> {
    let segments: Vec<_> = file
        .strip_prefix(folder)
        .ok()?
        .components()
        .map(|segment| segment.as_os_str().to_string_lossy())
        .collect();
    (!segments.is_empty()).then(|| segments.join("/"))
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl Conversation {
    /// An empty conversation, created at `now`.
    pub fn new(id: String, now: String, provider: String, model: String) -> Self {
        Self {
            version: CONVERSATION_SCHEMA_VERSION,
            id,
            title: DEFAULT_TITLE.to_string(),
            created_at: now.clone(),
            updated_at: now,
            provider,
            model,
            turns: Vec::new(),
        }
    }

    /// The title one turn's text gives a conversation.
    ///
    /// The first line that holds something, trimmed and cut at
    /// [`TITLE_MAX_CHARS`] characters. Text that holds nothing keeps the
    /// default, so an untitled conversation reads as one rather than as a
    /// blank row.
    pub fn title_from(text: &str) -> String {
        text.lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| line.chars().take(TITLE_MAX_CHARS).collect())
            .unwrap_or_else(|| DEFAULT_TITLE.to_string())
    }

    /// Appends a user turn sent from `folder`, naming the conversation if it is
    /// still unnamed.
    pub fn push_user(
        &mut self,
        content: String,
        attachments: Vec<AttachmentRef>,
        folder: Option<&Path>,
        now: String,
    ) {
        if self.title == DEFAULT_TITLE {
            self.title = Self::title_from(&content);
        }
        let turn = StoredTurn {
            role: Role::User,
            content,
            folder: None,
            attachments,
            proposals: Vec::new(),
            identity: None,
            dropped: Vec::new(),
            truncated: false,
        };
        self.turns.push(turn.in_folder(folder.map(text)));
        self.updated_at = now;
    }

    /// Appends an assistant turn, what it carried and lost, and the
    /// connection that answered. Its files are in the folder of the turn it
    /// answers.
    pub fn push_assistant(
        &mut self,
        content: String,
        reply: AssistantReply,
        identity: Option<RequestIdentity>,
        now: String,
    ) {
        let asked_from = self.turns.last().and_then(|asked| asked.folder.clone());
        let turn = StoredTurn {
            role: Role::Assistant,
            content,
            folder: None,
            attachments: Vec::new(),
            proposals: reply.proposals,
            identity,
            dropped: reply.dropped,
            truncated: reply.truncated,
        };
        self.turns.push(turn.in_folder(asked_from));
        self.updated_at = now;
    }

    /// Cuts the conversation back to `len` turns.
    ///
    /// This is what retrying and editing a turn do before the new turn is
    /// appended: what was after it is gone from the file on the next save.
    pub fn truncate(&mut self, len: usize, now: String) {
        self.turns.truncate(len);
        self.updated_at = now;
    }

    /// The turns as a request carries them: who spoke and what they said.
    ///
    /// Attachments stay here. A note reaches the model through the context the
    /// request is built with, read at send time, never from what a file
    /// remembers. A reply that offered changes carries one line per change,
    /// naming the file, the summary and what became of it, because the text
    /// it was stored with has the change removed and "do the same to the next
    /// one" needs the model to know what it did. A file of another folder than
    /// `in_use`, the one in use, is named with that folder's name.
    pub fn request_turns(&self, in_use: &Path) -> Vec<ChatTurn> {
        self.turns
            .iter()
            .map(|turn| {
                let mut content = turn.content.clone();
                for proposal in &turn.proposals {
                    if !content.is_empty() {
                        content.push_str("\n\n");
                    }
                    let name = turn.prompt_name(&proposal.path, in_use);
                    content.push_str(&proposal_line(&name, proposal));
                }
                ChatTurn {
                    role: turn.role,
                    content,
                }
            })
            .collect()
    }

    /// The file the card of a proposal in turn `turn` is for, in full. `name` is
    /// what the proposal is stored under, or the whole path.
    ///
    /// A reply that could not be saved has no turn here. Its card is answered
    /// for by the last one, which is the turn it replied to.
    pub fn proposal_file(&self, turn: usize, name: &str, in_use: &Path) -> PathBuf {
        match self.turns.get(turn).or_else(|| self.turns.last()) {
            Some(turn) => turn.file(name, in_use),
            None => in_full(in_use, name),
        }
    }

    /// Records `folder` for every turn that names a file by its place in a
    /// folder nobody recorded, returning whether there was one.
    ///
    /// Such a turn is about the folder in use, so this is what keeps it about
    /// that folder once Jotra uses another.
    pub fn stamp_folder(&mut self, folder: &Path) -> bool {
        let mut is_stamped = false;
        for turn in &mut self.turns {
            if turn.folder.is_none() && turn.has_places() {
                turn.folder = Some(text(folder));
                is_stamped = true;
            }
        }
        is_stamped
    }

    /// Every file the turns name, in full.
    pub fn files<'a>(&'a self, in_use: &'a Path) -> impl Iterator<Item = PathBuf> + 'a {
        self.turns
            .iter()
            .flat_map(move |turn| turn.names().map(move |name| turn.file(name, in_use)))
    }

    /// Follows a move of `in_use`, the folder in use, returning whether a name
    /// changed. `now_at` answers where a file or a folder is now, and `None` for
    /// one that was left where it was.
    ///
    /// A file that did not go with its turn's folder is named in full from here
    /// on, so the name is not read as a file the new folder has there.
    pub fn follow_move(
        &mut self,
        in_use: &Path,
        now_at: impl Fn(&Path) -> Option<PathBuf>,
    ) -> bool {
        let mut has_followed = false;
        for turn in &mut self.turns {
            let folder = turn.folder_or(in_use).to_path_buf();
            let folder_now = now_at(&folder).unwrap_or_else(|| folder.clone());
            for name in turn.names_mut() {
                let file = in_full(&folder, name);
                let file_now = now_at(&file).unwrap_or(file);
                let place = is_place(name).then(|| place_in(&folder_now, &file_now));
                let name_now = place.flatten().unwrap_or_else(|| text(&file_now));
                has_followed |= *name != name_now;
                *name = name_now;
            }
            if let Some(recorded) = &mut turn.folder {
                let recorded_now = text(&folder_now);
                has_followed |= *recorded != recorded_now;
                *recorded = recorded_now;
            }
        }
        has_followed
    }

    /// Records what became of one proposal, returning false when the turn or
    /// the path names nothing. `path` is what the proposal is stored under, or
    /// the file in full.
    ///
    /// An applied or discarded proposal drops its text and keeps its digest
    /// and summary (ADR-040 section 8, amended): the decision is made, and the
    /// whole proposed note left here would outlive a note the person later
    /// deletes. A refused one keeps it, because Apply is still offered.
    pub fn set_proposal_status(
        &mut self,
        turn: usize,
        path: &str,
        status: ProposalStatus,
        now: String,
    ) -> bool {
        let Some(proposal) = self.proposal_mut(turn, path) else {
            return false;
        };
        proposal.status = status;
        if matches!(status, ProposalStatus::Applied | ProposalStatus::Discarded) {
            proposal.new_content = String::new();
        }
        self.updated_at = now;
        true
    }

    /// Records that a proposal was applied and left the note holding the text
    /// `applied_hash` names, returning false when the turn or the path names
    /// nothing.
    pub fn record_applied(
        &mut self,
        turn: usize,
        path: &str,
        applied_hash: String,
        now: String,
    ) -> bool {
        if !self.set_proposal_status(turn, path, ProposalStatus::Applied, now) {
            return false;
        }
        if let Some(proposal) = self.proposal_mut(turn, path) {
            proposal.applied_hash = Some(applied_hash);
            proposal.undone = false;
        }
        true
    }

    /// Records that Undo put back what the note held before an applied
    /// proposal, returning false when the turn or the path names nothing.
    pub fn record_undone(&mut self, turn: usize, path: &str, now: String) -> bool {
        let Some(proposal) = self.proposal_mut(turn, path) else {
            return false;
        };
        proposal.undone = true;
        self.updated_at = now;
        true
    }

    /// Drops the proposed text of every proposal already applied or
    /// discarded, returning whether anything was dropped.
    ///
    /// A file written before decided proposals dropped their text still holds
    /// it (ADR-040 section 8, amended); opening it is when it is cleaned.
    pub fn drop_decided_text(&mut self) -> bool {
        let mut dropped = false;
        for proposal in self.turns.iter_mut().flat_map(|turn| &mut turn.proposals) {
            if matches!(
                proposal.status,
                ProposalStatus::Applied | ProposalStatus::Discarded
            ) && !proposal.new_content.is_empty()
            {
                proposal.new_content = String::new();
                dropped = true;
            }
        }
        dropped
    }

    fn proposal_mut(&mut self, turn: usize, path: &str) -> Option<&mut StoredProposal> {
        let turn = self.turns.get_mut(turn)?;
        let folder = turn.folder.as_deref().map(Path::new);
        turn.proposals.iter_mut().find(|item| {
            item.path == path
                || folder.is_some_and(|folder| in_full(folder, &item.path) == Path::new(path))
        })
    }
}

/// The line an earlier proposal for the file `name` adds to its turn in a
/// request.
///
/// The file is written as the attached list writes it, so one request spells a
/// file one way and a line break in a name does not split the line.
fn proposal_line(name: &str, proposal: &StoredProposal) -> String {
    let name = write_path_attribute(name);
    let outcome = match proposal.status {
        ProposalStatus::Pending => "not decided",
        ProposalStatus::Applied => "applied",
        ProposalStatus::Discarded => "discarded",
        ProposalStatus::Refused => "not applied",
    };
    let summary = proposal.summary.trim();
    if summary.is_empty() {
        format!("[Proposed a change to {name}; {outcome}.]")
    } else {
        format!("[Proposed a change to {name}: {summary}; {outcome}.]")
    }
}

/// What the model is told a file outside the notes folder is called: the folder
/// it is in and its own name, as its attachment was (ADR-031 rule 2.5, amended
/// 2026-09-19), never the whole path.
fn outside_name(path: &str) -> String {
    let file = Path::new(path);
    let name = file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match file.parent().and_then(Path::file_name) {
        Some(folder) => format!("{}/{name}", folder.to_string_lossy()),
        None => name,
    }
}

impl From<&Proposal> for StoredProposal {
    fn from(proposal: &Proposal) -> Self {
        Self {
            path: proposal.path.clone(),
            summary: proposal.summary.clone(),
            before_hash: proposal.before_hash.clone(),
            new_content: proposal.new_content.clone(),
            status: ProposalStatus::Pending,
            applied_hash: None,
            undone: false,
        }
    }
}
