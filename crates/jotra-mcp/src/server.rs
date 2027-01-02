//! The protocol, and the only file in the crate that names `rmcp`.
//!
//! Every tool declared here forwards straight to a [`ToolHost`] method and
//! turns a [`ToolError`] into an MCP error. An SDK bump touches this file and
//! nothing else, which is why the tool surface next door carries no protocol
//! type (ADR-032 section 8).
//!
//! Each tool body runs on the blocking pool: a walk of a large folder or an
//! index query holds a pool thread, not the one thread the protocol runs on,
//! so a cancellation or a ping is answered while it works. Every answer is a
//! JSON object, sent as structured content and as the same compact JSON in a
//! text block for a client that reads only text.
//!
//! The transport is stdio, to a process the user's client launched. Nothing
//! here opens a socket or makes a request (ADR-031 rules 2.3 and 2.4).
//!
//! A session speaks the [`Dialect`] of the name the command was started as:
//! the server name, the name it lists the open tool under and the resource
//! scheme it lists. Calls under either tool name and reads under either
//! scheme are answered in both (ADR-059 decision 7).

use std::borrow::Cow;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CacheScope, CallToolResult, Implementation, ListResourceTemplatesResult, ListResourcesResult,
    ListToolsResult, PaginatedRequestParams, ProtocolVersion, ReadResourceRequestParams,
    ReadResourceResponse, ReadResourceResult, Resource, ResourceContents, ResourceTemplate,
    ResultType, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::{IntoTransport, Transport};
use rmcp::{schemars, tool, tool_handler, tool_router};
use rmcp::{ErrorData, Peer, RoleServer, ServerHandler, ServiceExt};
use serde::Deserialize;

use jotra_core::mcp_dialect::{Dialect, OPEN_IN_APP_TOOL};
use jotra_core::note_history::MAX_NOTE_BYTES as VERSIONED_BYTES;

use crate::consent::ClientId;
use crate::tools::{
    file_resource_prefix, file_resource_uri, index_resource_uri, resource_target, Caller,
    ResourceTarget, ToolError, ToolHost, VersionsKept, MAX_RESULTS,
};

/// How many notes or hits a call answers with when the client named no number.
const DEFAULT_LIMIT: usize = 100;

/// Where [`INSTRUCTIONS`] names the open tool, filled with the name the
/// session lists it under.
const OPEN_TOOL_SLOT: &str = "{open_tool}";

/// What the server tells a client about itself.
const INSTRUCTIONS: &str = "Reads and writes the notes in the user's Jotra folder. Paths are \
     relative to that folder, such as Ideas/Launch.md, in answers and in arguments. \
     list_notes and search_notes answer a page at a time: pass the next_cursor an answer \
     carries as cursor to get the next page. Reading and writing are approved separately, \
     in Jotra. To change part of a note, use append_note to add to its end or \
     replace_in_note to swap one passage, rather than sending the whole note back. Read a \
     note before you write it whole: write_note compares the note with the text you read, \
     and writes a note you have not read only when you pass overwrite. today is the day's \
     file. {open_tool} shows a file to the user in Jotra, and answers with open_url, a \
     jotra:// link you can hand them. get_context answers the file open in Jotra and what \
     the user selected in it, when the user lets this program see it. The folder index resource lists every file with its title, tags and \
     links. {versions} Nothing here deletes a note.";

/// Where [`INSTRUCTIONS`] and the write tools' descriptions say what a write
/// does to the text it replaces, filled from [`ToolHost::versions_kept`] each
/// time the server describes itself: the app can move its folder while the
/// server runs.
const VERSIONS_SLOT: &str = "{versions}";

/// The largest text the version store keeps, from the ceiling it applies
/// ([`jotra_core::note_history::is_versionable`]).
fn version_ceiling() -> String {
    const MB: u64 = 1024 * 1024;
    let bytes = VERSIONED_BYTES;
    if bytes.is_multiple_of(MB) {
        format!("{} MB ({bytes} bytes)", bytes / MB)
    } else {
        format!("{bytes} bytes")
    }
}

/// What a write does to the text it replaces, on a host that keeps `kept`,
/// and every case in which the write's `version_kept` answers false.
fn versions_sentence(kept: &VersionsKept) -> String {
    let ceiling = version_ceiling();
    let (kept_in, outside) = match kept {
        VersionsKept::Every => (String::new(), String::new()),
        VersionsKept::Under(folder) => (
            format!(
                ", in the files under {folder}/; a write to any other file replaces its text for \
                 good"
            ),
            format!("a file outside {folder}/, "),
        ),
        VersionsKept::Never => {
            return "This server keeps no versions: a write replaces the text for good.".to_string()
        }
    };
    format!(
        "Jotra keeps the text a write replaces as a version, up to {ceiling}{kept_in}. Each \
         write answers version_kept: true when Jotra kept the text it replaced; false for a new \
         file, a write that leaves the file as it was, a replaced text over that size, \
         {outside}or a version Jotra could not store."
    )
}

/// `tool` with [`VERSIONS_SLOT`] in its description filled for `kept`.
fn described(mut tool: Tool, kept: &VersionsKept) -> Tool {
    let filled = tool
        .description
        .as_deref()
        .filter(|description| description.contains(VERSIONS_SLOT))
        .map(|description| description.replace(VERSIONS_SLOT, &versions_sentence(kept)));
    if let Some(filled) = filled {
        tool.description = Some(filled.into());
    }
    tool
}

/// Arguments to `list_notes`.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct ListNotesArgs {
    /// Only notes whose path starts with this, such as Projects/.
    pub prefix: Option<String>,
    /// The next_cursor an earlier list_notes answer carried, for the page
    /// after it.
    pub cursor: Option<String>,
    /// Most notes to return. Up to 500.
    pub limit: Option<usize>,
}

/// Arguments to `search_notes`.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct SearchNotesArgs {
    /// The words to look for.
    pub query: String,
    /// The next_cursor an earlier search_notes answer carried, for the page
    /// after it.
    pub cursor: Option<String>,
    /// Most hits to return. Up to 500.
    pub limit: Option<usize>,
}

/// Arguments to every tool that names one note.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct NotePathArgs {
    /// The note's path inside the notes folder, as list_notes returns it,
    /// such as Ideas/Launch.md.
    pub path: String,
}

/// Arguments to `write_note`.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct WriteNoteArgs {
    /// The note's path inside the notes folder, as list_notes returns it,
    /// such as Ideas/Launch.md. The note has to be there already;
    /// create_note is what makes a new one.
    pub path: String,
    /// The whole note, frontmatter included. It replaces what the file
    /// holds, byte for byte.
    pub content: String,
    /// The hash read_note or an earlier write_note returned for this note.
    /// The write is made only while the note still holds that text; a note
    /// somebody edited in between is left alone, and your text is written
    /// beside it unless Jotra asks before your writes, which writes nothing
    /// then. Leave it out and the note is compared with the text you
    /// last read or wrote in this session, and a note you have not read is
    /// refused.
    pub expected_hash: Option<String>,
    /// Replace whatever the note holds now without comparing it with
    /// anything you read. The only way to write a note you have not read in
    /// this session; not allowed with expected_hash. Jotra's activity list
    /// names the overwrite.
    #[serde(default)]
    pub overwrite: bool,
}

/// Arguments to `create_note`.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct CreateNoteArgs {
    /// What to call the note. It becomes the file name, in the notes
    /// folder. A name ending in .md, .markdown, .txt or .text keeps that
    /// format; any other name gets the format set in Jotra. A name already
    /// taken is not written over.
    pub name: String,
    /// The text the note starts with.
    pub content: String,
}

/// Arguments to `rename_note`.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct RenameNoteArgs {
    /// The note's path inside the notes folder, as list_notes returns it.
    pub path: String,
    /// What to call it instead. It stays in the folder it is in.
    pub new_name: String,
}

/// Arguments to `append_note`.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct AppendNoteArgs {
    /// The note's path inside the notes folder, as list_notes returns it.
    pub path: String,
    /// The text to add. It goes on lines of its own after what the note
    /// holds, in the note's line ending.
    pub text: String,
}

/// Arguments to `replace_in_note`.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct ReplaceInNoteArgs {
    /// The note's path inside the notes folder, as list_notes returns it.
    pub path: String,
    /// The exact text to replace, as the note holds it. It has to be in the
    /// note once: include enough of the text around it to be sure.
    pub old_text: String,
    /// The text to put in its place. Empty removes the passage.
    pub new_text: String,
}

/// Arguments to `today`.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct TodayArgs {
    /// Text to add to the end of today's file. Leave it out to get the file
    /// without changing it.
    pub text: Option<String>,
}

/// Arguments to `open_in_jotra`.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct OpenInJotraArgs {
    /// The file's path inside the notes folder, as list_notes returns it.
    pub path: String,
    /// The 1-based line to show.
    pub line: Option<u32>,
}

/// Arguments to `reveal`.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct RevealArgs {
    /// The file's path inside the notes folder, as list_notes or get_context
    /// returns it.
    pub path: String,
    /// The heading to show, as the file writes it, with or without its #
    /// marks. Not with line.
    pub heading: Option<String>,
    /// The 1-based line to show. Not with heading.
    pub line: Option<u32>,
}

/// The MCP server over one notes folder.
pub struct JotraServer {
    host: Arc<ToolHost>,
    dialect: Dialect,
    tool_router: ToolRouter<Self>,
    /// The client has closed the connection ([`WatchedTransport`]).
    closed: Arc<AtomicBool>,
}

#[tool_router]
impl JotraServer {
    /// A server answering from `host` under the current names.
    pub fn new(host: ToolHost) -> Self {
        Self::in_dialect(host, Dialect::Current)
    }

    /// A server answering from `host`, listing the names of `dialect`.
    pub fn in_dialect(host: ToolHost, dialect: Dialect) -> Self {
        Self {
            host: Arc::new(host),
            dialect,
            tool_router: route_open_tool_under_both_names(Self::tool_router()),
            closed: Arc::default(),
        }
    }

    /// The names this server lists.
    pub fn tool_names(&self) -> Vec<String> {
        self.listed_tools()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect()
    }

    /// The tools this server lists: every route but the open tool's name the
    /// dialect leaves unlisted, each saying what a write keeps on this host.
    fn listed_tools(&self) -> Vec<Tool> {
        let unlisted = self.dialect.unlisted_open_tool();
        let kept = self.host.versions_kept();
        self.tool_router
            .list_all()
            .into_iter()
            .filter(|tool| tool.name != unlisted)
            .map(|tool| described(tool, &kept))
            .collect()
    }

    /// What the server tells a client about itself, for this host.
    fn instructions(&self) -> String {
        INSTRUCTIONS
            .replace(OPEN_TOOL_SLOT, self.dialect.listed_open_tool())
            .replace(
                VERSIONS_SLOT,
                &versions_sentence(&self.host.versions_kept()),
            )
    }

    /// Runs `body` against the host on the blocking pool, as `peer`'s call.
    async fn on_host<T, F>(
        &self,
        peer: &Peer<RoleServer>,
        body: F,
    ) -> Result<CallToolResult, ErrorData>
    where
        T: serde::Serialize + Send + 'static,
        F: FnOnce(&ToolHost, &ClientId) -> Result<T, ToolError> + Send + 'static,
    {
        let host = Arc::clone(&self.host);
        let client = client_of(peer);
        let answered = tokio::task::spawn_blocking(move || body(&host, &client))
            .await
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        answer(answered)
    }

    /// [`Self::on_host`] for a call that changes a file, which can be held for
    /// the person longer than the client waits for it.
    async fn write_on_host<T, F>(
        &self,
        context: RequestContext<RoleServer>,
        body: F,
    ) -> Result<CallToolResult, ErrorData>
    where
        T: serde::Serialize + Send + 'static,
        F: FnOnce(&ToolHost, Caller<'_>) -> Result<T, ToolError> + Send + 'static,
    {
        let RequestContext { ct, peer, .. } = context;
        let closed = Arc::clone(&self.closed);
        self.on_host(&peer, move |host, client| {
            let cancelled = || ct.is_cancelled() || closed.load(Ordering::SeqCst);
            body(
                host,
                Caller {
                    client,
                    cancelled: &cancelled,
                },
            )
        })
        .await
    }

    #[tool(
        name = "list_notes",
        description = "List the notes in the folder, ordered by path, a page at a time.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_notes(
        &self,
        peer: Peer<RoleServer>,
        Parameters(args): Parameters<ListNotesArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.on_host(&peer, move |host, client| {
            host.list_notes(
                client,
                args.prefix.as_deref(),
                args.cursor.as_deref(),
                limit(args.limit),
            )
        })
        .await
    }

    #[tool(
        name = "search_notes",
        description = "Find notes whose text matches a query, best match first, a page at a time.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn search_notes(
        &self,
        peer: Peer<RoleServer>,
        Parameters(args): Parameters<SearchNotesArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.on_host(&peer, move |host, client| {
            host.search_notes(
                client,
                &args.query,
                args.cursor.as_deref(),
                limit(args.limit),
            )
        })
        .await
    }

    #[tool(
        name = "read_note",
        description = "Read one note, frontmatter included.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn read_note(
        &self,
        peer: Peer<RoleServer>,
        Parameters(args): Parameters<NotePathArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.on_host(&peer, move |host, client| {
            host.read_note(client, &args.path)
        })
        .await
    }

    #[tool(
        name = "note_links",
        description = "The links written in one note.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn note_links(
        &self,
        peer: Peer<RoleServer>,
        Parameters(args): Parameters<NotePathArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.on_host(&peer, move |host, client| {
            host.note_links(client, &args.path)
                .map(|links| serde_json::json!({ "links": links }))
        })
        .await
    }

    #[tool(
        name = "note_backlinks",
        description = "The links in other notes that point at one note.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn note_backlinks(
        &self,
        peer: Peer<RoleServer>,
        Parameters(args): Parameters<NotePathArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.on_host(&peer, move |host, client| {
            host.note_backlinks(client, &args.path)
                .map(|backlinks| serde_json::json!({ "backlinks": backlinks }))
        })
        .await
    }

    #[tool(
        name = "note_properties",
        description = "The frontmatter properties of one note.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn note_properties(
        &self,
        peer: Peer<RoleServer>,
        Parameters(args): Parameters<NotePathArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.on_host(&peer, move |host, client| {
            host.note_properties(client, &args.path)
                .map(|properties| serde_json::json!({ "properties": properties }))
        })
        .await
    }

    #[tool(
        name = "note_tags",
        description = "The tags written in one note.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn note_tags(
        &self,
        peer: Peer<RoleServer>,
        Parameters(args): Parameters<NotePathArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.on_host(&peer, move |host, client| {
            host.note_tags(client, &args.path)
                .map(|tags| serde_json::json!({ "tags": tags }))
        })
        .await
    }

    #[tool(
        name = "folder_tags",
        description = "Every tag in the folder, with the number of notes carrying each.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn folder_tags(&self, peer: Peer<RoleServer>) -> Result<CallToolResult, ErrorData> {
        self.on_host(&peer, move |host, client| {
            host.folder_tags(client)
                .map(|tags| serde_json::json!({ "tags": tags }))
        })
        .await
    }

    #[tool(
        name = "write_note",
        description = "Replace the text of a note that already exists. Read it first: a note \
            edited since you read it is left alone, with your text written beside it unless \
            Jotra asks before your writes, and a note you have not read is refused unless you \
            pass overwrite. {versions}",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn write_note(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(args): Parameters<WriteNoteArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.write_on_host(context, move |host, caller| {
            host.write_note(
                caller,
                &args.path,
                &args.content,
                args.expected_hash.as_deref(),
                args.overwrite,
            )
        })
        .await
    }

    #[tool(
        name = "create_note",
        description = "Make a new note in the folder. A name ending in .md, .markdown, .txt \
            or .text is created in that format, and any other name in the format set in \
            Jotra. A name the folder already holds is not written over.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn create_note(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(args): Parameters<CreateNoteArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.write_on_host(context, move |host, caller| {
            host.create_note(caller, &args.name, &args.content)
        })
        .await
    }

    #[tool(
        name = "rename_note",
        description = "Rename a note, inside the folder it is in. Links in other notes are \
            not updated: they keep pointing at the old name.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn rename_note(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(args): Parameters<RenameNoteArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.write_on_host(context, move |host, caller| {
            host.rename_note(caller, &args.path, &args.new_name)
        })
        .await
    }

    #[tool(
        name = "append_note",
        description = "Add text to the end of a note that already exists, on lines of its \
            own, without sending the note back. {versions} Answers with open_url, a jotra:// \
            link that shows the note in Jotra.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn append_note(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(args): Parameters<AppendNoteArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.write_on_host(context, move |host, caller| {
            host.append_note(caller, &args.path, &args.text)
        })
        .await
    }

    #[tool(
        name = "replace_in_note",
        description = "Replace one passage of a note: old_text, exactly as the note holds \
            it and found once, becomes new_text. Text the note does not hold, or holds more \
            than once, is refused and nothing is written. {versions} Answers with the line the \
            new text starts on and open_url.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn replace_in_note(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(args): Parameters<ReplaceInNoteArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.write_on_host(context, move |host, caller| {
            host.replace_in_note(caller, &args.path, &args.old_text, &args.new_text)
        })
        .await
    }

    #[tool(
        name = "today",
        description = "Today's file, the one Today's File opens in Jotra. It is made when the \
            day has none, and text you pass is added to its end. Answers with its path and \
            open_url.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn today(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(args): Parameters<TodayArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.write_on_host(context, move |host, caller| {
            host.today(caller, args.text.as_deref())
        })
        .await
    }

    #[tool(
        name = "open_in_jotra",
        description = "Show a file to the user in Jotra, at a line when you pass one. Starts \
            Jotra when it is not running and brings it forward. Changes no file. Answers \
            with open_url, the jotra:// link Jotra was handed, and starting when Jotra is \
            still opening and shows the file once it has.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn open_in_jotra(
        &self,
        peer: Peer<RoleServer>,
        Parameters(args): Parameters<OpenInJotraArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.on_host(&peer, move |host, client| {
            host.open_in_jotra(client, &args.path, args.line)
        })
        .await
    }

    #[tool(
        name = "reveal",
        description = "Show a file to the user in Jotra at a heading or a line. Starts Jotra \
            when it is not running and brings it forward. Changes no file. Answers with \
            open_url, the jotra:// link Jotra was handed, and starting when Jotra is still \
            opening and shows the file once it has.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn reveal(
        &self,
        peer: Peer<RoleServer>,
        Parameters(args): Parameters<RevealArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.on_host(&peer, move |host, client| {
            host.reveal(client, &args.path, args.heading.as_deref(), args.line)
        })
        .await
    }

    #[tool(
        name = "get_context",
        description = "The file the user has open in Jotra and the text they selected in \
            it, with the line and column each selection starts and ends at, and whether \
            the tab has unsaved text. Answers only for a program the user lets see the \
            open file. Without a file open, path is absent.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn get_context(&self, peer: Peer<RoleServer>) -> Result<CallToolResult, ErrorData> {
        self.on_host(&peer, move |host, client| host.get_context(client))
            .await
    }
}

/// `router` with the open tool's route also under its other name, so a call
/// under either name runs it.
fn route_open_tool_under_both_names(
    mut router: ToolRouter<JotraServer>,
) -> ToolRouter<JotraServer> {
    let Some(route) = router.map.get(OPEN_IN_APP_TOOL).cloned() else {
        return router;
    };
    for dialect in Dialect::ALL {
        let name = dialect.listed_open_tool();
        if !router.has_route(name) {
            let mut alias = route.clone();
            alias.attr.name = name.into();
            router.add_route(alias);
        }
    }
    router
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for JotraServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_server_info(Implementation::new(
            self.dialect.server_name(),
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(self.instructions())
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tool_router
            .get(name)
            .cloned()
            .map(|tool| described(tool, &self.host.versions_kept()))
    }

    /// Every tool route but the open tool's unlisted name, with the cache
    /// hints the SDK's generated listing sends.
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let supports_cache_hints = context
            .protocol_version()
            .is_some_and(|version| version >= ProtocolVersion::V_2026_07_28);
        Ok(ListToolsResult {
            result_type: Some(ResultType::COMPLETE),
            tools: self.listed_tools(),
            meta: None,
            next_cursor: None,
            ttl_ms: supports_cache_hints.then_some(0),
            cache_scope: supports_cache_hints.then_some(CacheScope::Public),
        })
    }

    /// The folder index first, then the files a page at a time, approved and
    /// logged as `list_notes` is.
    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let host = Arc::clone(&self.host);
        let client = client_of(&context.peer);
        let cursor = request.and_then(|request| request.cursor);
        let listed = tokio::task::spawn_blocking(move || {
            host.list_notes(&client, None, cursor.as_deref(), DEFAULT_LIMIT)
                .map(|page| (page, cursor.is_none()))
        })
        .await
        .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        let (page, first) = listed.map_err(mcp_error)?;
        let mut resources = Vec::with_capacity(page.notes.len() + 1);
        if first {
            resources.push(
                Resource::new(index_resource_uri(self.dialect), "Folder index")
                    .with_description(
                        "Every file in the folder with its title, tags, the files it links \
                         to and its size, read from Jotra's index.",
                    )
                    .with_mime_type("application/json"),
            );
        }
        for note in page.notes {
            resources.push(
                Resource::new(
                    file_resource_uri(self.dialect, &note.path),
                    note.path.clone(),
                )
                .with_title(note.name)
                .with_mime_type(mime_for(&note.path))
                .with_size(note.bytes),
            );
        }
        let mut result = ListResourcesResult::with_all_items(resources);
        result.next_cursor = page.next_cursor;
        Ok(result)
    }

    /// One template: a file by its path.
    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        Ok(ListResourceTemplatesResult::with_all_items(vec![
            ResourceTemplate::new(
                format!("{}{{+path}}", file_resource_prefix(self.dialect)),
                "File",
            )
            .with_description("A file in the folder, by its path, such as Ideas/Launch.md."),
        ]))
    }

    /// A file, read as `read_note` reads it, or the folder index, rendered
    /// from `jotra.db` now. Both go through the gate.
    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let uri = request.uri;
        let Some(target) = resource_target(&uri) else {
            return Err(mcp_error(ToolError::UnknownResource { uri }));
        };
        let host = Arc::clone(&self.host);
        let client = client_of(&context.peer);
        let read = tokio::task::spawn_blocking(move || match target {
            ResourceTarget::Index => host.folder_index(&client).and_then(|index| {
                let text =
                    serde_json::to_string(&index).map_err(|_| ToolError::IndexUnavailable)?;
                Ok((text, "application/json".to_string()))
            }),
            ResourceTarget::File(path) => host
                .read_note(&client, &path)
                .map(|note| (note.text, mime_for(&path).to_string())),
        })
        .await
        .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        let (text, mime) = read.map_err(mcp_error)?;
        Ok(
            ReadResourceResult::new(vec![ResourceContents::text(text, uri).with_mime_type(mime)])
                .into(),
        )
    }
}

/// The media type a file resource is read as: Markdown for a Markdown name,
/// plain text for every other text file.
fn mime_for(path: &str) -> &'static str {
    if jotra_core::notes::extensions::has_markdown_extension(std::path::Path::new(path)) {
        "text/markdown"
    } else {
        "text/plain"
    }
}

/// Serves `host` in `dialect` on this process's stdin and stdout until the
/// client closes it.
///
/// The client launched this process and owns its lifetime, so the future
/// finishes when the pipe does.
pub async fn serve_stdio(host: ToolHost, dialect: Dialect) -> Result<(), ServeError> {
    serve_on(host, dialect, rmcp::transport::io::stdio()).await
}

/// Serves `host` in `dialect` over a transport the caller owns, until that
/// transport closes.
///
/// [`serve_stdio`] is this over the process's own pipes. A test drives the same
/// server over a duplex pair, so the protocol is exercised without a process.
pub async fn serve_on<T, E, A>(
    host: ToolHost,
    dialect: Dialect,
    transport: T,
) -> Result<(), ServeError>
where
    T: IntoTransport<RoleServer, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let server = JotraServer::in_dialect(host, dialect);
    let transport = WatchedTransport {
        inner: transport.into_transport(),
        closed: Arc::clone(&server.closed),
    };
    let running = server
        .serve(transport)
        .await
        .map_err(|error| ServeError::Initialize(error.to_string()))?;
    running
        .waiting()
        .await
        .map_err(|error| ServeError::Serving(error.to_string()))?;
    Ok(())
}

/// `inner`, setting `closed` once the client has closed the connection.
///
/// The SDK goes on with the calls it has for some seconds after that, and
/// cancels them only as the process is about to end.
struct WatchedTransport<T> {
    inner: T,
    closed: Arc<AtomicBool>,
}

impl<T: Transport<RoleServer>> Transport<RoleServer> for WatchedTransport<T> {
    type Error = T::Error;

    fn name() -> Cow<'static, str> {
        T::name()
    }

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(item)
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
        let message = self.inner.receive().await;
        if message.is_none() {
            self.closed.store(true, Ordering::SeqCst);
        }
        message
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

/// Why the server stopped before the client closed it.
///
/// Both messages carry the SDK's own text, which names transports and status
/// codes and no note content (ADR-031 rule 5.2).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ServeError {
    /// The handshake did not complete.
    #[error("the client connection could not be opened: {0}")]
    Initialize(String),
    /// The connection failed while it was being served.
    #[error("the client connection ended: {0}")]
    Serving(String),
}

/// The `clientInfo` the peer sent at initialize, or an empty name when it sent
/// none. An empty name is refused by every gate, so a peer that never
/// initialised reads no note.
fn client_of(peer: &Peer<RoleServer>) -> ClientId {
    match peer.peer_info() {
        Some(info) => ClientId {
            name: info.client_info.name.clone(),
            version: Some(info.client_info.version.clone()),
        },
        None => ClientId::default(),
    }
}

/// The limit a client asked for, held to [`MAX_RESULTS`].
fn limit(asked: Option<usize>) -> usize {
    asked.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_RESULTS)
}

/// One tool's answer as MCP content, or its refusal as an MCP error.
///
/// Structured content, with the same JSON compact in a text block beside it:
/// no indentation and no second rendering for a model to read through.
fn answer<T: serde::Serialize>(result: Result<T, ToolError>) -> Result<CallToolResult, ErrorData> {
    let value = result.map_err(mcp_error)?;
    let value = serde_json::to_value(&value)
        .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
    Ok(CallToolResult::structured(value))
}

/// [`ToolError`] as the error code a client renders.
fn mcp_error(error: ToolError) -> ErrorData {
    let message = error.to_string();
    match error {
        ToolError::NotEnabled
        | ToolError::NotApproved { .. }
        | ToolError::NotAllowed { .. }
        | ToolError::ContextNotAllowed { .. }
        | ToolError::Unnamed => ErrorData::invalid_request(message, None),
        ToolError::OutsideNotesFolder { .. }
        | ToolError::SkippedName { .. }
        | ToolError::TooLarge { .. }
        | ToolError::TooMuchText { .. }
        | ToolError::HashNotUnderstood { .. }
        | ToolError::CursorNotUnderstood
        | ToolError::HashAndOverwrite { .. }
        | ToolError::NameEmpty
        | ToolError::NameTaken { .. } => ErrorData::invalid_params(message, None),
        ToolError::NotFound { .. } | ToolError::UnknownResource { .. } => {
            ErrorData::resource_not_found(message, None)
        }
        ToolError::PassageEmpty { .. }
        | ToolError::PassageAbsent { .. }
        | ToolError::PassageRepeated { .. }
        | ToolError::NotInAppFolder { .. }
        | ToolError::HeadingAbsent { .. }
        | ToolError::HeadingAndLine { .. } => ErrorData::invalid_params(message, None),
        ToolError::JotraUnreachable { .. }
        | ToolError::ContextUnanswered
        | ToolError::ReviewUnavailable { .. } => ErrorData::internal_error(message, None),
        // The person's answer to the call, as a conflict is the note's.
        ToolError::Discarded { .. } => ErrorData::invalid_request(message, None),
        // A conflict is the note's answer to the call, not a fault in it: the
        // client asked about a note it had read and the note has moved on.
        ToolError::Conflict { .. } => ErrorData::invalid_request(message, None),
        // The same for a note the client has not read: the call is well formed,
        // and the client has a read to make before it is answered.
        ToolError::HashRequired { .. } => ErrorData::invalid_request(message, None),
        ToolError::IndexUnavailable
        | ToolError::NotesFolderMissing
        | ToolError::VersionsUnavailable { .. }
        | ToolError::Unreadable { .. }
        | ToolError::Unwritable { .. }
        | ToolError::NotDownloaded { .. } => ErrorData::internal_error(message, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consent::{DenyAll, EnabledReads};
    use crate::tools::{FixedAppFolder, CONTEXT_TOOLS, READ_TOOLS, WRITE_TOOLS};

    fn host(root: &std::path::Path, enabled: bool) -> ToolHost {
        let db = root.join("jotra.db");
        if enabled {
            ToolHost::open(
                root,
                &db,
                root,
                Box::new(FixedAppFolder(root.to_path_buf())),
                Box::new(EnabledReads::new(true)),
            )
            .expect("host")
        } else {
            ToolHost::open(
                root,
                &db,
                root,
                Box::new(FixedAppFolder(root.to_path_buf())),
                Box::new(DenyAll),
            )
            .expect("host")
        }
    }

    #[test]
    fn the_registered_tools_are_the_ones_jotra_core_names_and_nothing_else() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let server = JotraServer::new(host(dir.path(), true));

        let mut names = server.tool_names();
        names.sort();
        let mut expected: Vec<String> = READ_TOOLS
            .iter()
            .chain(WRITE_TOOLS.iter())
            .chain(CONTEXT_TOOLS.iter())
            .map(|name| name.to_string())
            .collect();
        expected.sort();

        assert_eq!(
            names, expected,
            "the settings row is generated from jotra_core::tools, so it has to be this set"
        );
    }

    #[test]
    fn the_features_page_names_every_tool_and_counts_them_as_the_server_does() {
        let features = include_str!("../../../docs/FEATURES.md");
        let line = features
            .lines()
            .find(|line| line.starts_with("- **Connected programs**"))
            .expect("the Connected programs line");
        for name in READ_TOOLS
            .iter()
            .chain(WRITE_TOOLS.iter())
            .chain(CONTEXT_TOOLS.iter())
        {
            assert!(line.contains(name), "FEATURES.md does not name {name}");
        }
        let words = [
            "Zero",
            "One",
            "Two",
            "Three",
            "Four",
            "Five",
            "Six",
            "Seven",
            "Eight",
            "Nine",
            "Ten",
            "Eleven",
            "Twelve",
            "Thirteen",
            "Fourteen",
            "Fifteen",
            "Sixteen",
            "Seventeen",
            "Eighteen",
            "Nineteen",
            "Twenty",
        ];
        let dir = tempfile::TempDir::new().expect("temp dir");
        let count = JotraServer::new(host(dir.path(), true)).tool_names().len();
        let reads = words[READ_TOOLS.len()].to_lowercase();
        let writes = words[WRITE_TOOLS.len()].to_lowercase();
        let sees = words[CONTEXT_TOOLS.len()].to_lowercase();
        assert!(line.contains(&format!("{} tools", words[count])), "{line}");
        assert!(line.contains(&format!("{reads} that read")), "{line}");
        assert!(line.contains(&format!("{writes} that write")), "{line}");
        assert!(
            line.contains(&format!("{sees} that sees the file open in Jotra")),
            "{line}"
        );
    }

    #[test]
    fn write_note_says_a_program_jotra_asks_about_gets_nothing_beside_the_note() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let server = JotraServer::new(host(dir.path(), true));
        let write_note = server
            .listed_tools()
            .into_iter()
            .find(|tool| tool.name == "write_note")
            .expect("write_note is listed");

        let description = write_note.description.as_deref().unwrap_or_default();
        assert!(
            description.contains("written beside it unless Jotra asks before your writes"),
            "{description}"
        );
        let schema = serde_json::to_string(&write_note.input_schema).expect("schema");
        assert!(
            schema.contains("unless Jotra asks before your writes, which writes nothing"),
            "{schema}"
        );
    }

    /// A server over `served` for an app whose notes folder is `app_folder`.
    fn server_serving(served: &std::path::Path, app_folder: &std::path::Path) -> JotraServer {
        let jotra = served.join(".jotra-test");
        std::fs::create_dir_all(&jotra).expect("the data folder");
        JotraServer::new(
            ToolHost::open(
                served,
                &jotra.join("jotra.db"),
                &jotra,
                Box::new(FixedAppFolder(app_folder.to_path_buf())),
                Box::new(DenyAll),
            )
            .expect("host"),
        )
    }

    const WRITE_TOOLS_SAYING_WHAT_A_WRITE_KEEPS: [&str; 3] =
        ["write_note", "append_note", "replace_in_note"];

    /// Asserts the instructions and each write tool's description, listed and
    /// fetched by name, carry `sentence` and leave no slot unfilled.
    fn assert_says_what_a_write_keeps(server: &JotraServer, sentence: &str) {
        let instructions = server.get_info().instructions.unwrap_or_default();
        assert!(instructions.contains(sentence), "{instructions}");
        assert!(!instructions.contains(VERSIONS_SLOT), "{instructions}");
        let listed = server.listed_tools();
        for name in WRITE_TOOLS_SAYING_WHAT_A_WRITE_KEEPS {
            let tool = listed
                .iter()
                .find(|tool| tool.name == name)
                .unwrap_or_else(|| panic!("{name} is listed"));
            let description = tool.description.as_deref().unwrap_or_default();
            assert!(description.contains(sentence), "{name}: {description}");
            let fetched = server.get_tool(name).expect("the tool by name");
            assert_eq!(fetched.description, tool.description, "{name}");
        }
        for tool in &listed {
            let description = tool.description.as_deref().unwrap_or_default();
            assert!(!description.contains(VERSIONS_SLOT), "{}", tool.name);
        }
    }

    /// The ceiling as the version store applies it, spelled from the constant.
    fn ceiling_from_the_store() -> String {
        let bytes = jotra_core::note_history::MAX_NOTE_BYTES;
        assert!(
            jotra_core::note_history::is_versionable(bytes)
                && !jotra_core::note_history::is_versionable(bytes + 1)
        );
        format!("{} MB ({bytes} bytes)", bytes / (1024 * 1024))
    }

    #[test]
    fn a_server_on_the_apps_folder_says_what_a_write_keeps_up_to_the_stores_ceiling() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let server = JotraServer::new(host(dir.path(), true));
        let ceiling = ceiling_from_the_store();

        assert_says_what_a_write_keeps(
            &server,
            &format!(
                "Jotra keeps the text a write replaces as a version, up to {ceiling}. Each write \
                 answers version_kept: true when Jotra kept the text it replaced; false for a new \
                 file, a write that leaves the file as it was, a replaced text over that size, or \
                 a version Jotra could not store."
            ),
        );
    }

    #[test]
    fn a_server_on_a_folder_apart_from_the_apps_says_a_write_replaces_the_text_for_good() {
        let served = tempfile::TempDir::new().expect("temp dir");
        let app = tempfile::TempDir::new().expect("temp dir");
        let server = server_serving(served.path(), app.path());

        assert_says_what_a_write_keeps(
            &server,
            "This server keeps no versions: a write replaces the text for good.",
        );
        let instructions = server.get_info().instructions.unwrap_or_default();
        assert!(!instructions.contains("Jotra keeps"), "{instructions}");
        assert!(!instructions.contains("version_kept"), "{instructions}");
        for tool in server.listed_tools() {
            let description = tool.description.as_deref().unwrap_or_default();
            assert!(!description.contains("Jotra keeps"), "{}", tool.name);
        }
    }

    #[test]
    fn a_server_on_a_folder_holding_the_apps_names_where_a_write_keeps_the_text() {
        let served = tempfile::TempDir::new().expect("temp dir");
        let app = served.path().join("Notes");
        std::fs::create_dir_all(&app).expect("the app's folder");
        let server = server_serving(served.path(), &app);

        let ceiling = ceiling_from_the_store();

        assert_says_what_a_write_keeps(
            &server,
            &format!(
                "Jotra keeps the text a write replaces as a version, up to {ceiling}, in the files \
                 under Notes/; a write to any other file replaces its text for good. Each write \
                 answers version_kept: true when Jotra kept the text it replaced; false for a new \
                 file, a write that leaves the file as it was, a replaced text over that size, a \
                 file outside Notes/, or a version Jotra could not store."
            ),
        );
    }

    #[test]
    fn no_tool_deletes_trashes_or_moves_a_note() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let server = JotraServer::new(host(dir.path(), true));

        for name in [
            "delete_note",
            "trash_note",
            "move_note",
            "remove_note",
            "note_delete",
        ] {
            assert!(!server.tool_names().contains(&name.to_string()), "{name}");
        }
    }

    #[test]
    fn the_server_declares_tools_and_names_itself_jotra() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let info = JotraServer::new(host(dir.path(), false)).get_info();

        assert!(info.capabilities.tools.is_some());
        assert_eq!(info.server_info.name, "jotra");
    }

    #[test]
    fn a_limit_a_client_asked_for_is_held_to_the_ceiling() {
        assert_eq!(limit(None), DEFAULT_LIMIT);
        assert_eq!(limit(Some(0)), 1);
        assert_eq!(limit(Some(10)), 10);
        assert_eq!(limit(Some(MAX_RESULTS * 4)), MAX_RESULTS);
    }

    #[test]
    fn a_refusal_carries_the_tool_errors_own_words() {
        let refused = mcp_error(ToolError::NotApproved {
            client: "Some Client".to_string(),
            tool: "read_note".to_string(),
        });
        assert!(refused.message.contains("Some Client"));

        let off = mcp_error(ToolError::NotEnabled);
        assert_eq!(
            off.message,
            "Connected programs is off in Jotra. Turn it on in Settings, Apps."
        );
        assert_eq!(
            off.code, refused.code,
            "every refusal is the same kind of answer"
        );

        let outside = mcp_error(ToolError::OutsideNotesFolder {
            path: "/etc/passwd".to_string(),
        });
        assert!(outside.message.contains("/etc/passwd"));
    }
}
