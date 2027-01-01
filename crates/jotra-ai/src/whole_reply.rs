//! A rewrite's stream gathered into one answer, for a caller that takes the
//! whole text at once.

use jotra_core::rewrite_order::RewriteAnswer;

use crate::connection::StreamEvent;

/// Said when a stream stopped without saying it was done.
const STOPPED_EARLY: &str = "The rewrite stopped before it was finished.";

/// Said when the model answered with no text.
const NO_TEXT: &str = "The model sent no text back.";

/// The pieces of one stream, and how it ended.
#[derive(Default)]
pub struct WholeReply {
    text: String,
    is_done: bool,
    error: Option<String>,
}

impl WholeReply {
    /// Takes the next event of the stream.
    pub fn push(&mut self, event: StreamEvent) {
        match event {
            StreamEvent::Chunk(piece) => self.text.push_str(&piece),
            StreamEvent::Done => self.is_done = true,
            StreamEvent::Error(message) => self.error = Some(message),
        }
    }

    /// The answer: the text only when the stream said it was done. A reply cut
    /// short is a refusal, so half a text never stands in for the whole.
    pub fn into_answer(self) -> RewriteAnswer {
        let refused = |reason: &str| RewriteAnswer::NotRewritten {
            reason: reason.to_string(),
        };
        match self {
            Self {
                error: Some(message),
                ..
            } => refused(&message),
            Self { is_done: false, .. } => refused(STOPPED_EARLY),
            Self { text, .. } if text.trim().is_empty() => refused(NO_TEXT),
            Self { text, .. } => RewriteAnswer::Rewritten { text },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(events: Vec<StreamEvent>) -> RewriteAnswer {
        let mut reply = WholeReply::default();
        for event in events {
            reply.push(event);
        }
        reply.into_answer()
    }

    fn chunk(text: &str) -> StreamEvent {
        StreamEvent::Chunk(text.to_string())
    }

    fn refused(reason: &str) -> RewriteAnswer {
        RewriteAnswer::NotRewritten {
            reason: reason.to_string(),
        }
    }

    #[test]
    fn the_pieces_of_a_finished_stream_are_the_text() {
        assert_eq!(
            answer(vec![chunk("one "), chunk("two"), StreamEvent::Done]),
            RewriteAnswer::Rewritten {
                text: "one two".to_string()
            }
        );
    }

    #[test]
    fn a_stream_cut_short_or_failed_hands_back_no_text() {
        assert_eq!(answer(vec![chunk("half")]), refused(STOPPED_EARLY));
        assert_eq!(
            answer(vec![chunk("half"), StreamEvent::Error("No.".to_string())]),
            refused("No.")
        );
        assert_eq!(answer(vec![StreamEvent::Done]), refused(NO_TEXT));
    }
}
