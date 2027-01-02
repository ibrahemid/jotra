//! The spellings one name can have on a disk.
//!
//! `É` is one character, or an `E` and an accent, and two marks on a letter can
//! stand in either order. A Mac takes these for one name. It lists the names on
//! an exFAT or FAT32 disk in a spelling of its own, letters taken apart and
//! marks sorted, whichever the file was made in, and resolves a path to the
//! spelling the file was first asked for in.

use unicode_normalization::char::is_combining_mark;
use unicode_normalization::{is_nfc_quick, IsNormalized};

/// Whether the path of a file listed as `listed` can resolve to another
/// spelling of that name.
///
/// False for a name of whole letters, as a keyboard types it, unless a mark
/// stands beside one of them or it has a sign that is listed for another.
pub fn may_resolve_otherwise(listed: &str) -> bool {
    is_nfc_quick(listed.chars()) != IsNormalized::Yes
        || listed
            .chars()
            .any(|c| is_combining_mark(c) || is_listed_for_another(c))
}

/// Whether a Mac can list `c` for a name made with something else: six Greek
/// signs are listed as the sign they look like (`;` for the question mark), and
/// an arrow or mathematical sign and the stroke through it as one character.
fn is_listed_for_another(c: char) -> bool {
    matches!(
        c,
        ';' | '`' | '\u{B4}' | '\u{B7}' | '\u{2B9}' | '\u{3B9}' | '\u{2190}'..='\u{22FF}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_normalization::char::decompose_canonical;

    /// What `letter` is taken apart into: itself when it has no other spelling.
    fn parts_of(letter: char) -> String {
        let mut parts = String::new();
        decompose_canonical(letter, |part| parts.push(part));
        parts
    }

    /// A Mac lists the signs and ideographs of these blocks as one character.
    fn is_listed_whole(letter: char) -> bool {
        matches!(
            letter,
            '\u{2000}'..='\u{2FFF}' | '\u{F900}'..='\u{FAFF}' | '\u{2F800}'..='\u{2FAFF}'
        )
    }

    #[test]
    fn every_letter_with_two_spellings_is_seen_as_a_mac_lists_it() {
        let mut letters = 0;
        for letter in '\0'..=char::MAX {
            let whole = letter.to_string();
            let parts = parts_of(letter);
            if parts == whole {
                continue;
            }
            letters += 1;
            let listed = if is_listed_whole(letter) {
                whole
            } else {
                parts
            };
            assert!(
                may_resolve_otherwise(&format!("a{listed}b.md")),
                "U+{:04X}",
                u32::from(letter)
            );
        }
        assert!(letters > 13_000, "{letters} letters have two spellings");
    }

    #[test]
    fn a_mark_beside_its_letter_is_seen() {
        for name in [
            "E\u{301}clair.md",
            // Hamza above, and the sign that doubles a letter after its vowel.
            "\u{627}\u{654}\u{641}\u{643}\u{627}\u{631}.md",
            "\u{645}\u{62d}\u{645}\u{64e}\u{651}\u{62f}.md",
            "\u{5e9}\u{5c1}.md",
            "\u{9aa}\u{9a1}\u{9bc}\u{9be}.md",
            "\u{e17}\u{e35}\u{e48}.md",
            // Korean and Japanese letters, whose parts are not all marks.
            "\u{1112}\u{1161}\u{11ab}.md",
            "\u{304b}\u{3099}.md",
        ] {
            assert!(may_resolve_otherwise(name), "{name}");
        }
    }

    #[test]
    fn a_name_of_whole_letters_is_in_one_spelling() {
        for name in [
            "",
            "Zebra.md",
            "\u{c9}clair.md",
            "\u{39c}\u{3ac}\u{3b8}\u{3b7}\u{3bc}\u{3b1}.md",
            "\u{419}\u{43e}\u{433}\u{430}.md",
            "\u{645}\u{644}\u{627}\u{62d}\u{638}\u{627}\u{62a}.md",
            "\u{623}\u{641}\u{643}\u{627}\u{631}.md",
            "\u{5d4}\u{5e2}\u{5e8}\u{5d5}\u{5ea}.md",
            "\u{d55c}\u{ae00}.md",
            "\u{304c}\u{304e}.md",
            "\u{4f1a}\u{8bae}.md",
            "\u{1f4d3} 2026 \u{2013} \u{201c}Notes\u{201d}.md",
        ] {
            assert!(!may_resolve_otherwise(name), "{name}");
        }
    }
}
