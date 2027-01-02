//! The refusals that send a person to a setting name where it is in Settings.

use jotra_core::ai::on_device::OnDeviceFailure;
use jotra_core::chat::ChatError;
use jotra_core::polish::PolishError;

#[test]
fn a_missing_model_or_provider_names_the_settings_page_that_holds_it() {
    assert_eq!(
        PolishError::ModelRequired.to_string(),
        "Choose a model in Settings, Apps, Rewrite."
    );
    assert_eq!(
        ChatError::ModelRequired.to_string(),
        "Choose a chat model in Settings, Apps, Chat."
    );
    assert_eq!(
        ChatError::UnknownProvider("nope".into()).to_string(),
        "Choose a provider in Settings, Apps, Chat."
    );
    for message in [
        PolishError::ModelRequired.to_string(),
        ChatError::ModelRequired.to_string(),
    ] {
        assert!(!message.contains("AI settings"), "{message}");
    }
}

#[test]
fn a_rewrite_that_is_off_not_allowed_or_without_a_key_names_the_settings_page() {
    let host = || "api.example.com".to_string();
    assert_eq!(
        PolishError::Disabled.to_string(),
        "Rewrite is off in Jotra. Turn it on in Settings, Apps."
    );
    assert_eq!(
        PolishError::ConsentRequired { host: host() }.to_string(),
        "Allow sending text to api.example.com in Settings, Apps, Rewrite."
    );
    assert_eq!(
        PolishError::ApiKeyRequired { host: host() }.to_string(),
        "Add an API key for api.example.com in Settings, Apps, Rewrite."
    );
}

#[test]
fn a_text_too_long_for_the_on_device_model_asks_for_no_selection() {
    // `jotra rewrite` prints it where there is nothing to select.
    assert_eq!(
        OnDeviceFailure::TooLong.to_string(),
        "The text is too long for the on-device model. Use a shorter text."
    );
}
