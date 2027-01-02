//! `jotra rewrite`: a text rewritten by the model chosen in the app.
//!
//! The command links no AI client and makes no network request. It hands the
//! text to the running app ([`crate::handoff::ask_rewrite`]), which holds it to
//! its own Rewrite switch, key and host consent, and prints what comes back.
//! No file is written.

use jotra_core::notes::host::{NoteHost, MAX_NOTE_BYTES};
use jotra_core::rewrite_order::{RewriteAnswer, RewriteOrder};

use crate::handoff::{ask_rewrite, RewriteTimings};
use crate::host_verbs::{host_failure, open_host, read_permissions, resolve_file};
use crate::verbs::{Context, Outcome};

/// Rewrites the file `arg` names, or piped stdin with none, as `instruction`
/// says, and prints the result.
pub fn rewrite(arg: Option<&str>, instruction: &str, json: bool, ctx: &Context) -> Outcome {
    if instruction.trim().is_empty() {
        return Outcome::usage("--instruction is empty".to_string());
    }
    let text = match arg {
        Some(arg) => match file_text(arg, ctx) {
            Ok(text) => text,
            Err(outcome) => return outcome,
        },
        None => match &ctx.stdin {
            Some(text) => text.clone(),
            None => {
                return Outcome::usage(
                    "rewrite reads a file or piped stdin, and neither was given".to_string(),
                )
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
    match ask_rewrite(&ctx.jotra_dir, &order, RewriteTimings::default()) {
        Ok(RewriteAnswer::Rewritten { text }) if json => {
            Outcome::ok(format!("{}\n", serde_json::json!({ "text": text })))
        }
        Ok(RewriteAnswer::Rewritten { mut text }) => {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            Outcome::ok(text)
        }
        Ok(RewriteAnswer::NotRewritten { reason }) => Outcome::failed(reason),
        Err(why) => Outcome::failed(why.to_string()),
    }
}

fn file_text(arg: &str, ctx: &Context) -> Result<String, Outcome> {
    let file = resolve_file(arg, ctx).map_err(Outcome::failed)?;
    let host = open_host(ctx, read_permissions())?;
    host.read_note(&file.to_string_lossy())
        .map(|content| content.text)
        .map_err(|error| Outcome::failed(host_failure(&error, ctx)))
}
