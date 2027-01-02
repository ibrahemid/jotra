//! Which way each block of a note reads, by the rule the editor sets its lines
//! with.
//!
//! A block takes its direction from its first word, and one without words goes
//! on in the direction of the block before it. A task box, a callout's type,
//! code, a formula and a picture's description are no words.

use std::cell::Cell;
use std::fmt;

use pulldown_cmark::{html, Event, Tag, TagEnd};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Ltr,
    Rtl,
}

impl Direction {
    fn attribute(self) -> &'static str {
        match self {
            Direction::Ltr => " dir=\"ltr\"",
            Direction::Rtl => " dir=\"rtl\"",
        }
    }
}

/// An end of a callout. Its markup is raw HTML among the events, which only
/// the pass that wrote it can tell from the user's own.
pub(crate) enum CalloutEdge {
    /// With the side of the first word of the title the user gave it.
    Opens(Option<Direction>),
    Closes,
}

/// True for a letter of a script that runs right to left. Unicode gives those
/// scripts blocks of their own.
fn is_right_to_left(letter: char) -> bool {
    matches!(letter,
        '\u{0590}'..='\u{08FF}'
        | '\u{FB1D}'..='\u{FDFF}'
        | '\u{FE70}'..='\u{FEFF}'
        | '\u{10800}'..='\u{10FFF}'
        | '\u{1E800}'..='\u{1EFFF}')
}

/// The side of the first letter in `text`, or `None` when it has none. The
/// three invisible marks stand for a letter of their side.
pub(crate) fn of_text(text: &str) -> Option<Direction> {
    text.chars().find_map(|c| match c {
        '\u{200E}' => Some(Direction::Ltr),
        '\u{200F}' | '\u{061C}' => Some(Direction::Rtl),
        letter if !letter.is_alphabetic() => None,
        letter if is_right_to_left(letter) => Some(Direction::Rtl),
        _ => Some(Direction::Ltr),
    })
}

/// The side of the first word a linked note's name shows between its tags. A
/// tag of the user's own is one event and shows nothing.
fn of_link_markup(markup: &str) -> Option<Direction> {
    let (_, rest) = markup.split_once('>')?;
    let (name, _) = rest.rsplit_once("</")?;
    let words = ["&amp;", "&lt;", "&gt;"]
        .iter()
        .fold(name.to_string(), |text, entity| text.replace(entity, " "));
    of_text(&words)
}

/// The side of the first word in a run of inline events.
pub(crate) fn of_inline(events: &[Event<'_>]) -> Option<Direction> {
    let mut in_picture = false;
    events.iter().find_map(|event| match event {
        Event::Start(Tag::Image { .. }) => {
            in_picture = true;
            None
        }
        Event::End(TagEnd::Image) => {
            in_picture = false;
            None
        }
        Event::Text(text) if !in_picture => of_text(text),
        Event::InlineHtml(markup) => of_link_markup(markup),
        _ => None,
    })
}

struct Block {
    at: usize,
    /// The block it stands in, by its place among the blocks.
    parent: Option<usize>,
    direction: Option<Direction>,
}

fn opens_block(tag: &Tag<'_>) -> bool {
    matches!(
        tag,
        Tag::Paragraph
            | Tag::Heading { .. }
            | Tag::BlockQuote(_)
            | Tag::List(_)
            | Tag::Item
            | Tag::Table(_)
            | Tag::FootnoteDefinition(_)
    )
}

fn closes_block(tag: &TagEnd) -> bool {
    matches!(
        tag,
        TagEnd::Paragraph
            | TagEnd::Heading(_)
            | TagEnd::BlockQuote(_)
            | TagEnd::List(_)
            | TagEnd::Item
            | TagEnd::Table
            | TagEnd::FootnoteDefinition
    )
}

/// The direction of every block that runs right to left, and of every one that
/// does not inside of those, by the index of the event that opens it. A page is
/// left to right where nothing says otherwise, so a note without right-to-left
/// words has none. `callouts` has the ends of each callout, by their index too.
pub(crate) fn of_blocks(
    events: &[Event<'_>],
    callouts: &[(usize, CalloutEdge)],
) -> Vec<(usize, Direction)> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    let mut previous = Direction::Ltr;
    let mut callouts = callouts.iter().peekable();
    // Nothing in a code block or in a picture's description is a word.
    let mut is_silent = false;
    for (at, event) in events.iter().enumerate() {
        let edge = callouts
            .next_if(|(index, _)| *index == at)
            .map(|(_, edge)| edge);
        let opens = match (event, edge) {
            (_, Some(CalloutEdge::Opens(_))) => true,
            (Event::Start(tag), _) => opens_block(tag),
            _ => false,
        };
        let closes = match (event, edge) {
            (_, Some(CalloutEdge::Closes)) => true,
            (Event::End(tag), _) => closes_block(tag),
            _ => false,
        };
        if opens {
            blocks.push(Block {
                at,
                parent: open.last().copied(),
                direction: None,
            });
            open.push(blocks.len() - 1);
        }
        match event {
            Event::Start(Tag::CodeBlock(_) | Tag::Image { .. }) => is_silent = true,
            Event::End(TagEnd::CodeBlock | TagEnd::Image) => is_silent = false,
            _ => {}
        }
        let word = match edge {
            Some(CalloutEdge::Opens(title)) => *title,
            _ if is_silent => None,
            _ => of_inline(std::slice::from_ref(event)),
        };
        if let Some(word) = word {
            // A block that has its direction is in none that still lacks one.
            for &block in open.iter().rev() {
                if blocks[block].direction.is_some() {
                    break;
                }
                blocks[block].direction = Some(word);
                previous = word;
            }
        }
        if closes {
            if let Some(block) = open.pop() {
                blocks[block].direction.get_or_insert(previous);
            }
        }
    }
    let is_rtl = |block: &Block| block.direction == Some(Direction::Rtl);
    blocks
        .iter()
        .filter(|block| is_rtl(block) || block.parent.is_some_and(|parent| is_rtl(&blocks[parent])))
        .filter_map(|block| block.direction.map(|direction| (block.at, direction)))
        .collect()
}

/// Writes `events` as HTML, with its direction on each block that has one in
/// `directions`.
pub(crate) fn push_html(
    html: &mut String,
    events: Vec<Event<'_>>,
    directions: &[(usize, Direction)],
) {
    let next = Cell::new(None);
    let mut coming = directions.iter().peekable();
    let events = events.into_iter().enumerate().map(|(index, event)| {
        next.set(
            coming
                .next_if(|(at, _)| *at == index)
                .map(|(_, direction)| *direction),
        );
        event
    });
    let writer = DirectedTags {
        html,
        next: &next,
        in_name: false,
    };
    // Writing to a `String` does not fail.
    let _ = html::write_html_fmt(writer, events);
}

/// Passes markup on, with the direction waiting in `next` put behind the name
/// of the first tag that comes. An event's markup is written before the next
/// event is asked for, so that tag is its own.
struct DirectedTags<'a> {
    html: &'a mut String,
    next: &'a Cell<Option<Direction>>,
    /// Whether the name of that tag goes on in what is written next.
    in_name: bool,
}

impl fmt::Write for DirectedTags<'_> {
    fn write_str(&mut self, markup: &str) -> fmt::Result {
        let name = match (self.next.get(), markup.find('<')) {
            (Some(_), _) if self.in_name => 0,
            (Some(_), Some(at)) => at + 1,
            _ => {
                self.html.push_str(markup);
                return Ok(());
            }
        };
        let name_end = markup[name..]
            .find(|c: char| !c.is_ascii_alphanumeric())
            .map(|length| name + length);
        self.in_name = name_end.is_none();
        let (before, after) = markup.split_at(name_end.unwrap_or(markup.len()));
        self.html.push_str(before);
        if name_end.is_some() {
            if let Some(direction) = self.next.take() {
                self.html.push_str(direction.attribute());
            }
        }
        self.html.push_str(after);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_letter_decides_past_numbers_and_signs() {
        assert_eq!(of_text("25. مرحبا Hello"), Some(Direction::Rtl));
        assert_eq!(of_text("« שלום »"), Some(Direction::Rtl));
        assert_eq!(of_text("(Hello) مرحبا"), Some(Direction::Ltr));
        assert_eq!(of_text("你好"), Some(Direction::Ltr));
        assert_eq!(of_text("25 - 12 = ١٣"), None);
        assert_eq!(of_text(""), None);
    }

    #[test]
    fn an_invisible_mark_stands_for_a_letter() {
        assert_eq!(of_text("\u{200F}Title"), Some(Direction::Rtl));
        assert_eq!(of_text("\u{061C}Title"), Some(Direction::Rtl));
        assert_eq!(of_text("\u{200E}عنوان"), Some(Direction::Ltr));
    }

    #[test]
    fn only_what_a_link_shows_is_read_from_its_markup() {
        let link = "<a class=\"jotra-wikilink\" href=\"x\">&amp; ملف</a>";
        assert_eq!(of_link_markup(link), Some(Direction::Rtl));
        assert_eq!(of_link_markup("<b class=\"x\">"), None);
        assert_eq!(of_link_markup("</a>"), None);
        assert_eq!(of_link_markup("<img alt=\"a>b\">"), None);
        assert_eq!(of_link_markup("<!-- a > b -->"), None);
    }
}
