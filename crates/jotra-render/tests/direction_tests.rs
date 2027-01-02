//! Which way the blocks of a rendered note read.

use jotra_render::{
    render_markdown_fragment, render_markdown_fragment_untrusted, render_markdown_fragment_with,
    EmbedBase, EmbedResolution, EmbedTarget, NoteEmbedResolver, WikilinkRender, WikilinkResolver,
};
use pulldown_cmark::{html, Options, Parser};

fn render(markdown: &str) -> String {
    render_markdown_fragment(markdown).html
}

#[test]
fn every_kind_of_block_takes_the_direction_of_its_words() {
    assert_eq!(render("نص عربي"), "<p dir=\"rtl\">نص عربي</p>\n");
    assert_eq!(render("## عنوان"), "<h2 dir=\"rtl\">عنوان</h2>\n");
    assert_eq!(
        render("- عنصر"),
        "<ul dir=\"rtl\">\n<li dir=\"rtl\">عنصر</li>\n</ul>\n"
    );
    assert_eq!(
        render("1. عنصر"),
        "<ol dir=\"rtl\">\n<li dir=\"rtl\">عنصر</li>\n</ol>\n"
    );
    assert_eq!(
        render("3. פריט"),
        "<ol dir=\"rtl\" start=\"3\">\n<li dir=\"rtl\">פריט</li>\n</ol>\n"
    );
    assert_eq!(
        render("> اقتباس"),
        "<blockquote dir=\"rtl\">\n<p dir=\"rtl\">اقتباس</p>\n</blockquote>\n"
    );
    assert!(render("| البند | Price |\n| --- | --- |\n| 1 | 2 |")
        .starts_with("<table dir=\"rtl\"><thead>"));
    assert!(render("نص[^1]\n\n[^1]: حاشية")
        .contains("<div dir=\"rtl\" class=\"footnote-definition\" id=\"1\">"));
}

#[test]
fn a_note_without_right_to_left_words_has_no_direction_in_it() {
    let note = "# Title\n\nText with `code`.\n\n- [x] one\n- 2\n\n> quote\n\n\
> [!note] Title\n> body\n\n| a | b |\n| - | - |\n| 1 | 2 |\n\n```\nكود\n```\n\n1. `كود`\n";
    assert!(!render(note).contains("dir="));
}

#[test]
fn the_direction_is_all_that_is_added() {
    let note =
        "# عنوان Title\n\nنص `code` و $x$ مع **bold**[^a].\n\n- [x] مهمة\n- item\n\n  فقرة\n\n\
2. ثان\n3. ثالث\n\n> اقتباس\n>\n> Quote\n\n| البند | الشرح |\n| :-- | --: |\n| أول | 25 |\n\n\
***\n\n<div>خام</div>\n\n[^a]: حاشية\n";
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_MATH;
    let mut plain = String::new();
    html::push_html(&mut plain, Parser::new_ext(note, options));
    let rendered = render(note);
    assert!(rendered.contains(" dir=\"rtl\"") && rendered.contains(" dir=\"ltr\""));
    assert_eq!(
        rendered
            .replace(" dir=\"rtl\"", "")
            .replace(" dir=\"ltr\"", ""),
        plain
    );
}

#[test]
fn a_task_box_and_a_callout_type_have_no_say() {
    assert!(render("- [x] مهمة").contains("<li dir=\"rtl\"><input"));
    for note in [
        "> [!note] ملاحظة",
        "> [!note]\n> نص الملاحظة",
        "> [!tip]- **مهم** now",
        "> [!note] `code` ملاحظة",
    ] {
        assert!(
            render(note).starts_with("<div dir=\"rtl\" class=\"jotra-callout\""),
            "{note}"
        );
    }
    assert!(!render("> [!ملاحظة] Title\n> body").contains("dir="));
    assert!(
        render("- عنصر\n\n  > [!note] Title").contains("<div dir=\"ltr\" class=\"jotra-callout\"")
    );
}

#[test]
fn code_a_formula_and_a_tag_have_no_say() {
    assert_eq!(
        render("`npm install` ثبّت الحزم"),
        "<p dir=\"rtl\"><code>npm install</code> ثبّت الحزم</p>\n"
    );
    assert!(render("$a - b$ هو الفرق").starts_with("<p dir=\"rtl\">"));
    assert!(render("<b class=\"x\">مهم</b> now").starts_with("<p dir=\"rtl\">"));
    assert!(render("![diagram](a.png) الصورة").starts_with("<p dir=\"rtl\">"));
    assert!(!render("`كود` is code").contains("dir="));
}

#[test]
fn a_block_without_words_goes_on_as_the_one_before_it() {
    assert!(render("مرحبا\n\n- 1\n- 2").contains("<ul dir=\"rtl\">\n<li dir=\"rtl\">1</li>"));
    assert!(
        render("مرحبا\n\n`npm install`").ends_with("<p dir=\"rtl\"><code>npm install</code></p>\n")
    );
    assert!(render("مرحبا\n\n```\ncode\n```\n\n25").ends_with("<p dir=\"rtl\">25</p>\n"));
    assert!(render("مرحبا\n\nHello\n\n- 1").ends_with("<p>Hello</p>\n<ul>\n<li>1</li>\n</ul>\n"));
}

#[test]
fn a_left_to_right_block_says_so_inside_a_right_to_left_one_only() {
    assert_eq!(
        render("- عنصر\n- Item"),
        "<ul dir=\"rtl\">\n<li dir=\"rtl\">عنصر</li>\n<li dir=\"ltr\">Item</li>\n</ul>\n"
    );
    assert_eq!(
        render("- Item\n- عنصر"),
        "<ul>\n<li>Item</li>\n<li dir=\"rtl\">عنصر</li>\n</ul>\n"
    );
    assert!(render("> اقتباس\n>\n> Quote").contains("<p dir=\"ltr\">Quote</p>"));
    assert!(render("مرحبا\n\nHello").ends_with("<p>Hello</p>\n"));
}

#[test]
fn a_reply_is_read_the_same_way() {
    let reply = render_markdown_fragment_untrusted(
        "افتح Settings ثم اختر Editor من فضلك.\n\n- عنصر\n\n<b>x</b>",
    )
    .html;
    assert!(reply.starts_with("<p dir=\"rtl\">افتح Settings"));
    assert!(reply.contains("<ul dir=\"rtl\">"));
}

struct Names;

impl WikilinkResolver for Names {
    fn resolve(&self, inner: &str) -> WikilinkRender {
        WikilinkRender {
            href: Some("note?a=1&b=2".to_string()),
            label: inner.to_string(),
            resolved: true,
        }
    }
}

#[test]
fn the_name_of_a_linked_note_counts_and_its_markup_does_not() {
    let with_links =
        |text: &str| render_markdown_fragment_with(text, None, Some(&Names), None).html;
    assert!(with_links("[[ملف]] Hello").starts_with("<p dir=\"rtl\"><a "));
    assert!(with_links("[[& « ملف]]").starts_with("<p dir=\"rtl\"><a "));
    assert!(with_links("[[25]] مرحبا").starts_with("<p dir=\"rtl\"><a "));
    assert!(!with_links("[[File]] مرحبا").contains("dir="));
}

struct Notes;

impl NoteEmbedResolver for Notes {
    fn resolve(&self, _target: &str, _depth: u8, _visited: &[&str]) -> EmbedResolution {
        EmbedResolution::Resolved {
            target: EmbedTarget {
                key: "other".to_string(),
                label: "Other".to_string(),
                href: None,
            },
            markdown: "Hello\n\nمرحبا".to_string(),
            base: None::<Box<dyn EmbedBase>>,
        }
    }
}

#[test]
fn an_embedded_note_starts_over() {
    let html =
        render_markdown_fragment_with("مرحبا\n\n![[Other]]\n\n25", None, None, Some(&Notes)).html;
    assert!(
        html.contains("<p>Hello</p>\n<p dir=\"rtl\">مرحبا</p>\n</section>"),
        "{html}"
    );
    assert!(html.ends_with("<p dir=\"rtl\">25</p>\n"), "{html}");
}

#[test]
fn a_deeply_nested_quote_is_read_once() {
    let note = format!("{}نص\n", "> ".repeat(3_000));
    let html = render(&note);
    assert_eq!(html.matches("<blockquote dir=\"rtl\">").count(), 3_000);
}
