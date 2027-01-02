//! Fuzz target for the `jotra://` link grammar (ADR-052).
//!
//! What has to hold for any input is in `fuzz/checks/jotra_link_parser.rs`.
//!
//! Run: `cargo +nightly fuzz run jotra_link_parser`
//! Seed corpus: `fuzz/corpus/jotra_link_parser/`

#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "../checks/jotra_link_parser.rs"]
mod jotra_link_parser;

fuzz_target!(|data: &[u8]| {
    jotra_link_parser::check(data);
});
