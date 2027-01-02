//! The name typed for a file outside the notes folder: taken as typed, or
//! refused with a sentence.

use std::path::Path;

use jotra_core::notes::file_name::{
    is_kept_as_typed, typed_file_name, FileNameRefusal, MAX_FILE_NAME_BYTES,
};
use jotra_core::notes::NAME_IS_EMPTY;

fn renamed(current: &str, typed: &str) -> String {
    typed_file_name(Path::new(current), typed, false)
        .unwrap_or_else(|refusal| panic!("{typed:?} for {current}: {refusal}"))
}

fn refused(current: &str, typed: &str, windows: bool) -> FileNameRefusal {
    match typed_file_name(Path::new(current), typed, windows) {
        Ok(name) => panic!("{typed:?} for {current} became {name:?}"),
        Err(refusal) => refusal,
    }
}

#[test]
fn a_typed_name_is_the_whole_file_name() {
    for (current, typed) in [
        ("/p/util.js", "util.ts"),
        ("/p/.env.example", ".env"),
        ("/p/.env", ".env.local"),
        ("/p/notes.md", "C# notes [draft]^2.md"),
        ("/p/main.rs", "main.rs.bak"),
        ("/p/a.txt", "two  spaces.txt"),
        ("/p/a.txt", "a:b*c?.txt"),
        ("/p/a.txt", r"back\slash.txt"),
        ("/p/a.txt", "CON.txt"),
        ("/p/a.txt", "a."),
        ("/p/Makefile", "GNUmakefile"),
        ("/p/readme", "README.md"),
        ("/p/تقرير.txt", "ملاحظات.md"),
        ("/p/a.txt", "..data.txt"),
    ] {
        assert_eq!(renamed(current, typed), typed, "for {current}");
    }
}

#[test]
fn the_spaces_around_a_name_are_not_part_of_it() {
    assert_eq!(renamed("/p/util.js", "  util.ts \u{a0}"), "util.ts");
}

#[test]
fn a_name_with_no_extension_keeps_the_files_own() {
    assert_eq!(renamed("/p/main.rs", "engine"), "engine.rs");
    assert_eq!(renamed("/p/readme.md", "README"), "README.md");
    assert_eq!(renamed("/p/notes.txt", "خطة العمل"), "خطة العمل.txt");
    assert_eq!(renamed("/p/archive.tar.gz", "backup"), "backup.gz");
}

#[test]
fn a_name_that_starts_with_a_dot_gains_no_extension() {
    assert_eq!(renamed("/p/eslint.json", ".eslintrc"), ".eslintrc");
}

#[test]
fn the_current_name_without_its_extension_takes_the_extension_off() {
    assert_eq!(renamed("/p/Dockerfile.dev", "Dockerfile"), "Dockerfile");
    assert_eq!(renamed("/p/main.rs", "main"), "main");
}

#[test]
fn a_name_no_file_can_have_is_refused_in_a_sentence() {
    for (typed, refusal, sentence) in [
        ("", FileNameRefusal::Empty, NAME_IS_EMPTY),
        ("  \t ", FileNameRefusal::Empty, NAME_IS_EMPTY),
        (
            ".",
            FileNameRefusal::NamesAFolder(".".into()),
            "A file cannot be named \".\".",
        ),
        (
            " .. ",
            FileNameRefusal::NamesAFolder("..".into()),
            "A file cannot be named \"..\".",
        ),
        (
            "src/main.rs",
            FileNameRefusal::HasSlash,
            "A file name cannot contain \"/\".",
        ),
        (
            "../main.rs",
            FileNameRefusal::HasSlash,
            "A file name cannot contain \"/\".",
        ),
        (
            "one\ntwo.rs",
            FileNameRefusal::HasControlCharacter,
            "A file name cannot contain line breaks or other hidden characters.",
        ),
        (
            "nul\0.rs",
            FileNameRefusal::HasControlCharacter,
            "A file name cannot contain line breaks or other hidden characters.",
        ),
    ] {
        for windows in [false, true] {
            let got = refused("/p/main.rs", typed, windows);
            assert_eq!(got, refusal, "{typed:?}");
            assert_eq!(got.to_string(), sentence);
        }
    }
}

#[test]
fn a_name_is_measured_in_bytes_with_the_extension_it_ends_up_with() {
    let longest = "a".repeat(MAX_FILE_NAME_BYTES - ".rs".len());
    assert_eq!(renamed("/p/main.rs", &longest).len(), MAX_FILE_NAME_BYTES);

    let over = refused("/p/main.rs", &format!("{longest}a"), false);
    assert_eq!(over, FileNameRefusal::TooLong);
    assert_eq!(over.to_string(), "That name is too long.");

    // Two bytes a letter.
    assert_eq!(
        refused("/p/main.rs", &"م".repeat(127), false),
        FileNameRefusal::TooLong
    );
    assert_eq!(renamed("/p/main.rs", &"م".repeat(126)).len(), 255);
}

#[test]
fn windows_refuses_what_it_cannot_store() {
    for character in ['\\', '<', '>', ':', '"', '|', '?', '*'] {
        let refusal = refused("/p/main.rs", &format!("a{character}b.rs"), true);
        assert_eq!(refusal, FileNameRefusal::NotAllowedOnWindows(character));
        assert_eq!(
            refusal.to_string(),
            format!("Windows does not allow \"{character}\" in a file name.")
        );
    }

    let dot = refused("/p/main.rs", "engine.", true);
    assert_eq!(dot, FileNameRefusal::EndsWithDotOnWindows);
    assert_eq!(
        dot.to_string(),
        "Windows does not allow a file name to end with a dot."
    );

    for (typed, device) in [
        ("con", "con"),
        ("NUL.txt", "NUL"),
        ("com1.tar.gz", "com1"),
        ("aux .txt", "aux"),
    ] {
        let refusal = refused("/p/main.rs", typed, true);
        assert_eq!(
            refusal,
            FileNameRefusal::ReservedOnWindows(device.into()),
            "{typed}"
        );
        assert_eq!(
            refusal.to_string(),
            format!("Windows keeps the name \"{device}\" for itself.")
        );
    }

    for typed in ["util.ts", ".env", "console.log", "com10.txt", "خطة.md"] {
        assert_eq!(
            typed_file_name(Path::new("/p/main.rs"), typed, true),
            Ok(typed.to_string())
        );
    }
}

#[test]
fn a_note_keeps_its_own_name_and_a_dotfile_its_dot() {
    for (current, typed, kept) in [
        ("/n/C# notes.md", "C# notes.md", true),
        ("/n/C# notes.md", " C# notes.md ", true),
        ("/n/.gitignore", ".gitignore", true),
        ("/n/.gitignore", ".gitignore_global", true),
        ("/n/C# notes.md", "C# plans.md", false),
        ("/n/C# notes.md", "C# notes", false),
        ("/n/plan.md", ".plan.md", false),
        ("/n/.gitignore", "gitignore", false),
    ] {
        assert_eq!(
            is_kept_as_typed(Path::new(current), typed),
            kept,
            "{typed:?} for {current}"
        );
    }
}
