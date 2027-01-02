//! Spell-check budgets (`docs/perf-budgets.md`). The timed tests are skipped
//! unless `JOTRA_PERF_GATE` is set; `scripts/perf-gate.sh` runs them in release,
//! one at a time.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use jotra_lint::{check, LintConfig};

const MEDIAN_SAMPLES: usize = 9;

const PROSE_TARGET_BYTES: usize = 100 * 1024;
const RECHECK_BUDGET: Duration = Duration::from_millis(75);

/// Invented words in one text: more than one check has searches for.
const INVENTED_WORDS: usize = 60;
/// The searches of the word list one check makes (`NGRAM_SEARCHES_PER_CHECK`
/// in `spelling.rs`).
const SEARCHES_PER_CHECK: usize = 32;
/// One per sample, for [`invented_words`]: the checker keeps its answers, so a
/// word checked before costs nothing.
const MIDDLES: [&str; MEDIAN_SAMPLES] = [
    "ano", "eri", "imu", "ola", "ute", "aki", "ebo", "idu", "osa",
];
const SEARCH_BUDGET: Duration = Duration::from_secs(12);

/// 100 KB of Markdown prose that holds every kind of mistake the checker
/// reports.
fn build_prose() -> String {
    let blocks: &[&str] = &[
        "# Notes from the planning meeting\n\n",
        "The quick brown fox jumps over the lazy dog. I recieve mail daily, and \
         a reply usually takes a day or two.\n\n",
        "We definately want the *second* draft before Friday, so please [read \
         the plan](https://example.com/plan) and write back with what you would \
         change.\n\n",
        "- Check the the numbers once more\n\
         - Send Hirsh the summary\n\
         - Book a room for the next meeting\n\n",
        "It was a error in the first version. The fix sits in `src/main.rs`, and \
         readers don;t have to restart anything to get it.\n\n",
        "> Nobody remembers why the old office kept  two calendars, but everyone \
         agrees that one of them was always wrong.\n\n",
        "The garden behind the house gets its light in the afternoon, when the \
         street fills with children on their way home from school.\n\n",
        "| Week | Owner | Result |\n\
         | --- | --- | --- |\n\
         | One | Rebecca | The report went out on time |\n\n",
    ];
    let mut prose = String::with_capacity(PROSE_TARGET_BYTES + 256);
    for block in blocks.iter().cycle() {
        if prose.len() >= PROSE_TARGET_BYTES {
            break;
        }
        prose.push_str(block);
    }
    prose
}

/// [`INVENTED_WORDS`] words with `middle` inside them. No edit turns one into an
/// English word, so each costs a search, and the search has an answer for each.
fn invented_words(middle: &str) -> Vec<String> {
    const STARTS: [&str; 10] = [
        "bral", "crem", "dron", "glor", "krast", "plen", "quast", "strem", "thral", "vrin",
    ];
    const ENDS: [&str; 6] = ["dren", "lath", "mond", "nust", "rint", "verm"];
    STARTS
        .iter()
        .flat_map(|start| ENDS.iter().map(move |end| format!("{start}{middle}{end}")))
        .collect()
}

/// Prints the median of `samples` and holds it to `budget`.
fn assert_median_within(what: &str, mut samples: Vec<Duration>, budget: Duration) {
    samples.sort_unstable();
    let median = samples[samples.len() / 2];
    println!(
        "{what}: median {median:.1?}, fastest {:.1?}, slowest {:.1?}",
        samples[0],
        samples[samples.len() - 1],
    );
    assert!(
        median < budget,
        "{what}: median {median:.1?} exceeds budget {budget:?}"
    );
}

#[test]
fn prose_is_at_least_100_kb() {
    assert!(build_prose().len() >= PROSE_TARGET_BYTES);
}

#[test]
fn fixtures_are_deterministic() {
    assert_eq!(build_prose(), build_prose());
    assert_eq!(invented_words(MIDDLES[0]), invented_words(MIDDLES[0]));
}

#[test]
fn no_invented_word_is_used_twice() {
    let words: HashSet<String> = MIDDLES.into_iter().flat_map(invented_words).collect();
    assert_eq!(words.len(), MEDIAN_SAMPLES * INVENTED_WORDS);
}

#[test]
fn second_check_of_100_kb_of_prose_budget() {
    if std::env::var("JOTRA_PERF_GATE").is_err() {
        return;
    }

    let config = LintConfig::default();
    let prose = build_prose();
    let first = check(&prose, &config);
    for kind in [
        "Spelling",
        "Repetition",
        "Formatting",
        "Typo",
        "Miscellaneous",
    ] {
        assert!(
            first.iter().any(|lint| lint.kind == kind),
            "the prose has no {kind} lint"
        );
    }

    let samples = (0..MEDIAN_SAMPLES)
        .map(|_| {
            let start = Instant::now();
            let lints = check(&prose, &config);
            let elapsed = start.elapsed();
            assert_eq!(lints, first);
            elapsed
        })
        .collect();
    assert_median_within("second check of 100 KB of prose", samples, RECHECK_BUDGET);
}

#[test]
fn check_that_spends_every_search_budget() {
    if std::env::var("JOTRA_PERF_GATE").is_err() {
        return;
    }

    let config = LintConfig::default();
    // The dictionary is parsed on first use, which is not what is timed.
    check("Ready.", &config);

    let samples = MIDDLES
        .into_iter()
        .map(|middle| {
            let text = invented_words(middle).join(" ");
            let start = Instant::now();
            let lints = check(&text, &config);
            let elapsed = start.elapsed();
            assert_eq!(
                lints.len(),
                SEARCHES_PER_CHECK,
                "a check flags one invented word per search"
            );
            elapsed
        })
        .collect();
    assert_median_within("check that spends every search", samples, SEARCH_BUDGET);
}
