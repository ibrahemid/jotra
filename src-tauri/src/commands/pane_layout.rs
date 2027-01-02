//! IPC for how the editor panes were left (ADR-056). The layout lives in
//! jotra.db ([`jotra_storage::pane_layout`]), beside the tabs whose ids it
//! names, so each data folder keeps its own.

use jotra_storage::pane_layout::StoredPanes;
use tauri::{AppHandle, Runtime};

use crate::commands::offload::{run_blocking, ERR_COMMAND_STOPPED};
use crate::state::AppState;

/// Longest tab id a write accepts. Jotra's own are a few dozen bytes.
const MAX_TAB_ID_LEN: usize = 256;

fn check_layout(layout: &StoredPanes) -> Result<(), String> {
    if !(0.0..=1.0).contains(&layout.ratio) {
        return Err(format!(
            "the left pane's share of the width must be 0 to 1, got {}",
            layout.ratio
        ));
    }
    let in_front = [&layout.active.left, &layout.active.right];
    let ids = layout
        .right
        .iter()
        .chain(&layout.both)
        .chain(in_front.into_iter().flatten());
    for id in ids {
        if id.is_empty() || id.len() > MAX_TAB_ID_LEN {
            return Err(format!(
                "tab id must be 1 to {MAX_TAB_ID_LEN} bytes, got {}",
                id.len()
            ));
        }
    }
    Ok(())
}

/// [`get_pane_layout`] without the IPC wrapper.
pub fn get_pane_layout_inner(state: &AppState) -> Result<Option<StoredPanes>, String> {
    state.pane_layout.get().map_err(|e| e.to_string())
}

/// IPC: the panes as they were last kept, or `null` before they were. On the
/// blocking pool, because a write that waits has the connection this reads on.
#[tauri::command]
pub async fn get_pane_layout<R: Runtime>(app: AppHandle<R>) -> Result<Option<StoredPanes>, String> {
    run_blocking(app, ERR_COMMAND_STOPPED, get_pane_layout_inner).await
}

/// [`set_pane_layout`] without the IPC wrapper.
pub fn set_pane_layout_inner(state: &AppState, layout: &StoredPanes) -> Result<(), String> {
    check_layout(layout)?;
    state.pane_layout.set(layout).map_err(|e| e.to_string())
}

/// IPC: keeps the panes as they stand, in place of the layout before. On the
/// blocking pool, so a write that waits for jotra.db never holds the window.
#[tauri::command]
pub async fn set_pane_layout<R: Runtime>(
    app: AppHandle<R>,
    layout: StoredPanes,
) -> Result<(), String> {
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        set_pane_layout_inner(state, &layout)
    })
    .await
}
