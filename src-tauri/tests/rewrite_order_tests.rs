//! What the app does with a text `jotra rewrite` hands it: it holds the text to
//! its own Rewrite settings, stops once the command has ended, and leaves
//! nothing of it on disk.

#[path = "support/app_state.rs"]
mod app_state;

use app_state::AppStateBuilder;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::mpsc::{channel, Receiver};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use jotra_core::ai::on_device::ON_DEVICE_PROVIDER;
use jotra_core::config::{AiConfig, AiRewriteConfig};
use jotra_core::polish::PolishError;
use jotra_core::rewrite_order::{RewriteAnswer, RewriteOrder};
use jotra_storage::instance::HeldFile;
use jotra_storage::rewrite_order::{
    answers_dir, hold_command, is_answer_waiting, is_app_working, is_order_waiting, orders_dir,
    take_answer, write_answer, write_order,
};
use jotra_tauri_lib::rewrite_order::{clear_at_quit, TakenOrder};
use tempfile::TempDir;

const TOKEN: &str = "t-1";

/// Long enough that a test waiting on it has failed, short of hanging the suite.
const TEST_LIMIT: Duration = Duration::from_secs(30);

/// Long enough for several of the app's looks at whether the command is there.
const A_FEW_LOOKS: Duration = Duration::from_millis(700);

/// The longest the app may take to see that the command has ended: one look,
/// with room for a busy machine.
const SOON: Duration = Duration::from_secs(10);

fn order(text: &str) -> RewriteOrder {
    RewriteOrder {
        instruction: "shout".to_string(),
        text: text.to_string(),
    }
}

/// Plays the command: holds its file and leaves `text` for the app.
fn hand_over(jotra_dir: &Path, text: &str) -> HeldFile {
    let command = hold_command(jotra_dir, TOKEN).expect("command");
    write_order(jotra_dir, TOKEN, &order(text)).expect("order");
    command
}

/// The app at work on `taken`, with a store that holds no key.
fn work_on(taken: TakenOrder, config: AiConfig) -> JoinHandle<()> {
    std::thread::spawn(move || tauri::async_runtime::block_on(taken.answer(config, |_| None)))
}

/// What the app answers the command handing over `text`, which ends once it has
/// taken the answer.
fn answer_to(text: &str, config: AiConfig) -> RewriteAnswer {
    let dir = TempDir::new().expect("temp dir");
    let command = hand_over(dir.path(), text);
    let taken = TakenOrder::take(dir.path(), TOKEN).expect("a text to work on");
    let work = work_on(taken, config);
    wait_until("the app answers", || is_answer_waiting(dir.path(), TOKEN));
    let answer = take_answer(dir.path(), TOKEN).expect("an answer");
    drop(command);
    work.join().expect("work");
    assert_eq!(files_left(dir.path()), 0);
    answer
}

fn files_left(jotra_dir: &Path) -> usize {
    [orders_dir(jotra_dir), answers_dir(jotra_dir)]
        .iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .map(Iterator::count)
        .sum()
}

fn wait_until(what: &str, is_so: impl Fn() -> bool) {
    let deadline = Instant::now() + TEST_LIMIT;
    while !is_so() {
        assert!(Instant::now() < deadline, "waited in vain until {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Rewrite turned on, over a typed address.
fn typed(base_url: impl Into<String>) -> AiConfig {
    AiConfig {
        provider: "custom".to_string(),
        base_url: base_url.into(),
        model: "llama3".to_string(),
        rewrite: AiRewriteConfig { enabled: true },
        ..AiConfig::default()
    }
}

fn address_of(listener: &TcpListener) -> String {
    format!("http://{}/v1", listener.local_addr().expect("address"))
}

/// Reads one HTTP request to the end of its body.
fn read_request(stream: &mut TcpStream) -> String {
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

const STREAM_HEAD: &str =
    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";

fn frame(text: &str) -> String {
    format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}}}}]}}\n\n")
}

/// A model server whose reply begins and never ends: it says when it has sent
/// the first piece, and when the connection closes.
fn endless_server() -> (String, Receiver<()>, Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = address_of(&listener);
    let ((begin, begun), (close, closed)) = (channel(), channel());
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("a request");
        read_request(&mut stream);
        let begins = format!("{STREAM_HEAD}{}", frame("ONE"));
        stream.write_all(begins.as_bytes()).expect("write");
        begin.send(()).expect("the test waits for it");
        while stream.read(&mut [0u8; 64]).is_ok_and(|read| read > 0) {}
        close.send(()).expect("the test waits for it");
    });
    (address, begun, closed)
}

#[test]
fn a_rewrite_is_stopped_once_its_command_has_ended() {
    let dir = TempDir::new().expect("temp dir");
    let (address, begun, closed) = endless_server();
    let command = hand_over(dir.path(), "one");
    let taken = TakenOrder::take(dir.path(), TOKEN).expect("a text to work on");
    let work = work_on(taken, typed(address));
    begun.recv_timeout(TEST_LIMIT).expect("the reply begins");
    assert!(is_app_working(dir.path(), TOKEN));
    assert!(!is_order_waiting(dir.path(), TOKEN));

    drop(command);

    closed
        .recv_timeout(SOON)
        .expect("the request is still open, with nobody left to read its reply");
    work.join().expect("work");
    assert_eq!(files_left(dir.path()), 0);
}

#[test]
fn a_text_whose_command_has_ended_is_removed_and_never_worked_on() {
    let dir = TempDir::new().expect("temp dir");
    drop(hand_over(dir.path(), "one"));
    assert!(is_order_waiting(dir.path(), TOKEN));
    assert!(TakenOrder::take(dir.path(), TOKEN).is_none());
    assert_eq!(files_left(dir.path()), 0);
}

#[test]
fn a_text_already_worked_on_is_not_taken_again() {
    let dir = TempDir::new().expect("temp dir");
    let _command = hand_over(dir.path(), "one");
    let first = TakenOrder::take(dir.path(), TOKEN).expect("a text to work on");
    assert!(TakenOrder::take(dir.path(), TOKEN).is_none());
    assert!(is_app_working(dir.path(), TOKEN));

    drop(first);
    assert!(!is_app_working(dir.path(), TOKEN));
    assert!(
        TakenOrder::take(dir.path(), TOKEN).is_none(),
        "there is no text any more"
    );
}

#[test]
fn an_answer_nobody_takes_is_removed_once_its_command_has_ended() {
    let dir = TempDir::new().expect("temp dir");
    let command = hand_over(dir.path(), "one");
    let taken = TakenOrder::take(dir.path(), TOKEN).expect("a text to work on");
    let work = work_on(taken, AiConfig::default());
    wait_until("the app lets go of the text", || {
        is_answer_waiting(dir.path(), TOKEN) && !is_app_working(dir.path(), TOKEN)
    });
    std::thread::sleep(A_FEW_LOOKS);
    assert!(
        is_answer_waiting(dir.path(), TOKEN),
        "a command that is still there may take it yet"
    );

    drop(command);
    let ended = Instant::now();
    work.join().expect("work");
    assert!(ended.elapsed() < SOON, "it stayed {:?}", ended.elapsed());
    assert_eq!(files_left(dir.path()), 0);
}

#[test]
fn quitting_removes_what_an_ended_command_left_and_keeps_what_another_waits_for() {
    let dir = TempDir::new().expect("temp dir");
    let state = AppStateBuilder::new(dir.path()).build();
    let answer = RewriteAnswer::refused("No.");
    let _command = hand_over(dir.path(), "one");
    write_answer(dir.path(), TOKEN, &answer).expect("answer");
    write_order(dir.path(), "ended-1", &order("two")).expect("order");
    write_answer(dir.path(), "ended-1", &answer).expect("answer");

    clear_at_quit(&state);

    assert!(!is_order_waiting(dir.path(), "ended-1"));
    assert!(!is_answer_waiting(dir.path(), "ended-1"));
    assert!(is_order_waiting(dir.path(), TOKEN));
    assert_eq!(take_answer(dir.path(), TOKEN), Some(answer));
}

#[test]
fn a_rewrite_the_settings_do_not_allow_says_why_and_sends_nothing() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let allowed = typed(address_of(&listener));
    let hosted = "api.example.com".to_string();
    for (config, why) in [
        (
            AiConfig {
                rewrite: AiRewriteConfig { enabled: false },
                ..allowed.clone()
            },
            PolishError::Disabled,
        ),
        (
            AiConfig {
                model: String::new(),
                ..allowed
            },
            PolishError::ModelRequired,
        ),
        (
            typed("http://api.example.com/v1"),
            PolishError::EndpointNotAllowed,
        ),
        (
            typed("https://api.example.com/v1"),
            PolishError::ConsentRequired {
                host: hosted.clone(),
            },
        ),
        (
            AiConfig {
                consented_hosts: vec![hosted.clone()],
                ..typed("https://api.example.com/v1")
            },
            PolishError::ApiKeyRequired { host: hosted },
        ),
    ] {
        assert_eq!(answer_to("one", config), RewriteAnswer::refused(why));
    }
    assert!(listener.accept().is_err(), "a request was sent");
}

#[test]
fn the_key_is_looked_up_for_the_provider_the_settings_name() {
    let dir = TempDir::new().expect("temp dir");
    let command = hand_over(dir.path(), "one");
    let taken = TakenOrder::take(dir.path(), TOKEN).expect("a text to work on");
    let config = AiConfig {
        provider: "deepseek".to_string(),
        consented_hosts: vec!["api.deepseek.com".to_string()],
        ..typed(String::new())
    };
    let (ask, asked) = channel();
    let work = std::thread::spawn(move || {
        tauri::async_runtime::block_on(taken.answer(config, move |account| {
            ask.send(account.to_string())
                .expect("the test waits for it");
            None
        }))
    });
    assert_eq!(
        asked.recv_timeout(TEST_LIMIT).expect("a key is looked up"),
        "deepseek"
    );
    drop(command);
    work.join().expect("work");
}

#[test]
fn an_allowed_rewrite_sends_the_instruction_and_the_text_and_answers_with_the_reply() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let config = typed(address_of(&listener));
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("a request");
        let request = read_request(&mut stream);
        let reply = format!(
            "{STREAM_HEAD}{}{}data: [DONE]\n\n",
            frame("ONE "),
            frame("TWO")
        );
        stream.write_all(reply.as_bytes()).expect("write");
        request
    });
    assert_eq!(
        answer_to("one two", config),
        RewriteAnswer::Rewritten {
            text: "ONE TWO".to_string()
        }
    );
    let request = server.join().expect("server");
    assert!(request.contains("shout"), "{request}");
    assert!(request.contains("one two"), "{request}");
}

#[test]
fn the_on_device_model_is_not_asked_over_the_network() {
    let config = AiConfig {
        provider: ON_DEVICE_PROVIDER.to_string(),
        ..typed(String::new())
    };
    assert_eq!(
        answer_to("  \n", config),
        RewriteAnswer::refused(PolishError::EmptyText)
    );
}
