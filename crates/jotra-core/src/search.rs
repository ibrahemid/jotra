//! Full-text search query policy.
//!
//! User input from the sidebar search box is raw text. It must never reach
//! the FTS5 `MATCH` parser verbatim: a stray `"`, `*`, `-`, `NEAR`, or column
//! filter (`title:`) either errors the query or silently changes its meaning.
//! [`plan_search`] turns it into what the notes index is asked, in quoted
//! strings the parser reads no syntax in.
//!
//! The notes index keeps a note's name and text in three tables, because one
//! tokenizer does not find a word in every script:
//!
//! - `files_fts` holds the words. A word is found by its start, so typing
//!   `tok` finds `token` and `tokenize` (search-as-you-type), backed by the
//!   prefix index from migration 030.
//! - `files_folded` holds the [`fold_for_search`]ed text of a note with Han,
//!   kana, Hangul or Arabic in it. A run of three characters or more is found
//!   anywhere in it, because those scripts do not put a space around every
//!   word.
//! - `files_short` holds what the other two cannot find ([`short_pieces`]): a
//!   shorter run in such a note, a symbol, and the letters a word starts with.
//!
//! Beyond query construction, this module also turns a matched note into a
//! display [`SearchHit`]: the line number of the matching content line and a
//! highlighted snippet built from [`SnippetSegment`]s. The line is the one that
//! shows most of the words typed ([`best_line`]). For a search of one word in
//! the word table the index hands over the fragment its own `snippet()` chose,
//! with the matches marked by the index's tokenizer ([`MarkedFragment`]), so a
//! diacritic-only difference (e.g. `cafe` matching `café`) is highlighted as
//! well as found. Snippets are returned as pre-split segments rather than
//! embedded markup so the renderer never has to parse HTML.

use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;

use serde::{Deserialize, Serialize};
use unicode_normalization::char::{canonical_combining_class, decompose_canonical};
use unicode_normalization::{is_nfc_quick, IsNormalized, UnicodeNormalization};

use crate::prompt::estimate::{dense_script, DenseScript};

/// A run of snippet text, flagged whether it is part of a search match. The
/// frontend renders `matched` runs highlighted and the rest plain, with no
/// index arithmetic and no markup parsing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnippetSegment {
    /// The run of text.
    pub text: String,
    /// Whether this run is part of a search match (rendered highlighted).
    pub matched: bool,
}

/// A single search result ready for display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    /// Id of the matched buffer.
    pub buffer_id: String,
    /// Buffer title (shown as the result's file label).
    pub title: String,
    /// 1-based line number of the matching content line, or `None` when the
    /// match was on the title or no content line matched.
    pub line: Option<u32>,
    /// Highlighted preview of the matching (or first) line.
    pub snippet: Vec<SnippetSegment>,
    /// Canonical path of the note the hit came from, when the index that
    /// produced it is keyed by path (ADR-028 section 7). A result whose note is
    /// not already open is opened by this path; `None` for a hit that carries
    /// only a buffer id.
    #[serde(default)]
    pub path: Option<String>,
}

impl SearchHit {
    /// Whether the line shown has more of the search on it than single letters,
    /// which are on most lines.
    pub fn shows_a_word(&self) -> bool {
        let mut marked = self.snippet.iter().filter(|run| run.matched);
        self.line.is_some() && marked.any(|run| run.text.chars().nth(1).is_some())
    }
}

/// Longest snippet rendered, in characters; longer lines are windowed.
const SNIPPET_MAX_CHARS: usize = 120;
/// When windowing a long line, how many characters to keep before the match.
const SNIPPET_LEAD_CHARS: usize = 24;
/// How much of a long line a snippet shows from its first match on.
const SNIPPET_STRETCH_CHARS: usize = SNIPPET_MAX_CHARS - SNIPPET_LEAD_CHARS;

/// The folded, lowercased words of a query, which a hit's line is found by and
/// its snippet highlights ([`SearchQuery::terms`]).
pub fn search_terms(raw: &str) -> Vec<String> {
    plan_search(raw).map_or_else(Vec::new, |query| query.terms)
}

/// Returns merged, ascending match spans (char indices) of any term in `chars`,
/// matched ASCII-case-insensitively.
fn match_spans(chars: &[char], terms: &[String]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    for term in terms {
        let tchars: Vec<char> = term.chars().collect();
        if tchars.is_empty() {
            continue;
        }
        let mut i = 0;
        while i + tchars.len() <= chars.len() {
            let hit = chars[i..i + tchars.len()]
                .iter()
                .zip(&tchars)
                .all(|(c, t)| c.eq_ignore_ascii_case(t));
            if hit {
                spans.push((i, i + tchars.len()));
                i += tchars.len();
            } else {
                i += 1;
            }
        }
    }
    merge_spans(spans)
}

/// `spans` in order, with the ones that touch or overlap made one.
fn merge_spans(mut spans: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (s, e) in spans {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }
    merged
}

fn highlight_window(text: &str, terms: &[String]) -> Vec<SnippetSegment> {
    match MarkedFragment::around_terms(text, &Terms::read(terms)) {
        Some(fragment) => {
            let chars: Vec<char> = fragment.text.chars().collect();
            window_segments(
                &chars,
                &fragment.spans,
                fragment.cut_before,
                fragment.cut_after,
            )
        }
        None => window_segments(&text.chars().collect::<Vec<_>>(), &[], false, false),
    }
}

/// Cuts `chars` to a window of at most [`SNIPPET_MAX_CHARS`] around the first
/// of `spans`, which are ascending char ranges, and splits it into segments.
///
/// `cut_before` and `cut_after` say the text itself was already cut short at
/// that end, so the window carries an ellipsis there even when it reaches the
/// edge.
fn window_segments(
    chars: &[char],
    spans: &[(usize, usize)],
    cut_before: bool,
    cut_after: bool,
) -> Vec<SnippetSegment> {
    let mut start = 0usize;
    let mut lead = false;
    if let Some(&(first, _)) = spans.first() {
        if chars.len() > SNIPPET_MAX_CHARS && first > SNIPPET_LEAD_CHARS {
            start = first - SNIPPET_LEAD_CHARS;
            lead = true;
        }
    }
    if !lead {
        while start < chars.len() && chars[start].is_whitespace() {
            start += 1;
        }
    }

    let end = (start + SNIPPET_MAX_CHARS).min(chars.len());
    let tail = end < chars.len();

    let mut out = Vec::new();
    if lead || cut_before {
        out.push(ellipsis());
    }
    let mut pos = start;
    for &(s, e) in spans {
        let s = s.max(start);
        let e = e.min(end);
        if s >= e {
            continue;
        }
        if s > pos {
            out.push(segment(&chars[pos..s], false));
        }
        out.push(segment(&chars[s..e], true));
        pos = e;
    }
    if pos < end {
        out.push(segment(&chars[pos..end], false));
    }
    if tail || cut_after {
        out.push(ellipsis());
    }
    out
}

/// The mark the notes index asks the full-text `snippet()` function to put
/// before each match: a byte UTF-8 never uses, so no note's text can hold it
/// and every one in a fragment is a mark.
pub const FRAGMENT_MATCH_OPEN: u8 = 0xFE;
/// The mark after each match, chosen as [`FRAGMENT_MATCH_OPEN`] is.
pub const FRAGMENT_MATCH_CLOSE: u8 = 0xFF;
/// The mark `snippet()` puts at an end where it cut the note's text short,
/// chosen as [`FRAGMENT_MATCH_OPEN`] is.
pub const FRAGMENT_CUT: u8 = 0xFD;

/// The stretch of a note the full-text index chose to show for a match, with
/// its marks read out ([`FRAGMENT_MATCH_OPEN`], [`FRAGMENT_MATCH_CLOSE`],
/// [`FRAGMENT_CUT`]).
///
/// The index picks the stretch and marks the matches with its own tokenizer, so
/// a diacritic-only difference (`cafe` finding `café`) is highlighted as well
/// as found, and the note's text never has to leave the index to be shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkedFragment {
    /// The fragment with every mark removed: a run of the note's text exactly
    /// as it stands, control characters included, which is what lets the
    /// index find where it sits.
    pub text: String,
    /// Matched ranges, as character offsets into [`MarkedFragment::text`], in
    /// order.
    pub spans: Vec<(usize, usize)>,
    /// The note's text goes on before the fragment.
    pub cut_before: bool,
    /// The note's text goes on after the fragment.
    pub cut_after: bool,
}

impl MarkedFragment {
    /// Reads the marks out of the bytes `snippet()` returned.
    ///
    /// The marks are not UTF-8, so `marked` is bytes rather than text. The
    /// index puts them only between two characters of the note, so every run
    /// between two marks is UTF-8; a run that is not is read with the
    /// replacement character, and that fragment is then found nowhere in the
    /// note.
    pub fn read(marked: &[u8]) -> Self {
        let cut_before = marked.first() == Some(&FRAGMENT_CUT);
        let cut_after = marked.len() > 1 && marked.last() == Some(&FRAGMENT_CUT);
        let mut text = String::with_capacity(marked.len());
        let mut spans = Vec::new();
        let mut open: Option<usize> = None;
        let mut count = 0usize;
        let mut run_start = 0usize;
        for (at, &byte) in marked.iter().enumerate() {
            if !matches!(
                byte,
                FRAGMENT_MATCH_OPEN | FRAGMENT_MATCH_CLOSE | FRAGMENT_CUT
            ) {
                continue;
            }
            count += push_run(&mut text, &marked[run_start..at]);
            run_start = at + 1;
            match byte {
                FRAGMENT_MATCH_OPEN => open = Some(count),
                FRAGMENT_MATCH_CLOSE => {
                    if let Some(start) = open.take() {
                        if count > start {
                            spans.push((start, count));
                        }
                    }
                }
                _ => {}
            }
        }
        push_run(&mut text, &marked[run_start..]);
        Self {
            text,
            spans,
            cut_before,
            cut_after,
        }
    }

    /// Character offset of the first match in [`MarkedFragment::text`], or
    /// `None` when nothing in the fragment matched (the query matched the
    /// note's name only).
    pub fn first_match(&self) -> Option<usize> {
        self.spans.first().map(|&(start, _)| start)
    }

    /// The display hit for a note whose text the index returned this fragment
    /// from.
    ///
    /// `line` is the 1-based line of the first match, which the index works
    /// out from the note's text. The snippet is the part of the fragment on
    /// that line, windowed to [`SNIPPET_MAX_CHARS`], with an ellipsis wherever
    /// the line goes on. A fragment with no match shows its first non-empty
    /// line, then the title, with `terms` highlighted and no line number.
    pub fn into_hit(self, title: &str, line: Option<u32>, terms: &[String]) -> SearchHit {
        let chars: Vec<char> = self.text.chars().collect();
        let Some(first) = self.first_match() else {
            let fallback = editor_lines(&self.text).find(|line| !line.trim().is_empty());
            return SearchHit {
                buffer_id: String::new(),
                title: title.to_string(),
                line: None,
                snippet: highlight_window(fallback.unwrap_or(title), terms),
                path: None,
            };
        };

        let line_start = chars[..first]
            .iter()
            .rposition(|c| is_line_break(*c))
            .map_or(0, |at| at + 1);
        let line_end = chars[first..]
            .iter()
            .position(|c| is_line_break(*c))
            .map_or(chars.len(), |at| first + at);
        let reaches_end = line_end == chars.len();
        let spans: Vec<(usize, usize)> = self
            .spans
            .iter()
            .filter(|&&(s, e)| s < line_end && e > line_start)
            .map(|&(s, e)| (s.max(line_start) - line_start, e.min(line_end) - line_start))
            .collect();
        SearchHit {
            buffer_id: String::new(),
            title: title.to_string(),
            line,
            snippet: window_segments(
                &chars[line_start..line_end],
                &spans,
                line_start == 0 && self.cut_before,
                reaches_end && self.cut_after,
            ),
            path: None,
        }
    }

    /// Line `line` ([`editor_lines`], 1-based) of a note's `text` as it stands,
    /// cut to what a snippet shows of it: the stretch that holds most of the
    /// terms, with every place one stands marked.
    ///
    /// The line is found in the folded text ([`best_line`]), which has Arabic
    /// without its harakat and with one spelling of each letter variant; this
    /// is the line in the note's own spelling. Case and Latin diacritics are
    /// matched loosely, as the index's tokenizers match them.
    ///
    /// `None` when `text` has no such line or no term stands on it.
    pub fn from_folded_line(text: &str, line: u32, terms: &[String]) -> Option<Self> {
        let index = usize::try_from(line.checked_sub(1)?).ok()?;
        Self::around_terms(editor_lines(text).nth(index)?, &Terms::read(terms))
    }

    /// The stretch of `line` a snippet shows, the one most of `terms` stand in
    /// ([`Terms::best_stretch`]). `None` when none stands on the line.
    fn around_terms(line: &str, terms: &Terms) -> Option<Self> {
        let mut keys = Vec::new();
        for (_, cluster) in clusters(line) {
            each_key(cluster, |key| keys.push(key));
        }
        let mut places = Vec::new();
        terms.find(&keys, &mut places);

        // A line longer than a snippet is cut a little before its first match,
        // so only the characters from there on are kept.
        let chars = line.chars().count();
        let long = chars > SNIPPET_MAX_CHARS;
        let room = if long {
            SNIPPET_STRETCH_CHARS * keys.len() / chars
        } else {
            usize::MAX
        };
        let (_, first) = terms.best_stretch(&places, room)?;
        let from_key = if long {
            first.saturating_sub(SNIPPET_LEAD_CHARS)
        } else {
            0
        };
        let mut kept: Vec<Cluster> = Vec::new();
        let mut from: Option<(usize, usize)> = None;
        let mut read = Cluster::default();
        let mut cut_after = false;
        for (start, cluster) in clusters(line) {
            read.bytes = (start, start + cluster.len());
            read.chars = (read.chars.1, read.chars.1 + cluster.chars().count());
            read.keys.0 = read.keys.1;
            each_key(cluster, |_| read.keys.1 += 1);
            if read.keys.1 <= from_key {
                continue;
            }
            if from.is_none() && read.keys.1 > first {
                from = Some(if long && read.chars.0 > SNIPPET_LEAD_CHARS {
                    let head = kept
                        .iter()
                        .find(|head| head.chars.0 + SNIPPET_LEAD_CHARS >= read.chars.0)
                        .unwrap_or(&read);
                    (head.chars.0, head.bytes.0)
                } else {
                    (0, 0)
                });
            }
            if from.is_some_and(|(chars, _)| read.chars.1 > chars + SNIPPET_MAX_CHARS) {
                cut_after = true;
                break;
            }
            kept.push(read);
        }
        let (from_char, from_byte) = from?;
        let last = kept.last()?;
        let (to_char, to_byte) = if cut_after {
            (last.chars.1, last.bytes.1)
        } else {
            (read.chars.1, line.len())
        };

        let of_key = |key: usize| kept.iter().find(|cluster| key < cluster.keys.1);
        let spans = terms
            .marks(&keys, &places, from_key..last.keys.1)
            .into_iter()
            .filter_map(|(start, end)| {
                let start = of_key(start)?.chars.0.max(from_char);
                let end = of_key(end - 1).map_or(to_char, |cluster| cluster.chars.1);
                (start < end).then_some((start - from_char, end - from_char))
            })
            .collect();
        let spans = merge_spans(spans);
        (!spans.is_empty()).then(|| Self {
            text: line[from_byte..to_byte].to_string(),
            spans,
            cut_before: from_byte > 0,
            cut_after,
        })
    }

    /// The first line of a note's `text` with something on it, as it stands
    /// and no longer than a snippet shows, for a hit that matched only the
    /// note's name.
    pub fn opening(text: &str) -> Self {
        let line = editor_lines(text)
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
            .trim_start();
        let end = line
            .char_indices()
            .nth(SNIPPET_MAX_CHARS + 1)
            .map_or(line.len(), |(at, _)| at);
        Self {
            text: line[..end].to_string(),
            spans: Vec::new(),
            cut_before: false,
            cut_after: false,
        }
    }
}

/// The lines of `text` as the editor numbers them: a line ends at `\r\n`, at a
/// `\n` and at a `\r` on its own.
///
/// A hit is opened on the line it was found on, so every search numbers lines
/// by these. Text that ends in a line break ends in an empty line.
pub fn editor_lines(text: &str) -> EditorLines<'_> {
    EditorLines { rest: Some(text) }
}

/// The iterator [`editor_lines`] returns.
#[derive(Debug, Clone)]
pub struct EditorLines<'a> {
    /// The text after the last line returned, or `None` after the last one.
    rest: Option<&'a str>,
}

impl<'a> Iterator for EditorLines<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        let rest = self.rest.take()?;
        let Some(end) = rest
            .bytes()
            .position(|byte| is_line_break(char::from(byte)))
        else {
            return Some(rest);
        };
        let after = &rest[end..];
        self.rest = Some(after.strip_prefix("\r\n").unwrap_or(&after[1..]));
        Some(&rest[..end])
    }
}

/// The 1-based line ([`editor_lines`]) of `text` that byte `at` is on.
pub fn line_at(text: &str, at: usize) -> u32 {
    let bytes = text.as_bytes();
    let breaks = bytes[..at.min(bytes.len())]
        .iter()
        .enumerate()
        .filter(|&(i, byte)| match byte {
            b'\n' => true,
            b'\r' => bytes.get(i + 1) != Some(&b'\n'),
            _ => false,
        })
        .count();
    u32::try_from(breaks).unwrap_or(u32::MAX).saturating_add(1)
}

fn is_line_break(c: char) -> bool {
    matches!(c, '\n' | '\r')
}

/// The 1-based line ([`editor_lines`]) of `folded`, a note's
/// [`fold_for_search`]ed text, that shows a search best: the one with the
/// stretch most of `terms` stand in ([`Score`]), the first of them when several
/// are as good. A long line counts for what a snippet has room to show of it, and
/// then for the rest.
///
/// `None` when no line holds a term, which is a note found by its name. A single
/// letter does not show a search that has words in it, so a line with nothing
/// else of it is none either.
pub fn best_line(folded: &str, terms: &[String]) -> Option<u32> {
    let terms = Terms::read(terms);
    let most = terms.most();
    let mut best: Option<((Score, Score), u32)> = None;
    let mut keys = Vec::new();
    let mut places = Vec::new();
    for (line, number) in editor_lines(folded).zip(1u32..) {
        keys.clear();
        keys.extend(line.chars().filter_map(search_key));
        terms.find(&keys, &mut places);
        let whole = terms.score(&places, usize::MAX);
        let is_shown = most.words == 0 || whole.words + whole.inside > 0;
        if !is_shown || best.is_some_and(|((best, _), _)| whole <= best) {
            continue;
        }
        let room = if keys.len() > SNIPPET_MAX_CHARS {
            SNIPPET_STRETCH_CHARS
        } else {
            usize::MAX
        };
        let Some((score, _)) = terms.best_stretch(&places, room) else {
            continue;
        };
        if best.is_none_or(|(best, _)| (score, whole) > best) {
            best = Some(((score, whole), number));
            if score == most {
                break;
            }
        }
    }
    best.map(|(_, number)| number)
}

/// Whether `text`, a note's name or text as it was written, holds `typed`
/// ([`SearchAsk::holds`]) on one line.
///
/// Every note that may hold it is read for this, so the text is folded only
/// around the places a symbol of `typed` stands, and only where the bytes there
/// do not tell.
pub fn holds_text(text: &str, typed: &str) -> bool {
    let Some((at, symbol)) = typed.char_indices().find(|&(_, c)| is_written_as_typed(c)) else {
        return search_keys(&fold_for_search(text)).contains(typed);
    };
    let (before, from_symbol) = typed.split_at(at);
    let stands_at = |at: usize| {
        if let Some(stands) = ascii_stands(text, at, before, from_symbol) {
            return stands;
        }
        let mut ahead = clusters(&text[at..]).flat_map(|(_, cluster)| cluster_keys(cluster));
        let mut behind = clusters_back(&text[..at]).flat_map(|cluster| {
            let mut keys: Vec<char> = cluster_keys(cluster).collect();
            keys.reverse();
            keys
        });
        from_symbol.chars().all(|c| ahead.next() == Some(c))
            && before.chars().rev().all(|c| behind.next() == Some(c))
    };
    std::iter::once(symbol)
        .chain(other_spelling(symbol))
        .any(|symbol| text.match_indices(symbol).any(|(at, _)| stands_at(at)))
}

/// Whether `before` ends and `from_symbol` starts at byte `at` of `text`, or
/// `None` when a character outside ASCII has a say in it. It goes outward from
/// the symbol, where most places differ at once.
fn ascii_stands(text: &str, at: usize, before: &str, from_symbol: &str) -> Option<bool> {
    let bytes = text.as_bytes();
    let ahead = from_symbol.bytes().zip(at..);
    let behind = before.bytes().rev().zip(1..);
    let places = ahead
        .map(|(key, at)| (key, Some(at)))
        .chain(behind.map(|(key, back)| (key, at.checked_sub(back))));
    for (key, at) in places {
        // A character takes a byte of the text at least.
        let Some(&byte) = at.and_then(|at| bytes.get(at)) else {
            return Some(false);
        };
        if !byte.is_ascii() || !key.is_ascii() {
            return None;
        }
        if search_key(char::from(byte)) != Some(char::from(key)) {
            return Some(false);
        }
    }
    // A mark after the last character may make another one of it.
    let after = bytes.get(at + from_symbol.len());
    after.is_none_or(u8::is_ascii).then_some(true)
}

/// Whether `c` is a symbol that stands in a text as one character, the same one
/// wherever a query for it matches: it has no capital, and NFC does not put it
/// together from others.
fn is_written_as_typed(c: char) -> bool {
    let mut parts = 0;
    decompose_canonical(c, |_| parts += 1);
    kind_of(c) == Kind::Symbol && parts == 1 && c.to_lowercase().eq([c]) && c.to_uppercase().eq([c])
}

/// The other character NFC reads as the symbol `c`, for the few that have one.
fn other_spelling(c: char) -> Option<char> {
    match c {
        ';' => Some('\u{37E}'),
        '`' => Some('\u{1FEF}'),
        '´' => Some('\u{1FFD}'),
        '·' => Some('\u{387}'),
        '〈' => Some('\u{2329}'),
        '〉' => Some('\u{232A}'),
        _ => None,
    }
}

/// `folded`, [`fold_for_search`]ed text, as search compares it ([`search_key`]).
fn search_keys(folded: &str) -> String {
    folded.chars().filter_map(search_key).collect()
}

/// A word of a search as it is looked for on a line.
struct Term {
    /// Its characters as search compares them ([`search_key`]).
    keys: Vec<char>,
    /// Whether it is one letter or digit ([`is_lone_letter`]).
    is_letter: bool,
}

impl Term {
    /// Whether the term is the word at `at` of `line` or starts it. `Some(false)`
    /// is a word inside a longer one or a single letter that only starts one, and
    /// `None` a term that does not stand there, as a single letter inside a word
    /// does not.
    fn stands(&self, line: &[char], at: usize) -> Option<bool> {
        if !line.get(at..)?.starts_with(&self.keys) {
            return None;
        }
        let kind = kind_of(line[at]);
        // No other script puts a space around every word.
        if kind != Kind::Alphabet && !self.is_letter {
            return Some(true);
        }
        let goes_on = |index: usize| line.get(index).is_some_and(|&c| kind_of(c) == kind);
        let starts = at == 0 || !goes_on(at - 1);
        match (self.is_letter, starts) {
            (false, starts) => Some(starts),
            (true, true) => Some(!goes_on(at + 1)),
            (true, false) => None,
        }
    }
}

/// Where a term stands on a line, counted in the characters search compares.
#[derive(Debug, Clone, Copy)]
struct Place {
    /// Which of the [`Terms`] it is.
    term: usize,
    at: usize,
    end: usize,
    /// Whether it is the word there or starts it ([`Term::stands`]).
    is_word: bool,
    /// Where the term typed before it ends, when that one stands right before
    /// it, with nothing but spaces and symbols between the two.
    behind: Option<usize>,
}

/// How much of a search a stretch of a line shows. The first field counts first:
/// the words that stand there as words, the ones inside longer words, the single
/// letters, which most lines have, and how many terms stand right behind the one
/// typed before them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Score {
    words: usize,
    inside: usize,
    letters: usize,
    together: usize,
}

/// The words of a search in the order they were typed.
struct Terms(Vec<Term>);

impl Terms {
    fn read(terms: &[String]) -> Self {
        let terms = terms
            .iter()
            .map(|term| term.chars().filter_map(search_key).collect::<Vec<_>>())
            .filter(|keys| !keys.is_empty())
            .map(|keys| Term {
                is_letter: matches!(*keys.as_slice(), [only] if is_lone_letter(only)),
                keys,
            });
        Self(terms.collect())
    }

    /// The score of a stretch with every term on it as it was typed.
    fn most(&self) -> Score {
        let letters = self.0.iter().filter(|term| term.is_letter).count();
        Score {
            words: self.0.len() - letters,
            inside: 0,
            letters: 2 * letters,
            together: self.0.len().saturating_sub(1),
        }
    }

    /// Puts every place a term stands on `line` into `places`, in order. A
    /// single letter that only starts a word counts right behind the term typed
    /// before it, where the word is one still being typed.
    fn find(&self, line: &[char], places: &mut Vec<Place>) {
        places.clear();
        for at in 0..line.len() {
            for (index, term) in self.0.iter().enumerate() {
                if line[at] != term.keys[0] {
                    continue;
                }
                let Some(is_word) = term.stands(line, at) else {
                    continue;
                };
                let behind = if is_word || term.is_letter {
                    self.end_of_term_before(index, line, at)
                } else {
                    None
                };
                if !is_word && term.is_letter && behind.is_none() && self.0.len() > 1 {
                    continue;
                }
                places.push(Place {
                    term: index,
                    at,
                    end: at + term.keys.len(),
                    is_word,
                    behind,
                });
            }
        }
    }

    /// [`Place::behind`] for the term `index` at `at` of `line`.
    fn end_of_term_before(&self, index: usize, line: &[char], at: usize) -> Option<usize> {
        let before = &self.0[index.checked_sub(1)?];
        let end = line[..at]
            .iter()
            .rposition(|&c| kind_of(c).is_letter())
            .map(|last| last + 1)?;
        let start = end.checked_sub(before.keys.len())?;
        (before.stands(line, start) == Some(true)).then_some(end)
    }

    /// What a stretch of a line shows that ends before `end` and holds the
    /// `places` on it.
    fn score(&self, places: &[Place], end: usize) -> Score {
        let mut score = Score::default();
        for (index, term) in self.0.iter().enumerate() {
            let here = places
                .iter()
                .filter(|place| place.term == index && place.end <= end);
            let Some(is_word) = here.clone().map(|place| place.is_word).max() else {
                continue;
            };
            match (term.is_letter, is_word) {
                (true, is_word) => score.letters += 1 + usize::from(is_word),
                (false, true) => score.words += 1,
                (false, false) => score.inside += 1,
            }
            score.together += usize::from(here.clone().any(|place| place.behind.is_some()));
        }
        score
    }

    /// The best stretch of a line of `room` characters that starts where a term
    /// stands, as its score and that place. The first of several as good.
    /// `None` when no term stands on the line.
    fn best_stretch(&self, places: &[Place], room: usize) -> Option<(Score, usize)> {
        let all = self.score(places, usize::MAX);
        let mut best: Option<(Score, usize)> = None;
        for (index, first) in places.iter().enumerate() {
            let end = first.at.saturating_add(room).max(first.end);
            let after = &places[index..];
            let score = self.score(&after[..after.partition_point(|place| place.at < end)], end);
            if best.is_none_or(|(best, _)| score > best) {
                best = Some((score, first.at));
            }
            if score == all {
                break;
            }
        }
        best
    }

    /// The ranges to highlight in `shown`, a stretch of `line` with `places` on
    /// it: each term where it stands best there. They are marked as the word table
    /// marks them, a word of an alphabet to its end, and a single letter as one
    /// with the word it stands beside, as are two words joined by a symbol.
    fn marks(&self, line: &[char], places: &[Place], shown: Range<usize>) -> Vec<(usize, usize)> {
        let places = || {
            places
                .iter()
                .filter(|place| shown.start <= place.at && place.end <= shown.end)
        };
        let mut is_word = vec![false; self.0.len()];
        for place in places() {
            is_word[place.term] |= place.is_word;
        }
        let is_letter = |term: usize| self.0[term].is_letter;
        places()
            .filter(|place| place.is_word == is_word[place.term])
            .flat_map(|place| {
                // The last character of the term with the rest of its word.
                let rest = line[place.end - 1..]
                    .iter()
                    .take_while(|&&c| place.is_word && kind_of(c) == Kind::Alphabet);
                let end = place.end - 1 + rest.count().max(1);
                let joined = place.behind.filter(|&end| {
                    is_letter(place.term)
                        || is_letter(place.term - 1)
                        || !line[end..place.at].contains(&' ')
                });
                [Some((place.at, end)), joined.map(|end| (end, place.at))]
            })
            .flatten()
            .collect()
    }
}

/// Characters of a line that are folded together, and where they sit: the
/// bytes and the characters of the line they take, and the characters search
/// compares them by, counted from the start of the line.
#[derive(Debug, Clone, Copy, Default)]
struct Cluster {
    bytes: (usize, usize),
    chars: (usize, usize),
    keys: (usize, usize),
}

/// `line` in the groups its characters are folded in, each with the byte it
/// starts at: a character and every mark that joins it.
fn clusters(line: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut pieces = line.char_indices().peekable();
    std::iter::from_fn(move || {
        let (start, first) = pieces.next()?;
        let mut end = start + first.len_utf8();
        while let Some((at, next)) = pieces.next_if(|&(_, next)| joins_previous(next)) {
            end = at + next.len_utf8();
        }
        Some((start, &line[start..end]))
    })
}

/// [`clusters`] from the end of `text` to its start.
fn clusters_back(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        let start = rest
            .char_indices()
            .rev()
            .find(|&(_, c)| !joins_previous(c))
            .map_or(0, |(at, _)| at);
        let (before, cluster) = rest.split_at(start);
        rest = before;
        (!cluster.is_empty()).then_some(cluster)
    })
}

/// The characters search compares `cluster` by.
fn cluster_keys(cluster: &str) -> impl Iterator<Item = char> + '_ {
    cluster
        .nfc()
        .filter_map(fold_composed)
        .filter_map(search_key)
}

/// Gives `take` the [`cluster_keys`] of `cluster`.
fn each_key(cluster: &str, take: impl FnMut(char)) {
    let mut chars = cluster.chars();
    match (chars.next(), chars.next()) {
        // NFC leaves such a character as it is.
        (Some(only), None) if is_nfc_quick(std::iter::once(only)) == IsNormalized::Yes => {
            fold_composed(only)
                .and_then(search_key)
                .into_iter()
                .for_each(take);
        }
        _ => cluster_keys(cluster).for_each(take),
    }
}

/// Whether `c` is folded together with the character before it: a mark, a
/// letter NFC may join to it, such as a Hangul vowel, or a character search
/// reads past.
fn joins_previous(c: char) -> bool {
    !c.is_ascii()
        && (canonical_combining_class(c) != 0
            || is_nfc_quick(std::iter::once(c)) == IsNormalized::Maybe
            || is_read_past(c))
}

/// Whether search reads past `c`: an accent no letter composes with, a joiner,
/// a direction mark, a soft hyphen or an emoji's variation selector.
fn is_read_past(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{0300}'..='\u{036F}'
            | '\u{061C}'
            | '\u{200C}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{E0000}'..='\u{E01EF}'
    )
}

/// `c`, a character of [`fold_for_search`]ed text, as search compares it:
/// lowercase, a Latin letter without its diacritics, and every space one
/// space. A line break stays what it is. `None` for a character search reads
/// past.
fn search_key(c: char) -> Option<char> {
    if c.is_ascii_graphic() {
        return Some(c.to_ascii_lowercase());
    }
    if is_line_break(c) {
        return Some(c);
    }
    // The zero-width space stands between two words as a space does.
    if c.is_whitespace() || c.is_control() || c == '\u{200B}' {
        return Some(' ');
    }
    (!is_read_past(c)).then(|| match_key(c))
}

/// `c` lowercased, and a Latin letter without its diacritics: the two the
/// tokenizers of the index leave out. The final sigma and the long s are the
/// letters they are forms of, as they are to those tokenizers.
fn match_key(c: char) -> char {
    if dense_script(c).is_some() {
        return c;
    }
    let lower = match c.to_lowercase().next().unwrap_or(c) {
        'ς' => 'σ',
        'ſ' => 's',
        lower => lower,
    };
    if lower.is_ascii() {
        return lower;
    }
    let mut base = None;
    decompose_canonical(lower, |part| {
        base.get_or_insert(part);
    });
    match base {
        Some(base) if base.is_ascii_alphabetic() => base,
        _ => lower,
    }
}

/// What a character of a note or a query is to search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A letter of a script that puts a space between its words, or a digit of
    /// any: a number is a word of its own in the other scripts too.
    Alphabet,
    /// A Han, kana, Hangul or Arabic letter, which the folded table is for.
    Script,
    /// A character no word holds.
    Symbol,
    /// A space, a line break, or a mark on the letter before it.
    Between,
}

impl Kind {
    /// Whether a word holds such a character.
    fn is_letter(self) -> bool {
        matches!(self, Self::Alphabet | Self::Script)
    }
}

/// The kind of `c`, a character of [`fold_for_search`]ed text.
fn kind_of(c: char) -> Kind {
    if is_word_char(c) {
        match dense_script(c) {
            Some(_) if !matches!(c, '\u{0660}'..='\u{0669}' | '\u{06F0}'..='\u{06F9}') => {
                Kind::Script
            }
            _ => Kind::Alphabet,
        }
    } else if c == ' ' || is_line_break(c) || canonical_combining_class(c) != 0 {
        Kind::Between
    } else {
        Kind::Symbol
    }
}

/// Whether `c` is a letter or a digit. The circled and squared letters are
/// symbols, as they are to the word table's tokenizer.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() && !matches!(c, '\u{24B6}'..='\u{24E9}' | '\u{1F130}'..='\u{1F189}')
}

/// Whether `c` is a letter or a digit that on its own is in nearly every note. A
/// Han, kana or Hangul character is a word.
fn is_lone_letter(c: char) -> bool {
    is_word_char(c) && dense_script(c) != Some(DenseScript::Cjk)
}

/// Whether `c` belongs to a run of letters and digits: one of them, or an
/// accent no letter composes with, which that tokenizer reads past.
fn is_run_char(c: char) -> bool {
    is_word_char(c) || matches!(c, '\u{0300}'..='\u{036F}')
}

/// Appends a run of a note's text to `text`, returning how many characters it
/// added.
fn push_run(text: &mut String, run: &[u8]) -> usize {
    let run = String::from_utf8_lossy(run);
    text.push_str(&run);
    run.chars().count()
}

fn segment(chars: &[char], matched: bool) -> SnippetSegment {
    SnippetSegment {
        text: chars.iter().collect(),
        matched,
    }
}

fn ellipsis() -> SnippetSegment {
    SnippetSegment {
        text: "…".to_string(),
        matched: false,
    }
}

/// How many characters of lead to keep before the first match when windowing a
/// long content line.
const CONTENT_LEAD_CHARS: usize = 32;

/// Builds a highlighted snippet for one workspace content-search match line.
///
/// The literal `query` is highlighted ASCII-case-insensitively (matching the
/// case-insensitive grep matcher; a Unicode-case-only difference is found but
/// not visually highlighted). A line longer than `max_bytes` is windowed around
/// the first match and truncated so the snippet's UTF-8 length never exceeds
/// `max_bytes`, with an ellipsis marking each elided side. The match is always
/// preserved: a long line is elided, never dropped (ADR-026).
pub fn content_snippet(line: &str, query: &str, max_bytes: usize) -> Vec<SnippetSegment> {
    let chars: Vec<char> = line.chars().collect();
    let terms = [query.to_string()];
    let spans = match_spans(&chars, &terms);

    // Choose a window start: lead into the first match if the line is long.
    let mut start = 0usize;
    let mut lead = false;
    if line.len() > max_bytes {
        if let Some(&(first, _)) = spans.first() {
            if first > CONTENT_LEAD_CHARS {
                start = first - CONTENT_LEAD_CHARS;
                lead = true;
            }
        }
    }
    if !lead {
        while start < chars.len() && chars[start].is_whitespace() {
            start += 1;
        }
    }

    // Extend the window char by char until the next character would push the
    // UTF-8 byte length past the cap.
    let ellipsis_bytes = "…".len();
    let budget = max_bytes.saturating_sub(if lead { ellipsis_bytes } else { 0 });
    let mut used = 0usize;
    let mut end = start;
    while end < chars.len() {
        let cb = chars[end].len_utf8();
        if used + cb > budget {
            break;
        }
        used += cb;
        end += 1;
    }
    let tail = end < chars.len();

    let mut out = Vec::new();
    if lead {
        out.push(ellipsis());
    }
    let mut pos = start;
    for &(s, e) in &spans {
        let s = s.max(start);
        let e = e.min(end);
        if s >= e {
            continue;
        }
        if s > pos {
            out.push(segment(&chars[pos..s], false));
        }
        out.push(segment(&chars[s..e], true));
        pos = e;
    }
    if pos < end {
        out.push(segment(&chars[pos..end], false));
    }
    if tail {
        out.push(ellipsis());
    }
    out
}

/// `text` as the folded search index holds it, and as a query is read before
/// it reaches that index.
///
/// NFC first, so a decomposed name and a composed query are one spelling.
/// Then Arabic is reduced to its letters: the harakat (U+064B to U+065F and
/// the superscript alef U+0670), the Quranic marks (U+06D6 to U+06ED) and the
/// tatweel (U+0640) are dropped, and the letter variants a writer picks between
/// are read as one letter: أ إ آ ٱ as ا, ة as ه, ى as ي. Case and Latin
/// diacritics are left to the index's tokenizer, which folds both.
///
/// The same function runs on the note and on the query, which is the whole of
/// the rule: a note written with harakat and a query typed without them meet
/// in the middle. `src/editor/search/arabic-letters.ts` reads Arabic the same
/// way for Find in a file; `tests/arabic_search_cases.rs` holds both to one
/// table.
pub fn fold_for_search(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        return Cow::Borrowed(text);
    }
    let is_composed = is_nfc_quick(text.chars()) == IsNormalized::Yes;
    if is_composed && text.chars().all(|c| fold_composed(c) == Some(c)) {
        return Cow::Borrowed(text);
    }
    let folded: String = text.nfc().filter_map(fold_composed).collect();
    if folded == text {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(folded)
    }
}

/// What [`fold_for_search`] makes of one character of NFC text: nothing for a
/// mark it drops, the one letter it reads a variant as, else the character.
fn fold_composed(c: char) -> Option<char> {
    match c {
        '\u{064B}'..='\u{065F}' | '\u{0670}' | '\u{06D6}'..='\u{06ED}' | '\u{0640}' => None,
        '\u{0623}' | '\u{0625}' | '\u{0622}' | '\u{0671}' => Some('\u{0627}'),
        '\u{0629}' => Some('\u{0647}'),
        '\u{0649}' => Some('\u{064A}'),
        other => Some(other),
    }
}

/// The letters of `name` as Open File by Name compares them, each with the
/// letter it was spelled with, in lowercase.
///
/// They are folded as the text search folds them ([`fold_for_search`], then
/// lowercase and Latin without its diacritics), so `resume` finds `Résumé` and
/// `احمد` finds `أحمد`. `foldForSearch` in `src/lib/fold-for-search.ts` folds
/// the names of the files open in the window the same way.
pub(crate) fn name_letters(name: &str) -> impl Iterator<Item = (char, char)> + '_ {
    name.nfc().filter_map(|spelled| {
        let key = fold_composed(spelled).and_then(search_key)?;
        Some((key, spelled.to_lowercase().next().unwrap_or(spelled)))
    })
}

/// Whether `text` holds a character the folded index is for: a Han, kana or
/// Hangul character, which the word index reads as one word per run, or an
/// Arabic one, whose harakat and letter variants the word index keeps apart.
///
/// Only a note that holds one is written to the folded index.
pub fn needs_folded_index(text: &str) -> bool {
    text.chars().any(|c| dense_script(c).is_some())
}

/// A search as the notes index runs it.
///
/// A note is found when it answers one of `asks`. They are in the order their
/// notes are listed in, and a note that answers several is listed with the
/// first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchQuery {
    /// What the index is asked.
    pub asks: Vec<SearchAsk>,
    /// What it is asked when no note answers `asks`: the same, with the last
    /// letter typed read as the start of a word, so `plan b` lists the notes
    /// `plan budget` is going to. Empty unless the query ends in such a letter.
    pub unfinished: Vec<SearchAsk>,
    /// The folded, lowercased words a hit's line is found by and its snippet
    /// highlights.
    pub terms: Vec<String>,
}

impl SearchQuery {
    /// Whether the search is for one word of letters and digits, which the first
    /// match in a note shows.
    pub fn is_one_word(&self) -> bool {
        matches!(self.terms.as_slice(), [term] if term.chars().all(is_run_char))
    }
}

/// One thing the notes index is asked. A note answers it when every part that
/// is there finds the note.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchAsk {
    /// A `MATCH` expression for `files_fts`.
    pub words: Option<String>,
    /// A `MATCH` expression for `files_folded`.
    pub folded: Option<String>,
    /// A `MATCH` expression for `files_short`.
    pub short: Option<String>,
    /// Text the note has to hold as it was typed ([`holds_text`]), which
    /// `short` alone cannot say: a note can hold its pieces apart.
    pub holds: Vec<String>,
}

/// The search `raw` asks for, or `None` when there is nothing to look for: an
/// empty query, or one letter or digit alone, which is in nearly every note.
///
/// - A note has to hold every word typed. A word is looked for by its start in
///   the word table, and in the folded one for the notes in Han, kana, Hangul
///   or Arabic, where the word table reads `我们使用React开发` as one word.
/// - One letter among the words is a word of its own: `chapter 3` does not find
///   `chapter 30`. A note named `chapter 3` comes before one that mentions it, and
///   the two side by side count for more than the same words apart. A single
///   Arabic letter is looked for inside words too, because one such as `و` is
///   written onto the word after it.
/// - A query with a character of those scripts is asked of those notes alone,
///   because no other note can hold it.
/// - `1.2.0` is looked for inside longer words too, because a note often has it
///   as `v1.2.0`.
/// - A query with no word in it, such as `✅`, `→`, `C++` or `- [ ]`, is looked
///   for as it was typed.
pub fn plan_search(raw: &str) -> Option<SearchQuery> {
    let folded = fold_for_search(raw);
    let words = typed_words(&folded);
    let all: Vec<&TypedWord> = words.iter().collect();
    let (last, rest) = match all.split_last() {
        Some((last, rest)) if !(rest.is_empty() && last.is_letter()) => (*last, rest),
        _ => return plan_symbols(&folded),
    };
    let in_script = folded.chars().any(|c| kind_of(c) == Kind::Script);

    let mut asks = Vec::new();
    if in_script {
        asks.extend(ask_runs_side_by_side(&all));
    } else {
        asks.extend(ask_named(&all));
        asks.push(ask_words(&all));
        asks.extend(ask_whole_words(&all));
    }
    asks.extend(ask_runs(&all, in_script, None));

    let mut unfinished = Vec::new();
    let goes_on = folded.ends_with(is_run_char);
    if let Some(start) = last.start().filter(|_| goes_on && !rest.is_empty()) {
        if !in_script {
            unfinished.push(SearchAsk {
                short: Some(start.prefix_expression()),
                ..ask_words(rest)
            });
        }
        unfinished.extend(ask_runs(rest, in_script, Some(start)));
    }

    Some(SearchQuery {
        asks,
        unfinished,
        terms: words.iter().flat_map(TypedWord::parts).cloned().collect(),
    })
}

/// The search for a query with no word to look for: the text as it was typed,
/// or `None` when it holds no symbol either.
fn plan_symbols(folded: &str) -> Option<SearchQuery> {
    let typed = search_keys(folded);
    let typed = typed.trim();
    typed
        .contains(|c| kind_of(c) == Kind::Symbol)
        .then(|| SearchQuery {
            asks: vec![ask_as_typed(&[typed.to_string()])],
            unfinished: Vec::new(),
            terms: vec![typed.to_string()],
        })
}

/// Asks for the notes that hold every one of `typed` ([`search_keys`]), each
/// with a symbol in it, as it was typed.
fn ask_as_typed(typed: &[String]) -> SearchAsk {
    let mut pieces = Vec::new();
    let mut holds = Vec::new();
    for text in typed {
        let telling = telling_pieces(text, false);
        // One piece can be the whole of the text, which then needs no reading.
        if !matches!(telling.as_slice(), [piece] if piece.len() == text.chars().count()) {
            holds.push(text.clone());
        }
        pieces.extend(telling);
    }
    SearchAsk {
        short: Some(Piece::expression_for(&pieces)),
        holds,
        ..SearchAsk::default()
    }
}

/// Asks the word table for the notes that hold every one of `words`.
fn ask_words(words: &[&TypedWord]) -> SearchAsk {
    SearchAsk {
        words: Some(words_expression(words)),
        ..SearchAsk::default()
    }
}

/// Asks for the notes named with `words` side by side ([`side_by_side`]). The
/// rest of the expression holds of every such note, and is there for the matches
/// it marks in the text.
fn ask_named(words: &[&TypedWord]) -> Option<SearchAsk> {
    let named = side_by_side(words)?;
    Some(SearchAsk {
        words: Some(format!("name : {named} AND ({})", words_expression(words))),
        ..SearchAsk::default()
    })
}

/// Asks for the words that stay as they were typed ([`TypedWord::is_whole`])
/// inside longer ones too, with the rest of `words` asked of the word table.
/// `None` when every word can be taken apart.
fn ask_whole_words(words: &[&TypedWord]) -> Option<SearchAsk> {
    let (whole, rest): (Vec<&TypedWord>, Vec<&TypedWord>) =
        words.iter().copied().partition(|word| word.is_whole());
    let typed: Vec<String> = whole.iter().map(|word| search_keys(&word.text)).collect();
    (!typed.is_empty()).then(|| SearchAsk {
        words: (!rest.is_empty()).then(|| words_expression(&rest)),
        ..ask_as_typed(&typed)
    })
}

/// What [`ask_named`] and [`side_by_side`] are to the word table, for a query in
/// the scripts of the folded one: the notes named with `words` as they were
/// typed, then the notes that hold them so. A trigram says neither where a word
/// ends nor what it stands beside, so the short table is asked for both.
fn ask_runs_side_by_side(words: &[&TypedWord]) -> Vec<SearchAsk> {
    let typed: Vec<&str> = words.iter().map(|word| word.text.as_str()).collect();
    let mut beside = Vec::new();
    read_pieces(&typed.join(" "), true, &mut beside);
    beside.retain(|piece| matches!(piece, Piece::Beside(..)));
    let Some(runs) = ask_runs(words, true, None).filter(|_| !beside.is_empty()) else {
        return Vec::new();
    };

    let inside = words
        .iter()
        .flat_map(|word| &word.runs)
        .flat_map(|run| telling_pieces(run, true));
    let named: Vec<Piece> = beside.iter().copied().chain(inside).collect();
    [
        Piece::name_expression_for(&named),
        Piece::expression_for(&beside),
    ]
    .map(|pieces| {
        let mut short = runs.short.clone().unwrap_or_default();
        push_word(&mut short, &pieces);
        SearchAsk {
            short: Some(short),
            ..runs.clone()
        }
    })
    .into()
}

/// Asks the notes the folded table holds for every run of `words`: that table
/// for a run of three characters or more, the short one for the rest and for
/// `start`, a last letter that only starts a word.
///
/// Two letters of an alphabet are found anywhere when the query is in one of
/// that table's scripts (`in_script`), as the rest of it is, and otherwise
/// where a word starts, as the word table finds them.
fn ask_runs(words: &[&TypedWord], in_script: bool, start: Option<Piece>) -> Option<SearchAsk> {
    let mut long = Vec::new();
    let mut short = Vec::new();
    for run in words.iter().flat_map(|word| word.parts()) {
        let keys: Vec<char> = run.chars().filter_map(search_key).collect();
        match *keys.as_slice() {
            [] => {}
            [only] if kind_of(only) == Kind::Alphabet => short.push(Piece::Start(only, None)),
            [only] => short.push(Piece::One(only)),
            [first, second] if in_script => short.push(Piece::Pair(first, second)),
            [first, second] => short.push(Piece::Start(first, Some(second))),
            _ => long.push(quoted(run)),
        }
    }
    let mut short = Piece::expression_for(&short);
    if let Some(start) = start {
        push_word(&mut short, &start.prefix_expression());
    }
    let folded = long.join(" AND ");
    (!folded.is_empty() || !short.is_empty()).then(|| SearchAsk {
        folded: Some(folded).filter(|folded| !folded.is_empty()),
        short: Some(short).filter(|short| !short.is_empty()),
        ..SearchAsk::default()
    })
}

/// A word of a query: what stands between two spaces, without the symbols at
/// its ends.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TypedWord {
    /// The word, folded and lowercased, with the symbols inside it.
    text: String,
    /// Its runs of letters and digits.
    runs: Vec<String>,
}

impl TypedWord {
    /// The word `text` holds, or `None` when it is all symbols.
    fn read(text: &str) -> Option<Self> {
        let runs: Vec<String> = text
            .split(|c| !is_run_char(c))
            .filter(|run| run.contains(is_word_char))
            .map(str::to_lowercase)
            .collect();
        (!runs.is_empty()).then(|| Self {
            text: text.trim_matches(|c| !is_run_char(c)).to_lowercase(),
            runs,
        })
    }

    /// Whether the word is only itself as it was typed, as `1.2.0` and `a/b`
    /// are: its runs on their own stand in most notes. A soft hyphen between two
    /// runs is not something to look for.
    fn is_whole(&self) -> bool {
        self.runs.len() > 1
            && (self.text.starts_with(char::is_numeric)
                || self.runs.iter().any(|run| is_one_letter(run)))
            && search_keys(&self.text).contains(|c| kind_of(c) == Kind::Symbol)
    }

    /// What a note has to hold of the word: the word itself when it stays
    /// whole, else each of its runs.
    fn parts(&self) -> &[String] {
        if self.is_whole() {
            std::slice::from_ref(&self.text)
        } else {
            &self.runs
        }
    }

    /// Whether the word is one letter or digit ([`is_one_letter`]).
    fn is_letter(&self) -> bool {
        matches!(self.runs.as_slice(), [run] if is_one_letter(run))
    }

    /// The word as the start of a longer one, when it is one letter of an
    /// alphabet. In the other scripts a letter is found inside a word already.
    fn start(&self) -> Option<Piece> {
        let letter = search_keys(&self.text).chars().next()?;
        (self.is_letter() && kind_of(letter) == Kind::Alphabet)
            .then_some(Piece::Start(letter, None))
    }
}

/// Whether `run` is one letter or digit ([`is_lone_letter`]).
fn is_one_letter(run: &str) -> bool {
    let mut letters = run.chars().filter(|&c| is_word_char(c));
    match (letters.next(), letters.next()) {
        (Some(only), None) => is_lone_letter(only),
        _ => false,
    }
}

/// The words of `folded`, a [`fold_for_search`]ed query.
///
/// Tokenization mirrors the FTS5 `unicode61` tokenizer closely enough for
/// query construction: runs of alphanumeric characters are tokens, every other
/// character is a separator. Han, kana, Hangul and Arabic put no space around
/// their punctuation, so a symbol beside one of their letters ends a word as a
/// space does.
fn typed_words(folded: &str) -> Vec<TypedWord> {
    let mut words = Vec::new();
    for text in folded.split(|c: char| c.is_whitespace() || c.is_control()) {
        let mut start = 0;
        let mut beside_script = false;
        let mut chars = text.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            let is_script = kind_of(c) == Kind::Script;
            let before_script = chars
                .peek()
                .is_some_and(|&(_, c)| kind_of(c) == Kind::Script);
            if !is_run_char(c) && (beside_script || before_script) {
                words.extend(TypedWord::read(&text[start..at]));
                start = at + c.len_utf8();
            }
            beside_script = is_script;
        }
        words.extend(TypedWord::read(&text[start..]));
    }
    words
}

/// Builds a `MATCH` expression for the word table from raw user input, or
/// `None` when it holds no word to look for ([`plan_search`]).
pub fn to_prefix_match(raw: &str) -> Option<String> {
    let words = typed_words(&fold_for_search(raw));
    if matches!(words.as_slice(), [only] if only.is_letter()) || words.is_empty() {
        return None;
    }
    Some(words_expression(&words.iter().collect::<Vec<_>>()))
}

/// The `MATCH` expression that finds the notes holding every one of `words`.
///
/// Each word becomes one quoted phrase, which keeps the runs of `1.2.0`
/// together and is immune to operator injection: inside the quotes there is
/// nothing but letters, digits and spaces. Its last run may go on in the note
/// (`"tok"*`), unless it is one letter, which starts a word in every note.
/// Phrases are joined by space (implicit AND), so `edit buf` requires both
/// prefixes to hit. The words [`side_by_side`] are asked for as well, which
/// ranks the notes that hold them so above the others.
fn words_expression(words: &[&TypedWord]) -> String {
    let each: Vec<String> = words.iter().map(|word| phrase(&word.runs)).collect();
    let mut expression = each.join(" ");
    if let Some(together) = side_by_side(words) {
        expression.push_str(" OR ");
        expression.push_str(&together);
    }
    expression
}

/// The phrase `words` are when they stand as they were typed, for a query with
/// one letter among its words. On its own such a letter says little: a long note
/// holds `chapter` and a `3` somewhere.
fn side_by_side(words: &[&TypedWord]) -> Option<String> {
    if words.len() < 2 || !words.iter().any(|word| word.is_letter()) {
        return None;
    }
    let runs: Vec<String> = words.iter().flat_map(|word| word.runs.clone()).collect();
    Some(phrase(&runs))
}

/// `runs` as one phrase of the word table, going on after the last one unless
/// that is one letter.
fn phrase(runs: &[String]) -> String {
    let goes_on = runs.last().is_some_and(|run| !is_one_letter(run));
    format!(
        "{}{}",
        quoted(&runs.join(" ")),
        if goes_on { "*" } else { "" }
    )
}

/// `text` as a string of an FTS5 expression.
fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "\"\""))
}

/// Something `files_short` can be asked for. It is made from a note and from a
/// query by the same function ([`read_pieces`]), so the two agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Piece {
    /// A character on its own.
    One(char),
    /// Two characters side by side.
    Pair(char, char),
    /// A symbol between two letters of an alphabet.
    Joined(char, char, char),
    /// The first two letters of a word of an alphabet, or its only one.
    Start(char, Option<char>),
    /// Two words side by side, one of them a single letter: the last letter of
    /// the first word and the first of the second, whatever stands between them.
    Beside(char, char),
}

impl Piece {
    const DIGITS: [u8; 16] = *b"0123456789abcdef";
    /// What a piece of the note's name starts with, where it is held as one.
    const OF_NAME: char = 'n';

    /// How many characters of a text the piece is.
    fn len(self) -> usize {
        match self {
            Self::One(_) | Self::Start(_, None) => 1,
            Self::Pair(..) | Self::Start(..) | Self::Beside(..) => 2,
            Self::Joined(..) => 3,
        }
    }

    /// Adds the word the table holds the piece as: the code point of each
    /// character in six hexadecimal digits, after a letter for the two kinds that
    /// say more than that the characters stand there. A tokenizer keeps letters
    /// and digits together and drops a symbol.
    fn push_to(self, out: &mut String) {
        let (kind, points) = match self {
            Self::One(c) => ("", [Some(c), None, None]),
            Self::Pair(first, second) => ("", [Some(first), Some(second), None]),
            Self::Joined(first, symbol, last) => ("", [Some(first), Some(symbol), Some(last)]),
            Self::Start(first, second) => ("w", [Some(first), second, None]),
            Self::Beside(last, first) => ("s", [Some(last), Some(first), None]),
        };
        out.push_str(kind);
        for c in points.into_iter().flatten() {
            let point = u32::from(c);
            for place in (0..6).rev() {
                let digit = (point >> (4 * place)) & 0xF;
                out.push(char::from(Self::DIGITS[digit as usize]));
            }
        }
    }

    /// The `MATCH` expression for the notes with a word that starts with the
    /// piece and may go on.
    fn prefix_expression(self) -> String {
        let mut piece = String::new();
        self.push_to(&mut piece);
        format!("\"{piece}\"*")
    }

    /// The `MATCH` expression for the notes that hold every one of `pieces`.
    fn expression_for(pieces: &[Self]) -> String {
        Self::expression(pieces, "")
    }

    /// The `MATCH` expression for the notes whose name holds every one of
    /// `pieces`, of those [`short_pieces`] marks the name's in.
    fn name_expression_for(pieces: &[Self]) -> String {
        Self::expression(pieces, Self::OF_NAME.encode_utf8(&mut [0; 4]))
    }

    fn expression(pieces: &[Self], mark: &str) -> String {
        let mut asked = HashSet::new();
        let mut expression = String::new();
        for piece in pieces.iter().filter(|piece| asked.insert(**piece)) {
            let mut word = format!("\"{mark}");
            piece.push_to(&mut word);
            word.push('"');
            push_word(&mut expression, &word);
        }
        expression
    }
}

fn push_word(out: &mut String, word: &str) {
    if !out.is_empty() {
        out.push(' ');
    }
    out.push_str(word);
}

/// The row `files_short` holds for a note, from its `name` and `content`, both
/// [`fold_for_search`]ed: what the word table and the folded one cannot find in
/// it, each piece once. Empty when there is nothing of the kind.
///
/// - Every symbol, and every pair of neighbours with a symbol in it. `C++` is
///   found by `c+` and `++`.
/// - Every symbol between two letters of an alphabet with both of them. `1.2.0` is
///   found by `1.2` and `2.0`, which far fewer notes hold than the pairs.
/// - The first two letters of every word of an alphabet, for a word of one or
///   two letters inside a run of another script and for a last letter that is
///   still being typed.
/// - For a note the folded table holds, every character of its scripts and
///   every pair of letters or digits, which are the runs too short for a
///   trigram; the words that stand beside a single letter; and every piece of
///   the name once more, marked as the name's.
pub fn short_pieces(name: &str, content: &str) -> String {
    let in_script = needs_folded_index(name) || needs_folded_index(content);
    let mut pieces = Vec::new();
    read_pieces(name, in_script, &mut pieces);
    let mut of_name = match in_script {
        true => pieces.clone(),
        false => Vec::new(),
    };
    read_pieces(content, in_script, &mut pieces);

    let mut row = String::with_capacity(pieces.len() * 14);
    for (mark, pieces) in [(None, &mut pieces), (Some(Piece::OF_NAME), &mut of_name)] {
        pieces.sort_unstable();
        pieces.dedup();
        for piece in pieces {
            if !row.is_empty() {
                row.push(' ');
            }
            row.extend(mark);
            piece.push_to(&mut row);
        }
    }
    row
}

/// Letters or digits of one kind side by side.
#[derive(Debug, Clone, Copy)]
struct Run {
    kind: Kind,
    first: char,
    second: Option<char>,
    last: char,
}

impl Run {
    fn is_lone_letter(&self) -> bool {
        self.second.is_none() && is_lone_letter(self.first)
    }
}

/// Adds the pieces of `folded` to `pieces`, repeats included. A piece never
/// crosses a line break.
fn read_pieces(folded: &str, in_script: bool, pieces: &mut Vec<Piece>) {
    let mut run: Option<Run> = None;
    let mut run_before: Option<Run> = None;
    let mut before: [Option<(char, Kind)>; 2] = [None; 2];
    for c in folded.chars().filter_map(search_key) {
        let kind = kind_of(c);
        match &mut run {
            Some(run) if run.kind == kind => {
                run.second.get_or_insert(c);
                run.last = c;
            }
            _ => {
                end_run(run.take(), &mut run_before, in_script, pieces);
                run = kind.is_letter().then_some(Run {
                    kind,
                    first: c,
                    second: None,
                    last: c,
                });
            }
        }
        if is_line_break(c) {
            run_before = None;
            before = [None; 2];
            continue;
        }
        if kind == Kind::Symbol || (in_script && kind == Kind::Script) {
            pieces.push(Piece::One(c));
        }
        if let Some((previous, was)) = before[0] {
            if kind == Kind::Symbol
                || was == Kind::Symbol
                || (in_script && kind.is_letter() && was.is_letter())
            {
                pieces.push(Piece::Pair(previous, c));
            }
            if let (Kind::Alphabet, Kind::Symbol, Some((first, Kind::Alphabet))) =
                (kind, was, before[1])
            {
                pieces.push(Piece::Joined(first, previous, c));
            }
        }
        before = [Some((c, kind)), before[0]];
    }
    end_run(run, &mut run_before, in_script, pieces);
}

/// Adds the pieces of a `run` that has ended, and keeps it for the one after it.
fn end_run(
    run: Option<Run>,
    run_before: &mut Option<Run>,
    in_script: bool,
    pieces: &mut Vec<Piece>,
) {
    let Some(run) = run else {
        return;
    };
    if run.kind == Kind::Alphabet {
        pieces.push(Piece::Start(run.first, run.second));
    }
    if let Some(before) = run_before.replace(run).filter(|_| in_script) {
        if before.is_lone_letter() || run.is_lone_letter() {
            pieces.push(Piece::Beside(before.last, run.first));
        }
    }
}

/// The pieces of `text` that tell the most of it, wherever it stands: a
/// character tells less than the pair it is in, and a pair less than the three
/// characters it is in. How a word starts is not one, because `text` can stand
/// inside a longer word.
fn telling_pieces(text: &str, in_script: bool) -> Vec<Piece> {
    let mut pieces = Vec::new();
    read_pieces(text, in_script, &mut pieces);
    let all = pieces.clone();
    pieces.retain(|&piece| {
        !all.iter().any(|&other| match (piece, other) {
            (Piece::One(c), Piece::Pair(x, y)) => c == x || c == y,
            (Piece::Pair(a, b), Piece::Joined(x, y, z)) => [(x, y), (y, z)].contains(&(a, b)),
            (Piece::Start(..) | Piece::Beside(..), _) => true,
            _ => false,
        })
    });
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(raw: &str) -> Vec<String> {
        search_terms(raw)
    }

    fn matched_text(hit: &SearchHit) -> Vec<String> {
        hit.snippet
            .iter()
            .filter(|s| s.matched)
            .map(|s| s.text.clone())
            .collect()
    }

    fn snippet_text(hit: &SearchHit) -> String {
        hit.snippet.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn search_terms_match_tokenizer_output() {
        assert_eq!(search_terms("RuSt Lang"), vec!["rust", "lang"]);
        assert_eq!(search_terms("a fn"), vec!["a", "fn"]);
        assert_eq!(search_terms("foo.bar v1.2"), vec!["foo", "bar", "v1.2"]);
        assert_eq!(search_terms("C++"), vec!["c++"]);
        assert!(search_terms("  ").is_empty());
        assert!(search_terms("a").is_empty());
    }

    /// `marked` with `[`, `]` and `~` standing for the open, close and cut
    /// marks.
    fn fragment(marked: &str) -> MarkedFragment {
        let bytes: Vec<u8> = marked
            .bytes()
            .map(|byte| match byte {
                b'[' => FRAGMENT_MATCH_OPEN,
                b']' => FRAGMENT_MATCH_CLOSE,
                b'~' => FRAGMENT_CUT,
                other => other,
            })
            .collect();
        MarkedFragment::read(&bytes)
    }

    #[test]
    fn a_fragment_reads_its_marks_out_of_the_text() {
        let read = fragment("a [rust] and [rusty] b");
        assert_eq!(read.text, "a rust and rusty b");
        assert_eq!(read.spans, vec![(2, 6), (11, 16)]);
        assert_eq!(read.first_match(), Some(2));
        assert!(!read.cut_before && !read.cut_after);
    }

    #[test]
    fn a_fragment_keeps_the_control_characters_a_note_holds() {
        let read = fragment("a \u{2}b\u{3} [c]\u{4} d\u{4}");
        assert_eq!(read.text, "a \u{2}b\u{3} c\u{4} d\u{4}");
        assert_eq!(read.spans, vec![(6, 7)]);
        assert!(!read.cut_before && !read.cut_after);
    }

    #[test]
    fn a_fragment_counts_its_offsets_in_characters() {
        let read = fragment("~é [café] ü~");
        assert_eq!(read.text, "é café ü");
        assert_eq!(read.spans, vec![(2, 6)]);
        assert!(read.cut_before && read.cut_after);
    }

    #[test]
    fn a_run_that_is_not_utf8_is_read_with_the_replacement_character() {
        let read =
            MarkedFragment::read(&[b'a', 0xC3, FRAGMENT_MATCH_OPEN, b'b', FRAGMENT_MATCH_CLOSE]);
        assert_eq!(read.text, "a\u{FFFD}b");
        assert_eq!(read.spans, vec![(2, 3)]);
    }

    #[test]
    fn a_fragment_knows_where_the_note_was_cut() {
        let read = fragment("~x [y] z~");
        assert_eq!(read.text, "x y z");
        assert!(read.cut_before);
        assert!(read.cut_after);
    }

    #[test]
    fn a_fragment_hit_shows_the_line_its_first_match_is_on() {
        let hit = fragment("first line\nthe [rerank] ceiling here\ntail").into_hit(
            "notes.md",
            Some(2),
            &terms("rerank"),
        );
        assert_eq!(hit.title, "notes.md");
        assert_eq!(hit.line, Some(2));
        assert_eq!(snippet_text(&hit), "the rerank ceiling here");
        assert_eq!(matched_text(&hit), vec!["rerank"]);
    }

    #[test]
    fn a_fragment_hit_highlights_the_whole_token_the_index_matched() {
        let hit = fragment("the [café] opens early").into_hit("a.md", Some(1), &terms("cafe"));
        assert_eq!(matched_text(&hit), vec!["café"]);
    }

    #[test]
    fn a_hit_shows_a_word_when_it_marks_more_than_single_letters() {
        let shows =
            |marked: &str, line| fragment(marked).into_hit("a.md", line, &[]).shows_a_word();
        assert!(shows("a [cafe\u{301}] and [d]", Some(1)));
        assert!(!shows("option [d] is out", Some(1)));
        assert!(!shows("nothing marked", None));
        assert!(!shows("the [word] stands nowhere", None));
    }

    #[test]
    fn a_fragment_hit_drops_a_windows_line_ending() {
        let hit = fragment("a\r\n[b]c\r\nd").into_hit("a.md", Some(2), &terms("b"));
        assert_eq!(snippet_text(&hit), "bc");
    }

    #[test]
    fn a_fragment_cut_mid_line_says_so() {
        let hit =
            fragment("~middle of [word] here\nnext line").into_hit("a.md", Some(4), &terms("word"));
        assert_eq!(hit.snippet.first().map(|s| s.text.as_str()), Some("…"));
        assert_eq!(snippet_text(&hit), "…middle of word here");
        let hit = fragment("start [word] goes on~").into_hit("a.md", Some(1), &terms("word"));
        assert_eq!(snippet_text(&hit), "start word goes on…");
    }

    #[test]
    fn a_fragment_hit_windows_a_long_line_around_the_match() {
        let long = format!("{} [needle] {}", "x".repeat(200), "y".repeat(200));
        let hit = fragment(&long).into_hit("a.md", Some(1), &terms("needle"));
        assert_eq!(hit.snippet.first().map(|s| s.text.as_str()), Some("…"));
        assert_eq!(hit.snippet.last().map(|s| s.text.as_str()), Some("…"));
        assert_eq!(matched_text(&hit), vec!["needle"]);
        let shown: usize = hit
            .snippet
            .iter()
            .filter(|s| s.text != "…")
            .map(|s| s.text.chars().count())
            .sum();
        assert!(shown <= SNIPPET_MAX_CHARS);
    }

    #[test]
    fn a_fragment_with_no_match_shows_its_first_line_then_the_title() {
        let hit = fragment("\n\nfirst words\nmore").into_hit("rust.md", None, &terms("rust"));
        assert_eq!(hit.line, None);
        assert_eq!(snippet_text(&hit), "first words");
        assert!(matched_text(&hit).is_empty());

        let hit = fragment("").into_hit("rust notes.md", None, &terms("rust"));
        assert_eq!(snippet_text(&hit), "rust notes.md");
        assert_eq!(matched_text(&hit), vec!["rust"]);
    }

    #[test]
    fn a_fragment_with_no_match_highlights_every_term_in_any_case() {
        let hit = fragment("A TOKEN here").into_hit("t.md", None, &terms("token"));
        assert_eq!(matched_text(&hit), vec!["TOKEN"]);
        let hit = fragment("rerank the ceiling").into_hit("t.md", None, &terms("rerank ceiling"));
        assert_eq!(matched_text(&hit), vec!["rerank", "ceiling"]);
        // "tok" and "token" overlap; the merged span highlights "token" once.
        let hit = fragment("a token here").into_hit("t.md", None, &terms("tok token"));
        assert_eq!(matched_text(&hit), vec!["token"]);
        let hit = fragment("\t   indented token").into_hit("t.md", None, &terms("token"));
        assert_eq!(snippet_text(&hit), "indented token");
    }

    #[test]
    fn a_fragment_with_no_match_windows_a_long_line_around_a_term() {
        let content = format!("{} token tail", "x".repeat(200));
        let hit = fragment(&content).into_hit("t.md", None, &terms("token"));
        let text = snippet_text(&hit);
        assert!(text.starts_with('…'), "{text}");
        assert!(text.contains("token"));
        assert!(text.chars().count() <= SNIPPET_MAX_CHARS + 2);
        assert_eq!(matched_text(&hit), vec!["token"]);
    }

    #[test]
    fn single_term_becomes_quoted_prefix() {
        assert_eq!(to_prefix_match("tok").as_deref(), Some("\"tok\"*"));
    }

    #[test]
    fn multiple_terms_join_with_space() {
        assert_eq!(
            to_prefix_match("edit buffer").as_deref(),
            Some("\"edit\"* \"buffer\"*"),
        );
    }

    #[test]
    fn lowercases_terms() {
        assert_eq!(to_prefix_match("RuSt").as_deref(), Some("\"rust\"*"));
    }

    #[test]
    fn empty_and_whitespace_yield_none() {
        assert_eq!(to_prefix_match(""), None);
        assert_eq!(to_prefix_match("   \t\n"), None);
    }

    #[test]
    fn one_character_words_are_whole_words_and_one_alone_asks_nothing() {
        assert_eq!(to_prefix_match("a"), None);
        assert_eq!(
            to_prefix_match("a b c").as_deref(),
            Some("\"a\" \"b\" \"c\" OR \"a b c\"")
        );
        assert_eq!(
            to_prefix_match("a fn").as_deref(),
            Some("\"a\" \"fn\"* OR \"a fn\"*")
        );
    }

    #[test]
    fn a_one_character_word_beside_another_is_asked_for() {
        assert_eq!(
            to_prefix_match("chapter 3").as_deref(),
            Some("\"chapter\"* \"3\" OR \"chapter 3\"")
        );
        assert_eq!(to_prefix_match("1.2.0").as_deref(), Some("\"1 2 0\""));
        assert!(plan_search("1.2.0").is_some());
        assert!(plan_search("✅").is_some());
        assert!(plan_search("C++").is_some());
        assert_eq!(plan_search("3"), None);
        assert_eq!(plan_search(" x "), None);
    }

    #[test]
    fn fts_operators_are_neutralized_not_executed() {
        // Column filters, NEAR, boolean operators, and quotes must be reduced
        // to plain prefix tokens, never reach MATCH as syntax.
        assert_eq!(
            to_prefix_match("title:secret").as_deref(),
            Some("\"title secret\"*"),
        );
        assert_eq!(
            to_prefix_match("big OR small").as_deref(),
            Some("\"big\"* \"or\"* \"small\"*"),
        );
        assert_eq!(
            to_prefix_match("\"quoted\"").as_deref(),
            Some("\"quoted\"*"),
        );
        assert_eq!(
            to_prefix_match("a* -b").as_deref(),
            Some("\"a\" \"b\" OR \"a b\""),
        );
        assert_eq!(
            to_prefix_match("end\" OR \"x\u{0}").as_deref(),
            Some("\"end\"* \"or\"* \"x\" OR \"end or x\""),
        );
    }

    #[test]
    fn punctuation_inside_a_word_keeps_its_runs_together() {
        assert_eq!(
            to_prefix_match("foo.bar_baz").as_deref(),
            Some("\"foo bar baz\"*"),
        );
    }

    #[test]
    fn unicode_alphanumerics_are_preserved() {
        assert_eq!(to_prefix_match("café").as_deref(), Some("\"café\"*"));
    }

    #[test]
    fn arabic_folds_to_its_letters() {
        assert_eq!(fold_for_search("مُلاحَظةٌ"), "ملاحظه");
        assert_eq!(fold_for_search("ملاحظة"), "ملاحظه");
        assert_eq!(fold_for_search("أحمد إلى آخر"), "احمد الي اخر");
        assert_eq!(fold_for_search("مـــرحبا"), "مرحبا");
        assert_eq!(fold_for_search("ٱلْقُرْآن"), "القران");
    }

    #[test]
    fn a_decomposed_spelling_folds_to_the_composed_one() {
        assert_eq!(fold_for_search("Cafe\u{301}"), "Caf\u{e9}");
        assert!(matches!(fold_for_search("plain"), Cow::Borrowed("plain")));
        assert!(matches!(fold_for_search("日本語"), Cow::Borrowed("日本語")));
    }

    #[test]
    fn arabic_and_cjk_mark_a_text_for_the_folded_index() {
        assert!(needs_folded_index("我喜欢写作"));
        assert!(needs_folded_index("see ملاحظة"));
        assert!(needs_folded_index("한국어"));
        assert!(!needs_folded_index("Émile café привет"));
    }

    /// The first ask of `raw`.
    fn first_ask(raw: &str) -> SearchAsk {
        plan_search(raw).expect("query").asks.swap_remove(0)
    }

    /// The expression for `pieces`, written the way the table holds them.
    fn short(pieces: &[Piece]) -> Option<String> {
        Some(Piece::expression_for(pieces))
    }

    #[test]
    fn a_query_with_or_without_harakat_is_one_query() {
        let with = plan_search("مُلاحَظةٌ").expect("query");
        let without = plan_search("ملاحظة").expect("query");
        assert_eq!(with, without);
        assert_eq!(
            with.asks,
            vec![SearchAsk {
                folded: Some("\"ملاحظه\"".to_string()),
                ..SearchAsk::default()
            }]
        );
        assert_eq!(with.terms, vec!["ملاحظه"]);
    }

    fn shown(text: &str, line: u32, raw: &str) -> Option<(String, Vec<String>)> {
        let fragment = MarkedFragment::from_folded_line(text, line, &terms(raw))?;
        let hit = fragment.into_hit("note.md", Some(line), &terms(raw));
        Some((snippet_text(&hit), matched_text(&hit)))
    }

    #[test]
    fn a_folded_line_is_shown_with_its_harakat_and_letters_as_written() {
        let text = "عنوان\nهذه مُلاحَظةٌ مهمة\r\nرسالة إلى أحمد\n";
        assert_eq!(
            shown(text, 2, "ملاحظة"),
            Some(("هذه مُلاحَظةٌ مهمة".to_string(), vec!["مُلاحَظةٌ".to_string()]))
        );
        assert_eq!(
            shown(text, 3, "الي احمد"),
            Some((
                "رسالة إلى أحمد".to_string(),
                vec!["إلى".to_string(), "أحمد".to_string()]
            ))
        );
        assert_eq!(
            shown("مـحمد وصل", 1, "محمد").map(|(_, matched)| matched),
            Some(vec!["مـحمد".to_string()])
        );
    }

    #[test]
    fn a_folded_line_marks_decomposed_and_accented_text_as_written() {
        let text = "Cafe\u{301} مع أحمد";
        assert_eq!(
            shown(text, 1, "café احمد").map(|(_, matched)| matched),
            Some(vec!["Cafe\u{301}".to_string(), "أحمد".to_string()])
        );
        assert_eq!(
            shown("갈 \u{1100}\u{1161}", 1, "가").map(|(_, matched)| matched),
            Some(vec!["\u{1100}\u{1161}".to_string()])
        );
    }

    #[test]
    fn a_folded_line_counts_a_character_outside_the_basic_plane_once() {
        let fragment =
            MarkedFragment::from_folded_line("我\u{20B9F}猫", 1, &terms("猫")).expect("fragment");
        assert_eq!(fragment.spans, vec![(2, 3)]);
        let fragment = MarkedFragment::from_folded_line("\u{20B9F}猫", 1, &terms("\u{20B9F}"))
            .expect("fragment");
        assert_eq!(fragment.spans, vec![(0, 1)]);
    }

    #[test]
    fn a_long_folded_line_keeps_only_the_stretch_a_snippet_shows() {
        let filler = "كَلِمَةٌ ".repeat(4_000);
        let text = format!("{filler}مُلاحَظةٌ {filler}");
        let fragment =
            MarkedFragment::from_folded_line(&text, 1, &terms("ملاحظة")).expect("fragment");
        assert!(fragment.text.chars().count() <= SNIPPET_MAX_CHARS);
        assert!(fragment.cut_before && fragment.cut_after);
        let hit = fragment.into_hit("note.md", Some(1), &terms("ملاحظة"));
        assert_eq!(matched_text(&hit), vec!["مُلاحَظةٌ"]);
        let segments = &hit.snippet;
        assert_eq!(segments.first().map(|s| s.text.as_str()), Some("…"));
        assert_eq!(segments.last().map(|s| s.text.as_str()), Some("…"));
    }

    #[test]
    fn a_folded_line_with_no_match_or_no_such_line_gives_nothing() {
        assert_eq!(
            MarkedFragment::from_folded_line("هذه ملاحظة", 1, &terms("رسالة")),
            None
        );
        assert_eq!(
            MarkedFragment::from_folded_line("هذه ملاحظة", 2, &terms("ملاحظة")),
            None
        );
        assert_eq!(
            MarkedFragment::from_folded_line("هذه ملاحظة", 0, &terms("ملاحظة")),
            None
        );
    }

    #[test]
    fn an_opening_is_the_first_line_with_something_on_it_as_written() {
        let opening = MarkedFragment::opening("\n  \n  نصٌّ قصير\nبعده\n");
        assert_eq!(opening.text, "نصٌّ قصير");
        let long = "ب".repeat(500);
        assert_eq!(
            MarkedFragment::opening(&long).text.chars().count(),
            SNIPPET_MAX_CHARS + 1
        );
    }

    #[test]
    fn a_one_character_cjk_word_is_a_short_run() {
        for word in ['猫', 'か', '집', '\u{20B9F}'] {
            let query = plan_search(&word.to_string()).expect("query");
            assert_eq!(
                query.asks,
                vec![SearchAsk {
                    short: short(&[Piece::One(word)]),
                    ..SearchAsk::default()
                }]
            );
        }
        assert_eq!(plan_search("x"), None);
        assert_eq!(plan_search("و"), None);
        assert_eq!(terms("猫 x"), vec!["猫", "x"]);
    }

    #[test]
    fn a_two_character_cjk_word_is_a_short_run() {
        let query = plan_search("写作").expect("query");
        assert_eq!(
            query.asks,
            vec![SearchAsk {
                short: short(&[Piece::Pair('写', '作')]),
                ..SearchAsk::default()
            }]
        );
        assert!(query.unfinished.is_empty());
    }

    #[test]
    fn a_mixed_query_asks_the_folded_index_for_every_run() {
        let query = plan_search("ملاحظة Plan 写作，AI").expect("query");
        assert_eq!(
            query.asks,
            vec![SearchAsk {
                folded: Some("\"ملاحظه\" AND \"plan\"".to_string()),
                short: short(&[Piece::Pair('写', '作'), Piece::Pair('a', 'i')]),
                ..SearchAsk::default()
            }]
        );
        assert_eq!(query.terms, vec!["ملاحظه", "plan", "写作", "ai"]);
    }

    #[test]
    fn a_latin_query_is_asked_of_the_word_index_then_of_the_notes_in_other_scripts() {
        let query = plan_search("Émile notes AI").expect("query");
        assert_eq!(
            query.asks,
            vec![
                SearchAsk {
                    words: Some("\"émile\"* \"notes\"* \"ai\"*".to_string()),
                    ..SearchAsk::default()
                },
                SearchAsk {
                    folded: Some("\"émile\" AND \"notes\"".to_string()),
                    short: short(&[Piece::Start('a', Some('i'))]),
                    ..SearchAsk::default()
                },
            ]
        );
        assert!(query.unfinished.is_empty());
    }

    #[test]
    fn a_last_letter_is_a_word_and_then_the_start_of_one() {
        let query = plan_search("plan b").expect("query");
        assert_eq!(
            query.asks,
            vec![
                SearchAsk {
                    words: Some(
                        "name : \"plan b\" AND (\"plan\"* \"b\" OR \"plan b\")".to_string()
                    ),
                    ..SearchAsk::default()
                },
                SearchAsk {
                    words: Some("\"plan\"* \"b\" OR \"plan b\"".to_string()),
                    ..SearchAsk::default()
                },
                SearchAsk {
                    folded: Some("\"plan\"".to_string()),
                    short: short(&[Piece::Start('b', None)]),
                    ..SearchAsk::default()
                },
            ]
        );
        let start = Some(Piece::Start('b', None).prefix_expression());
        assert_eq!(
            query.unfinished,
            vec![
                SearchAsk {
                    words: Some("\"plan\"*".to_string()),
                    short: start.clone(),
                    ..SearchAsk::default()
                },
                SearchAsk {
                    folded: Some("\"plan\"".to_string()),
                    short: start,
                    ..SearchAsk::default()
                },
            ]
        );
        for finished in ["plan b.", "plan b ", "b plan", "plan bu"] {
            assert!(
                plan_search(finished).expect("query").unfinished.is_empty(),
                "{finished}"
            );
        }
        assert_eq!(plan_search("写作 b").expect("query").unfinished.len(), 1);
        assert!(plan_search("ملاحظة و").expect("query").unfinished.is_empty());
    }

    #[test]
    fn a_word_that_stays_whole_is_looked_for_inside_longer_ones_too() {
        let query = plan_search("release 1.2.0").expect("query");
        assert_eq!(query.asks.len(), 3);
        assert_eq!(
            query.asks[1],
            SearchAsk {
                words: Some("\"release\"*".to_string()),
                short: short(&[Piece::Joined('1', '.', '2'), Piece::Joined('2', '.', '0'),]),
                holds: vec!["1.2.0".to_string()],
                ..SearchAsk::default()
            }
        );
        assert_eq!(
            query.asks[2].folded.as_deref(),
            Some("\"release\" AND \"1.2.0\"")
        );
        assert_eq!(query.terms, vec!["release", "1.2.0"]);

        for whole in ["10.15", "AT&T", "v1.2", "2026-01-02", "a::b"] {
            assert_eq!(first_ask(whole).holds, Vec::<String>::new());
            let asks = plan_search(whole).expect("query").asks;
            assert_eq!(asks[1].holds, vec![whole.to_lowercase()], "{whole}");
        }
        for (whole, piece) in [
            ("a/b", Piece::Joined('a', '/', 'b')),
            ("0.1", Piece::Joined('0', '.', '1')),
        ] {
            let asks = plan_search(whole).expect("query").asks;
            assert_eq!(asks[1].short, short(&[piece]), "{whole}");
            assert!(asks[1].holds.is_empty(), "one piece is all of {whole}");
        }
        for apart in ["node.js", "well-known", "src/main.rs", "#tag", "(word)"] {
            let asks = plan_search(apart).expect("query").asks;
            assert!(asks.iter().all(|ask| ask.holds.is_empty()), "{apart}");
        }
    }

    #[test]
    fn one_word_is_a_run_of_letters_and_digits() {
        for raw in ["rust", "café", "Cafe\u{301}", "v2", "写作"] {
            assert!(plan_search(raw).expect("query").is_one_word(), "{raw}");
        }
        for raw in ["two words", "foo.bar", "1.2.0", "C++", "✅"] {
            assert!(!plan_search(raw).expect("query").is_one_word(), "{raw}");
        }
    }

    #[test]
    fn a_query_with_no_word_is_asked_as_it_was_typed() {
        let query = plan_search(" ✅\u{fe0f} ").expect("query");
        assert_eq!(
            query.asks,
            vec![SearchAsk {
                short: short(&[Piece::One('✅')]),
                ..SearchAsk::default()
            }]
        );
        assert_eq!(query.terms, vec!["✅"]);

        let ask = first_ask("C++");
        assert_eq!(
            ask.short,
            short(&[Piece::Pair('c', '+'), Piece::Pair('+', '+')])
        );
        assert_eq!(ask.holds, vec!["c++"]);
        assert_eq!(first_ask("c#").holds, Vec::<String>::new());
        assert_eq!(first_ask("- [X]").holds, vec!["- [x]"]);
        assert_eq!(first_ask("🅰").short, short(&[Piece::One('🅰')]));
        for nothing in ["", "  ", "a", "3", "\u{fe0f}", "\u{200f}", "ـ"] {
            assert_eq!(plan_search(nothing), None, "{nothing:?}");
        }
    }

    /// The index answers an empty expression with an error.
    #[test]
    fn no_text_asks_an_empty_expression() {
        let odd = [
            "a", "1", "é", "写", "و", "✅", "+", "\"", "*", "-", "'", " ", "\u{0}", "\u{ad}",
            "\u{200b}", "\u{200d}", "\u{20d7}", "\u{fe0f}", "\u{301}", "\u{64e}",
        ];
        for first in odd {
            for second in odd {
                for third in odd {
                    let raw = format!("{first}{second}{third}");
                    let Some(query) = plan_search(&raw) else {
                        continue;
                    };
                    assert!(!query.asks.is_empty() && !query.terms.is_empty(), "{raw:?}");
                    for ask in query.asks.iter().chain(&query.unfinished) {
                        let parts = [&ask.words, &ask.folded, &ask.short];
                        assert!(
                            parts.iter().any(|part| part.is_some())
                                && parts.iter().all(|part| part.as_deref() != Some("")),
                            "{raw:?}: {ask:?}"
                        );
                    }
                }
            }
        }
    }

    /// The pieces of `text` as a note's row holds them.
    fn row(text: &str) -> Vec<String> {
        let row = short_pieces("", text);
        row.split_whitespace().map(str::to_string).collect()
    }

    fn written(pieces: &[Piece]) -> Vec<String> {
        let mut pieces = pieces.to_vec();
        pieces.sort_unstable();
        pieces
            .into_iter()
            .map(|piece| {
                let mut word = String::new();
                piece.push_to(&mut word);
                word
            })
            .collect()
    }

    fn of_name(pieces: &[Piece]) -> Vec<String> {
        let pieces = written(pieces).into_iter();
        pieces.map(|piece| format!("n{piece}")).collect()
    }

    #[test]
    fn a_latin_note_keeps_its_symbols_and_how_its_words_start() {
        assert_eq!(
            row("A Plán: C++\nx✅\u{fe0f}"),
            written(&[
                Piece::One('+'),
                Piece::One(':'),
                Piece::One('✅'),
                Piece::Pair('n', ':'),
                Piece::Pair(':', ' '),
                Piece::Pair('c', '+'),
                Piece::Pair('+', '+'),
                Piece::Pair('x', '✅'),
                Piece::Start('a', None),
                Piece::Start('p', Some('l')),
                Piece::Start('c', None),
                Piece::Start('x', None),
            ])
        );
        assert!(row(" \n\t").is_empty());
        assert_eq!(
            row("v1.2"),
            written(&[
                Piece::One('.'),
                Piece::Pair('1', '.'),
                Piece::Pair('.', '2'),
                Piece::Joined('1', '.', '2'),
                Piece::Start('v', Some('1')),
                Piece::Start('2', None),
            ])
        );
        for apart in ["1 .2", "1. 2", "1..2", "1.\n2", ".2"] {
            assert!(row(apart).iter().all(|piece| piece.len() < 18), "{apart}");
        }
    }

    #[test]
    fn a_note_in_a_folded_script_keeps_every_short_run() {
        assert_eq!(
            row("我用AI写\n作，"),
            written(&[
                Piece::One('我'),
                Piece::One('用'),
                Piece::One('写'),
                Piece::One('作'),
                Piece::One('，'),
                Piece::Pair('我', '用'),
                Piece::Pair('用', 'a'),
                Piece::Pair('a', 'i'),
                Piece::Pair('i', '写'),
                Piece::Pair('作', '，'),
                Piece::Start('a', Some('i')),
            ])
        );
        let named: Vec<String> = short_pieces("写", "ab")
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let mut pieces = written(&[
            Piece::One('写'),
            Piece::Pair('a', 'b'),
            Piece::Start('a', Some('b')),
        ]);
        pieces.extend(of_name(&[Piece::One('写')]));
        assert_eq!(named, pieces);
        assert_eq!(
            short_pieces("a b", "c").split_whitespace().count(),
            3,
            "the word table knows the name of a note with no such script"
        );
    }

    #[test]
    fn a_note_in_a_folded_script_keeps_what_stands_beside_a_single_letter() {
        let beside = |text: &str| -> Vec<String> {
            let row = row(&fold_for_search(text));
            let pieces = row.into_iter().filter(|piece| piece.starts_with('s'));
            pieces.collect()
        };
        for text in ["الفصل 3", "الفصل-3", "الفصل: (3)", "الفصل3", "الفَصل ـ 3"]
        {
            assert_eq!(beside(text), written(&[Piece::Beside('ل', '3')]), "{text}");
        }
        assert_eq!(
            beside("第 3 章"),
            written(&[Piece::Beside('第', '3'), Piece::Beside('3', '章')])
        );
        assert_eq!(beside("خطة ب"), written(&[Piece::Beside('ه', 'ب')]));
        for text in ["الفصل 30", "الفصل\n3", "我 用 AI 写", "محمد وأحمد"] {
            assert!(beside(text).is_empty(), "{text}");
        }
        assert!(row("chapter 3").iter().all(|piece| !piece.starts_with('s')));
    }

    #[test]
    fn a_query_asks_for_the_pieces_its_note_holds() {
        for (raw, note) in [
            ("C++", "使用C++开发"),
            ("1.2.0", "release V1.2.0"),
            ("AI 写作", "OpenAI写作"),
            ("ai", "用AI写"),
            ("- [ ]", "- [ ] open"),
            ("في", "ذهبتُ فِي الصباح"),
            ("عل ت", "عَلى ٹ ت"),
            ("ÉT 写", "写 e\u{301}té"),
            ("❤\u{fe0f}→", "❤→"),
            ("집", "우리 집"),
        ] {
            let held = row(&fold_for_search(note));
            let query = plan_search(raw).expect("query");
            // The asks before the last one put some of its notes first.
            let mut asked = query.asks.iter().filter_map(|ask| ask.short.as_deref());
            for piece in asked.next_back().expect(raw).split_whitespace() {
                let piece = piece.trim_matches('"');
                assert!(held.iter().any(|held| held == piece), "{raw}: {piece}");
            }
        }
    }

    /// Which of its asks the short table answers with the note, for a query whose
    /// asks it can tell apart.
    fn answers(raw: &str, name: &str, text: &str) -> Vec<bool> {
        let row = short_pieces(&fold_for_search(name), &fold_for_search(text));
        let held: HashSet<&str> = row.split_whitespace().collect();
        let asks = plan_search(raw).expect("query").asks;
        asks.iter()
            .map(|ask| {
                let asked = ask.short.as_deref().expect("an ask of the short table");
                let mut pieces = asked.split_whitespace();
                pieces.all(|piece| held.contains(piece.trim_matches('"')))
            })
            .collect()
    }

    #[test]
    fn a_query_with_a_single_letter_lists_the_notes_named_so_first_in_any_script() {
        let query = plan_search("الفصل 3").expect("query");
        assert_eq!(query.asks.len(), 3);
        for ask in &query.asks {
            assert_eq!(ask.folded.as_deref(), Some("\"الفصل\""));
            assert_eq!(ask.words, None);
        }
        assert_eq!(query.asks[2].short, short(&[Piece::Start('3', None)]));
        for plain in ["الفصل الثالث", "写作 计划", "写作 AI", "写作", "الفصل 30"]
        {
            assert_eq!(plan_search(plain).expect("query").asks.len(), 1, "{plain}");
        }

        let (named, beside, apart) = (
            vec![true, true, true],
            vec![false, true, true],
            vec![false, false, true],
        );
        for (raw, name, text, answered) in [
            ("الفصل 3", "الفصل 3.md", "", &named),
            ("الفصل 3", "1-الفَصل_3 نهاية.md", "", &named),
            ("الفصل 3", "الفصل 30.md", "بعد الفصل 3", &beside),
            ("الفصل 3", "الفصل 13.md", "# الفصل\n3", &apart),
            ("章节 3", "章节3.md", "", &named),
            ("章节 3", "季节 3.md", "章节 一", &beside),
            ("章节 3", "章节 31.md", "他们等到 3 点", &apart),
            ("第 3 章", "第3章 开始.md", "", &named),
            ("باب ٣", "باب ٣.md", "", &named),
            ("باب ٣", "باب ٣٠.md", "٣ مرات", &apart),
            ("خطة أ", "خطة أ.md", "", &named),
            ("خطة أ", "خطة أخرى.md", "", &apart),
        ] {
            assert_eq!(&answers(raw, name, text), answered, "{raw} in {name}");
        }
    }

    #[test]
    fn lines_end_where_the_editor_ends_them() {
        let text = "a\rb\r\nc\n\nd\u{2028}e\r";
        let lines: Vec<&str> = editor_lines(text).collect();
        assert_eq!(lines, vec!["a", "b", "c", "", "d\u{2028}e", ""]);
        assert_eq!(editor_lines("").collect::<Vec<_>>(), vec![""]);

        for (part, line) in [("a", 1), ("b", 2), ("c", 3), ("d", 5), ("e", 5)] {
            let at = text.find(part).expect("part");
            assert_eq!(line_at(text, at), line, "{part}");
        }
        assert_eq!(line_at(text, text.len()), 6);
        assert_eq!(line_at("", 0), 1);
    }

    #[test]
    fn a_hit_is_shown_on_the_line_with_the_most_of_its_words() {
        let line = |text: &str, words: &[&str]| {
            let words: Vec<String> = words.iter().map(|word| word.to_string()).collect();
            best_line(&fold_for_search(text), &words)
        };
        let text = "发email给我\n只有写作\r我用AI写作\r\nAI 写作";
        assert_eq!(line(text, &["ai", "写作"]), Some(3));
        assert_eq!(line(text, &["写作"]), Some(2));
        assert_eq!(
            line(text, &["ai"]),
            Some(3),
            "a word before the inside of one"
        );
        assert_eq!(line("发email给我", &["ai"]), Some(1));
        assert_eq!(line("page 30\n3 pages", &["3"]), Some(2));
        assert_eq!(line("v13\npage 30", &["3"]), Some(2));
        assert_eq!(line("v13", &["3"]), None, "a letter inside a word");
        assert_eq!(line("v1.2.0\n1.2.0", &["1.2.0"]), Some(2));
        assert_eq!(line("هذه\nمُلاحَظةٌ", &["ملاحظه"]), Some(2));
        assert_eq!(line("nothing", &["写作"]), None);
    }

    /// A single letter is on most lines, so it says little of where a search is
    /// answered.
    #[test]
    fn a_word_on_a_line_counts_above_any_single_letter() {
        let line = |text: &str, raw: &str| best_line(&fold_for_search(text), &terms(raw));
        assert_eq!(line("option d\nvitamin", "vitamin d"), Some(2));
        assert_eq!(line("3 أشياء\nالفصل الأول", "الفصل 3"), Some(2));
        assert_eq!(line("3 个苹果\n这个章节很长", "章节 3"), Some(2));
        assert_eq!(line("2 of b, c\nthe plan", "plan 2 b c"), Some(2));
        assert_eq!(line("vitamin\nvitamin or d", "vitamin d"), Some(2));
        assert_eq!(line("only d\nno d", "vitamin d"), None);
        assert_eq!(line("only b\na b", "a b"), Some(2));
        assert_eq!(line("preact webhooks\nReact", "react hooks"), Some(2));
    }

    #[test]
    fn words_side_by_side_on_a_line_count_above_the_same_words_apart() {
        let line = |text: &str, raw: &str| best_line(&fold_for_search(text), &terms(raw));
        assert_eq!(line("in chapter 1 were 3\nChapter 3", "chapter 3"), Some(2));
        assert_eq!(
            line("known as well\na well-known man", "well-known"),
            Some(2)
        );
        assert_eq!(line("inside an app\nan in-app note", "in-app"), Some(2));
        assert_eq!(line("3 في الفصل\nالفصل (3)", "الفصل 3"), Some(2));
    }

    #[test]
    fn a_long_line_is_shown_where_most_of_its_words_are() {
        let filler = "nothing of the kind ".repeat(20);
        let text = format!("vitamin c, {filler}option d, {filler}vitamin d daily {filler}");
        let fragment =
            MarkedFragment::from_folded_line(&text, 1, &terms("vitamin d")).expect("fragment");
        assert!(fragment.cut_before && fragment.cut_after);
        assert!(fragment.text.contains("vitamin d daily"), "{fragment:?}");

        // The same words in another paragraph, closer to each other.
        let text = format!("rust {filler}ownership\n{filler}ownership in rust");
        assert_eq!(best_line(&text, &terms("rust ownership")), Some(2));
        let text = format!("rust\nownership {filler}rust\nownership");
        assert_eq!(best_line(&text, &terms("rust ownership")), Some(2));
    }

    #[test]
    fn an_arabic_digit_is_a_number_as_any_other() {
        for (raw, digit) in [("باب ٣", '٣'), ("باب ۳", '۳'), ("باب 3", '3')] {
            let query = plan_search(raw).expect("query");
            let last = query.asks.last().expect("ask");
            assert_eq!(last.short, short(&[Piece::Start(digit, None)]), "{raw}");
            assert_eq!(plan_search(&digit.to_string()), None);
        }
        assert!(row("باب ١٣").contains(&written(&[Piece::Start('١', Some('٣'))])[0]));
        assert!(!row("باب ١٣ و٣٠").contains(&written(&[Piece::Start('٣', None)])[0]));
        assert_eq!(best_line("باب ١٣\nباب ٣", &terms("باب ٣")), Some(2));
    }

    #[test]
    fn a_term_is_marked_where_it_fits_best_on_its_line() {
        let marked = |line: &str, term: &str| {
            MarkedFragment::from_folded_line(line, 1, &[term.to_string()])
                .map(|fragment| fragment.spans)
        };
        assert_eq!(marked("email AI", "ai"), Some(vec![(6, 8)]));
        assert_eq!(marked("email", "ai"), Some(vec![(2, 4)]));
        assert_eq!(marked("3 of 30", "3"), Some(vec![(0, 1)]));
        assert_eq!(marked("budget", "b"), Some(vec![(0, 1)]));
        assert_eq!(marked("about", "b"), None);
        assert_eq!(marked("airplane plan", "plan"), Some(vec![(9, 13)]));
        assert_eq!(marked("使用c++开发", "c++"), Some(vec![(2, 5)]));
        assert_eq!(marked("❤\u{fe0f} x", "❤"), Some(vec![(0, 2)]));
    }

    #[test]
    fn text_is_held_as_it_was_typed_on_one_line() {
        assert!(holds_text("learn C++ and C#", "c++"));
        assert!(holds_text("- [X]\tdone", "- [x] d"));
        assert!(!holds_text("c + +", "c++"));
        assert!(!holds_text("1.\n2.0", "1.2.0"));
        assert!(!holds_text("", "c++"));
        assert!(!holds_text("++", "c++"));
    }

    /// The text is a note's own, in any spelling of its characters.
    #[test]
    fn text_is_held_whichever_way_it_was_written() {
        for (text, typed) in [
            ("cafe\u{301}+bar", "e+b"),
            ("и\u{306}+", "й+"),
            ("مُلاحَظة: أ+ب", "ه: ا+"),
            ("\u{1100}\u{1161}+x", "가+x"),
            ("❤\u{fe0f}→ x", "❤→ x"),
            ("a =\u{338} b", "a ≠ b"),
            ("a\u{37e}b", "a;b"),
            ("``\u{1fef}js", "```js"),
            ("ⒶⒷⒸ", "ⓐⓑⓒ"),
        ] {
            assert!(holds_text(text, typed), "{typed} in {text}");
            assert!(
                holds_text(&fold_for_search(text), typed),
                "{typed} in {text}, folded"
            );
        }
        assert!(!holds_text("и+", "й+"));
        assert!(!holds_text("a =\u{338} b", "a = b"));
        for symbol in [';', '`', '´', '·', '〈', '〉'] {
            let other = other_spelling(symbol).expect("another spelling");
            assert!(std::iter::once(other).nfc().eq([symbol]), "{symbol}");
        }
    }

    /// The bytes around a symbol are compared first. They have to say what the
    /// folded text says.
    #[test]
    fn text_held_is_text_the_folded_text_holds() {
        let parts = [
            "1", ".", "=", "e", "A", "E\u{301}", "\u{338}", "\u{301}", "\u{200d}", " ", "\n", "写",
            ";", "\u{37e}",
        ];
        let typed = ["1.1", "a=e", "e. 1", "1=", ".a", "写.1", "e;1", "=.="];
        for first in parts {
            for second in parts {
                for third in parts {
                    for fourth in parts {
                        let text = format!("{first}{second}{third}{fourth}");
                        let keys = search_keys(&fold_for_search(&text));
                        for typed in typed {
                            assert_eq!(
                                holds_text(&text, typed),
                                keys.contains(typed),
                                "{typed} in {text:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_found_fragment_marks_every_term() {
        let text = format!("我喜欢写作和写作{}", "字".repeat(200));
        let fragment =
            MarkedFragment::from_folded_line(&text, 1, &["写作".to_string()]).expect("fragment");
        assert_eq!(fragment.spans, vec![(3, 5), (6, 8)]);
        assert!(fragment.cut_after);
    }

    #[test]
    fn a_fragment_hit_ends_its_line_where_the_editor_does() {
        let hit = fragment("30%\r40% [bison]\rdone").into_hit("a.log", Some(2), &terms("bison"));
        assert_eq!(snippet_text(&hit), "40% bison");
        assert_eq!(MarkedFragment::opening("\r\rfirst\rsecond").text, "first");
    }

    fn snippet_str(segs: &[SnippetSegment]) -> String {
        segs.iter().map(|s| s.text.as_str()).collect()
    }

    fn snippet_matched(segs: &[SnippetSegment]) -> Vec<String> {
        segs.iter()
            .filter(|s| s.matched)
            .map(|s| s.text.clone())
            .collect()
    }

    #[test]
    fn content_snippet_highlights_literal_query() {
        let segs = content_snippet("let token = 1;", "token", 512);
        assert_eq!(snippet_str(&segs), "let token = 1;");
        assert_eq!(snippet_matched(&segs), vec!["token"]);
    }

    #[test]
    fn content_snippet_is_case_insensitive() {
        let segs = content_snippet("The TOKEN here", "token", 512);
        assert_eq!(snippet_matched(&segs), vec!["TOKEN"]);
    }

    #[test]
    fn content_snippet_elides_long_line_but_keeps_match() {
        let prefix = "x".repeat(2000);
        let line = format!("{prefix} NEEDLE tail");
        let segs = content_snippet(&line, "NEEDLE", 512);
        let text = snippet_str(&segs);
        assert!(text.starts_with('…'), "long line should lead with ellipsis");
        assert!(text.contains("NEEDLE"), "the match must never be dropped");
        assert!(
            text.len() <= 512 + "…".len() * 2,
            "snippet byte length {} exceeds cap",
            text.len()
        );
        assert_eq!(snippet_matched(&segs), vec!["NEEDLE"]);
    }

    #[test]
    fn content_snippet_truncates_long_line_without_match_window() {
        // Match near the front: no leading ellipsis, but a trailing one.
        let line = format!("NEEDLE {}", "y".repeat(2000));
        let segs = content_snippet(&line, "NEEDLE", 512);
        let text = snippet_str(&segs);
        assert!(!text.starts_with('…'));
        assert!(text.ends_with('…'));
        assert!(text.contains("NEEDLE"));
    }

    #[test]
    fn content_snippet_multibyte_never_splits_a_char() {
        // A line of multibyte chars with a match; truncation must land on a char
        // boundary (no panic, valid UTF-8).
        let line = format!("{} café done", "é".repeat(400));
        let segs = content_snippet(&line, "café", 64);
        let text = snippet_str(&segs);
        assert!(text.is_char_boundary(text.len()));
        assert!(text.len() <= 64 + "…".len() * 2);
    }
}
