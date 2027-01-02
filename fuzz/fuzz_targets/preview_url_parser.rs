//! Fuzz target for the `jotra-preview://` URL parser.
//!
//! What has to hold for any input is in `fuzz/checks/preview_url_parser.rs`.
//!
//! Run: `cargo +nightly fuzz run preview_url_parser`
//! Seed corpus: `fuzz/corpus/preview_url_parser/`

#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "../checks/preview_url_parser.rs"]
mod preview_url_parser;

fuzz_target!(|data: &[u8]| {
    preview_url_parser::check(data);
});
