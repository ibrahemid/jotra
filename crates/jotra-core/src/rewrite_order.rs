//! The shape of a rewrite `jotra rewrite` asks the running app for.
//!
//! The command makes no network request. It leaves a [`RewriteOrder`] for the
//! app, which checks its own Rewrite switch, model, key and host consent, makes
//! the request, and answers with a [`RewriteAnswer`]. The order and the answer
//! travel as files (`jotra_storage::rewrite_order`).

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How long the command waits for the rewritten text, and how long the app
/// works on one before it gives up.
pub const REWRITE_WAIT: Duration = Duration::from_secs(5 * 60);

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

/// Why no answer came.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RewriteUnavailable {
    /// No app holds the data folder.
    #[error("Jotra is not running. Open it, then run this again")]
    NotRunning,
    /// The order could not be left for the app.
    #[error("the text could not be handed to Jotra")]
    NotSent,
    /// The app did not take the order, or did not answer in time.
    #[error("Jotra did not answer, so nothing was rewritten")]
    Unanswered,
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
}
