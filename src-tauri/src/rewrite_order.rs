//! What the app does with the text `jotra rewrite` hands it.
//!
//! The command leaves the order in `rewrite-orders/` and the ask in
//! `open-requests/`, where the requests watcher finds it ([`crate::instance`]).
//! The app holds it to what its own Rewrite is held to: the switch, the model,
//! the key and the person's word to send text to the host. The window is left
//! where it is and the order opens nothing.

use std::path::PathBuf;
use std::time::Duration;

use jotra_ai::connection::{
    build_client_for, prepare_on_device, prepare_request, run_rewrite_stream,
};
use jotra_ai::whole_reply::WholeReply;
use jotra_core::ai::on_device;
use jotra_core::instance::RewriteAsk;
use jotra_core::rewrite_order::{RewriteAnswer, RewriteOrder, REWRITE_WAIT};
use tauri::{AppHandle, Manager};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::commands::ai::key_for;
use crate::poison::recover_poison;
use crate::state::AppState;

/// The rewrite an order asks for.
const ACTION: &str = "custom";

/// How long an answer waits to be taken before it is removed, for a command
/// that ended while its text was being rewritten.
const ANSWER_KEPT: Duration = Duration::from_secs(30);

/// Takes the order `ask` names and answers it off this thread.
pub fn start_order(app: &AppHandle, ask: &RewriteAsk) {
    let jotra_dir = app.state::<AppState>().jotra_dir.clone();
    let Some(order) = jotra_storage::rewrite_order::take_order(&jotra_dir, &ask.token) else {
        warn!("a rewrite was asked for with no text to take");
        return;
    };
    info!(
        text_len = order.text.len(),
        "starting a rewrite for the command line"
    );
    let app = app.clone();
    let token = ask.token.clone();
    tauri::async_runtime::spawn(async move {
        let answer = tokio::time::timeout(REWRITE_WAIT, rewrite(&app, order))
            .await
            .unwrap_or_else(|_| refused("The rewrite took too long."));
        leave_answer(jotra_dir, &token, &answer, ANSWER_KEPT).await;
    });
}

fn refused(reason: impl ToString) -> RewriteAnswer {
    RewriteAnswer::NotRewritten {
        reason: reason.to_string(),
    }
}

async fn rewrite(app: &AppHandle, order: RewriteOrder) -> RewriteAnswer {
    let config = {
        let state = app.state::<AppState>();
        let guard = recover_poison(state.config.lock(), "rewrite_order::rewrite");
        guard.ai.clone()
    };
    let RewriteOrder { instruction, text } = order;
    let cancel = CancellationToken::new();
    let mut reply = WholeReply::default();

    if on_device::is_on_device(&config.provider) {
        let request = match prepare_on_device(&config, ACTION, &text, Some(instruction)) {
            Ok(request) => request,
            Err(error) => return refused(error),
        };
        crate::on_device::run_rewrite(&request, &cancel, |event| reply.push(event)).await;
        return reply.into_answer();
    }

    let prepared = match prepare_request(&config, ACTION, &text, Some(instruction), |account| {
        key_for(app, account)
    }) {
        Ok(prepared) => prepared,
        Err(error) => return refused(error),
    };
    let client = match build_client_for(prepared.is_private_network()) {
        Ok(client) => client,
        Err(error) => return refused(error),
    };
    run_rewrite_stream(&client, &prepared, &cancel, |event| reply.push(event)).await;
    reply.into_answer()
}

/// Leaves `answer` for the command, and removes it if nobody took it within
/// `kept`, so no rewritten text stays on disk.
async fn leave_answer(jotra_dir: PathBuf, token: &str, answer: &RewriteAnswer, kept: Duration) {
    if let Err(error) = jotra_storage::rewrite_order::write_answer(&jotra_dir, token, answer) {
        warn!(%error, "a rewrite could not be answered");
        return;
    }
    tokio::time::sleep(kept).await;
    jotra_storage::rewrite_order::withdraw(&jotra_dir, token);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_nobody_takes_is_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        tauri::async_runtime::block_on(leave_answer(
            dir.path().to_path_buf(),
            "t-1",
            &refused("No."),
            Duration::ZERO,
        ));
        assert_eq!(
            jotra_storage::rewrite_order::take_answer(dir.path(), "t-1"),
            None
        );
    }
}
