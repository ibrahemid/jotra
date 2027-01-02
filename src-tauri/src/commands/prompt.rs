use std::collections::HashMap;
use std::path::Path;

use jotra_core::prompt::pack::ContextPack;
use jotra_core::text_encoding::TextEncoding;
use jotra_storage::buffer_store::OpenFileEncodings;
use jotra_storage::context_pack::{build_context_pack, LiveText, PackSource};
use tauri::{AppHandle, Runtime};

use crate::commands::offload::{run_blocking, ERR_COMMAND_STOPPED};
use crate::commands::pending_reindex::{reindex_pending_within, PENDING_REINDEX_LIMIT};
use crate::state::AppState;
use crate::watcher::open_files::OpenNotes;

/// Off the main thread: the estimate walks the whole document, which can be a
/// file in the large tiers (EP-14).
#[tauri::command(async)]
pub fn prompt_estimate_tokens(text: String) -> usize {
    jotra_core::prompt::estimate_tokens(&text)
}

#[tauri::command]
pub fn prompt_scan_placeholders(text: String) -> Vec<String> {
    jotra_core::prompt::scan_placeholders(&text)
}

#[tauri::command]
pub fn prompt_fill_placeholders(text: String, values: HashMap<String, String>) -> String {
    jotra_core::prompt::fill_placeholders(&text, &values)
}

/// Several files as one prompt (a context pack): `source`'s files, with the
/// text the open tabs in `live` hold in place of what their files hold. Off
/// the main thread: it reads up to a hundred files.
///
/// The index names those files, so the notes saved in the last debounce window
/// are reindexed first ([`reindex_pending_within`]): a link or a tag typed a
/// moment ago brings its files. A file a tab has open and that `live` leaves out
/// is read in the encoding the tab reads it in.
#[tauri::command]
pub async fn prompt_context_pack<R: Runtime>(
    app: AppHandle<R>,
    source: PackSource,
    live: Vec<LiveText>,
) -> Result<ContextPack, String> {
    reindex_pending_within(&app, PENDING_REINDEX_LIMIT).await;
    run_blocking(app, ERR_COMMAND_STOPPED, move |state| {
        let tabs = TabsOnFiles::of(state);
        build_context_pack(
            &state.notes_index,
            &state.notes_root(),
            &source,
            &live,
            Some(&tabs),
        )
        .map_err(|error| error.to_string())
    })
    .await
}

/// The open tabs as a pack asks about the files it reads, which can be a
/// hundred: where each tab's path leads is asked of the disk once.
struct TabsOnFiles<'a> {
    state: &'a AppState,
    /// Each tab's id, with the file it is on.
    tabs: Vec<(String, String)>,
}

impl<'a> TabsOnFiles<'a> {
    fn of(state: &'a AppState) -> Self {
        Self {
            state,
            tabs: state.open_tabs().on_files(),
        }
    }
}

impl OpenFileEncodings for TabsOnFiles<'_> {
    fn encoding_of(&self, file: &Path, bytes: &[u8]) -> Option<TextEncoding> {
        let file = file.to_str()?;
        let (id, _) = self.tabs.iter().find(|(_, path)| path == file)?;
        self.state.open_tabs().encoding_of(id, bytes)
    }

    /// A pack writes nothing.
    fn wrote(&self, _file: &Path, _bytes: &[u8], _encoding: TextEncoding) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_tokens_returns_zero_for_empty_text() {
        assert_eq!(prompt_estimate_tokens(String::new()), 0);
    }

    #[test]
    fn estimate_tokens_returns_positive_for_prose() {
        let est = prompt_estimate_tokens("The quick brown fox jumps over the lazy dog.".into());
        assert!(est > 0);
    }

    #[test]
    fn scan_placeholders_returns_ordered_unique_names() {
        let names = prompt_scan_placeholders("{{b}} {{a}} {{b}}".into());
        assert_eq!(names, vec!["b".to_string(), "a".to_string()]);
    }

    #[test]
    fn fill_placeholders_substitutes_supplied_values() {
        let values = HashMap::from([("name".to_string(), "Jotra".to_string())]);
        let filled = prompt_fill_placeholders("hello {{name}}".into(), values);
        assert_eq!(filled, "hello Jotra");
    }

    #[test]
    fn fill_placeholders_leaves_unknown_slots_intact() {
        let filled = prompt_fill_placeholders("hello {{name}}".into(), HashMap::new());
        assert_eq!(filled, "hello {{name}}");
    }
}
