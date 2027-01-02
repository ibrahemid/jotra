//! What the app does with the text `jotra rewrite` hands it.
//!
//! The command leaves the order in `rewrite-orders/` and the ask in
//! `open-requests/`, where the requests watcher finds it ([`crate::instance`]).
//! The app holds it to what its own Rewrite is held to: the switch, the model,
//! the key and the person's word to send text to the host. The window is left
//! where it is and the order opens nothing.
//!
//! The command holds a file of its own for as long as it is there
//! ([`jotra_storage::rewrite_order`]). Once it lets go, however it ended, the
//! rewrite is stopped and everything it left on disk is removed.

use std::path::{Path, PathBuf};
use std::time::Duration;

use jotra_ai::connection::prepare_on_device;
use jotra_ai::whole_reply::{rewrite_hosted, WholeReply, ORDER_ACTION};
use jotra_core::ai::on_device;
use jotra_core::config::AiConfig;
use jotra_core::instance::RewriteAsk;
use jotra_core::rewrite_order::{RewriteAnswer, RewriteOrder};
use jotra_storage::instance::HeldFile;
use jotra_storage::rewrite_order::{
    clear_orders, hold_app, is_command_there, take_order, withdraw, write_answer,
};
use tauri::{AppHandle, Manager};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::commands::ai::key_for;
use crate::poison::recover_poison;
use crate::state::AppState;

/// How often the app looks whether the command it works for is still there.
const COMMAND_POLL: Duration = Duration::from_millis(250);

/// Takes the order `ask` names and answers it off this thread.
pub fn start_order(app: &AppHandle, ask: &RewriteAsk) {
    let state = app.state::<AppState>();
    let Some(taken) = TakenOrder::take(&state.jotra_dir, &ask.token) else {
        return;
    };
    let config = recover_poison(state.config.lock(), "rewrite_order::start_order")
        .ai
        .clone();
    let app = app.clone();
    // The key store can wait for its password, which an async worker must not.
    tauri::async_runtime::spawn_blocking(move || {
        tauri::async_runtime::block_on(taken.answer(config, |account| key_for(&app, account)));
    });
}

/// Removes what the texts of commands that have ended left, as the app quits. A
/// command still there keeps its files, and takes the answer left for it.
pub fn clear_at_quit(state: &AppState) {
    clear_orders(&state.jotra_dir);
}

/// A text the app has taken from a command, and works on until it is answered.
pub struct TakenOrder {
    jotra_dir: PathBuf,
    token: String,
    order: RewriteOrder,
    working: HeldFile,
}

impl TakenOrder {
    /// Takes the text waiting under `token`, or `None` when there is none to
    /// work on. A text whose command has ended is removed unsent.
    pub fn take(jotra_dir: &Path, token: &str) -> Option<Self> {
        // Held before the text is taken: to the command, a text that is gone
        // with this file free is one the app is done with.
        let working = match hold_app(jotra_dir, token) {
            Ok(working) => working,
            Err(error) => {
                warn!(%error, "a rewrite could not be started");
                return None;
            }
        };
        if !is_command_there(jotra_dir, token) {
            info!("a rewrite was dropped because its command has ended");
            withdraw(jotra_dir, token);
            return None;
        }
        let Some(order) = take_order(jotra_dir, token) else {
            warn!("a rewrite was asked for with no text to take");
            return None;
        };
        info!(
            text_len = order.text.len(),
            "starting a rewrite for the command line"
        );
        Some(Self {
            jotra_dir: jotra_dir.to_path_buf(),
            token: token.to_string(),
            order,
            working,
        })
    }

    /// Rewrites the text over the connection `config` names, leaves the answer,
    /// and once the command has ended removes what is left of both.
    ///
    /// A command that ends first stops the rewrite. `lookup_key` maps a
    /// provider id to its key.
    pub async fn answer(self, config: AiConfig, lookup_key: impl FnOnce(&str) -> Option<String>) {
        let Self {
            jotra_dir,
            token,
            order,
            working,
        } = self;
        let command_ended = CancellationToken::new();
        tauri::async_runtime::spawn(cancel_once_ended(
            jotra_dir.clone(),
            token.clone(),
            command_ended.clone(),
        ));
        // Awaited to its end: a dropped on-device request keeps running.
        let answer = if on_device::is_on_device(&config.provider) {
            rewrite_on_device(&config, order, &command_ended).await
        } else {
            rewrite_hosted(&config, order, &command_ended, lookup_key).await
        };
        if command_ended.is_cancelled() {
            info!("a rewrite was stopped because its command has ended");
        } else if let Err(error) = write_answer(&jotra_dir, &token, &answer) {
            warn!(%error, "a rewrite could not be answered");
        }
        // Let go of after the answer is left: to the command, this file held
        // is an answer still to come.
        drop(working);
        command_ended.cancelled().await;
        withdraw(&jotra_dir, &token);
    }
}

/// Cancels `command_ended` once the command waiting on `token` is gone.
async fn cancel_once_ended(jotra_dir: PathBuf, token: String, command_ended: CancellationToken) {
    while is_command_there(&jotra_dir, &token) {
        tokio::time::sleep(COMMAND_POLL).await;
    }
    command_ended.cancel();
}

async fn rewrite_on_device(
    config: &AiConfig,
    order: RewriteOrder,
    cancel: &CancellationToken,
) -> RewriteAnswer {
    let RewriteOrder { instruction, text } = order;
    let request = match prepare_on_device(config, ORDER_ACTION, &text, Some(instruction)) {
        Ok(request) => request,
        Err(error) => return RewriteAnswer::refused(error),
    };
    let mut reply = WholeReply::default();
    crate::on_device::run_rewrite(&request, cancel, |event| reply.push(event)).await;
    reply.into_answer()
}
