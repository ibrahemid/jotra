//! Fuzz target for the image sniff.
//!
//! What has to hold for any input is in `fuzz/checks/sniff_image_mime.rs`.
//!
//! Run: `cargo +nightly fuzz run sniff_image_mime`
//! Seed corpus: `fuzz/corpus/sniff_image_mime/`

#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "../checks/sniff_image_mime.rs"]
mod sniff_image_mime;

fuzz_target!(|data: &[u8]| {
    sniff_image_mime::check(data);
});
