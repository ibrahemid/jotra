//! A text `jotra rewrite` hands over goes past the system proxy when the model
//! is on this machine, and a hosted model the proxy does not reach is named.
//!
//! In a file of their own: the proxy variables are process-wide, and every
//! client reads them as it is built.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::LazyLock;

use jotra_ai::connection::build_client_for;
use jotra_ai::whole_reply::rewrite_hosted;
use jotra_core::config::{AiConfig, AiRewriteConfig};
use jotra_core::rewrite_order::{RewriteAnswer, RewriteOrder};
use tokio_util::sync::CancellationToken;

/// Every variable a client reads its proxy from, and the one that makes it
/// read none of them.
const PROXY_VARIABLES: [&str; 9] = [
    "ALL_PROXY",
    "all_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "NO_PROXY",
    "no_proxy",
    "REQUEST_METHOD",
];

/// Hands every connection to `answer` and returns the address it listens on.
fn listen(answer: fn(TcpStream)) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    std::thread::spawn(move || listener.incoming().flatten().for_each(answer));
    address
}

/// Reads one request to the end of its body and answers with a whole rewrite.
fn rewrite_one(mut stream: TcpStream) {
    let mut reader = BufReader::new(stream.try_clone().expect("the same connection"));
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).expect("a line of the head");
        let line = line.trim().to_ascii_lowercase();
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().expect("a length");
        }
        if line.is_empty() {
            break;
        }
    }
    reader
        .read_exact(&mut vec![0; length])
        .expect("the body of the request");
    let _ = stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
          data: {\"choices\":[{\"delta\":{\"content\":\"ONE\"}}]}\n\ndata: [DONE]\n\n",
    );
}

/// The system proxy of both tests, which hangs up on whatever is sent its way.
/// Each asks for it before it builds a client, so it is set once, before both.
static PROXY: LazyLock<SocketAddr> = LazyLock::new(|| {
    let proxy = listen(drop);
    for name in PROXY_VARIABLES {
        std::env::remove_var(name);
    }
    for name in ["HTTP_PROXY", "HTTPS_PROXY"] {
        std::env::set_var(name, format!("http://{proxy}"));
    }
    proxy
});

fn sent_to(base_url: &str) -> AiConfig {
    AiConfig {
        provider: "custom".to_string(),
        base_url: base_url.to_string(),
        model: "llama3".to_string(),
        rewrite: AiRewriteConfig { enabled: true },
        ..AiConfig::default()
    }
}

fn order() -> RewriteOrder {
    RewriteOrder {
        instruction: "shout".to_string(),
        text: "one".to_string(),
    }
}

#[tokio::test]
async fn a_text_for_a_model_on_this_machine_never_reaches_the_system_proxy() {
    LazyLock::force(&PROXY);
    let model = listen(rewrite_one);
    let base_url = format!("http://{model}/v1");
    let proxied = build_client_for(false).expect("client");
    assert!(
        proxied.get(&base_url).send().await.is_err(),
        "the proxy is not in use, so this test would pass without the fix"
    );

    let config = sent_to(&base_url);
    let answer = rewrite_hosted(&config, order(), &CancellationToken::new(), |_| None).await;
    assert_eq!(
        answer,
        RewriteAnswer::Rewritten {
            text: "ONE".to_string()
        }
    );
}

#[tokio::test]
async fn a_hosted_model_the_system_proxy_does_not_reach_is_named() {
    LazyLock::force(&PROXY);
    let config = AiConfig {
        consented_hosts: vec!["api.example.com".to_string()],
        ..sent_to("https://api.example.com/v1")
    };
    let key = |_: &str| Some("a-key".to_string());
    let answer = rewrite_hosted(&config, order(), &CancellationToken::new(), key).await;
    assert_eq!(
        answer,
        RewriteAnswer::refused("Could not reach api.example.com.")
    );
}
