//! Spelling against the bundled Hunspell dictionaries and the words Harper's
//! dictionary adds to them.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use spellbook::Dictionary;

use crate::rules::is_informal_laughter;
use crate::tokens::{is_latin_word, Token, TokenKind};
use crate::{Dialect, Finding, LintConfig};

/// The most suggestions a spelling lint carries.
const MAX_SUGGESTIONS: usize = 3;

/// The most words whose suggestions are remembered between calls. The cache
/// is emptied when it fills.
const CACHE_CAPACITY: usize = 10_000;

/// The most characters a word may have to be checked: twice the longest word of
/// the lists. The longest mistake a suggestion undoes is a missed space, and the
/// time a search takes grows faster than the word.
const MAX_WORD_CHARS: usize = 48;

/// The flag the `.aff` files declare as NOSUGGEST.
pub(crate) const NOSUGGEST_FLAG: char = '!';

type SuggestionCache = HashMap<(Dialect, String), Suggestions>;

static SUGGESTION_CACHE: OnceLock<Mutex<SuggestionCache>> = OnceLock::new();

const KIND: &str = "Spelling";

struct Bundled {
    cell: &'static OnceLock<Option<VariantDictionary>>,
    aff: &'static str,
    dic: &'static str,
    /// The variant's name in the headers of [`HARPER_WORDS`].
    tag: &'static str,
}

/// Words the dictionary of harper-core 2.11.0 accepts that the SCOWL
/// dictionary of a variant rejects, as entries of a `.dic` file. A bracketed
/// line names the variants the words after it belong to.
const HARPER_WORDS: &str = include_str!("../dictionaries/harper-words.txt");

/// The entries of [`HARPER_WORDS`] listed for `dialect`.
pub(crate) fn harper_entries(dialect: Dialect) -> impl Iterator<Item = &'static str> {
    let tag = bundled(dialect).tag;
    let mut listed = false;
    HARPER_WORDS.lines().filter(move |line| {
        if line.is_empty() || line.starts_with('#') {
            return false;
        }
        if let Some(tags) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            listed = tags.split(' ').any(|t| t == tag);
            return false;
        }
        listed
    })
}

static AMERICAN: OnceLock<Option<VariantDictionary>> = OnceLock::new();
static BRITISH: OnceLock<Option<VariantDictionary>> = OnceLock::new();
static CANADIAN: OnceLock<Option<VariantDictionary>> = OnceLock::new();
static AUSTRALIAN: OnceLock<Option<VariantDictionary>> = OnceLock::new();

fn bundled(dialect: Dialect) -> Bundled {
    match dialect {
        Dialect::American => Bundled {
            cell: &AMERICAN,
            aff: include_str!("../dictionaries/en_US.aff"),
            dic: include_str!("../dictionaries/en_US.dic"),
            tag: "US",
        },
        Dialect::British => Bundled {
            cell: &BRITISH,
            aff: include_str!("../dictionaries/en_GB-ise.aff"),
            dic: include_str!("../dictionaries/en_GB-ise.dic"),
            tag: "GB",
        },
        Dialect::Canadian => Bundled {
            cell: &CANADIAN,
            aff: include_str!("../dictionaries/en_CA.aff"),
            dic: include_str!("../dictionaries/en_CA.dic"),
            tag: "CA",
        },
        Dialect::Australian => Bundled {
            cell: &AUSTRALIAN,
            aff: include_str!("../dictionaries/en_AU.aff"),
            dic: include_str!("../dictionaries/en_AU.dic"),
            tag: "AU",
        },
    }
}

/// The words of one variant.
pub(crate) struct VariantDictionary {
    /// Every word that is spelled right.
    words: Dictionary,
    /// The words among them that are never suggested. spellbook heeds their
    /// flag in its ngram search alone.
    withheld: Dictionary,
}

impl VariantDictionary {
    /// True when `word` is spelled right.
    pub(crate) fn check(&self, word: &str) -> bool {
        self.words.check(word)
    }

    /// True when `candidate` is a withheld word, or a split word with one in it.
    fn withholds(&self, candidate: &str) -> bool {
        candidate
            .split([' ', '-'])
            .any(|word| self.withheld.check(word))
    }
}

/// True when the `.dic` entry `entry` is flagged NOSUGGEST.
fn is_withheld(entry: &str) -> bool {
    entry
        .split_once('/')
        .is_some_and(|(_, flags)| flags.contains(NOSUGGEST_FLAG))
}

/// The dictionary for `dialect` with its [`harper_entries`] added, parsed on
/// first use and kept for the life of the process. `None` only if the bundled
/// files fail to parse, which the crate's tests rule out for every dialect.
pub(crate) fn dictionary(dialect: Dialect) -> Option<&'static VariantDictionary> {
    let bundled = bundled(dialect);
    bundled
        .cell
        .get_or_init(|| {
            let mut words = Dictionary::new(bundled.aff, bundled.dic).ok()?;
            for entry in harper_entries(dialect) {
                words.add(entry).ok()?;
            }
            let withheld: Vec<&str> = bundled
                .dic
                .lines()
                .chain(harper_entries(dialect))
                .filter(|entry| is_withheld(entry))
                .collect();
            let withheld = format!("{}\n{}", withheld.len(), withheld.join("\n"));
            let withheld = Dictionary::new(bundled.aff, &withheld).ok()?;
            Some(VariantDictionary { words, withheld })
        })
        .as_ref()
}

/// The most ngram searches one [`crate::check`] call runs. Each costs tens of
/// milliseconds; a misspelling past the limit is left unreported by that call
/// and gets its suggestions when a later call reaches it.
pub(crate) const NGRAM_SEARCHES_PER_CHECK: usize = 32;

/// What the dictionary suggests for one word.
#[derive(Debug, Clone)]
pub(crate) struct Suggestions {
    /// The corrections to offer, most likely first.
    pub offered: Vec<String>,
    /// True when a withheld word was a candidate too, so the word may be a slip
    /// of that one.
    pub has_withheld: bool,
}

/// Corrections for `word`, most likely first. Edit-based candidates come
/// first: for a word written with a capital first letter, those of its
/// lowercase form, capitalised, ahead of its own, so `Teh` gets `The` as `teh`
/// gets `the`. Withheld words are dropped. The slow ngram search over the whole
/// word list runs only when nothing is left and `ngram_budget` allows, which it
/// then decrements. `None` when the search was needed but the budget was spent.
/// Results are remembered per dialect between calls.
pub(crate) fn suggestions_for(
    dictionary: &VariantDictionary,
    dialect: Dialect,
    word: &str,
    ngram_budget: &mut usize,
) -> Option<Suggestions> {
    let cache = SUGGESTION_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (dialect, word.to_owned());
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
    {
        return Some(hit.clone());
    }

    #[cfg(test)]
    crate::tests::searched_on_this_thread(word);

    let suggester = dictionary.words.suggester().with_ngram_suggestions(false);
    let mut offered = Vec::new();
    if is_capitalised(word) {
        let mut lowered = Vec::new();
        suggester.suggest(&word.to_lowercase(), &mut lowered);
        let mut own = Vec::new();
        suggester.suggest(word, &mut own);
        for candidate in lowered.iter().map(|c| capitalise_first(c)).chain(own) {
            if !offered.contains(&candidate) {
                offered.push(candidate);
            }
        }
    } else {
        suggester.suggest(word, &mut offered);
    }
    let candidates = offered.len();
    offered.retain(|candidate| !dictionary.withholds(candidate));
    let has_withheld = offered.len() < candidates;
    if offered.is_empty() {
        if *ngram_budget == 0 {
            return None;
        }
        *ngram_budget -= 1;
        // The edit step runs again inside this call.
        dictionary.words.suggest(word, &mut offered);
        offered.retain(|candidate| !dictionary.withholds(candidate));
    }
    let suggestions = Suggestions {
        offered,
        has_withheld,
    };

    let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if cache.len() >= CACHE_CAPACITY {
        cache.clear();
    }
    cache.insert(key, suggestions.clone());
    Some(suggestions)
}

/// True when a token carries an uppercase letter anywhere but the first
/// position: the shape of ALLCAPS acronyms (`API`) and camel or Pascal case
/// identifiers (`SolidJS`, `useSignal`) that spell check must not flag.
pub(crate) fn has_internal_uppercase(word: &str) -> bool {
    word.chars().skip(1).any(char::is_uppercase)
}

/// True when `word` starts with an uppercase letter and has no other.
fn is_capitalised(word: &str) -> bool {
    word.chars().next().is_some_and(char::is_uppercase) && !has_internal_uppercase(word)
}

/// `word` with its first character uppercased.
fn capitalise_first(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// `word` without a possessive ending, `'s` or `’s`.
fn without_possessive(word: &str) -> &str {
    for ending in ["'s", "\u{2019}s"] {
        if let Some(base) = word.strip_suffix(ending) {
            if !base.is_empty() {
                return base;
            }
        }
    }
    word
}

/// True when `word` is on the ignore list, matching the stored form
/// case-sensitively first, then case-insensitively. A possessive matches the
/// word it is formed from, either way round: `Ibra` on the list covers
/// `Ibra's`, and `Ibra's` covers `Ibra`.
pub(crate) fn is_ignored(word: &str, ignored: &[String]) -> bool {
    let base = without_possessive(word);
    if ignored
        .iter()
        .any(|w| w == word || without_possessive(w) == base)
    {
        return true;
    }
    let lower = word.to_lowercase();
    let lower_base = base.to_lowercase();
    ignored
        .iter()
        .any(|w| w.to_lowercase() == lower || without_possessive(w).to_lowercase() == lower_base)
}

/// True when `a` becomes `b` through exactly one edit: one character
/// substituted, inserted or deleted, or two adjacent characters swapped
/// (optimal string alignment distance 1).
pub(crate) fn is_one_edit_apart(a: &str, b: &str) -> bool {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a == b {
        return false;
    }
    if a.len() == b.len() {
        let diffs: Vec<usize> = (0..a.len()).filter(|&i| a[i] != b[i]).collect();
        return match diffs.as_slice() {
            [_] => true,
            [i, j] => *j == i + 1 && a[*i] == b[*j] && a[*j] == b[*i],
            _ => false,
        };
    }
    if a.len().abs_diff(b.len()) != 1 {
        return false;
    }
    let (short, long) = if a.len() < b.len() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    let prefix = short
        .iter()
        .zip(long.iter())
        .take_while(|(x, y)| x == y)
        .count();
    short[prefix..] == long[prefix + 1..]
}

/// Flags misspelled words among `tokens`, skipping any word whose range lies
/// inside one of `covered` (a mechanical lint already owns that text).
pub(crate) fn lint(
    text: &str,
    tokens: &[Token],
    config: &LintConfig,
    covered: &[(usize, usize)],
    out: &mut Vec<Finding>,
) {
    let Some(dictionary) = dictionary(config.dialect) else {
        return;
    };
    let mut ngram_budget = NGRAM_SEARCHES_PER_CHECK;
    for token in tokens {
        if token.kind != TokenKind::Word {
            continue;
        }
        let word = token.text(text);
        if !is_latin_word(word)
            || has_internal_uppercase(word)
            || word.chars().count() > MAX_WORD_CHARS
            || is_informal_laughter(word)
            || is_ignored(word, &config.ignored_words)
        {
            continue;
        }
        if covered
            .iter()
            .any(|&(from, to)| from <= token.start && token.end <= to)
        {
            continue;
        }
        if dictionary.check(word) {
            continue;
        }

        let Some(Suggestions {
            offered,
            has_withheld,
        }) = suggestions_for(dictionary, config.dialect, word, &mut ngram_budget)
        else {
            continue;
        };
        if offered.is_empty() {
            continue;
        }
        // A capitalised word the dictionary lacks is as likely a name as a slip,
        // and Fix all must not change a name.
        let confident = !is_capitalised(word)
            && !has_withheld
            && offered.len() == 1
            && is_one_edit_apart(word, &offered[0]);
        let suggestions: Vec<String> = offered.into_iter().take(MAX_SUGGESTIONS).collect();
        let message = if suggestions.len() == 1 {
            format!("Did you mean `{}`?", suggestions[0])
        } else {
            format!("Did you mean to spell `{word}` this way?")
        };
        out.push(Finding {
            start: token.start,
            end: token.end,
            kind: KIND,
            message,
            suggestions,
            confident,
        });
    }
}
