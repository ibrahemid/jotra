//! The shape of a rewrite `jotra rewrite` asks the running app for.
//!
//! The command makes no network request. It leaves a [`RewriteOrder`] for the
//! app, which checks its own Rewrite switch, model, key and host consent, makes
//! the request, and answers with a [`RewriteAnswer`]. The order and the answer
//! travel as files, and each side holds a file of its own that says it is still
//! there (`jotra_storage::rewrite_order`). No clock runs on the whole rewrite: a
//! long text and a slow model take as long as they take.

use serde::{Deserialize, Serialize};

/// The text to rewrite and what to do to it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewriteOrder {
    /// What to do to the text, in the person's words.
    pub instruction: String,
    /// The text.
    pub text: String,
}

impl std::fmt::Debug for RewriteOrder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RewriteOrder")
            .field("instruction_len", &self.instruction.len())
            .field("text_len", &self.text.len())
            .finish()
    }
}

/// What the app answers an order with.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RewriteAnswer {
    /// The whole rewritten text.
    Rewritten {
        /// The text.
        text: String,
    },
    /// Nothing was rewritten.
    NotRewritten {
        /// Why, as the app words it, holding no text of the order's.
        reason: String,
    },
}

impl RewriteAnswer {
    /// Nothing was rewritten, for `reason`.
    pub fn refused(reason: impl std::fmt::Display) -> Self {
        Self::NotRewritten {
            reason: reason.to_string(),
        }
    }
}

impl std::fmt::Debug for RewriteAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rewritten { text } => f
                .debug_struct("Rewritten")
                .field("text_len", &text.len())
                .finish(),
            Self::NotRewritten { reason } => f
                .debug_struct("NotRewritten")
                .field("reason", reason)
                .finish(),
        }
    }
}

/// Why no answer came. Each says what to do next, for a person at a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RewriteUnavailable {
    /// No app holds the data folder.
    #[error("Jotra is not running. Open it, then run this again")]
    NotRunning,
    /// The order could not be left for the app.
    #[error(
        "The text could not be written to Jotra's data folder. Check that the disk is not full, then run this again"
    )]
    NotSent,
    /// The app left the order where it was: one from before the command could
    /// ask for a rewrite, or one that is stuck. The command cannot tell them
    /// apart.
    #[error(
        "Jotra did not take the text. If it was just updated, restart it, then run this again"
    )]
    NotTaken,
    /// The app took the order and let go of it, or ended, with no answer left.
    #[error("No answer came back from Jotra. Run this again")]
    NoAnswer,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neither_debug_form_shows_the_text() {
        let order = RewriteOrder {
            instruction: "make it private".to_string(),
            text: "secret plan".to_string(),
        };
        let answer = RewriteAnswer::Rewritten {
            text: "secret plan".to_string(),
        };
        let shown = format!("{order:?} {answer:?}");
        assert!(!shown.contains("secret"), "{shown}");
        assert!(!shown.contains("private"), "{shown}");
    }

    #[test]
    fn every_reason_no_answer_came_says_what_to_do_next() {
        for why in [
            RewriteUnavailable::NotRunning,
            RewriteUnavailable::NotSent,
            RewriteUnavailable::NotTaken,
            RewriteUnavailable::NoAnswer,
        ] {
            let said = why.to_string();
            assert!(said.to_lowercase().contains("run this again"), "{said}");
        }
        let not_taken = RewriteUnavailable::NotTaken.to_string();
        assert!(not_taken.contains("restart"), "{not_taken}");
    }
}
