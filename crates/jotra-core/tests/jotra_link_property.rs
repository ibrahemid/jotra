//! Which seeds of the `jotra://` link grammar open and which are refused.
//!
//! What has to hold for any link, opened or refused, is in
//! `fuzz/checks/jotra_link_parser.rs`, which `fuzz_checks.rs` runs over the
//! same seeds.

use std::fs;
use std::path::Path;

use jotra_core::jotra_link::parse;

#[test]
fn the_seeds_that_should_open_do_and_the_hostile_ones_do_not() {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus/jotra_link_parser");
    for entry in fs::read_dir(&corpus).expect("the seed corpus") {
        let path = entry.expect("a corpus entry").path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let input = fs::read_to_string(&path).expect("a corpus file");
        assert_eq!(
            parse(&input).is_ok(),
            name.starts_with("seed_") || name == "scheme_case",
            "{name}: {input}"
        );
    }
}
