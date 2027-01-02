//! A request to this machine goes past the system proxy, its text and its key
//! with it.
//!
//! One test in a file of its own: the proxy variables are process-wide, and
//! every client reads them as it is built.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jotra_ai::connection::{
    build_client_for, prepare_catalog, prepare_check, prepare_request, run_rewrite_stream,
    StreamEvent,
};
use jotra_ai::transcription::{prepare_transcription, transcribe};
use jotra_core::config::AiConfig;
use jotra_core::dictation::{DictationConfig, DictationEngine, DictationProvider};
use tokio_util::sync::CancellationToken;

const KEY: &str = "ZZ-local-key";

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

/// An HTTP server on this machine that keeps what it is sent.
struct Listener {
    address: String,
    received: Arc<Mutex<Vec<String>>>,
}

impl Listener {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address").to_string();
        let received = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&received);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                answer(stream, &record);
            }
        });
        Self { address, received }
    }

    /// Everything received since the last call, one entry a connection.
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.received.lock().expect("received"))
    }
}

fn answer(mut stream: TcpStream, record: &Mutex<Vec<String>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let request = read_request(&stream);
    let path = request.split_whitespace().nth(1).unwrap_or_default();
    let body = if path.ends_with("/models") {
        "{\"data\":[{\"id\":\"a-model\"}]}"
    } else if path.ends_with("/audio/transcriptions") {
        "{\"text\":\"hello\"}"
    } else {
        "data: {\"choices\":[{\"delta\":{\"content\":\"fixed\"}}]}\n\ndata: [DONE]\n\n"
    };
    record.lock().expect("received").push(request);
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// The whole request: its head, and the body its length names.
fn read_request(stream: &TcpStream) -> String {
    let mut reader = BufReader::new(stream);
    let mut request = String::new();
    let mut length = 0;
    loop {
        let start = request.len();
        if reader.read_line(&mut request).unwrap_or(0) == 0 {
            return request;
        }
        let line = request[start..].trim().to_ascii_lowercase();
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap_or(0);
        }
        if line.is_empty() {
            break;
        }
    }
    let mut body = vec![0; length];
    let _ = reader.read_exact(&mut body);
    request.push_str(&String::from_utf8_lossy(&body));
    request
}

fn connection(provider: &str, base_url: &str) -> AiConfig {
    let mut cfg = AiConfig {
        provider: provider.to_string(),
        base_url: base_url.to_string(),
        model: "a-model".to_string(),
        ..AiConfig::default()
    };
    cfg.rewrite.enabled = true;
    cfg
}

#[tokio::test]
async fn nothing_sent_to_this_machine_reaches_the_system_proxy() {
    let proxy = Listener::start();
    let server = Listener::start();
    for name in PROXY_VARIABLES {
        std::env::remove_var(name);
    }
    std::env::set_var("HTTP_PROXY", format!("http://{}", proxy.address));
    let base_url = format!("http://{}/v1", server.address);

    // What the variable does to a request that is not sent direct, loopback
    // address or not.
    let proxied = build_client_for(false).expect("client");
    let _ = proxied.get(format!("{base_url}/models")).send().await;
    assert_eq!(proxy.take().len(), 1, "the proxy is in use");
    assert!(server.take().is_empty());

    let _ = prepare_check(&connection("jan", ""), |_| Some(KEY.to_string()))
        .run()
        .await;
    assert_eq!(proxy.take(), Vec::<String>::new(), "a check of Jan");

    let typed = connection("custom", &base_url);
    let status = prepare_check(&typed, |_| None).run().await;
    assert_eq!(status.kind, "ok");
    let catalog = prepare_catalog(&typed, |_| None).read().await;
    assert_eq!(catalog.models, ["a-model"]);

    let cancel = CancellationToken::new();
    let rewrite =
        prepare_request(&typed, "proofread", "private words", None, |_| None).expect("prepared");
    let client = build_client_for(rewrite.goes_direct()).expect("client");
    let mut events = Vec::new();
    run_rewrite_stream(&client, &rewrite, &cancel, |event| events.push(event)).await;
    assert_eq!(
        events,
        [
            StreamEvent::Chunk("fixed".to_string()),
            StreamEvent::Done { truncated: false }
        ]
    );

    let dictation = DictationConfig {
        engine: Some(DictationEngine::Api),
        provider: DictationProvider::Custom,
        base_url,
        model: "whisper-1".to_string(),
        ..DictationConfig::default()
    };
    let audio = prepare_transcription(&dictation, &typed, false, |_| None).expect("prepared");
    let client = build_client_for(audio.goes_direct()).expect("client");
    assert_eq!(
        transcribe(&client, &audio, vec![1, 2, 3], None, &cancel).await,
        Ok(Some("hello".to_string()))
    );

    assert_eq!(server.take().len(), 4);
    assert_eq!(proxy.take(), Vec::<String>::new());
}
