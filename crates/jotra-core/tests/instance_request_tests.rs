use jotra_core::data_folder::DataFolderOrigin;
use jotra_core::instance::{
    held_folder_refusal, is_wait_token, on_held_folder, split_line_target, Ask, ContextAsk,
    HeldFolder, OpenRequest, ReviewAsk, RewriteAsk, CONTEXT_ASK_FRESH_MS, MAX_WAIT_TOKEN_LEN,
    OPEN_REQUEST_FRESH_MS,
};
use jotra_core::write_review::{review_wait_for, CODEX_TOOL_TIMEOUT, REVIEW_WAIT};

fn sent_at(sent_at_ms: i64) -> OpenRequest {
    OpenRequest {
        paths: vec!["/notes/a.md".to_string()],
        sent_at_ms,
        ..OpenRequest::default()
    }
}

fn nothing_exists(_: &str) -> bool {
    false
}

#[test]
fn a_request_inside_the_window_is_fresh() {
    let now = 10_000_000;
    assert!(sent_at(now).is_fresh(now));
    assert!(sent_at(now - OPEN_REQUEST_FRESH_MS).is_fresh(now));
}

#[test]
fn a_request_older_than_the_window_is_stale() {
    let now = 10_000_000;
    assert!(!sent_at(now - OPEN_REQUEST_FRESH_MS - 1).is_fresh(now));
}

#[test]
fn a_request_stamped_ahead_of_the_clock_is_fresh() {
    assert!(sent_at(20_000).is_fresh(10_000));
}

#[test]
fn a_request_with_no_paths_parses() {
    let parsed: OpenRequest = serde_json::from_str(r#"{"sent_at_ms":5}"#).expect("parse");
    assert!(parsed.paths.is_empty());
}

#[test]
fn a_request_without_lines_or_a_wait_reads_as_before() {
    let parsed: OpenRequest =
        serde_json::from_str(r#"{"paths":["/a.md"],"sent_at_ms":5}"#).expect("parse");
    assert!(parsed.lines.is_empty());
    assert_eq!(parsed.wait, None);
    assert!(parsed.links.is_empty());
    let written = serde_json::to_string(&parsed).expect("write");
    assert!(
        !written.contains("lines") && !written.contains("wait") && !written.contains("links"),
        "{written}"
    );
}

#[test]
fn a_request_carries_its_links_across_the_wire() {
    let request = OpenRequest {
        links: vec!["jotra://open?path=Plan.md&line=12".to_string()],
        ..sent_at(5)
    };
    let written = serde_json::to_string(&request).expect("write");
    let parsed: OpenRequest = serde_json::from_str(&written).expect("parse");
    assert_eq!(parsed, request);
}

#[test]
fn a_context_ask_crosses_the_wire_and_asks_the_window_for_nothing() {
    let request = OpenRequest {
        context: Some(ContextAsk {
            token: "abc-1".to_string(),
            program: "Claude Code".to_string(),
        }),
        sent_at_ms: 5,
        ..OpenRequest::default()
    };
    let parsed: OpenRequest =
        serde_json::from_str(&serde_json::to_string(&request).expect("write")).expect("parse");
    assert_eq!(parsed, request);
    assert!(!parsed.shows_the_window());
    assert_eq!(
        parsed.context_ask(5).map(|ask| ask.program.as_str()),
        Some("Claude Code")
    );

    assert!(
        OpenRequest::default().shows_the_window(),
        "a bare request comes forward"
    );
    let with_paths = OpenRequest {
        context: request.context.clone(),
        ..sent_at(5)
    };
    assert!(with_paths.shows_the_window());
}

#[test]
fn a_review_ask_crosses_the_wire_opens_nothing_and_is_answered_while_the_write_waits() {
    let ask = |token: &str| OpenRequest {
        review: Some(ReviewAsk {
            token: token.to_string(),
            program: "claude-code".to_string(),
            ..ReviewAsk::default()
        }),
        ..OpenRequest::default()
    };
    let request = ask("rv-1");
    let parsed: OpenRequest =
        serde_json::from_str(&serde_json::to_string(&request).expect("write")).expect("parse");
    assert_eq!(parsed, request);
    assert!(!parsed.shows_the_window());

    let waited = i64::try_from(REVIEW_WAIT.as_millis()).expect("fits");
    assert!(ask("rv-1").review_ask(waited).is_some());
    assert!(ask("rv-1").review_ask(waited + 1).is_none());
    assert!(ask("../config.toml").review_ask(0).is_none());
    assert!(ask("").review_ask(0).is_none());
}

#[test]
fn a_review_ask_from_codex_is_not_answered_once_codex_has_stopped_waiting() {
    let request = OpenRequest {
        review: Some(ReviewAsk {
            token: "rv-1".to_string(),
            program: "codex-mcp-client".to_string(),
            ..ReviewAsk::default()
        }),
        ..OpenRequest::default()
    };
    let limit = i64::try_from(CODEX_TOOL_TIMEOUT.as_millis()).expect("fits");
    let waited = i64::try_from(review_wait_for("codex-mcp-client").as_millis()).expect("fits");
    assert!(request.review_ask(waited).is_some());
    assert!(request.review_ask(waited + 1).is_none());
    assert!(request.review_ask(limit).is_none());
}

#[test]
fn a_withdrawn_review_ask_takes_the_question_back_and_opens_nothing() {
    let withdrawal = |token: &str| OpenRequest {
        review: Some(ReviewAsk {
            token: token.to_string(),
            program: "claude-code".to_string(),
            withdrawn: true,
        }),
        ..OpenRequest::default()
    };
    let request = withdrawal("rv-1");
    let parsed: OpenRequest =
        serde_json::from_str(&serde_json::to_string(&request).expect("write")).expect("parse");
    assert_eq!(parsed, request);
    assert!(!parsed.shows_the_window());
    let taken_back = request.review.as_ref().expect("a review ask");
    assert_eq!(parsed.asks(0), vec![Ask::ReviewWithdrawn(taken_back)]);
    assert_eq!(withdrawal("../config.toml").asks(0), vec![]);
}

#[test]
fn a_review_ask_that_was_not_taken_back_reads_and_is_written_as_before() {
    let before = r#"{"paths":[],"sent_at_ms":0,"review":{"token":"rv-1","program":"claude-code"}}"#;
    let parsed: OpenRequest = serde_json::from_str(before).expect("parse");
    let ask = parsed.review.as_ref().expect("a review ask");
    assert_eq!(parsed.asks(0), vec![Ask::Review(ask)]);
    let written = serde_json::to_string(&parsed).expect("write");
    assert!(!written.contains("withdrawn"), "{written}");
}

#[test]
fn a_stale_context_ask_or_one_whose_token_names_another_file_is_not_answered() {
    let ask = |token: &str| OpenRequest {
        context: Some(ContextAsk {
            token: token.to_string(),
            program: "Codex".to_string(),
        }),
        ..OpenRequest::default()
    };
    assert!(ask("ok-1").context_ask(CONTEXT_ASK_FRESH_MS).is_some());
    assert!(ask("ok-1").context_ask(CONTEXT_ASK_FRESH_MS + 1).is_none());
    assert!(ask("../config.toml").context_ask(0).is_none());
    assert!(ask("").context_ask(0).is_none());
}

#[test]
fn a_request_carries_its_lines_and_wait_token_across_the_wire() {
    let mut request = sent_at(5);
    request.lines.insert("/notes/a.md".to_string(), 12);
    request.wait = Some("abc-123".to_string());
    let parsed: OpenRequest =
        serde_json::from_str(&serde_json::to_string(&request).expect("write")).expect("parse");
    assert_eq!(parsed, request);
    assert_eq!(parsed.wait_token(), Some("abc-123"));
}

#[test]
fn a_wait_token_that_could_name_another_file_is_not_acted_on() {
    for token in ["", "../x", "a/b", "a\\b", "a.b", "a b", "ä"] {
        assert!(!is_wait_token(token), "{token:?}");
    }
    assert!(!is_wait_token(&"a".repeat(MAX_WAIT_TOKEN_LEN + 1)));
    assert!(is_wait_token(&"a".repeat(MAX_WAIT_TOKEN_LEN)));
    let request = OpenRequest {
        wait: Some("../../config.toml".to_string()),
        ..sent_at(5)
    };
    assert_eq!(request.wait_token(), None);
}

#[test]
fn a_trailing_line_is_split_off_a_path() {
    assert_eq!(
        split_line_target("Plan.md:12", nothing_exists),
        ("Plan.md".to_string(), Some(12))
    );
    assert_eq!(
        split_line_target("/notes/Plan.md:12:4", nothing_exists),
        ("/notes/Plan.md".to_string(), Some(12))
    );
    assert_eq!(
        split_line_target("Plan.md:0", nothing_exists),
        ("Plan.md".to_string(), Some(1))
    );
}

#[test]
fn a_path_with_no_line_is_left_whole() {
    for arg in ["Plan.md", "Plan.md:", "Plan.md:x", ":12", "Plan.md:12x"] {
        assert_eq!(
            split_line_target(arg, nothing_exists),
            (arg.to_string(), None),
            "{arg}"
        );
    }
}

#[test]
fn a_file_whose_name_ends_in_a_number_opens_as_written() {
    let exists = |arg: &str| arg == "log:12";
    assert_eq!(
        split_line_target("log:12", exists),
        ("log:12".to_string(), None)
    );
}

#[test]
fn a_windows_drive_is_not_a_line() {
    assert_eq!(
        split_line_target("C:\\notes\\Plan.md", nothing_exists),
        ("C:\\notes\\Plan.md".to_string(), None)
    );
    assert_eq!(
        split_line_target("C:12", nothing_exists),
        ("C:12".to_string(), None)
    );
    assert_eq!(
        split_line_target("C:\\notes\\Plan.md:7", nothing_exists),
        ("C:\\notes\\Plan.md".to_string(), Some(7))
    );
}

#[test]
fn a_wait_is_answered_when_the_last_of_its_files_closes() {
    let mut waits = jotra_core::instance::WaitSet::default();
    assert!(!waits.register("t1", ["/a.md".to_string(), "/b.md".to_string()]));
    assert!(!waits.register("t2", ["/b.md".to_string()]));
    assert!(waits.closed(["/a.md"]).is_empty());
    assert_eq!(
        waits.closed(["/b.md"]),
        vec!["t1".to_string(), "t2".to_string()]
    );
    assert!(waits.is_empty());
}

#[test]
fn a_wait_with_nothing_to_open_is_answered_at_once() {
    let mut waits = jotra_core::instance::WaitSet::default();
    assert!(waits.register("t1", Vec::<String>::new()));
    assert!(waits.is_empty());
}

#[test]
fn closing_a_file_nobody_waits_on_answers_nobody() {
    let mut waits = jotra_core::instance::WaitSet::default();
    waits.register("t1", ["/a.md".to_string()]);
    assert!(waits.closed(["/other.md"]).is_empty());
    assert!(!waits.is_empty());
}

#[test]
fn a_wait_on_a_file_that_moved_is_answered_when_its_new_name_closes() {
    let mut waits = jotra_core::instance::WaitSet::default();
    waits.register("t1", ["/a.md".to_string(), "/b.md".to_string()]);
    waits.moved("/a.md", "/renamed.md");
    assert!(waits.closed(["/a.md", "/b.md"]).is_empty());
    assert_eq!(waits.closed(["/renamed.md"]), vec!["t1".to_string()]);
}

#[test]
fn a_dev_build_on_the_home_folder_another_copy_holds_stops_instead_of_handing_over() {
    assert_eq!(
        on_held_folder(true, DataFolderOrigin::Home),
        HeldFolder::Refuse
    );
    assert_eq!(
        on_held_folder(true, DataFolderOrigin::Variable),
        HeldFolder::HandOver,
        "a folder a variable names was chosen for this launch"
    );
    assert_eq!(
        on_held_folder(false, DataFolderOrigin::Home),
        HeldFolder::HandOver
    );
    let message = held_folder_refusal(std::path::Path::new("data"));
    assert!(message.contains("JOTRA_DATA_DIR"), "{message}");
}

fn rewrite(token: &str) -> OpenRequest {
    OpenRequest {
        rewrite: Some(RewriteAsk {
            token: token.to_string(),
        }),
        ..OpenRequest::default()
    }
}

#[test]
fn a_rewrite_ask_crosses_the_wire_and_opens_nothing_however_old_it_is() {
    let request = rewrite("rw-1");
    let parsed: OpenRequest =
        serde_json::from_str(&serde_json::to_string(&request).expect("write")).expect("parse");
    assert_eq!(parsed, request);
    assert!(!parsed.shows_the_window());

    let asked = request.rewrite.as_ref().expect("a rewrite ask");
    assert_eq!(request.rewrite_ask(), Some(asked));
    assert_eq!(request.asks(i64::MAX), vec![Ask::Rewrite(asked)]);
    assert_eq!(rewrite("../config.toml").rewrite_ask(), None);
}

#[test]
fn a_request_lists_everything_it_asks_for() {
    let context = ContextAsk {
        token: "cx-1".to_string(),
        program: "Claude Code".to_string(),
    };
    let review = ReviewAsk {
        token: "rv-1".to_string(),
        program: "claude-code".to_string(),
        ..ReviewAsk::default()
    };
    let asked = RewriteAsk {
        token: "rw-1".to_string(),
    };
    let everything = OpenRequest {
        context: Some(context.clone()),
        review: Some(review.clone()),
        rewrite: Some(asked.clone()),
        ..sent_at(0)
    };
    assert_eq!(
        everything.asks(0),
        vec![
            Ask::Context(&context),
            Ask::Review(&review),
            Ask::Rewrite(&asked),
            Ask::Window,
        ]
    );
    assert_eq!(OpenRequest::default().asks(0), vec![Ask::Window]);
    assert_eq!(sent_at(0).asks(0), vec![Ask::Window]);

    let stale = OpenRequest {
        context: Some(context),
        ..OpenRequest::default()
    };
    assert_eq!(stale.asks(CONTEXT_ASK_FRESH_MS + 1), vec![]);
    assert_eq!(rewrite("../config.toml").asks(0), vec![]);
}
