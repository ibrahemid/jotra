use jotra_core::write_review::{ProposedChange, ReviewAnswer, WriteProposal};
use jotra_storage::write_review::{
    answers_dir, clear_reviews, hold_server, is_waited_on, proposals_dir, read_proposal,
    take_answer, withdraw, write_answer, write_proposal,
};
use tempfile::TempDir;

fn proposal() -> WriteProposal {
    WriteProposal {
        program: "claude-code".to_string(),
        path: "/notes/Plan.md".to_string(),
        change: ProposedChange::Edit {
            before: "one\n".to_string(),
            after: "one\ntwo\n".to_string(),
        },
    }
}

fn count(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |entries| entries.count())
}

#[test]
fn a_proposal_is_read_and_its_answer_taken_once_leaving_nothing_behind() {
    let dir = TempDir::new().expect("temp dir");
    assert_eq!(read_proposal(dir.path(), "rv-1"), None);
    assert_eq!(take_answer(dir.path(), "rv-1"), None);

    write_proposal(dir.path(), "rv-1", &proposal()).expect("proposal");
    assert_eq!(read_proposal(dir.path(), "rv-1"), Some(proposal()));
    write_answer(dir.path(), "rv-1", ReviewAnswer::Apply).expect("answer");

    assert_eq!(take_answer(dir.path(), "rv-1"), Some(ReviewAnswer::Apply));
    assert_eq!(take_answer(dir.path(), "rv-1"), None);
    assert_eq!(count(&proposals_dir(dir.path())), 0);
    assert_eq!(count(&answers_dir(dir.path())), 0);
}

#[test]
fn a_proposal_is_waited_on_until_its_server_takes_it_back() {
    let dir = TempDir::new().expect("temp dir");
    assert!(!is_waited_on(dir.path(), "rv-4"), "nothing was asked");

    let server = hold_server(dir.path(), "rv-4").expect("held");
    assert!(!is_waited_on(dir.path(), "rv-4"), "nothing to answer yet");
    write_proposal(dir.path(), "rv-4", &proposal()).expect("proposal");
    assert!(is_waited_on(dir.path(), "rv-4"));

    withdraw(dir.path(), "rv-4");
    assert!(!is_waited_on(dir.path(), "rv-4"));
    drop(server);
    assert!(!is_waited_on(dir.path(), "rv-4"));
    assert_eq!(count(&proposals_dir(dir.path())), 0);
}

#[test]
fn a_proposal_whose_server_ended_without_taking_it_back_is_not_waited_on() {
    let dir = TempDir::new().expect("temp dir");
    write_proposal(dir.path(), "rv-5", &proposal()).expect("proposal");
    assert!(
        is_waited_on(dir.path(), "rv-5"),
        "a server that holds no file may still be there"
    );

    // What a server that was killed leaves: its file, held by nobody.
    std::fs::write(proposals_dir(dir.path()).join("rv-5.server"), "").expect("its file");
    assert!(!is_waited_on(dir.path(), "rv-5"));

    clear_reviews(dir.path());
    assert_eq!(count(&proposals_dir(dir.path())), 0);
}

#[test]
fn an_answer_already_there_is_not_replaced() {
    let dir = TempDir::new().expect("temp dir");
    write_answer(dir.path(), "rv-2", ReviewAnswer::Discard).expect("answer");
    assert!(write_answer(dir.path(), "rv-2", ReviewAnswer::Apply).is_err());
    assert_eq!(take_answer(dir.path(), "rv-2"), Some(ReviewAnswer::Discard));
}

#[test]
fn an_answer_that_does_not_parse_writes_nothing() {
    let dir = TempDir::new().expect("temp dir");
    std::fs::create_dir_all(answers_dir(dir.path())).expect("folder");
    std::fs::write(answers_dir(dir.path()).join("bad-1.json"), "\"apply!\"").expect("write");
    assert_eq!(
        take_answer(dir.path(), "bad-1"),
        Some(ReviewAnswer::Discard)
    );
}

#[test]
fn a_token_that_could_name_another_file_is_never_written_or_read() {
    let dir = TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("config.toml"), "[mcp]\n").expect("settings");
    for token in ["../config", "a/b", "", "a.b"] {
        assert!(
            write_proposal(dir.path(), token, &proposal()).is_err(),
            "{token:?}"
        );
        assert!(
            write_answer(dir.path(), token, ReviewAnswer::Apply).is_err(),
            "{token:?}"
        );
        assert_eq!(read_proposal(dir.path(), token), None, "{token:?}");
        assert_eq!(take_answer(dir.path(), token), None, "{token:?}");
        assert!(hold_server(dir.path(), token).is_err(), "{token:?}");
        assert!(!is_waited_on(dir.path(), token), "{token:?}");
        withdraw(dir.path(), token);
    }
    assert!(dir.path().join("config.toml").exists());
}

#[cfg(unix)]
#[test]
fn a_proposal_and_an_answer_are_readable_by_their_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().expect("temp dir");
    write_proposal(dir.path(), "rv-3", &proposal()).expect("proposal");
    write_answer(dir.path(), "rv-3", ReviewAnswer::Apply).expect("answer");
    for path in [
        proposals_dir(dir.path()).join("rv-3.json"),
        answers_dir(dir.path()).join("rv-3.json"),
    ] {
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{}", path.display());
    }
}

#[cfg(windows)]
#[test]
fn a_proposal_and_an_answer_are_readable_by_their_owner_only() {
    let dir = TempDir::new().expect("temp dir");
    write_proposal(dir.path(), "rv-3", &proposal()).expect("proposal");
    write_answer(dir.path(), "rv-3", ReviewAnswer::Apply).expect("answer");
    let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let icacls = std::path::Path::new(&system)
        .join("System32")
        .join("icacls.exe");
    for path in [
        proposals_dir(dir.path()).join("rv-3.json"),
        answers_dir(dir.path()).join("rv-3.json"),
    ] {
        let output = std::process::Command::new(&icacls)
            .arg(&path)
            .output()
            .expect("icacls");
        let listed = String::from_utf8_lossy(&output.stdout);
        let entries: Vec<&str> = listed.lines().filter(|line| line.contains(":(")).collect();
        assert_eq!(
            entries.len(),
            1,
            "one entry, for the current user: {listed}"
        );
        assert!(!entries[0].contains("(I)"), "nothing inherited: {listed}");
    }
}

#[test]
fn withdrawn_and_leftover_reviews_are_removed() {
    let dir = TempDir::new().expect("temp dir");
    write_proposal(dir.path(), "old-1", &proposal()).expect("proposal");
    write_proposal(dir.path(), "old-2", &proposal()).expect("proposal");
    write_answer(dir.path(), "old-2", ReviewAnswer::Apply).expect("answer");

    withdraw(dir.path(), "old-1");
    assert_eq!(read_proposal(dir.path(), "old-1"), None);

    clear_reviews(dir.path());
    assert_eq!(count(&proposals_dir(dir.path())), 0);
    assert_eq!(count(&answers_dir(dir.path())), 0);
    clear_reviews(&dir.path().join("nowhere"));
}
