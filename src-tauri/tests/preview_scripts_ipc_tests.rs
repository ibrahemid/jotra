//! The preview-scripts commands and the wiring ADR-043 depends on.
//!
//! The two commands are exercised through their Tauri-free inner functions
//! against the app's state, and a render through the render command's
//! Tauri-free core, served by the protocol handler, shows the opt-in reaching
//! the document's CSP. The last tests read `lib.rs`: a command that is not in
//! the invoke handler cannot be called, and a navigation guard that is not
//! installed refuses nothing, however well either behaves on its own.

#[path = "support/app_state.rs"]
mod app_state;

use app_state::AppStateBuilder;
use std::path::Path;
use std::sync::{mpsc, Arc, PoisonError};
use std::time::Duration;

use chrono::Utc;
use jotra_core::buffer::document::{BufferDocument, BufferStatus};
use jotra_core::notes::materialise::DownloadOutcome;
use jotra_core::preview::RenderRequest;
use jotra_storage::database::connection::open_database;
use jotra_tauri_lib::commands::buffer::{
    close_buffer_inner, close_buffers_inner, delete_buffer_inner,
};
use jotra_tauri_lib::commands::preview::{
    preview_force_render, preview_get_scripts_inner, preview_inline_image_download_inner,
    preview_inline_image_inner, preview_set_scripts_inner, preview_url_prefix, render_into_cache,
    CachedRender, InlineImageResult, PreviewRenderResult,
};
use jotra_tauri_lib::preview::csp::build_document_csp;
use jotra_tauri_lib::preview::handler::{
    resolve_cached, resolve_for_app, RenderCache, ResolvedResponse,
};
use jotra_tauri_lib::preview::renderers::HtmlRenderer;
use jotra_tauri_lib::state::AppState;
use tauri::Manager;
use tempfile::TempDir;

const LIB_RS: &str = include_str!("../src/lib.rs");

const COMMANDS: &[&str] = &[
    "commands::preview::preview_url_prefix",
    "commands::preview::preview_get_scripts",
    "commands::preview::preview_set_scripts",
    "commands::preview::preview_inline_image",
    "commands::preview::preview_inline_image_download",
];

fn make_state(dir: &TempDir) -> AppState {
    AppStateBuilder::new(dir.path()).build()
}

/// A state holding one open buffer named `id`, at `source_path` when given,
/// with the HTML renderer registered.
fn state_with(dir: &TempDir, id: &str, source_path: Option<&Path>) -> AppState {
    let state = make_state(dir);
    let now = Utc::now();
    state
        .store
        .lock()
        .expect("store")
        .insert(&BufferDocument {
            id: id.to_string(),
            title: "Downloaded".to_string(),
            filename: "downloaded.html".to_string(),
            status: BufferStatus::Active,
            language: None,
            source_path: source_path.map(|path| path.to_string_lossy().into_owned()),
            cursor_pos: 0,
            scroll_pos: 0,
            tab_order: 0,
            created_at: now,
            updated_at: now,
            closed_at: None,
            read_only: false,
            size_bytes: 0,
            line_ending: jotra_core::notes::line_ending::LineEnding::Lf,
            encoding: None,
            view_choices: Default::default(),
        })
        .expect("insert");
    state
        .preview_registry
        .write()
        .expect("registry")
        .register(Box::new(HtmlRenderer))
        .expect("register the HTML renderer");
    state
}

#[test]
fn a_file_starts_with_its_scripts_off() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_with(&dir, "buf-1", None);
    assert_eq!(preview_get_scripts_inner(&state, "buf-1"), Ok(false));
}

#[test]
fn turning_a_files_scripts_on_and_off_is_read_back() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_with(&dir, "buf-1", None);

    preview_set_scripts_inner(&state, "buf-1", true).expect("on");
    assert_eq!(preview_get_scripts_inner(&state, "buf-1"), Ok(true));

    preview_set_scripts_inner(&state, "buf-1", false).expect("off");
    assert_eq!(preview_get_scripts_inner(&state, "buf-1"), Ok(false));
}

#[test]
fn a_file_the_store_does_not_hold_is_refused_and_reads_off() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_with(&dir, "buf-1", None);

    let refused = preview_set_scripts_inner(&state, "no-such-buffer", true);
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(
        preview_get_scripts_inner(&state, "no-such-buffer"),
        Ok(false)
    );
    // The refusal touched no other row.
    assert_eq!(preview_get_scripts_inner(&state, "buf-1"), Ok(false));
}

#[test]
fn an_opt_in_covers_the_bytes_jotra_holds_and_lapses_when_it_holds_others() {
    let dir = TempDir::new().expect("temp dir");
    let file = dir.path().join("report.html");
    std::fs::write(&file, "<p>read</p>").expect("write the file");
    let state = state_with(&dir, "buf-1", Some(&file));
    state.record_disk_state_bytes("buf-1", &file, b"<p>read</p>");

    preview_set_scripts_inner(&state, "buf-1", true).expect("on");
    assert_eq!(preview_get_scripts_inner(&state, "buf-1"), Ok(true));

    // What the editor's read records when the file it reads back holds
    // another program's bytes.
    state.record_disk_state_bytes("buf-1", &file, b"<script>two()</script>");
    assert_eq!(preview_get_scripts_inner(&state, "buf-1"), Ok(false));
    assert!(
        !state
            .store
            .lock()
            .expect("store")
            .preview_scripts("buf-1")
            .expect("row"),
        "the lapse is recorded on the row"
    );
}

/// A downloaded HTML file whose own script would run if it were allowed to.
fn html_request() -> RenderRequest {
    RenderRequest {
        content_type: HtmlRenderer::content_type_id(),
        buffer_text: "<p>x</p><script>document.title = 'ran'</script>".to_string(),
        theme: Default::default(),
        zoom: 1.0,
        assets: None,
    }
}

/// The CSP a document was answered under.
fn csp_of(resolved: &ResolvedResponse) -> String {
    resolved
        .headers
        .iter()
        .find(|(name, _)| *name == "Content-Security-Policy")
        .map(|(_, value)| value.clone())
        .expect("the document response carries a CSP")
}

/// The CSP the protocol handler serves a buffer's cached document under.
fn served_csp(cache: &RenderCache, buffer_id: &str) -> String {
    csp_of(&resolve_cached(
        &format!("jotra-preview://document/{buffer_id}?v=1"),
        cache,
        &|_: &Path| false,
    ))
}

/// Whether a render answered that it cached the document with its scripts on.
fn rendered_with_scripts(rendered: CachedRender) -> bool {
    match rendered {
        CachedRender::Rendered {
            scripts_enabled, ..
        } => scripts_enabled,
        other => panic!("expected a render, got {other:?}"),
    }
}

#[test]
fn a_render_is_served_under_the_csp_its_files_opt_in_calls_for() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_with(&dir, "buf-1", None);
    let cache = &state.preview_render_cache;
    let render = || render_into_cache(&state, "buf-1", html_request());

    assert!(!rendered_with_scripts(render()));
    assert_eq!(served_csp(cache, "buf-1"), build_document_csp(false));

    preview_set_scripts_inner(&state, "buf-1", true).expect("on");
    assert!(rendered_with_scripts(render()));
    assert_eq!(served_csp(cache, "buf-1"), build_document_csp(true));

    preview_set_scripts_inner(&state, "buf-1", false).expect("off");
    assert_eq!(
        served_csp(cache, "buf-1"),
        build_document_csp(false),
        "turning the scripts off serves the cached render with them off before any render"
    );
    assert!(!rendered_with_scripts(render()));
    assert_eq!(served_csp(cache, "buf-1"), build_document_csp(false));
}

#[test]
fn a_render_after_a_panic_poisoned_the_store_is_served_with_scripts_off() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_with(&dir, "buf-1", None);
    preview_set_scripts_inner(&state, "buf-1", true).expect("on");
    assert!(rendered_with_scripts(render_into_cache(
        &state,
        "buf-1",
        html_request()
    )));

    let poisoned = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let _store = state.store.lock().expect("store");
                panic!("a holder of the store lock panicked");
            })
            .join()
    });
    assert!(poisoned.is_err() && state.store.is_poisoned());

    assert!(!rendered_with_scripts(render_into_cache(
        &state,
        "buf-1",
        html_request()
    )));
    assert_eq!(
        served_csp(&state.preview_render_cache, "buf-1"),
        build_document_csp(false)
    );
}

/// Poisons the store the way a command that panicked while it held it does.
fn panic_while_holding_the_store(state: &AppState) {
    let poisoned = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let _store = state.store.lock().expect("store");
                panic!("a holder of the store lock panicked");
            })
            .join()
    });
    assert!(poisoned.is_err() && state.store.is_poisoned());
}

#[test]
fn the_preview_keeps_its_scripts_off_after_a_save_takes_the_poisoned_store_back() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_with(&dir, "buf-1", None);
    preview_set_scripts_inner(&state, "buf-1", true).expect("on");
    panic_while_holding_the_store(&state);

    drop(state.lock_store());
    assert!(!state.store.is_poisoned(), "the store was taken back");

    assert_eq!(preview_get_scripts_inner(&state, "buf-1"), Ok(false));
    for _ in 0..2 {
        assert!(!rendered_with_scripts(render_into_cache(
            &state,
            "buf-1",
            html_request()
        )));
        assert_eq!(
            served_csp(&state.preview_render_cache, "buf-1"),
            build_document_csp(false)
        );
    }
    assert!(
        preview_set_scripts_inner(&state, "buf-1", true).is_err(),
        "an opt-in is not taken after the panic"
    );
    assert!(!rendered_with_scripts(render_into_cache(
        &state,
        "buf-1",
        html_request()
    )));
    preview_set_scripts_inner(&state, "buf-1", false).expect("turning them off still works");
}

/// A document rendered before the panic, with no render since.
#[test]
fn a_document_already_rendered_loses_its_scripts_when_the_poisoned_store_is_taken_back() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_with(&dir, "buf-1", None);
    let cache = &state.preview_render_cache;
    preview_set_scripts_inner(&state, "buf-1", true).expect("on");
    assert!(rendered_with_scripts(render_into_cache(
        &state,
        "buf-1",
        html_request()
    )));
    assert_eq!(served_csp(cache, "buf-1"), build_document_csp(true));
    panic_while_holding_the_store(&state);

    drop(state.lock_store());

    assert_eq!(served_csp(cache, "buf-1"), build_document_csp(false));
}

/// The frame can load its document again before any command takes the store
/// back, and while another thread holds it.
#[test]
fn a_frame_reloaded_before_the_store_is_taken_back_runs_no_scripts_and_waits_for_nobody() {
    let dir = TempDir::new().expect("temp dir");
    let state = Arc::new(state_with(&dir, "buf-1", None));
    preview_set_scripts_inner(&state, "buf-1", true).expect("on");
    assert!(rendered_with_scripts(render_into_cache(
        &state,
        "buf-1",
        html_request()
    )));
    panic_while_holding_the_store(&state);

    let held = state.store.lock().unwrap_or_else(PoisonError::into_inner);
    let (answer, answered) = mpsc::channel();
    let reloading = Arc::clone(&state);
    std::thread::spawn(move || {
        let served = resolve_for_app(
            &reloading,
            "jotra-preview://document/buf-1?v=1",
            &|_: &Path| false,
            &|| None,
        );
        let _ = answer.send(csp_of(&served));
    });
    let csp = answered
        .recv_timeout(Duration::from_secs(30))
        .expect("the reload waited for the store");
    drop(held);

    assert_eq!(csp, build_document_csp(false));
    drop(state.lock_store());
    assert_eq!(
        served_csp(&state.preview_render_cache, "buf-1"),
        build_document_csp(false)
    );
}

/// An app on the mock runtime holding `state`.
fn app_holding(state: AppState) -> tauri::App<tauri::test::MockRuntime> {
    tauri::test::mock_builder()
        .manage(state)
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("mock app")
}

/// Asks for a render of a file embedding an image, the way the webview does,
/// and waits for it.
fn force_render(app: &tauri::App<tauri::test::MockRuntime>, buffer_id: &str) {
    let result = tauri::async_runtime::block_on(preview_force_render(
        app.handle().clone(),
        buffer_id.to_string(),
        HtmlRenderer::content_type_id().as_str().to_string(),
        "<p><img src=\"pic.png\"></p>".to_string(),
        Default::default(),
        1.0,
    ))
    .expect("answered");
    assert!(
        matches!(result, PreviewRenderResult::Rendered { .. }),
        "{result:?}"
    );
}

type Close = fn(&AppState, &str) -> Result<(), String>;

/// The ways a tab stops being open.
const CLOSES: [(&str, Close); 3] = [
    ("close_buffer", close_buffer_inner),
    ("close_buffers", |state, id| {
        close_buffers_inner(state, &[id.to_string()])
    }),
    ("delete_buffer", delete_buffer_inner),
];

#[test]
fn a_render_asked_for_after_its_tab_closed_leaves_no_token_and_no_page() {
    for (way, close) in CLOSES {
        let dir = TempDir::new().expect("temp dir");
        let file = image_beside_a_file(&dir);
        let app = app_holding(state_with(&dir, "buf-1", Some(&file)));
        let state = app.state::<AppState>();
        let cache = &state.preview_render_cache;
        force_render(&app, "buf-1");
        assert!(cache.scope("buf-1").is_some(), "{way}");
        assert!(cache.get("buf-1").is_some(), "{way}");

        close(&state, "buf-1").expect("close");
        force_render(&app, "buf-1");

        assert!(cache.scope("buf-1").is_none(), "{way}: an image token");
        assert!(cache.get("buf-1").is_none(), "{way}: the page");
    }
}

/// A store that cannot be read says nothing about the tab, and the pane that
/// asked still shows its document.
#[test]
fn a_render_is_cached_when_the_store_cannot_be_read() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_with(&dir, "buf-1", None);
    open_database(&dir.path().join("jotra.db"))
        .expect("the database")
        .execute_batch("ALTER TABLE buffers RENAME TO moved_away")
        .expect("rename the table");
    assert!(state.store.lock().expect("store").find("buf-1").is_err());

    let rendered = render_into_cache(&state, "buf-1", html_request());

    assert!(!rendered_with_scripts(rendered));
    assert_eq!(
        served_csp(&state.preview_render_cache, "buf-1"),
        build_document_csp(false)
    );
}

#[test]
fn a_render_after_a_panic_was_held_through_the_store_reads_no_embedded_files() {
    let dir = TempDir::new().expect("temp dir");
    let file = image_beside_a_file(&dir);
    let app = app_holding(state_with(&dir, "buf-1", Some(&file)));
    let render = || {
        force_render(&app, "buf-1");
        app.state::<AppState>()
            .preview_render_cache
            .get("buf-1")
            .expect("a cached render")
            .assets
            .is_some()
    };
    assert!(render(), "the render reads files beside the file it shows");

    let state = app.state::<AppState>();
    panic_while_holding_the_store(&state);
    drop(state.lock_store());

    assert!(!render(), "the render after the panic reads none");
}

#[test]
fn an_inline_image_after_a_panic_was_held_through_the_store_is_not_read() {
    let dir = TempDir::new().expect("temp dir");
    let file = image_beside_a_file(&dir);
    let state = state_with(&dir, "buf-1", Some(&file));
    panic_while_holding_the_store(&state);
    drop(state.lock_store());

    assert!(preview_inline_image_inner(&state, "buf-1", "pic.png", &never_dataless).is_err());
}

#[test]
fn a_render_of_a_file_no_open_tab_has_runs_no_scripts_and_is_not_kept() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_with(&dir, "buf-1", None);
    preview_set_scripts_inner(&state, "buf-1", true).expect("on");

    let rendered = render_into_cache(&state, "no-such-buffer", html_request());

    assert!(!rendered_with_scripts(rendered));
    assert!(state.preview_render_cache.get("no-such-buffer").is_none());
}

#[test]
fn a_content_type_with_no_renderer_caches_nothing() {
    let dir = TempDir::new().expect("temp dir");
    let state = make_state(&dir);

    let rendered = render_into_cache(&state, "buf-1", html_request());

    assert!(matches!(rendered, CachedRender::NoRenderer));
    assert!(state.preview_render_cache.get("buf-1").is_none());
}

#[test]
fn every_command_is_in_the_invoke_handler() {
    for command in COMMANDS {
        assert!(
            LIB_RS.contains(command),
            "{command} is not in the invoke handler, so the editor cannot call it"
        );
    }
}

#[test]
fn the_navigation_guard_is_installed_on_the_app() {
    let source: String = LIB_RS.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        source.contains(".plugin(tauri::plugin::Builder::<tauri::Wry>::new(\"jotra-navguard\")"),
        "the navigation guard plugin is not registered on the builder"
    );
    assert!(
        source.contains(
            ".on_navigation(|webview,url|{navigation::is_allowed_navigation(url.as_str(),\
             navigation::dev_server(webview.config()),)})"
        ),
        "the guard plugin does not route navigations through navigation::is_allowed_navigation \
         with the app's dev server"
    );
}

const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nrest";

fn never_dataless(_: &Path) -> bool {
    false
}

fn refusal_of(answer: InlineImageResult) -> String {
    match answer {
        InlineImageResult::Refused { reason } => reason,
        InlineImageResult::Ready { url, .. } => panic!("expected a refusal, got {url}"),
    }
}

fn ready_of(answer: InlineImageResult) -> (String, String) {
    match answer {
        InlineImageResult::Ready { url, mime, .. } => (url, mime),
        InlineImageResult::Refused { reason } => panic!("the image was refused: {reason}"),
    }
}

/// A file in a folder of its own beside an image, outside the notes folder.
fn image_beside_a_file(dir: &TempDir) -> std::path::PathBuf {
    let folder = dir.path().join("elsewhere");
    std::fs::create_dir_all(&folder).expect("folder");
    std::fs::write(folder.join("pic.png"), PNG_BYTES).expect("image");
    let file = folder.join("note.md");
    std::fs::write(&file, "![](pic.png)\n").expect("file");
    file
}

/// The webview names a buffer, and the folder holding that buffer's file
/// becomes a root images are read from. An id no open tab holds is refused,
/// or a folder Jotra was never asked to show could become a root.
#[test]
fn an_inline_image_for_a_buffer_no_open_tab_holds_is_refused() {
    let dir = TempDir::new().expect("temp dir");
    let file = image_beside_a_file(&dir);
    let state = state_with(&dir, "buf-1", Some(&file));

    let unknown =
        preview_inline_image_inner(&state, "buf-2", "pic.png", &never_dataless).expect("answer");
    assert_eq!(refusal_of(unknown), "outside_root");

    state
        .store
        .lock()
        .expect("store")
        .close("buf-1")
        .expect("close");
    let closed =
        preview_inline_image_inner(&state, "buf-1", "pic.png", &never_dataless).expect("answer");
    assert_eq!(refusal_of(closed), "outside_root");
}

#[test]
fn an_inline_image_resolves_against_the_open_tabs_folder() {
    let dir = TempDir::new().expect("temp dir");
    let file = image_beside_a_file(&dir);
    let state = state_with(&dir, "buf-1", Some(&file));

    let answer =
        preview_inline_image_inner(&state, "buf-1", "pic.png", &never_dataless).expect("answer");

    let (url, mime) = ready_of(answer);
    assert_eq!(mime, "image/png");
    assert!(
        url.starts_with(&format!(
            "{}document/_note-asset/buf-1/",
            preview_url_prefix()
        )),
        "{url}"
    );
    assert!(url.ends_with("/d/pic.png"), "{url}");
}

#[test]
fn an_inline_image_of_a_buffer_with_no_file_resolves_against_the_notes_folder() {
    let dir = TempDir::new().expect("temp dir");
    let state = state_with(&dir, "buf-1", None);
    std::fs::write(state.notes_root().join("pic.png"), PNG_BYTES).expect("image");

    let answer =
        preview_inline_image_inner(&state, "buf-1", "pic.png", &never_dataless).expect("answer");

    assert!(ready_of(answer).0.ends_with("/n/pic.png"));
}

#[test]
fn an_inline_image_outside_both_roots_is_refused() {
    let dir = TempDir::new().expect("temp dir");
    let file = image_beside_a_file(&dir);
    std::fs::write(dir.path().join("outside.png"), PNG_BYTES).expect("image");
    let state = state_with(&dir, "buf-1", Some(&file));

    let answer = preview_inline_image_inner(&state, "buf-1", "../outside.png", &never_dataless)
        .expect("answer");

    assert_eq!(refusal_of(answer), "outside_root");
}

/// A Retina screenshot is answered with a URL, and the scheme serves the
/// whole file from it with no preview rendered. Refused as too large when the
/// editor carried base64 under a 2 MB cap.
#[test]
fn an_eight_megabyte_image_is_answered_with_a_url_the_scheme_serves() {
    let dir = TempDir::new().expect("temp dir");
    let file = image_beside_a_file(&dir);
    let mut shot = PNG_BYTES.to_vec();
    shot.resize(8 * 1024 * 1024, 0);
    std::fs::write(file.with_file_name("shot.png"), &shot).expect("image");
    let state = state_with(&dir, "buf-1", Some(&file));

    let answer =
        preview_inline_image_inner(&state, "buf-1", "shot.png", &never_dataless).expect("answer");
    let (url, _) = ready_of(answer);

    // The handler receives the native form on every platform: WebView2's
    // `http://jotra-preview.` requests reach it rewritten.
    let route = url
        .strip_prefix(&format!("{}document/", preview_url_prefix()))
        .expect("a document-scope URL");
    let served = resolve_cached(
        &format!("jotra-preview://document/{route}"),
        &state.preview_render_cache,
        &|_: &Path| false,
    );
    assert_eq!(served.status, 200);
    assert_eq!(served.body.len(), shot.len());
}

/// An evicted image is named from its stat. The file holds markup, so a read
/// would have answered `not_an_image`: `not_downloaded` means nothing read it.
#[test]
fn a_dataless_image_is_refused_as_not_downloaded_without_being_read() {
    let dir = TempDir::new().expect("temp dir");
    let file = image_beside_a_file(&dir);
    std::fs::write(file.with_file_name("cloud.png"), b"<!doctype html>").expect("file");
    let state = state_with(&dir, "buf-1", Some(&file));

    let answer =
        preview_inline_image_inner(&state, "buf-1", "cloud.png", &|_: &Path| true).expect("answer");

    assert_eq!(refusal_of(answer), "not_downloaded");
}

#[test]
fn downloading_an_evicted_image_answers_with_its_url_once_the_bytes_land() {
    let dir = TempDir::new().expect("temp dir");
    let file = image_beside_a_file(&dir);
    let state = state_with(&dir, "buf-1", Some(&file));
    let evicted = std::cell::Cell::new(true);
    let downloads = std::cell::Cell::new(0);
    let download = |_: &Path| {
        downloads.set(downloads.get() + 1);
        evicted.set(false);
        DownloadOutcome::Done
    };

    let answer = preview_inline_image_download_inner(
        &state,
        "buf-1",
        "pic.png",
        &|_: &Path| evicted.get(),
        &download,
    )
    .expect("answer");

    assert_eq!(downloads.get(), 1);
    assert_eq!(ready_of(answer).1, "image/png");
}

#[test]
fn a_download_that_ends_without_the_bytes_stays_not_downloaded() {
    let dir = TempDir::new().expect("temp dir");
    let file = image_beside_a_file(&dir);
    let state = state_with(&dir, "buf-1", Some(&file));

    let answer = preview_inline_image_download_inner(
        &state,
        "buf-1",
        "pic.png",
        &|_: &Path| true,
        &|_: &Path| DownloadOutcome::TimedOut,
    )
    .expect("answer");

    assert_eq!(refusal_of(answer), "not_downloaded");
}

#[test]
fn an_image_already_here_is_not_downloaded_again() {
    let dir = TempDir::new().expect("temp dir");
    let file = image_beside_a_file(&dir);
    let state = state_with(&dir, "buf-1", Some(&file));

    let answer = preview_inline_image_download_inner(
        &state,
        "buf-1",
        "pic.png",
        &never_dataless,
        &|_: &Path| panic!("a file on this machine was downloaded"),
    )
    .expect("answer");

    assert_eq!(ready_of(answer).1, "image/png");
}
