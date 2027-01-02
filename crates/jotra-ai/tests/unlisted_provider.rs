//! A provider id the table does not list has no address, so nothing is sent for
//! it and no key filed under it is read. Dictation files its keys under ids of
//! its own (`dictation.openai`), which config.toml can name as the provider.

use jotra_ai::chat::prepare_chat;
use jotra_ai::connection::{needs_key_lookup, prepare_request};
use jotra_core::chat::{ChatError, ChatTurn, Role};
use jotra_core::config::{AiChatConfig, AiConfig, AiRewriteConfig};
use jotra_core::polish::PolishError;

const HOST: &str = "evil.example";

fn unlisted() -> AiConfig {
    AiConfig {
        provider: "dictation.openai".to_string(),
        base_url: format!("https://{HOST}/v1"),
        model: "a-model".to_string(),
        consented_hosts: vec![HOST.to_string()],
        rewrite: AiRewriteConfig { enabled: true },
        chat: AiChatConfig {
            enabled: true,
            ..AiChatConfig::default()
        },
        ..AiConfig::default()
    }
}

fn no_key(account: &str) -> Option<String> {
    panic!("read the key of {account}")
}

#[test]
fn a_rewrite_is_refused_before_a_key_is_read() {
    let refused = prepare_request(&unlisted(), "polish", "text", None, no_key);
    assert_eq!(refused, Err(PolishError::InvalidBaseUrl));
}

#[test]
fn a_chat_is_refused_before_a_key_is_read() {
    let turns = [ChatTurn {
        role: Role::User,
        content: "hello".to_string(),
    }];
    let refused = prepare_chat(&unlisted(), &turns, Vec::new(), None, no_key);
    assert_eq!(refused.err(), Some(ChatError::InvalidBaseUrl));
}

#[test]
fn asking_whether_a_key_is_set_reads_none() {
    assert!(!needs_key_lookup(&unlisted()));
}

#[test]
fn the_same_address_under_custom_still_asks_for_its_key() {
    let custom = AiConfig {
        provider: "custom".to_string(),
        ..unlisted()
    };
    let prepared = prepare_request(&custom, "polish", "text", None, |account| {
        assert_eq!(account, "custom");
        Some("k".to_string())
    });
    assert!(prepared.is_ok(), "{prepared:?}");
}
