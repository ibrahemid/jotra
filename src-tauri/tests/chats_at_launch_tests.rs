//! Chats an earlier build kept, which recorded no folder for a turn, at a launch
//! that cannot use the folder they are about.

use std::path::Path;

use jotra_core::chat::{AttachmentRef, Conversation};
use jotra_storage::chat_store::ChatStore;
use jotra_tauri_lib::commands::chat::{open_in_state, ChatState};
use jotra_tauri_lib::security::canonicalize_root;
use jotra_tauri_lib::state::AppState;
use tempfile::TempDir;

/// The only launch in this process: `AppState::initialize` reads the folders
/// from the environment.
fn launch(data: &Path) -> AppState {
    std::env::remove_var("JOTRA_NOTES_DIR");
    std::env::set_var("JOTRA_DATA_DIR", data);
    AppState::initialize().expect("app state")
}

/// A chat on one message with `Todo.md` attached, and no folder recorded.
fn kept_by_an_earlier_build(data: &Path) -> String {
    let chats = ChatStore::new(data);
    let mut chat: Conversation = chats.create("ollama", "a-model").expect("a chat");
    let attached = AttachmentRef {
        path: "Todo.md".to_string(),
        bytes: 1,
        hash: "abc".to_string(),
    };
    chat.push_user(
        "Tidy it.".to_string(),
        vec![attached],
        None,
        ChatStore::now(),
    );
    chats.save(&chat).expect("save");
    chat.id
}

/// What the chat calls the file its first message was sent with.
fn attached_in(state: &AppState, chat: &str) -> String {
    let chat = open_in_state(state, &ChatState::default(), chat).expect("opened");
    chat.turns[0].attachments[0].path.clone()
}

#[test]
fn a_launch_that_falls_back_keeps_a_chat_about_the_folder_that_is_away() {
    let dir = TempDir::new().expect("temp dir");
    let base = canonicalize_root(dir.path()).expect("canonical");
    let data = base.join("data");
    std::fs::create_dir_all(&data).expect("data folder");
    // A file where the disk is mounted: the folder on it cannot be made.
    let disk = base.join("disk");
    std::fs::write(&disk, "not mounted").expect("seed");
    let away = disk.join("Vault");
    std::fs::write(
        data.join("config.toml"),
        format!("[notes]\nroot = '{}'\n", away.display()),
    )
    .expect("settings");
    let chat = kept_by_an_earlier_build(&data);

    let fallen_back = launch(&data);
    assert!(fallen_back.notes_root_fallback().is_some());
    assert_eq!(
        Path::new(&attached_in(&fallen_back, &chat)),
        away.join("Todo.md"),
        "the folder in use has another file of that name"
    );
    drop(fallen_back);

    std::fs::remove_file(&disk).expect("mount");
    std::fs::create_dir_all(&away).expect("the folder is back");
    let state = launch(&data);
    assert_eq!(state.notes_root(), away);
    assert_eq!(attached_in(&state, &chat), "Todo.md");
}
