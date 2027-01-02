//! IPC surface for the AI connection: Rewrite, the key row, consent, the model
//! list and the connection check.
//!
//! The connection itself is [`jotra_ai::connection`]: the key store, the HTTP
//! client, the stream, the model list and the probes. These commands read the
//! config, hand it to the connection, and write back what the user decided or
//! emit what the connection streamed. Nothing here sends a request itself.

use jotra_ai::connection::{
    self, endpoint_state_from, needs_key_lookup, prepare_on_device, prepare_request,
    run_rewrite_stream, StreamEvent, EMPTY_KEY,
};
use jotra_core::ai::models::{seed_model, ModelCatalog};
use jotra_core::ai::on_device;
use jotra_core::ai::providers::{self, ProviderInfo};
use jotra_core::config::{AiConfig, JotraConfig};
use jotra_core::polish::{self, PolishError};
use tauri::{AppHandle, Manager, Runtime, State};
use tokio_util::sync::CancellationToken;

pub use jotra_ai::connection::{
    build_client, build_client_for, build_client_with, is_consented, probe_local_at,
    AiConnectionStatus, AiEndpointState, AiState, KeyStoreUnread, LocalProbe, LocalProbeUrls,
};
pub use jotra_ai::keys::{AiKeyState, KeyStore, MemoryKeyStore};

use super::offload::{run_blocking, ERR_COMMAND_STOPPED};
use crate::events::{emit_event, JotraFrontendEvent};
use crate::poison::recover_poison;
use crate::state::AppState;

/// The answer where there is no key to look up.
const NO_KEY: AiKeyState = AiKeyState {
    is_set: false,
    memory_only: false,
};

/// Whether the key store may be asked for `account`
/// ([`AiConfig::may_hold_key`]). Read from the running config at each lookup,
/// so a config.toml fixed while Jotra runs counts at once.
fn may_hold_key(state: &AppState, account: &str) -> bool {
    recover_poison(state.config.lock(), "commands::ai::may_hold_key")
        .ai
        .may_hold_key(account)
}

/// The key stored for one account, from the keychain or from this session's
/// memory. The account is the provider id, so the surface asking for it never
/// reaches another provider's credential. The keychain can wait as long as its
/// password prompt is open, so a command asks for it under [`run_blocking`].
pub(crate) fn key_for<R: Runtime>(app: &AppHandle<R>, account: &str) -> Option<String> {
    key_inner(&app.state::<AiState>(), &app.state::<AppState>(), account)
}

/// [`key_for`] without the app.
pub fn key_inner(ai: &AiState, state: &AppState, account: &str) -> Option<String> {
    ai.key(account, may_hold_key(state, account))
}

/// The key for one account from what this session already read, declining
/// rather than reading the keychain ([`AiState::held_key`]).
fn held_key_for(app: &AppHandle, account: &str) -> Result<Option<String>, KeyStoreUnread> {
    held_key_inner(&app.state::<AiState>(), &app.state::<AppState>(), account)
}

/// [`held_key_for`] without the app.
pub fn held_key_inner(
    ai: &AiState,
    state: &AppState,
    account: &str,
) -> Result<Option<String>, KeyStoreUnread> {
    ai.held_key(account, may_hold_key(state, account))
}

/// Whether a key is stored for one account, and whether it is confined to this
/// session's memory.
pub(crate) fn key_state_for<R: Runtime>(app: &AppHandle<R>, account: &str) -> AiKeyState {
    key_state_inner(&app.state::<AiState>(), &app.state::<AppState>(), account)
}

/// [`key_state_for`] without the app.
pub fn key_state_inner(ai: &AiState, state: &AppState, account: &str) -> AiKeyState {
    ai.key_state(account, may_hold_key(state, account))
}

/// The state of the connection's own key. An endpoint that takes no key has
/// none to ask the keychain about: on macOS that alone can raise a password
/// prompt.
pub fn connection_key_state(ai: &AiState, state: &AppState, cfg: &AiConfig) -> AiKeyState {
    if needs_key_lookup(cfg) {
        key_state_inner(ai, state, &cfg.provider)
    } else {
        NO_KEY
    }
}

/// Stores a provider key. Prefers the OS keychain; on failure holds the key in
/// memory for the session and reports that state. Never writes the key to disk
/// and never returns it.
#[tauri::command]
pub async fn ai_set_api_key<R: Runtime>(
    app: AppHandle<R>,
    provider: String,
    key: String,
) -> Result<AiKeyState, String> {
    let task_app = app.clone();
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        set_api_key_inner(&task_app.state::<AiState>(), state, &provider, &key)
    })
    .await
}

/// [`ai_set_api_key`] without the IPC wrapper.
///
/// config.toml records a local provider before the keychain takes its key,
/// because the next launch asks the keychain only for a provider it finds
/// there. When the record cannot be written the key is held in memory alone,
/// and when the keychain does not keep the key a record this call added is
/// taken back.
pub fn set_api_key_inner(
    ai: &AiState,
    state: &AppState,
    provider: &str,
    key: &str,
) -> Result<AiKeyState, String> {
    if key.is_empty() {
        return Err(EMPTY_KEY.to_string());
    }
    let _turn = ai.key_change();
    let added = match record_local_key(state, provider, true) {
        Ok(added) => added,
        Err(error) => {
            tracing::warn!(%error, "a local provider's key could not be recorded; holding it in memory for this session");
            return ai.hold_key(provider, key);
        }
    };
    let set = ai.set_key(provider, key)?;
    if added && set.memory_only {
        if let Err(error) = record_local_key(state, provider, false) {
            tracing::warn!(%error, "a local provider with no saved key is still recorded as having one");
        }
    }
    Ok(set)
}

/// Keeps in config.toml whether the store holds a key for a local provider,
/// never the key. Answers whether that changed anything, and fails when
/// config.toml cannot take the change, which then does not apply at all.
pub fn record_local_key(state: &AppState, provider: &str, saved: bool) -> Result<bool, String> {
    super::config::mutate_config_on_disk(state, |config| config.ai.set_local_key(provider, saved))
}

/// Removes a provider key from both the keychain and memory. Fails, with the
/// key still set, when the keychain does not delete it.
#[tauri::command]
pub async fn ai_clear_api_key<R: Runtime>(
    app: AppHandle<R>,
    provider: String,
) -> Result<AiKeyState, String> {
    let task_app = app.clone();
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        clear_api_key_inner(&task_app.state::<AiState>(), state, &provider)
    })
    .await
}

/// [`ai_clear_api_key`] without the IPC wrapper. A local provider's record
/// goes only once its key has, so a key the keychain kept is still looked for.
pub fn clear_api_key_inner(
    ai: &AiState,
    state: &AppState,
    provider: &str,
) -> Result<AiKeyState, String> {
    let _turn = ai.key_change();
    let cleared = ai.clear_key(provider, may_hold_key(state, provider))?;
    if let Err(error) = record_local_key(state, provider, false) {
        tracing::warn!(%error, "a local provider with no saved key is still recorded as having one");
    }
    Ok(cleared)
}

/// Reports whether a key is set for a provider, without returning it. A name
/// the table does not list has none, and the store is not asked: Dictation
/// keeps its own keys there under such names.
#[tauri::command]
pub async fn ai_has_api_key<R: Runtime>(
    app: AppHandle<R>,
    provider: String,
) -> Result<AiKeyState, String> {
    if providers::provider(&provider).is_none() {
        return Ok(NO_KEY);
    }
    let task_app = app.clone();
    run_blocking(app, ERR_COMMAND_STOPPED, move |_| {
        Ok(key_state_for(&task_app, &provider))
    })
    .await
}

/// Reports where the configured endpoint points and what it still needs, so the
/// UI can ask for consent or a key before a rewrite is attempted rather than
/// after it fails.
#[tauri::command]
pub async fn ai_endpoint_state<R: Runtime>(app: AppHandle<R>) -> Result<AiEndpointState, String> {
    let task_app = app.clone();
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        let cfg = recover_poison(state.config.lock(), "commands::ai::ai_endpoint_state")
            .ai
            .clone();
        let key_state = connection_key_state(&task_app.state::<AiState>(), state, &cfg);
        Ok(endpoint_state_from(&cfg, key_state))
    })
    .await
}

/// Records the send notice for the host the connection reaches.
///
/// Rewriting and the chat share one connection, so there is one host to
/// consent to and the caller names nothing. The host is resolved here rather
/// than supplied by the caller, so consent is always stored under the exact
/// string the guard later checks — a client-computed host could never drift
/// out of agreement with the guard. Refuses a local or disallowed endpoint:
/// there is nothing to consent to.
#[tauri::command]
pub async fn ai_consent_host<R: Runtime>(app: AppHandle<R>) -> Result<AiEndpointState, String> {
    // Resolved before the work is handed off, so the host is the one the
    // connection reached when it was allowed.
    let (host, allowed) = {
        let state = app.state::<AppState>();
        let guard = recover_poison(state.config.lock(), "commands::ai::ai_consent_host");
        let host = host_to_consent(&guard.ai)?;
        let allowed = is_consented(&guard.ai, &host);
        (host, allowed)
    };

    let task_app = app.clone();
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        let config = consent_host_inner(state, &host)?;
        if !allowed {
            announce_ai_config(&task_app);
        }
        let key_state = connection_key_state(&task_app.state::<AiState>(), state, &config.ai);
        Ok(endpoint_state_from(&config.ai, key_state))
    })
    .await
}

/// The host consent is recorded for, or why there is nothing to allow.
fn host_to_consent(cfg: &AiConfig) -> Result<String, String> {
    let target = polish::resolve_endpoint(&cfg.effective_base_url()).map_err(|e| e.to_string())?;
    if !target.is_allowed {
        return Err(PolishError::EndpointNotAllowed.to_string());
    }
    if !target.is_hosted {
        return Err("This endpoint is on your machine; nothing is sent.".to_string());
    }
    Ok(target.host)
}

/// Records consent to send to `host` and answers the config it is now part of.
///
/// The change is made and written under the config lock
/// ([`super::config::mutate_config`]), so a settings write landing meanwhile
/// is neither overwritten nor lost, and a failed write leaves the list as it
/// was.
pub fn consent_host_inner(state: &AppState, host: &str) -> Result<JotraConfig, String> {
    super::config::mutate_config(state, |config| {
        if is_consented(&config.ai, host) {
            return false;
        }
        config.ai.consented_hosts.push(host.to_string());
        config.ai.consented_hosts.sort();
        true
    })?;
    Ok(recover_poison(state.config.lock(), "commands::ai::consent_host_inner").clone())
}

/// The model a provider starts from: the row's own default when the list it
/// answered this session holds it, else the first of the row's suggestions
/// that list holds, else the one model a local runtime lists, and nothing
/// when no list has been read for it yet.
///
/// The rule lives in `jotra_core::ai::models::seed_model`; this reads the
/// catalog held for the provider and applies it. Nothing is written that the
/// account's own list does not hold, so the list arriving is what writes the
/// first model ([`seed_from_catalog`]).
fn seed_model_for(app: &AppHandle, provider: &str) -> String {
    let held = app.state::<AiState>().live_catalog(provider);
    seed_model(provider, held.as_ref())
}

/// Writes the model a list the provider answered seeds, when the connection
/// has none.
///
/// First use of a provider: the row is chosen before anything is known about
/// what it serves, so the model is written when its own list arrives rather
/// than guessed from the table. A model already in the file is left alone. A
/// list that could not be read, or that holds none of the row's ids and is not
/// a local runtime's list of one, writes nothing and leaves the choice to the
/// picker. A list that names another provider is ignored, because the
/// connection may have moved while it was in flight.
fn seed_from_catalog<R: Runtime>(app: &AppHandle<R>, catalog: &ModelCatalog) {
    let seed = seed_model(&catalog.provider, Some(catalog));
    if seed.is_empty() {
        return;
    }
    let state = app.state::<AppState>();
    match seed_model_inner(&state, &catalog.provider, &seed) {
        Ok(true) => announce_ai_config(app),
        Ok(false) => {}
        Err(reason) => tracing::warn!(error = %reason, "the first model could not be saved"),
    }
}

/// Writes `seed` as the model when `provider` is still the connection and it
/// has no model yet. Answers whether it wrote one.
pub fn seed_model_inner(state: &AppState, provider: &str, seed: &str) -> Result<bool, String> {
    super::config::mutate_config(state, |config| {
        if config.ai.provider != provider || !config.ai.model.trim().is_empty() {
            return false;
        }
        config.ai.model = seed.to_string();
        true
    })
}

/// Tells the frontend the `[ai]` section changed.
///
/// `persist_config` records its own write in the watcher's ignore set, so the
/// file change never returns as external: without this the window goes on
/// showing the value it read before.
fn announce_ai_config<R: Runtime>(app: &AppHandle<R>) {
    if let Err(error) = emit_event(
        app,
        JotraFrontendEvent::ConfigChanged {
            keys: vec!["ai".to_string()],
        },
    ) {
        tracing::warn!(error = %error, "failed to emit config event");
    }
}

/// Points the connection at another provider and saves.
///
/// The one place a provider change happens. The rule that a chat model belongs
/// to the server it was picked from lives in [`AiConfig::with_provider`], so
/// the settings panel and the pane cannot clear an override differently.
#[tauri::command]
pub fn ai_set_provider(app: AppHandle, provider: String) -> Result<AiConfig, String> {
    if providers::provider(&provider).is_none() {
        return Err("That provider is not one this version knows.".to_string());
    }
    let state = app.state::<AppState>();
    let seed = seed_model_for(&app, &provider);
    set_provider_inner(&state, &provider, &seed)
}

/// [`ai_set_provider`] once the provider is known and its seed model read,
/// changed and written under the config lock.
pub fn set_provider_inner(
    state: &AppState,
    provider: &str,
    seed: &str,
) -> Result<AiConfig, String> {
    super::config::mutate_config(state, |config| {
        config.ai = config.ai.with_provider(provider, seed);
        true
    })?;
    Ok(
        recover_poison(state.config.lock(), "commands::ai::set_provider_inner")
            .ai
            .clone(),
    )
}

/// One event of a rewrite's stream as the window receives it.
fn rewrite_frame(request_id: &str, event: StreamEvent) -> JotraFrontendEvent {
    let (kind, text, truncated) = match event {
        StreamEvent::Chunk(content) => ("chunk", Some(content), false),
        StreamEvent::Done { truncated } => ("done", None, truncated),
        StreamEvent::Error(message) => ("error", Some(message), false),
    };
    JotraFrontendEvent::AiRewrite {
        request_id: request_id.to_string(),
        kind: kind.to_string(),
        text,
        truncated,
    }
}

/// Emits one event of a rewrite's stream, whichever way it was reached.
fn emit_stream_event<R: Runtime>(app: &AppHandle<R>, request_id: &str, event: StreamEvent) {
    if let Err(e) = emit_event(app, rewrite_frame(request_id, event)) {
        tracing::warn!(error = %e, "failed to emit ai-rewrite event");
    }
}

/// What a send answers when the work before it died, with nothing sent.
const SEND_STOPPED: &str = "Nothing was sent. Try again.";

/// Why a send was refused, as the window shows it. Work that died answers with
/// a code and with what it panicked on, which can quote the text.
pub(crate) fn send_refusal(error: String) -> String {
    if error.starts_with(ERR_COMMAND_STOPPED) {
        SEND_STOPPED.to_string()
    } else {
        error
    }
}

/// Starts a streaming rewrite of `text`. The frontend supplies `request_id` so
/// it can match `jotra://ai-rewrite` events (and cancel) with no window in which
/// an early event — e.g. an immediate connection-refused error — could arrive
/// unmatched. The checks and the key lookup run on the blocking pool, and the
/// network work is spawned.
#[tauri::command]
pub async fn ai_rewrite<R: Runtime>(
    app: AppHandle<R>,
    request_id: String,
    action: String,
    text: String,
    custom_instruction: Option<String>,
) -> Result<String, String> {
    let cfg = {
        let state = app.state::<AppState>();
        let guard = recover_poison(state.config.lock(), "commands::ai::ai_rewrite");
        guard.ai.clone()
    };

    if on_device::is_on_device(&cfg.provider) {
        let request = prepare_on_device(&cfg, &action, &text, custom_instruction)
            .map_err(|e| e.to_string())?;
        tracing::info!(text_len = text.len(), "starting on-device rewrite");
        let cancel = CancellationToken::new();
        app.state::<AiState>()
            .track_rewrite(&request_id, cancel.clone());
        let task_app = app.clone();
        let task_id = request_id.clone();
        tauri::async_runtime::spawn(async move {
            crate::on_device::run_rewrite(&request, &cancel, |event| {
                emit_stream_event(&task_app, &task_id, event)
            })
            .await;
            task_app.state::<AiState>().finish_rewrite(&task_id);
        });
        return Ok(request_id);
    }

    // Registered before the keychain is asked, which can wait for a password,
    // so a cancel made meanwhile is not missed and the text is not sent.
    let cancel = CancellationToken::new();
    app.state::<AiState>()
        .track_rewrite(&request_id, cancel.clone());

    let text_len = text.len();
    let task_app = app.clone();
    let ready = run_blocking(app.clone(), ERR_COMMAND_STOPPED, move |_| {
        prepare_request(&cfg, &action, &text, custom_instruction, |account| {
            key_for(&task_app, account)
        })
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(send_refusal)
    .and_then(|prepared| Ok((build_client_for(prepared.goes_direct())?, prepared)));
    let (client, prepared) = match ready {
        Ok(ready) => ready,
        Err(reason) => {
            app.state::<AiState>().finish_rewrite(&request_id);
            return Err(reason);
        }
    };

    tracing::info!(text_len, "starting rewrite");

    let task_app = app.clone();
    let task_id = request_id.clone();
    tauri::async_runtime::spawn(async move {
        run_rewrite_stream(&client, &prepared, &cancel, |event| {
            emit_stream_event(&task_app, &task_id, event)
        })
        .await;

        task_app.state::<AiState>().finish_rewrite(&task_id);
    });

    Ok(request_id)
}

/// Stops an in-flight rewrite, one still waiting for the host's first byte
/// included. Nothing further is emitted; the frontend already discarded the
/// preview.
#[tauri::command]
pub fn ai_cancel(ai: State<'_, AiState>, request_id: String) {
    ai.cancel_rewrite(&request_id);
}

/// The provider table, so the settings dropdown, the probe and the model list
/// read one definition of a row rather than three. The on-device row is in it
/// where the system has the model ([`crate::on_device::is_offered`]), which is
/// asked of the system off the main thread, or where the config names it.
#[tauri::command]
pub async fn ai_providers(app: AppHandle) -> Result<Vec<ProviderInfo>, String> {
    let configured = {
        let state = app.state::<AppState>();
        let guard = recover_poison(state.config.lock(), "commands::ai::ai_providers");
        guard.ai.provider.clone()
    };
    offered_table(configured).await
}

async fn offered_table(configured: String) -> Result<Vec<ProviderInfo>, String> {
    crate::commands::offload::run_detached(
        crate::commands::offload::ERR_COMMAND_STOPPED,
        move || {
            Ok(providers::offered_providers(
                crate::on_device::is_offered(),
                &configured,
            ))
        },
    )
    .await
}

/// Reads the model list of the configured connection.
///
/// The list carries the key, so it is a send: a hosted host that has not been
/// allowed answers `ConsentRequired` and nothing leaves the machine
/// ([`connection::prepare_catalog`]). A list that could not be read is an
/// answer too: the catalog names the reason.
#[tauri::command]
pub async fn ai_list_models<R: Runtime>(app: AppHandle<R>) -> Result<ModelCatalog, String> {
    let cfg = {
        let state = app.state::<AppState>();
        let guard = recover_poison(state.config.lock(), "commands::ai::ai_list_models");
        guard.ai.clone()
    };

    let task_app = app.clone();
    let prepared = run_blocking(app.clone(), ERR_COMMAND_STOPPED, move |_| {
        Ok(connection::prepare_catalog(&cfg, |account| {
            key_for(&task_app, account)
        }))
    })
    .await?;
    let catalog = prepared.read().await;
    app.state::<AiState>().remember_catalog(catalog.clone());
    seed_from_catalog(&app, &catalog);
    Ok(catalog)
}

/// [`ai_list_models`] for a surface that opened: `None`, and nothing sent,
/// when the list needs a key the keychain has not answered this session
/// ([`connection::prepare_catalog_unprompted`]).
#[tauri::command]
pub async fn ai_list_models_unprompted(app: AppHandle) -> Option<ModelCatalog> {
    let cfg = {
        let state = app.state::<AppState>();
        let guard = recover_poison(
            state.config.lock(),
            "commands::ai::ai_list_models_unprompted",
        );
        guard.ai.clone()
    };

    let prepared =
        connection::prepare_catalog_unprompted(&cfg, |account| held_key_for(&app, account))?;
    let catalog = prepared.read().await;
    app.state::<AiState>().remember_catalog(catalog.clone());
    seed_from_catalog(&app, &catalog);
    Some(catalog)
}

/// Reports which local runtimes are running, so the provider rows can say so
/// before one is chosen.
#[tauri::command]
pub async fn ai_probe_local() -> LocalProbe {
    connection::probe_local().await
}

/// The words a rewrite changed, for the preview to mark in place
/// ([`jotra_core::diff::word_diff`]). Off the main thread: two texts of up to
/// the diff's limit are compared here.
#[tauri::command]
pub async fn ai_word_diff(
    before: String,
    after: String,
) -> Result<Vec<jotra_core::diff::WordSpan>, String> {
    crate::commands::offload::run_detached(
        crate::commands::offload::ERR_COMMAND_STOPPED,
        move || jotra_core::diff::word_diff(&before, &after).map_err(|error| error.to_string()),
    )
    .await
}

/// Probes the configured endpoint's model list so the UI can show connection
/// state before a rewrite is attempted ([`connection::prepare_check`]).
#[tauri::command]
pub async fn ai_check_connection<R: Runtime>(
    app: AppHandle<R>,
) -> Result<AiConnectionStatus, String> {
    let cfg = {
        let state = app.state::<AppState>();
        let guard = recover_poison(state.config.lock(), "commands::ai::ai_check_connection");
        guard.ai.clone()
    };
    if on_device::is_on_device(&cfg.provider) {
        return crate::commands::offload::run_detached(
            crate::commands::offload::ERR_COMMAND_STOPPED,
            || {
                Ok(connection::on_device_status(
                    crate::on_device::availability(),
                ))
            },
        )
        .await;
    }
    let task_app = app.clone();
    let prepared = run_blocking(app, ERR_COMMAND_STOPPED, move |_| {
        Ok(connection::prepare_check(&cfg, |account| {
            key_for(&task_app, account)
        }))
    })
    .await?;
    Ok(prepared.run().await)
}

/// [`ai_check_connection`] for a surface that opened: `None`, and nothing
/// sent, when the check needs a key the keychain has not answered this session
/// ([`connection::prepare_check_unprompted`]).
#[tauri::command]
pub async fn ai_check_connection_unprompted(
    app: AppHandle,
) -> Result<Option<AiConnectionStatus>, String> {
    let cfg = {
        let state = app.state::<AppState>();
        let guard = recover_poison(
            state.config.lock(),
            "commands::ai::ai_check_connection_unprompted",
        );
        guard.ai.clone()
    };
    if on_device::is_on_device(&cfg.provider) {
        return ai_check_connection(app).await.map(Some);
    }
    let prepared =
        connection::prepare_check_unprompted(&cfg, |account| held_key_for(&app, account));
    let Some(prepared) = prepared else {
        return Ok(None);
    };
    Ok(Some(prepared.run().await))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_here_is_in_the_invoke_handler() {
        // A command that is not registered cannot be called however well it
        // behaves, and the settings section calls all of these on open.
        const LIB_RS: &str = include_str!("../lib.rs");
        for command in [
            "commands::ai::ai_providers",
            "commands::ai::ai_list_models",
            "commands::ai::ai_probe_local",
            "commands::ai::ai_check_connection",
            "commands::ai::ai_check_connection_unprompted",
            "commands::ai::ai_list_models_unprompted",
            "commands::ai::ai_word_diff",
            "commands::ai::ai_endpoint_state",
            "commands::ai::ai_consent_host",
            "commands::ai::ai_set_api_key",
            "commands::ai::ai_clear_api_key",
            "commands::ai::ai_has_api_key",
        ] {
            assert!(LIB_RS.contains(command), "{command} is not registered");
        }
    }

    #[test]
    fn only_a_hosted_address_the_guard_passes_can_be_allowed() {
        let host = |provider: &str, base_url: &str| {
            host_to_consent(&AiConfig {
                provider: provider.to_string(),
                base_url: base_url.to_string(),
                ..AiConfig::default()
            })
        };
        assert_eq!(host("groq", "").as_deref(), Ok("api.groq.com"));
        assert_eq!(
            host("custom", "http://192.168.1.20:11434/v1").as_deref(),
            Ok("192.168.1.20")
        );
        assert!(host("jan", "").is_err(), "nothing leaves this machine");
        assert_eq!(
            host("custom", "http://api.example.com/v1"),
            Err(PolishError::EndpointNotAllowed.to_string())
        );
    }

    #[test]
    fn a_send_whose_work_died_says_so_in_words() {
        let stopped = format!("{ERR_COMMAND_STOPPED}: the command stopped (one private line)");
        assert_eq!(send_refusal(stopped), SEND_STOPPED);
        let refused = PolishError::ModelRequired.to_string();
        assert_eq!(send_refusal(refused.clone()), refused);
    }

    #[test]
    fn the_end_of_a_rewrite_says_when_the_model_did_not_finish() {
        let frame = |truncated| {
            serde_json::to_value(rewrite_frame("r-1", StreamEvent::Done { truncated }))
                .expect("the frame serializes")["payload"]
                .clone()
        };
        assert_eq!(
            frame(true),
            serde_json::json!({ "request_id": "r-1", "kind": "done", "truncated": true })
        );
        assert_eq!(
            frame(false),
            serde_json::json!({ "request_id": "r-1", "kind": "done" })
        );
    }

    #[test]
    fn the_table_is_answered_whole() {
        let rows =
            tauri::async_runtime::block_on(offered_table("ollama".to_string())).expect("the table");
        assert_eq!(
            rows,
            providers::offered_providers(crate::on_device::is_offered(), "ollama")
        );
        assert_eq!(
            rows.iter().any(|row| on_device::is_on_device(row.id)),
            crate::on_device::is_offered()
        );
        assert_eq!(rows[0].id, "ollama");
        let json = serde_json::to_string(&rows).expect("serialised");
        assert!(json.contains("\"group\":\"local\""), "{json}");
        assert!(json.contains("\"wire\":\"anthropic\""), "{json}");
    }

    #[test]
    fn a_configured_on_device_row_is_answered_on_any_machine() {
        let rows =
            tauri::async_runtime::block_on(offered_table("apple".to_string())).expect("the table");
        assert!(rows.iter().any(|row| on_device::is_on_device(row.id)));
    }
}
