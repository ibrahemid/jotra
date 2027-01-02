//! `jotra rewrite`: a text rewritten by the model chosen in the app.
//!
//! The command links no AI client and makes no network request. It hands the
//! text to the running app ([`crate::handoff::ask_rewrite`]), which holds it to
//! its own Rewrite switch, key and host consent, and prints what comes back in
//! the shape of what was handed over. None of the person's files is changed.

use std::io::IsTerminal;

use jotra_core::notes::host::{NoteHost, MAX_NOTE_BYTES};
use jotra_core::notes::line_ending::in_shape_of;
use jotra_core::rewrite_order::{RewriteAnswer, RewriteOrder};

use crate::handoff::{ask_rewrite, RewriteTimings};
use crate::host_verbs::{host_failure, open_host, read_permissions, resolve_file};
use crate::output::write_stderr;
use crate::verbs::{Context, Outcome};

/// What a usage error ends with.
const TRY: &str = "Try: jotra rewrite --instruction shorten Plan";

/// Rewrites the file `arg` names, or piped stdin with none, as `instruction`
/// says, and prints the result.
pub fn rewrite(arg: Option<&str>, instruction: &str, json: bool, ctx: &Context) -> Outcome {
    if instruction.trim().is_empty() {
        return Outcome::usage(format!("--instruction is empty. {TRY}"));
    }
    let text = match arg {
        Some(arg) => match file_text(arg, ctx) {
            Ok(text) => text,
            Err(outcome) => return outcome,
        },
        None => match &ctx.stdin {
            Some(text) => text.clone(),
            None => {
                return Outcome::usage(format!(
                    "rewrite reads a file or piped stdin, and neither was given. {TRY}"
                ))
            }
        },
    };
    if text.len() as u64 > MAX_NOTE_BYTES {
        return Outcome::failed(format!(
            "the text is {} bytes, past the {MAX_NOTE_BYTES} bytes these commands read",
            text.len()
        ));
    }
    let order = RewriteOrder {
        instruction: instruction.trim().to_string(),
        text,
    };
    let answer = ask_rewrite(&ctx.jotra_dir, &order, RewriteTimings::default(), || {
        write_stderr("jotra: waiting for the rewrite\n")
    });
    match answer {
        Ok(RewriteAnswer::Rewritten { text }) => {
            let text = in_shape_of(&order.text, &text);
            if json {
                return Outcome::ok(format!("{}\n", json_document(&text)));
            }
            Outcome::ok(for_stdout(text, std::io::stdout().is_terminal()))
        }
        Ok(RewriteAnswer::NotRewritten { reason }) => Outcome::failed(reason),
        Err(why) => Outcome::failed(why.to_string()),
    }
}

/// `text` as one JSON document, with every control character escaped. A JSON
/// writer leaves the delete character and U+0080 to U+009F as they are, and a
/// terminal acts on those too.
fn json_document(text: &str) -> String {
    let mut document = String::with_capacity(text.len());
    for character in serde_json::json!({ "text": text }).to_string().chars() {
        if character.is_control() {
            document.push_str(&format!("\\u{:04x}", u32::from(character)));
        } else {
            document.push(character);
        }
    }
    document
}

/// `text` as stdout takes it: a pipe or a file as it is, a terminal with its
/// last line ended and no control character but a tab and the line breaks.
///
/// A terminal acts on the others, and the words are a model's, which the text
/// it was given can steer.
fn for_stdout(text: String, is_terminal: bool) -> String {
    if !is_terminal {
        return text;
    }
    let mut shown = String::with_capacity(text.len() + 1);
    let mut rest = text.chars().peekable();
    while let Some(character) = rest.next() {
        let is_shown = match character {
            '\t' | '\n' => true,
            '\r' => rest.peek() == Some(&'\n'),
            other => !other.is_control(),
        };
        if is_shown {
            shown.push(character);
        }
    }
    if !shown.ends_with('\n') {
        shown.push('\n');
    }
    shown
}

fn file_text(arg: &str, ctx: &Context) -> Result<String, Outcome> {
    let file = resolve_file(arg, ctx).map_err(Outcome::failed)?;
    let host = open_host(ctx, read_permissions())?;
    host.read_note(&file.to_string_lossy())
        .map(|content| content.text)
        .map_err(|error| Outcome::failed(host_failure(&error, ctx)))
}

#[cfg(test)]
mod tests {
    use super::for_stdout;

    #[test]
    fn a_terminal_is_sent_no_control_character_but_tabs_and_line_breaks() {
        for (text, shown) in [
            ("a\u{1b}]52;c;eA==\u{7}b", "a]52;c;eA==b\n"),
            ("a\u{9b}31mb\u{7f}\n", "a31mb\n"),
            ("one\rtwo\r\r\nthree\0\n", "onetwo\r\nthree\n"),
            ("a\tb\r\n", "a\tb\r\n"),
            ("مرحبا\u{200f} abc\n", "مرحبا\u{200f} abc\n"),
        ] {
            assert_eq!(for_stdout(text.to_string(), true), shown, "{text:?}");
        }
    }

    #[test]
    fn a_pipe_or_a_file_gets_the_text_as_it_is() {
        for text in ["a\u{1b}]52;c;eA==\u{7}b", "no last break", "one\r\ntwo\r\n"] {
            assert_eq!(for_stdout(text.to_string(), false), text);
        }
    }
}
