//! Runs the checks of every fuzz target over the seeds committed for it.
//!
//! The targets need the nightly toolchain and libfuzzer, which the merge gates
//! do not have. What a target asserts is a plain function in `fuzz/checks`,
//! compiled here as well, so the gates hold the same checks.

use std::fs;
use std::path::{Path, PathBuf};

#[path = "../../../fuzz/checks/jotra_link_parser.rs"]
mod jotra_link_parser;
#[path = "../../../fuzz/checks/preview_url_parser.rs"]
mod preview_url_parser;
#[path = "../../../fuzz/checks/rename_stem.rs"]
mod rename_stem;
#[path = "../../../fuzz/checks/sniff_image_mime.rs"]
mod sniff_image_mime;

/// Runs `check` over the seeds of `target`, of which there are `at_least` so
/// many. Each seed is printed first, so a failure is under its name.
fn check_seeds(target: &str, at_least: usize, check: fn(&[u8])) {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fuzz/corpus")
        .join(target);
    let seeds: Vec<PathBuf> = fs::read_dir(&folder)
        .expect("the target's seed folder")
        .map(|entry| entry.expect("a seed").path())
        .collect();
    assert!(
        seeds.len() >= at_least,
        "expected {at_least} seeds for {target}, found {}",
        seeds.len()
    );
    for seed in seeds {
        println!("{}", seed.display());
        check(&fs::read(&seed).expect("a readable seed"));
    }
}

#[test]
fn jotra_link_parser_holds_over_its_seeds() {
    check_seeds("jotra_link_parser", 24, jotra_link_parser::check);
}

#[test]
fn preview_url_parser_holds_over_its_seeds() {
    check_seeds("preview_url_parser", 25, preview_url_parser::check);
}

#[test]
fn rename_stem_holds_over_its_seeds() {
    check_seeds("rename_stem", 15, rename_stem::check);
}

#[test]
fn sniff_image_mime_holds_over_its_seeds() {
    check_seeds("sniff_image_mime", 13, sniff_image_mime::check);
}
