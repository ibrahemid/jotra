//! Search in Arabic, CJK and accented text, and for what no word index keeps, a
//! short word or a symbol: the folded index (migration 051), the short index
//! (migration 053) and the plan that says what each is asked.

use std::path::{Path, PathBuf};

use jotra_core::search::{plan_search, SearchHit};
use jotra_storage::database::connection::open_database;
use jotra_storage::database::index_repair::{repair_notes_index, IndexRepairOutcome};
use jotra_storage::database::migrations::run_migrations;
use jotra_storage::notes_index::{self, NotesIndex, NotesIndexStore};
use rusqlite::Connection;
use tempfile::TempDir;

fn fixture() -> (TempDir, Connection, PathBuf) {
    let dir = TempDir::new().expect("tempdir");
    let conn = open_database(&dir.path().join("jotra.db")).expect("open_database");
    run_migrations(&conn).expect("migrations");
    let notes = dir.path().join("notes");
    std::fs::create_dir_all(&notes).expect("create notes dir");
    (dir, conn, notes)
}

fn indexed(conn: &Connection, notes: &Path, files: &[(&str, &str)]) {
    for (name, body) in files {
        std::fs::write(notes.join(name), body).expect("write note");
    }
    notes_index::reconcile(conn, notes, &|| false, &|_| false).expect("reconcile");
}

fn hits(conn: &Connection, raw: &str) -> Vec<SearchHit> {
    let query = plan_search(raw).expect("query");
    let index = NotesIndex::new(conn);
    let hits = index.search(&query, 50).expect("search");
    assert_eq!(
        index.search_count(&query).expect("count"),
        hits.len(),
        "the count and the hits disagree for {raw}"
    );
    hits
}

fn names(conn: &Connection, raw: &str) -> Vec<String> {
    let mut names: Vec<String> = hits(conn, raw).into_iter().map(|hit| hit.title).collect();
    names.sort();
    names
}

fn matched(hit: &SearchHit) -> Vec<String> {
    hit.snippet
        .iter()
        .filter(|segment| segment.matched)
        .map(|segment| segment.text.clone())
        .collect()
}

#[test]
fn a_query_without_harakat_finds_a_note_written_with_them() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("with.md", "هذه مُلاحَظةٌ مهمة\n"),
            ("without.md", "وهذه ملاحظة أخرى\n"),
            ("other.md", "nothing here\n"),
        ],
    );

    assert_eq!(names(&conn, "ملاحظة"), vec!["with.md", "without.md"]);
    assert_eq!(names(&conn, "مُلاحَظةٌ"), vec!["with.md", "without.md"]);
}

fn shown(hit: &SearchHit) -> String {
    hit.snippet
        .iter()
        .map(|segment| segment.text.as_str())
        .collect()
}

#[test]
fn a_folded_hit_shows_the_note_as_written() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("with.md", "عنوان\nهذه مُلاحَظةٌ مهمة\n"),
            ("hamza.md", "رسالة إلى أحمد\n"),
            ("short.md", "ذهبتُ فِي الصباح\n"),
            ("ملاحظات.md", "نصٌّ قصير\n"),
        ],
    );

    let with = hits(&conn, "مُلاحَظةٌ مهمة");
    assert_eq!(with.len(), 1);
    assert_eq!(with[0].line, Some(2));
    assert_eq!(shown(&with[0]), "هذه مُلاحَظةٌ مهمة");
    assert_eq!(matched(&with[0]), vec!["مُلاحَظةٌ", "مهمة"]);

    let hamza = hits(&conn, "احمد");
    assert_eq!(hamza.len(), 1);
    assert_eq!(shown(&hamza[0]), "رسالة إلى أحمد");
    assert_eq!(matched(&hamza[0]), vec!["أحمد"]);

    let short = hits(&conn, "في");
    assert_eq!(short.len(), 1);
    assert_eq!(short[0].line, Some(1));
    assert_eq!(matched(&short[0]), vec!["فِي"]);

    let named = hits(&conn, "ملاحظات");
    assert_eq!(named.len(), 1);
    assert_eq!(named[0].line, None);
    assert_eq!(shown(&named[0]), "نصٌّ قصير");
}

#[test]
fn letter_variants_find_each_other() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("hamza.md", "رسالة إلى أحمد\n"),
            ("plain.md", "رساله الي احمد\n"),
        ],
    );

    assert_eq!(names(&conn, "احمد"), vec!["hamza.md", "plain.md"]);
    assert_eq!(names(&conn, "إلى أحمد"), vec!["hamza.md", "plain.md"]);
    assert_eq!(names(&conn, "رسالة"), vec!["hamza.md", "plain.md"]);
}

#[test]
fn a_cjk_word_is_found_inside_a_run() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("diary.md", "第一行\n我喜欢写作和读书\n"),
            ("other.md", "别的内容\n"),
        ],
    );

    let short = hits(&conn, "写作");
    assert_eq!(short.len(), 1);
    assert_eq!(short[0].title, "diary.md");
    assert_eq!(short[0].line, Some(2));
    assert_eq!(matched(&short[0]), vec!["写作"]);

    let long = hits(&conn, "喜欢写");
    assert_eq!(long.len(), 1);
    assert_eq!(long[0].line, Some(2));
    assert_eq!(matched(&long[0]), vec!["喜欢写"]);

    assert!(hits(&conn, "作文").is_empty());
}

#[test]
fn a_one_character_cjk_word_is_found_inside_a_run() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("cat.md", "第一行\n我的猫很可爱\n"),
            ("house.md", "우리 집\n"),
            ("other.md", "别的内容\n"),
        ],
    );

    let cat = hits(&conn, "猫");
    assert_eq!(cat.len(), 1);
    assert_eq!(cat[0].title, "cat.md");
    assert_eq!(cat[0].line, Some(2));
    assert_eq!(names(&conn, "집"), vec!["house.md"]);
}

#[test]
fn a_mixed_query_needs_every_run() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("plan.md", "Plan: 写作 every day\n"),
            ("words.md", "写作 only\n"),
        ],
    );

    assert_eq!(names(&conn, "写作 plan"), vec!["plan.md"]);
    assert_eq!(names(&conn, "写作"), vec!["plan.md", "words.md"]);
}

#[test]
fn a_latin_search_is_answered_by_the_word_index_as_before() {
    let (_dir, conn, notes) = fixture();
    indexed(&conn, &notes, &[("cafe.md", "Émile went to the café\n")]);

    assert_eq!(names(&conn, "emile"), vec!["cafe.md"]);
    assert_eq!(names(&conn, "cafe\u{301}"), vec!["cafe.md"]);
}

#[test]
fn a_forgotten_note_leaves_the_folded_index() {
    let (_dir, conn, notes) = fixture();
    indexed(&conn, &notes, &[("diary.md", "我喜欢写作\n")]);
    assert_eq!(names(&conn, "写作"), vec!["diary.md"]);

    std::fs::remove_file(notes.join("diary.md")).expect("remove");
    notes_index::reconcile(&conn, &notes, &|| false, &|_| false).expect("reconcile");

    assert!(hits(&conn, "写作").is_empty());
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM files_folded", [], |row| row.get(0))
        .expect("count");
    assert_eq!(rows, 0);
}

#[test]
fn only_notes_in_a_folded_script_take_a_folded_row() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[("latin.md", "plain text\n"), ("arabic.md", "نص\n")],
    );

    let rows: i64 = conn
        .query_row("SELECT count(*) FROM files_folded", [], |row| row.get(0))
        .expect("count");
    assert_eq!(rows, 1);
}

#[test]
fn migration_051_fills_the_folded_index_from_the_text_already_indexed() {
    let (_dir, conn, notes) = fixture();
    indexed(&conn, &notes, &[("diary.md", "我喜欢写作\n")]);
    conn.execute_batch("DROP TABLE files_folded; DELETE FROM schema_version WHERE version = 51;")
        .expect("back to 050");
    std::fs::remove_file(notes.join("diary.md")).expect("the file is not read again");

    run_migrations(&conn).expect("migrations");

    assert_eq!(names(&conn, "写作"), vec!["diary.md"]);
}

#[test]
fn a_lost_folded_index_is_recreated_and_refilled() {
    let (_dir, conn, notes) = fixture();
    indexed(&conn, &notes, &[("note.md", "مُلاحَظةٌ\n")]);
    conn.execute_batch("DROP TABLE files_folded;")
        .expect("drop");

    let outcome = repair_notes_index(&conn).expect("repair");

    assert_eq!(outcome, IndexRepairOutcome::Repaired);
    assert_eq!(names(&conn, "ملاحظة"), vec!["note.md"]);
}

fn titles(conn: &Connection, raw: &str) -> Vec<String> {
    hits(conn, raw).into_iter().map(|hit| hit.title).collect()
}

#[test]
fn a_one_character_word_beside_another_is_looked_for() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("Chapter 1.md", "# Chapter 1 small start\n"),
            ("Chapter 2.md", "# Chapter 2 middle\n"),
            ("Chapter 3.md", "# Chapter 3 the end\n"),
            ("Release.md", "version 1.2.0 is out\n"),
            ("Old.md", "v1.9 was the last one\n"),
        ],
    );

    assert_eq!(names(&conn, "chapter 3"), vec!["Chapter 3.md"]);
    assert_eq!(names(&conn, "3 chapter"), vec!["Chapter 3.md"]);
    assert_eq!(names(&conn, "1.2.0"), vec!["Release.md"]);
    assert_eq!(names(&conn, "v1.9"), vec!["Old.md"]);
    assert!(names(&conn, "chapter 4").is_empty());
}

/// Every chapter holds the word chapter and a 3 somewhere. The one whose words
/// stand side by side, as they were typed, comes first.
#[test]
fn words_standing_side_by_side_come_first() {
    let (_dir, conn, notes) = fixture();
    for number in 1..=12 {
        let text = format!(
            "# Chapter {number}\n\n{}",
            "They waited until 3 and spoke of it. ".repeat(5 * number)
        );
        std::fs::write(notes.join(format!("Chapter {number}.md")), text).expect("write note");
    }
    notes_index::reconcile(&conn, &notes, &|| false, &|_| false).expect("reconcile");

    let found = titles(&conn, "chapter 3");
    assert_eq!(found.len(), 12);
    assert_eq!(found[0], "Chapter 3.md");
}

/// A book whose chapters speak of each other. The one asked for is the one named
/// so, however long it is, and it still shows the line its text has the words on.
#[test]
fn a_note_named_as_it_was_typed_comes_first() {
    let (_dir, conn, notes) = fixture();
    let filler = "the harbour at night ".repeat(500);
    let third = format!("{filler}\n{filler}\nend of chapter 3\n");
    indexed(
        &conn,
        &notes,
        &[
            ("Chapter 1.md", "After chapter 3 read chapter 3 again.\n"),
            ("Chapter 2.md", "chapter 3, chapter 3, chapter 3\n"),
            ("Chapter 3.md", &third),
            ("Notes.md", "chapter 3\n"),
        ],
    );

    let found = hits(&conn, "Chapter 3");
    assert_eq!(found.len(), 4);
    assert_eq!(
        (found[0].title.as_str(), found[0].line),
        ("Chapter 3.md", Some(3))
    );
    assert_eq!(matched(&found[0]), vec!["chapter 3"]);
}

/// Each chapter speaks of the third one and has a 3 on its own besides, so only
/// the names tell them apart.
#[test]
fn the_chapter_asked_for_comes_first_in_any_script() {
    let arabic_digits = |number: usize| -> String {
        number
            .to_string()
            .bytes()
            .filter_map(|digit| char::from_u32(0x0660 + u32::from(digit - b'0')))
            .collect()
    };
    for (word, text, arabic) in [
        (
            "Chapter",
            "They waited until 3 and spoke of Chapter 3.",
            false,
        ),
        ("الفصل", "انتظروا حتى 3 ثم تحدثوا عن الفصل 3 طويلا.", false),
        ("باب", "انتظروا حتى ٣ ثم تحدثوا عن باب ٣ طويلا.", true),
        ("章节", "他们等到 3 点，又说起章节 3。", false),
    ] {
        let (_dir, conn, notes) = fixture();
        let number = |number: usize| match arabic {
            true => arabic_digits(number),
            false => number.to_string(),
        };
        for chapter in 1..=40 {
            let title = format!("{word} {}", number(chapter));
            std::fs::write(
                notes.join(format!("{title}.md")),
                format!("# {title}\n\n{text}\n"),
            )
            .expect("write note");
        }
        notes_index::reconcile(&conn, &notes, &|| false, &|_| false).expect("reconcile");

        let asked = format!("{word} {}", number(3));
        let found = titles(&conn, &asked);
        assert_eq!(found.len(), 40, "{asked}");
        assert_eq!(found[0], format!("{asked}.md"));
    }
}

#[test]
fn words_side_by_side_come_before_the_same_words_apart_in_any_script() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("a1.md", "الفصل ثم الفصل ثم الفصل وفيه 3 كتب\n"),
            ("a2.md", "كانت هذه نهاية الفصل-3 كما قال المؤلف في كتابه\n"),
            ("b1.md", "这个章节有 3 个人\n"),
            ("b2.md", "说起章节 30 和章节3。\n"),
        ],
    );

    assert_eq!(titles(&conn, "الفصل 3"), vec!["a2.md", "a1.md"]);
    assert_eq!(titles(&conn, "章节 3"), vec!["b2.md", "b1.md"]);
}

/// A number is whole in every script's digits, and an Arabic letter on its own is
/// not, because `و` is written onto the word after it.
#[test]
fn a_single_arabic_digit_is_a_whole_number() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("باب ٣.md", "البداية\n"),
            ("باب ١٣.md", "الوسط\n"),
            ("باب ٣٠.md", "النهاية\n"),
            ("فصل.md", "باب۳\n"),
            ("رسالة.md", "من محمد وأحمد\n"),
        ],
    );

    assert_eq!(names(&conn, "باب ٣"), vec!["باب ٣.md"]);
    assert_eq!(names(&conn, "باب ۳"), vec!["فصل.md"]);
    assert_eq!(names(&conn, "محمد و أحمد"), vec!["رسالة.md"]);
}

/// One letter or digit is on many lines. A hit opens where its words are.
#[test]
fn a_word_that_stands_all_over_a_long_note_is_shown_without_a_wait() {
    let (_dir, conn, notes) = fixture();
    let diary = format!(
        "# Diary\n\n{}",
        "the badger and the ferret\n".repeat(160_000)
    );
    indexed(
        &conn,
        &notes,
        &[
            ("long.md", &diary),
            ("short.md", "# List\n\nall the badgers\n"),
        ],
    );

    let asked = std::time::Instant::now();
    let found = hits(&conn, "the");
    // Weighing every match against the others takes more than a minute here.
    assert!(
        asked.elapsed() < std::time::Duration::from_secs(15),
        "{:?}",
        asked.elapsed()
    );

    for (name, line) in [("long.md", 3), ("short.md", 3)] {
        let hit = found.iter().find(|hit| hit.title == name).expect(name);
        assert_eq!(hit.line, Some(line), "{name}");
        assert!(
            matched(hit).iter().all(|word| word == "the"),
            "{name}: {:?}",
            hit.snippet
        );
        assert!(shown(hit).contains("the badger"), "{name}: {}", shown(hit));
    }
}

#[test]
fn a_hit_opens_on_the_line_of_its_words_not_of_a_single_letter() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("pills.md", "Option d is out.\n\nTake vitamin d daily.\n"),
            (
                "health.md",
                "2 eggs\nflour\n\nliving with type 2 diabetes\n",
            ),
            ("كتاب.md", "3 أشياء\nالفصل الأول\n"),
            ("书.md", "3 个苹果\n这个章节很长\n"),
            ("steps.md", "steps 1, 2, 0 are done\nversion 1.2.0 is out\n"),
            ("words.md", "known as well\na well-known author\n"),
            ("code.md", "the editor\n\nedits two buffers\n"),
        ],
    );

    for (raw, line, marks) in [
        ("vitamin d", 3, vec!["vitamin d"]),
        ("type 2 diabetes", 4, vec!["type 2 diabetes"]),
        ("الفصل 3", 2, vec!["الفصل"]),
        ("章节 3", 2, vec!["章节"]),
        ("1.2.0", 2, vec!["1.2.0"]),
        ("well-known", 2, vec!["well-known"]),
        ("edit buf", 3, vec!["edits", "buffers"]),
    ] {
        let found = hits(&conn, raw);
        assert_eq!(found.len(), 1, "{raw}");
        assert_eq!(found[0].line, Some(line), "{raw}");
        assert_eq!(matched(&found[0]), marks, "{raw}");
    }
}

/// The words are in the name, and the letter that is in the text is in most.
#[test]
fn a_single_letter_alone_is_no_line_to_open_on() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("Vitamin D.md", "Pills\n\nOption d is out.\n"),
            ("الفصل 3.md", "البداية\nانتظروا حتى 3\n"),
            ("a b.md", "Pills\nthe a\nthe a and b\n"),
            ("Numbers.md", "Pills\nsteps 1, 2, 0 are done\n"),
        ],
    );

    for (raw, line) in [
        ("vitamin d", None),
        ("الفصل 3", None),
        ("a b", Some(3)),
        ("1.2.0", Some(2)),
    ] {
        let found = hits(&conn, raw);
        assert_eq!(found.len(), 1, "{raw}");
        assert_eq!(found[0].line, line, "{raw}");
    }
}

/// A paragraph is often one long line, and a row has room for a part of it.
#[test]
fn a_hit_in_a_long_line_shows_the_part_its_words_are_in() {
    let (_dir, conn, notes) = fixture();
    let english = "Nothing of the kind is here. ".repeat(20);
    let arabic = "لا شيء من ذلك هنا. ".repeat(20);
    indexed(
        &conn,
        &notes,
        &[
            (
                "pills.md",
                &format!("Option d is out. {english}Take vitamin d daily. {english}\n"),
            ),
            (
                "كتاب.md",
                &format!("3 أشياء. {arabic}هذا هو الفصل 3 كله. {arabic}\n"),
            ),
        ],
    );

    for (raw, text) in [
        ("vitamin d", "Take vitamin d daily."),
        ("الفصل 3", "هذا هو الفصل 3 كله."),
    ] {
        let found = hits(&conn, raw);
        assert_eq!(found.len(), 1, "{raw}");
        assert_eq!(found[0].line, Some(1), "{raw}");
        assert!(shown(&found[0]).contains(text), "{}", shown(&found[0]));
        assert_eq!(matched(&found[0]), vec![raw]);
    }
}

/// A note's text is read to see what the index cannot tell, and only then: here
/// every text is one that cannot be read.
#[test]
fn no_text_is_read_for_what_the_index_can_tell() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("late.md", "it's late\n"),
            ("folders.md", "see data/base\n"),
            ("list.md", "13. and .50\n"),
        ],
    );
    conn.execute_batch("UPDATE files_fts_content SET c1 = x'FF';")
        .expect("spoil the texts");

    let index = NotesIndex::new(&conn);
    for (raw, found) in [("it's late", 1), ("a/b", 1), ("3.50", 0)] {
        let query = plan_search(raw).expect("query");
        assert_eq!(index.search_count(&query).expect(raw), found, "{raw}");
    }
}

#[test]
fn a_last_letter_no_note_holds_as_a_word_is_the_start_of_one() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("Plan budget.md", "money\n"),
            ("Plan.md", "nothing yet\n"),
            ("计划.md", "用Plan做budget\n"),
        ],
    );

    assert_eq!(names(&conn, "plan b"), vec!["Plan budget.md", "计划.md"]);
    assert!(names(&conn, "plan q").is_empty());
    assert!(names(&conn, "plan b.").is_empty(), "the letter is finished");

    std::fs::write(notes.join("Plan B.md"), "the other one\n").expect("write note");
    notes_index::reconcile(&conn, &notes, &|| false, &|_| false).expect("reconcile");
    assert_eq!(names(&conn, "plan b"), vec!["Plan B.md"]);
}

/// A version is written with a letter or a name before it as often as
/// without, and the word index reads the two as one word.
#[test]
fn a_number_is_found_behind_the_letters_before_it() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("Release v1.2.0.md", "out now\n"),
            ("setup.md", "first\nuses python3.11 here\n"),
            ("dates.md", "1 of 2, then 0. and 3, or 11\n"),
            ("版本.md", "第一行\n版本1.2.0发布\n"),
        ],
    );

    assert_eq!(names(&conn, "1.2.0"), vec!["Release v1.2.0.md", "版本.md"]);
    assert_eq!(names(&conn, "release 1.2.0"), vec!["Release v1.2.0.md"]);
    let setup = hits(&conn, "3.11");
    assert_eq!(setup.len(), 1);
    assert_eq!(setup[0].line, Some(2));
    assert_eq!(matched(&setup[0]), vec!["3.11"]);
}

#[test]
fn a_latin_word_is_found_inside_a_run_of_another_script() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("zh.md", "第一行\n我们使用React开发\n"),
            ("ja.md", "新しいiPhoneを買う\n"),
            ("ar.md", "استخدم الـAPI هنا\n"),
            ("en.md", "React and iPhone and API\n"),
            ("other.md", "nothing of the kind\n"),
        ],
    );

    assert_eq!(titles(&conn, "React"), vec!["en.md", "zh.md"]);
    assert_eq!(titles(&conn, "iphone"), vec!["en.md", "ja.md"]);
    assert_eq!(titles(&conn, "API"), vec!["en.md", "ar.md"]);
    let zh = &hits(&conn, "react")[1];
    assert_eq!(zh.line, Some(2));
    assert_eq!(matched(zh), vec!["React"]);
    assert_eq!(shown(zh), "我们使用React开发");
}

#[test]
fn a_two_letter_word_is_found_inside_a_run_where_a_word_starts() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("glued.md", "发email给我\n我用AI写作\n"),
            ("apart.md", "AI tools\n"),
            ("inside.md", "发email给我\n"),
        ],
    );

    assert_eq!(titles(&conn, "AI"), vec!["apart.md", "glued.md"]);
    let glued = &hits(&conn, "ai")[1];
    assert_eq!(glued.line, Some(2));
    assert_eq!(matched(glued), vec!["AI"]);
}

#[test]
fn a_short_word_in_capitals_has_its_line() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[(
            "工具.md",
            "# 工具\n\n第一行\n我用 AI 写作 每天\n最后 写作\n",
        )],
    );

    for raw in ["AI 写作", "写作 AI", "ai 写作"] {
        let found = hits(&conn, raw);
        assert_eq!(found.len(), 1, "{raw}");
        assert_eq!(found[0].line, Some(4), "{raw}");
        assert_eq!(matched(&found[0]), vec!["AI", "写作"], "{raw}");
    }
}

#[test]
fn a_line_is_counted_as_the_editor_breaks_it() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            (
                "build.txt",
                "fetching 10%\r20%\r30%\r40%\nok\nerror: bison\n",
            ),
            ("windows.txt", "one\r\ntwo\r\nthree kestrel\r\n"),
            ("progress.txt", "first\rwren 2\rlast\n"),
            ("进度.txt", "第一\r第二 写作\r第三\r\n最后 ✅\n"),
        ],
    );

    for (raw, line, text) in [
        ("bison", 6, "error: bison"),
        ("kestrel", 3, "three kestrel"),
        ("wren", 2, "wren 2"),
        ("写作", 2, "第二 写作"),
        ("✅", 4, "最后 ✅"),
    ] {
        let found = hits(&conn, raw);
        assert_eq!(found.len(), 1, "{raw}");
        assert_eq!(found[0].line, Some(line), "{raw}");
        assert_eq!(shown(&found[0]), text, "{raw}");
    }
}

#[test]
fn symbols_are_found_as_they_were_typed() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("Trip.md", "visa\ntickets ✅\n"),
            ("Code.md", "learn C++ and C#\n"),
            ("Map.md", "a → b\n"),
            ("Tasks.md", "- [x] done\n- [ ] open\n"),
            ("Plain.md", "c and d, x + + y\n"),
            ("教程.md", "使用C++开发 ❤\u{fe0f}\n"),
            ("C++ notes.md", "nothing\n"),
        ],
    );

    assert_eq!(names(&conn, "✅"), vec!["Trip.md"]);
    assert_eq!(names(&conn, "→"), vec!["Map.md"]);
    assert_eq!(
        names(&conn, "C++"),
        vec!["C++ notes.md", "Code.md", "教程.md"]
    );
    assert_eq!(names(&conn, "c#"), vec!["Code.md"]);
    assert_eq!(names(&conn, "- [ ]"), vec!["Tasks.md"]);
    assert_eq!(names(&conn, "- [X]"), vec!["Tasks.md"]);
    assert_eq!(names(&conn, "❤"), vec!["教程.md"]);
    assert_eq!(names(&conn, "❤\u{fe0f}"), vec!["教程.md"]);
    assert!(names(&conn, "€").is_empty());

    let trip = &hits(&conn, "✅")[0];
    assert_eq!(trip.line, Some(2));
    assert_eq!(matched(trip), vec!["✅"]);
    let open = &hits(&conn, "- [ ]")[0];
    assert_eq!(open.line, Some(2));
    assert_eq!(matched(open), vec!["- [ ]"]);
    let named = hits(&conn, "C++")
        .into_iter()
        .find(|hit| hit.title == "C++ notes.md")
        .expect("the named note");
    assert_eq!(named.line, None);
    assert_eq!(shown(&named), "nothing");
}

/// A run of one or two characters finds the notes a scan of their folded text
/// finds.
#[test]
fn a_short_run_finds_what_a_scan_of_the_folded_text_finds() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("日记.md", "第一行\n我喜欢写作和读书\n"),
            ("写作.md", "别的内容\n"),
            ("openai.md", "OpenAI写作 助手\n"),
            ("house.md", "우리 집에서\n"),
            ("رسالة.md", "ذهبتُ فِي الصباح إلى أحمد\n"),
            ("ar.md", "كافية وملاحظة\n"),
            ("latin.md", "nothing here\n"),
        ],
    );

    for run in [
        "写作", "写", "집", "에서", "في", "اح", "读书", "行我", "作助",
    ] {
        let mut scanned: Vec<String> = conn
            .prepare(
                "SELECT f.path FROM files_folded y JOIN files f ON f.rowid = y.rowid
                  WHERE y.name LIKE ?1 OR y.content LIKE ?1",
            )
            .expect("prepare")
            .query_map([format!("%{run}%")], |row| row.get::<_, String>(0))
            .expect("scan")
            .map(|path| {
                let path = PathBuf::from(path.expect("path"));
                path.file_name()
                    .expect("name")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        scanned.sort();
        assert_eq!(names(&conn, run), scanned, "{run}");
    }
    assert_eq!(names(&conn, "AI 写作"), vec!["openai.md"]);
}

#[test]
fn a_database_at_052_opens_migrates_and_searches_as_before() {
    let (_dir, conn, notes) = fixture();
    let files = [
        ("diary.md", "我喜欢写作\n"),
        ("trip.md", "tickets ✅\n"),
        ("ar.md", "هذه مُلاحَظةٌ في البيت\n"),
        ("plan.md", "the plan\n"),
    ];
    indexed(&conn, &notes, &files);
    conn.execute_batch("DROP TABLE files_short; DELETE FROM schema_version WHERE version = 53;")
        .expect("back to 052");
    for (name, _) in files {
        std::fs::remove_file(notes.join(name)).expect("the file is not read again");
    }

    run_migrations(&conn).expect("migrations");

    for (raw, found) in [
        ("写作", "diary.md"),
        ("写", "diary.md"),
        ("في", "ar.md"),
        ("ملاحظة", "ar.md"),
        ("plan", "plan.md"),
        ("✅", "trip.md"),
    ] {
        assert_eq!(names(&conn, raw), vec![found], "{raw}");
    }
    run_migrations(&conn).expect("a second run changes nothing");
    assert_eq!(names(&conn, "写作"), vec!["diary.md"]);
}

#[test]
fn a_lost_short_index_is_recreated_and_refilled() {
    let (_dir, conn, notes) = fixture();
    indexed(&conn, &notes, &[("note.md", "我喜欢写作 ✅\n")]);
    conn.execute_batch("DROP TABLE files_short;").expect("drop");

    let outcome = repair_notes_index(&conn).expect("repair");

    assert_eq!(outcome, IndexRepairOutcome::Repaired);
    assert_eq!(
        repair_notes_index(&conn).expect("second repair"),
        IndexRepairOutcome::Intact
    );
    assert_eq!(names(&conn, "写作"), vec!["note.md"]);
    assert_eq!(names(&conn, "✅"), vec!["note.md"]);
}

/// The text of the notes is what the short index is filled from. Without it the
/// database still opens, and the next walk fills both.
#[test]
fn a_database_that_lost_its_text_still_migrates() {
    let (_dir, conn, notes) = fixture();
    indexed(&conn, &notes, &[("diary.md", "我喜欢写作 ✅\n")]);
    conn.execute_batch(
        "DROP TABLE files_short; DROP TABLE files_fts;
         DELETE FROM schema_version WHERE version = 53;",
    )
    .expect("back to 052, without the text");

    run_migrations(&conn).expect("migrations");
    notes_index::reconcile(&conn, &notes, &|| false, &|_| false).expect("reconcile");

    assert_eq!(names(&conn, "✅"), vec!["diary.md"]);
    assert_eq!(names(&conn, "写作"), vec!["diary.md"]);
}

/// Pasted text brings quotes, soft hyphens and joiners with it. None of them is
/// read as syntax, and a search for them is never an error.
#[test]
fn whatever_is_typed_is_searched_for() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[
            ("mail.md", "an e\u{ad}mail, \"quoted\" and a 1\u{200d}2\n"),
            ("zh.md", "我们使用React开发 C++ ✅\n"),
        ],
    );

    let odd = [
        "a", "1", "é", "写", "و", "✅", "+", "\"", "*", "-", "'", ":", "(", ")", "^", " ", "\u{0}",
        "\u{ad}", "\u{200b}", "\u{200d}", "\u{20d7}", "\u{fe0f}", "\u{301}",
    ];
    for first in odd {
        for second in odd {
            let raw = format!("{first}{second}b");
            if plan_search(&raw).is_some() {
                hits(&conn, &raw);
            }
        }
    }
    assert_eq!(names(&conn, "e\u{ad}mail"), vec!["mail.md"]);
}

#[test]
fn a_page_of_a_search_is_a_stretch_of_its_whole_list() {
    let (_dir, conn, notes) = fixture();
    let mut files: Vec<(String, String)> = Vec::new();
    for idx in 0..6 {
        files.push((format!("en-{idx}.md"), "React\n".repeat(idx + 1)));
        files.push((
            format!("zh-{idx}.md"),
            format!("第{idx}行\n使用React开发\n"),
        ));
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    indexed(&conn, &notes, &files);

    let index = NotesIndexStore::open(&notes.with_file_name("jotra.db")).expect("index");
    let query = plan_search("react").expect("query");
    let whole = index.search_page(&query, 0, 50).expect("whole list");
    assert_eq!((whole.hits.len(), whole.total), (12, 12));
    assert!(
        whole.hits[..6]
            .iter()
            .all(|hit| hit.title.starts_with("en-")),
        "the notes with the word on its own come first"
    );

    let mut paged = Vec::new();
    for offset in (0..15).step_by(5) {
        let page = index.search_page(&query, offset, 5).expect("page");
        assert_eq!(page.total, 12);
        paged.extend(page.hits);
    }
    assert_eq!(paged, whole.hits);
}

#[test]
fn a_forgotten_or_rewritten_note_leaves_the_short_index() {
    let (_dir, conn, notes) = fixture();
    indexed(
        &conn,
        &notes,
        &[("diary.md", "写作 ✅\n"), ("gone.md", "写作 →\n")],
    );
    assert_eq!(names(&conn, "写作"), vec!["diary.md", "gone.md"]);

    std::fs::remove_file(notes.join("gone.md")).expect("remove");
    std::fs::write(notes.join("diary.md"), "another text altogether\n").expect("rewrite");
    notes_index::reconcile(&conn, &notes, &|| false, &|_| false).expect("reconcile");

    for raw in ["写作", "✅", "→"] {
        assert!(names(&conn, raw).is_empty(), "{raw}");
    }
}
