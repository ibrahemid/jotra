//! Fuzz target for the name a typed rename earns.
//!
//! What has to hold for any input is in `fuzz/checks/rename_stem.rs`.
//!
//! Run: `cargo +nightly fuzz run rename_stem`
//! Seed corpus: `fuzz/corpus/rename_stem/`

#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "../checks/rename_stem.rs"]
mod rename_stem;

fuzz_target!(|data: &[u8]| {
    rename_stem::check(data);
});
