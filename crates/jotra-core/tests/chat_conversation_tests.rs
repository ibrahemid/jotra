//! The conversation document: what a chat file holds and how a turn changes it.

use std::path::{Path, PathBuf};

use jotra_core::ai::providers::body_rules;
use jotra_core::chat::{
    build_request_body, system_prompt, AssistantReply, AttachedNote, AttachmentRef, Conversation,
    DropReason, DroppedProposal, Proposal, ProposalStatus, Provider, RequestIdentity, Role,
    StoredProposal, StoredTurn, CONVERSATION_SCHEMA_VERSION, TITLE_MAX_CHARS,
};

/// A conversation with nothing in it.
fn fresh() -> Conversation {
    Conversation::new(
        "8f14e45f-ea8f-4b60-9a4c-3b1b1b1b1b1b".to_string(),
        "2026-09-15T10:00:00Z".to_string(),
        "anthropic".to_string(),
        "claude-sonnet-5".to_string(),
    )
}

/// One attachment reference, which never carries the note's text.
fn attachment(path: &str) -> AttachmentRef {
    AttachmentRef {
        path: path.to_string(),
        bytes: 1234,
        hash: "abc".to_string(),
    }
}

/// The notes folder called `name`, in full as this system writes a path.
fn folder(name: &str) -> PathBuf {
    let root = if cfg!(windows) { "C:\\" } else { "/" };
    Path::new(root).join("someone").join(name)
}

/// The whole path of the file at `place` in `folder`.
fn whole(folder: &Path, place: &str) -> String {
    let file = place
        .split('/')
        .fold(folder.to_path_buf(), |at, segment| at.join(segment));
    file.to_str().expect("UTF-8").to_string()
}

#[test]
fn a_new_conversation_is_pinned_to_the_schema_version() {
    let conversation = fresh();
    assert_eq!(conversation.version, CONVERSATION_SCHEMA_VERSION);
    assert_eq!(conversation.title, "New chat");
    assert_eq!(conversation.created_at, conversation.updated_at);
    assert!(conversation.turns.is_empty());
}

#[test]
fn a_title_is_the_first_line_that_holds_something() {
    assert_eq!(
        Conversation::title_from("Fold the intros"),
        "Fold the intros"
    );
    assert_eq!(
        Conversation::title_from("\n\n  Second line wins  \nthird\n"),
        "Second line wins"
    );
}

#[test]
fn a_title_with_nothing_in_it_stays_the_default() {
    assert_eq!(Conversation::title_from(""), "New chat");
    assert_eq!(Conversation::title_from("   \n\t\n"), "New chat");
}

#[test]
fn a_long_title_is_cut_on_a_character_boundary() {
    let text = format!("{}é{}", "a".repeat(TITLE_MAX_CHARS - 1), "b".repeat(20));
    let title = Conversation::title_from(&text);
    assert_eq!(title.chars().count(), TITLE_MAX_CHARS);
    assert!(title.ends_with('é'));
}

#[test]
fn the_first_user_turn_names_the_conversation_and_a_rename_survives() {
    let mut conversation = fresh();
    conversation.push_user(
        "Fold the intros\nand say why".to_string(),
        vec![attachment("Ideas/Launch.md")],
        None,
        "2026-09-15T10:01:00Z".to_string(),
    );
    assert_eq!(conversation.title, "Fold the intros");
    assert_eq!(conversation.updated_at, "2026-09-15T10:01:00Z");
    assert_eq!(conversation.turns.len(), 1);
    assert_eq!(conversation.turns[0].role, Role::User);
    assert_eq!(conversation.turns[0].attachments.len(), 1);

    conversation.title = "Launch note".to_string();
    conversation.push_user(
        "Something else".to_string(),
        Vec::new(),
        None,
        "2026-09-15T10:02:00Z".to_string(),
    );
    assert_eq!(conversation.title, "Launch note");
}

#[test]
fn an_assistant_turn_carries_its_proposals_and_no_attachments() {
    let mut conversation = fresh();
    conversation.push_assistant(
        "Here is what I would change.".to_string(),
        AssistantReply {
            proposals: vec![StoredProposal {
                path: "Ideas/Launch.md".to_string(),
                summary: "Fold the intros".to_string(),
                before_hash: "abc".to_string(),
                new_content: "new text\n".to_string(),
                status: ProposalStatus::Pending,
                applied_hash: None,
                undone: false,
            }],
            ..AssistantReply::default()
        },
        None,
        "2026-09-15T10:03:00Z".to_string(),
    );
    assert_eq!(conversation.turns[0].role, Role::Assistant);
    assert!(conversation.turns[0].attachments.is_empty());
    assert_eq!(conversation.turns[0].proposals.len(), 1);
    assert_eq!(conversation.updated_at, "2026-09-15T10:03:00Z");
}

#[test]
fn truncating_drops_the_turns_from_that_point_on() {
    let mut conversation = fresh();
    for n in 0..4 {
        conversation.push_user(format!("turn {n}"), Vec::new(), None, "t".to_string());
    }
    conversation.truncate(2, "2026-09-15T10:04:00Z".to_string());
    assert_eq!(conversation.turns.len(), 2);
    assert_eq!(conversation.turns[1].content, "turn 1");
    assert_eq!(conversation.updated_at, "2026-09-15T10:04:00Z");
    conversation.truncate(9, "2026-09-15T10:05:00Z".to_string());
    assert_eq!(conversation.turns.len(), 2);
}

#[test]
fn the_request_carries_roles_and_text_and_nothing_else() {
    let mut conversation = fresh();
    conversation.push_user(
        "question".to_string(),
        vec![attachment("A.md")],
        None,
        "t".to_string(),
    );
    conversation.push_assistant(
        "answer".to_string(),
        AssistantReply {
            proposals: vec![StoredProposal {
                path: "A.md".to_string(),
                summary: String::new(),
                before_hash: "abc".to_string(),
                new_content: "new\n".to_string(),
                status: ProposalStatus::Pending,
                applied_hash: None,
                undone: false,
            }],
            ..AssistantReply::default()
        },
        None,
        "t".to_string(),
    );
    let turns = conversation.request_turns(&folder("Jotra"));
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].role, Role::User);
    assert_eq!(turns[0].content, "question");
    assert_eq!(turns[1].role, Role::Assistant);
    assert_eq!(
        turns[1].content, "answer\n\n[Proposed a change to \"A.md\"; not decided.]",
        "the stored reply has its proposal removed, so the request names it in a line"
    );
    assert!(
        !turns[1].content.contains("new\n"),
        "no proposed text goes back"
    );
}

/// One assistant turn offering a change to `path`, decided as `status`.
fn offered(path: &str, summary: &str, status: ProposalStatus) -> Conversation {
    let mut conversation = fresh();
    conversation.push_user("q".to_string(), Vec::new(), None, "t".to_string());
    conversation.push_assistant(
        "a".to_string(),
        AssistantReply {
            proposals: vec![StoredProposal {
                path: path.to_string(),
                summary: summary.to_string(),
                before_hash: "abc".to_string(),
                new_content: "new\n".to_string(),
                status,
                applied_hash: None,
                undone: false,
            }],
            ..AssistantReply::default()
        },
        None,
        "t".to_string(),
    );
    conversation
}

#[test]
fn an_earlier_proposal_reaches_the_request_as_its_summary_and_outcome() {
    let turns = offered(
        "Ideas/Launch.md",
        "Fold the intros",
        ProposalStatus::Applied,
    )
    .request_turns(&folder("Jotra"));
    assert_eq!(
        turns[1].content,
        "a\n\n[Proposed a change to \"Ideas/Launch.md\": Fold the intros; applied.]"
    );
    let refused = offered("A.md", "", ProposalStatus::Refused).request_turns(&folder("Jotra"));
    assert_eq!(
        refused[1].content,
        "a\n\n[Proposed a change to \"A.md\"; not applied.]"
    );
}

#[cfg(unix)]
#[test]
fn an_earlier_proposal_for_a_file_outside_the_folder_names_only_its_folder_and_file() {
    let turns = offered(
        "/Users/someone/work/repo/README.md",
        "tidy",
        ProposalStatus::Discarded,
    )
    .request_turns(&folder("Jotra"));
    assert_eq!(
        turns[1].content,
        "a\n\n[Proposed a change to \"repo/README.md\": tidy; discarded.]"
    );
    assert!(!turns[1].content.contains("/Users/someone"));
}

#[test]
fn an_earlier_proposal_writes_the_ampersand_in_a_name_as_a_reference() {
    let turns = offered("R&D.md", "Fold the intros", ProposalStatus::Applied)
        .request_turns(&folder("Jotra"));
    assert_eq!(
        turns[1].content,
        "a\n\n[Proposed a change to \"R&amp;D.md\": Fold the intros; applied.]"
    );
}

#[test]
fn an_earlier_proposal_stays_on_one_line_when_its_name_holds_a_line_break() {
    for (name, written) in [
        ("two\nlines.md", "two&#10;lines.md"),
        ("carriage\rreturn.md", "carriage&#13;return.md"),
    ] {
        let turns = offered(name, "tidy", ProposalStatus::Applied).request_turns(&folder("Jotra"));
        assert_eq!(
            turns[1].content,
            format!("a\n\n[Proposed a change to \"{written}\": tidy; applied.]")
        );
    }
}

/// What the attached list of a request names its one note, quotes included,
/// and the earlier reply that request carries.
fn listed_name_and_earlier_reply(name: &str) -> (String, String) {
    let context = [AttachedNote {
        path: name.to_string(),
        prompt_path: name.to_string(),
        text: "Old.\n".to_string(),
        before_hash: "abc".to_string(),
    }];
    let body = build_request_body(
        Provider::OpenAiCompatible,
        body_rules("localhost"),
        "m",
        &system_prompt(&context),
        &offered(name, "tidy", ProposalStatus::Applied).request_turns(&folder("Jotra")),
        &context,
    );
    let message_holding = |marker: &str| {
        body["messages"]
            .as_array()
            .expect("the request holds messages")
            .iter()
            .filter_map(|message| message["content"].as_str())
            .find(|content| content.contains(marker))
            .expect("the request holds that message")
            .to_string()
    };
    let list = message_holding("<attached-notes");
    let frame = list.lines().nth(1).expect("the note's frame line");
    let listed = frame
        .split_once("path=")
        .and_then(|(_, value)| value.strip_suffix('>'))
        .expect("the frame names the note")
        .to_string();
    (listed, message_holding("[Proposed a change to"))
}

#[test]
fn an_earlier_proposal_spells_its_file_as_the_attached_list_does() {
    for name in [
        "Ideas/Launch.md",
        "R&D.md",
        "R&amp;D.md",
        "Don't.md",
        "Say \"hi\".md",
        "a'b\"c.md",
        "two\nlines.md",
    ] {
        let (listed, earlier) = listed_name_and_earlier_reply(name);
        assert_eq!(
            earlier,
            format!("a\n\n[Proposed a change to {listed}: tidy; applied.]")
        );
    }
}

#[test]
fn a_decided_proposal_drops_its_text_and_keeps_its_digest_and_summary() {
    for status in [ProposalStatus::Applied, ProposalStatus::Discarded] {
        let mut conversation = offered("A.md", "tidy", ProposalStatus::Pending);
        assert!(conversation.set_proposal_status(1, "A.md", status, "later".to_string()));
        let kept = &conversation.turns[1].proposals[0];
        assert_eq!(kept.new_content, "", "{status:?} keeps no proposed text");
        assert_eq!(kept.before_hash, "abc");
        assert_eq!(kept.summary, "tidy");
        let json = serde_json::to_string(&conversation).expect("serialises");
        assert!(!json.contains("new\\n"), "{json}");
    }
}

#[test]
fn a_refused_proposal_keeps_its_text_because_apply_is_still_offered() {
    let mut conversation = offered("A.md", "tidy", ProposalStatus::Pending);
    assert!(conversation.set_proposal_status(
        1,
        "A.md",
        ProposalStatus::Refused,
        "later".to_string()
    ));
    assert_eq!(conversation.turns[1].proposals[0].new_content, "new\n");
}

#[test]
fn a_proposal_status_is_set_by_turn_and_path() {
    let mut conversation = fresh();
    conversation.push_user("q".to_string(), Vec::new(), None, "t".to_string());
    conversation.push_assistant(
        "a".to_string(),
        AssistantReply {
            proposals: vec![StoredProposal {
                path: "A.md".to_string(),
                summary: String::new(),
                before_hash: "abc".to_string(),
                new_content: "new\n".to_string(),
                status: ProposalStatus::Pending,
                applied_hash: None,
                undone: false,
            }],
            ..AssistantReply::default()
        },
        None,
        "t".to_string(),
    );
    assert!(conversation.set_proposal_status(
        1,
        "A.md",
        ProposalStatus::Applied,
        "2026-09-15T11:00:00Z".to_string()
    ));
    assert_eq!(
        conversation.turns[1].proposals[0].status,
        ProposalStatus::Applied
    );
    assert_eq!(conversation.updated_at, "2026-09-15T11:00:00Z");
    assert!(!conversation.set_proposal_status(
        9,
        "A.md",
        ProposalStatus::Discarded,
        "later".to_string()
    ));
    assert!(!conversation.set_proposal_status(
        1,
        "B.md",
        ProposalStatus::Discarded,
        "later".to_string()
    ));
    assert!(!conversation.set_proposal_status(
        0,
        "A.md",
        ProposalStatus::Discarded,
        "later".to_string()
    ));
    assert_eq!(conversation.updated_at, "2026-09-15T11:00:00Z");
}

#[test]
fn a_parsed_proposal_is_stored_as_pending_without_its_hunks() {
    let proposal = Proposal {
        path: "A.md".to_string(),
        before_hash: "abc".to_string(),
        new_content: "new\n".to_string(),
        summary: "tidy".to_string(),
        hunks: jotra_core::diff::line_diff("old\n", "new\n").expect("under the limit"),
    };
    assert!(!proposal.hunks.is_empty());
    let stored = StoredProposal::from(&proposal);
    assert_eq!(stored.path, "A.md");
    assert_eq!(stored.summary, "tidy");
    assert_eq!(stored.before_hash, "abc");
    assert_eq!(stored.new_content, "new\n");
    assert_eq!(stored.status, ProposalStatus::Pending);
    let json = serde_json::to_string(&stored).expect("a stored proposal serialises");
    assert!(!json.contains("hunks"), "{json}");
}

/// The document shape the decision record writes out.
const RECORDED: &str = r#"{
  "version": 1,
  "id": "8f14e45f-ea8f-4b60-9a4c-3b1b1b1b1b1b",
  "title": "Fold the intros",
  "created_at": "2026-09-15T10:00:00Z",
  "updated_at": "2026-09-15T10:03:00Z",
  "provider": "anthropic",
  "model": "claude-sonnet-5",
  "turns": [
    { "role": "user", "content": "Fold the intros",
      "attachments": [{ "path": "Ideas/Launch.md", "bytes": 1234, "hash": "abc" }] },
    { "role": "assistant", "content": "Here is what I would change.",
      "proposals": [{ "path": "Ideas/Launch.md", "summary": "Fold the intros",
                      "before_hash": "abc", "new_content": "new text\n",
                      "status": "applied" }] }
  ]
}"#;

#[test]
fn the_recorded_document_round_trips() {
    let conversation: Conversation = serde_json::from_str(RECORDED).expect("the record parses");
    assert_eq!(conversation.version, 1);
    assert_eq!(conversation.title, "Fold the intros");
    assert_eq!(conversation.turns.len(), 2);
    assert_eq!(conversation.turns[0].attachments[0].bytes, 1234);
    assert!(conversation.turns[0].proposals.is_empty());
    assert!(conversation.turns[1].attachments.is_empty());
    assert_eq!(
        conversation.turns[1].proposals[0].status,
        ProposalStatus::Applied
    );

    let json = serde_json::to_string(&conversation).expect("it serialises");
    let back: Conversation = serde_json::from_str(&json).expect("it parses again");
    assert_eq!(back, conversation);
    assert!(json.contains("\"status\":\"applied\""), "{json}");
}

#[test]
fn a_turn_holds_no_note_text() {
    let turn = StoredTurn {
        role: Role::User,
        content: "q".to_string(),
        folder: None,
        attachments: vec![attachment("A.md")],
        proposals: Vec::new(),
        identity: None,
        dropped: Vec::new(),
        truncated: false,
    };
    let value: serde_json::Value = serde_json::to_value(&turn).expect("a turn serialises");
    let mut keys: Vec<&str> = value["attachments"][0]
        .as_object()
        .expect("an attachment is an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, vec!["bytes", "hash", "path"]);
}

#[test]
fn a_turn_written_before_the_identity_field_still_opens() {
    // Every conversation on disk was written without it, and a file that
    // stops opening is a conversation the person has lost.
    let old = r#"{
      "version": 1,
      "id": "0b7d6b7a-1111-4b6a-9d5e-000000000001",
      "title": "A chat",
      "created_at": "2026-09-15T10:00:00Z",
      "updated_at": "2026-09-15T10:01:00Z",
      "provider": "ollama",
      "model": "qwen3:4b",
      "turns": [
        { "role": "user", "content": "q" },
        { "role": "assistant", "content": "a" }
      ]
    }"#;
    let conversation: Conversation = serde_json::from_str(old).expect("an older file opens");
    assert_eq!(conversation.turns.len(), 2);
    assert!(conversation.turns[1].identity.is_none());

    // And a turn that carries one round-trips.
    let mut fresh = conversation.clone();
    fresh.push_assistant(
        "a".to_string(),
        AssistantReply::default(),
        Some(RequestIdentity {
            provider: "deepseek".to_string(),
            model: "deepseek-chat".to_string(),
            host: "api.deepseek.com".to_string(),
        }),
        "2026-09-15T10:02:00Z".to_string(),
    );
    let written = serde_json::to_string(&fresh).expect("write");
    let back: Conversation = serde_json::from_str(&written).expect("read");
    assert_eq!(
        back.turns[2].identity.as_ref().unwrap().model,
        "deepseek-chat"
    );
}

#[test]
fn a_turn_written_before_drops_were_recorded_still_loads() {
    let older = r#"{
        "version": 1,
        "id": "c1",
        "title": "Old",
        "created_at": "2026-09-01T00:00:00Z",
        "updated_at": "2026-09-01T00:00:00Z",
        "provider": "ollama",
        "model": "llama3",
        "turns": [{ "role": "assistant", "content": "an answer" }]
    }"#;

    let conversation: Conversation =
        serde_json::from_str(older).expect("a file written before this reads");
    assert_eq!(conversation.turns[0].dropped, Vec::new());
    assert!(!conversation.turns[0].truncated);
}

#[test]
fn an_assistant_turn_records_what_it_dropped_and_that_it_was_cut_off() {
    let mut conversation = fresh();
    conversation.push_assistant(
        "half an answer".to_string(),
        AssistantReply {
            dropped: vec![DroppedProposal {
                named: "Launch.md".to_string(),
                reason: DropReason::UnterminatedBlock,
            }],
            truncated: true,
            ..AssistantReply::default()
        },
        None,
        "2026-09-17T10:00:00Z".to_string(),
    );

    let turn = &conversation.turns[0];
    assert_eq!(turn.dropped[0].reason, DropReason::UnterminatedBlock);
    assert!(turn.truncated);
    let value = serde_json::to_value(turn).expect("a turn serialises");
    assert_eq!(value["dropped"][0]["reason"], "unterminated_block");
    assert_eq!(value["truncated"], true);
}

#[test]
fn an_applied_proposal_keeps_what_the_note_was_left_holding() {
    let mut conversation = offered("Plan.md", "s", ProposalStatus::Pending);
    assert!(conversation.record_applied(1, "Plan.md", "after".to_string(), "t2".to_string()));
    let stored = &conversation.turns[1].proposals[0];
    assert_eq!(stored.status, ProposalStatus::Applied);
    assert_eq!(stored.applied_hash.as_deref(), Some("after"));
    assert!(stored.new_content.is_empty());
    assert!(!stored.undone);
    assert!(!conversation.record_applied(1, "Other.md", "after".to_string(), "t3".to_string()));
}

#[test]
fn an_undone_proposal_stays_applied_for_an_earlier_build() {
    let mut conversation = offered("Plan.md", "s", ProposalStatus::Pending);
    conversation.record_applied(1, "Plan.md", "after".to_string(), "t2".to_string());
    assert!(conversation.record_undone(1, "Plan.md", "t3".to_string()));
    assert!(!conversation.record_undone(4, "Plan.md", "t3".to_string()));

    let value = serde_json::to_value(&conversation.turns[1].proposals[0]).expect("serialises");
    assert_eq!(value["status"], "applied");
    assert_eq!(value["undone"], true);
    assert_eq!(value["applied_hash"], "after");
    assert_eq!(conversation.updated_at, "t3");
}

#[test]
fn a_proposal_written_before_undo_was_kept_reads_without_it() {
    let json = r#"{"path":"Plan.md","summary":"s","before_hash":"abc","new_content":"","status":"applied"}"#;
    let stored: StoredProposal = serde_json::from_str(json).expect("an earlier file still reads");
    assert_eq!(stored.applied_hash, None);
    assert!(!stored.undone);
    let value = serde_json::to_value(&stored).expect("serialises");
    assert!(value.get("applied_hash").is_none());
    assert!(value.get("undone").is_none());
}

#[test]
fn opening_an_earlier_file_drops_the_text_of_decided_proposals() {
    for (status, dropped) in [
        (ProposalStatus::Applied, true),
        (ProposalStatus::Discarded, true),
        (ProposalStatus::Pending, false),
        (ProposalStatus::Refused, false),
    ] {
        let mut conversation = offered("Plan.md", "s", status);
        assert_eq!(conversation.drop_decided_text(), dropped);
        assert_eq!(
            conversation.turns[1].proposals[0].new_content.is_empty(),
            dropped
        );
        assert!(!conversation.drop_decided_text());
    }
}

/// A message with the files `names` attached, sent while Jotra used `from`, and
/// a reply that offers a change to each of them.
fn asked_from(from: &Path, names: &[&str]) -> Conversation {
    let mut conversation = fresh();
    let attachments = names.iter().map(|name| attachment(name)).collect();
    conversation.push_user("q".to_string(), attachments, Some(from), "t".to_string());
    let proposals = names
        .iter()
        .map(|name| StoredProposal {
            path: name.to_string(),
            summary: "tidy".to_string(),
            before_hash: "abc".to_string(),
            new_content: "new\n".to_string(),
            status: ProposalStatus::Pending,
            applied_hash: None,
            undone: false,
        })
        .collect();
    let reply = AssistantReply {
        proposals,
        ..AssistantReply::default()
    };
    conversation.push_assistant("a".to_string(), reply, None, "t".to_string());
    conversation
}

/// The names of the two turns of an [`asked_from`] chat, which have to agree.
fn names_of(conversation: &Conversation) -> Vec<&str> {
    let attached: Vec<&str> = conversation.turns[0]
        .attachments
        .iter()
        .map(|note| note.path.as_str())
        .collect();
    let offered: Vec<&str> = conversation.turns[1]
        .proposals
        .iter()
        .map(|item| item.path.as_str())
        .collect();
    assert_eq!(attached, offered);
    attached
}

/// The same names as the pane reads them while Jotra uses `in_use`.
fn names_seen_from(conversation: &Conversation, in_use: &Path) -> Vec<String> {
    let mut seen = conversation.clone();
    for turn in &mut seen.turns {
        *turn = turn.clone().seen_from(in_use);
    }
    names_of(&seen).into_iter().map(str::to_string).collect()
}

#[test]
fn a_turn_names_its_files_in_the_folder_it_was_sent_from() {
    let (mine, other) = (folder("Jotra"), folder("Vault"));
    let conversation = asked_from(&mine, &["Ideas/Todo.md"]);
    let file = whole(&mine, "Ideas/Todo.md");
    for turn in &conversation.turns {
        assert_eq!(turn.folder.as_deref(), mine.to_str());
    }
    assert_eq!(names_seen_from(&conversation, &mine), ["Ideas/Todo.md"]);
    assert_eq!(names_seen_from(&conversation, &other), [file.as_str()]);
    for name in ["Ideas/Todo.md", file.as_str()] {
        assert_eq!(
            conversation.proposal_file(1, name, &other),
            Path::new(&file)
        );
    }
}

#[test]
fn a_turn_that_names_nothing_by_its_place_records_no_folder() {
    let outside = whole(&folder("repo"), "README.md");
    for names in [&[][..], &[outside.as_str()][..]] {
        let conversation = asked_from(&folder("Jotra"), names);
        assert!(conversation.turns.iter().all(|turn| turn.folder.is_none()));
        let json = serde_json::to_string(&conversation).expect("serialises");
        assert!(!json.contains("folder"), "{json}");
    }
}

#[test]
fn a_file_outside_the_folder_keeps_its_whole_path_in_every_folder() {
    let outside = whole(&folder("repo"), "README.md");
    let conversation = asked_from(&folder("Jotra"), &["Todo.md", &outside]);
    for in_use in [folder("Jotra"), folder("repo")] {
        assert_eq!(names_seen_from(&conversation, &in_use)[1], outside);
        assert_eq!(
            conversation.proposal_file(1, &outside, &in_use),
            Path::new(&outside)
        );
    }
}

#[test]
fn a_turn_with_no_folder_is_about_the_one_in_use_until_it_is_stamped() {
    let (mine, other) = (folder("Jotra"), folder("Vault"));
    let mut conversation: Conversation = serde_json::from_str(RECORDED).expect("an earlier file");
    assert_eq!(
        conversation.proposal_file(1, "Ideas/Launch.md", &other),
        Path::new(&whole(&other, "Ideas/Launch.md"))
    );
    let updated_at = conversation.updated_at.clone();

    assert!(conversation.stamp_folder(&mine));
    assert!(!conversation.stamp_folder(&other), "once is enough");

    assert_eq!(
        names_seen_from(&conversation, &other),
        [whole(&mine, "Ideas/Launch.md")]
    );
    assert_eq!(conversation.updated_at, updated_at, "nobody wrote in it");
    let json = serde_json::to_string(&conversation).expect("it serialises");
    let back: Conversation = serde_json::from_str(&json).expect("it parses again");
    assert_eq!(back, conversation);
}

#[test]
fn a_chat_that_names_no_file_by_its_place_is_not_stamped() {
    let mut conversation = asked_from(&folder("Jotra"), &[]);
    assert!(!conversation.stamp_folder(&folder("Jotra")));
}

#[test]
fn a_card_of_a_reply_that_was_not_saved_is_about_the_folder_of_its_question() {
    let (mine, other) = (folder("Jotra"), folder("Vault"));
    let mut conversation = asked_from(&mine, &["Todo.md"]);
    conversation.truncate(1, "t".to_string());
    assert_eq!(
        conversation.proposal_file(1, "Todo.md", &other),
        Path::new(&whole(&mine, "Todo.md"))
    );
    conversation.truncate(0, "t".to_string());
    assert_eq!(
        conversation.proposal_file(1, "Todo.md", &other),
        Path::new(&whole(&other, "Todo.md"))
    );
}

#[test]
fn a_request_names_a_file_of_another_folder_with_that_folder() {
    let conversation = asked_from(&folder("Jotra"), &["Ideas/Todo.md"]);
    let line = |in_use: &Path| conversation.request_turns(in_use)[1].content.clone();
    assert_eq!(
        line(&folder("Jotra")),
        "a\n\n[Proposed a change to \"Ideas/Todo.md\": tidy; not decided.]"
    );
    let from_another = line(&folder("Vault"));
    assert_eq!(
        from_another,
        "a\n\n[Proposed a change to \"Jotra/Ideas/Todo.md\": tidy; not decided.]"
    );
    assert!(!from_another.contains("someone"), "{from_another}");
}

#[test]
fn a_decision_is_recorded_under_the_stored_name_or_the_whole_path() {
    let mine = folder("Jotra");
    let other = whole(&folder("Vault"), "Todo.md");
    for name in ["Todo.md", whole(&mine, "Todo.md").as_str()] {
        let mut conversation = asked_from(&mine, &["Ideas/Todo.md", "Todo.md"]);
        assert!(!conversation.record_undone(1, &other, "t2".to_string()));
        assert!(conversation.record_applied(1, name, "after".to_string(), "t2".to_string()));
        assert!(conversation.record_undone(1, name, "t3".to_string()));
        let [first, second] = &conversation.turns[1].proposals[..] else {
            panic!("two offers");
        };
        assert_eq!(first.status, ProposalStatus::Pending);
        assert_eq!(second.status, ProposalStatus::Applied);
        assert!(second.undone);
    }
}

/// Where a path is once `from` is at `to`, with the files in `stayed` left
/// where they were.
fn moved<'a>(
    from: &'a Path,
    to: &'a Path,
    stayed: &'a [String],
) -> impl Fn(&Path) -> Option<PathBuf> + 'a {
    move |path| {
        let inside = path.strip_prefix(from).ok()?;
        let has_stayed = stayed.iter().any(|left| Path::new(left) == path);
        (!has_stayed).then(|| match inside.as_os_str().is_empty() {
            true => to.to_path_buf(),
            false => to.join(inside),
        })
    }
}

#[test]
fn a_chat_follows_the_folder_it_was_held_in() {
    let (from, to) = (folder("Jotra"), folder("Moved"));
    let mut conversation = asked_from(&from, &["Ideas/Todo.md"]);
    assert!(conversation.follow_move(&from, moved(&from, &to, &[])));
    assert_eq!(names_of(&conversation), ["Ideas/Todo.md"]);
    for turn in &conversation.turns {
        assert_eq!(turn.folder.as_deref(), to.to_str());
    }
    assert!(!conversation.follow_move(&to, moved(&from, &folder("Third"), &[])));
}

#[test]
fn a_file_a_move_left_behind_is_named_in_full() {
    let (from, to) = (folder("Jotra"), folder("Moved"));
    let left = whole(&from, "Todo.md");
    let mut stamped = asked_from(&from, &["Todo.md", "Plan.md"]);
    let mut earlier = stamped.clone();
    for turn in &mut earlier.turns {
        turn.folder = None;
    }
    for conversation in [&mut stamped, &mut earlier] {
        assert!(conversation.follow_move(&from, moved(&from, &to, std::slice::from_ref(&left))));
        assert_eq!(names_of(conversation), [left.as_str(), "Plan.md"]);
        assert_eq!(
            conversation.proposal_file(1, "Plan.md", &to),
            Path::new(&whole(&to, "Plan.md"))
        );
    }
}

#[test]
fn a_move_takes_along_a_folder_and_a_whole_path_inside_it() {
    let (from, to) = (folder("Jotra"), folder("Moved"));
    let outside = whole(&from, "Shared.md");
    let mut conversation = asked_from(&from.join("Work"), &["Todo.md", &outside]);
    assert!(conversation.follow_move(&from, moved(&from, &to, &[])));
    assert_eq!(
        conversation.turns[0].folder.as_deref(),
        to.join("Work").to_str()
    );
    assert_eq!(
        names_of(&conversation),
        ["Todo.md", whole(&to, "Shared.md").as_str()]
    );
}

#[test]
fn a_chat_about_another_folder_stays_when_one_moves() {
    let mut conversation = asked_from(&folder("Vault"), &["Todo.md"]);
    let before = conversation.clone();
    let (from, to) = (folder("Jotra"), folder("Moved"));
    assert!(!conversation.follow_move(&from, moved(&from, &to, &[])));
    assert_eq!(conversation, before);
}

#[test]
fn a_chat_lists_the_files_it_names_in_full() {
    let (mine, other) = (folder("Jotra"), folder("Vault"));
    let outside = whole(&folder("repo"), "README.md");
    let conversation = asked_from(&mine, &["Todo.md", &outside]);
    let mut files: Vec<PathBuf> = conversation.files(&other).collect();
    files.sort();
    files.dedup();
    assert_eq!(files, [mine.join("Todo.md"), PathBuf::from(outside)]);
}
