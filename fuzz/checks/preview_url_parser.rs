//! What the `jotra-preview://` URL parser, the chrome and document scope
//! boundary, holds for any input.
//!
//! The parser is the security gate that decides whether a request crosses
//! into the chrome scope:
//!
//! 1. **No panic.** `parse` and `split_asset_request` must never panic, on
//!    any byte sequence.
//! 2. **No traversal survives.** Any `Ok(ParsedRequest)` the parser returns
//!    has a canonical path with no `..` segment, no backslash and no leading
//!    or trailing separator. A request that would cross the scope boundary
//!    must be `Err`, never an `Ok` whose path escapes the scope.
//! 3. **The note-asset sub-path splits cleanly.** `split_asset_request` is
//!    the other pure gate on the route ADR-035 adds under the document
//!    scope; the relative path it hands the resolver carries no traversal
//!    segment and no leading separator. Only the pure split is checked: the
//!    containment check needs a real notes folder.

use jotra_core::preview::protocol::{parse, split_asset_request, PreviewScope};

/// Panics when `data`, read as a URL, breaks one of the rules above. The
/// handler only ever receives valid UTF-8 from the webview.
pub fn check(data: &[u8]) {
    let Ok(url) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(req) = parse(url) else {
        return;
    };
    assert!(
        !req.path.split('/').any(|seg| seg == ".."),
        "traversal segment survived parse: url={url:?} path={:?}",
        req.path
    );
    assert!(
        !req.path.contains('\\'),
        "backslash survived parse: url={url:?} path={:?}",
        req.path
    );
    assert!(
        !req.path.starts_with('/') && !req.path.ends_with('/'),
        "non-canonical separators survived: url={url:?} path={:?}",
        req.path
    );
    if req.scope != PreviewScope::Document {
        return;
    }
    if let Some(asset) = split_asset_request(&req.path) {
        assert!(
            !asset
                .relative
                .split('/')
                .any(|seg| seg == ".." || seg == "."),
            "traversal segment survived the asset split: url={url:?} relative={:?}",
            asset.relative
        );
        assert!(
            !asset.relative.starts_with('/')
                && !asset.buffer_id.is_empty()
                && !asset.token.is_empty(),
            "malformed asset request accepted: url={url:?}",
        );
    }
}
