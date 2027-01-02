//! A rewrite as one answer, for a caller that takes the whole text at once:
//! a stream gathered into it ([`WholeReply`]), and the order `jotra rewrite`
//! handed the app sent and gathered ([`rewrite_hosted`]).

use jotra_core::config::AiConfig;
use jotra_core::rewrite_order::{RewriteAnswer, RewriteOrder};
use tokio_util::sync::CancellationToken;

use crate::connection::{build_client_for, prepare_request, run_rewrite_stream, StreamEvent};

/// The rewrite an order asks for: the person's own instruction.
pub const ORDER_ACTION: &str = "custom";

/// Said when a stream stopped without saying it was done.
const STOPPED_EARLY: &str = "The rewrite stopped before it was finished. Try again.";

/// Said when the model ended the reply before the end of the text.
const CUT_OFF: &str = "The model stopped before the end of the text. Try a shorter text.";

/// Said when the model answered with no text.
const NO_TEXT: &str = "The model sent no text back. Try again.";

/// Rewrites `order` over the connection `config` names.
///
/// Held to what the window's Rewrite is held to ([`prepare_request`], which
/// `lookup_key` is handed on to), so a rewrite the settings do not allow is
/// refused with nothing sent. `cancel` ends the request wherever it is, and the
/// answer then stands for nothing.
pub async fn rewrite_hosted(
    config: &AiConfig,
    order: RewriteOrder,
    cancel: &CancellationToken,
    lookup_key: impl FnOnce(&str) -> Option<String>,
) -> RewriteAnswer {
    let RewriteOrder { instruction, text } = order;
    let prepared = match prepare_request(config, ORDER_ACTION, &text, Some(instruction), lookup_key)
    {
        Ok(prepared) => prepared,
        Err(error) => return RewriteAnswer::refused(error),
    };
    let client = match build_client_for(prepared.goes_direct()) {
        Ok(client) => client,
        Err(error) => return RewriteAnswer::refused(error),
    };
    let mut reply = WholeReply::default();
    run_rewrite_stream(&client, &prepared, cancel, |event| reply.push(event)).await;
    reply.into_answer()
}

/// How a stream that reached its end left the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Whole,
    CutOff,
}

/// The pieces of one stream, and how it ended.
#[derive(Default)]
pub struct WholeReply {
    text: String,
    end: Option<End>,
    error: Option<String>,
}

impl WholeReply {
    /// Takes the next event of the stream.
    pub fn push(&mut self, event: StreamEvent) {
        match event {
            StreamEvent::Chunk(piece) => self.text.push_str(&piece),
            StreamEvent::Done { truncated } => {
                self.end = Some(if truncated { End::CutOff } else { End::Whole });
            }
            StreamEvent::Error(message) => self.error = Some(message),
        }
    }

    /// The answer: the text only when the stream said it was done. A reply cut
    /// short is a refusal, so half a text never stands in for the whole.
    pub fn into_answer(self) -> RewriteAnswer {
        match self {
            Self {
                error: Some(message),
                ..
            } => RewriteAnswer::refused(message),
            Self { end: None, .. } => RewriteAnswer::refused(STOPPED_EARLY),
            Self {
                end: Some(End::CutOff),
                ..
            } => RewriteAnswer::refused(CUT_OFF),
            Self { text, .. } if text.trim().is_empty() => RewriteAnswer::refused(NO_TEXT),
            Self { text, .. } => RewriteAnswer::Rewritten { text },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use jotra_core::config::AiRewriteConfig;
    use jotra_core::polish::PolishError;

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

    fn whole() -> StreamEvent {
        StreamEvent::Done { truncated: false }
    }

    #[test]
    fn the_pieces_of_a_finished_stream_are_the_text() {
        assert_eq!(
            answer(vec![chunk("one "), chunk("two"), whole()]),
            RewriteAnswer::Rewritten {
                text: "one two".to_string()
            }
        );
    }

    #[test]
    fn a_stream_cut_short_or_failed_hands_back_no_text() {
        assert_eq!(
            answer(vec![chunk("half")]),
            RewriteAnswer::refused(STOPPED_EARLY)
        );
        assert_eq!(
            answer(vec![chunk("half"), StreamEvent::Error("No.".to_string())]),
            RewriteAnswer::refused("No.")
        );
        assert_eq!(
            answer(vec![chunk("half"), StreamEvent::Done { truncated: true }]),
            RewriteAnswer::refused(CUT_OFF)
        );
        assert_eq!(answer(vec![whole()]), RewriteAnswer::refused(NO_TEXT));
    }

    fn order() -> RewriteOrder {
        RewriteOrder {
            instruction: "shout".to_string(),
            text: "one two".to_string(),
        }
    }

    /// Settings that send a rewrite to `listener`.
    fn sent_to(listener: &TcpListener) -> AiConfig {
        let address = listener.local_addr().expect("address");
        AiConfig {
            provider: "custom".to_string(),
            base_url: format!("http://{address}/v1"),
            model: "llama3".to_string(),
            rewrite: AiRewriteConfig { enabled: true },
            ..AiConfig::default()
        }
    }

    fn rewrite(config: &AiConfig, cancel: &CancellationToken) -> RewriteAnswer {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a test runtime")
            .block_on(rewrite_hosted(config, order(), cancel, |_| None))
    }

    /// Reads one HTTP request to the end of its body.
    fn read_request(stream: &mut impl Read) -> String {
        let mut bytes = Vec::new();
        let mut piece = [0u8; 4096];
        loop {
            let request = String::from_utf8_lossy(&bytes).into_owned();
            let is_whole = request.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                head.lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, length)| length.trim().parse().ok())
                    .is_some_and(|length: usize| body.len() >= length)
            });
            if is_whole {
                return request;
            }
            let read = stream.read(&mut piece).expect("read");
            assert!(read > 0, "the request ended early: {request}");
            bytes.extend_from_slice(&piece[..read]);
        }
    }

    #[test]
    fn an_order_is_sent_whole_and_the_reply_is_the_answer() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let config = sent_to(&listener);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("a request");
            let request = read_request(&mut stream);
            let reply = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                Connection: close\r\n\r\n\
                data: {\"choices\":[{\"delta\":{\"content\":\"ONE \"}}]}\n\n\
                data: {\"choices\":[{\"delta\":{\"content\":\"TWO\"}}]}\n\n\
                data: [DONE]\n\n";
            stream.write_all(reply.as_bytes()).expect("write");
            request
        });
        assert_eq!(
            rewrite(&config, &CancellationToken::new()),
            RewriteAnswer::Rewritten {
                text: "ONE TWO".to_string()
            }
        );
        let request = server.join().expect("server");
        assert!(request.contains("shout"), "{request}");
        assert!(request.contains("one two"), "{request}");
    }

    #[test]
    fn a_rewrite_the_settings_do_not_allow_or_nobody_waits_for_sends_nothing() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let allowed = sent_to(&listener);
        let off = AiConfig {
            rewrite: AiRewriteConfig { enabled: false },
            ..allowed.clone()
        };
        assert_eq!(
            rewrite(&off, &CancellationToken::new()),
            RewriteAnswer::refused(PolishError::Disabled)
        );

        let ended = CancellationToken::new();
        ended.cancel();
        rewrite(&allowed, &ended);
        assert!(listener.accept().is_err(), "a request was sent");
    }
}
