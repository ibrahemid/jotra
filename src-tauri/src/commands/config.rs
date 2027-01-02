use crate::commands::buffer::save_failure_message;
use crate::poison::recover_poison;
use crate::state::AppState;
use jotra_core::config::{ConfigDiagnostic, JotraConfig, NotesConfig};
use jotra_core::events::bus::JotraEvent;
use jotra_storage::errors::StorageError;
use tauri::State;

#[tauri::command]
pub fn get_config(state: State<'_, AppState>) -> Result<JotraConfig, String> {
    let config = state.config.lock().map_err(|e| e.to_string())?;
    Ok(config.clone())
}

/// IPC: the values in config.toml Jotra could not use, each with its key and
/// line, for the notice that names them. Empty once the file reads in full.
#[tauri::command]
pub fn get_config_diagnostics(state: State<'_, AppState>) -> Vec<ConfigDiagnostic> {
    config_diagnostics(&state)
}

/// [`get_config_diagnostics`] without the IPC wrapper.
pub fn config_diagnostics(state: &AppState) -> Vec<ConfigDiagnostic> {
    recover_poison(
        state.config_diagnostics.lock(),
        "commands::config::config_diagnostics",
    )
    .clone()
}

/// What Settings hears when a folder move cannot be written into config.toml
/// because the file is not TOML, or holds a plain value where the folder
/// table belongs.
const FOLDER_CANNOT_BE_SAVED: &str =
    "Jotra can't save a new folder to config.toml until the file is fixed.";

/// What a change that counts only once config.toml holds it is turned down
/// with while writes are held.
const CHANGE_CANNOT_BE_SAVED: &str =
    "Jotra can't save a change to config.toml until the file is fixed.";

/// Most edits by another program one change is put onto again before it is
/// given up. Each has to land in the moment between the read and the write.
const MAX_EDITS_UNDER_A_WRITE: usize = 3;

/// Why a change did not reach config.toml.
#[derive(Debug)]
pub(crate) enum ConfigWriteError {
    Storage(StorageError),
    /// The file has to be fixed first, in the words the person reads.
    Held(&'static str),
}

impl ConfigWriteError {
    /// Whether the file holds an edit to read in before anything is written.
    fn is_unread_edit(&self) -> bool {
        matches!(
            self,
            Self::Storage(StorageError::SourceChangedOnDisk { .. })
        )
    }
}

impl From<StorageError> for ConfigWriteError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<ConfigWriteError> for String {
    fn from(error: ConfigWriteError) -> Self {
        match error {
            ConfigWriteError::Storage(error) => save_failure_message(&error),
            ConfigWriteError::Held(sentence) => sentence.to_string(),
        }
    }
}

/// Whether config.toml holds values Jotra could not read
/// ([`AppState::config_diagnostics`], ADR-048).
fn writes_are_held(state: &AppState) -> bool {
    !recover_poison(
        state.config_diagnostics.lock(),
        "commands::config::writes_are_held",
    )
    .is_empty()
}

/// Writes `config` to disk and answers whether the file holds it.
///
/// Writes nothing before the first launch's question is answered
/// ([`AppState::awaits_first_answer`]): the change applies to the running copy,
/// and the answer writes it.
pub(crate) fn persist_config(
    state: &AppState,
    config: &JotraConfig,
) -> Result<bool, ConfigWriteError> {
    if state.awaits_first_answer() {
        tracing::info!("the first launch has no answer yet; change not written yet");
        return Ok(false);
    }
    persist_config_now(state, config)
}

/// [`persist_config`], also before the first launch's question is answered.
///
/// Writes nothing while config.toml holds values Jotra could not read
/// ([`AppState::config_diagnostics`], ADR-048): the running copy has others in
/// their place, and the file is the person's to fix. The change still applies
/// to the running copy, and is written by the read that finds the file fixed.
fn persist_config_now(state: &AppState, config: &JotraConfig) -> Result<bool, ConfigWriteError> {
    if writes_are_held(state) {
        tracing::info!("config.toml has values Jotra could not read; change not written yet");
        return Ok(false);
    }
    state.write_config(config)?;
    Ok(true)
}

/// Writes a new notes folder to disk, also while values are held and before
/// the first launch's question is answered.
///
/// A path kept for the session alone would be lost on the next launch, and a
/// reload after the person fixes the file would bring the old path back. While held, `notes.root` alone is put
/// into the file's text ([`NotesConfig::write_root_into`]), which leaves the
/// values the person has to fix as they wrote them.
fn persist_notes_root(state: &AppState, config: &JotraConfig) -> Result<bool, ConfigWriteError> {
    if !writes_are_held(state) {
        return persist_config_now(state, config);
    }
    let root = config.notes.root.as_deref().unwrap_or_default();
    state.write_config_text(&notes_root_in_file(state, root)?)?;
    Ok(true)
}

/// Answers whether [`persist_notes_root`] can write a folder, so a folder it
/// could not record is turned down before anything changes. An edit no reload
/// has read yet is read in first: it may be what the folder cannot go into.
pub(crate) fn check_notes_root_writable(state: &AppState, root: &str) -> Result<(), String> {
    let edit = {
        let mut live = recover_poison(
            state.config.lock(),
            "commands::config::check_notes_root_writable",
        );
        state.read_config_edit(&mut live)
    };
    match edit {
        Ok(true) => announce_edit(state),
        Ok(false) => {}
        // The write meets the same and answers for it.
        Err(error) => tracing::warn!(%error, "config.toml could not be read before a folder move"),
    }
    if !writes_are_held(state) {
        return Ok(());
    }
    notes_root_in_file(state, root)?;
    Ok(())
}

/// config.toml's text as it stands with `notes.root` set to `root`.
fn notes_root_in_file(state: &AppState, root: &str) -> Result<String, ConfigWriteError> {
    let text = match state.config_store.read_text() {
        Ok(text) => text,
        Err(StorageError::NotInEncoding { .. }) => {
            return Err(ConfigWriteError::Held(FOLDER_CANNOT_BE_SAVED))
        }
        Err(error) => return Err(error.into()),
    };
    NotesConfig::write_root_into(&text, root).map_err(|error| {
        tracing::warn!(%error, "config.toml cannot take a new folder");
        ConfigWriteError::Held(FOLDER_CANNOT_BE_SAVED)
    })
}

/// Records `root` as the notes folder, in config.toml and in the running copy.
///
/// # Errors
///
/// What [`persist_notes_root`] answers; nothing changed then.
pub fn record_notes_root(state: &AppState, root: &str) -> Result<(), String> {
    mutate_config_with(
        state,
        |config| {
            config.notes.root = Some(root.to_string());
            true
        },
        persist_notes_root,
    )
    .map(|_| ())
}

/// Puts a frontend write onto the live config.
///
/// The frontend sends its whole copy of the settings and, as `base`, the one
/// its changes were made from. Only what differs between the two is taken
/// ([`JotraConfig::with_changes`]), so a copy read before a hand edit or a
/// command's own write undoes neither. The fields Rust owns stay as they are
/// whatever was sent ([`JotraConfig::carry_rust_owned`]).
fn merge_into_live(
    live: &mut JotraConfig,
    incoming: &JotraConfig,
    base: &JotraConfig,
) -> Result<(), serde_json::Error> {
    let mut merged = live.with_changes(base, incoming)?;
    merged.carry_rust_owned(live);
    *live = merged;
    Ok(())
}

/// Changes the live config with `change` and writes the result, all under
/// the config lock (TS-29).
///
/// An edit another program made to the file and no reload has read yet is read
/// in first ([`AppState::read_config_edit`]), so the change lands on it.
/// `change` works on a copy and answers whether it changed anything; nothing
/// is written when it did not. The copy replaces the live config only once it
/// is on disk, so a failed write leaves both as they were. Holding the lock
/// across the write is what keeps two changes from losing one another: a
/// command, a frontend write and a reload of a hand edit each wait for the
/// one before to land, rather than each replacing the config with a copy read
/// before the other's change.
///
/// While writes are held the change stays in the running copy
/// ([`persist_config`]), and one to `[mcp]` is turned down: the `jotra mcp`
/// server follows the file, so a program shown as denied would go on reading
/// and writing.
pub(crate) fn mutate_config<F>(state: &AppState, change: F) -> Result<bool, String>
where
    F: FnOnce(&mut JotraConfig) -> bool,
{
    mutate_config_with(state, change, persist_config)
}

/// [`mutate_config`] for the answer to the first launch's question, which takes
/// the changes made before it into the file as well.
pub(crate) fn write_first_answer<F>(state: &AppState, change: F) -> Result<bool, String>
where
    F: FnOnce(&mut JotraConfig) -> bool,
{
    mutate_config_with(state, change, persist_config_now)
}

/// [`mutate_config`] for a change that counts only once config.toml holds it.
/// While writes are held it fails and changes nothing, where
/// [`mutate_config`] would keep the change in the running copy.
pub(crate) fn mutate_config_on_disk<F>(state: &AppState, change: F) -> Result<bool, String>
where
    F: FnOnce(&mut JotraConfig) -> bool,
{
    mutate_config_with(state, change, |state, config| {
        if writes_are_held(state) {
            return Err(ConfigWriteError::Held(CHANGE_CANNOT_BE_SAVED));
        }
        persist_config_now(state, config)
    })
}

fn mutate_config_with<F, P>(state: &AppState, change: F, persist: P) -> Result<bool, String>
where
    F: FnOnce(&mut JotraConfig) -> bool,
    P: Fn(&AppState, &JotraConfig) -> Result<bool, ConfigWriteError>,
{
    let mut has_read_edit = false;
    let changed = {
        let mut live = recover_poison(state.config.lock(), "commands::config::mutate_config");
        change_live(state, &mut live, change, persist, &mut has_read_edit)
    };
    if has_read_edit {
        announce_edit(state);
    }
    changed
}

/// [`mutate_config_with`] on the locked config. Notes in `has_read_edit` when
/// it read an edit in, which stands whatever becomes of the change.
fn change_live<F, P>(
    state: &AppState,
    live: &mut JotraConfig,
    change: F,
    persist: P,
    has_read_edit: &mut bool,
) -> Result<bool, String>
where
    F: FnOnce(&mut JotraConfig) -> bool,
    P: Fn(&AppState, &JotraConfig) -> Result<bool, ConfigWriteError>,
{
    let mut read_edit = |live: &mut JotraConfig| -> Result<(), String> {
        *has_read_edit |= state
            .read_config_edit(live)
            .map_err(|error| save_failure_message(&error))?;
        Ok(())
    };
    read_edit(live)?;
    let before = live.clone();
    let mut changed = before.clone();
    if !change(&mut changed) {
        return Ok(false);
    }

    let mut next = changed.clone();
    let mut edits_met = 0;
    let is_on_disk = loop {
        // Asked again after each edit read in, which may be what broke the file.
        if next.mcp != live.mcp && writes_are_held(state) {
            return Err(ConfigWriteError::Held(CHANGE_CANNOT_BE_SAVED).into());
        }
        match persist(state, &next) {
            Ok(is_on_disk) => break is_on_disk,
            Err(error) if error.is_unread_edit() && edits_met < MAX_EDITS_UNDER_A_WRITE => {
                edits_met += 1;
                read_edit(live)?;
                next = live
                    .with_changes(&before, &changed)
                    .map_err(|error| error.to_string())?;
            }
            Err(error) => return Err(error.into()),
        }
    };
    if !is_on_disk {
        state.config_store.keep_unsaved_from(live);
    }
    *live = next;
    Ok(true)
}

/// Says that the running config took in an edit to the file. The watcher does
/// not: what it finds there next is Jotra's own write. Subscribers read the
/// config, so its lock has to be free.
fn announce_edit(state: &AppState) {
    state.event_bus.emit(JotraEvent::ConfigChanged {
        keys: vec!["*".to_string()],
    });
}

/// [`update_config`] without the IPC wrapper or the menu bar.
pub fn update_config_inner(
    state: &AppState,
    config: &JotraConfig,
    base: &JotraConfig,
) -> Result<(), String> {
    let mut merged = Ok(());
    mutate_config(state, |live| {
        merged = merge_into_live(live, config, base);
        merged.is_ok()
    })?;
    merged.map_err(|error| error.to_string())
}

/// IPC: takes the frontend's whole config and the copy it was made from
/// (`base`), writes what changed between them, and draws the menu bar again
/// when the write turned an app on or off (ADR-042 section 3).
#[tauri::command]
pub fn update_config(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    config: JotraConfig,
    base: JotraConfig,
) -> Result<(), String> {
    update_config_inner(&state, &config, &base)?;
    crate::app_menu::sync(&app);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The defect an operator hit: a consent was recorded, accepted and
    /// written, and the next settings write from the frontend — a window size,
    /// a pane width, anything — carried a copy read before it and emptied
    /// `consented_hosts` on disk. The merge is what makes that write harmless.
    #[test]
    fn a_stale_write_after_a_consent_keeps_the_consented_host() {
        let mut live = JotraConfig::default();
        live.ai.provider = "deepseek".to_string();
        live.ai.consented_hosts = vec!["api.deepseek.com".to_string()];

        let mut base = JotraConfig::default();
        base.ai.provider = "deepseek".to_string();
        let mut stale = base.clone();
        stale.window.width = 880;

        merge_into_live(&mut live, &stale, &base).expect("the config reads back");

        assert_eq!(live.ai.consented_hosts, ["api.deepseek.com"]);
        // The write's own change is what the file takes.
        assert_eq!(live.window.width, 880);
    }

    #[test]
    fn a_field_only_rust_writes_stays_as_it_is_whatever_is_sent() {
        let mut live = JotraConfig::default();
        live.ai.consented_hosts = vec!["api.deepseek.com".to_string()];
        let base = live.clone();
        let mut sent = live.clone();
        sent.ai.consented_hosts = vec!["example.com".to_string()];
        sent.notes.root = Some("/elsewhere".to_string());

        merge_into_live(&mut live, &sent, &base).expect("the config reads back");

        assert_eq!(live, base);
    }
}
