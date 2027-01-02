//! Fuzzy file-name ranking for workspace name search.
//!
//! Pure policy: given a query and a set of root-relative paths, decide
//! which paths the query matches as a subsequence and rank them. No I/O, no
//! walking — the caller supplies the candidate paths from the in-memory index.
//! Candidates are relative to their root so the folders above it are never
//! scored: a query must not reach a file through the letters of a home or
//! temp directory. A caller holding absolute keys ranks the relative path and
//! carries the key with it through [`rank_keyed_file_hits`].
//!
//! Scoring is a deterministic subsequence match. A query matches a path when its
//! characters appear in order somewhere in the path, both sides folded as the
//! text search folds them: in NFC and lowercase, Latin without its accents and
//! Arabic without its harakat and letter variants. A match inside the file name
//! is scored on the file name alone and earns a large bonus, so `app/cfg.rs`
//! beats `cfg/deep/other.rs` for `cfg`; only when the file name does not contain
//! the query is the whole path scored.
//! Within whichever text is scored, matches score higher when they are
//! consecutive or land on a word boundary (after `/`, `_`, `-`, `.`, or space)
//! and when they start the text. The letters of a query often stand in a name
//! in several ways, and the way that scores best counts, so `plan` is the word
//! in `Project plan.md`. Ties break toward the shorter path, then
//! lexicographically, so ranking is stable across runs and platforms.

use serde::{Deserialize, Serialize};

use crate::search::name_letters;

/// A ranked workspace file-name match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHit {
    /// How the caller identifies the file: the root-relative path it ranked
    /// (forward-slash separated), or the key it supplied alongside one.
    pub path: String,
    /// File name (the final path segment).
    pub name: String,
    /// Match score; higher ranks first.
    pub score: i32,
}

/// Bonus for a match character immediately following the previous match.
const CONSECUTIVE_BONUS: i32 = 20;
/// Bonus for a match at a word boundary (after a separator).
const BOUNDARY_BONUS: i32 = 10;
/// Bonus for a match at the very first character of the scored text.
const FIRST_CHAR_BONUS: i32 = 10;
/// Bonus added when the query matches within the file name.
const BASENAME_BONUS: i32 = 40;
/// Per-character penalty for a gap between matched characters.
const GAP_PENALTY: i32 = 1;
/// Penalty cap so a very long directory prefix cannot dominate the score.
const MAX_GAP_PENALTY: i32 = 20;
/// Penalty for a letter the name spells another way, such as `é` for `e` or `أ`
/// for `ا`, so a name spelled as it was typed comes first.
const SPELLING_PENALTY: i32 = 1;
/// The score of a match that does not exist, far below any that does.
const NO_MATCH: i32 = i32::MIN / 2;

fn is_separator(c: char) -> bool {
    matches!(c, '/' | '\\' | '_' | '-' | '.' | ' ')
}

/// A letter of a query or a name: as it is compared ([`name_letters`]), and as
/// it was spelled.
type Letter = (char, char);

/// Reads the letters of `text` into `letters`. Plain ASCII, which most names
/// are, has one spelling of each.
fn read_letters(text: &str, letters: &mut Vec<Letter>) {
    letters.clear();
    if text.is_ascii() {
        letters.extend(text.bytes().map(|byte| {
            let letter = char::from(byte.to_ascii_lowercase());
            (letter, letter)
        }));
    } else {
        letters.extend(name_letters(text));
    }
}

/// Scores paths against one query, reusing its buffers from path to path.
struct Scorer {
    query: Vec<Letter>,
    /// The letters of the text being scored.
    text: Vec<Letter>,
    /// The best score of the query's letters so far when the last of them
    /// stands on each letter of the text.
    ending_at: Vec<i32>,
    /// `ending_at` for one letter more, while it is filled.
    next: Vec<i32>,
}

impl Scorer {
    /// A scorer for `query`, or `None` for a query with no letter in it.
    fn new(query: &str) -> Option<Self> {
        let mut letters = Vec::new();
        read_letters(query, &mut letters);
        letters.retain(|(letter, _)| !letter.is_whitespace());
        (!letters.is_empty()).then(|| Self {
            query: letters,
            text: Vec::new(),
            ending_at: Vec::new(),
            next: Vec::new(),
        })
    }

    /// Scores `path`, or returns `None` when it does not hold the query.
    ///
    /// A file-name match is preferred: it is scored on the file name alone with
    /// a large bonus, so a name hit always outranks a directory-only hit.
    fn score(&mut self, path: &str) -> Option<i32> {
        if let Some(score) = self.best_match(basename(path)) {
            return Some(score + BASENAME_BONUS);
        }
        self.best_match(path)
    }

    /// The score of the best way the query's letters stand in `text` in order,
    /// or `None` when they do not.
    fn best_match(&mut self, text: &str) -> Option<i32> {
        read_letters(text, &mut self.text);
        let mut wanted = self.query.iter().map(|&(letter, _)| letter).peekable();
        for (letter, _) in &self.text {
            wanted.next_if_eq(letter);
        }
        if wanted.peek().is_some() {
            return None;
        }

        self.ending_at.clear();
        for (index, &(letter, typed)) in self.query.iter().enumerate() {
            // The best of the matches that leave a gap before this letter: with
            // what the gap costs so far taken off, and before any cost.
            let mut near = NO_MATCH;
            let mut far = NO_MATCH;
            self.next.clear();
            for (at, &(found, spelled)) in self.text.iter().enumerate() {
                if let Some(ended) = at.checked_sub(2).and_then(|end| self.ending_at.get(end)) {
                    near = near.max(*ended) - GAP_PENALTY;
                    far = far.max(*ended);
                }
                if found != letter {
                    self.next.push(NO_MATCH);
                    continue;
                }
                let before = match at.checked_sub(1).and_then(|end| self.ending_at.get(end)) {
                    _ if index == 0 => 0,
                    Some(ended) => (ended + CONSECUTIVE_BONUS)
                        .max(near)
                        .max(far - MAX_GAP_PENALTY),
                    None => NO_MATCH,
                };
                let spelling = if spelled == typed {
                    0
                } else {
                    SPELLING_PENALTY
                };
                self.next
                    .push(before + 1 + place_bonus(&self.text, at) - spelling);
            }
            std::mem::swap(&mut self.ending_at, &mut self.next);
        }
        self.ending_at.iter().copied().max()
    }
}

/// What a match on the letter at `at` of `text` earns for where it stands.
fn place_bonus(text: &[Letter], at: usize) -> i32 {
    match at.checked_sub(1) {
        None => FIRST_CHAR_BONUS + BOUNDARY_BONUS,
        Some(before) if is_separator(text[before].0) => BOUNDARY_BONUS,
        Some(_) => 0,
    }
}

/// Returns the byte-agnostic file-name segment of a forward/back-slash path.
fn basename(path: &str) -> &str {
    match path.rfind(['/', '\\']) {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

/// Scores `path` against `query` as a subsequence, or `None` when the query is
/// empty/blank or does not match. A path whose file-name segment also contains
/// the query as a subsequence earns an additional [`BASENAME_BONUS`].
pub fn subsequence_score(query: &str, path: &str) -> Option<i32> {
    Scorer::new(query)?.score(path)
}

/// Ranks `candidates` (`(path, name)` pairs) against `query`, returning the top
/// `limit` matches sorted by score descending, then shorter path, then path
/// lexicographically. An empty or blank query returns no matches. Candidates are
/// borrowed and only the matches returned allocate, so scanning a large index
/// does not clone its paths.
pub fn rank_file_hits<'a, I>(query: &str, candidates: I, limit: usize) -> Vec<FileHit>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    rank_keyed_file_hits(
        query,
        candidates
            .into_iter()
            .map(|(path, name)| (path, path, name)),
        limit,
    )
}

/// Ranks `candidates` (`(key, path, name)` triples) the way [`rank_file_hits`]
/// does, scoring and ordering on `path` while each hit carries `key` back.
///
/// For an index whose rows are keyed by absolute path: `path` is the file's
/// position inside the root, which is all a query may match, and `key` is what
/// the caller opens afterwards.
pub fn rank_keyed_file_hits<'a, I>(query: &str, candidates: I, limit: usize) -> Vec<FileHit>
where
    I: IntoIterator<Item = (&'a str, &'a str, &'a str)>,
{
    let Some(mut scorer) = Scorer::new(query) else {
        return Vec::new();
    };
    let mut matches: Vec<Match<'a>> = candidates
        .into_iter()
        .filter_map(|(key, path, name)| {
            let score = scorer.score(path)?;
            Some(Match {
                score,
                path,
                key,
                name,
            })
        })
        .collect();

    // A short query matches most of a large index, and only the hits returned
    // need an order.
    if matches.len() > limit {
        matches.select_nth_unstable_by(limit, Match::in_order);
        matches.truncate(limit);
    }
    matches.sort_unstable_by(Match::in_order);
    matches
        .into_iter()
        .map(|found| FileHit {
            path: found.key.to_string(),
            name: found.name.to_string(),
            score: found.score,
        })
        .collect()
}

/// A candidate the query matches.
struct Match<'a> {
    score: i32,
    path: &'a str,
    key: &'a str,
    name: &'a str,
}

impl Match<'_> {
    /// Best score first, then the shorter path, then path order.
    fn in_order(a: &Self, b: &Self) -> std::cmp::Ordering {
        b.score
            .cmp(&a.score)
            .then_with(|| a.path.len().cmp(&b.path.len()))
            .then_with(|| (a.path, a.key).cmp(&(b.path, b.key)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rank(query: &str, candidates: &[(&str, &str)], limit: usize) -> Vec<FileHit> {
        rank_file_hits(query, candidates.iter().copied(), limit)
    }

    #[test]
    fn empty_query_never_matches() {
        assert_eq!(subsequence_score("", "src/main.rs"), None);
        assert_eq!(subsequence_score("   ", "src/main.rs"), None);
    }

    #[test]
    fn non_subsequence_returns_none() {
        assert_eq!(subsequence_score("xyz", "src/main.rs"), None);
        // Out of order: `nm` is not a subsequence of "main".
        assert_eq!(subsequence_score("nm", "main"), None);
    }

    #[test]
    fn subsequence_matches_in_order() {
        assert!(subsequence_score("mn", "main.rs").is_some());
        assert!(subsequence_score("srcmain", "src/main.rs").is_some());
    }

    #[test]
    fn scoring_is_deterministic() {
        let a = subsequence_score("main", "src/main.rs");
        let b = subsequence_score("main", "src/main.rs");
        assert_eq!(a, b);
        assert!(a.is_some());
    }

    #[test]
    fn consecutive_beats_scattered() {
        let consecutive = subsequence_score("main", "main.rs").unwrap();
        let scattered = subsequence_score("main", "m_a_i_n.rs").unwrap();
        assert!(
            consecutive > scattered,
            "consecutive {consecutive} should beat scattered {scattered}"
        );
    }

    #[test]
    fn basename_match_outranks_directory_only_match() {
        // Both contain "cfg" as a subsequence, but only the first has it in the
        // file name.
        let in_name = subsequence_score("cfg", "app/cfg.rs").unwrap();
        let in_dir = subsequence_score("cfg", "cfg/deep/nested/other.rs").unwrap();
        assert!(
            in_name > in_dir,
            "name match {in_name} should beat dir match {in_dir}"
        );
    }

    #[test]
    fn word_boundary_scores_higher() {
        // Query "m" hitting the start of the "main" segment (after '/') should
        // beat hitting a mid-word 'm'.
        let boundary = subsequence_score("m", "a/main").unwrap();
        let midword = subsequence_score("m", "gamma").unwrap();
        assert!(boundary > midword);
    }

    #[test]
    fn ranking_orders_by_score_then_path() {
        let candidates = [
            ("src/main.rs", "main.rs"),
            ("main.rs", "main.rs"),
            ("lib/mango/notes.md", "notes.md"),
        ];
        let hits = rank("main", &candidates, 10);
        // "main.rs" (shorter, basename match) ranks above "src/main.rs".
        assert_eq!(hits[0].path, "main.rs");
        assert_eq!(hits[1].path, "src/main.rs");
        // "notes.md" does not contain "main" as a subsequence.
        assert!(hits.iter().all(|h| h.path != "lib/mango/notes.md"));
    }

    #[test]
    fn ranking_tie_breaks_shorter_then_lexicographic() {
        // Identical basename and query; scores tie, so length then lexical order
        // decides.
        let candidates = [
            ("zzz/app.rs", "app.rs"),
            ("aaa/app.rs", "app.rs"),
            ("app.rs", "app.rs"),
        ];
        let hits = rank("app", &candidates, 10);
        assert_eq!(hits[0].path, "app.rs");
        assert_eq!(hits[1].path, "aaa/app.rs");
        assert_eq!(hits[2].path, "zzz/app.rs");
    }

    #[test]
    fn ranking_respects_limit() {
        let paths: Vec<String> = (0..50).map(|i| format!("dir{i}/main.rs")).collect();
        let candidates: Vec<(&str, &str)> = paths.iter().map(|p| (p.as_str(), "main.rs")).collect();
        let hits = rank_file_hits("main", candidates, 5);
        assert_eq!(hits.len(), 5);
    }

    #[test]
    fn keyed_ranking_scores_the_relative_path_and_returns_the_key() {
        // The key holds "cloud" as a subsequence; the path inside the root does
        // not, so the note is no hit at all.
        let candidates = [
            ("/Users/claude/notes/here.md", "here.md", "here.md"),
            ("/Users/claude/notes/cloud.md", "cloud.md", "cloud.md"),
        ];
        let hits = rank_keyed_file_hits("cloud", candidates.iter().copied(), 10);
        assert_eq!(hits.len(), 1, "only the note named for the query matches");
        assert_eq!(hits[0].path, "/Users/claude/notes/cloud.md");
    }

    #[test]
    fn keyed_ranking_matches_a_folder_inside_the_root() {
        let candidates = [(
            "/Users/claude/notes/projects/alpha.md",
            "projects/alpha.md",
            "alpha.md",
        )];
        let hits = rank_keyed_file_hits("projalpha", candidates.iter().copied(), 10);
        assert_eq!(
            hits.len(),
            1,
            "a folder inside the root is part of the path"
        );
        assert_eq!(hits[0].path, "/Users/claude/notes/projects/alpha.md");
    }

    #[test]
    fn keyed_ranking_orders_by_the_relative_path_not_the_key() {
        // Equal scores: the shorter relative path wins even though its key is
        // the longer of the two.
        let candidates = [
            ("zzzzzzzzzz/app.rs", "app.rs", "app.rs"),
            ("a/deep/app.rs", "deep/app.rs", "app.rs"),
        ];
        let hits = rank_keyed_file_hits("app", candidates.iter().copied(), 10);
        assert_eq!(hits[0].path, "zzzzzzzzzz/app.rs");
    }

    #[test]
    fn ranking_empty_query_returns_nothing() {
        assert!(rank("", &[("main.rs", "main.rs")], 10).is_empty());
    }

    #[test]
    fn a_name_is_found_without_its_accents_or_hamza() {
        for (query, path) in [
            ("resume", "Résumé.md"),
            ("RÉSUMÉ", "resume.md"),
            ("resume", "Re\u{301}sume\u{301}.md"),
            ("resume", "cafés/Résumé.md"),
            ("cafes", "cafés/other.md"),
            ("احمد", "أحمد.md"),
            ("أحمد", "احمد.md"),
            ("ملاحظه", "مُلاحَظة.md"),
            ("موسي", "موسى.md"),
        ] {
            assert!(
                subsequence_score(query, path).is_some(),
                "{query} in {path}"
            );
        }
    }

    #[test]
    fn a_name_spelled_as_it_was_typed_comes_first() {
        let latin = [("Resume.md", "Resume.md"), ("Résumé.md", "Résumé.md")];
        assert_eq!(rank("résumé", &latin, 10)[0].path, "Résumé.md");
        assert_eq!(rank("resume", &latin, 10)[0].path, "Resume.md");

        let arabic = [("احمد.md", "احمد.md"), ("أحمد.md", "أحمد.md")];
        assert_eq!(rank("أحمد", &arabic, 10)[0].path, "أحمد.md");
        assert_eq!(rank("احمد", &arabic, 10)[0].path, "احمد.md");
    }

    #[test]
    fn a_word_of_a_name_comes_before_the_middle_of_one() {
        let names = [
            ("Airplane.md", "Airplane.md"),
            ("Project plan.md", "Project plan.md"),
            ("Plan.md", "Plan.md"),
        ];
        let ranked: Vec<String> = rank("plan", &names, 10)
            .into_iter()
            .map(|hit| hit.path)
            .collect();
        assert_eq!(ranked, vec!["Plan.md", "Project plan.md", "Airplane.md"]);
    }

    /// The first letter fits once and a later one twice: the second place is
    /// the word, the first is not.
    #[test]
    fn every_letter_is_taken_where_the_match_scores_best() {
        let twice = subsequence_score("xbar", "x abr bar.md").unwrap();
        let once = subsequence_score("xbar", "x ooo bar.md").unwrap();
        assert_eq!(twice, once);
    }

    #[test]
    fn accented_cyrillic_and_decomposed_names_fold_on_both_sides() {
        assert!(subsequence_score("émile", "Émile.md").is_some());
        assert!(subsequence_score("ÉMILE", "émile.md").is_some());
        assert!(subsequence_score("привет", "Привет.md").is_some());
        assert!(subsequence_score("café", "Cafe\u{301}.md").is_some());
        assert!(subsequence_score("cafe\u{301}", "Café.md").is_some());
        assert_eq!(
            subsequence_score("émile", "Émile.md"),
            subsequence_score("emile", "Emile.md")
        );
    }
}
