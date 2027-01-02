//! What the conversation store writes, reads and refuses (ADR-040 section 8).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use jotra_core::chat::{
    AssistantReply, AttachmentRef, Conversation, ProposalStatus, StoredProposal,
    MAX_CONVERSATION_BYTES,
};
use jotra_storage::chat_store::{ChatStore, ChatStoreError};
use jotra_storage::notes_move::FolderMove;
use serde_json::Value;
use tempfile::TempDir;

const ID_A: &str = "0b7d6b7a-1111-4b6a-9d5e-000000000001";
const ID_B: &str = "0b7d6b7a-2222-4b6a-9d5e-000000000002";
const ID_C: &str = "0b7d6b7a-3333-4b6a-9d5e-000000000003";

fn conversation(id: &str, updated_at: &str) -> Conversation {
    let mut held = Conversation::new(
        id.to_string(),
        "2026-09-15T10:00:00+00:00".to_string(),
        "anthropic".to_string(),
        "claude-sonnet-5".to_string(),
    );
    held.updated_at = updated_at.to_string();
    held
}

fn chats_dir(root: &Path) -> std::path::PathBuf {
    root.join("chats")
}

/// Every key in the document, at every depth.
fn keys(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                found.push(key.clone());
                keys(child, found);
            }
        }
        Value::Array(items) => {
            for item in items {
                keys(item, found);
            }
        }
        _ => {}
    }
}

#[test]
fn a_created_conversation_is_listed() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());

    let made = store.create("anthropic", "claude-sonnet-5").unwrap();
    let listed = store.list().unwrap();

    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, made.id);
    assert_eq!(listed[0].title, made.title);
    assert_eq!(listed[0].turns, 0);
    assert_eq!(listed[0].created_at, made.created_at);
}

#[test]
fn a_data_directory_with_no_chats_folder_lists_nothing() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());

    assert_eq!(store.list().unwrap().len(), 0);
    assert!(!chats_dir(dir.path()).exists());
}

#[test]
fn the_list_runs_from_the_most_recently_changed() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());

    store
        .save(&conversation(ID_A, "2026-09-10T09:00:00+00:00"))
        .unwrap();
    store
        .save(&conversation(ID_B, "2026-09-12T09:00:00+00:00"))
        .unwrap();
    store
        .save(&conversation(ID_C, "2026-09-11T09:00:00+00:00"))
        .unwrap();

    let ids: Vec<String> = store.list().unwrap().into_iter().map(|c| c.id).collect();
    assert_eq!(
        ids,
        vec![ID_B.to_string(), ID_C.to_string(), ID_A.to_string()]
    );
}

#[test]
fn a_saved_conversation_loads_back_as_it_was() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());

    let mut held = conversation(ID_A, "2026-09-15T10:00:00+00:00");
    held.push_user(
        "Tighten the opening.".to_string(),
        vec![AttachmentRef {
            path: "Ideas/Launch.md".to_string(),
            bytes: 42,
            hash: "abcd".to_string(),
        }],
        None,
        "2026-09-15T10:01:00+00:00".to_string(),
    );
    held.push_assistant(
        "Here is a shorter opening.".to_string(),
        AssistantReply {
            proposals: vec![StoredProposal {
                path: "Ideas/Launch.md".to_string(),
                summary: "Shorter opening".to_string(),
                before_hash: "abcd".to_string(),
                new_content: "Shorter.".to_string(),
                status: ProposalStatus::Pending,
                applied_hash: None,
                undone: false,
            }],
            ..AssistantReply::default()
        },
        None,
        "2026-09-15T10:02:00+00:00".to_string(),
    );
    store.save(&held).unwrap();

    assert_eq!(store.load(ID_A).unwrap(), held);
    assert_eq!(store.list().unwrap()[0].turns, 2);
}

#[test]
fn a_save_leaves_no_temp_file_and_replaces_the_whole_file() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());

    let mut held = conversation(ID_A, "2026-09-15T10:00:00+00:00");
    held.push_user(
        "A long first question that names the conversation.".to_string(),
        Vec::new(),
        None,
        "2026-09-15T10:01:00+00:00".to_string(),
    );
    store.save(&held).unwrap();

    let mut shorter = conversation(ID_A, "2026-09-15T11:00:00+00:00");
    shorter.title = "Hi".to_string();
    store.save(&shorter).unwrap();

    let files: Vec<String> = fs::read_dir(chats_dir(dir.path()))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name != "index.json")
        .collect();
    assert_eq!(files, vec![format!("{ID_A}.json")]);

    let loaded = store.load(ID_A).unwrap();
    assert_eq!(loaded, shorter);
    assert!(loaded.turns.is_empty());
}

#[test]
fn a_rename_takes_the_new_title_and_stamps_the_file() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    store
        .save(&conversation(ID_A, "2026-09-15T10:00:00+00:00"))
        .unwrap();

    let renamed = store.rename(ID_A, "  Launch copy  ").unwrap();

    assert_eq!(renamed.title, "Launch copy");
    assert_ne!(renamed.updated_at, "2026-09-15T10:00:00+00:00");
    assert_eq!(store.load(ID_A).unwrap().title, "Launch copy");
}

#[test]
fn a_rename_to_nothing_keeps_the_title_it_had() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    let mut held = conversation(ID_A, "2026-09-15T10:00:00+00:00");
    held.title = "Launch copy".to_string();
    store.save(&held).unwrap();

    let renamed = store.rename(ID_A, "   ").unwrap();

    assert_eq!(renamed.title, "Launch copy");
    assert_eq!(store.load(ID_A).unwrap().title, "Launch copy");
}

#[test]
fn a_rename_of_a_conversation_that_is_gone_is_not_found() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());

    assert!(matches!(
        store.rename(ID_A, "Launch copy"),
        Err(ChatStoreError::NotFound(_))
    ));
}

#[test]
fn a_deleted_conversation_is_gone_and_deleting_it_again_is_not_found() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    store
        .save(&conversation(ID_A, "2026-09-15T10:00:00+00:00"))
        .unwrap();

    store.delete(ID_A).unwrap();

    assert!(store.list().unwrap().is_empty());
    assert!(matches!(
        store.delete(ID_A),
        Err(ChatStoreError::NotFound(_))
    ));
    assert!(matches!(store.load(ID_A), Err(ChatStoreError::NotFound(_))));
}

#[test]
fn an_id_that_is_not_a_uuid_names_no_file() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());

    for id in ["../config", "..", "", "chat-1", "0b7d6b7a-1111"] {
        assert!(
            matches!(store.load(id), Err(ChatStoreError::InvalidId(_))),
            "{id} loaded"
        );
        assert!(
            matches!(
                store.rename(id, "Launch"),
                Err(ChatStoreError::InvalidId(_))
            ),
            "{id} renamed"
        );
        assert!(
            matches!(store.delete(id), Err(ChatStoreError::InvalidId(_))),
            "{id} deleted"
        );
    }
}

/// A UUID has four spellings and one value. The file is named by the value,
/// so a caller that hands back the braced or URN form of an id it was given
/// reads and writes the conversation it means.
#[test]
fn the_spellings_of_one_id_name_one_file() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    store
        .save(&conversation(ID_A, "2026-09-15T10:00:00+00:00"))
        .unwrap();

    let braced = format!("{{{ID_A}}}");
    let urn = format!("urn:uuid:{ID_A}");
    let unhyphenated = ID_A.replace('-', "");

    for spelling in [&braced, &urn, &unhyphenated] {
        assert_eq!(store.load(spelling).unwrap().id, ID_A, "{spelling} loaded");
        store.rename(spelling, "Launch").unwrap();
    }

    let files: Vec<String> = fs::read_dir(chats_dir(dir.path()))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name != "index.json")
        .collect();
    assert_eq!(files, vec![format!("{ID_A}.json")]);

    store.delete(&urn).unwrap();
    assert!(matches!(store.load(ID_A), Err(ChatStoreError::NotFound(_))));
}

#[test]
fn a_conversation_over_the_cap_is_refused_and_the_file_it_would_replace_stands() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    let held = conversation(ID_A, "2026-09-15T10:00:00+00:00");
    store.save(&held).unwrap();

    let mut oversized = conversation(ID_A, "2026-09-15T11:00:00+00:00");
    oversized.push_user(
        "x".repeat(MAX_CONVERSATION_BYTES + 1),
        Vec::new(),
        None,
        "2026-09-15T11:00:00+00:00".to_string(),
    );

    match store.save(&oversized) {
        Err(ChatStoreError::TooLarge { bytes, limit }) => {
            assert!(bytes > MAX_CONVERSATION_BYTES);
            assert_eq!(limit, MAX_CONVERSATION_BYTES);
        }
        other => panic!("a conversation over the cap was not refused: {other:?}"),
    }
    assert_eq!(store.load(ID_A).unwrap(), held);
}

#[test]
fn a_file_the_folder_holds_that_is_not_a_conversation_is_skipped() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    store
        .save(&conversation(ID_A, "2026-09-15T10:00:00+00:00"))
        .unwrap();
    fs::write(chats_dir(dir.path()).join("notes.txt"), "not json").unwrap();
    fs::write(chats_dir(dir.path()).join("broken.json"), "{ not json").unwrap();
    fs::write(
        chats_dir(dir.path()).join(format!("{ID_B}.json")),
        "{ not json",
    )
    .unwrap();

    let listed = store.list().unwrap();

    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, ID_A);
}

/// The rows `chats/index.json` holds, by id.
fn indexed_ids(root: &Path) -> Vec<String> {
    let index: Value =
        serde_json::from_slice(&fs::read(chats_dir(root).join("index.json")).unwrap()).unwrap();
    index["rows"]
        .as_object()
        .expect("the index keeps its rows by id")
        .keys()
        .cloned()
        .collect()
}

#[test]
fn the_list_reads_no_conversation_bodies() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    let mut held = conversation(ID_A, "2026-09-15T10:00:00+00:00");
    held.title = "Launch plan".to_string();
    store.save(&held).unwrap();
    store
        .save(&conversation(ID_B, "2026-09-14T10:00:00+00:00"))
        .unwrap();

    // A file last written an hour ago, listed once so its row is written well
    // after that time.
    let file = chats_dir(dir.path()).join(format!("{ID_A}.json"));
    let modified = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    set_modified(&file, modified);
    store.list().unwrap();

    // Garbage of the same length with the same time: the file still matches
    // its row, so a list that opened it would skip it as unreadable.
    let length = fs::metadata(&file).unwrap().len() as usize;
    fs::write(&file, vec![b'#'; length]).unwrap();
    set_modified(&file, modified);

    let listed = store.list().unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].id, ID_A);
    assert_eq!(listed[0].title, "Launch plan");
}

fn set_modified(file: &Path, modified: std::time::SystemTime) {
    fs::File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

#[test]
fn a_same_size_write_inside_the_time_granularity_is_read_again() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    let mut held = conversation(ID_A, "2026-09-15T10:00:00+00:00");
    held.title = "Plan one".to_string();
    store.save(&held).unwrap();

    // Another program's write of the same length, which a filesystem keeping
    // whole seconds stamps with the time the save had.
    let file = chats_dir(dir.path()).join(format!("{ID_A}.json"));
    let modified = fs::metadata(&file).unwrap().modified().unwrap();
    held.title = "Plan two".to_string();
    let bytes = serde_json::to_vec_pretty(&held).unwrap();
    assert_eq!(bytes.len() as u64, fs::metadata(&file).unwrap().len());
    fs::write(&file, bytes).unwrap();
    set_modified(&file, modified);

    assert_eq!(store.list().unwrap()[0].title, "Plan two");
}

#[test]
fn a_row_written_by_an_earlier_build_is_read_again_once() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    store
        .save(&conversation(ID_A, "2026-09-15T10:00:00+00:00"))
        .unwrap();
    let file = chats_dir(dir.path()).join(format!("{ID_A}.json"));
    set_modified(
        &file,
        std::time::SystemTime::now() - std::time::Duration::from_secs(3600),
    );
    store.list().unwrap();

    let index_file = chats_dir(dir.path()).join("index.json");
    let mut index: Value = serde_json::from_slice(&fs::read(&index_file).unwrap()).unwrap();
    let row = index["rows"][ID_A].as_object_mut().unwrap();
    assert!(row.remove("verified").is_some());
    fs::write(&index_file, serde_json::to_vec(&index).unwrap()).unwrap();

    assert_eq!(store.list().unwrap().len(), 1);
    let index: Value = serde_json::from_slice(&fs::read(&index_file).unwrap()).unwrap();
    assert!(index["rows"][ID_A]["verified"].as_u64().unwrap() > 0);
}

#[test]
fn a_folder_written_before_the_index_is_listed_whole_and_indexed() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    store
        .save(&conversation(ID_A, "2026-09-15T10:00:00+00:00"))
        .unwrap();
    store
        .save(&conversation(ID_B, "2026-09-14T10:00:00+00:00"))
        .unwrap();
    fs::remove_file(chats_dir(dir.path()).join("index.json")).unwrap();

    let ids: Vec<String> = store.list().unwrap().into_iter().map(|c| c.id).collect();
    assert_eq!(ids, vec![ID_A.to_string(), ID_B.to_string()]);
    assert_eq!(
        indexed_ids(dir.path()),
        vec![ID_A.to_string(), ID_B.to_string()]
    );
}

#[test]
fn a_file_changed_behind_the_index_is_read_again() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    store
        .save(&conversation(ID_A, "2026-09-15T10:00:00+00:00"))
        .unwrap();

    let mut changed = conversation(ID_A, "2026-09-16T10:00:00+00:00");
    changed.title = "Renamed elsewhere".to_string();
    fs::write(
        chats_dir(dir.path()).join(format!("{ID_A}.json")),
        serde_json::to_vec_pretty(&changed).unwrap(),
    )
    .unwrap();

    let listed = store.list().unwrap();
    assert_eq!(listed[0].title, "Renamed elsewhere");
    assert_eq!(listed[0].updated_at, "2026-09-16T10:00:00+00:00");
}

#[test]
fn a_file_removed_behind_the_index_leaves_the_list_and_the_index() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    store
        .save(&conversation(ID_A, "2026-09-15T10:00:00+00:00"))
        .unwrap();
    store
        .save(&conversation(ID_B, "2026-09-14T10:00:00+00:00"))
        .unwrap();
    fs::remove_file(chats_dir(dir.path()).join(format!("{ID_B}.json"))).unwrap();

    let ids: Vec<String> = store.list().unwrap().into_iter().map(|c| c.id).collect();
    assert_eq!(ids, vec![ID_A.to_string()]);
    assert_eq!(indexed_ids(dir.path()), vec![ID_A.to_string()]);
}

#[test]
fn a_deleted_conversation_leaves_the_index() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    store
        .save(&conversation(ID_A, "2026-09-15T10:00:00+00:00"))
        .unwrap();
    store
        .save(&conversation(ID_B, "2026-09-14T10:00:00+00:00"))
        .unwrap();

    store.delete(ID_B).unwrap();

    assert_eq!(indexed_ids(dir.path()), vec![ID_A.to_string()]);
}

#[test]
fn saves_from_many_threads_each_keep_their_row() {
    let dir = TempDir::new().unwrap();
    let ids: Vec<String> = (0..16)
        .map(|n| format!("0b7d6b7a-4444-4b6a-9d5e-{n:012}"))
        .collect();
    std::thread::scope(|scope| {
        for id in &ids {
            let root = dir.path().to_path_buf();
            scope.spawn(move || {
                // A store per caller, as each command builds its own.
                ChatStore::new(&root)
                    .save(&conversation(id, "2026-09-15T10:00:00+00:00"))
                    .unwrap();
            });
        }
    });

    let mut indexed = indexed_ids(dir.path());
    indexed.sort();
    assert_eq!(indexed, ids);
}

#[test]
fn the_file_holds_no_note_text_and_no_key() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    let mut held = conversation(ID_A, "2026-09-15T10:00:00+00:00");
    held.push_user(
        "Tighten the opening.".to_string(),
        vec![AttachmentRef {
            path: "Ideas/Launch.md".to_string(),
            bytes: 42,
            hash: "abcd".to_string(),
        }],
        None,
        "2026-09-15T10:01:00+00:00".to_string(),
    );
    held.push_assistant(
        "Here is a shorter opening.".to_string(),
        AssistantReply {
            proposals: vec![StoredProposal {
                path: "Ideas/Launch.md".to_string(),
                summary: "Shorter opening".to_string(),
                before_hash: "abcd".to_string(),
                new_content: "Shorter.".to_string(),
                status: ProposalStatus::Applied,
                applied_hash: None,
                undone: false,
            }],
            ..AssistantReply::default()
        },
        None,
        "2026-09-15T10:02:00+00:00".to_string(),
    );
    store.save(&held).unwrap();

    // Read back off disk: what the store wrote is the claim, not what it was
    // handed.
    let written: Value = serde_json::from_slice(
        &fs::read(chats_dir(dir.path()).join(format!("{ID_A}.json"))).unwrap(),
    )
    .unwrap();
    let mut found = Vec::new();
    keys(&written, &mut found);

    assert!(!found.iter().any(|key| key == "text"), "{found:?}");
    assert!(!found.iter().any(|key| key == "api_key"), "{found:?}");

    let attachment = written["turns"][0]["attachments"][0].as_object().unwrap();
    let mut attachment_keys: Vec<&String> = attachment.keys().collect();
    attachment_keys.sort();
    assert_eq!(attachment_keys, vec!["bytes", "hash", "path"]);
    assert_eq!(written["version"], 1);
}

fn chat_file(root: &Path, id: &str) -> PathBuf {
    chats_dir(root).join(format!("{id}.json"))
}

/// One more message, which is a change that two writers must not lose.
fn add_message(held: &mut Conversation) -> bool {
    held.push_user("more".to_string(), Vec::new(), None, ChatStore::now());
    true
}

#[test]
fn changes_to_one_conversation_from_many_threads_are_all_kept() {
    let dir = TempDir::new().unwrap();
    ChatStore::new(dir.path())
        .save(&conversation(ID_A, "2026-09-15T10:00:00+00:00"))
        .unwrap();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                // A store per caller, as each command builds its own.
                let store = ChatStore::new(dir.path());
                for _ in 0..10 {
                    store.change(ID_A, add_message).unwrap();
                }
            });
        }
    });
    assert_eq!(
        ChatStore::new(dir.path()).load(ID_A).unwrap().turns.len(),
        40
    );
}

#[test]
fn a_change_answers_what_the_file_now_holds_and_one_that_says_no_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    store
        .save(&conversation(ID_A, "2026-09-15T10:00:00+00:00"))
        .unwrap();

    let changed = store.change(ID_A, add_message).unwrap();
    assert_eq!(changed, store.load(ID_A).unwrap());
    assert_eq!(store.list().unwrap()[0].turns, 1);

    let before = fs::read(chat_file(dir.path(), ID_A)).unwrap();
    for refused in [
        store.change(ID_A, |held| !add_message(held)),
        store.annotate(ID_A, |held| !add_message(held)),
    ] {
        refused.unwrap();
        assert_eq!(fs::read(chat_file(dir.path(), ID_A)).unwrap(), before);
    }
}

/// A reply that ends while its conversation is being deleted.
#[test]
fn a_delete_waits_for_a_change_and_a_later_change_brings_nothing_back() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    store
        .save(&conversation(ID_A, "2026-09-15T10:00:00+00:00"))
        .unwrap();
    let (is_changing, changing) = mpsc::channel();
    let (is_deleted, deleted) = mpsc::channel();
    std::thread::scope(|scope| {
        let changer = ChatStore::new(dir.path());
        scope.spawn(move || {
            changer
                .change(ID_A, |held| {
                    is_changing.send(()).unwrap();
                    let waited = deleted.recv_timeout(Duration::from_millis(200));
                    assert!(waited.is_err(), "the delete did not wait for the change");
                    add_message(held)
                })
                .unwrap();
        });
        changing.recv().unwrap();
        store.delete(ID_A).unwrap();
        let _ = is_deleted.send(());
    });

    assert!(matches!(
        store.change(ID_A, add_message),
        Err(ChatStoreError::NotFound(_))
    ));
    assert!(!chat_file(dir.path(), ID_A).exists());
}

#[test]
fn a_full_conversation_takes_no_message_and_still_records_a_decision() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    let mut full = conversation(ID_A, "2026-09-15T10:00:00+00:00");
    full.title = "x".repeat(MAX_CONVERSATION_BYTES - 300);
    store.save(&full).unwrap();
    let long = |held: &mut Conversation| {
        held.model = "y".repeat(400);
        true
    };

    match store.change(ID_A, long) {
        Err(error @ ChatStoreError::TooLarge { .. }) => assert_eq!(error.kind(), "size"),
        other => panic!("expected TooLarge, got {other:?}"),
    }
    assert_eq!(store.load(ID_A).unwrap(), full);
    store.annotate(ID_A, long).unwrap();
    assert_eq!(store.load(ID_A).unwrap().model.len(), 400);
}

/// The error's own text can quote a turn, so a log line takes only its word.
#[test]
fn the_word_for_a_failure_quotes_nothing_the_file_holds() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    fs::create_dir_all(chats_dir(dir.path())).unwrap();
    fs::write(
        chat_file(dir.path(), ID_A),
        r#"{"version":"a private turn"}"#,
    )
    .unwrap();

    let unreadable = store.load(ID_A).unwrap_err();
    assert!(unreadable.to_string().contains("a private turn"));
    assert_eq!(unreadable.kind(), "json");
    assert_eq!(store.load(ID_B).unwrap_err().kind(), "missing");
    assert_eq!(store.load("../x").unwrap_err().kind(), "id");
}

/// A conversation with `names` attached to its one message, sent from `folder`.
fn about(id: &str, folder: Option<&Path>, names: &[&str]) -> Conversation {
    let mut held = conversation(id, "2026-09-15T10:00:00+00:00");
    let attachments = names
        .iter()
        .map(|name| AttachmentRef {
            path: name.to_string(),
            bytes: 1,
            hash: "abcd".to_string(),
        })
        .collect();
    let now = held.updated_at.clone();
    held.push_user("Tidy it.".to_string(), attachments, folder, now);
    held
}

#[test]
fn a_folder_is_recorded_for_every_turn_that_has_none() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    let (mine, other) = (dir.path().join("Jotra"), dir.path().join("Vault"));
    store.stamp_turns(&mine).unwrap();
    store.save(&about(ID_A, None, &["Todo.md"])).unwrap();
    store
        .save(&about(ID_B, Some(&other), &["Todo.md"]))
        .unwrap();
    fs::write(chat_file(dir.path(), ID_C), "{").unwrap();
    let listed = store.list().unwrap();

    store.stamp_turns(&mine).unwrap();
    store.stamp_turns(&dir.path().join("Third")).unwrap();

    let folder_of = |id: &str| store.load(id).unwrap().turns[0].folder.clone();
    assert_eq!(folder_of(ID_A).as_deref(), mine.to_str());
    assert_eq!(folder_of(ID_B).as_deref(), other.to_str());
    assert_eq!(
        fs::read_to_string(chat_file(dir.path(), ID_C)).unwrap(),
        "{"
    );
    assert_eq!(store.list().unwrap(), listed, "nobody wrote in a chat");
}

/// A turn whose folder is not recorded would be read as being about the next
/// one, so the caller has to hear of it.
#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_recorded_is_an_error() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    store.save(&about(ID_A, None, &["Todo.md"])).unwrap();
    let chats = chats_dir(dir.path());
    fs::set_permissions(&chats, fs::Permissions::from_mode(0o555)).unwrap();
    let refused = store.stamp_turns(&dir.path().join("Jotra"));
    fs::set_permissions(&chats, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(refused.is_err());
    assert_eq!(store.load(ID_A).unwrap().turns[0].folder, None);
}

#[test]
fn conversations_follow_the_folder_that_moved() {
    let dir = TempDir::new().unwrap();
    let store = ChatStore::new(dir.path());
    let (from, to) = (dir.path().join("Jotra"), dir.path().join("Moved"));
    let other = dir.path().join("Vault");
    fs::create_dir(&to).unwrap();
    fs::write(to.join("Plan.md"), "another file").unwrap();
    store
        .save(&about(ID_A, Some(&from), &["Todo.md", "Plan.md"]))
        .unwrap();
    store
        .save(&about(ID_B, Some(&other), &["Todo.md"]))
        .unwrap();
    fs::write(chat_file(dir.path(), ID_C), "{").unwrap();

    let named = store.files(&from).unwrap();
    assert_eq!(
        named.iter().map(Path::new).collect::<Vec<_>>(),
        [
            from.join("Plan.md").as_path(),
            &from.join("Todo.md"),
            &other.join("Todo.md")
        ]
    );
    let moved = FolderMove::new(&from, &to, &["Todo.md".to_string()], named);
    assert_eq!(store.rekey_root(&moved).unwrap(), 1);

    let followed = store.load(ID_A).unwrap();
    assert_eq!(followed.turns[0].folder.as_deref(), to.to_str());
    assert_eq!(followed.turns[0].attachments[0].path, "Todo.md");
    assert_eq!(
        Path::new(&followed.turns[0].attachments[1].path),
        from.join("Plan.md"),
        "the new folder has another file of that name"
    );
    assert_eq!(followed.updated_at, "2026-09-15T10:00:00+00:00");
    assert_eq!(
        store.load(ID_B).unwrap().turns[0].folder.as_deref(),
        other.to_str()
    );
    assert_eq!(store.rekey_root(&moved).unwrap(), 0);
}
