//! What the person is told when the updater plugin refuses a package's
//! signature. The plugin checks one only inside an app, so this builds an app.

use jotra_core::update::UpdateFailure;
use jotra_tauri_lib::commands::update::failure_of;
use tauri::test::{mock_builder, mock_context, noop_assets};
use tauri_plugin_updater::{Error, UpdaterExt};

/// What the plugin answers for a package under `signature`, checked with the
/// key Jotra ships.
fn refusal_of(signature: &str) -> Error {
    let shipped: serde_json::Value =
        serde_json::from_str(include_str!("../tauri.conf.json")).expect("the config Jotra ships");
    let mut context = mock_context(noop_assets());
    context
        .config_mut()
        .plugins
        .0
        .insert("updater".to_string(), shipped["plugins"]["updater"].clone());
    let app = mock_builder()
        .plugin(tauri_plugin_updater::Builder::new().target("here").build())
        .build(context)
        .expect("mock app");
    let package = serde_json::json!({
        "url": "https://example.com/Jotra.app.tar.gz",
        "signature": signature,
    });
    let release = serde_json::json!({
        "version": "99.0.0",
        "platforms": { "here": package },
    });
    let updater = app.updater().expect("the updater");
    let update = updater.restore_update(release).expect("a release");
    let update = update.expect("a version above this one");
    update.verify(b"a package").expect_err("no signature")
}

#[test]
fn a_signature_the_plugin_cannot_read_did_not_pass_its_check() {
    let not_base64 = refusal_of("?");
    assert!(matches!(not_base64, Error::Base64(_)), "{not_base64}");
    let not_a_signature = refusal_of("bm90IGEgc2lnbmF0dXJl");
    assert!(
        matches!(not_a_signature, Error::Minisign(_)),
        "{not_a_signature}"
    );
    for error in [not_base64, not_a_signature] {
        for otherwise in [UpdateFailure::CheckFailed, UpdateFailure::InstallFailed] {
            assert_eq!(
                failure_of(&error, otherwise).sentence(),
                "The update did not pass its signature check.",
                "{error}"
            );
        }
    }
}
