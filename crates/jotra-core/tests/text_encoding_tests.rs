use std::io::Write;

use jotra_core::file_ops::{classify_path, is_binary_bytes, FileOpenMode};
use jotra_core::hash::{comparison_digest_hex, sha256_bytes};
use jotra_core::notes::line_ending::LineEnding;
use jotra_core::text_encoding::{
    code_points, declared, decode_detected, decode_detected_owned, decode_file, decode_file_in,
    detect, EncodingLossy, KnownEncoding, OwnedText, TextEncoding, DETECTION_SAMPLE_BYTES,
};

// A CSV as Excel on Windows writes it: Windows-1252, CRLF.
const WINDOWS_1252_CSV: &[u8] = b"name,city,note\r\nCaf\xe9 Nord,M\xfcnchen,cr\xe8me br\xfbl\xe9e\r\nNa\xefve,Z\xfcrich,\xa9 2024\r\n";

// "Grüße aus Köln, schöne Straße." in ISO-8859-1.
const LATIN_1: &[u8] =
    b"Gr\xfc\xdfe aus K\xf6ln, sch\xf6ne Stra\xdfe.\n\xc4rger \xfcber \xd6l und \xc9t\xe9.\n";

// "日本語のテキストです。これはテストです。\n" in Shift_JIS.
const SHIFT_JIS: &[u8] = b"\x93\xfa\x96\x7b\x8c\xea\x82\xcc\x83\x65\x83\x4c\x83\x58\x83\x67\x82\xc5\x82\xb7\x81\x42\x82\xb1\x82\xea\x82\xcd\x83\x65\x83\x58\x83\x67\x82\xc5\x82\xb7\x81\x42\n";
const SHIFT_JIS_TEXT: &str = "日本語のテキストです。これはテストです。\n";

// "中文文本，这是一个测试。我们的文件。\n" in GBK.
const GBK: &[u8] = b"\xd6\xd0\xce\xc4\xce\xc4\xb1\xbe\xa3\xac\xd5\xe2\xca\xc7\xd2\xbb\xb8\xf6\xb2\xe2\xca\xd4\xa1\xa3\xce\xd2\xc3\xc7\xb5\xc4\xce\xc4\xbc\xfe\xa1\xa3\n";
const GBK_TEXT: &str = "中文文本，这是一个测试。我们的文件。\n";

// What PowerShell 5.1's `dir > out.txt` writes: UTF-16LE with a byte order
// mark, CRLF.
const POWERSHELL_TEXT: &str =
    "\r\n    Directory: C:\\Users\\ibra\r\n\r\nMode   Name\r\n----   ----\r\nd----  Documents\r\n-a---  café.txt\r\n";

fn utf16(text: &str, little: bool, bom: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if bom {
        out.extend_from_slice(if little { b"\xff\xfe" } else { b"\xfe\xff" });
    }
    for unit in text.encode_utf16() {
        out.extend_from_slice(&if little {
            unit.to_le_bytes()
        } else {
            unit.to_be_bytes()
        });
    }
    out
}

// What a save does to text a file was read as: the editor's LF text gets the
// file's ending back and is encoded in the file's encoding.
fn round_trip(bytes: &[u8]) -> (TextEncoding, String, Vec<u8>) {
    let decoded = decode_detected(bytes);
    let ending = LineEnding::detect(&decoded.text);
    let editor_text = LineEnding::normalise(&decoded.text).into_owned();
    let saved = decoded
        .encoding
        .encode(&ending.apply(&editor_text))
        .expect("the text the file held encodes back")
        .into_owned();
    (decoded.encoding, editor_text, saved)
}

#[test]
fn a_windows_1252_csv_reads_as_windows_1252_and_saves_byte_for_byte() {
    let (encoding, text, saved) = round_trip(WINDOWS_1252_CSV);
    assert_eq!(encoding.name(), "windows-1252");
    assert!(text.contains("Café Nord,München,crème brûlée"));
    assert_eq!(saved, WINDOWS_1252_CSV);
}

#[test]
fn a_latin_1_file_reads_and_saves_byte_for_byte() {
    let (encoding, text, saved) = round_trip(LATIN_1);
    assert_eq!(encoding.name(), "windows-1252");
    assert!(text.starts_with("Grüße aus Köln"));
    assert_eq!(saved, LATIN_1);
}

#[test]
fn every_byte_windows_1252_reads_writes_back_as_itself() {
    // ISO-8859-1 is read as Windows-1252 (the WHATWG table), which decodes
    // all 256 bytes, so no Latin-1 file loses a byte to the substitution.
    let bytes: Vec<u8> = (0u8..=255).collect();
    let encoding = TextEncoding::from_label("iso-8859-1").expect("a known label");
    assert_eq!(encoding, TextEncoding::windows_1252());
    let text = encoding.decode(&bytes).expect("every byte has a character");
    assert_eq!(encoding.encode(&text).expect("and back"), bytes.as_slice());
}

#[test]
fn a_shift_jis_file_reads_and_saves_byte_for_byte() {
    let (encoding, text, saved) = round_trip(SHIFT_JIS);
    assert_eq!(encoding.name(), "Shift_JIS");
    assert_eq!(text, SHIFT_JIS_TEXT);
    assert_eq!(saved, SHIFT_JIS);
}

#[test]
fn a_gbk_file_reads_and_saves_byte_for_byte() {
    let (encoding, text, saved) = round_trip(GBK);
    assert_eq!(encoding.name(), "GBK");
    assert_eq!(text, GBK_TEXT);
    assert_eq!(saved, GBK);
}

#[test]
fn utf16_with_a_byte_order_mark_reads_and_saves_byte_for_byte() {
    for little in [true, false] {
        let bytes = utf16(POWERSHELL_TEXT, little, true);
        let (encoding, text, saved) = round_trip(&bytes);
        assert_eq!(
            encoding.name(),
            if little { "UTF-16LE" } else { "UTF-16BE" }
        );
        assert!(encoding.has_bom());
        assert_eq!(text, LineEnding::normalise(POWERSHELL_TEXT));
        assert_eq!(saved, bytes, "little endian: {little}");
    }
}

#[test]
fn utf16_without_a_byte_order_mark_reads_and_saves_byte_for_byte() {
    for little in [true, false] {
        let bytes = utf16(POWERSHELL_TEXT, little, false);
        let (encoding, text, saved) = round_trip(&bytes);
        assert_eq!(
            encoding.name(),
            if little { "UTF-16LE" } else { "UTF-16BE" }
        );
        assert!(!encoding.has_bom());
        assert_eq!(text, LineEnding::normalise(POWERSHELL_TEXT));
        assert_eq!(saved, bytes, "little endian: {little}");
    }
}

#[test]
fn utf16_keeps_its_crlf_endings() {
    let bytes = utf16("one\r\ntwo\r\nthree\r\n", true, true);
    let decoded = decode_detected(&bytes);
    assert_eq!(LineEnding::detect(&decoded.text), LineEnding::CrLf);
}

#[test]
fn utf8_with_a_byte_order_mark_keeps_it() {
    let bytes = b"\xef\xbb\xbfcaf\xc3\xa9\n";
    let (encoding, text, saved) = round_trip(bytes);
    assert_eq!(encoding.label(), "UTF-8 BOM");
    assert_eq!(text, "café\n");
    assert_eq!(saved, bytes);
}

#[test]
fn utf8_without_a_mark_is_utf8_and_borrowed() {
    let bytes = "naïve résumé\n".as_bytes();
    assert_eq!(detect(bytes), TextEncoding::utf8());
    let text = TextEncoding::utf8().decode(bytes).expect("utf-8");
    assert!(matches!(text, std::borrow::Cow::Borrowed(_)));
}

#[test]
fn a_character_the_encoding_cannot_hold_refuses_the_encode_and_names_it() {
    let error = TextEncoding::windows_1252()
        .encode("café 😀, 中 and 😀 again, € is fine")
        .expect_err("emoji and CJK have no Windows-1252 bytes");
    assert_eq!(
        error,
        EncodingLossy {
            encoding: TextEncoding::windows_1252(),
            characters: vec!['😀', '中'],
        }
    );
    assert_eq!(code_points(&error.characters), "U+1F600 U+4E2D");
    assert_eq!(
        error.to_string(),
        "windows-1252 has no bytes for U+1F600 U+4E2D"
    );
}

#[test]
fn utf8_and_utf16_hold_every_character() {
    let text = "😀 中 é";
    for label in ["UTF-8", "UTF-8 BOM", "UTF-16LE BOM", "UTF-16BE"] {
        let encoding = TextEncoding::from_label(label).expect("a known label");
        let bytes = encoding.encode(text).expect("unicode holds everything");
        assert_eq!(encoding.decode(&bytes).expect("and reads back"), text);
    }
}

#[test]
fn a_decode_that_would_replace_bytes_is_refused() {
    let error = TextEncoding::utf8()
        .decode(b"caf\xe9")
        .expect_err("0xE9 alone is not UTF-8");
    assert_eq!(error.encoding, TextEncoding::utf8());
    let shift_jis = TextEncoding::from_label("Shift_JIS").expect("known");
    assert!(
        shift_jis.decode(b"\x81").is_err(),
        "a lead byte with no trail"
    );
}

#[test]
fn the_same_bytes_reopened_in_another_encoding_read_differently() {
    let as_guessed = decode_detected(SHIFT_JIS);
    let as_1252 = TextEncoding::windows_1252()
        .decode(SHIFT_JIS)
        .expect("windows-1252 reads every byte");
    assert_ne!(as_guessed.text, as_1252);
    assert_eq!(
        TextEncoding::windows_1252()
            .encode(&as_1252)
            .expect("and back"),
        SHIFT_JIS
    );
}

#[test]
fn labels_read_back_and_unknown_ones_do_not() {
    for label in [
        "UTF-8",
        "UTF-8 BOM",
        "UTF-16LE",
        "UTF-16LE BOM",
        "UTF-16BE BOM",
        "windows-1252",
        "Shift_JIS",
        "GBK",
        "EUC-KR",
    ] {
        let encoding = TextEncoding::from_label(label).expect(label);
        assert_eq!(encoding.label(), label);
        let json = serde_json::to_string(&encoding).expect("serialises");
        assert_eq!(json, format!("\"{label}\""));
        let back: TextEncoding = serde_json::from_str(&json).expect("deserialises");
        assert_eq!(back, encoding);
    }
    assert_eq!(
        TextEncoding::from_label("latin1"),
        Some(TextEncoding::windows_1252())
    );
    assert_eq!(TextEncoding::from_label("windows-1252 BOM"), None);
    assert_eq!(TextEncoding::from_label("replacement"), None);
    assert_eq!(TextEncoding::from_label("klingon"), None);
    assert!(serde_json::from_str::<TextEncoding>("\"klingon\"").is_err());
}

#[test]
fn the_mark_follows_the_bytes() {
    let utf8 = TextEncoding::utf8();
    assert!(utf8.with_bom_of(b"\xef\xbb\xbfx").has_bom());
    assert!(!utf8.with_bom_of(b"x").has_bom());
    assert!(!TextEncoding::windows_1252()
        .with_bom_of(b"\xef\xbb\xbfx")
        .has_bom());
}

#[test]
fn the_comparison_digest_is_over_the_text_the_editor_holds() {
    let bytes = b"caf\xe9\r\nna\xefve\r\n";
    assert_eq!(
        TextEncoding::windows_1252().comparison_digest_hex(bytes),
        comparison_digest_hex("café\nnaïve\n".as_bytes())
    );
    let utf16 = utf16("café\r\n", true, true);
    let encoding = TextEncoding::from_label("UTF-16LE BOM").expect("known");
    assert_eq!(
        encoding.comparison_digest_hex(&utf16),
        comparison_digest_hex("café\n".as_bytes())
    );
    // A UTF-8 file is hashed as it always was.
    assert_eq!(
        TextEncoding::utf8().comparison_digest_hex(b"x\r\n"),
        comparison_digest_hex(b"x\r\n")
    );
}

#[test]
fn the_comparison_digest_of_hashed_bytes_is_the_comparison_digest() {
    let utf8_bom = TextEncoding::utf8().with_bom_of(b"\xef\xbb\xbfx");
    let utf16_bom = TextEncoding::from_label("UTF-16LE BOM").expect("known");
    let cases: Vec<(TextEncoding, Vec<u8>)> = vec![
        (TextEncoding::utf8(), b"plain\nlines\n".to_vec()),
        (TextEncoding::utf8(), "café · 😀\n".as_bytes().to_vec()),
        (TextEncoding::utf8(), b"crlf\r\nlines\r\n".to_vec()),
        (TextEncoding::utf8(), b"lone\rbreak".to_vec()),
        (TextEncoding::utf8(), b"\xef\xbb\xbfmarked\n".to_vec()),
        (utf8_bom, b"\xef\xbb\xbfmarked\n".to_vec()),
        (TextEncoding::windows_1252(), b"caf\xe9\n".to_vec()),
        (TextEncoding::windows_1252(), b"plain ascii\n".to_vec()),
        (utf16_bom, utf16("café\r\n", true, true)),
        (TextEncoding::utf8(), Vec::new()),
    ];
    for (encoding, bytes) in cases {
        assert_eq!(
            encoding.comparison_digest_hex_of_hashed(&bytes, sha256_bytes(&bytes)),
            encoding.comparison_digest_hex(&bytes),
            "{encoding:?} {bytes:?}"
        );
    }
}

#[test]
fn utf16_is_text_to_the_binary_sniff_and_binary_data_is_not() {
    assert!(!is_binary_bytes(&utf16(POWERSHELL_TEXT, true, true)));
    assert!(!is_binary_bytes(&utf16(POWERSHELL_TEXT, true, false)));
    assert!(!is_binary_bytes(&utf16(POWERSHELL_TEXT, false, false)));

    let png: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x01\x00\x00\x00\x01\x00\x08\x06\x00\x00\x00\x5c\x72\xa8\x66\x00\x00\x00\x04sBIT\x08\x08\x08\x08";
    assert!(is_binary_bytes(png));
    assert_eq!(declared(png), None);
    // Little-endian integers: zeros on the odd side, but control characters
    // once read as UTF-16.
    let integers: Vec<u8> = (1u16..200).flat_map(u16::to_le_bytes).collect();
    assert!(is_binary_bytes(&integers));
    assert!(is_binary_bytes(&[0u8; 64]));
}

#[test]
fn a_utf16_file_classifies_as_text() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("out.txt");
    let mut file = std::fs::File::create(&path).expect("create");
    file.write_all(&utf16(POWERSHELL_TEXT, true, true))
        .expect("write");
    drop(file);
    assert_eq!(
        classify_path(&path).expect("classifies").mode,
        FileOpenMode::Normal
    );
}

#[test]
fn a_detected_file_is_never_read_with_a_replacement_character() {
    // Bytes with no NUL that are not UTF-8: whatever the guess, the text
    // read decodes back without loss, since a guess that cannot decode every
    // byte gives way to Windows-1252.
    let mut state = 0x2545_f491_u32;
    for _ in 0..200 {
        let bytes: Vec<u8> = (0..300)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state % 255) as u8 + 1
            })
            .collect();
        let decoded = decode_detected(&bytes);
        if decoded.replaced {
            assert_eq!(decoded.encoding, TextEncoding::utf8());
            assert!(decoded.encoding.decode(&bytes).is_err());
            continue;
        }
        let strict = decoded
            .encoding
            .decode(&bytes)
            .expect("the encoding read decodes every byte");
        assert_eq!(strict, decoded.text);
    }
}

#[test]
fn a_mark_followed_by_nul_characters_is_binary() {
    let mut utf8_marked = b"\xef\xbb\xbf".to_vec();
    utf8_marked.extend_from_slice(b"\x00\x01\x02\x03\x00\x00header");
    assert!(is_binary_bytes(&utf8_marked));

    let mut utf16_marked = b"\xff\xfe".to_vec();
    utf16_marked.extend((0u16..64).flat_map(|unit| (unit % 3).to_le_bytes()));
    assert!(is_binary_bytes(&utf16_marked));

    let mut lone_surrogates = b"\xfe\xff".to_vec();
    lone_surrogates.extend([0xDCu8, 0x00, 0x00, 0x41, 0xDC, 0x01, 0x00, 0x42]);
    assert!(is_binary_bytes(&lone_surrogates));

    assert!(!is_binary_bytes(b"\xef\xbb\xbfplain text\n"));
    assert!(!is_binary_bytes(&utf16(POWERSHELL_TEXT, false, true)));
    assert!(!is_binary_bytes(b"\xff\xfe"));
    let cut = utf16("text \u{1F600}", true, true);
    assert!(!is_binary_bytes(&cut[..cut.len() - 2]));
}

#[test]
fn utf8_with_one_bad_byte_stays_utf8() {
    let mut bytes = "Grüße aus Köln, schöne Straße.\n".as_bytes().to_vec();
    bytes.extend_from_slice(b"one bad byte: \xff\n");
    bytes.extend_from_slice("und noch ein Ölfass.\n".as_bytes());

    assert_eq!(detect(&bytes), TextEncoding::utf8());
    let decoded = decode_detected(&bytes);
    assert_eq!(decoded.encoding, TextEncoding::utf8());
    assert!(decoded.replaced);
    assert!(decoded.text.contains("Köln"));
    assert!(decoded.text.contains('\u{FFFD}'));
    assert!(TextEncoding::utf8().decode(&bytes).is_err());

    let (encoding, text) = decode_detected_owned(bytes);
    assert_eq!(encoding, TextEncoding::utf8());
    assert!(text.contains("Ölfass"));

    // A legacy file has a broken sequence for every accented letter and no
    // whole one, so it is still guessed.
    assert_eq!(detect(LATIN_1), TextEncoding::windows_1252());
    assert!(!decode_detected(WINDOWS_1252_CSV).replaced);
}

/// Plain ASCII for longer than the sample a guess is made from.
fn ascii_past_the_sample() -> Vec<u8> {
    let line = b"a plain log line\n";
    let mut file = line.repeat(DETECTION_SAMPLE_BYTES / line.len() + 1);
    file.truncate(DETECTION_SAMPLE_BYTES);
    file.extend_from_slice(b"ten bytes\n");
    file
}

#[test]
fn a_damaged_utf8_file_is_told_by_its_first_characters_however_far_in_they_are() {
    let mut bytes = ascii_past_the_sample();
    bytes.extend_from_slice("Grüße aus Köln".as_bytes());
    bytes.push(0xff);

    assert_eq!(detect(&bytes), TextEncoding::utf8());
    assert!(decode_detected(&bytes).replaced);
    assert_eq!(
        TextEncoding::windows_1252().following(&bytes),
        TextEncoding::windows_1252(),
        "a file on record in another encoding stays in it"
    );
}

#[test]
fn a_legacy_file_is_guessed_from_its_first_characters_however_far_in_they_are() {
    for (label, text, bytes) in [
        ("Shift_JIS", SHIFT_JIS_TEXT, SHIFT_JIS),
        ("GBK", GBK_TEXT, GBK),
    ] {
        let mut file = ascii_past_the_sample();
        file.extend_from_slice(bytes);

        let decoded = decode_detected(&file);

        assert_eq!(decoded.encoding.name(), label);
        assert!(decoded.text.ends_with(text), "{label}");
    }
}

#[test]
fn an_owned_decode_hands_utf8_over_and_keeps_other_bytes() {
    let plain = "caf\u{e9}\n".as_bytes().to_vec();
    assert_eq!(
        TextEncoding::utf8().decode_owned(plain.clone()),
        Ok(OwnedText::Bytes("caf\u{e9}\n".to_string()))
    );

    let marked = b"\xef\xbb\xbfmarked\n".to_vec();
    assert_eq!(
        TextEncoding::utf8().decode_owned(marked.clone()),
        Ok(OwnedText::Decoded {
            text: "marked\n".to_string(),
            bytes: marked,
        })
    );

    assert_eq!(
        TextEncoding::windows_1252().decode_owned(WINDOWS_1252_CSV.to_vec()),
        Ok(OwnedText::Decoded {
            text: TextEncoding::windows_1252()
                .decode(WINDOWS_1252_CSV)
                .expect("decodes")
                .into_owned(),
            bytes: WINDOWS_1252_CSV.to_vec(),
        })
    );

    assert!(TextEncoding::utf8()
        .decode_owned(b"bad \xff byte".to_vec())
        .is_err());
}

#[test]
fn the_owned_read_gives_the_same_text_as_the_borrowed_one() {
    let samples: Vec<Vec<u8>> = vec![
        b"plain ascii\n".to_vec(),
        "caf\u{e9} in utf-8\n".as_bytes().to_vec(),
        b"\xef\xbb\xbfwith a mark\n".to_vec(),
        WINDOWS_1252_CSV.to_vec(),
        SHIFT_JIS.to_vec(),
        utf16(POWERSHELL_TEXT, true, true),
        b"one bad byte \xff in caf\xc3\xa9 and th\xc3\xa9\n".to_vec(),
        Vec::new(),
    ];
    for bytes in samples {
        let borrowed = decode_detected(&bytes);
        let (encoding, text) = decode_detected_owned(bytes.clone());
        assert_eq!(encoding, borrowed.encoding);
        assert_eq!(text, borrowed.text);
    }
}

#[test]
fn a_file_read_without_a_row_is_text_or_binary() {
    let decoded = decode_file(WINDOWS_1252_CSV).expect("text");
    assert_eq!(decoded.encoding, TextEncoding::windows_1252());
    assert!(decode_file(&utf16(POWERSHELL_TEXT, false, true)).is_some());
    assert!(decode_file(b"\x00\x01\x02\x03binary").is_none());
}

#[test]
fn a_file_a_tab_has_open_is_read_in_the_encoding_the_tab_reads_it_in() {
    let bytes = named("windows-1251")
        .encode("Привет! Встретимся завтра утром у метро.\n")
        .expect("Windows-1251 text")
        .into_owned();
    let guessed = decode_file(&bytes).expect("text");
    assert_eq!(guessed.encoding, named("windows-1251"));
    let chosen = named("KOI8-R");

    let read = decode_file_in(&bytes, Some(chosen)).expect("text");

    assert_eq!(read.encoding, chosen);
    assert_eq!(read.text, chosen.decode(&bytes).expect("KOI8-R text"));
    assert!(!read.replaced);
    assert_eq!(decode_file_in(&bytes, None), Some(guessed));
}

#[test]
fn utf16_the_binary_sniff_cannot_tell_is_read_in_the_tabs_encoding() {
    let text = "سلام عليكم\nمرحبا بكم\n";
    let bytes = utf16(text, true, false);
    assert_eq!(decode_file(&bytes), None);

    let read = decode_file_in(&bytes, Some(named("UTF-16LE"))).expect("text");

    assert_eq!(read.text, text);
}

#[test]
fn a_file_that_is_no_text_in_its_tabs_encoding_is_read_as_an_open_would() {
    let legacy = decode_file_in(WINDOWS_1252_CSV, Some(TextEncoding::utf8())).expect("text");
    assert_eq!(legacy.encoding, TextEncoding::windows_1252());

    let damaged = b"one bad byte \xff in caf\xc3\xa9 and th\xc3\xa9\n";
    let read = decode_file_in(damaged, Some(TextEncoding::utf8())).expect("text");
    assert!(read.replaced);

    let picture = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR";
    for label in RECORDED {
        assert_eq!(decode_file_in(picture, Some(named(label))), None, "{label}");
    }
}

#[test]
fn every_encoding_the_editor_offers_is_one_rust_reads_under_the_same_name() {
    // The list behind Reopen with Encoding (`src/lib/text-encoding.ts`) sends
    // these names back to `reopen_with_encoding`, and marks the row whose name
    // is the row's encoding.
    let source = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../src/lib/text-encoding.ts"
    ))
    .expect("the editor's list");
    let names: Vec<&str> = source
        .match_indices("choice(\"")
        .map(|(at, opening)| {
            let rest = &source[at + opening.len()..];
            &rest[..rest.find('"').expect("a closing quote")]
        })
        .collect();
    assert!(names.len() >= 30, "the list was not found: {names:?}");
    for name in names {
        let encoding = TextEncoding::from_label(name).unwrap_or_else(|| panic!("{name}"));
        assert_eq!(encoding.name(), name);
    }
}

fn named(label: &str) -> TextEncoding {
    TextEncoding::from_label(label).unwrap_or_else(|| panic!("{label}"))
}

// Every encoding family a row can hold.
const RECORDED: [&str; 12] = [
    "UTF-8",
    "UTF-8 BOM",
    "UTF-16LE",
    "UTF-16LE BOM",
    "UTF-16BE",
    "UTF-16BE BOM",
    "windows-1252",
    "windows-1250",
    "Shift_JIS",
    "GBK",
    "EUC-KR",
    "ISO-2022-JP",
];

#[test]
fn a_file_converted_to_utf8_is_read_in_utf8() {
    let converted = "naïve café, ¥ and 中文\n".as_bytes();
    for label in RECORDED {
        assert_eq!(
            named(label).following(converted),
            TextEncoding::utf8(),
            "{label}"
        );
    }
}

#[test]
fn a_utf16_file_converted_to_plain_ascii_is_read_in_utf8() {
    // UTF-16 has a zero byte in every space and line break, so bytes without
    // one are not it, however well they decode as pairs.
    let converted = b"plain ascii\n";
    assert_eq!(converted.len() % 2, 0);
    for label in ["UTF-16LE", "UTF-16LE BOM", "UTF-16BE", "UTF-16BE BOM"] {
        assert!(named(label).decode(converted).is_ok(), "{label}");
        assert_eq!(
            named(label).following(converted),
            TextEncoding::utf8(),
            "{label}"
        );
    }
}

#[test]
fn a_legacy_file_keeps_its_encoding_while_nothing_says_otherwise() {
    for (label, bytes) in [
        ("windows-1252", WINDOWS_1252_CSV),
        ("windows-1252", LATIN_1),
        ("windows-1252", b"no accent is left\n"),
        ("Shift_JIS", SHIFT_JIS),
        ("Shift_JIS", b"ascii for now\n"),
        ("GBK", GBK),
        // ISO-2022-JP writes every character in ASCII bytes.
        ("ISO-2022-JP", b"\x1b$BF|K\\8l\x1b(B\n"),
    ] {
        assert_eq!(named(label).following(bytes), named(label), "{label}");
    }
}

#[test]
fn a_utf16_file_that_lost_its_mark_is_still_utf16() {
    let text = "سلام عليكم\nمرحبا بكم\n";
    for little in [true, false] {
        let bytes = utf16(text, little, false);
        assert_eq!(declared(&bytes), None, "too few zeros to tell by");
        let name = if little { "UTF-16LE" } else { "UTF-16BE" };
        let followed = named(&format!("{name} BOM")).following(&bytes);
        assert_eq!(followed, named(name));
        assert_eq!(followed.decode(&bytes).expect("reads"), text);
    }
}

#[test]
fn a_file_that_says_what_it_is_in_is_read_in_that() {
    let marked_utf8: &[u8] = b"\xef\xbb\xbfcaf\xc3\xa9\n";
    for (label, bytes, found) in [
        ("UTF-8", utf16(POWERSHELL_TEXT, true, true), "UTF-16LE BOM"),
        ("UTF-8", utf16(POWERSHELL_TEXT, false, true), "UTF-16BE BOM"),
        ("UTF-8", utf16(POWERSHELL_TEXT, true, false), "UTF-16LE"),
        (
            "windows-1252",
            utf16(POWERSHELL_TEXT, true, true),
            "UTF-16LE BOM",
        ),
        (
            "windows-1252",
            utf16(POWERSHELL_TEXT, false, false),
            "UTF-16BE",
        ),
        (
            "UTF-16LE BOM",
            utf16(POWERSHELL_TEXT, false, true),
            "UTF-16BE BOM",
        ),
        ("windows-1252", marked_utf8.to_vec(), "UTF-8 BOM"),
        ("UTF-16BE", marked_utf8.to_vec(), "UTF-8 BOM"),
        ("UTF-8", marked_utf8.to_vec(), "UTF-8 BOM"),
        ("UTF-8 BOM", "café\n".as_bytes().to_vec(), "UTF-8"),
        (
            "UTF-16LE BOM",
            utf16(POWERSHELL_TEXT, true, false),
            "UTF-16LE",
        ),
    ] {
        assert_eq!(
            named(label).following(&bytes),
            named(found),
            "from {label} to {found}"
        );
    }
}

#[test]
fn a_mark_in_front_of_bytes_that_are_not_text_says_nothing() {
    let mut marked = b"\xff\xfe".to_vec();
    marked.extend((0u16..64).flat_map(|unit| (unit % 3).to_le_bytes()));
    assert!(is_binary_bytes(&marked));
    for label in ["UTF-8", "windows-1252"] {
        assert_eq!(named(label).following(&marked), named(label), "{label}");
    }
}

#[test]
fn an_emptied_file_keeps_its_encoding_and_its_mark() {
    for label in RECORDED {
        assert_eq!(named(label).following(b""), named(label), "{label}");
    }
}

#[test]
fn a_utf8_or_utf16_file_saved_in_a_legacy_encoding_is_left_to_its_read_to_refuse() {
    for label in ["UTF-8", "UTF-8 BOM", "UTF-16LE BOM", "UTF-16BE"] {
        let followed = named(label).following(WINDOWS_1252_CSV);
        assert_eq!(followed, TextEncoding::utf8(), "{label}");
        assert!(
            followed.decode(WINDOWS_1252_CSV).is_err(),
            "no encoding is guessed for a file that is open"
        );
    }
}

#[test]
fn a_legacy_file_keeps_its_encoding_unless_every_byte_is_utf8() {
    // An open takes each of these for UTF-8 with damage in it: more of its
    // sequences past ASCII are UTF-8 than are not.
    let damaged: &[u8] = b"one bad byte \xff in caf\xc3\xa9 and th\xc3\xa9\n";
    // "默认模式=2\n" in GBK.
    let settings: &[u8] = b"\xc4\xac\xc8\xcf\xc4\xa3\xca\xbd=2\n";
    // "café\n" in Windows-1252 with a line of UTF-8 behind it, and with two.
    let appended: &[u8] = b"caf\xe9\nth\xc3\xa9, na\xc3\xafve\n";
    let appended_again: &[u8] = b"caf\xe9\nth\xc3\xa9, na\xc3\xafve\ncr\xc3\xa8me\n";
    for (label, bytes, text) in [
        (
            "windows-1252",
            damaged,
            Some("one bad byte ÿ in cafÃ© and thÃ©\n"),
        ),
        ("Shift_JIS", damaged, None),
        ("GBK", settings, Some("默认模式=2\n")),
        ("windows-1252", appended, Some("café\nthÃ©, naÃ¯ve\n")),
        (
            "windows-1252",
            appended_again,
            Some("café\nthÃ©, naÃ¯ve\ncrÃ¨me\n"),
        ),
    ] {
        assert_eq!(detect(bytes), TextEncoding::utf8(), "{label} {bytes:?}");
        let followed = named(label).following(bytes);
        assert_eq!(followed, named(label), "{label} {bytes:?}");
        assert_eq!(followed.decode(bytes).ok().as_deref(), text, "{label}");
    }
}

#[test]
fn bytes_known_to_be_in_an_encoding_stay_in_it_however_they_read() {
    let gbk = named("GBK");
    let bytes = b"\xc4\xa3\xca\xbd\n";
    assert_eq!(gbk.decode(bytes).expect("reads as GBK"), "模式\n");
    assert_eq!(
        gbk.following(bytes),
        TextEncoding::utf8(),
        "the same bytes are whole UTF-8"
    );

    assert_eq!(gbk.following_known(bytes, None), TextEncoding::utf8());
    for known in [
        known_in("GBK", bytes),
        KnownEncoding::of_digest(sha256_bytes(bytes), gbk),
    ] {
        assert_eq!(gbk.following_known(bytes, Some(known)), gbk);
        let converted = "模式识别\n".as_bytes();
        assert_eq!(
            gbk.following_known(converted, Some(known)),
            TextEncoding::utf8(),
            "what is known is not about the file converted"
        );
    }
}

/// What is known of `bytes` once they have been read in `label`'s encoding.
fn known_in(label: &str, bytes: &[u8]) -> KnownEncoding {
    KnownEncoding::of(bytes, sha256_bytes(bytes), named(label))
}

#[test]
fn an_edit_beside_the_characters_leaves_what_is_known_of_their_encoding() {
    // "[目录]\nwidth=1\n" in GBK, which is whole UTF-8 by chance.
    let read: &[u8] = b"[\xc4\xbf\xc2\xbc]\nwidth=1\n";
    let edited: &[u8] = b"; edited\n[\xc4\xbf\xc2\xbc]\nwidth=20\n";
    // The characters in UTF-8, and another character of GBK beside them that
    // is whole UTF-8 by chance as well.
    let converted = "[目录]\nwidth=1\n".as_bytes();
    let added: &[u8] = b"[\xc4\xbf\xc2\xbc]\n\xc4\xa3=1\n";
    let (gbk, known) = (named("GBK"), Some(known_in("GBK", read)));

    assert_eq!(gbk.following(edited), TextEncoding::utf8());
    assert_eq!(gbk.following_known(edited, known), gbk);
    for bytes in [converted, added] {
        assert_eq!(gbk.following_known(bytes, known), TextEncoding::utf8());
    }

    let by_digest = KnownEncoding::of_digest(sha256_bytes(read), gbk);
    assert_eq!(gbk.following_known(read, Some(by_digest)), gbk);
    assert_eq!(
        gbk.following_known(edited, Some(by_digest)),
        TextEncoding::utf8(),
        "a digest of the whole file says nothing of a part of it"
    );
}

#[test]
fn an_encoding_chosen_over_a_mark_stands_for_an_edit_behind_it() {
    let read: &[u8] = b"\xef\xbb\xbfcaf\xc3\xa9\n";
    let edited: &[u8] = b"\xef\xbb\xbfcaf\xc3\xa9 noir\n";
    let latin = named("windows-1252");
    assert_eq!(latin.following(edited), named("UTF-8 BOM"));

    let known = known_in("windows-1252", read);

    assert_eq!(latin.following_known(edited, Some(known)), latin);
}

#[test]
fn ascii_text_says_nothing_of_the_encoding_it_is_converted_to() {
    // Nothing is past ASCII before the conversion, and in UTF-16 without its
    // mark nothing is after it.
    let text = "width=1, height=2\r\n";
    let known = known_in("windows-1252", text.as_bytes());
    for (bytes, found) in [
        (utf16(text, true, false), "UTF-16LE"),
        (utf16(text, false, false), "UTF-16BE"),
        (utf16(text, true, true), "UTF-16LE BOM"),
        ("width=1, hauteur=2 µm\r\n".as_bytes().to_vec(), "UTF-8"),
    ] {
        assert_eq!(
            named("windows-1252").following_known(&bytes, Some(known)),
            named(found),
            "{found}"
        );
    }
}

#[test]
fn what_is_known_of_a_unicode_file_is_about_its_very_bytes() {
    for (label, read, now, found) in [
        // Neither file has a byte past ASCII.
        (
            "UTF-16LE",
            utf16("one\n", true, false),
            b"one\n".to_vec(),
            "UTF-8",
        ),
        (
            "UTF-8",
            b"one\n".to_vec(),
            utf16("one\n", true, false),
            "UTF-16LE",
        ),
    ] {
        let known = known_in(label, &read);
        assert_eq!(
            named(label).following_known(&read, Some(known)),
            named(label),
            "{label}"
        );
        assert_eq!(
            named(label).following_known(&now, Some(known)),
            named(found),
            "from {label} to {found}"
        );
    }
}

#[test]
fn a_reload_agrees_with_the_open_and_with_itself() {
    let samples: Vec<Vec<u8>> = vec![
        Vec::new(),
        b"plain ascii\n".to_vec(),
        "café in utf-8\n".as_bytes().to_vec(),
        b"\xef\xbb\xbfwith a mark\n".to_vec(),
        b"one bad byte \xff in caf\xc3\xa9 and th\xc3\xa9\n".to_vec(),
        WINDOWS_1252_CSV.to_vec(),
        LATIN_1.to_vec(),
        SHIFT_JIS.to_vec(),
        GBK.to_vec(),
        utf16(POWERSHELL_TEXT, true, true),
        utf16(POWERSHELL_TEXT, false, false),
        utf16("سلام عليكم\n", true, false),
    ];
    for bytes in &samples {
        let opened = decode_detected(bytes).encoding;
        assert_eq!(opened.following(bytes), opened, "{bytes:?}");
        for label in RECORDED {
            let once = named(label).following(bytes);
            assert_eq!(once.following(bytes), once, "{label} {bytes:?}");
        }
    }
}
