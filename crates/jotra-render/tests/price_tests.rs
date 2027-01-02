//! What is a formula and what a price. The table in `fixtures/formulas.txt` is
//! read by `src/__tests__/editor/markdown-math.test.ts` too, so the editor and
//! the preview draw the same formulas.

use jotra_render::{
    render_markdown_fragment, render_markdown_fragment_untrusted, render_markdown_fragment_with,
};

const FORMULAS: &str = include_str!("fixtures/formulas.txt");

/// Each line of Markdown in the table, with the formulas listed under it.
fn cases() -> Vec<(&'static str, Vec<&'static str>)> {
    let mut cases: Vec<(&str, Vec<&str>)> = Vec::new();
    for line in FORMULAS.lines() {
        match line.strip_prefix("=> ") {
            Some(formula) => cases.last_mut().expect("a line above").1.push(formula),
            None => cases.push((line, Vec::new())),
        }
    }
    cases
}

/// The formulas of a page, in their dollar signs.
fn formulas(html: &str) -> Vec<String> {
    html.split("<span class=\"math math-")
        .skip(1)
        .map(|rest| {
            let (kind, rest) = rest.split_once("\">").expect("a class");
            let tex = &rest[..rest.find("</span>").expect("an end")];
            let sign = if kind == "display" { "$$" } else { "$" };
            format!("{sign}{tex}{sign}")
        })
        .collect()
}

/// The words of a page without its tags.
fn words(html: &str) -> String {
    let mut words = String::new();
    for (i, piece) in html.split('<').enumerate() {
        words.push_str(if i == 0 {
            piece
        } else {
            piece.split_once('>').expect("a tag").1
        });
    }
    words
}

#[test]
fn the_formulas_of_the_shared_table_are_the_ones_on_the_page() {
    let cases = cases();
    assert!(cases.len() > 15);
    for (markdown, expected) in cases {
        let page = render_markdown_fragment(markdown);
        assert_eq!(formulas(&page.html), expected, "{markdown}");
        assert_eq!(page.has_math, !expected.is_empty(), "{markdown}");
    }
}

#[test]
fn prices_read_as_they_are_written() {
    for (markdown, shown) in [
        (
            "It costs $5-$10, or US$5 and US$6.",
            "It costs $5-$10, or US$5 and US$6.",
        ),
        ("Run `a$1-b$2` for $5-$10", "Run a$1-b$2 for $5-$10"),
        ("\\$5-$10 and \\\\$5-$10", "$5-$10 and \\$5-$10"),
        (
            "a $5-$10\n\n    b$5-$10\n\n```\nc$5-$10\n```",
            "a $5-$10\nb$5-$10\n\nc$5-$10\n",
        ),
        (
            "| $5-$10 | x |\n|---|---|\n| $5-$6 | $7 |",
            "$5-$10x\n$5-$6$7\n",
        ),
        ("- US$5-$6\n  - US$7-$8", "\nUS$5-$6\n\nUS$7-$8\n\n\n"),
    ] {
        let html = render_markdown_fragment(markdown).html;
        assert_eq!(formulas(&html), Vec::<String>::new(), "{markdown}");
        assert_eq!(words(&html).trim_end(), shown.trim_end(), "{markdown}");
    }
}

#[test]
fn a_price_ends_with_its_own_block() {
    for (markdown, expected) in [
        ("US$5\n\n$x$ and $y$", &["$x$", "$y$"][..]),
        ("- US$5 a\n  - b$c$ d", &["$c$"]),
        ("- US$5\n  ***\n  b$c$ d", &["$c$"]),
        (
            "| US$5-$6 | $x$ |\n|---|---|\n| $7 | a$y$ |",
            &["$x$", "$y$"],
        ),
        ("> US$5-$6\n> and $x$", &["$x$"]),
    ] {
        let html = render_markdown_fragment(markdown).html;
        assert_eq!(formulas(&html), expected, "{markdown}");
    }
}

#[test]
fn an_address_with_a_dollar_sign_leads_where_it_did() {
    let html = render_markdown_fragment(
        "US$5-$6 <https://example.com/$5-$6> [a](b$5-$6.md \"c$5-$6\") [d$5]\n\n[d$5]: e$5-$6.md",
    )
    .html;
    for href in ["https://example.com/$5-$6", "b$5-$6.md", "e$5-$6.md"] {
        assert!(html.contains(&format!("href=\"{href}\"")), "{href}: {html}");
    }
    assert!(html.contains("title=\"c$5-$6\""), "{html}");
}

#[test]
fn a_picture_and_front_matter_with_prices_are_what_they_were() {
    let served = |reference: &str| Some(format!("note:{reference}"));
    let html = render_markdown_fragment_with(
        "---\nprice: US$5-$6\n---\n\nUS$5-$6 ![[a$5-$6.png]]",
        Some(&served),
        None,
        None,
    )
    .html;
    assert!(html.contains("note:a$5-$6.png"), "{html}");
    assert!(!html.contains("price"), "{html}");
}

#[test]
fn a_reply_has_no_formulas_and_keeps_its_prices() {
    let reply = render_markdown_fragment_untrusted("US$5-$10 and $x$");
    assert!(!reply.has_math);
    assert!(reply.html.contains("US$5-$10 and $x$"), "{}", reply.html);
}

#[test]
fn a_page_of_prices_and_open_braces_is_read_in_one_go() {
    for piece in ["US$5-", "${", "$5{", "a$1{}", "$5 `$"] {
        let text = format!("US$5-$6 {}", piece.repeat(50_000));
        let page = render_markdown_fragment(&text);
        assert!(page.html.len() > text.len());
    }
}
