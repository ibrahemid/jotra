//! What `sniff_image_mime`, which decides from a file's leading bytes whether
//! the preview serves it as an image, holds for any input.
//!
//! The bytes are whatever file a Markdown image reference names:
//!
//! 1. **No panic.** The sniff runs when a file opens in the Inline layout and
//!    on the preview's asset route.
//! 2. **Only a served type comes back.** Any `Some` is one of the image MIME
//!    types the preview serves.

use jotra_core::preview::protocol::sniff_image_mime;

const SERVED: [&str; 7] = [
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/bmp",
    "image/avif",
    "image/svg+xml",
];

/// Panics when `data`, read as a file's leading bytes, breaks one of the rules
/// above.
pub fn check(data: &[u8]) {
    if let Some(mime) = sniff_image_mime(data) {
        assert!(
            SERVED.contains(&mime),
            "unexpected type {mime:?} for {data:?}"
        );
    }
}
