//! The Mermaid runtime the preview's `_assets/mermaid/mermaid.min.js` route
//! serves.
//!
//! The frontend build carries the runtime, since Inline draws with it, and a
//! release build embeds that build, compressed. The preview serves the same
//! copy there ([`bundled`]), and `build.rs` fails a release build whose copy
//! is not the vendored file ([`super::mermaid_copies`]). A dev build embeds no
//! frontend: it and the tests serve the vendored file ([`vendored`]).

use std::path::Path;
use std::sync::OnceLock;

use tauri::{AppHandle, Runtime};
use tracing::error;

use super::mermaid_copies::{BUNDLED, VENDORED};

/// A runtime read once for the life of the process, so a request borrows it.
/// `None` is kept as well: what a build holds does not change while it runs.
type ReadOnce = OnceLock<Option<Box<[u8]>>>;

/// The runtime this build serves.
pub fn for_app<R: Runtime>(app: &AppHandle<R>) -> Option<&'static [u8]> {
    for_build(cfg!(dev), app)
}

/// The runtime a dev build serves, or a release build when `dev` is false.
pub fn for_build<R: Runtime>(dev: bool, app: &AppHandle<R>) -> Option<&'static [u8]> {
    if dev {
        vendored()
    } else {
        bundled(app)
    }
}

/// The runtime embedded in the app with the rest of its frontend, decompressed
/// on the first request for it.
pub fn bundled<R: Runtime>(app: &AppHandle<R>) -> Option<&'static [u8]> {
    static RUNTIME: ReadOnce = OnceLock::new();
    RUNTIME.get_or_init(|| read_bundled(app)).as_deref()
}

/// Reads the runtime out of the app's own assets, and nothing else: Tauri
/// answers a path its assets do not hold with the index page, so the path is
/// looked up before it is read.
pub fn read_bundled<R: Runtime>(app: &AppHandle<R>) -> Option<Box<[u8]>> {
    let assets = app.asset_resolver();
    if !assets.iter().any(|(path, _)| path == BUNDLED) {
        error!(
            path = BUNDLED,
            "the app holds no Mermaid runtime; the preview draws no diagram"
        );
        return None;
    }
    assets
        .get(BUNDLED.to_string())
        .map(|asset| asset.bytes.into_boxed_slice())
}

/// The runtime vendored in the tree a dev build was made from. A release
/// build answers `None` and reads no file.
pub fn vendored() -> Option<&'static [u8]> {
    static RUNTIME: ReadOnce = OnceLock::new();
    if !cfg!(dev) {
        return None;
    }
    RUNTIME
        .get_or_init(|| {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(VENDORED);
            std::fs::read(&path)
                .inspect_err(|error| {
                    error!(path = %path.display(), %error, "the vendored Mermaid runtime could not be read");
                })
                .ok()
                .map(Vec::into_boxed_slice)
        })
        .as_deref()
}
