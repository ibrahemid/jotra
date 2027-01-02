//! The other half is src/__tests__/editor/find-arabic.fixture.test.ts, reading
//! the same file: a word the search of the folder finds in a note is found again
//! by Find once the note is open.

use std::collections::BTreeMap;

use jotra_core::search::fold_for_search;
use serde::Deserialize;
use unicode_normalization::UnicodeNormalization;

#[derive(Deserialize)]
struct Fixture {
    forms: BTreeMap<char, String>,
    passed: Vec<(String, String)>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    text: String,
    query: String,
    found: Vec<String>,
}

fn fixture() -> Fixture {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/arabic-search.json"
    );
    let text = std::fs::read_to_string(path).expect("fixture is readable");
    serde_json::from_str(&text).expect("fixture parses")
}

fn character(hex: &str) -> char {
    let code = u32::from_str_radix(hex, 16).expect("a code point in hexadecimal");
    char::from_u32(code).expect("a character")
}

#[test]
fn every_text_holds_the_query_as_often_as_the_fixture_says() {
    let Fixture { cases, .. } = fixture();
    assert!(cases.len() > 30, "the fixture carries a corpus");
    for case in cases {
        let query = fold_for_search(&case.query);
        let count = fold_for_search(&case.text).matches(&*query).count();
        assert_eq!(count, case.found.len(), "{}", case.name);
        for stretch in &case.found {
            assert!(case.text.contains(stretch), "{}", case.name);
            assert_eq!(fold_for_search(stretch), query, "{}", case.name);
        }
    }
}

/// What the fixture names is all the fold changes, apart from composing.
#[test]
fn the_fold_changes_the_characters_the_fixture_names() {
    let fixture = fixture();
    let passed: Vec<_> = fixture
        .passed
        .iter()
        .map(|(first, last)| character(first)..=character(last))
        .collect();
    let letter_of = |form: char| {
        let mut letters = fixture.forms.iter();
        letters.find_map(|(&letter, forms)| forms.contains(form).then_some(letter))
    };
    for c in '\0'..=char::MAX {
        let expected: String = if passed.iter().any(|run| run.contains(&c)) {
            String::new()
        } else if let Some(letter) = letter_of(c) {
            letter.to_string()
        } else {
            c.nfc().collect()
        };
        assert_eq!(
            fold_for_search(&c.to_string()),
            expected,
            "U+{:04X}",
            u32::from(c)
        );
    }
}
