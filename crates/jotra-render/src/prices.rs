//! Dollar signs that stand in front of a price.
//!
//! The parser ends inline math at any `$` with a character in front of it, so
//! it reads a formula in `$5-$10`. In Jotra one with a digit behind it ends
//! none. The editor goes by the same rule (`mathSpanEnd` in
//! `src/editor/markdown-math.ts`), and `tests/fixtures/formulas.txt` holds both
//! to it.

use std::borrow::Cow;

use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};

/// How deep the braces of a formula nest. The parser stops telling them apart
/// at this depth too.
const DEEPEST_BRACES: usize = 25;

/// Whether `c` is a digit as prices have them: Latin, Arabic or Persian.
fn is_digit(c: char) -> bool {
    matches!(c, '0'..='9' | '\u{660}'..='\u{669}' | '\u{6f0}'..='\u{6f9}')
}

/// Whether the `$` at `at` has a digit behind it.
fn is_price(text: &str, at: usize) -> bool {
    text[at + 1..].starts_with(is_digit)
}

/// `text` with a backslash in front of each `$` of a block with prices that
/// neither opens nor closes a formula.
pub(crate) fn escape(text: &str, options: Options) -> Cow<'_, str> {
    let ends_math =
        |at: usize| at > 0 && is_price(text, at) && !text[..at].ends_with([' ', '\t', '\n', '\r']);
    if !options.contains(Options::ENABLE_MATH)
        || !text.match_indices('$').any(|(at, _)| ends_math(at))
    {
        return Cow::Borrowed(text);
    }
    let mut escaped = String::with_capacity(text.len() + 64);
    let mut done = 0;
    for at in plain_signs(text, options) {
        escaped.push_str(&text[done..at]);
        escaped.push('\\');
        done = at;
    }
    escaped.push_str(&text[done..]);
    Cow::Owned(escaped)
}

/// Every `$` that [`escape`] puts a backslash in front of, in order.
fn plain_signs(text: &str, options: Options) -> Vec<usize> {
    let mut found = Vec::new();
    // The signs in the words of the block being read, and where that ends.
    let mut signs = Vec::new();
    let mut end = 0;
    let mut is_verbatim = false;
    let parser = Parser::new_ext(text, options.difference(Options::ENABLE_MATH));
    for (event, range) in parser.into_offset_iter() {
        let (tag, is_start) = match &event {
            Event::Start(tag) => (Some(tag.to_end()), true),
            Event::End(tag) => (Some(*tag), false),
            _ => (None, false),
        };
        let is_in_block = match tag {
            Some(TagEnd::Link | TagEnd::Image) => {
                is_verbatim = is_start && is_named(&event);
                true
            }
            Some(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => true,
            Some(block) => {
                is_verbatim =
                    is_start && matches!(block, TagEnd::CodeBlock | TagEnd::MetadataBlock(_));
                false
            }
            None => event != Event::Rule,
        };
        if !is_in_block {
            settle(&text[..end], &mut signs, &mut found);
            continue;
        }
        end = end.max(range.end);
        if matches!(event, Event::Text(_)) && !is_verbatim {
            // Text behind a backslash starts with what that escapes.
            let from = range.start + usize::from(text[..range.start].ends_with('\\'));
            let inside = text[range.clone()].match_indices('$');
            signs.extend(
                inside
                    .map(|(at, _)| range.start + at)
                    .filter(|at| *at >= from),
            );
        }
    }
    settle(&text[..end], &mut signs, &mut found);
    found
}

/// Whether the words of a link or a picture are an address or the name of one,
/// which a backslash would change.
fn is_named(event: &Event<'_>) -> bool {
    let (Event::Start(Tag::Link { link_type, .. }) | Event::Start(Tag::Image { link_type, .. })) =
        event
    else {
        return false;
    };
    !matches!(
        link_type,
        LinkType::Inline | LinkType::Reference | LinkType::ReferenceUnknown
    )
}

/// Moves the signs that no formula of a block has to `found`. `text` ends with
/// the words of the block.
fn settle(text: &str, signs: &mut Vec<usize>, found: &mut Vec<usize>) {
    if signs.iter().any(|&at| is_price(text, at)) {
        let mut formula_to = 0;
        for &at in signs.iter() {
            if at < formula_to {
                continue;
            }
            match formula_end(text, at) {
                Some(end) => formula_to = end,
                None => found.push(at),
            }
        }
    }
    signs.clear();
}

/// Where the formula that the `$` at `start` opens ends, or `None` when it
/// opens none.
fn formula_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let is_space = |at: usize| matches!(bytes[at], b' ' | b'\t' | b'\n' | b'\r');
    let is_display = bytes.get(start + 1) == Some(&b'$');
    let from = start + if is_display { 2 } else { 1 };
    if from >= bytes.len() || (!is_display && is_space(from)) {
        return None;
    }
    let mut depth = 0;
    let mut at = from;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 1,
            b'{' if depth == DEEPEST_BRACES => return None,
            b'{' => depth += 1,
            b'}' if depth > 0 => depth -= 1,
            b'$' if depth == 0 && is_display => {
                let is_closed = at > from && bytes.get(at + 1) == Some(&b'$');
                return is_closed.then_some(at + 2);
            }
            b'$' if depth == 0 => {
                return (!is_space(at - 1) && !is_price(text, at)).then_some(at + 1);
            }
            _ => {}
        }
        at += 1;
    }
    None
}
