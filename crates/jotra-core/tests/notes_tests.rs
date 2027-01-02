use std::collections::HashSet;
use std::path::{Path, PathBuf};

use jotra_core::notes::{
    conflict_file_name, copy_name_parts, date_stem, dedupe_file_name, display_path,
    first_line_file_name, first_line_of, is_minted_stem, is_minted_title, minted_stem,
    note_file_stem, note_stem_for, recorded_root, recovered_file_name, refuse_notes_root,
    requested_note_name, resolve_notes_root, resolve_notes_root_from, sanitize_title,
    sanitize_title_or, DataFolderGuard, FirstLine, NotesRootError, NotesRootRefusal,
    NotesRootSources, DEFAULT_NOTES_FOLDER,
};

/// Absolute paths in these fixtures are spelled the Unix way; on Windows an
/// absolute path needs a drive, so every one goes through this.
fn abs(path: &str) -> String {
    if cfg!(windows) {
        format!("C:{path}")
    } else {
        path.to_string()
    }
}

fn home() -> PathBuf {
    PathBuf::from(abs("/home/tester"))
}

#[test]
fn resolve_notes_root_defaults_to_home_jotra() {
    let resolved = resolve_notes_root(None, Some(&home())).unwrap();
    assert_eq!(resolved, PathBuf::from(abs("/home/tester/Jotra")));
}

#[test]
fn resolve_notes_root_expands_leading_tilde() {
    let resolved = resolve_notes_root(Some("~/Documents/Notes"), Some(&home())).unwrap();
    assert_eq!(resolved, PathBuf::from(abs("/home/tester/Documents/Notes")));
}

#[test]
fn resolve_notes_root_rejects_relative_path() {
    let err = resolve_notes_root(Some("Notes"), Some(&home())).unwrap_err();
    assert_eq!(
        err,
        NotesRootError::NotAbsolute {
            path: "Notes".to_string()
        }
    );
}

#[test]
fn resolve_notes_root_treats_blank_as_default() {
    // A hand-edited blank must never stop the app launching.
    assert_eq!(
        resolve_notes_root(Some("   "), Some(&home())).unwrap(),
        PathBuf::from(abs("/home/tester/Jotra"))
    );
    assert_eq!(
        resolve_notes_root(Some(""), Some(&home())).unwrap(),
        PathBuf::from(abs("/home/tester/Jotra"))
    );
}

#[test]
fn resolve_notes_root_env_override_wins_over_config() {
    let resolved = resolve_notes_root_from(NotesRootSources {
        env_override: Some(abs("/tmp/jotra-dev-1431/notes").as_str()),
        configured: Some(abs("/home/tester/Documents/Notes").as_str()),
        default_root: Some(Path::new(&abs("/tmp/jotra-dev-1431/Jotra"))),
        home: Some(&home()),
    })
    .unwrap();
    assert_eq!(resolved, PathBuf::from(abs("/tmp/jotra-dev-1431/notes")));
}

#[test]
fn resolve_notes_root_blank_env_override_falls_through_to_config() {
    let resolved = resolve_notes_root_from(NotesRootSources {
        env_override: Some("  "),
        configured: Some(abs("/home/tester/Documents/Notes").as_str()),
        default_root: None,
        home: Some(&home()),
    })
    .unwrap();
    assert_eq!(resolved, PathBuf::from(abs("/home/tester/Documents/Notes")));
}

#[test]
fn resolve_notes_root_rejects_a_relative_env_override() {
    let err = resolve_notes_root_from(NotesRootSources {
        env_override: Some("notes"),
        configured: None,
        default_root: None,
        home: Some(&home()),
    })
    .unwrap_err();
    assert_eq!(
        err,
        NotesRootError::NotAbsolute {
            path: "notes".to_string()
        }
    );
}

#[test]
fn resolve_notes_root_uses_the_data_dir_when_no_root_is_configured() {
    // A dev or recording instance must never create the real home folder one.
    let resolved = resolve_notes_root_from(NotesRootSources {
        env_override: None,
        configured: None,
        default_root: Some(Path::new(&abs("/tmp/jotra-dev-1431/Jotra"))),
        home: Some(&home()),
    })
    .unwrap();
    assert_eq!(resolved, PathBuf::from(abs("/tmp/jotra-dev-1431/Jotra")));
}

#[test]
fn resolve_notes_root_prefers_a_configured_root_over_the_data_dir() {
    let resolved = resolve_notes_root_from(NotesRootSources {
        env_override: None,
        configured: Some(abs("/home/tester/Documents/Notes").as_str()),
        default_root: Some(Path::new(&abs("/tmp/jotra-dev-1431/Jotra"))),
        home: Some(&home()),
    })
    .unwrap();
    assert_eq!(resolved, PathBuf::from(abs("/home/tester/Documents/Notes")));
}

#[test]
fn resolve_notes_root_falls_back_to_home_without_a_data_dir() {
    let resolved = resolve_notes_root_from(NotesRootSources {
        env_override: None,
        configured: None,
        default_root: None,
        home: Some(&home()),
    })
    .unwrap();
    assert_eq!(resolved, PathBuf::from(abs("/home/tester/Jotra")));
}

#[test]
fn resolve_notes_root_needs_no_home_once_a_data_dir_is_set() {
    let resolved = resolve_notes_root_from(NotesRootSources {
        env_override: None,
        configured: None,
        default_root: Some(Path::new(&abs("/tmp/jotra-dev-1431/Jotra"))),
        home: None,
    })
    .unwrap();
    assert_eq!(resolved, PathBuf::from(abs("/tmp/jotra-dev-1431/Jotra")));
}

#[test]
fn resolve_notes_root_errors_without_home() {
    assert_eq!(
        resolve_notes_root(None, None).unwrap_err(),
        NotesRootError::NoHome
    );
    assert_eq!(
        resolve_notes_root(Some("~/Jotra"), None).unwrap_err(),
        NotesRootError::NoHome
    );
}

#[test]
fn resolve_notes_root_keeps_an_absolute_configured_path() {
    let resolved = resolve_notes_root(Some(abs("/data/notes").as_str()), Some(&home())).unwrap();
    assert_eq!(resolved, PathBuf::from(abs("/data/notes")));
}

#[test]
fn a_folder_is_recorded_only_when_its_text_names_it_again() {
    for kept in [
        "/home/tester/Jotra",
        "/home/tester/My Notes",
        "/home/tester/مجلد ملاحظات",
    ] {
        let folder = abs(kept);
        assert_eq!(
            recorded_root(Path::new(&folder)),
            Some(folder.clone()),
            "{folder}"
        );
    }
    for lost in [
        "/home/tester/My Notes ",
        "/home/tester/Notes\n",
        "/home/tester/Notes\u{a0}",
        "/home/tester/Notes\u{3000}",
    ] {
        assert_eq!(recorded_root(Path::new(&abs(lost))), None, "{lost:?}");
    }
    assert_eq!(recorded_root(Path::new("Notes")), None);
}

#[cfg(unix)]
#[test]
fn a_folder_whose_name_is_not_text_is_not_recorded() {
    use std::os::unix::ffi::OsStrExt;

    let folder = Path::new("/home/tester").join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
    assert_eq!(recorded_root(&folder), None);
}

#[test]
fn display_path_collapses_home_to_tilde() {
    let shown = display_path(Path::new(&abs("/home/tester/Jotra")), Some(&home()));
    assert_eq!(shown, Path::new("~").join("Jotra").to_string_lossy());

    let outside = display_path(Path::new(&abs("/data/notes")), Some(&home()));
    assert_eq!(outside, abs("/data/notes"));

    let no_home = display_path(Path::new(&abs("/home/tester/Jotra")), None);
    assert_eq!(no_home, abs("/home/tester/Jotra"));
}

#[test]
fn date_stem_is_iso_calendar_day() {
    let now = chrono::Utc::now();
    let stem = date_stem(now);

    let expected = now
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string();
    assert_eq!(stem, expected);
    assert_eq!(stem.len(), 10);
    assert!(chrono::NaiveDate::parse_from_str(&stem, "%Y-%m-%d").is_ok());
}

#[test]
fn minted_stem_is_jotra_then_the_local_date_and_minute() {
    let now = chrono::Utc::now();
    let stem = minted_stem(now);

    // `jotra-260921-0748`: four ASCII digits of date and four of clock, no
    // space anywhere, so nothing Jotra mints carries one.
    assert_eq!(stem.len(), "jotra-260921-0748".len(), "{stem}");
    assert!(!stem.contains(' '), "{stem}");
    let digits: String = stem.trim_start_matches("jotra-").replace('-', "");
    assert_eq!(digits.len(), 10, "{stem}");
    assert!(digits.chars().all(|c| c.is_ascii_digit()), "{stem}");
    assert!(is_minted_title(&stem), "{stem}");
}

#[test]
fn minted_stem_agrees_with_the_dated_stem_about_the_day() {
    // One instant, the same local calendar day in both: the minted name is
    // `date_stem`'s day without the century and its separators.
    let now = chrono::DateTime::parse_from_rfc3339("2026-09-06T10:11:12Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let date = date_stem(now);
    let day = format!("{}{}{}", &date[2..4], &date[5..7], &date[8..10]);

    assert!(
        minted_stem(now).starts_with(&format!("jotra-{day}-")),
        "{} does not carry {day}",
        minted_stem(now)
    );
}

#[test]
fn a_file_nobody_named_keeps_its_minted_name_and_never_gets_the_date() {
    let now = chrono::Utc::now();
    let stem = minted_stem(now);
    for name in [
        stem.clone(),
        format!("{stem}-2"),
        "jotra-260921-0748-12".to_string(),
        format!("{}260921-0748", jotra_core::legacy_names::MINTED_PREFIX),
    ] {
        assert!(is_minted_stem(&name), "{name}");
        assert_eq!(note_file_stem(&name, now), name);
    }
}

#[test]
fn a_title_from_before_minted_names_still_gives_way_to_the_date() {
    let now = chrono::Utc::now();
    let old_title = format!("{}1756000000000", jotra_core::legacy_names::MINTED_PREFIX);
    for title in [
        "jotra-1756000000000",
        old_title.as_str(),
        "jotra-4",
        "",
        "  ",
    ] {
        assert!(!is_minted_stem(title), "{title:?}");
        assert_eq!(note_file_stem(title, now), date_stem(now), "{title:?}");
    }
}

#[test]
fn a_name_a_person_typed_is_no_minted_stem() {
    for title in [
        "jotra-260921",
        "jotra-260921-074",
        "jotra-260921-07488",
        "jotra-260921-0748-",
        "jotra-260921-0748-2-3",
        "jotra-260921-0748-two",
        "jotra-260921-0748 notes",
        "260921-0748",
        "Groceries",
    ] {
        assert!(!is_minted_stem(title), "{title}");
    }
}

#[test]
fn a_first_line_names_the_file_once_a_line_break_ends_it() {
    assert_eq!(first_line_of("Budget", false), FirstLine::Unfinished);
    for finished in ["Budget plan\n", "Budget plan\r\n", "# Budget plan\n\nfair"] {
        assert_eq!(
            first_line_of(finished, false),
            FirstLine::Title("Budget plan"),
            "{finished:?}"
        );
    }
}

#[test]
fn a_first_line_somebody_left_names_the_file_as_it_stands() {
    assert_eq!(
        first_line_of("Buy milk", true),
        FirstLine::Title("Buy milk")
    );
    assert_eq!(
        first_line_of("Buy milk\nand eggs", true),
        FirstLine::Title("Buy milk")
    );
}

#[test]
fn a_line_with_no_title_in_it_yet_is_settled_only_by_its_line_break() {
    for content in ["", "  ", "\nBudget", "#", "- ", "---", "[[Budget]]"] {
        for has_left in [false, true] {
            assert_eq!(
                first_line_of(content, has_left),
                FirstLine::Unfinished,
                "{content:?}, left: {has_left}"
            );
        }
    }
    for content in ["# \nBudget", "- \n", "---\ntitle: Budget", "[[Budget]]\n"] {
        for has_left in [false, true] {
            assert_eq!(
                first_line_of(content, has_left),
                FirstLine::NamesNothing,
                "{content:?}, left: {has_left}"
            );
        }
    }
}

#[test]
fn a_first_line_gives_a_cleaned_name_in_the_files_own_format() {
    let (text, markdown) = (
        "/notes/jotra-260921-0748.txt",
        "/notes/jotra-260921-0748.md",
    );
    for (current, line, name) in [
        (text, "Groceries", Some("Groceries.txt")),
        (markdown, "Groceries", Some("Groceries.md")),
        (text, "Call the bank.", Some("Call the bank.txt")),
        (text, "Milk/eggs", Some("Milk eggs.txt")),
        (text, ".env", Some("env.txt")),
        (text, "Read README.md", Some("Read README.md.txt")),
        (markdown, "Read notes.txt", Some("Read notes.txt.md")),
        (text, "Groceries.TXT", Some("Groceries.txt")),
        (text, "C# notes", Some("C# notes.txt")),
        (markdown, "C# notes", Some("C notes.md")),
        (text, "مصاريف البيت.", Some("مصاريف البيت.txt")),
        (text, "???", None),
        (text, "...", None),
    ] {
        assert_eq!(
            first_line_file_name(Path::new(current), line).as_deref(),
            name,
            "{line:?} in {current}"
        );
    }
}

#[test]
fn dedupe_appends_hyphen_two_then_three() {
    let mut taken = HashSet::new();
    assert_eq!(dedupe_file_name("Notes", "md", &taken), "Notes.md");

    taken.insert("notes.md".to_string());
    assert_eq!(dedupe_file_name("Notes", "md", &taken), "Notes-2.md");

    taken.insert("notes-2.md".to_string());
    assert_eq!(dedupe_file_name("Notes", "md", &taken), "Notes-3.md");
}

#[test]
fn dedupe_is_case_insensitive() {
    let mut taken = HashSet::new();
    taken.insert("notes.md".to_string());
    assert_eq!(dedupe_file_name("NOTES", "md", &taken), "NOTES-2.md");
}

#[test]
fn dedupe_counts_a_decomposed_name_as_the_composed_one() {
    // macOS hands back "Cafe\u{301}.md" for a note a user typed as "Café.md".
    // Reading that as a free name picks a name the filesystem already holds,
    // and the write that follows is refused every time it is tried.
    let mut taken = HashSet::new();
    taken.insert("Cafe\u{301}.md".to_string());
    assert_eq!(dedupe_file_name("Caf\u{e9}", "md", &taken), "Café-2.md");

    let mut taken = HashSet::new();
    taken.insert("Caf\u{e9}.md".to_string());
    assert_eq!(
        dedupe_file_name("Cafe\u{301}", "md", &taken),
        "Cafe\u{301}-2.md"
    );
}

#[test]
fn dedupe_without_an_extension_keeps_the_bare_stem() {
    let mut taken = HashSet::new();
    assert_eq!(dedupe_file_name("Notes", "", &taken), "Notes");

    taken.insert("notes".to_string());
    assert_eq!(dedupe_file_name("Notes", "", &taken), "Notes-2");
}

#[test]
fn sanitize_removes_path_separators() {
    let cleaned = sanitize_title("a/b").unwrap();
    assert_eq!(cleaned, "a b");
    assert!(!cleaned.contains('/'));

    let windows = sanitize_title("a\\b").unwrap();
    assert_eq!(windows, "a b");
    assert!(!windows.contains('\\'));
}

#[test]
fn sanitize_removes_colon() {
    let cleaned = sanitize_title("a:b").unwrap();
    assert_eq!(cleaned, "a b");
    assert!(!cleaned.contains(':'));
}

#[test]
fn sanitize_removes_the_remaining_illegal_characters() {
    let cleaned = sanitize_title("a<b>c\"d|e?f*g").unwrap();
    assert_eq!(cleaned, "a b c d e f g");
    for illegal in ['<', '>', '"', '|', '?', '*'] {
        assert!(!cleaned.contains(illegal), "{illegal} survived");
    }
}

#[test]
fn sanitize_strips_leading_dots() {
    assert_eq!(sanitize_title(".hidden").unwrap(), "hidden");
    assert_eq!(sanitize_title("..hidden").unwrap(), "hidden");
}

#[test]
fn sanitize_strips_trailing_dot() {
    assert_eq!(sanitize_title("name.").unwrap(), "name");
}

#[test]
fn sanitize_strips_trailing_space() {
    assert_eq!(sanitize_title("name ").unwrap(), "name");
}

#[test]
fn sanitize_collapses_whitespace_runs() {
    assert_eq!(sanitize_title("a   b\t\tc").unwrap(), "a b c");
}

#[test]
fn sanitize_suffixes_reserved_con() {
    assert_eq!(sanitize_title("CON").unwrap(), "CON_");
    assert_eq!(sanitize_title("com4").unwrap(), "com4_");
    assert_eq!(sanitize_title("LPT9").unwrap(), "LPT9_");
}

#[test]
fn sanitize_suffixes_reserved_nul_with_extension() {
    assert_eq!(sanitize_title("NUL.md").unwrap(), "NUL_.md");
}

#[test]
fn sanitize_leaves_a_name_that_only_starts_like_a_reserved_one() {
    assert_eq!(sanitize_title("CONTRACT").unwrap(), "CONTRACT");
    assert_eq!(sanitize_title("COM10").unwrap(), "COM10");
}

#[test]
fn sanitize_removes_control_characters() {
    let cleaned = sanitize_title("a\u{0}b\u{7}c\nd").unwrap();
    assert_eq!(cleaned, "a b c d");
    assert!(!cleaned.chars().any(char::is_control));
}

#[test]
fn sanitize_truncates_arabic_title_at_grapheme_boundary_under_200_bytes() {
    let raw: String = "م".repeat(300);
    assert_eq!(raw.len(), 600);

    let cleaned = sanitize_title(&raw).unwrap();

    assert!(cleaned.len() <= 200, "{} bytes", cleaned.len());
    assert!(std::str::from_utf8(cleaned.as_bytes()).is_ok());
    // Two bytes per character, so the byte cap lands before the 120-grapheme
    // cap and the last character has to be whole.
    assert_eq!(cleaned.chars().count(), 100);
    assert!(raw.starts_with(&cleaned));
}

#[test]
fn sanitize_truncates_a_long_ascii_title_to_120_graphemes() {
    let raw: String = "a".repeat(300);
    let cleaned = sanitize_title(&raw).unwrap();
    assert_eq!(cleaned.chars().count(), 120);
}

#[test]
fn sanitize_returns_none_for_all_illegal_input() {
    assert_eq!(sanitize_title("///"), None);
    assert_eq!(sanitize_title("   "), None);
    assert_eq!(sanitize_title("..."), None);
    assert_eq!(sanitize_title(""), None);
}

#[test]
fn sanitize_title_or_falls_back_when_nothing_survives() {
    assert_eq!(sanitize_title_or("///", "2026-08-28"), "2026-08-28");
    assert_eq!(
        sanitize_title_or("Meeting notes", "2026-08-28"),
        "Meeting notes"
    );
}

#[test]
fn conflict_file_name_is_the_stem_a_date_and_a_dotted_clock() {
    let now = chrono::DateTime::parse_from_rfc3339("2026-08-29T09:41:07Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let name = conflict_file_name("Meeting notes", "md", now);

    let local = now.with_timezone(&chrono::Local);
    assert_eq!(
        name,
        format!(
            "Meeting notes (conflict {}).md",
            local.format("%Y-%m-%d %H.%M.%S")
        )
    );
    assert!(!name.contains(':'), "{name}");
}

#[test]
fn conflict_file_name_without_an_extension_has_no_trailing_dot() {
    let now = chrono::Utc::now();
    let name = conflict_file_name("Makefile", "", now);
    assert!(name.starts_with("Makefile (conflict "), "{name}");
    assert!(name.ends_with(')'), "{name}");
}

#[test]
fn a_copy_keeps_the_name_of_a_file_whose_name_leaves_room() {
    for (name, stem, extension) in [
        ("Plan.txt", "Plan", "txt"),
        ("archive.tar.gz", "archive.tar", "gz"),
        ("Makefile", "Makefile", ""),
        (".gitignore", ".gitignore", ""),
        (
            "v1. the plan as it stood before the meeting",
            "v1. the plan as it stood before the meeting",
            "",
        ),
    ] {
        assert_eq!(copy_name_parts(name), (stem, extension), "{name}");
    }
}

/// Every copy has to fit what a file system takes, with the date, a counter and
/// the extension, whatever script the name is in.
#[test]
fn a_copy_of_a_file_with_a_very_long_name_fits_in_a_file_name() {
    let now = chrono::Utc::now();
    let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
    for name in [
        format!("{}.txt", "a".repeat(251)),
        format!("{}.markdown", "\u{645}".repeat(120)),
        format!("{}.md", family.repeat(13)),
        format!("v1. {}", "b".repeat(250)),
        "c".repeat(255),
    ] {
        let (stem, extension) = copy_name_parts(&name);
        assert!(!stem.is_empty() && name.starts_with(stem), "{name}");
        if name.starts_with(family) {
            assert_eq!(stem.len() % family.len(), 0, "a character was cut in two");
        }
        for dated in [
            recovered_file_name(stem, "", now),
            conflict_file_name(stem, "", now),
        ] {
            let taken = HashSet::from([dated.clone(), format!("{dated}.{extension}")]);
            let copy = dedupe_file_name(&dated, extension, &taken);
            assert!(copy.len() <= 255, "{} bytes: {copy}", copy.len());
        }
    }
}

#[test]
fn recovered_file_name_carries_the_same_dated_shape() {
    let now = chrono::DateTime::parse_from_rfc3339("2026-08-29T09:41:07Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let name = recovered_file_name("Meeting notes", "md", now);

    let local = now.with_timezone(&chrono::Local);
    assert_eq!(
        name,
        format!(
            "Meeting notes (recovered {}).md",
            local.format("%Y-%m-%d %H.%M.%S")
        )
    );
    assert_ne!(name, conflict_file_name("Meeting notes", "md", now));
}

/// Jotra's data folder in the tests below, with the notes folder beside it.
fn jotra_dir() -> PathBuf {
    PathBuf::from(abs("/home/tester/.local/share/jotra"))
}

fn notes_root() -> PathBuf {
    PathBuf::from(abs("/home/tester/Jotra"))
}

fn data_guard(in_force: &Path) -> DataFolderGuard<'_> {
    DataFolderGuard {
        in_force,
        home: None,
    }
}

#[test]
fn the_data_folder_itself_cannot_be_the_notes_folder() {
    assert_eq!(
        refuse_notes_root(&jotra_dir(), &notes_root(), data_guard(&jotra_dir())),
        Some(NotesRootRefusal::HoldsJotraData)
    );
}

#[test]
fn a_folder_above_the_data_folder_cannot_be_the_notes_folder() {
    let above = PathBuf::from(abs("/home/tester/.local/share"));
    assert_eq!(
        refuse_notes_root(&above, &notes_root(), data_guard(&jotra_dir())),
        Some(NotesRootRefusal::HoldsJotraData)
    );
}

#[test]
fn a_folder_inside_the_data_folder_cannot_be_the_notes_folder() {
    let archive = jotra_dir().join("archive");
    assert_eq!(
        refuse_notes_root(&archive, &notes_root(), data_guard(&jotra_dir())),
        Some(NotesRootRefusal::HoldsJotraData),
        "the archive folder would become its own destination"
    );
}

#[test]
fn a_folder_beside_the_data_folder_is_accepted() {
    let beside = PathBuf::from(abs("/home/tester/.local/share/writing"));
    assert_eq!(
        refuse_notes_root(&beside, &notes_root(), data_guard(&jotra_dir())),
        None
    );
    assert_eq!(
        refuse_notes_root(
            &PathBuf::from(abs("/home/tester/Dropbox/Notes")),
            &notes_root(),
            data_guard(&jotra_dir())
        ),
        None
    );
}

#[test]
fn a_folder_inside_the_notes_folder_is_refused_and_the_notes_folder_itself_is_not() {
    assert_eq!(
        refuse_notes_root(
            &notes_root().join("deeper"),
            &notes_root(),
            data_guard(&jotra_dir())
        ),
        Some(NotesRootRefusal::InsideNotesFolder)
    );
    assert_eq!(
        refuse_notes_root(&notes_root(), &notes_root(), data_guard(&jotra_dir())),
        None,
        "picking the folder it is already in has nothing to do"
    );
}

#[test]
fn a_folder_that_contains_the_notes_folder_is_an_ordinary_move() {
    let current = PathBuf::from(abs("/volumes/sync/Notes/Jotra"));
    assert_eq!(
        refuse_notes_root(
            current.parent().unwrap(),
            &current,
            data_guard(&jotra_dir())
        ),
        None
    );
}

#[test]
fn the_default_folder_under_the_data_folder_is_accepted() {
    let default_under_data = jotra_dir().join(DEFAULT_NOTES_FOLDER);
    assert_eq!(
        refuse_notes_root(&default_under_data, &notes_root(), data_guard(&jotra_dir())),
        None,
        "an instance running against its own data folder keeps its notes there"
    );
    assert_eq!(
        resolve_notes_root_from(NotesRootSources {
            default_root: Some(&jotra_dir().join(DEFAULT_NOTES_FOLDER)),
            home: Some(&home()),
            ..NotesRootSources::default()
        })
        .unwrap(),
        default_under_data,
        "and that is the folder the resolver picks"
    );
    assert_eq!(
        refuse_notes_root(
            &jotra_dir().join("archive"),
            &notes_root(),
            data_guard(&jotra_dir())
        ),
        Some(NotesRootRefusal::HoldsJotraData),
        "every other folder inside the data folder stays out"
    );
    assert_eq!(
        refuse_notes_root(
            &jotra_dir().join(DEFAULT_NOTES_FOLDER).join("deeper"),
            &notes_root(),
            data_guard(&jotra_dir())
        ),
        Some(NotesRootRefusal::HoldsJotraData),
        "and so does a folder under the accepted one"
    );
}

#[test]
fn a_markdown_name_replaces_what_a_wikilink_reads_as_syntax() {
    assert_eq!(note_stem_for("C# notes", "md").as_deref(), Some("C notes"));
    assert_eq!(
        note_stem_for("Q3 [draft]", "md").as_deref(),
        Some("Q3 draft")
    );
    assert_eq!(
        note_stem_for("block^ref", "markdown").as_deref(),
        Some("block ref")
    );
    assert_eq!(note_stem_for("a#b", "MD").as_deref(), Some("a b"));
    assert_eq!(note_stem_for("### ^ []", "md"), None);
}

#[test]
fn any_other_name_keeps_what_no_link_reads() {
    assert_eq!(
        note_stem_for("C# notes", "txt").as_deref(),
        Some("C# notes")
    );
    assert_eq!(
        note_stem_for("Q3 [draft]", "").as_deref(),
        Some("Q3 [draft]")
    );
    assert_eq!(sanitize_title("C# [x] ^y").as_deref(), Some("C# [x] ^y"));
    assert_eq!(note_stem_for("a:b", "txt").as_deref(), Some("a b"));
}

#[test]
fn a_requested_name_takes_the_policy_of_the_format_it_lands_in() {
    assert_eq!(
        requested_note_name("C# notes.md", "txt"),
        Some(("C notes".to_string(), "md"))
    );
    assert_eq!(
        requested_note_name("C# notes", "txt"),
        Some(("C# notes".to_string(), "txt"))
    );
    assert_eq!(
        requested_note_name("C# notes", "md"),
        Some(("C notes".to_string(), "md"))
    );
    assert_eq!(requested_note_name("#.md", "txt"), None);
}

#[test]
fn the_windows_console_and_superscript_device_names_are_suffixed() {
    assert_eq!(sanitize_title("CONIN$").as_deref(), Some("CONIN$_"));
    assert_eq!(sanitize_title("conout$.md").as_deref(), Some("conout$_.md"));
    assert_eq!(
        sanitize_title("COM\u{00B9}").as_deref(),
        Some("COM\u{00B9}_")
    );
    assert_eq!(
        sanitize_title("LPT\u{00B3}").as_deref(),
        Some("LPT\u{00B3}_")
    );
}
