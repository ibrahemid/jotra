//! The connection: one provider, its key, and the requests Rewrite, the model
//! picker and the connection check send to it.
//!
//! The *policy* — which actions exist, what prompts they produce, and which
//! endpoints may be contacted — lives in [`jotra_core::polish`] and
//! [`jotra_core::ai`]. This module is the *mechanism*: it resolves the
//! configured endpoint and key, streams a reply, reads model lists and knocks
//! on the local runtimes. The app shell's commands are wrappers over it.
//!
//! Privacy invariants enforced here:
//! - The endpoint guard ([`jotra_core::polish::is_endpoint_allowed`]) runs on
//!   every request against the parsed host, so a hand-edited `config.toml`
//!   pointing `http` at a remote host is rejected before any bytes leave.
//! - Consent precedes every request to a hosted endpoint, the reachability
//!   probe included: the probe carries the key, so it is gated by
//!   [`probe_gate`] exactly as a rewrite is gated by [`prepare_request`].
//! - A request to this machine or to a private address goes past the system
//!   proxy ([`jotra_core::polish::EndpointTarget::goes_direct`]), so its text
//!   and its key reach no other host.
//! - API keys never touch `config.toml`, the database, or disk ([`crate::keys`]).
//!   A key read back from the store is cached in memory for the session,
//!   because each keychain read can raise a system password prompt; that cache
//!   is process-local and dies with the process.
//! - Only lengths, status codes, a refusal's [`RejectCode`] word and the HTTP
//!   library's own line about a failed request, without its URL, are logged.
//!   Prompt text, response text, and keys never reach the logs or error
//!   strings shown to the user.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use futures_util::StreamExt;
use jotra_core::ai::models::{
    filter_openai_ids, parse_anthropic_page, parse_model_list, sort_ids, CatalogSource, ListFamily,
    ModelCatalog, ModelListError,
};
use jotra_core::ai::on_device::{self, OnDeviceAvailability, OnDeviceFailure};
use jotra_core::ai::providers;
use jotra_core::chat::{self, Provider, RejectCode};
use jotra_core::config::AiConfig;
use jotra_core::polish::{self, PolishAction, PolishError};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::keys::{
    compute_key_state, platform_key_store, resolve_held_key, resolve_key_from, resolve_stored_key,
};
pub use crate::keys::{AiKeyState, KeyStore, KeyStoreUnread, MemoryKeyStore};
use crate::poison::recover_poison;

/// Connect timeout: a local Ollama that is not running should fail fast.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a stream may go silent before it is given up.
///
/// The budget is silence between bytes, not the whole reply. A reply that
/// keeps arriving has no ceiling here: a small local model writing a long
/// answer is bounded by its token ceiling and by Stop, not by the clock. A
/// whole-request timeout ended exactly those replies at two minutes with
/// nothing to show for them (2026-09-17).
const READ_TIMEOUT: Duration = Duration::from_secs(120);

/// The answer to saving a key with nothing in it.
pub const EMPTY_KEY: &str = "The API key is empty.";
/// The answer to clearing a key the store would not delete.
const KEY_NOT_DELETED: &str = "The key store did not delete the API key.";

/// The state of a key only this session's memory holds.
const HELD_IN_MEMORY: AiKeyState = AiKeyState {
    is_set: true,
    memory_only: true,
};

/// Session-scoped state of the connection: the key store and its cache, the
/// rewrites in flight, and the model lists read this session.
pub struct AiState {
    /// Where keys are kept on this platform.
    store: Box<dyn KeyStore>,
    /// The turn to use the store, held for as long as it takes to answer, a
    /// password prompt included. A second reader waits here and then finds the
    /// first one's answer in the cache. Neither map below is held meanwhile,
    /// so what is already known is answered at once.
    store_turn: Mutex<()>,
    /// In-memory keys, keyed by provider id, used only when the store is
    /// unavailable, access was denied, or config.toml could not record a local
    /// provider's key. One here is newer than any the store holds. Never
    /// persisted.
    keys: Mutex<HashMap<String, String>>,
    /// What the store answered for a provider this session: `Some(key)` when
    /// one is stored, `None` when the lookup succeeded and found nothing.
    ///
    /// Every keychain read on macOS can raise a system password prompt, and an
    /// unsigned build gets a fresh prompt after each rebuild because the ACL is
    /// bound to the code signature. Answering "is a key set?" and "give me the
    /// key" from this cache keeps that to at most one prompt per session
    /// instead of one per rewrite. Invalidated whenever the store takes or
    /// deletes a key. Never persisted, never logged.
    key_cache: Mutex<HashMap<String, Option<String>>>,
    /// The turn to change a key ([`AiState::key_change`]).
    key_changes: Mutex<()>,
    /// The token that stops each in-flight stream, keyed by the frontend's
    /// request id.
    tasks: Mutex<HashMap<String, CancellationToken>>,
    /// The last list a provider answered for itself, keyed by provider id.
    ///
    /// Only a live list is kept: the table's suggestions are not the account's
    /// inventory and a send may not be refused against them. This is what lets
    /// a send be refused before a request is built, without the send reading
    /// the network itself. Never persisted.
    catalogs: Mutex<HashMap<String, ModelCatalog>>,
}

impl AiState {
    /// Session state backed by this platform's key store.
    pub fn new() -> Self {
        Self::with_store(platform_key_store())
    }

    /// Session state backed by `store`.
    pub fn with_store(store: Box<dyn KeyStore>) -> Self {
        Self {
            store,
            store_turn: Mutex::new(()),
            keys: Mutex::new(HashMap::new()),
            key_cache: Mutex::new(HashMap::new()),
            key_changes: Mutex::new(()),
            tasks: Mutex::new(HashMap::new()),
            catalogs: Mutex::new(HashMap::new()),
        }
    }

    /// Keeps a catalog the provider answered for itself. Anything else is
    /// dropped, so what a send is judged against is never a guess.
    pub fn remember_catalog(&self, catalog: ModelCatalog) {
        if catalog.source != CatalogSource::Live {
            return;
        }
        let mut catalogs = recover_poison(
            self.catalogs.lock(),
            "jotra_ai::connection::remember_catalog",
        );
        catalogs.insert(catalog.provider.clone(), catalog);
    }

    /// The live catalog held for a provider, if one was read this session.
    pub fn live_catalog(&self, provider: &str) -> Option<ModelCatalog> {
        recover_poison(self.catalogs.lock(), "jotra_ai::connection::live_catalog")
            .get(provider)
            .cloned()
    }

    /// The key stored for one account, from the store or from this session's
    /// memory. The account is the provider id, so the surface asking for it
    /// never reaches another provider's credential. `may_hold` is
    /// [`AiConfig::may_hold_key`]: without it the store is not asked.
    pub fn key(&self, account: &str, may_hold: bool) -> Option<String> {
        resolve_key(self, &self.memory_of(account), account, may_hold)
    }

    /// The key for one account from what this session already holds, without
    /// reading the store ([`resolve_held_key`]) or waiting for someone who
    /// does. `may_hold` is as in [`AiState::key`].
    pub fn held_key(
        &self,
        account: &str,
        may_hold: bool,
    ) -> Result<Option<String>, KeyStoreUnread> {
        let memory = recover_poison(self.keys.lock(), "jotra_ai::connection::held_key");
        let cache = recover_poison(self.key_cache.lock(), "jotra_ai::connection::held_key");
        let asks = asks_store(&memory, account, may_hold);
        resolve_held_key(&cache, &memory, account, asks)
    }

    /// Whether a key is stored for one account, and whether it is confined to
    /// this session's memory. `may_hold` is as in [`AiState::key`].
    pub fn key_state(&self, account: &str, may_hold: bool) -> AiKeyState {
        key_state(self, &self.memory_of(account), account, may_hold)
    }

    /// What memory holds for one account, copied so the map is free while the
    /// store answers.
    fn memory_of(&self, account: &str) -> HashMap<String, String> {
        recover_poison(self.keys.lock(), "jotra_ai::connection::memory_of")
            .get(account)
            .map(|key| HashMap::from([(account.to_string(), key.clone())]))
            .unwrap_or_default()
    }

    fn store_turn(&self) -> MutexGuard<'_, ()> {
        recover_poison(self.store_turn.lock(), "jotra_ai::connection::store_turn")
    }

    /// The turn to change a key. Held across the store and config.toml's
    /// record of it, so a save and a clear at once cannot leave one without
    /// the other.
    pub fn key_change(&self) -> MutexGuard<'_, ()> {
        recover_poison(self.key_changes.lock(), "jotra_ai::connection::key_change")
    }

    /// Stores a provider key. Prefers the store; when it refuses, or does not
    /// outlive the process, holds the key in memory for the session and reports
    /// that state. Never writes the key to disk and never returns it.
    pub fn set_key(&self, provider: &str, key: &str) -> Result<AiKeyState, String> {
        if key.is_empty() {
            return Err(EMPTY_KEY.to_string());
        }
        let _turn = self.store_turn();
        let stored = self.store.set(provider, key);
        let mut memory = recover_poison(self.keys.lock(), "jotra_ai::connection::set_key");
        match stored {
            Ok(()) => {
                invalidate_keychain_cache(self, provider);
                if self.store.is_persistent() {
                    memory.remove(provider);
                    return Ok(AiKeyState {
                        is_set: true,
                        memory_only: false,
                    });
                }
            }
            // `reason` is a store error; it never contains the key.
            Err(reason) => {
                tracing::warn!(error = %reason, "key store unavailable; holding key in memory for this session");
            }
        }
        memory.insert(provider.to_string(), key.to_string());
        Ok(HELD_IN_MEMORY)
    }

    /// Holds a key in memory for this session and leaves the store as it is:
    /// for a key the next launch would not know to ask the store for.
    pub fn hold_key(&self, provider: &str, key: &str) -> Result<AiKeyState, String> {
        if key.is_empty() {
            return Err(EMPTY_KEY.to_string());
        }
        recover_poison(self.keys.lock(), "jotra_ai::connection::hold_key")
            .insert(provider.to_string(), key.to_string());
        Ok(HELD_IN_MEMORY)
    }

    /// Removes a provider key from both the store and memory.
    ///
    /// The store is asked first. When it will not delete the key, the call
    /// fails and nothing is dropped, so the key still reads as set and can be
    /// cleared again. A key only this session holds goes either way.
    /// `may_hold` is as in [`AiState::key`].
    pub fn clear_key(&self, provider: &str, may_hold: bool) -> Result<AiKeyState, String> {
        let _turn = self.store_turn();
        let deleted = self.store.delete(provider);
        let mut memory = recover_poison(self.keys.lock(), "jotra_ai::connection::clear_key");
        if let Err(reason) = deleted {
            if !memory.contains_key(provider) || self.is_known_stored(provider, may_hold) {
                tracing::warn!(error = %reason, "the key store did not delete a key");
                return Err(KEY_NOT_DELETED.to_string());
            }
            tracing::debug!(error = %reason, "key store delete failed for a key held in memory");
        }
        memory.remove(provider);
        invalidate_keychain_cache(self, provider);
        Ok(AiKeyState {
            is_set: false,
            memory_only: false,
        })
    }

    /// Whether the store holds a key for `provider` as far as anything says,
    /// beside a newer one in memory: it answered one this session, or
    /// config.toml lists the local provider.
    fn is_known_stored(&self, provider: &str, may_hold: bool) -> bool {
        let cache = recover_poison(
            self.key_cache.lock(),
            "jotra_ai::connection::is_known_stored",
        );
        matches!(cache.get(provider), Some(Some(_))) || (may_hold && providers::is_local(provider))
    }

    /// Registers the token that stops a rewrite, before its task starts, so a
    /// stop that races the task can never miss it.
    pub fn track_rewrite(&self, request_id: &str, cancel: CancellationToken) {
        let mut tasks = recover_poison(self.tasks.lock(), "jotra_ai::connection::track_rewrite");
        tasks.insert(request_id.to_string(), cancel);
    }

    /// Forgets a rewrite whose task has ended.
    pub fn finish_rewrite(&self, request_id: &str) {
        let mut tasks = recover_poison(self.tasks.lock(), "jotra_ai::connection::finish_rewrite");
        tasks.remove(request_id);
    }

    /// Stops an in-flight rewrite, one still waiting for the host's first byte
    /// included.
    pub fn cancel_rewrite(&self, request_id: &str) {
        let tasks = recover_poison(self.tasks.lock(), "jotra_ai::connection::cancel_rewrite");
        if let Some(cancel) = tasks.get(request_id) {
            cancel.cancel();
        }
    }
}

impl Default for AiState {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether the store is asked for `account`. A key in memory is newer than the
/// store's, which would have replaced it there.
fn asks_store(memory: &HashMap<String, String>, account: &str, may_hold: bool) -> bool {
    may_hold && !memory.contains_key(account)
}

/// [`resolve_stored_key`] against this session's store, with a store failure
/// read as "nothing here" so the caller falls through to the memory map. An
/// answer the cache has needs no turn.
fn cached_store_get(
    ai: &AiState,
    memory: &HashMap<String, String>,
    account: &str,
    may_hold: bool,
) -> Option<String> {
    if !asks_store(memory, account, may_hold) {
        return None;
    }
    let known = recover_poison(
        ai.key_cache.lock(),
        "jotra_ai::connection::cached_store_get",
    )
    .get(account)
    .cloned();
    if let Some(answer) = known {
        return answer;
    }
    let _turn = ai.store_turn();
    match resolve_stored_key(ai.store.as_ref(), &ai.key_cache, account, may_hold) {
        Ok(found) => found,
        Err(reason) => {
            tracing::debug!(error = %reason, "key store read failed; falling back to memory");
            None
        }
    }
}

/// Drops the cached answer for an account, after the stored key changes.
fn invalidate_keychain_cache(ai: &AiState, account: &str) {
    let mut cache = recover_poison(
        ai.key_cache.lock(),
        "jotra_ai::connection::invalidate_keychain_cache",
    );
    cache.remove(account);
}

fn key_state(
    ai: &AiState,
    memory: &HashMap<String, String>,
    account: &str,
    may_hold: bool,
) -> AiKeyState {
    match cached_store_get(ai, memory, account, may_hold) {
        // A store that dies with the process is the session-only warning the
        // key row shows, whichever platform put us on one.
        Some(_) => AiKeyState {
            is_set: true,
            memory_only: !ai.store.is_persistent(),
        },
        None => compute_key_state(false, memory, account),
    }
}

fn resolve_key(
    ai: &AiState,
    memory: &HashMap<String, String>,
    account: &str,
    may_hold: bool,
) -> Option<String> {
    resolve_key_from(
        cached_store_get(ai, memory, account, may_hold),
        memory,
        account,
    )
}

/// What the UI needs to know about the configured endpoint before running a
/// rewrite: where it points, whether it needs consent, and whether it has one.
///
/// The frontend never parses the base URL itself — it renders this — so there
/// is exactly one host-resolution code path in the product.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AiEndpointState {
    /// Resolved host, or `None` when the base URL does not parse.
    pub host: Option<String>,
    /// Host with `:port` when the URL carries one; for display.
    pub host_port: Option<String>,
    /// The endpoint leaves this machine, so consent is required.
    pub is_hosted: bool,
    /// The host is an address on a private network: consent is required and a
    /// key is optional.
    pub is_private_network: bool,
    /// The scheme/host pair passes the outbound guard.
    pub is_allowed: bool,
    /// The send notice has been accepted for this exact host.
    pub is_consented: bool,
    /// Whether a key is stored for the current provider, and where it lives.
    pub key_state: AiKeyState,
    /// A request may carry the provider's key, whether or not one is stored
    /// ([`polish::EndpointTarget::takes_key`]).
    pub takes_key: bool,
    /// A request carries the stored key: one is set and the target takes it,
    /// which an https address on a private network and a local provider's own
    /// row do.
    pub sends_key: bool,
    /// The connection's provider id, so the UI names the row it is reporting.
    pub provider: String,
    /// The connection is Apple's on-device model: no address, no key, no
    /// consent. `host` is `None` and `is_allowed` false for it, because no
    /// request goes over the network.
    pub is_on_device: bool,
}

/// Whether answering "is a key set?" for this config has anything to ask. An
/// endpoint that never uses a key has nothing, and asking could raise a system
/// password prompt to compute a value nothing reads.
pub fn needs_key_lookup(cfg: &AiConfig) -> bool {
    polish::resolve_endpoint(&cfg.effective_base_url())
        .map(|target| target.takes_key(&cfg.provider))
        .unwrap_or(false)
}

/// The key a request to `target` carries: the one stored for `provider`, read
/// only when the target takes it ([`polish::EndpointTarget::takes_key`]).
pub(crate) fn stored_key_for(
    target: &polish::EndpointTarget,
    provider: &str,
    read_key: impl FnOnce(&str) -> Option<String>,
) -> Option<String> {
    if target.takes_key(provider) {
        read_key(provider)
    } else {
        None
    }
}

/// Builds the endpoint state for `cfg`. Pure over its key lookup so the
/// consent/key matrix is testable without a keychain.
pub fn endpoint_state_from(cfg: &AiConfig, key_state: AiKeyState) -> AiEndpointState {
    let provider = cfg.provider.clone();
    let is_on_device = on_device::is_on_device(&provider);
    match polish::resolve_endpoint(&cfg.effective_base_url()) {
        Ok(target) => AiEndpointState {
            is_consented: !target.is_hosted || is_consented(cfg, &target.host),
            takes_key: target.takes_key(&cfg.provider),
            sends_key: key_state.is_set && target.takes_key(&cfg.provider),
            host: Some(target.host),
            host_port: Some(target.host_port),
            is_hosted: target.is_hosted,
            is_private_network: target.is_private_network,
            is_allowed: target.is_allowed,
            key_state,
            provider,
            is_on_device,
        },
        Err(_) => AiEndpointState {
            host: None,
            host_port: None,
            is_hosted: false,
            is_private_network: false,
            is_allowed: false,
            is_consented: false,
            key_state,
            takes_key: false,
            sends_key: false,
            provider,
            is_on_device,
        },
    }
}

/// Everything a stream needs, resolved from config and validated. Building this
/// performs every pre-flight check, so the async task only does I/O.
#[derive(Clone, PartialEq)]
pub struct PreparedRequest {
    endpoint: String,
    /// The wire the endpoint speaks, which decides the headers and how a
    /// frame of the stream is read.
    provider: Provider,
    /// The provider row the request goes to, which a refusal is named by.
    provider_id: String,
    body: serde_json::Value,
    api_key: Option<String>,
    /// The host, which a failed request names.
    host: String,
    is_localhost: bool,
    /// The host is an address on a private network, which a failed request is
    /// worded by.
    is_private_network: bool,
    goes_direct: bool,
}

impl std::fmt::Debug for PreparedRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedRequest")
            .field("endpoint", &url_for_debug(&self.endpoint))
            .field("provider", &self.provider)
            .field("provider_id", &self.provider_id)
            .field("has_key", &self.api_key.is_some())
            .field("is_localhost", &self.is_localhost)
            .field("is_private_network", &self.is_private_network)
            .field("goes_direct", &self.goes_direct)
            .finish_non_exhaustive()
    }
}

/// `url` as a debug form shows it: the scheme, host and path, without the
/// userinfo, query or fragment that can carry a credential.
pub(crate) fn url_for_debug(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut parsed) => {
            if parsed.set_username("").is_err() || parsed.set_password(None).is_err() {
                return "<unprintable-url>".to_string();
            }
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.to_string()
        }
        Err(_) => "<unprintable-url>".to_string(),
    }
}

impl PreparedRequest {
    /// What this request says once it has failed
    /// ([`connection_error_message`]).
    fn failure(&self, err: &reqwest::Error, has_begun: bool) -> StreamEvent {
        StreamEvent::Error(connection_error_message(
            err,
            &self.host,
            self.is_localhost,
            self.is_private_network,
            has_begun,
        ))
    }

    /// Whether the request goes past the system proxy
    /// ([`polish::EndpointTarget::goes_direct`]), which is the client
    /// [`build_client_for`] is asked for.
    pub fn goes_direct(&self) -> bool {
        self.goes_direct
    }
}

/// Validates config + inputs and resolves the request. `lookup_key` maps a
/// provider id to its key (keychain or memory); it is consulted last, for a
/// hosted endpoint after consent and for a local provider, which sends the key
/// saved for it. A local provider and a private-network host take a key when
/// one is stored and go without one otherwise. Errors carry a plain,
/// secret-free message for the UI.
pub fn prepare_request(
    cfg: &AiConfig,
    action_id: &str,
    text: &str,
    custom_instruction: Option<String>,
    lookup_key: impl FnOnce(&str) -> Option<String>,
) -> Result<PreparedRequest, PolishError> {
    if !cfg.rewrite.enabled {
        return Err(PolishError::Disabled);
    }
    if on_device::is_on_device(&cfg.provider) {
        return Err(PolishError::OnDeviceProvider);
    }
    let action = PolishAction::parse(action_id, custom_instruction)?;
    prepare_action(cfg, &action, text, lookup_key)
}

/// [`prepare_request`] past its Rewrite switch: every check but that one, for
/// an action already parsed.
pub(crate) fn prepare_action(
    cfg: &AiConfig,
    action: &PolishAction,
    text: &str,
    lookup_key: impl FnOnce(&str) -> Option<String>,
) -> Result<PreparedRequest, PolishError> {
    if on_device::is_on_device(&cfg.provider) {
        return Err(PolishError::OnDeviceProvider);
    }

    let messages = polish::build_messages(action, text)?;

    // The one authority: the guard below and `ai_consent_host` resolve the host
    // through the same call, so the string checked here is always the string
    // recorded as consent.
    let base_url = cfg.effective_base_url();
    let target = polish::resolve_endpoint(&base_url)?;
    if !target.is_allowed {
        return Err(PolishError::EndpointNotAllowed);
    }

    if cfg.model.trim().is_empty() {
        return Err(PolishError::ModelRequired);
    }

    let api_key = if target.is_hosted {
        if !is_consented(cfg, &target.host) {
            return Err(PolishError::ConsentRequired {
                host: target.host.clone(),
            });
        }
        match stored_key_for(&target, &cfg.provider, lookup_key) {
            Some(k) => Some(k),
            None if target.needs_key() => {
                return Err(PolishError::ApiKeyRequired {
                    host: target.host.clone(),
                })
            }
            None => None,
        }
    } else {
        stored_key_for(&target, &cfg.provider, lookup_key)
    };

    let wire = cfg.wire();
    let provider = Provider::from_wire(wire);
    Ok(PreparedRequest {
        endpoint: chat::endpoint(provider, &base_url),
        provider,
        provider_id: cfg.provider.clone(),
        body: polish::build_request_body(
            wire,
            providers::body_rules(&target.host),
            &cfg.model,
            &messages,
        ),
        api_key,
        is_localhost: !target.is_hosted,
        is_private_network: target.is_private_network,
        goes_direct: target.goes_direct(),
        host: target.host,
    })
}

/// A rewrite for Apple's on-device model: the same instruction and text an
/// HTTP request carries, handed to the system framework instead.
#[derive(Debug, Clone, PartialEq)]
pub struct OnDeviceRequest {
    /// The instruction the action produces ([`polish::build_messages`]).
    pub instructions: String,
    /// The text to rewrite.
    pub prompt: String,
    /// The sampling temperature every rewrite uses.
    pub temperature: f64,
}

/// Validates config and inputs for an on-device rewrite. Nothing leaves the
/// machine, so there is no endpoint, consent or key to check; the bridge
/// reports whether the model can answer when the request starts.
pub fn prepare_on_device(
    cfg: &AiConfig,
    action_id: &str,
    text: &str,
    custom_instruction: Option<String>,
) -> Result<OnDeviceRequest, PolishError> {
    if !cfg.rewrite.enabled {
        return Err(PolishError::Disabled);
    }
    let action = PolishAction::parse(action_id, custom_instruction)?;
    prepare_on_device_action(&action, text)
}

/// [`prepare_on_device`] past its Rewrite switch, for an action already
/// parsed.
pub(crate) fn prepare_on_device_action(
    action: &PolishAction,
    text: &str,
) -> Result<OnDeviceRequest, PolishError> {
    let mut messages = polish::build_messages(action, text)?.into_iter();
    let (Some(system), Some(user)) = (messages.next(), messages.next()) else {
        return Err(PolishError::EmptyText);
    };
    Ok(OnDeviceRequest {
        instructions: system.content,
        prompt: user.content,
        temperature: f64::from(polish::POLISH_TEMPERATURE),
    })
}

/// One thing the on-device bridge reported for a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnDeviceEvent {
    /// The whole reply so far.
    Snapshot(String),
    /// The reply is complete.
    Done,
    /// The request ended with the failure the code names
    /// ([`OnDeviceFailure::from_code`]).
    Failed(i32),
}

/// Turns the bridge's events into the rewrite stream's events.
///
/// The framework sends the whole reply each time; the rewrite surface appends
/// pieces, so each snapshot is cut to what it adds
/// ([`on_device::snapshot_delta`]).
#[derive(Debug, Default)]
pub struct OnDeviceReply {
    sent: String,
}

impl OnDeviceReply {
    /// The stream event for one bridge event, or `None` when a snapshot adds
    /// nothing.
    pub fn event(&mut self, event: OnDeviceEvent) -> Option<StreamEvent> {
        match event {
            OnDeviceEvent::Snapshot(snapshot) => {
                let Some(added) = on_device::snapshot_delta(&self.sent, &snapshot) else {
                    tracing::warn!("the on-device reply changed text it had already sent");
                    return Some(StreamEvent::Error(OnDeviceFailure::Failed.to_string()));
                };
                if added.is_empty() {
                    return None;
                }
                let added = added.to_string();
                self.sent = snapshot;
                Some(StreamEvent::Chunk(added))
            }
            OnDeviceEvent::Done => Some(StreamEvent::Done { truncated: false }),
            OnDeviceEvent::Failed(code) => {
                let failure = OnDeviceFailure::from_code(code);
                tracing::warn!(reason = failure.as_str(), "on-device rewrite failed");
                Some(StreamEvent::Error(failure.to_string()))
            }
        }
    }
}

/// How long the on-device model may go without reporting before a rewrite is
/// given up: the same silence an HTTP stream is allowed ([`READ_TIMEOUT`]).
pub const ON_DEVICE_IDLE_TIMEOUT: Duration = READ_TIMEOUT;

/// The bridge's side of one on-device request: the events it reports, and the
/// way to stop it.
pub trait OnDeviceEvents {
    /// The next event, or `None` once the bridge has closed the stream.
    fn next(&mut self) -> impl std::future::Future<Output = Option<OnDeviceEvent>> + Send;
    /// Asks the bridge to end the request.
    fn stop(&self);
}

/// Streams one on-device rewrite into `on_event`: each piece, then the end or
/// a failure.
///
/// `cancel` stops the request wherever it is, and nothing further is emitted.
/// A bridge that reports nothing for `idle` is stopped and the rewrite ends
/// with [`OnDeviceFailure::Stalled`].
pub async fn stream_on_device<E: OnDeviceEvents>(
    events: &mut E,
    cancel: &CancellationToken,
    idle: Duration,
    mut on_event: impl FnMut(StreamEvent),
) {
    let mut reply = OnDeviceReply::default();
    loop {
        let next = cancel
            .run_until_cancelled(tokio::time::timeout(idle, events.next()))
            .await;
        // A stop that lands with an event is a stop: nothing follows it.
        let Some(next) = next.filter(|_| !cancel.is_cancelled()) else {
            events.stop();
            return;
        };
        let Ok(next) = next else {
            tracing::warn!(
                reason = OnDeviceFailure::Stalled.as_str(),
                "on-device rewrite failed"
            );
            events.stop();
            on_event(StreamEvent::Error(OnDeviceFailure::Stalled.to_string()));
            return;
        };
        let Some(event) = next else {
            // The bridge ended the stream without a reply or a reason, which
            // only a stop it did not hear about from here can do.
            on_event(StreamEvent::Error(OnDeviceFailure::Failed.to_string()));
            return;
        };
        let last = !matches!(event, OnDeviceEvent::Snapshot(_));
        if let Some(stream_event) = reply.event(event) {
            let failed = matches!(stream_event, StreamEvent::Error(_));
            on_event(stream_event);
            if failed {
                events.stop();
                return;
            }
        }
        if last {
            return;
        }
    }
}

/// The connection status of the on-device row, from what the system reports.
/// Nothing is sent to find out.
pub fn on_device_status(availability: OnDeviceAvailability) -> AiConnectionStatus {
    match availability {
        OnDeviceAvailability::Available => AiConnectionStatus::new(true, None, "ok", String::new()),
        other => AiConnectionStatus::new(
            false,
            None,
            "on_device_unavailable",
            other.as_str().to_string(),
        ),
    }
}

/// Whether the send notice was accepted for `host`. Membership is exact: a
/// consent given for one provider never covers another.
pub fn is_consented(cfg: &AiConfig, host: &str) -> bool {
    cfg.consented_hosts.iter().any(|h| h == host)
}

/// One thing that happens during a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    Chunk(String),
    /// The reply ended. `truncated` says the model did not finish it, so what
    /// arrived is the start of a text and never stands in for the whole.
    Done {
        truncated: bool,
    },
    Error(String),
}

/// One parsed SSE `data:` line.
enum SseLine {
    Chunk(String),
    Done {
        truncated: bool,
    },
    /// The model said the reply is whole; the end of the stream follows.
    Stopped,
    /// The server reported a failure mid-stream. Carries nothing it wrote: an
    /// error frame's fields are response text, which can quote the request.
    Failed,
    Ignore,
}

/// What a rewrite says when the server ends the stream with an error frame.
const STREAM_FAILED: &str = "The model server ended the reply.";

/// Parses a single already-trimmed SSE line.
///
/// The grammar is [`jotra_core::chat::parse_delta`]'s: the rewrite stream and
/// the chat pane read the same frames on either wire, so there is one answer
/// to what a line means rather than two that can drift.
fn parse_sse_line(provider: Provider, line: &str) -> SseLine {
    match chat::parse_delta(provider, line) {
        jotra_core::chat::Delta::Text(content) => SseLine::Chunk(content),
        jotra_core::chat::Delta::Done => SseLine::Done { truncated: false },
        jotra_core::chat::Delta::Truncated => SseLine::Done { truncated: true },
        jotra_core::chat::Delta::Stopped => SseLine::Stopped,
        jotra_core::chat::Delta::Failed => SseLine::Failed,
        jotra_core::chat::Delta::Ignore => SseLine::Ignore,
    }
}

/// The longest line a stream may hold before it is given up.
///
/// A frame is a few hundred bytes, so this is room for any real one and the
/// bound on what a host that never ends a line can make Jotra keep.
pub(crate) const MAX_SSE_LINE_BYTES: usize = 1024 * 1024;

/// What a stream says when its host sent a line past [`MAX_SSE_LINE_BYTES`].
pub(crate) const LINE_TOO_LONG: &str = "The reply could not be read.";

/// A stream sent a line longer than [`MAX_SSE_LINE_BYTES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LineTooLong;

/// The complete lines of a byte stream, as its chunks arrive.
///
/// Splitting on `\n` is UTF-8-safe because a newline never appears inside a
/// multibyte sequence, so a chunk boundary mid-character cannot corrupt a
/// decoded line. Each byte is scanned once: `scanned` is how much of the held
/// partial line is already known to hold no newline, and the lines a chunk
/// completes leave the buffer in one move.
#[derive(Debug, Default)]
pub(crate) struct SseLines {
    pending: Vec<u8>,
    scanned: usize,
}

impl SseLines {
    /// Takes one chunk and hands back every line it completed, trimmed.
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<Vec<String>, LineTooLong> {
        self.pending.extend_from_slice(chunk);
        let mut lines = Vec::new();
        let mut start = 0;
        let mut from = self.scanned;
        while let Some(offset) = self.pending[from..].iter().position(|&byte| byte == b'\n') {
            let end = from + offset;
            if end - start > MAX_SSE_LINE_BYTES {
                return Err(LineTooLong);
            }
            lines.push(
                String::from_utf8_lossy(&self.pending[start..end])
                    .trim()
                    .to_string(),
            );
            start = end + 1;
            from = start;
        }
        self.pending.drain(..start);
        self.scanned = self.pending.len();
        if self.pending.len() > MAX_SSE_LINE_BYTES {
            return Err(LineTooLong);
        }
        Ok(lines)
    }
}

/// Sends the request and streams the response, invoking `on_event` for each
/// delta, the terminal `Done`, or an `Error`.
///
/// `cancel` is raced against the send, the refusal body and every chunk, so a
/// stop ends the request wherever it is waiting, a host that has not answered
/// yet included, and nothing further is emitted.
pub async fn run_rewrite_stream(
    client: &reqwest::Client,
    prepared: &PreparedRequest,
    cancel: &CancellationToken,
    mut on_event: impl FnMut(StreamEvent),
) {
    let mut builder = client.post(&prepared.endpoint).json(&prepared.body);
    builder = match (&prepared.api_key, prepared.provider) {
        // The Messages API takes the key in its own header and requires the
        // version it is being called against.
        (Some(key), Provider::Anthropic) => builder
            .header("x-api-key", key)
            .header("anthropic-version", chat::ANTHROPIC_VERSION),
        (Some(key), Provider::OpenAiCompatible) => builder.bearer_auth(key),
        (None, Provider::Anthropic) => builder.header("anthropic-version", chat::ANTHROPIC_VERSION),
        (None, Provider::OpenAiCompatible) => builder,
    };

    let sent = tokio::select! {
        biased;
        () = cancel.cancelled() => return,
        sent = builder.send() => sent,
    };
    let response = match sent {
        Ok(resp) => resp,
        Err(err) => {
            on_event(prepared.failure(&err, false));
            return;
        }
    };

    let status = response.status();
    if !status.is_success() {
        let code = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            code = reject_code_of(response) => code,
        };
        tracing::warn!(
            status = status.as_u16(),
            code = code.map(RejectCode::as_str).unwrap_or("none"),
            "rewrite request rejected"
        );
        on_event(StreamEvent::Error(chat::reject_sentence(
            &prepared.provider_id,
            status.as_u16(),
            code,
        )));
        return;
    }

    let mut stream = response.bytes_stream();
    let mut lines = SseLines::default();
    let mut has_begun = false;
    let mut is_whole = false;
    loop {
        let item = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            item = stream.next() => item,
        };
        let Some(item) = item else { break };
        let bytes = match item {
            Ok(b) => b,
            Err(err) => {
                on_event(prepared.failure(&err, has_begun));
                return;
            }
        };
        has_begun = true;
        let complete = match lines.push(&bytes) {
            Ok(complete) => complete,
            Err(LineTooLong) => {
                tracing::warn!(
                    cap = MAX_SSE_LINE_BYTES,
                    "the model server sent a line past the cap"
                );
                on_event(StreamEvent::Error(LINE_TOO_LONG.to_string()));
                return;
            }
        };
        for line in complete {
            match parse_sse_line(prepared.provider, &line) {
                SseLine::Chunk(content) => on_event(StreamEvent::Chunk(content)),
                SseLine::Done { truncated } => {
                    on_event(StreamEvent::Done { truncated });
                    return;
                }
                SseLine::Stopped => is_whole = true,
                // Ending as Done would hand back an empty rewrite that reads
                // as a model with nothing to say.
                SseLine::Failed => {
                    tracing::warn!("the model server ended the stream with an error frame");
                    on_event(StreamEvent::Error(STREAM_FAILED.to_string()));
                    return;
                }
                SseLine::Ignore => {}
            }
        }
    }

    if cancel.is_cancelled() {
        return;
    }
    // The server closed without marking the end. Its last word on whether the
    // model was finished is all there is to go by.
    on_event(StreamEvent::Done {
        truncated: !is_whole,
    });
}

/// How much of a refusal body is read before the rest is dropped.
///
/// An envelope is a few hundred bytes; this is the ceiling on what a host can
/// make Jotra hold while looking for a reason [`RejectCode`] names.
const MAX_REJECT_BODY_BYTES: usize = 8 * 1024;

/// The reason a refusal names, when it names one on the allowlist.
///
/// The body is read here and nowhere else, is bounded, and leaves this
/// function only as a [`RejectCode`]. Chat and Rewrite both read a refusal
/// through it, so one host's refusal reads the same in either.
pub(crate) async fn reject_code_of(response: reqwest::Response) -> Option<RejectCode> {
    let mut stream = response.bytes_stream();
    let mut body: Vec<u8> = Vec::new();
    while let Some(Ok(bytes)) = stream.next().await {
        body.extend_from_slice(&bytes);
        if body.len() >= MAX_REJECT_BODY_BYTES {
            body.truncate(MAX_REJECT_BODY_BYTES);
            break;
        }
    }
    chat::parse_reject_code(&String::from_utf8_lossy(&body))
}

/// What a request to `host` says once it has failed, hinting at a stopped
/// server when the target was loopback or an address on a private network.
/// `has_begun` tells a reply that was cut from one that never came. The
/// library's own line goes to the log and never into the message.
pub(crate) fn connection_error_message(
    err: &reqwest::Error,
    host: &str,
    is_localhost: bool,
    is_private_network: bool,
    has_begun: bool,
) -> String {
    tracing::warn!(
        host,
        connect = err.is_connect(),
        timeout = err.is_timeout(),
        error = %sanitize_ai_error(&err.to_string()),
        "a request to the model server failed"
    );
    if err.is_connect() {
        if is_localhost {
            return "Could not reach the local model server. Is Ollama running?".to_string();
        }
        if is_private_network {
            return PRIVATE_SERVER_UNREACHABLE.to_string();
        }
        return format!("Could not reach {host}.");
    }
    if err.is_timeout() && !has_begun {
        return format!("{host} did not answer.");
    }
    format!("The connection to {host} was lost before the reply ended.")
}

/// What a request to an address on a private network says when nothing
/// answered there.
pub(crate) const PRIVATE_SERVER_UNREACHABLE: &str =
    "Could not reach the model server on your network. Is it running?";

/// Redacts any URL from an error string so a configured endpoint (which may
/// carry a token in a query) never reaches logs or the UI. Mirrors the update
/// path's redaction; falls back to a generic message when nothing is left.
pub(crate) fn sanitize_ai_error(raw: &str) -> String {
    const REDACTED: &str = "<redacted-url>";
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while !rest.is_empty() {
        if rest.starts_with("http://") || rest.starts_with("https://") {
            out.push_str(REDACTED);
            let end = rest
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '(' | ')' | '"' | '\'' | '<' | '>' | ',')
                })
                .unwrap_or(rest.len());
            rest = &rest[end..];
        } else {
            let mut chars = rest.chars();
            let c = chars.next().expect("rest is non-empty");
            out.push(c);
            rest = chars.as_str();
        }
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        "Rewrite failed.".to_string()
    } else {
        collapsed
    }
}

/// Installs the `ring` rustls provider as the process default if none is set.
/// Mirrors tauri-plugin-updater's guard so the two never double-install, and
/// guarantees a provider exists even when no update check has run yet — a
/// `rustls-no-provider` client panics at construction without one.
pub fn ensure_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        #[expect(
            deprecated,
            reason = "ring is the one provider deny.toml lets the app link"
        )]
        let provider = rustls::crypto::ring::default_provider();
        let _ = provider.install_default();
    }
}

/// Builds the rewrite HTTP client. Installs the crypto provider first (a
/// `rustls-no-provider` client panics at construction otherwise). Redirects are
/// refused: following a 3xx would re-send the request body (the user's text) to
/// the `Location` host, escaping the endpoint guard, so a 3xx surfaces as an
/// error status instead.
pub fn build_client() -> Result<reqwest::Client, String> {
    build_client_with(CONNECT_TIMEOUT, READ_TIMEOUT)
}

/// [`build_client`] with its two budgets chosen by the caller.
///
/// There is no whole-request timeout: `read` is the longest the stream may
/// go quiet, and each byte that arrives starts it again.
pub fn build_client_with(connect: Duration, read: Duration) -> Result<reqwest::Client, String> {
    client_builder(false)
        .connect_timeout(connect)
        .read_timeout(read)
        .build()
        .map_err(|e| sanitize_ai_error(&e.to_string()))
}

/// [`build_client`] for a request that does or does not go past the system
/// proxy ([`polish::EndpointTarget::goes_direct`]). One to this machine or to a
/// private address does: over http its text and its key are unencrypted, and a
/// proxy would carry them to a host other than the one the person chose.
pub fn build_client_for(direct: bool) -> Result<reqwest::Client, String> {
    client_builder(direct)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .build()
        .map_err(|e| sanitize_ai_error(&e.to_string()))
}

/// The settings every request client shares: the crypto provider installed,
/// redirects refused, and no proxy when `direct`.
fn client_builder(direct: bool) -> reqwest::ClientBuilder {
    ensure_crypto_provider();
    let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    if direct {
        builder.no_proxy()
    } else {
        builder
    }
}

/// Budget for the connection probe: each request's connect and overall time,
/// and the whole list it reads.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Budget for one model list, every page of it included.
const MODEL_LIST_TIMEOUT: Duration = Duration::from_secs(5);
/// Budget for one knock on a local runtime's port.
const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// Upper bound on model ids returned to the UI, so a provider with a huge
/// catalogue never floods the picker.
const MODEL_LIST_CAP: usize = 200;

/// Outcome of probing the configured endpoint's `/models`. `kind` is a machine
/// category the frontend maps to a message; `detail` is a sanitized fragment
/// (host:port or a status code), never a response body.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AiConnectionStatus {
    /// An HTTP response was received (any status).
    pub reachable: bool,
    /// Whether the configured model appears in the server's model list; `None`
    /// when that list is unavailable (auth/non-2xx/unparsable) or no model is
    /// configured.
    pub model_listed: Option<bool>,
    /// One of `ok`, `model_missing`, `unauthorized`, `key_required`,
    /// `key_withheld`, `server_error`, `refused`, `timeout`, `error`,
    /// `invalid_url` or `consent_required`. The last two are decided before any
    /// request is made, and so is `key_required` for a provider that cannot go
    /// without a key.
    pub kind: String,
    /// Sanitized fragment: host:port, a status code, or empty.
    pub detail: String,
    /// Model ids the endpoint advertises (sorted, deduped, capped). Empty unless
    /// a 2xx `/models` response was parsed. These are ids only — no other body
    /// content is read.
    pub models: Vec<String>,
}

impl AiConnectionStatus {
    fn new(reachable: bool, model_listed: Option<bool>, kind: &str, detail: String) -> Self {
        Self {
            reachable,
            model_listed,
            kind: kind.to_string(),
            detail,
            models: Vec::new(),
        }
    }

    fn with_models(mut self, models: Vec<String>) -> Self {
        self.models = models;
        self
    }
}

/// Whether `model` is among `ids`. `None` when `model` is empty or `ids` is
/// empty (the list is unusable for the decision).
fn model_listed_among(ids: &[String], model: &str) -> Option<bool> {
    if model.trim().is_empty() || ids.is_empty() {
        return None;
    }
    Some(ids.iter().any(|id| id == model))
}

/// Builds a client on one time budget. Redirects are refused everywhere for
/// the reason [`build_client`] gives: a 3xx would re-send to the `Location`
/// host, escaping the endpoint guard.
fn build_http_client(budget: Duration, direct: bool) -> Result<reqwest::Client, String> {
    client_builder(direct)
        .connect_timeout(budget)
        .timeout(budget)
        .build()
        .map_err(|e| sanitize_ai_error(&e.to_string()))
}

/// Builds the connection-check client (3s connect + overall). `direct` goes
/// past the system proxy ([`build_client_for`]).
fn build_probe_client(direct: bool) -> Result<reqwest::Client, String> {
    build_http_client(PROBE_TIMEOUT, direct)
}

/// A transport failure, free of the HTTP client's types so what it means for a
/// model list is decided by a function a test can call with no network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransportFailure {
    /// The request ran out of time.
    Timeout,
    /// The address could not be reached: no route, no name, nothing listening.
    Connect,
    /// Anything else the client refused to do.
    Other,
}

fn transport_failure(err: &reqwest::Error) -> TransportFailure {
    if err.is_timeout() {
        TransportFailure::Timeout
    } else if err.is_connect() || err.is_request() {
        TransportFailure::Connect
    } else {
        TransportFailure::Other
    }
}

/// What a transport failure means for a model list.
fn list_error_for(failure: TransportFailure) -> ModelListError {
    match failure {
        TransportFailure::Timeout => ModelListError::Timeout,
        TransportFailure::Connect | TransportFailure::Other => ModelListError::Unreachable,
    }
}

/// What an HTTP status means for a model list, or `None` when it is a success.
fn list_error_for_status(code: u16) -> Option<ModelListError> {
    match code {
        200..=299 => None,
        401 | 403 => Some(ModelListError::Unauthorized),
        other => Some(ModelListError::Status { code: other }),
    }
}

/// The word a failed list is logged under. Never the provider's own text.
fn list_error_kind(error: &ModelListError) -> &'static str {
    match error {
        ModelListError::Unreachable => "unreachable",
        ModelListError::Timeout => "timeout",
        ModelListError::Unauthorized => "unauthorized",
        ModelListError::KeyRequired => "key_required",
        ModelListError::KeyWithheld => "key_withheld",
        ModelListError::Status { .. } => "status",
        ModelListError::Malformed => "malformed",
        ModelListError::ConsentRequired => "consent_required",
    }
}

/// One request for a model list, allowed and holding its key.
struct ListRequest {
    provider: String,
    url: String,
    /// The host the list is read from, for the log line.
    host: String,
    api_key: Option<String>,
    /// The address takes the provider's key, whether or not one is saved.
    takes_key: bool,
    goes_direct: bool,
}

impl ListRequest {
    /// The request for `cfg`'s list at `targets`.
    fn new(cfg: &AiConfig, targets: ListTargets, api_key: Option<String>) -> Self {
        Self {
            provider: cfg.provider.clone(),
            takes_key: targets.list.takes_key(&cfg.provider),
            goes_direct: targets.list.goes_direct(),
            host: targets.list.host,
            url: targets.list_url,
            api_key,
        }
    }

    /// What a 401 or 403 says of this request: its key is wrong, it had none
    /// and could have, or the address asks for one it is never sent.
    fn refusal(&self) -> ModelListError {
        match self.api_key {
            Some(_) => ModelListError::Unauthorized,
            None if self.takes_key => ModelListError::KeyRequired,
            None => ModelListError::KeyWithheld,
        }
    }
}

/// How many ids one page asks for.
const LIST_PAGE_SIZE: u32 = 1000;

/// How many pages of a cursor-paginated list are followed before the rest is
/// left unread. A provider that answers an endless cursor cannot hang the
/// picker.
const MAX_LIST_PAGES: usize = 20;

/// The URL of one page of a model list.
///
/// Gemini's native list takes the key in the query, which is the reason no
/// error or log line in this module may ever carry a URL.
fn list_page_url(
    family: ListFamily,
    list_url: &str,
    api_key: Option<&str>,
    cursor: Option<&str>,
) -> Result<String, ModelListError> {
    if !matches!(family, ListFamily::Anthropic | ListFamily::Gemini) {
        return Ok(list_url.to_string());
    }
    let mut url = url::Url::parse(list_url).map_err(|_| ModelListError::Unreachable)?;
    {
        let mut query = url.query_pairs_mut();
        match family {
            ListFamily::Anthropic => {
                query.append_pair("limit", &LIST_PAGE_SIZE.to_string());
                if let Some(cursor) = cursor {
                    query.append_pair("after_id", cursor);
                }
            }
            _ => {
                query.append_pair("pageSize", &LIST_PAGE_SIZE.to_string());
                if let Some(key) = api_key {
                    query.append_pair("key", key);
                }
                if let Some(cursor) = cursor {
                    query.append_pair("pageToken", cursor);
                }
            }
        }
    }
    Ok(url.to_string())
}

/// Reads one page of a model list. Only the ids are taken from the body.
async fn fetch_list_page(
    client: &reqwest::Client,
    family: ListFamily,
    url: &str,
    api_key: Option<&str>,
) -> Result<String, ModelListError> {
    let mut request = client.get(url);
    request = match (family, api_key) {
        (ListFamily::Anthropic, key) => {
            let request = request.header("anthropic-version", chat::ANTHROPIC_VERSION);
            match key {
                Some(key) => request.header("x-api-key", key),
                None => request,
            }
        }
        // Gemini's key rides the query, so no header is added here.
        (ListFamily::Gemini, _) => request,
        (_, Some(key)) => request.bearer_auth(key),
        (_, None) => request,
    };

    let response = request
        .send()
        .await
        .map_err(|error| list_error_for(transport_failure(&error)))?;
    if let Some(error) = list_error_for_status(response.status().as_u16()) {
        return Err(error);
    }
    response.text().await.map_err(|_| ModelListError::Malformed)
}

/// One page of a list: its ids, and the cursor the next page is asked for
/// with. Only the two paginated families answer a cursor.
fn parse_list_page(
    family: ListFamily,
    body: &str,
) -> Result<(Vec<String>, Option<String>), ModelListError> {
    match family {
        ListFamily::Anthropic => {
            let page = parse_anthropic_page(body)?;
            Ok((page.ids, page.next_cursor))
        }
        ListFamily::Gemini => Ok((
            parse_model_list(ListFamily::Gemini, body)?,
            next_page_token(body),
        )),
        other => Ok((parse_model_list(other, body)?, None)),
    }
}

/// Gemini's cursor, which its list carries beside the models.
fn next_page_token(body: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get("nextPageToken")
        .and_then(|token| token.as_str())
        .filter(|token| !token.is_empty())
        .map(String::from)
}

/// Follows a list to its end, page by page.
///
/// The page fetcher is a parameter so the driver is exercised over recorded
/// bodies without a network, and so one implementation serves every family:
/// the families that answer no cursor stop after one page.
async fn collect_list_pages<F, Fut>(
    family: ListFamily,
    mut fetch_page: F,
) -> Result<Vec<String>, ModelListError>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<String, ModelListError>>,
{
    let mut ids: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_LIST_PAGES {
        let body = fetch_page(cursor.take()).await?;
        let (page, next) = parse_list_page(family, &body)?;
        ids.extend(page);
        match next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    let mut ids = sort_ids(ids);
    ids.dedup();
    Ok(ids)
}

/// The model ids a provider advertises, in the order the picker shows them.
///
/// `budget` is the whole list's, every page of it included, so a slow host is
/// given up on once rather than once per page. OpenAI's own catalogue is
/// filtered to what can answer a chat request; every other family is shown
/// whole, because the same words appear in ids that do answer one elsewhere.
async fn fetch_model_ids(
    client: &reqwest::Client,
    request: &ListRequest,
    budget: Duration,
) -> Result<Vec<String>, ModelListError> {
    let family = ListFamily::for_provider(&request.provider);
    let api_key = request.api_key.as_deref();
    let pages = collect_list_pages(family, |cursor| async move {
        let url = list_page_url(family, &request.url, api_key, cursor.as_deref())?;
        fetch_list_page(client, family, &url, api_key).await
    });
    let ids = tokio::time::timeout(budget, pages)
        .await
        .map_err(|_| ModelListError::Timeout)?
        .map_err(|error| match error {
            ModelListError::Unauthorized => request.refusal(),
            other => other,
        })?;
    Ok(match request.provider.as_str() {
        "openai" => filter_openai_ids(ids),
        _ => ids,
    })
}

/// Where one model list request is allowed to go.
#[derive(Debug)]
struct ListTargets {
    /// The resolved list endpoint, which decides whether a key is read.
    list: polish::EndpointTarget,
    /// The URL the request is made against.
    list_url: String,
}

/// Whether the model list may be read at all, and from where.
///
/// The list carries the key, so it is a send under ADR-031 rule 2.2 and waits
/// for Allow exactly as a rewrite does. Both the base URL and the list URL go
/// through the endpoint guard and the consent check, because the two differ on
/// one row and a hand-typed base is reachable from both. This is the only
/// place the list URL is produced, so no caller can reach the network around
/// the gate.
fn list_gate(cfg: &AiConfig) -> Result<ListTargets, ModelListError> {
    let base_url = cfg.effective_base_url();
    let base = allowed_target(&base_url)?;
    let list_url =
        providers::models_url_for(&cfg.provider, &base_url).ok_or(ModelListError::Unreachable)?;
    let list = allowed_target(&list_url)?;

    for reached in [&base, &list] {
        if reached.is_hosted && !is_consented(cfg, &reached.host) {
            return Err(ModelListError::ConsentRequired);
        }
    }

    Ok(ListTargets { list, list_url })
}

/// The gate, then the key, in that order.
///
/// Reading a key can raise a system password prompt and puts a credential in
/// memory, so a list that will not be sent must never reach one: `read_key` is
/// called only once [`list_gate`] has allowed the request.
fn gated_list_key<F>(
    cfg: &AiConfig,
    read_key: F,
) -> Result<(ListTargets, Option<String>), ModelListError>
where
    F: FnOnce(&str) -> Option<String>,
{
    let targets = list_gate(cfg)?;
    let api_key = stored_key_for(&targets.list, &cfg.provider, read_key);
    Ok((targets, api_key))
}

/// The catalog for a provider, from what its list answered.
///
/// A failure is not an empty answer: the table's suggestions take over and the
/// reason travels with them, so the picker offers something and the panel can
/// still say why the account's own list is missing.
fn catalog_for(provider: &str, listed: Result<Vec<String>, ModelListError>) -> ModelCatalog {
    match listed {
        Ok(ids) => ModelCatalog::live(provider, ids),
        Err(error) => ModelCatalog::fallback(provider, error),
    }
}

/// Resolves a URL the guard allows, or says nothing answered there.
fn allowed_target(url: &str) -> Result<polish::EndpointTarget, ModelListError> {
    match polish::resolve_endpoint(url) {
        Ok(target) if target.is_allowed => Ok(target),
        _ => Err(ModelListError::Unreachable),
    }
}

/// Whether each local runtime answered. The fields are the provider ids of
/// the local rows, so the frontend reads a row's answer by its id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LocalProbe {
    /// Ollama answered on its own port.
    pub ollama: bool,
    /// LM Studio answered on its own port.
    pub lmstudio: bool,
    /// llama.cpp's server answered on its own port.
    pub llamacpp: bool,
    /// Jan's local API server answered on its own port.
    pub jan: bool,
}

/// Where the probe knocks for each local runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalProbeUrls<'a> {
    /// Ollama's native tag list: it names what is installed without a key.
    pub ollama: &'a str,
    /// LM Studio's OpenAI-compatible model list, which also needs no key.
    pub lmstudio: &'a str,
    /// llama.cpp's `llama-server` model list.
    pub llamacpp: &'a str,
    /// Jan's local API server model list.
    pub jan: &'a str,
}

impl LocalProbeUrls<'static> {
    /// Each runtime's own port on this machine.
    pub const DEFAULT: Self = Self {
        ollama: "http://127.0.0.1:11434/api/tags",
        lmstudio: "http://127.0.0.1:1234/v1/models",
        llamacpp: "http://127.0.0.1:8080/v1/models",
        jan: "http://127.0.0.1:1337/v1/models",
    };
}

/// Builds the client the loopback knock uses: no proxy, no key, and no header
/// beyond what the client insists on sending. A loopback request carrying
/// neither a credential nor note text is not a destination (ADR-040 section 4).
fn build_local_probe_client() -> Result<reqwest::Client, String> {
    ensure_crypto_provider();
    reqwest::Client::builder()
        .connect_timeout(LOCAL_PROBE_TIMEOUT)
        .timeout(LOCAL_PROBE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .user_agent("")
        .build()
        .map_err(|e| sanitize_ai_error(&e.to_string()))
}

/// Whether something answered at `url`. Any 2xx is "running", and so is a
/// refusal of the keyless knock: a server set to require its own key is
/// running. The body is not read.
async fn knock(client: &reqwest::Client, url: &str) -> bool {
    match client.get(url).send().await {
        Ok(response) => matches!(
            list_error_for_status(response.status().as_u16()),
            None | Some(ModelListError::Unauthorized)
        ),
        Err(_) => false,
    }
}

/// Knocks on every address at once. Taken as an argument so the knock is
/// driven against sockets a test owns.
pub async fn probe_local_at(urls: LocalProbeUrls<'_>) -> LocalProbe {
    let Ok(client) = build_local_probe_client() else {
        return LocalProbe {
            ollama: false,
            lmstudio: false,
            llamacpp: false,
            jan: false,
        };
    };
    let (ollama, lmstudio, llamacpp, jan) = futures_util::future::join4(
        knock(&client, urls.ollama),
        knock(&client, urls.lmstudio),
        knock(&client, urls.llamacpp),
        knock(&client, urls.jan),
    )
    .await;
    LocalProbe {
        ollama,
        lmstudio,
        llamacpp,
        jan,
    }
}

/// What a failed list is as a connection status. The provider's own words are
/// not among the fields: `detail` is the host, or a status code.
fn check_status_for(error: &ModelListError, host_port: &str) -> AiConnectionStatus {
    match error {
        ModelListError::Timeout => {
            AiConnectionStatus::new(false, None, "timeout", host_port.to_string())
        }
        ModelListError::Unreachable => {
            AiConnectionStatus::new(false, None, "refused", host_port.to_string())
        }
        ModelListError::Unauthorized => {
            AiConnectionStatus::new(true, None, "unauthorized", host_port.to_string())
        }
        ModelListError::KeyRequired => {
            AiConnectionStatus::new(true, None, "key_required", host_port.to_string())
        }
        ModelListError::KeyWithheld => {
            AiConnectionStatus::new(true, None, "key_withheld", host_port.to_string())
        }
        ModelListError::Status { code } => {
            AiConnectionStatus::new(true, None, "server_error", code.to_string())
        }
        ModelListError::Malformed => {
            AiConnectionStatus::new(true, None, "error", host_port.to_string())
        }
        ModelListError::ConsentRequired => {
            AiConnectionStatus::new(false, None, "consent_required", host_port.to_string())
        }
    }
}

/// Reads the connection's model list and answers what it says about the
/// configured model. The list is the same one [`PreparedCatalog::read`] reads,
/// so the check cannot pass against a request the picker never makes.
async fn run_connection_check(
    client: &reqwest::Client,
    request: &ListRequest,
    model: &str,
    chat_model: &str,
    host_port: &str,
) -> AiConnectionStatus {
    let mut ids = match fetch_model_ids(client, request, PROBE_TIMEOUT).await {
        Ok(ids) => ids,
        Err(error) => return check_status_for(&error, host_port),
    };
    ids.truncate(MODEL_LIST_CAP);

    // Both models the connection can send under, in the order a person reads
    // them. A check that passed on the rewrite model while the pane sent
    // another id is a check that answers about a request nobody makes.
    let missing = [model, chat_model]
        .into_iter()
        .find(|id| model_listed_among(&ids, id) == Some(false));
    let status = match missing {
        Some(id) => AiConnectionStatus::new(true, Some(false), "model_missing", id.to_string()),
        None => AiConnectionStatus::new(true, model_listed_among(&ids, model), "ok", String::new()),
    };
    status.with_models(ids)
}

/// Whether the probe may contact `target`.
///
/// The probe carries the API key, so it is a request to the provider like any
/// other and passes the gate [`prepare_request`] applies before text is sent:
/// the host must be consented to. The connection is checked from the settings
/// section whether or not either feature is switched on, so no feature switch
/// is read here. A local endpoint reaches nobody and stays ungated.
fn probe_gate(cfg: &AiConfig, target: &polish::EndpointTarget) -> Result<(), PolishError> {
    if !target.is_hosted {
        return Ok(());
    }
    if !is_consented(cfg, &target.host) {
        return Err(PolishError::ConsentRequired {
            host: target.host.clone(),
        });
    }
    Ok(())
}

/// The status for a probe that was never sent. `detail` is the bare host: it
/// names the consent key the user would be granting, not the probe target.
///
/// The `kind` strings are the frontend's contract — it renders these as a
/// pre-request state rather than as a connection failure.
fn blocked_probe_status(err: &PolishError, host: &str) -> AiConnectionStatus {
    let kind = match err {
        PolishError::ConsentRequired { .. } => "consent_required",
        _ => "error",
    };
    AiConnectionStatus::new(false, None, kind, host.to_string())
}

/// How the checks before a request left it.
enum Prepared<A, R> {
    /// Answered, with nothing to send.
    Answered(A),
    /// Allowed, with its key read.
    Request(R),
}

/// A read of the connection's model list, checked and holding its key
/// ([`prepare_catalog`]).
pub struct PreparedCatalog(Prepared<ModelCatalog, ListRequest>);

impl PreparedCatalog {
    /// Reads the list and turns what it answers into a catalog.
    pub async fn read(self) -> ModelCatalog {
        let request = match self.0 {
            Prepared::Answered(catalog) => return catalog,
            Prepared::Request(request) => request,
        };
        let client = match build_http_client(MODEL_LIST_TIMEOUT, request.goes_direct) {
            Ok(client) => client,
            Err(_) => return catalog_for(&request.provider, Err(ModelListError::Unreachable)),
        };
        let ids = fetch_model_ids(&client, &request, MODEL_LIST_TIMEOUT).await;
        match &ids {
            Ok(ids) => tracing::info!(
                host = %request.host,
                provider = %request.provider,
                count = ids.len(),
                "read the model list"
            ),
            Err(error) => tracing::warn!(
                host = %request.host,
                provider = %request.provider,
                kind = list_error_kind(error),
                "the model list could not be read"
            ),
        }
        catalog_for(&request.provider, ids)
    }
}

/// Gates a read of the configured connection's model list, then looks up the
/// key it carries. `read_key` can wait as long as a password prompt is open, so
/// this runs where a thread may block.
///
/// The list carries the key, so it is a send: a hosted host that has not been
/// allowed answers `ConsentRequired` and nothing leaves the machine.
/// `read_key` is called only once [`list_gate`] has allowed the request. A
/// local provider sends the key saved for it, a typed address on this machine
/// none.
pub fn prepare_catalog(
    cfg: &AiConfig,
    read_key: impl FnOnce(&str) -> Option<String>,
) -> PreparedCatalog {
    match prepare_catalog_with(cfg, |account| Ok::<_, Infallible>(read_key(account))) {
        Ok(prepared) => prepared,
        Err(never) => match never {},
    }
}

/// [`prepare_catalog`] for a surface that opened rather than one a person
/// asked to read: `None` when the list would need a key the store has not
/// answered this session, so nothing is sent.
pub fn prepare_catalog_unprompted(
    cfg: &AiConfig,
    held_key: impl FnOnce(&str) -> Result<Option<String>, KeyStoreUnread>,
) -> Option<PreparedCatalog> {
    prepare_catalog_with(cfg, held_key).ok()
}

fn prepare_catalog_with<E>(
    cfg: &AiConfig,
    lookup: impl FnOnce(&str) -> Result<Option<String>, E>,
) -> Result<PreparedCatalog, E> {
    let answered = |catalog| Ok(PreparedCatalog(Prepared::Answered(catalog)));
    // The on-device model has one model and no list to read.
    if on_device::is_on_device(&cfg.provider) {
        return answered(ModelCatalog::live(&cfg.provider, Vec::new()));
    }
    let mut declined = None;
    let gated = gated_list_key(cfg, |account| {
        lookup(account).unwrap_or_else(|reason| {
            declined = Some(reason);
            None
        })
    });
    if let Some(reason) = declined {
        return Err(reason);
    }
    match gated {
        Ok((targets, api_key)) => Ok(PreparedCatalog(Prepared::Request(ListRequest::new(
            cfg, targets, api_key,
        )))),
        Err(error) => answered(catalog_for(&cfg.provider, Err(error))),
    }
}

/// Which local runtimes are running, so the provider rows can say so before
/// one is chosen.
pub async fn probe_local() -> LocalProbe {
    probe_local_at(LocalProbeUrls::DEFAULT).await
}

/// One check of the connection: the list it reads, and what it looks for there.
struct CheckRequest {
    list: ListRequest,
    model: String,
    chat_model: String,
    /// The connection's host and port, which a failure is reported under.
    host_port: String,
}

/// A check of the connection, allowed and holding its key ([`prepare_check`]).
pub struct PreparedCheck(Prepared<AiConnectionStatus, CheckRequest>);

impl PreparedCheck {
    /// Reads the connection's model list and answers what it says. Response
    /// bodies are read only for model ids.
    pub async fn run(self) -> AiConnectionStatus {
        let check = match self.0 {
            Prepared::Answered(status) => return status,
            Prepared::Request(check) => check,
        };
        let client = match build_probe_client(check.list.goes_direct) {
            Ok(client) => client,
            Err(detail) => return AiConnectionStatus::new(false, None, "error", detail),
        };
        run_connection_check(
            &client,
            &check.list,
            &check.model,
            &check.chat_model,
            &check.host_port,
        )
        .await
    }
}

/// Gates a probe of the configured endpoint's model list, which shows the
/// connection's state before a rewrite is attempted, then looks up the key it
/// carries. `read_key` can wait as long as a password prompt is open, so this
/// runs where a thread may block; it is called only once the user has consented
/// to a hosted host. A local provider gets the key saved for it, and a typed
/// address on this machine none.
pub fn prepare_check(
    cfg: &AiConfig,
    read_key: impl FnOnce(&str) -> Option<String>,
) -> PreparedCheck {
    match prepare_check_with(cfg, |account| Ok::<_, Infallible>(read_key(account))) {
        Ok(prepared) => prepared,
        Err(never) => match never {},
    }
}

/// [`prepare_check`] for a surface that opened rather than one a person asked
/// to check: `None` when the check would need a key the store has not answered
/// this session, so nothing is sent.
pub fn prepare_check_unprompted(
    cfg: &AiConfig,
    held_key: impl FnOnce(&str) -> Result<Option<String>, KeyStoreUnread>,
) -> Option<PreparedCheck> {
    prepare_check_with(cfg, held_key).ok()
}

fn prepare_check_with<E>(
    cfg: &AiConfig,
    lookup: impl FnOnce(&str) -> Result<Option<String>, E>,
) -> Result<PreparedCheck, E> {
    let answered = |status| Ok(PreparedCheck(Prepared::Answered(status)));
    let invalid_url = || AiConnectionStatus::new(false, None, "invalid_url", String::new());
    // The on-device row is checked by asking the system
    // ([`on_device_status`]); there is no address to probe.
    if on_device::is_on_device(&cfg.provider) {
        return answered(on_device_status(OnDeviceAvailability::Unsupported));
    }
    // Same resolver as the rewrite guard and the consent recorder — the probe
    // must never disagree with them about where the endpoint points.
    let base_url = cfg.effective_base_url();
    let Ok(target) = allowed_target(&base_url) else {
        return answered(invalid_url());
    };

    // Before the key is read, so a blocked probe raises no keychain prompt and
    // no credential exists to leak.
    if let Err(err) = probe_gate(cfg, &target) {
        return answered(blocked_probe_status(&err, &target.host));
    }

    let mut declined = None;
    let api_key = stored_key_for(&target, &cfg.provider, |account| {
        lookup(account).unwrap_or_else(|reason| {
            declined = Some(reason);
            None
        })
    });
    if let Some(reason) = declined {
        return Err(reason);
    }
    // A hosted provider with no key would answer 401 and read as a broken
    // endpoint; the row is a missing key and says so. A server on a private
    // network may run without one.
    if target.needs_key() && api_key.is_none() {
        return answered(AiConnectionStatus::new(
            false,
            None,
            "key_required",
            target.host,
        ));
    }

    let Some(list_url) = providers::models_url_for(&cfg.provider, &base_url) else {
        return answered(invalid_url());
    };
    // The guard runs on the list URL too: one row lists from a host of its own,
    // and a hand-typed base reaches both.
    let Ok(list) = allowed_target(&list_url) else {
        return answered(invalid_url());
    };

    Ok(PreparedCheck(Prepared::Request(CheckRequest {
        list: ListRequest::new(cfg, ListTargets { list, list_url }, api_key),
        model: cfg.model.trim().to_string(),
        chat_model: cfg.chat_model().trim().to_string(),
        host_port: target.host_port,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drives a future to its end on a runtime of its own, as the app's async
    /// runtime does for a command.
    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a test runtime")
            .block_on(future)
    }
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};

    fn base_cfg() -> AiConfig {
        AiConfig {
            provider: "ollama".to_string(),
            base_url: String::new(),
            model: "llama3".to_string(),
            consented_hosts: Vec::new(),
            local_keys: Vec::new(),
            rewrite: jotra_core::config::AiRewriteConfig { enabled: true },
            chat: jotra_core::config::AiChatConfig::default(),
        }
    }

    /// A connection pointed at a hand-typed endpoint, for the guard tests that
    /// need a URL no table row carries.
    fn custom_cfg(base_url: &str) -> AiConfig {
        AiConfig {
            provider: "custom".to_string(),
            base_url: base_url.to_string(),
            ..base_cfg()
        }
    }

    #[test]
    fn the_debug_form_leaves_out_the_key_the_text_and_url_credentials() {
        let mut cfg = custom_cfg("https://user:pass-zz@api.example.com/v1?token=tok-zz#frag");
        cfg.consented_hosts = vec!["api.example.com".to_string()];
        let prepared = prepare_request(&cfg, "proofread", "private words", None, |_| {
            Some("sk-zz-key".to_string())
        })
        .expect("a consented endpoint with a key prepares");
        let printed = format!("{prepared:?}");
        for (i, secret) in [
            "sk-zz-key",
            "pass-zz",
            "user",
            "tok-zz",
            "frag",
            "private words",
        ]
        .into_iter()
        .enumerate()
        {
            assert!(
                !printed.contains(secret),
                "secret #{i} appears in the debug form"
            );
        }
        assert!(
            printed.contains("https://api.example.com/v1"),
            "the debug form does not show the endpoint"
        );
        assert!(
            printed.contains("has_key: true"),
            "the debug form does not say a key is set"
        );
        assert_eq!(url_for_debug("not a url"), "<unprintable-url>");
    }

    #[test]
    fn parse_sse_extracts_delta_content() {
        match parse_sse_line(
            Provider::OpenAiCompatible,
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}",
        ) {
            SseLine::Chunk(c) => assert_eq!(c, "hi"),
            _ => panic!("expected chunk"),
        }
    }

    #[test]
    fn parse_sse_recognizes_done_and_ignores_noise() {
        assert!(matches!(
            parse_sse_line(Provider::OpenAiCompatible, "data: [DONE]"),
            SseLine::Done { truncated: false }
        ));
        assert!(matches!(
            parse_sse_line(Provider::OpenAiCompatible, ": keep-alive"),
            SseLine::Ignore
        ));
        assert!(matches!(
            parse_sse_line(Provider::OpenAiCompatible, ""),
            SseLine::Ignore
        ));
        assert!(matches!(
            parse_sse_line(
                Provider::OpenAiCompatible,
                "data: {\"choices\":[{\"delta\":{}}]}"
            ),
            SseLine::Ignore
        ));
    }

    #[test]
    fn parse_sse_reads_a_recorded_error_frame_as_a_failure() {
        // The same recorded frames the chat pane reads its grammar against:
        // one rewrite and one chat request against the same server must not
        // disagree about what an error frame means.
        const OPENAI_ERROR_STREAM: &str =
            include_str!("../../jotra-core/tests/fixtures/chat/openai-error.sse");
        let failures = OPENAI_ERROR_STREAM
            .lines()
            .filter(|line| {
                matches!(
                    parse_sse_line(Provider::OpenAiCompatible, line),
                    SseLine::Failed
                )
            })
            .count();
        assert_eq!(failures, 2, "both spellings of the frame end the stream");

        // Nothing the server wrote is carried out: the sentence a rewrite
        // shows is fixed, and the token in the fixture is in neither.
        assert!(!STREAM_FAILED.contains("ZZ-server-text-that-must-never-be-logged"));
        assert!(matches!(
            parse_sse_line(Provider::OpenAiCompatible, "data: {\"error\":null}"),
            SseLine::Ignore
        ));
        assert!(matches!(
            parse_sse_line(Provider::OpenAiCompatible, "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"error\":null}"),
            SseLine::Chunk(c) if c == "hi"
        ));
    }

    #[test]
    fn a_line_split_across_chunks_comes_out_whole() {
        let mut stream = SseLines::default();
        let held = stream
            .push(b"data: {\"choices\":[{\"delta\":{\"content\":\"He")
            .expect("under the cap");
        assert!(held.is_empty(), "no newline yet");
        let lines = stream
            .push(b"llo\"}}]}\r\n\ndata: [DONE]\n")
            .expect("under the cap");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[1], "");
        let lines = [lines[0].clone(), lines[2].clone()];
        assert!(
            matches!(parse_sse_line(Provider::OpenAiCompatible, &lines[0]), SseLine::Chunk(c) if c == "Hello")
        );
        assert!(matches!(
            parse_sse_line(Provider::OpenAiCompatible, &lines[1]),
            SseLine::Done { truncated: false }
        ));
    }

    #[test]
    fn prepare_rejects_disabled() {
        let mut cfg = base_cfg();
        cfg.rewrite.enabled = false;
        let err = prepare_request(&cfg, "proofread", "x", None, |_| None).unwrap_err();
        assert_eq!(err, PolishError::Disabled);
    }

    #[test]
    fn prepare_rejects_http_to_remote_host() {
        let cfg = custom_cfg("http://api.groq.com/openai/v1");
        let err = prepare_request(&cfg, "proofread", "x", None, |_| None).unwrap_err();
        assert_eq!(err, PolishError::EndpointNotAllowed);
    }

    #[test]
    fn prepare_rejects_substring_bypass_host() {
        let cfg = custom_cfg("http://localhost.evil.com/v1");
        let err = prepare_request(&cfg, "proofread", "x", None, |_| None).unwrap_err();
        assert_eq!(err, PolishError::EndpointNotAllowed);
    }

    #[test]
    fn prepare_rejects_empty_model() {
        let mut cfg = base_cfg();
        cfg.model = "   ".to_string();
        let err = prepare_request(&cfg, "proofread", "x", None, |_| None).unwrap_err();
        assert_eq!(err, PolishError::ModelRequired);
    }

    #[test]
    fn prepare_local_needs_no_key_or_consent() {
        let cfg = base_cfg();
        let prepared = prepare_request(&cfg, "proofread", "hello", None, |_| None).unwrap();
        assert_eq!(
            prepared.endpoint,
            "http://127.0.0.1:11434/v1/chat/completions"
        );
        assert!(prepared.api_key.is_none());
        assert!(prepared.is_localhost);
        assert!(prepared.goes_direct());
    }

    fn on_device_cfg() -> AiConfig {
        AiConfig {
            provider: "apple".to_string(),
            // A typed URL left behind by an earlier custom row.
            base_url: "https://llm.example/v1".to_string(),
            model: String::new(),
            ..base_cfg()
        }
    }

    #[test]
    fn the_on_device_row_is_never_sent_over_http() {
        let cfg = on_device_cfg();
        let err = prepare_request(&cfg, "proofread", "x", None, |_| {
            panic!("no key is read for the on-device row")
        })
        .unwrap_err();
        assert_eq!(err, PolishError::OnDeviceProvider);
        assert!(list_gate(&cfg).is_err());
        assert!(!needs_key_lookup(&cfg));
    }

    #[test]
    fn an_on_device_rewrite_carries_the_action_s_instruction_and_the_text() {
        let cfg = on_device_cfg();
        let request = prepare_on_device(&cfg, "proofread", "teh text", None).unwrap();
        let messages =
            polish::build_messages(&PolishAction::Proofread, "teh text").expect("messages");
        assert_eq!(request.instructions, messages[0].content);
        assert_eq!(request.prompt, "teh text");
        assert!((request.temperature - f64::from(polish::POLISH_TEMPERATURE)).abs() < 1e-9);

        let mut off = on_device_cfg();
        off.rewrite.enabled = false;
        assert_eq!(
            prepare_on_device(&off, "proofread", "x", None).unwrap_err(),
            PolishError::Disabled
        );
        assert_eq!(
            prepare_on_device(&cfg, "proofread", "   ", None).unwrap_err(),
            PolishError::EmptyText
        );
        assert_eq!(
            prepare_on_device(&cfg, "custom", "x", None).unwrap_err(),
            PolishError::EmptyInstruction
        );
    }

    #[test]
    fn on_device_snapshots_become_the_pieces_they_add() {
        let mut reply = OnDeviceReply::default();
        assert_eq!(
            reply.event(OnDeviceEvent::Snapshot("Hel".to_string())),
            Some(StreamEvent::Chunk("Hel".to_string()))
        );
        assert_eq!(
            reply.event(OnDeviceEvent::Snapshot("Hel".to_string())),
            None
        );
        assert_eq!(
            reply.event(OnDeviceEvent::Snapshot("Hello, wörld".to_string())),
            Some(StreamEvent::Chunk("lo, wörld".to_string()))
        );
        assert_eq!(
            reply.event(OnDeviceEvent::Done),
            Some(StreamEvent::Done { truncated: false })
        );

        let mut changed = OnDeviceReply::default();
        changed.event(OnDeviceEvent::Snapshot("Hello".to_string()));
        assert_eq!(
            changed.event(OnDeviceEvent::Snapshot("Help".to_string())),
            Some(StreamEvent::Error(OnDeviceFailure::Failed.to_string()))
        );
    }

    #[test]
    fn an_on_device_failure_reads_as_its_sentence() {
        let mut reply = OnDeviceReply::default();
        assert_eq!(
            reply.event(OnDeviceEvent::Failed(10)),
            Some(StreamEvent::Error(OnDeviceFailure::TooLong.to_string()))
        );
        assert_eq!(
            reply.event(OnDeviceEvent::Failed(3)),
            Some(StreamEvent::Error(
                OnDeviceFailure::AppleIntelligenceOff.to_string()
            ))
        );
    }

    /// A bridge that reports `events` in order, then either closes the stream
    /// or goes silent.
    struct ScriptedBridge {
        events: std::collections::VecDeque<OnDeviceEvent>,
        goes_silent: bool,
        stopped: AtomicBool,
    }

    impl ScriptedBridge {
        fn new(events: Vec<OnDeviceEvent>, goes_silent: bool) -> Self {
            Self {
                events: events.into(),
                goes_silent,
                stopped: AtomicBool::new(false),
            }
        }
    }

    impl OnDeviceEvents for ScriptedBridge {
        fn next(&mut self) -> impl std::future::Future<Output = Option<OnDeviceEvent>> + Send {
            let event = self.events.pop_front();
            let silent = event.is_none() && self.goes_silent;
            async move {
                if silent {
                    std::future::pending::<()>().await;
                }
                event
            }
        }

        fn stop(&self) {
            self.stopped.store(true, Ordering::SeqCst);
        }
    }

    async fn streamed(bridge: &mut ScriptedBridge, cancel: &CancellationToken) -> Vec<StreamEvent> {
        let mut seen = Vec::new();
        stream_on_device(bridge, cancel, Duration::from_millis(20), |event| {
            seen.push(event)
        })
        .await;
        seen
    }

    #[test]
    fn the_on_device_model_gets_the_silence_an_http_stream_gets() {
        assert_eq!(ON_DEVICE_IDLE_TIMEOUT, Duration::from_secs(120));
        assert_eq!(ON_DEVICE_IDLE_TIMEOUT, READ_TIMEOUT);
    }

    #[tokio::test]
    async fn a_silent_on_device_model_ends_the_rewrite_and_stops_the_bridge() {
        let mut bridge = ScriptedBridge::new(vec![OnDeviceEvent::Snapshot("Th".to_string())], true);
        let seen = streamed(&mut bridge, &CancellationToken::new()).await;
        assert_eq!(
            seen,
            vec![
                StreamEvent::Chunk("Th".to_string()),
                StreamEvent::Error("The on-device model stopped answering. Try again.".to_string()),
            ]
        );
        assert!(bridge.stopped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn an_on_device_reply_that_keeps_arriving_streams_to_its_end() {
        let mut bridge = ScriptedBridge::new(
            vec![
                OnDeviceEvent::Snapshot("Hel".to_string()),
                OnDeviceEvent::Snapshot("Hello".to_string()),
                OnDeviceEvent::Done,
            ],
            true,
        );
        let seen = streamed(&mut bridge, &CancellationToken::new()).await;
        assert_eq!(
            seen,
            vec![
                StreamEvent::Chunk("Hel".to_string()),
                StreamEvent::Chunk("lo".to_string()),
                StreamEvent::Done { truncated: false },
            ]
        );
        assert!(!bridge.stopped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_stopped_on_device_rewrite_emits_nothing() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut bridge = ScriptedBridge::new(vec![OnDeviceEvent::Snapshot("Th".to_string())], true);
        assert!(streamed(&mut bridge, &cancel).await.is_empty());
        assert!(bridge.stopped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn an_on_device_stream_closed_without_an_end_reads_as_failed() {
        let mut bridge = ScriptedBridge::new(Vec::new(), false);
        assert_eq!(
            streamed(&mut bridge, &CancellationToken::new()).await,
            vec![StreamEvent::Error(OnDeviceFailure::Failed.to_string())]
        );
    }

    #[test]
    fn the_on_device_status_is_what_the_system_reports() {
        let ok = on_device_status(OnDeviceAvailability::Available);
        assert_eq!(ok.kind, "ok");
        let off = on_device_status(OnDeviceAvailability::AppleIntelligenceOff);
        assert_eq!(off.kind, "on_device_unavailable");
        assert_eq!(off.detail, "apple_intelligence_off");
        let downloading = on_device_status(OnDeviceAvailability::ModelNotReady);
        assert_eq!(downloading.detail, "model_not_ready");
    }

    #[tokio::test]
    async fn the_on_device_row_lists_and_checks_without_a_request() {
        let cfg = on_device_cfg();
        let catalog = prepare_catalog(&cfg, |_| panic!("no key is read"))
            .read()
            .await;
        assert_eq!(catalog.provider, "apple");
        assert!(catalog.models.is_empty() && catalog.error.is_none());
        let status = prepare_check(&cfg, |_| panic!("no key is read"))
            .run()
            .await;
        assert_eq!(status.kind, "on_device_unavailable");
    }

    #[test]
    fn a_held_key_is_answered_only_from_what_the_session_already_read() {
        let ai = AiState::with_store(Box::new(MemoryKeyStore::default()));
        ai.store.set("groq", "sk-x").expect("seeded");
        assert_eq!(ai.held_key("groq", true), Err(KeyStoreUnread));
        assert_eq!(ai.held_key("ollama", false), Ok(None));
        assert_eq!(ai.key("groq", true).as_deref(), Some("sk-x"));
        assert_eq!(ai.held_key("groq", true), Ok(Some("sk-x".to_string())));

        assert_eq!(ai.key("deepseek", true), None);
        assert_eq!(ai.held_key("deepseek", true), Ok(None));

        recover_poison(ai.keys.lock(), "test").insert("mistral".to_string(), "sk-m".to_string());
        assert_eq!(ai.held_key("mistral", true), Ok(Some("sk-m".to_string())));
    }

    #[tokio::test]
    async fn an_unprompted_check_or_list_sends_nothing_until_the_key_store_is_read() {
        let mut cfg = hosted_cfg();
        cfg.consented_hosts = vec!["api.groq.com".to_string()];
        assert!(prepare_check_unprompted(&cfg, |_| Err(KeyStoreUnread)).is_none());
        assert!(prepare_catalog_unprompted(&cfg, |_| Err(KeyStoreUnread)).is_none());

        let read_empty = prepare_check_unprompted(&cfg, |_| Ok(None))
            .expect("answered from the session")
            .run()
            .await;
        assert_eq!(read_empty.kind, "key_required");
    }

    #[tokio::test]
    async fn an_unprompted_check_answers_what_needs_no_key() {
        let cfg = hosted_cfg();
        let blocked = prepare_check_unprompted(&cfg, |_| panic!("no key is read"))
            .expect("a consent needs no key")
            .run()
            .await;
        assert_eq!(blocked.kind, "consent_required");
        let listed = prepare_catalog_unprompted(&cfg, |_| panic!("no key is read"))
            .expect("a consent needs no key")
            .read()
            .await;
        assert_eq!(listed.error, Some(ModelListError::ConsentRequired));

        let on_device = on_device_cfg();
        let status = prepare_check_unprompted(&on_device, |_| panic!("no key is read"))
            .expect("the system answers")
            .run()
            .await;
        assert_eq!(status.kind, "on_device_unavailable");
    }

    #[test]
    fn endpoint_state_marks_the_on_device_row() {
        let state = endpoint_state_from(
            &on_device_cfg(),
            AiKeyState {
                is_set: false,
                memory_only: false,
            },
        );
        assert!(state.is_on_device);
        assert!(state.host.is_none());
        assert!(!state.is_hosted);
        assert!(!endpoint_state_from(&base_cfg(), state.key_state).is_on_device);
    }

    #[test]
    fn a_private_network_server_waits_for_consent_to_its_host_once() {
        let mut cfg = custom_cfg("http://192.168.1.20:11434/v1");
        let asked = std::cell::Cell::new(false);
        let before = prepare_request(&cfg, "proofread", "x", None, |_| {
            asked.set(true);
            None
        });
        assert_eq!(
            before.unwrap_err(),
            PolishError::ConsentRequired {
                host: "192.168.1.20".to_string()
            }
        );
        assert!(!asked.get(), "no key is read before consent");

        // Consent is per host: another address on the same network asks again.
        cfg.consented_hosts = vec!["192.168.1.21".to_string()];
        let other = prepare_request(&cfg, "proofread", "x", None, |_| None);
        assert_eq!(
            other.unwrap_err(),
            PolishError::ConsentRequired {
                host: "192.168.1.20".to_string()
            }
        );

        // Once allowed, the same host on another port needs no second consent,
        // and no key is required.
        cfg.consented_hosts = vec!["192.168.1.20".to_string()];
        cfg.base_url = "http://192.168.1.20:8080/v1".to_string();
        let prepared = prepare_request(&cfg, "proofread", "x", None, |_| None).unwrap();
        assert_eq!(
            prepared.endpoint,
            "http://192.168.1.20:8080/v1/chat/completions"
        );
        assert!(prepared.api_key.is_none());
        assert!(!prepared.is_localhost);
        assert!(prepared.is_private_network && prepared.goes_direct());
    }

    #[test]
    fn a_stored_key_never_goes_over_plain_http_to_a_private_address() {
        // A key saved under `custom` for an earlier https endpoint.
        let mut cfg = custom_cfg("http://192.168.1.20:11434/v1");
        cfg.consented_hosts = vec!["192.168.1.20".to_string()];
        let never = |_: &str| -> Option<String> { panic!("the key was read for plain http") };

        let prepared = prepare_request(&cfg, "proofread", "x", None, never).unwrap();
        assert!(prepared.api_key.is_none());
        let (_, listed) = gated_list_key(&cfg, never).unwrap();
        assert!(listed.is_none());
        let target = polish::resolve_endpoint(&cfg.effective_base_url()).unwrap();
        assert!(stored_key_for(&target, &cfg.provider, never).is_none());
        assert!(!needs_key_lookup(&cfg));
    }

    #[test]
    fn a_private_network_server_takes_a_stored_key() {
        let mut cfg = custom_cfg("https://10.0.0.5/v1");
        cfg.consented_hosts = vec!["10.0.0.5".to_string()];
        let prepared =
            prepare_request(&cfg, "proofread", "x", None, |_| Some("k".to_string())).unwrap();
        assert_eq!(prepared.api_key.as_deref(), Some("k"));
    }

    #[test]
    fn endpoint_state_marks_a_private_network_host() {
        let mut cfg = custom_cfg("http://100.101.102.103:11434/v1");
        let no_key = AiKeyState {
            is_set: false,
            memory_only: false,
        };
        let state = endpoint_state_from(&cfg, no_key);
        assert!(state.is_allowed);
        assert!(state.is_hosted);
        assert!(state.is_private_network);
        assert!(!state.is_consented);
        cfg.consented_hosts = vec!["100.101.102.103".to_string()];
        assert!(endpoint_state_from(&cfg, no_key).is_consented);

        let public = endpoint_state_from(&custom_cfg("http://8.8.8.8/v1"), no_key);
        assert!(!public.is_allowed);
        assert!(!public.is_private_network);
    }

    #[test]
    fn endpoint_state_says_when_a_stored_key_goes_with_the_request() {
        let key = AiKeyState {
            is_set: true,
            memory_only: false,
        };
        let no_key = AiKeyState {
            is_set: false,
            memory_only: false,
        };
        let encrypted = custom_cfg("https://10.0.0.5/v1");
        let state = endpoint_state_from(&encrypted, key);
        assert!(state.is_private_network && state.sends_key);
        assert!(!endpoint_state_from(&encrypted, no_key).sends_key);
        assert!(!endpoint_state_from(&custom_cfg("http://10.0.0.5:11434/v1"), key).sends_key);
        assert!(!endpoint_state_from(&custom_cfg("http://localhost:11434/v1"), key).sends_key);
        assert!(endpoint_state_from(&custom_cfg("https://api.example.com/v1"), key).sends_key);
    }

    #[test]
    fn endpoint_state_says_whether_the_address_takes_a_key_before_one_is_saved() {
        let takes_key = |cfg: &AiConfig| {
            let state = endpoint_state_from(
                cfg,
                AiKeyState {
                    is_set: false,
                    memory_only: false,
                },
            );
            assert!(!state.sends_key, "there is no key to send");
            state.takes_key
        };
        let jan = AiConfig {
            provider: "jan".to_string(),
            ..base_cfg()
        };
        for cfg in [
            jan,
            hosted_cfg(),
            custom_cfg("https://api.example.com/v1"),
            custom_cfg("https://10.0.0.5/v1"),
        ] {
            assert!(takes_key(&cfg), "{}", cfg.effective_base_url());
        }
        for cfg in [
            custom_cfg("http://localhost:1338/v1"),
            custom_cfg("http://10.0.0.5:11434/v1"),
            custom_cfg("not an address"),
            on_device_cfg(),
        ] {
            assert!(!takes_key(&cfg), "{}", cfg.effective_base_url());
        }
    }

    #[test]
    fn a_private_network_list_and_check_wait_for_consent() {
        let cfg = custom_cfg("http://192.168.1.20:11434/v1");
        assert_eq!(
            list_gate(&cfg).unwrap_err(),
            ModelListError::ConsentRequired
        );
        let target = polish::resolve_endpoint(&cfg.effective_base_url()).unwrap();
        assert_eq!(
            probe_gate(&cfg, &target).unwrap_err(),
            PolishError::ConsentRequired {
                host: "192.168.1.20".to_string()
            }
        );
    }

    /// What the client answers for an address nothing listens on.
    async fn refused() -> reqwest::Error {
        build_client_for(true)
            .expect("client")
            .get("http://127.0.0.1:9/v1/models?token=ZZ-token")
            .send()
            .await
            .expect_err("nothing listens on the discard port")
    }

    #[tokio::test]
    async fn a_private_network_server_that_is_down_says_so() {
        assert_eq!(
            connection_error_message(&refused().await, "192.168.1.20", false, true, false),
            PRIVATE_SERVER_UNREACHABLE
        );
    }

    #[tokio::test]
    async fn a_server_that_cannot_be_reached_is_named() {
        let err = refused().await;
        assert_eq!(
            connection_error_message(&err, "api.example.com", false, false, false),
            "Could not reach api.example.com."
        );
        assert_eq!(
            connection_error_message(&err, "127.0.0.1", true, false, false),
            "Could not reach the local model server. Is Ollama running?"
        );
    }

    #[tokio::test]
    async fn the_library_text_of_a_failed_request_is_logged_without_its_url() {
        let err = refused().await;
        let (message, logs) = crate::log_capture::capture(|| {
            connection_error_message(&err, "api.example.com", false, false, false)
        });
        let logged = logs.join("\n");
        assert!(logged.contains("error sending request"), "{logged}");
        assert!(!logged.contains("ZZ-token"), "{logged}");
        assert!(!message.contains("error sending request"), "{message}");
    }

    /// A host that answers `sent` and nothing more. The connection is closed
    /// then, or stays open and silent when `holds` is set.
    fn spawn_unfinished(sent: String, holds: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(sent.as_bytes());
                let _ = stream.flush();
                if holds {
                    std::thread::sleep(Duration::from_secs(30));
                }
                // Closed with the request read to its end, so the client meets
                // the end of the stream and not a reset.
                let _ = stream.shutdown(std::net::Shutdown::Write);
                let _ = stream.read_to_end(&mut Vec::new());
            }
        });
        format!("http://127.0.0.1:{port}/v1")
    }

    #[test]
    fn a_rewrite_tells_a_silent_server_from_a_reply_that_was_cut() {
        const SILENT: &str = "error:127.0.0.1 did not answer.";
        const CUT: &str = "error:The connection to 127.0.0.1 was lost before the reply ended.";
        // Each piece names its length, so a close before the last is no end.
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                    Transfer-Encoding: chunked\r\n\r\n";
        let piece = "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n";
        let begun = format!("{head}{:x}\r\n{piece}\r\n", piece.len());
        for (sent, holds, expected) in [
            (String::new(), true, vec![SILENT]),
            (String::new(), false, vec![CUT]),
            (head.to_string(), true, vec![SILENT]),
            (begun.clone(), true, vec!["chunk:Hel", CUT]),
            (begun, false, vec!["chunk:Hel", CUT]),
        ] {
            let client =
                build_client_with(CONNECT_TIMEOUT, Duration::from_millis(750)).expect("client");
            let base = spawn_unfinished(sent.clone(), holds);
            let events = run_with(client, base, CancellationToken::new());
            assert_eq!(events, expected, "held: {holds}, after {sent:?}");
        }
    }

    #[test]
    fn prepare_hosted_requires_consent_then_key() {
        let mut cfg = base_cfg();
        cfg.provider = "groq".to_string();

        let no_consent = prepare_request(&cfg, "polish", "x", None, |_| Some("k".to_string()));
        assert_eq!(
            no_consent.unwrap_err(),
            PolishError::ConsentRequired {
                host: "api.groq.com".to_string()
            }
        );

        // Consent to a different host must not cover this one.
        cfg.consented_hosts = vec!["api.deepseek.com".to_string()];
        let wrong_host = prepare_request(&cfg, "polish", "x", None, |_| Some("k".to_string()));
        assert_eq!(
            wrong_host.unwrap_err(),
            PolishError::ConsentRequired {
                host: "api.groq.com".to_string()
            }
        );

        cfg.consented_hosts = vec!["api.groq.com".to_string()];
        let no_key = prepare_request(&cfg, "polish", "x", None, |_| None);
        assert_eq!(
            no_key.unwrap_err(),
            PolishError::ApiKeyRequired {
                host: "api.groq.com".to_string()
            }
        );

        let ok =
            prepare_request(&cfg, "polish", "x", None, |_| Some("secret".to_string())).unwrap();
        assert_eq!(ok.api_key.as_deref(), Some("secret"));
        assert!(!ok.is_localhost);
        assert!(!ok.goes_direct(), "the system proxy still carries it");
    }

    #[test]
    fn an_anthropic_connection_prepares_the_messages_api() {
        let mut cfg = base_cfg();
        cfg.provider = "anthropic".to_string();
        cfg.model = "claude-sonnet-5".to_string();
        cfg.consented_hosts = vec!["api.anthropic.com".to_string()];

        let prepared = prepare_request(&cfg, "proofread", "teh text", None, |account| {
            assert_eq!(account, "anthropic");
            Some("sk-ant".to_string())
        })
        .expect("prepared");

        assert_eq!(prepared.endpoint, "https://api.anthropic.com/v1/messages");
        assert_eq!(prepared.provider, Provider::Anthropic);
        assert!(prepared.body["system"].as_str().is_some());
        assert_eq!(prepared.body["max_tokens"], chat::MAX_REPLY_TOKENS);
        assert_eq!(prepared.body["messages"][0]["role"], "user");
    }

    #[test]
    fn the_messages_api_is_called_with_its_own_headers_and_no_bearer() {
        let (base, seen) = spawn_recording_mock(
            "HTTP/1.1 200 OK",
            "Content-Type: text/event-stream\r\nConnection: close\r\n",
            "data: [DONE]\n\n",
        );
        let mut cfg = custom_cfg(&base);
        cfg.model = "claude-sonnet-5".to_string();
        let prepared = PreparedRequest {
            provider: Provider::Anthropic,
            provider_id: "anthropic".to_string(),
            endpoint: chat::endpoint(Provider::Anthropic, &base),
            body: serde_json::json!({ "model": "claude-sonnet-5" }),
            api_key: Some(SECRET_KEY.to_string()),
            host: "127.0.0.1".to_string(),
            is_localhost: true,
            is_private_network: false,
            goes_direct: true,
        };
        drain_stream(&prepared, CancellationToken::new());

        let request = seen.lock().expect("seen").clone();
        let lowered = request.to_lowercase();
        assert!(lowered.contains("x-api-key:"), "{request}");
        assert!(
            lowered.contains("anthropic-version: 2023-06-01"),
            "{request}"
        );
        assert!(
            !lowered.contains("authorization:"),
            "the Messages API was called with a bearer token"
        );
    }

    #[test]
    fn the_openai_wire_still_carries_a_bearer_and_nothing_else() {
        let (base, seen) = spawn_recording_mock(
            "HTTP/1.1 200 OK",
            "Content-Type: text/event-stream\r\nConnection: close\r\n",
            "data: [DONE]\n\n",
        );
        let mut cfg = custom_cfg(&base);
        cfg.consented_hosts = vec![];
        let prepared = PreparedRequest {
            provider: Provider::OpenAiCompatible,
            provider_id: "custom".to_string(),
            endpoint: chat::endpoint(Provider::OpenAiCompatible, &base),
            body: serde_json::json!({ "model": cfg.model }),
            api_key: Some(SECRET_KEY.to_string()),
            host: "127.0.0.1".to_string(),
            is_localhost: true,
            is_private_network: false,
            goes_direct: true,
        };
        drain_stream(&prepared, CancellationToken::new());

        let request = seen.lock().expect("seen").clone();
        let lowered = request.to_lowercase();
        assert!(
            request.starts_with("POST /v1/chat/completions"),
            "{request}"
        );
        assert!(lowered.contains("authorization: bearer"), "{request}");
        assert!(!lowered.contains("x-api-key:"), "{request}");
    }

    #[test]
    fn a_recorded_messages_stream_reads_as_the_chat_reads_it() {
        let (base, _seen) = spawn_recording_mock(
            "HTTP/1.1 200 OK",
            "Content-Type: text/event-stream\r\nConnection: close\r\n",
            ANTHROPIC_STREAM,
        );
        let prepared = PreparedRequest {
            provider: Provider::Anthropic,
            provider_id: "anthropic".to_string(),
            endpoint: chat::endpoint(Provider::Anthropic, &base),
            body: serde_json::json!({ "model": "claude-sonnet-5" }),
            api_key: None,
            host: "127.0.0.1".to_string(),
            is_localhost: true,
            is_private_network: false,
            goes_direct: true,
        };
        let events = drain_stream(&prepared, CancellationToken::new());

        // What the chat pane's parser makes of the same frames.
        let expected: String = ANTHROPIC_STREAM
            .lines()
            .filter_map(
                |line| match chat::parse_delta(Provider::Anthropic, line.trim()) {
                    jotra_core::chat::Delta::Text(text) => Some(text),
                    _ => None,
                },
            )
            .collect();
        let streamed: String = events
            .iter()
            .filter_map(|event| event.strip_prefix("chunk:"))
            .collect();
        assert_eq!(streamed, expected);
        assert!(!expected.is_empty(), "the fixture carries no text");
        assert_eq!(events.last().map(String::as_str), Some("done"));
    }

    #[test]
    fn prepare_custom_requires_instruction() {
        let cfg = base_cfg();
        let err =
            prepare_request(&cfg, "custom", "x", Some("  ".to_string()), |_| None).unwrap_err();
        assert_eq!(err, PolishError::EmptyInstruction);
    }

    #[test]
    fn a_typed_address_on_this_machine_never_needs_the_keychain() {
        // Its key may have been saved for a host the address named before.
        let cfg = custom_cfg("http://localhost:8080/v1");
        assert!(!needs_key_lookup(&cfg));
        let prepared =
            prepare_request(&cfg, "proofread", "x", None, |_| panic!("read a key")).unwrap();
        assert!(prepared.api_key.is_none());
    }

    #[test]
    fn a_local_provider_sends_the_key_saved_for_it() {
        let mut cfg = base_cfg();
        cfg.provider = "jan".to_string();
        assert!(needs_key_lookup(&cfg));
        let prepared = prepare_request(&cfg, "proofread", "x", None, |account| {
            (account == "jan").then(|| "k".to_string())
        })
        .unwrap();
        assert_eq!(prepared.api_key.as_deref(), Some("k"));
        assert!(prepared.is_localhost);
        assert!(cfg.consented_hosts.is_empty(), "no consent is asked for");

        let state = endpoint_state_from(
            &cfg,
            AiKeyState {
                is_set: true,
                memory_only: false,
            },
        );
        assert!(state.sends_key);
    }

    #[test]
    fn the_store_is_asked_about_a_local_provider_only_once_a_key_was_saved_for_it() {
        let ai = AiState::with_store(Box::new(NoReads));
        assert_eq!(ai.key("jan", false), None);
        assert_eq!(ai.held_key("jan", false), Ok(None));
        assert!(!ai.key_state("jan", false).is_set);

        let (_, ai) = kept_store();
        ai.set_key("jan", "k").expect("set");
        assert_eq!(ai.key("jan", true).as_deref(), Some("k"));
        assert_eq!(ai.key("ollama", false), None);
        ai.clear_key("jan", true).expect("cleared");
        assert_eq!(ai.key("jan", true), None);

        let store = MemoryKeyStore::default();
        store.set("jan", "kept").expect("seeded");
        let relaunched = AiState::with_store(Box::new(store));
        assert_eq!(relaunched.key("jan", false), None);
        assert_eq!(relaunched.key("jan", true).as_deref(), Some("kept"));
    }

    #[test]
    fn a_key_the_store_will_not_delete_stays_set() {
        let (store, ai) = kept_store();
        ai.set_key("jan", "k").expect("set");
        assert_eq!(ai.key("jan", true).as_deref(), Some("k"));

        store.refuses_delete.store(true, Ordering::SeqCst);
        assert_eq!(ai.clear_key("jan", true), Err(KEY_NOT_DELETED.to_string()));
        assert_eq!(ai.key("jan", true).as_deref(), Some("k"));
        assert_eq!(
            store.reads.load(Ordering::SeqCst),
            1,
            "a store that refused is not asked again"
        );

        store.refuses_delete.store(false, Ordering::SeqCst);
        assert!(!ai.clear_key("jan", true).expect("cleared").is_set);
        assert_eq!(ai.key("jan", true), None);
        assert_eq!(store.held.get("jan"), Ok(None), "the store lost it");
    }

    #[test]
    fn a_key_only_this_session_holds_clears_without_the_store() {
        let (store, ai) = kept_store();
        store.refuses_set.store(true, Ordering::SeqCst);
        store.refuses_delete.store(true, Ordering::SeqCst);
        assert!(ai.set_key("jan", "k").expect("held").memory_only);
        assert!(!ai.clear_key("jan", false).expect("cleared").is_set);
        assert_eq!(ai.key("jan", false), None);

        assert!(ai.set_key("groq", "k").expect("held").memory_only);
        assert!(!ai.clear_key("groq", true).expect("cleared").is_set);
    }

    #[test]
    fn a_newer_key_in_memory_does_not_hide_the_one_the_store_keeps() {
        // `jan` is listed from an earlier save; `groq` was read this session.
        let (store, ai) = kept_store();
        store.held.set("jan", "old").expect("seeded");
        store.held.set("groq", "old").expect("seeded");
        assert_eq!(ai.key("groq", true).as_deref(), Some("old"));
        store.refuses_set.store(true, Ordering::SeqCst);
        store.refuses_delete.store(true, Ordering::SeqCst);

        for provider in ["jan", "groq"] {
            assert!(ai.set_key(provider, "new").expect("held").memory_only);
            assert!(ai.clear_key(provider, true).is_err(), "{provider}");
            assert_eq!(ai.key(provider, true).as_deref(), Some("new"));
        }
    }

    #[test]
    fn a_key_the_store_did_not_take_is_the_one_used() {
        let (store, ai) = kept_store();
        store.held.set("groq", "old").expect("seeded");
        store.refuses_set.store(true, Ordering::SeqCst);

        let state = ai.set_key("groq", "new").expect("held");
        assert!(state.is_set && state.memory_only);
        assert_eq!(ai.key("groq", true).as_deref(), Some("new"));
        assert_eq!(ai.held_key("groq", true), Ok(Some("new".to_string())));
        assert_eq!(ai.key_state("groq", true), state);

        store.refuses_set.store(false, Ordering::SeqCst);
        assert!(!ai.set_key("groq", "newer").expect("stored").memory_only);
        assert_eq!(ai.key("groq", true).as_deref(), Some("newer"));
    }

    /// A store whose read waits for the test, as a keyring's waits on its
    /// password prompt.
    struct PromptingStore {
        asked: mpsc::Sender<()>,
        answered: Mutex<mpsc::Receiver<()>>,
    }

    impl KeyStore for PromptingStore {
        fn get(&self, _account: &str) -> Result<Option<String>, String> {
            let _ = self.asked.send(());
            let answered = self.answered.lock().expect("answered");
            answered.recv().map_err(|error| error.to_string())?;
            Ok(Some("stored".to_string()))
        }

        fn set(&self, _account: &str, _key: &str) -> Result<(), String> {
            Ok(())
        }

        fn delete(&self, _account: &str) -> Result<(), String> {
            Ok(())
        }

        fn is_persistent(&self) -> bool {
            true
        }
    }

    #[test]
    fn a_read_that_waits_on_a_prompt_holds_up_only_who_needs_its_answer() {
        let (asked_tx, asked) = mpsc::channel();
        let (answer, answered) = mpsc::channel();
        let ai = Arc::new(AiState::with_store(Box::new(PromptingStore {
            asked: asked_tx,
            answered: Mutex::new(answered),
        })));
        ai.hold_key("groq", "held").expect("held");
        let read = |ai: &Arc<AiState>| {
            let ai = Arc::clone(ai);
            std::thread::spawn(move || ai.key("jan", true))
        };
        let first = read(&ai);
        asked
            .recv_timeout(Duration::from_secs(5))
            .expect("the store is asked");

        let (known_tx, known) = mpsc::channel();
        let asking = Arc::clone(&ai);
        std::thread::spawn(move || {
            let _ = known_tx.send((
                asking.held_key("jan", true),
                asking.held_key("groq", true),
                asking.key("groq", true),
            ));
        });
        let known = known.recv_timeout(Duration::from_secs(5));
        let second = read(&ai);

        // One answer for two readers: a second question would find it gone.
        answer.send(()).expect("the read still waits");
        drop(answer);
        for reader in [first, second] {
            assert_eq!(reader.join().expect("read").as_deref(), Some("stored"));
        }
        assert_eq!(
            known,
            Ok((
                Err(KeyStoreUnread),
                Ok(Some("held".to_string())),
                Some("held".to_string())
            ))
        );
    }

    #[test]
    fn a_held_key_never_reaches_the_store() {
        let (store, ai) = kept_store();
        let state = ai.hold_key("jan", "k").expect("held");
        assert!(state.is_set && state.memory_only);
        assert_eq!(store.held.get("jan"), Ok(None));
        for may_hold in [false, true] {
            assert_eq!(ai.key("jan", may_hold).as_deref(), Some("k"));
            assert_eq!(ai.key_state("jan", may_hold), state);
        }
    }

    #[test]
    fn a_key_in_a_store_gone_with_the_process_is_held_in_memory_too() {
        let ai = AiState::with_store(Box::new(MemoryKeyStore::default()));
        assert!(ai.set_key("jan", "k").expect("set").memory_only);
        assert_eq!(ai.key("jan", false).as_deref(), Some("k"));
        ai.clear_key("jan", false).expect("cleared");
        assert_eq!(ai.key("jan", true), None);
    }

    #[test]
    fn a_key_with_nothing_in_it_is_neither_stored_nor_held() {
        let (_, ai) = kept_store();
        assert_eq!(ai.set_key("jan", ""), Err(EMPTY_KEY.to_string()));
        assert_eq!(ai.hold_key("jan", ""), Err(EMPTY_KEY.to_string()));
        assert!(!ai.key_state("jan", true).is_set);
    }

    #[test]
    fn a_hosted_endpoint_needs_the_keychain() {
        let mut cfg = base_cfg();
        cfg.provider = "deepseek".to_string();
        assert!(needs_key_lookup(&cfg));
    }

    #[test]
    fn an_unparseable_url_needs_no_keychain_lookup() {
        assert!(!needs_key_lookup(&custom_cfg("not a url")));
    }

    #[test]
    fn the_table_decides_where_a_request_goes() {
        // A base URL left over from an older file is read for `custom` only,
        // so a stale line cannot redirect a provider the table knows.
        let mut cfg = base_cfg();
        cfg.provider = "groq".to_string();
        cfg.base_url = "http://elsewhere.example".to_string();
        let prepared =
            prepare_request(&cfg, "polish", "x", None, |_| Some("k".to_string())).unwrap_err();
        assert_eq!(
            prepared,
            PolishError::ConsentRequired {
                host: "api.groq.com".to_string()
            }
        );
    }

    #[test]
    fn the_keychain_is_read_once_per_account_then_served_from_cache() {
        let ai = AiState::default();
        // Seed the cache as a successful lookup would.
        {
            let mut cache = ai.key_cache.lock().unwrap();
            cache.insert("groq".to_string(), Some("k".to_string()));
        }
        let memory = HashMap::new();
        // Both readers answer from the cache: no second OS call, so no second
        // password prompt during a session.
        assert_eq!(
            resolve_key(&ai, &memory, "groq", true),
            Some("k".to_string())
        );
        assert!(key_state(&ai, &memory, "groq", true).is_set);
    }

    #[test]
    fn a_cached_absence_is_honoured_without_asking_again() {
        let ai = AiState::default();
        {
            let mut cache = ai.key_cache.lock().unwrap();
            cache.insert("groq".to_string(), None);
        }
        let memory = HashMap::new();
        assert_eq!(resolve_key(&ai, &memory, "groq", true), None);
        assert!(!key_state(&ai, &memory, "groq", true).is_set);
    }

    #[test]
    fn the_memory_fallback_still_wins_when_the_keychain_holds_nothing() {
        let ai = AiState::default();
        {
            let mut cache = ai.key_cache.lock().unwrap();
            cache.insert("groq".to_string(), None);
        }
        let mut memory = HashMap::new();
        memory.insert("groq".to_string(), "from-memory".to_string());
        assert_eq!(
            resolve_key(&ai, &memory, "groq", true),
            Some("from-memory".to_string())
        );
        let state = key_state(&ai, &memory, "groq", true);
        assert!(state.is_set);
        assert!(state.memory_only);
    }

    #[test]
    fn changing_a_key_drops_the_cached_answer() {
        let ai = AiState::default();
        {
            let mut cache = ai.key_cache.lock().unwrap();
            cache.insert("groq".to_string(), Some("old".to_string()));
        }
        invalidate_keychain_cache(&ai, "groq");
        assert!(!ai.key_cache.lock().unwrap().contains_key("groq"));
    }

    #[test]
    fn endpoint_state_reports_consent_and_key_for_a_hosted_provider() {
        let mut cfg = base_cfg();
        cfg.provider = "deepseek".to_string();
        let no_key = AiKeyState {
            is_set: false,
            memory_only: false,
        };

        // The operator's reported state: hosted, allowed, no consent recorded.
        let state = endpoint_state_from(&cfg, no_key);
        assert_eq!(state.host.as_deref(), Some("api.deepseek.com"));
        assert_eq!(state.provider, "deepseek");
        assert!(state.is_hosted);
        assert!(state.is_allowed);
        assert!(!state.is_consented);

        cfg.consented_hosts = vec!["api.deepseek.com".to_string()];
        assert!(endpoint_state_from(&cfg, no_key).is_consented);
    }

    #[test]
    fn endpoint_state_treats_local_as_already_consented() {
        // Nothing leaves the machine, so the UI must never ask.
        let cfg = base_cfg();
        let state = endpoint_state_from(
            &cfg,
            AiKeyState {
                is_set: false,
                memory_only: false,
            },
        );
        assert!(!state.is_hosted);
        assert!(state.is_consented);
    }

    #[test]
    fn endpoint_state_survives_an_unparseable_url() {
        let cfg = custom_cfg("not a url");
        let state = endpoint_state_from(
            &cfg,
            AiKeyState {
                is_set: false,
                memory_only: false,
            },
        );
        assert!(state.host.is_none());
        assert!(!state.is_allowed);
        assert!(!state.is_consented);
    }

    #[test]
    fn consent_is_recorded_under_the_host_the_guard_checks() {
        // The whole point of resolving server-side: whatever `ai_consent_host`
        // would store must satisfy `prepare_request` on the very next call.
        let mut cfg = custom_cfg("  https://API.DeepSeek.com/v1/  ");

        let target = polish::resolve_endpoint(&cfg.effective_base_url()).unwrap();
        cfg.consented_hosts = vec![target.host];

        let prepared = prepare_request(&cfg, "polish", "x", None, |_| Some("k".to_string()));
        assert!(prepared.is_ok(), "got: {:?}", prepared.unwrap_err());
    }

    /// A store that fails the test on any read, for the rows that must never
    /// reach it.
    struct NoReads;

    impl KeyStore for NoReads {
        fn get(&self, _account: &str) -> Result<Option<String>, String> {
            panic!("the store was read");
        }

        fn set(&self, _account: &str, _key: &str) -> Result<(), String> {
            Ok(())
        }

        fn delete(&self, _account: &str) -> Result<(), String> {
            Ok(())
        }

        fn is_persistent(&self) -> bool {
            false
        }
    }

    /// A store that outlives the process, as the keychain does, and can be
    /// told to refuse a call.
    #[derive(Default)]
    struct KeptStore {
        held: MemoryKeyStore,
        reads: AtomicUsize,
        refuses_set: AtomicBool,
        refuses_delete: AtomicBool,
    }

    impl KeyStore for Arc<KeptStore> {
        fn get(&self, account: &str) -> Result<Option<String>, String> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.held.get(account)
        }

        fn set(&self, account: &str, key: &str) -> Result<(), String> {
            if self.refuses_set.load(Ordering::SeqCst) {
                return Err("locked".to_string());
            }
            self.held.set(account, key)
        }

        fn delete(&self, account: &str) -> Result<(), String> {
            if self.refuses_delete.load(Ordering::SeqCst) {
                return Err("locked".to_string());
            }
            self.held.delete(account)
        }

        fn is_persistent(&self) -> bool {
            true
        }
    }

    fn kept_store() -> (Arc<KeptStore>, AiState) {
        let store = Arc::new(KeptStore::default());
        let ai = AiState::with_store(Box::new(store.clone()));
        (store, ai)
    }

    fn empty_cache() -> Mutex<HashMap<String, Option<String>>> {
        Mutex::new(HashMap::new())
    }

    #[test]
    fn a_local_provider_never_reads_the_store() {
        // A machine that never used AI must see no password prompt.
        let cache = empty_cache();
        assert_eq!(
            resolve_stored_key(&NoReads, &cache, "ollama", false),
            Ok(None)
        );
        assert_eq!(
            resolve_stored_key(&NoReads, &cache, "lmstudio", false),
            Ok(None)
        );
    }

    #[test]
    fn a_key_left_under_a_development_chat_entry_is_not_read() {
        // `chat:*` accounts existed only in unreleased builds; nothing moves
        // them any more, so a hosted row answers from its own account alone.
        let store = MemoryKeyStore::default();
        store.set("chat:anthropic", "sk-ant").expect("seeded");
        store
            .set("chat:openai_compatible", "sk-groq")
            .expect("seeded");

        let cache = empty_cache();
        assert_eq!(
            resolve_stored_key(&store, &cache, "anthropic", true),
            Ok(None)
        );
        assert_eq!(resolve_stored_key(&store, &cache, "groq", true), Ok(None));
        assert_eq!(
            store.get("chat:anthropic").expect("the store answered"),
            Some("sk-ant".to_string()),
            "nothing is moved or deleted"
        );
    }

    #[test]
    fn a_stored_key_is_answered_from_the_cache_next_time() {
        let store = MemoryKeyStore::default();
        store.set("anthropic", "sk-ant").expect("seeded");
        let cache = empty_cache();

        assert_eq!(
            resolve_stored_key(&store, &cache, "anthropic", true),
            Ok(Some("sk-ant".to_string()))
        );
        // The second read asks the OS nothing.
        store.delete("anthropic").expect("removed behind the cache");
        assert_eq!(
            resolve_stored_key(&store, &cache, "anthropic", true),
            Ok(Some("sk-ant".to_string()))
        );
    }

    #[test]
    fn a_key_in_a_store_that_dies_with_the_session_is_reported_as_such() {
        let ai = AiState::with_store(Box::new(MemoryKeyStore::default()));
        ai.store.set("groq", "sk-x").expect("seeded");
        let memory = HashMap::new();
        let state = key_state(&ai, &memory, "groq", true);
        assert!(state.is_set);
        assert!(state.memory_only, "a session-only store must say so");
    }

    #[test]
    fn key_state_prefers_keychain_then_memory() {
        let mut memory = HashMap::new();
        // Nothing anywhere.
        assert_eq!(
            compute_key_state(false, &memory, "groq"),
            AiKeyState {
                is_set: false,
                memory_only: false
            }
        );
        // Memory only → set, but session-scoped.
        memory.insert("groq".to_string(), "sk-x".to_string());
        assert_eq!(
            compute_key_state(false, &memory, "groq"),
            AiKeyState {
                is_set: true,
                memory_only: true
            }
        );
        // Keychain hit wins and is not memory-only, even if memory also has one.
        assert_eq!(
            compute_key_state(true, &memory, "groq"),
            AiKeyState {
                is_set: true,
                memory_only: false
            }
        );
    }

    #[test]
    fn resolve_key_falls_back_to_memory() {
        let mut memory = HashMap::new();
        memory.insert("groq".to_string(), "from-memory".to_string());
        assert_eq!(
            resolve_key_from(Some("from-keychain".to_string()), &memory, "groq").as_deref(),
            Some("from-keychain")
        );
        assert_eq!(
            resolve_key_from(None, &memory, "groq").as_deref(),
            Some("from-memory")
        );
        assert_eq!(resolve_key_from(None, &memory, "deepseek"), None);
    }

    #[test]
    fn sanitize_redacts_urls_and_keeps_status() {
        let out = sanitize_ai_error("error sending request to https://api.groq.com/v1: 500");
        assert!(!out.contains("groq.com"), "leaked: {out}");
        assert!(out.contains("500"));
    }

    /// Spawns a one-shot TCP server that returns `response_body` after the given
    /// status line, then closes the connection. Returns the base URL.
    fn spawn_mock(status_line: &'static str, headers: &'static str, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let response = format!("{status_line}\r\n{headers}\r\n{body}");
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        format!("http://127.0.0.1:{}/v1", addr.port())
    }

    /// The frames `jotra-core` reads its Messages-API grammar against, served
    /// over a socket so the rewrite stream meets the real thing.
    const ANTHROPIC_STREAM: &str =
        include_str!("../../jotra-core/tests/fixtures/chat/anthropic-stream.sse");

    /// A key that must never reach a header it does not belong in.
    const SECRET_KEY: &str = "ZZ-rewrite-key";

    /// A mock that hands back the request bytes it read.
    fn spawn_recording_mock(
        status_line: &'static str,
        headers: &'static str,
        body: &'static str,
    ) -> (String, Arc<Mutex<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen = Arc::new(Mutex::new(String::new()));
        let recorder = seen.clone();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                if let Ok(read) = stream.read(&mut buf) {
                    *recorder.lock().expect("recorder") =
                        String::from_utf8_lossy(&buf[..read]).to_string();
                }
                let _ =
                    stream.write_all(format!("{status_line}\r\n{headers}\r\n{body}").as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://127.0.0.1:{}/v1", addr.port()), seen)
    }

    /// Runs one prepared request to the end and collects what it emitted.
    fn drain_stream(prepared: &PreparedRequest, cancel: CancellationToken) -> Vec<String> {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        block_on(async move {
            let client = build_client().expect("client");
            run_rewrite_stream(&client, prepared, &cancel, |event| {
                let mut collected = sink.lock().expect("events");
                match event {
                    StreamEvent::Chunk(text) => collected.push(format!("chunk:{text}")),
                    StreamEvent::Done { truncated: false } => collected.push("done".to_string()),
                    StreamEvent::Done { truncated: true } => collected.push("cut".to_string()),
                    StreamEvent::Error(message) => collected.push(format!("error:{message}")),
                }
            })
            .await;
        });
        Arc::try_unwrap(events)
            .expect("one reference")
            .into_inner()
            .expect("events")
    }

    fn run_against(base_url: String, cancel: CancellationToken) -> Vec<String> {
        run_with(build_client().unwrap(), base_url, cancel)
    }

    fn run_with(
        client: reqwest::Client,
        base_url: String,
        cancel: CancellationToken,
    ) -> Vec<String> {
        let cfg = custom_cfg(&base_url);
        let prepared = prepare_request(&cfg, "proofread", "hello", None, |_| None).unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_task = events.clone();
        block_on(async move {
            run_rewrite_stream(&client, &prepared, &cancel, |event| {
                let mut ev = events_task.lock().unwrap();
                match event {
                    StreamEvent::Chunk(c) => ev.push(format!("chunk:{c}")),
                    StreamEvent::Done { truncated: false } => ev.push("done".to_string()),
                    StreamEvent::Done { truncated: true } => ev.push("cut".to_string()),
                    StreamEvent::Error(m) => ev.push(format!("error:{m}")),
                }
            })
            .await;
        });
        Arc::try_unwrap(events).unwrap().into_inner().unwrap()
    }

    #[test]
    fn streams_chunks_then_done() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
                    data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n\
                    data: [DONE]\n\n";
        let base = spawn_mock(
            "HTTP/1.1 200 OK",
            "Content-Type: text/event-stream\r\nConnection: close\r\n",
            body,
        );
        let events = run_against(base, CancellationToken::new());
        assert_eq!(events, vec!["chunk:Hel", "chunk:lo", "done"]);
    }

    #[test]
    fn a_reply_the_model_did_not_finish_ends_cut() {
        let served = |body: &'static str| {
            let base = spawn_mock(
                "HTTP/1.1 200 OK",
                "Content-Type: text/event-stream\r\nConnection: close\r\n",
                body,
            );
            run_against(base, CancellationToken::new())
        };
        let at_the_ceiling = "data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n\n\
                    data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n\
                    data: [DONE]\n\n";
        assert_eq!(served(at_the_ceiling), vec!["chunk:half", "cut"]);
        let closed_mid_reply = "data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n\n";
        assert_eq!(served(closed_mid_reply), vec!["chunk:half", "cut"]);
        let closed_once_whole = "data: {\"choices\":[{\"delta\":{\"content\":\"all\"}}]}\n\n\
                    data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
        assert_eq!(served(closed_once_whole), vec!["chunk:all", "done"]);
    }

    #[test]
    fn error_status_surfaces_code() {
        let base = spawn_mock(
            "HTTP/1.1 429 Too Many Requests",
            "Content-Length: 0\r\nConnection: close\r\n",
            "",
        );
        let events = run_against(base, CancellationToken::new());
        assert_eq!(events.len(), 1);
        assert!(events[0].contains("429"), "got: {:?}", events);
    }

    #[test]
    fn refuses_redirect_and_never_resends_body() {
        // The redirect target records whether it ever receives a connection.
        let hit_target = Arc::new(AtomicBool::new(false));
        let listener_target = TcpListener::bind("127.0.0.1:0").unwrap();
        let port_target = listener_target.local_addr().unwrap().port();
        {
            let hit_target = hit_target.clone();
            std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener_target.accept() {
                    hit_target.store(true, Ordering::SeqCst);
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                }
            });
        }

        // The configured endpoint answers 307 pointing at the target host.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:{port_target}/v1/chat/completions\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let base = format!("http://127.0.0.1:{port}/v1");
        let events = run_against(base, CancellationToken::new());

        assert!(
            !hit_target.load(Ordering::SeqCst),
            "request body was re-sent to the redirect target"
        );
        assert_eq!(events.len(), 1);
        assert!(
            events[0].contains("307"),
            "expected a 307 error, got: {events:?}"
        );
    }

    fn check_against(base_url: &str, model: &str) -> AiConnectionStatus {
        check_both_against(base_url, model, model)
    }

    fn check_both_against(base_url: &str, model: &str, chat_model: &str) -> AiConnectionStatus {
        let list_url = format!("{}/models", base_url.trim_end_matches('/'));
        let (model, chat_model) = (model.to_string(), chat_model.to_string());
        block_on(async move {
            let client = build_probe_client(false).unwrap();
            let request = list_request("custom", &list_url, None, false);
            run_connection_check(&client, &request, &model, &chat_model, "127.0.0.1:0").await
        })
    }

    /// A request for a list a test serves.
    fn list_request(
        provider: &str,
        url: &str,
        api_key: Option<&str>,
        takes_key: bool,
    ) -> ListRequest {
        ListRequest {
            provider: provider.to_string(),
            url: url.to_string(),
            host: "127.0.0.1".to_string(),
            api_key: api_key.map(String::from),
            takes_key,
            goes_direct: true,
        }
    }

    fn gate_for(cfg: &AiConfig) -> Result<(), PolishError> {
        let target = polish::resolve_endpoint(&cfg.effective_base_url()).unwrap();
        probe_gate(cfg, &target)
    }

    fn hosted_cfg() -> AiConfig {
        AiConfig {
            provider: "groq".to_string(),
            ..base_cfg()
        }
    }

    #[test]
    fn unconsented_hosted_probe_is_rejected() {
        let mut cfg = hosted_cfg();
        assert_eq!(
            gate_for(&cfg).unwrap_err(),
            PolishError::ConsentRequired {
                host: "api.groq.com".to_string()
            }
        );

        // Consent to a different host must not cover this one, exactly as in
        // the rewrite guard.
        cfg.consented_hosts = vec!["api.deepseek.com".to_string()];
        assert_eq!(
            gate_for(&cfg).unwrap_err(),
            PolishError::ConsentRequired {
                host: "api.groq.com".to_string()
            }
        );
    }

    #[test]
    fn consented_hosted_probe_is_allowed() {
        let mut cfg = hosted_cfg();
        cfg.consented_hosts = vec!["api.groq.com".to_string()];
        assert_eq!(gate_for(&cfg), Ok(()));
    }

    #[test]
    fn a_consented_probe_runs_with_both_features_off() {
        // The connection is checked from the settings section before either
        // feature is switched on, so no switch gates the check.
        let mut cfg = hosted_cfg();
        cfg.rewrite.enabled = false;
        cfg.chat.enabled = false;
        cfg.consented_hosts = vec!["api.groq.com".to_string()];
        assert_eq!(gate_for(&cfg), Ok(()));
    }

    #[test]
    fn a_blocked_probe_reports_its_reason_and_the_consent_host() {
        let consent = PolishError::ConsentRequired {
            host: "api.groq.com".to_string(),
        };
        let status = blocked_probe_status(&consent, "api.groq.com");
        assert!(!status.reachable);
        assert_eq!(status.kind, "consent_required");
        // The consent key, so the line names what the user would be allowing.
        assert_eq!(status.detail, "api.groq.com");
        assert!(status.models.is_empty());
    }

    #[test]
    fn an_unconsented_hosted_list_is_refused() {
        // Gemini lists from its native path rather than from the base its chat
        // requests use, so the gate has two URLs to resolve on this row.
        let gemini = AiConfig {
            provider: "gemini".to_string(),
            ..base_cfg()
        };
        assert_eq!(
            list_gate(&gemini).unwrap_err(),
            ModelListError::ConsentRequired
        );

        let anthropic = AiConfig {
            provider: "anthropic".to_string(),
            ..base_cfg()
        };
        assert_eq!(
            list_gate(&anthropic).unwrap_err(),
            ModelListError::ConsentRequired
        );
    }

    #[test]
    fn a_consented_hosted_list_names_the_native_url() {
        let cfg = AiConfig {
            provider: "gemini".to_string(),
            consented_hosts: vec!["generativelanguage.googleapis.com".to_string()],
            ..base_cfg()
        };
        let targets = list_gate(&cfg).expect("a consented host passes");
        assert_eq!(
            targets.list_url,
            "https://generativelanguage.googleapis.com/v1beta/models"
        );
        assert!(targets.list.is_hosted);
    }

    #[test]
    fn a_local_list_needs_no_consent() {
        let cfg = base_cfg();
        assert!(cfg.consented_hosts.is_empty());
        let targets = list_gate(&cfg).expect("a local row reaches nobody");
        assert_eq!(targets.list_url, "http://127.0.0.1:11434/api/tags");
        assert!(!targets.list.is_hosted);
    }

    #[test]
    fn a_hand_typed_remote_http_list_is_refused_however_it_was_consented() {
        let mut cfg = custom_cfg("http://models.example.com/v1");
        cfg.consented_hosts = vec!["models.example.com".to_string()];
        assert_eq!(list_gate(&cfg).unwrap_err(), ModelListError::Unreachable);
    }

    #[test]
    fn a_refused_list_never_reads_the_key() {
        let reads = std::cell::Cell::new(0);
        let cfg = AiConfig {
            provider: "anthropic".to_string(),
            ..base_cfg()
        };

        let refused = gated_list_key(&cfg, |_| {
            reads.set(reads.get() + 1);
            Some("a key".to_string())
        });
        assert_eq!(refused.unwrap_err(), ModelListError::ConsentRequired);
        assert_eq!(
            reads.get(),
            0,
            "the keychain was read for a list that was never sent"
        );

        let consented = AiConfig {
            consented_hosts: vec!["api.anthropic.com".to_string()],
            ..cfg
        };
        let (targets, key) = gated_list_key(&consented, |provider| {
            reads.set(reads.get() + 1);
            Some(format!("key for {provider}"))
        })
        .expect("a consented host passes");
        assert_eq!(reads.get(), 1);
        assert_eq!(key.as_deref(), Some("key for anthropic"));
        assert_eq!(targets.list_url, "https://api.anthropic.com/v1/models");
    }

    #[test]
    fn a_list_from_a_typed_address_on_this_machine_reads_no_key() {
        let reads = std::cell::Cell::new(0);
        let (_, key) = gated_list_key(&custom_cfg("http://localhost:8080/v1"), |_| {
            reads.set(reads.get() + 1);
            Some("a key".to_string())
        })
        .expect("a local row passes");
        assert_eq!(reads.get(), 0);
        assert_eq!(key, None);
    }

    #[test]
    fn the_list_and_probe_budgets_are_the_ones_the_record_names() {
        // ADR-040 sections 3 and 12: a model list gets 5 seconds, every page.
        assert_eq!(MODEL_LIST_TIMEOUT, Duration::from_secs(5));
        // ADR-040 section 4: each knock on a local runtime gets 1 second.
        assert_eq!(LOCAL_PROBE_TIMEOUT, Duration::from_secs(1));
    }

    #[test]
    fn local_probe_is_never_gated() {
        let mut cfg = base_cfg();
        assert!(cfg.consented_hosts.is_empty());
        assert_eq!(gate_for(&cfg), Ok(()));
        cfg.rewrite.enabled = false;
        assert_eq!(gate_for(&cfg), Ok(()));
    }

    #[test]
    fn connection_reachable_lists_model() {
        let base = spawn_mock(
            "HTTP/1.1 200 OK",
            "Content-Type: application/json\r\nConnection: close\r\n",
            "{\"data\":[{\"id\":\"llama3\"},{\"id\":\"mistral\"}]}",
        );
        let status = check_against(&base, "llama3");
        assert!(status.reachable);
        assert_eq!(status.model_listed, Some(true));
        assert_eq!(status.kind, "ok");
        // Sorted, and the full list is exposed for the picker.
        assert_eq!(
            status.models,
            vec!["llama3".to_string(), "mistral".to_string()]
        );
    }

    #[test]
    fn connection_reachable_model_missing() {
        let base = spawn_mock(
            "HTTP/1.1 200 OK",
            "Content-Type: application/json\r\nConnection: close\r\n",
            "{\"data\":[{\"id\":\"mistral\"}]}",
        );
        let status = check_against(&base, "llama3");
        assert!(status.reachable);
        assert_eq!(status.model_listed, Some(false));
        assert_eq!(status.kind, "model_missing");
        assert_eq!(status.detail, "llama3");
    }

    #[test]
    fn check_connection_validates_the_chat_model_too() {
        let base = spawn_mock(
            "HTTP/1.1 200 OK",
            "Content-Type: application/json\r\nConnection: close\r\n",
            "{\"data\":[{\"id\":\"llama3\"}]}",
        );
        // The connection's model is listed and the chat's own is not. The
        // check names the id that would fail on the next send, because that is
        // the request the person is about to make.
        let status = check_both_against(&base, "llama3", "qwen2.5-coder:0.5b");
        assert!(status.reachable);
        assert_eq!(status.model_listed, Some(false));
        assert_eq!(status.kind, "model_missing");
        assert_eq!(status.detail, "qwen2.5-coder:0.5b");

        let both = spawn_mock(
            "HTTP/1.1 200 OK",
            "Content-Type: application/json\r\nConnection: close\r\n",
            "{\"data\":[{\"id\":\"llama3\"},{\"id\":\"mistral\"}]}",
        );
        let ok = check_both_against(&both, "llama3", "mistral");
        assert_eq!(ok.kind, "ok");
        assert_eq!(ok.model_listed, Some(true));
    }

    #[test]
    fn model_catalog_carries_the_provider_it_was_read_for() {
        let live = catalog_for("ollama", Ok(vec!["qwen3:4b".to_string()]));
        assert_eq!(live.provider, "ollama");
        assert_eq!(live.source, CatalogSource::Live);
        assert!(live.error.is_none());

        // A list that could not be read still answers for its provider, with
        // the table's suggestions and the reason the account's own is missing.
        let failed = catalog_for("deepseek", Err(ModelListError::Unauthorized));
        assert_eq!(failed.provider, "deepseek");
        assert_eq!(failed.source, CatalogSource::Curated);
        assert_eq!(failed.models, ["deepseek-flash", "deepseek-v4-pro"]);
        assert_eq!(failed.error, Some(ModelListError::Unauthorized));

        // What the session holds is keyed by the provider it was read for, so
        // a send under another provider finds nothing rather than the wrong
        // list, and suggestions are never held at all.
        let ai = AiState::with_store(Box::new(MemoryKeyStore::default()));
        ai.remember_catalog(live);
        assert!(ai.live_catalog("ollama").is_some());
        assert!(ai.live_catalog("deepseek").is_none());
        ai.remember_catalog(failed);
        assert!(ai.live_catalog("deepseek").is_none());
    }

    #[test]
    fn a_refused_list_says_whether_its_key_was_wrong_missing_or_never_sent() {
        let refusal = |cfg: &AiConfig, api_key: Option<&str>| {
            let list_url = cfg.effective_base_url();
            let list = polish::resolve_endpoint(&list_url).expect("an address");
            let targets = ListTargets { list, list_url };
            ListRequest::new(cfg, targets, api_key.map(String::from)).refusal()
        };
        let jan = AiConfig {
            provider: "jan".to_string(),
            ..base_cfg()
        };
        for cfg in [jan, hosted_cfg(), custom_cfg("https://10.0.0.5/v1")] {
            assert_eq!(refusal(&cfg, Some("k")), ModelListError::Unauthorized);
            assert_eq!(refusal(&cfg, None), ModelListError::KeyRequired);
        }
        for base in ["http://localhost:1338/v1", "http://10.0.0.5:11434/v1"] {
            assert_eq!(
                refusal(&custom_cfg(base), None),
                ModelListError::KeyWithheld,
                "{base}"
            );
        }
    }

    #[test]
    fn a_check_the_server_turns_down_says_what_became_of_the_key() {
        for status_line in ["HTTP/1.1 401 Unauthorized", "HTTP/1.1 403 Forbidden"] {
            for (api_key, takes_key, kind) in [
                (Some("k"), true, "unauthorized"),
                (None, true, "key_required"),
                (None, false, "key_withheld"),
            ] {
                let base = spawn_mock(
                    status_line,
                    "Content-Length: 0\r\nConnection: close\r\n",
                    "",
                );
                let url = format!("{base}/models");
                let status = block_on(async move {
                    let request = list_request("jan", &url, api_key, takes_key);
                    let client = build_probe_client(true).expect("client");
                    run_connection_check(&client, &request, "llama3", "llama3", "127.0.0.1:0").await
                });
                assert!(status.reachable);
                assert_eq!(status.model_listed, None);
                assert_eq!(status.kind, kind);
                // The host, not the code: the list answers one refusal for 401
                // and 403 alike, and the row names who asked for the key.
                assert_eq!(status.detail, "127.0.0.1:0");
            }
        }
    }

    #[test]
    fn a_typed_address_on_this_machine_that_asks_for_a_key_is_told_apart() {
        let turned_down = || {
            spawn_mock(
                "HTTP/1.1 401 Unauthorized",
                "Content-Length: 0\r\nConnection: close\r\n",
                "",
            )
        };
        let base = turned_down();
        let status =
            block_on(prepare_check(&custom_cfg(&base), |_| panic!("no key is read")).run());
        assert_eq!(status.kind, "key_withheld");
        assert!(
            base.contains(&format!("//{}/", status.detail)),
            "{} is not the address",
            status.detail
        );

        let cfg = custom_cfg(&turned_down());
        let listed = block_on(prepare_catalog(&cfg, |_| panic!("no key is read")).read());
        assert_eq!(listed.error, Some(ModelListError::KeyWithheld));
    }

    #[test]
    fn connection_refused_when_nothing_listens() {
        // Bind then drop to obtain a port with no listener.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let base = format!("http://127.0.0.1:{port}/v1");
        let status = check_against(&base, "llama3");
        assert!(!status.reachable);
        assert_eq!(status.kind, "refused");
    }

    #[test]
    fn a_body_that_is_not_a_model_list_is_a_malformed_answer() {
        let base = spawn_mock(
            "HTTP/1.1 200 OK",
            "Content-Type: application/json\r\nConnection: close\r\n",
            "not json",
        );
        let status = check_against(&base, "llama3");
        assert!(status.reachable);
        assert_eq!(status.kind, "error");
        assert!(status.models.is_empty());
    }

    #[test]
    fn a_transport_failure_is_read_as_one_of_two_things() {
        assert_eq!(
            list_error_for(TransportFailure::Timeout),
            ModelListError::Timeout
        );
        assert_eq!(
            list_error_for(TransportFailure::Connect),
            ModelListError::Unreachable
        );
        assert_eq!(
            list_error_for(TransportFailure::Other),
            ModelListError::Unreachable
        );
    }

    #[test]
    fn a_status_says_whether_the_key_or_the_server_was_the_trouble() {
        assert_eq!(list_error_for_status(200), None);
        assert_eq!(list_error_for_status(204), None);
        assert_eq!(
            list_error_for_status(401),
            Some(ModelListError::Unauthorized)
        );
        assert_eq!(
            list_error_for_status(403),
            Some(ModelListError::Unauthorized)
        );
        assert_eq!(
            list_error_for_status(500),
            Some(ModelListError::Status { code: 500 })
        );
        assert_eq!(
            list_error_for_status(404),
            Some(ModelListError::Status { code: 404 })
        );
    }

    /// One page of the Anthropic list, with the cursor that follows it.
    fn anthropic_page(ids: &[&str], has_more: bool) -> String {
        let rows: Vec<String> = ids
            .iter()
            .map(|id| format!("{{\"id\":\"{id}\",\"display_name\":\"{id}\"}}"))
            .collect();
        let last = ids.last().copied().unwrap_or_default();
        format!(
            "{{\"data\":[{}],\"has_more\":{has_more},\"last_id\":\"{last}\"}}",
            rows.join(",")
        )
    }

    /// Runs the driver over recorded pages, handing back what it read and the
    /// cursor each page was asked for.
    fn pages_of(bodies: Vec<String>) -> (Result<Vec<String>, ModelListError>, Vec<Option<String>>) {
        let served = Mutex::new((0usize, bodies, Vec::<Option<String>>::new()));
        let ids = block_on(collect_list_pages(ListFamily::Anthropic, |cursor| {
            let mut state = served.lock().expect("served");
            let (index, bodies, cursors) = &mut *state;
            cursors.push(cursor);
            let body = bodies
                .get(*index)
                .cloned()
                .unwrap_or_else(|| anthropic_page(&[], false));
            *index += 1;
            std::future::ready(Ok(body))
        }));
        let cursors = served.into_inner().expect("served").2;
        (ids, cursors)
    }

    #[test]
    fn a_list_that_fits_on_one_page_is_read_once() {
        let (ids, cursors) = pages_of(vec![anthropic_page(&["claude-b", "claude-a"], false)]);
        assert_eq!(
            ids.expect("ids"),
            vec!["claude-a".to_string(), "claude-b".to_string()]
        );
        assert_eq!(cursors, vec![None]);
    }

    #[test]
    fn a_cursor_is_followed_to_the_end_of_the_list() {
        let (ids, cursors) = pages_of(vec![
            anthropic_page(&["a"], true),
            anthropic_page(&["b"], true),
            anthropic_page(&["c"], false),
        ]);
        assert_eq!(
            ids.expect("ids"),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        // Each page is asked for with the cursor the page before it answered,
        // which is the half of pagination a growing list depends on.
        assert_eq!(
            cursors,
            vec![None, Some("a".to_string()), Some("b".to_string())]
        );
    }

    #[test]
    fn a_page_that_is_not_a_list_ends_the_read() {
        let (ids, cursors) = pages_of(vec![
            anthropic_page(&["a"], true),
            "{\"nonsense\":true}".to_string(),
        ]);
        assert_eq!(ids.expect_err("stopped"), ModelListError::Malformed);
        assert_eq!(
            cursors.len(),
            2,
            "the read stopped where it could not parse"
        );
    }

    #[test]
    fn an_endless_cursor_stops_at_the_page_cap() {
        // Every page says there is another, which a provider answering its own
        // cursor forever would. The read ends and the picker still opens.
        let forever: Vec<String> = (0..MAX_LIST_PAGES + 10)
            .map(|n| anthropic_page(&[&format!("m{n:02}")], true))
            .collect();
        let (ids, cursors) = pages_of(forever);
        assert_eq!(ids.expect("ids").len(), MAX_LIST_PAGES);
        assert_eq!(cursors.len(), MAX_LIST_PAGES);
    }

    #[test]
    fn a_page_url_carries_the_cursor_its_family_asks_for() {
        let anthropic = list_page_url(
            ListFamily::Anthropic,
            "https://api.anthropic.com/v1/models",
            Some("sk-ant"),
            Some("model-42"),
        )
        .expect("url");
        assert!(anthropic.contains("limit=1000"), "{anthropic}");
        assert!(anthropic.contains("after_id=model-42"), "{anthropic}");
        // The key rides a header on this wire, never the query.
        assert!(!anthropic.contains("sk-ant"), "{anthropic}");

        let openai = list_page_url(
            ListFamily::OpenAi,
            "https://api.openai.com/v1/models",
            Some("sk-openai"),
            None,
        )
        .expect("url");
        assert_eq!(openai, "https://api.openai.com/v1/models");
    }

    #[test]
    fn a_gemini_failure_names_neither_the_query_nor_the_key() {
        const KEY: &str = "ZZ-gemini-key-that-must-never-be-logged";
        let url = list_page_url(
            ListFamily::Gemini,
            "https://generativelanguage.googleapis.com/v1beta/models",
            Some(KEY),
            Some("page-2"),
        )
        .expect("url");
        assert!(url.contains("pageSize=1000"), "{url}");
        assert!(url.contains("pageToken=page-2"), "{url}");
        assert!(url.contains(KEY), "the key rides the query on this wire");

        // Everything the failure of that request can be, as the frontend and
        // the log see it.
        for error in [
            list_error_for(TransportFailure::Timeout),
            list_error_for(TransportFailure::Connect),
            ModelListError::Unauthorized,
            ModelListError::KeyRequired,
            ModelListError::KeyWithheld,
            ModelListError::Malformed,
            ModelListError::Status { code: 500 },
        ] {
            let sentence = error.to_string();
            assert!(!sentence.contains(KEY), "{sentence}");
            assert!(!sentence.contains("key="), "{sentence}");
            assert!(!sentence.contains("http"), "{sentence}");
            assert!(!list_error_kind(&error).contains(KEY));
        }
        // And the one place a raw client error could carry it.
        assert!(
            !sanitize_ai_error(&format!("error sending request for url ({url})")).contains(KEY)
        );
    }

    #[test]
    fn a_gemini_body_answers_its_own_cursor() {
        assert_eq!(
            next_page_token("{\"models\":[],\"nextPageToken\":\"abc\"}"),
            Some("abc".to_string())
        );
        assert_eq!(next_page_token("{\"models\":[]}"), None);
        assert_eq!(next_page_token("{\"nextPageToken\":\"\"}"), None);
        assert_eq!(next_page_token("not json"), None);
    }

    /// A socket that answers one request with `status_line` and a tiny body,
    /// handing back the raw request bytes it read.
    fn spawn_knock_target(status_line: &'static str) -> (String, Arc<Mutex<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen = Arc::new(Mutex::new(String::new()));
        let recorder = seen.clone();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                if let Ok(read) = stream.read(&mut buf) {
                    *recorder.lock().expect("recorder") =
                        String::from_utf8_lossy(&buf[..read]).to_string();
                }
                let _ = stream.write_all(
                    format!("{status_line}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}")
                        .as_bytes(),
                );
                let _ = stream.flush();
            }
        });
        (format!("http://127.0.0.1:{}/api/tags", addr.port()), seen)
    }

    /// An address with nothing behind it.
    fn dead_url() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        format!("http://127.0.0.1:{port}/v1/models")
    }

    #[test]
    fn a_runtime_that_answers_is_running_and_one_that_does_not_is_not() {
        let (alive, seen) = spawn_knock_target("HTTP/1.1 200 OK");
        let dead = dead_url();
        let probe = block_on(probe_local_at(LocalProbeUrls {
            ollama: &alive,
            lmstudio: &dead,
            llamacpp: &dead,
            jan: &dead,
        }));
        assert!(probe.ollama, "a 200 on the port is a running runtime");
        assert!(!probe.lmstudio, "nothing listens on that port");
        assert!(!probe.llamacpp && !probe.jan);

        // The knock carries the request line and no credential of any kind.
        let request = seen.lock().expect("seen").clone();
        assert!(request.starts_with("GET /api/tags HTTP/1.1"), "{request}");
        // The knock is the request line and what the client will not leave
        // out: an empty user-agent, `accept`, and the host it is dialling.
        let headers: Vec<String> = request
            .lines()
            .skip(1)
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.split(':').next().unwrap_or_default().to_lowercase())
            .collect();
        assert_eq!(headers, vec!["accept", "user-agent", "host"], "{request}");
        assert!(request.contains("user-agent: \r\n"), "{request}");
        assert!(
            !request.to_lowercase().contains("authorization"),
            "{request}"
        );
        assert!(!request.to_lowercase().contains("cookie"), "{request}");
        assert!(!request.to_lowercase().contains("x-api-key"), "{request}");
    }

    #[test]
    fn a_runtime_that_answers_an_error_is_not_running() {
        let (refusing, _seen) = spawn_knock_target("HTTP/1.1 500 Internal Server Error");
        let dead = dead_url();
        let probe = block_on(probe_local_at(LocalProbeUrls {
            ollama: &refusing,
            lmstudio: &dead,
            llamacpp: &dead,
            jan: &dead,
        }));
        assert!(!probe.ollama);
    }

    #[test]
    fn a_runtime_that_refuses_the_keyless_knock_is_running() {
        let (wants_key, _seen) = spawn_knock_target("HTTP/1.1 401 Unauthorized");
        let (forbids, _seen_forbids) = spawn_knock_target("HTTP/1.1 403 Forbidden");
        let dead = dead_url();
        let probe = block_on(probe_local_at(LocalProbeUrls {
            ollama: &dead,
            lmstudio: &forbids,
            llamacpp: &dead,
            jan: &wants_key,
        }));
        assert!(probe.jan && probe.lmstudio);
        assert!(!probe.ollama && !probe.llamacpp);
    }

    #[test]
    fn llama_cpp_and_jan_are_knocked_on_their_own_ports() {
        let (llamacpp, seen_llamacpp) = spawn_knock_target("HTTP/1.1 200 OK");
        let (jan, seen_jan) = spawn_knock_target("HTTP/1.1 200 OK");
        let dead = dead_url();
        let probe = block_on(probe_local_at(LocalProbeUrls {
            ollama: &dead,
            lmstudio: &dead,
            llamacpp: &llamacpp,
            jan: &jan,
        }));
        assert!(probe.llamacpp && probe.jan);
        assert!(!probe.ollama && !probe.lmstudio);
        for seen in [seen_llamacpp, seen_jan] {
            let request = seen.lock().expect("seen").clone();
            assert!(
                !request.to_lowercase().contains("authorization"),
                "{request}"
            );
        }

        let urls = LocalProbeUrls::DEFAULT;
        assert_eq!(urls.llamacpp, "http://127.0.0.1:8080/v1/models");
        assert_eq!(urls.jan, "http://127.0.0.1:1337/v1/models");
        for (id, url) in [
            ("ollama", urls.ollama),
            ("lmstudio", urls.lmstudio),
            ("llamacpp", urls.llamacpp),
            ("jan", urls.jan),
        ] {
            let row = providers::provider(id).expect("a local row");
            assert_eq!(row.probe_port, Some(polish_port(url)), "{id}");
            assert_eq!(row.models_url, url, "{id} lists where it is knocked");
        }
        let json = serde_json::to_value(probe).expect("serialised");
        for row in providers::PROVIDERS
            .iter()
            .filter(|row| row.group == providers::ProviderGroup::Local)
        {
            assert!(json.get(row.id).is_some(), "the probe answers {}", row.id);
        }
    }

    fn polish_port(url: &str) -> u16 {
        url::Url::parse(url).expect("url").port().expect("port")
    }

    #[test]
    fn model_listed_among_handles_empty_and_missing() {
        let ids = vec!["a".to_string()];
        assert_eq!(model_listed_among(&ids, ""), None);
        assert_eq!(model_listed_among(&[], "a"), None);
        assert_eq!(model_listed_among(&ids, "a"), Some(true));
        assert_eq!(model_listed_among(&ids, "b"), Some(false));
    }

    #[test]
    fn precancelled_stream_emits_nothing() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\ndata: [DONE]\n\n";
        let base = spawn_mock(
            "HTTP/1.1 200 OK",
            "Content-Type: text/event-stream\r\nConnection: close\r\n",
            body,
        );
        let cancel = CancellationToken::new();
        cancel.cancel();
        let events = run_against(base, cancel);
        assert!(events.is_empty(), "cancelled stream emitted: {:?}", events);
    }

    /// A hosted row, allowed and keyed, for the body each host is sent.
    fn hosted(provider: &str, model: &str) -> AiConfig {
        let mut cfg = AiConfig {
            provider: provider.to_string(),
            model: model.to_string(),
            ..base_cfg()
        };
        let host = polish::resolve_endpoint(&cfg.effective_base_url())
            .expect("the row resolves")
            .host;
        cfg.consented_hosts = vec![host];
        cfg
    }

    #[test]
    fn a_rewrite_sent_where_temperature_is_refused_carries_none() {
        // OpenAI's reasoning models and current Claude models answer 400 to
        // any temperature but their own.
        for (provider, model) in [("openai", "gpt-5-mini"), ("anthropic", "claude-haiku-4-5")] {
            let prepared = prepare_request(
                &hosted(provider, model),
                "proofread",
                "teh text",
                None,
                |_| Some("k".to_string()),
            )
            .expect("prepared");
            assert!(
                prepared.body.get("temperature").is_none(),
                "{provider}: {}",
                prepared.body
            );
        }
        // A GPT-5 model refuses `max_tokens` too, and a rewrite sends OpenAI no
        // ceiling at all.
        let openai = prepare_request(
            &hosted("openai", "gpt-5-mini"),
            "proofread",
            "teh text",
            None,
            |_| Some("k".to_string()),
        )
        .expect("prepared");
        assert!(openai.body.get("max_tokens").is_none(), "{}", openai.body);
        let mut typed = custom_cfg("https://api.openai.com/v1");
        typed.consented_hosts = vec!["api.openai.com".to_string()];
        let prepared = prepare_request(&typed, "proofread", "teh text", None, |_| {
            Some("k".to_string())
        })
        .expect("prepared");
        assert!(
            prepared.body.get("temperature").is_none(),
            "{}",
            prepared.body
        );

        // Everywhere else the low temperature that keeps a proofread faithful
        // is still sent.
        for cfg in [
            base_cfg(),
            hosted("groq", "a-model"),
            hosted("gemini", "a-model"),
        ] {
            let prepared = prepare_request(&cfg, "proofread", "teh text", None, |_| {
                Some("k".to_string())
            })
            .expect("prepared");
            let sent = prepared.body["temperature"]
                .as_f64()
                .expect("a temperature");
            assert!((sent - 0.3).abs() < 1e-6, "{}: {sent}", cfg.provider);
        }
    }

    #[test]
    fn a_rewrite_refusal_reads_as_the_providers_reason() {
        let base = spawn_mock(
            "HTTP/1.1 401 Unauthorized",
            "Content-Type: application/json\r\nConnection: close\r\n",
            r#"{"error":{"message":"Incorrect API key provided: ZZ-server-text","type":"invalid_request_error","code":"invalid_api_key"}}"#,
        );
        let events = run_against(base, CancellationToken::new());
        assert_eq!(
            events,
            vec![
                "error:Custom (OpenAI-compatible) rejected the request (401): the API key was not accepted."
                    .to_string()
            ]
        );
    }

    #[test]
    fn a_line_that_never_ends_is_not_held_past_the_cap() {
        let mut stream = SseLines::default();
        let chunk = vec![b'x'; 64 * 1024];
        let fits = MAX_SSE_LINE_BYTES / chunk.len();
        for _ in 0..fits {
            assert_eq!(stream.push(&chunk), Ok(Vec::new()));
        }
        assert_eq!(stream.push(&chunk), Err(LineTooLong));
    }

    #[test]
    fn a_line_as_long_as_the_cap_is_still_read() {
        let mut stream = SseLines::default();
        let mut line = vec![b'x'; MAX_SSE_LINE_BYTES];
        line.push(b'\n');
        let lines = stream.push(&line).expect("a line at the cap");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].len(), MAX_SSE_LINE_BYTES);
    }

    #[test]
    fn a_rewrite_whose_host_never_ends_a_line_fails_once() {
        let body: &'static str = Box::leak("x".repeat(2 * MAX_SSE_LINE_BYTES).into_boxed_str());
        let base = spawn_mock(
            "HTTP/1.1 200 OK",
            "Content-Type: text/event-stream\r\nConnection: close\r\n",
            body,
        );
        let events = run_against(base, CancellationToken::new());
        assert_eq!(events, vec![format!("error:{LINE_TOO_LONG}")]);
    }

    /// A Gemini list that moves the paused clock on by `page_takes` before it
    /// answers each page, and always has another. `asked` counts the pages.
    async fn serve_slow_pages(
        listener: tokio::net::TcpListener,
        page_takes: Duration,
        asked: Arc<AtomicUsize>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        'serve: loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut head = Vec::new();
            let mut buf = [0u8; 4096];
            while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => continue 'serve,
                    Ok(read) => head.extend_from_slice(&buf[..read]),
                }
            }
            let page = asked.fetch_add(1, Ordering::SeqCst);
            tokio::time::advance(page_takes).await;
            let body = format!(
                r#"{{"models":[{{"name":"models/m-{page}","supportedGenerationMethods":["generateContent"]}}],"nextPageToken":"p{page}"}}"#
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    }

    #[test]
    fn a_list_is_read_inside_one_budget_however_many_pages_it_has() {
        // Each page takes well under the budget; twenty of them do not fit it.
        let page_takes = Duration::from_millis(250);
        let budget = Duration::from_secs(1);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("a test runtime");
        let asked = Arc::new(AtomicUsize::new(0));
        let (listed, took) = runtime.block_on(async {
            // A running blocking task keeps the paused clock from jumping to the
            // budget while a page is on the wire, so only the host moves it.
            let (release, held) = std::sync::mpsc::channel::<()>();
            let hold = tokio::task::spawn_blocking(move || {
                let _ = held.recv();
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let port = listener.local_addr().expect("addr").port();
            tokio::spawn(serve_slow_pages(listener, page_takes, asked.clone()));
            // No timeouts of the client's own, so only the list's budget ends it.
            let client = client_builder(true).build().expect("client");
            let url = format!("http://127.0.0.1:{port}/v1beta/models");
            let started = tokio::time::Instant::now();
            let request = list_request("gemini", &url, Some("k"), true);
            let listed = fetch_model_ids(&client, &request, budget).await;
            let took = started.elapsed();
            drop(release);
            hold.await.expect("the hold ends");
            (listed, took)
        });
        assert_eq!(listed, Err(ModelListError::Timeout));
        assert_eq!(took, budget, "the list gave up after {took:?}");
        assert_eq!(
            asked.load(Ordering::SeqCst),
            4,
            "the list asked for pages past its budget"
        );
    }

    /// A host that takes the request and says nothing.
    fn spawn_silent() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                std::thread::sleep(Duration::from_secs(30));
            }
        });
        format!("http://127.0.0.1:{port}/v1")
    }

    #[test]
    fn a_rewrite_stopped_before_the_first_byte_ends_at_once() {
        let base = spawn_silent();
        let cancel = CancellationToken::new();
        let (finished, ended) = std::sync::mpsc::channel();
        let task_cancel = cancel.clone();
        std::thread::spawn(move || {
            let events = run_against(base, task_cancel);
            let _ = finished.send(events);
        });
        std::thread::sleep(Duration::from_millis(300));
        let stopped_at = std::time::Instant::now();
        cancel.cancel();
        let events = ended
            .recv_timeout(Duration::from_secs(5))
            .expect("the stop ended a rewrite that had not started arriving");
        assert!(stopped_at.elapsed() < Duration::from_secs(2));
        assert!(events.is_empty(), "a stopped rewrite emitted {events:?}");
    }
}
