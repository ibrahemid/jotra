//! The login item's launch on a data folder somebody holds.
//!
//! A launch with nothing to ask the running Jotra ends its own process, so each
//! one here is a process of its own.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use jotra_core::data_folder::DataFolderOrigin;
use jotra_core::startup::LOGIN_LAUNCH_ARG;
use jotra_storage::instance::{acquire, lock_path, take_requests};
use jotra_tauri_lib::instance::{claim_for_launch, HANDOVER_WAIT};
use tauri::test::{mock_context, noop_assets};

/// The data folder the process [`login_launch_on`] starts is to claim.
const CLAIMED_DIR: &str = "JOTRA_TEST_CLAIMED_DIR";

/// Claims the folder it is named. Run only as the process [`login_launch_on`]
/// starts.
#[test]
#[ignore = "a helper process, started by the other tests in this file"]
fn a_process_of_its_own_claims_the_folder_it_is_named() {
    let Some(dir) = std::env::var_os(CLAIMED_DIR) else {
        return;
    };
    let context = mock_context(noop_assets());
    println!("claiming");
    let claim = claim_for_launch(Path::new(&dir), DataFolderOrigin::Variable, context);
    println!(
        "claimed={} hidden={}",
        claim.lock.is_ok(),
        claim.starts_hidden
    );
}

/// A launch of the login item on `dir`, handed a file as well.
fn login_launch_on(dir: &Path) -> Child {
    let file = dir.join("a.txt");
    std::fs::write(&file, "a").expect("file");
    Command::new(std::env::current_exe().expect("this test program"))
        .args([
            "--exact",
            "a_process_of_its_own_claims_the_folder_it_is_named",
            "--ignored",
            "--nocapture",
            "--",
            LOGIN_LAUNCH_ARG,
        ])
        .arg(&file)
        .env(CLAIMED_DIR, dir)
        .stdout(Stdio::piped())
        .spawn()
        .expect("the launch")
}

#[test]
fn a_login_launch_that_finds_jotra_running_asks_it_for_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let _running = acquire(dir.path()).expect("running instance");

    let ended = login_launch_on(dir.path())
        .wait_with_output()
        .expect("the launch ends");

    let said = String::from_utf8_lossy(&ended.stdout);
    assert!(said.contains("claiming"), "{ended:?}");
    assert!(!said.contains("claimed="), "it started beside the other");
    assert!(ended.status.success(), "{ended:?}");
    assert!(
        take_requests(dir.path()).is_empty(),
        "the window of the running one comes forward"
    );
}

/// Has a login launch on `dir` meet the folder while `holder` holds it, lets
/// that go, and answers what the launch said from then on.
fn login_launch_behind(dir: &Path, holder: impl Sized) -> String {
    let mut launch = login_launch_on(dir);
    let mut said = BufReader::new(launch.stdout.take().expect("its output"));
    let mut line = String::new();
    while !line.contains("claiming") {
        line.clear();
        assert!(said.read_line(&mut line).expect("a line") > 0, "it ended");
    }
    // By now it has met the folder held, and it waits as long again.
    std::thread::sleep(HANDOVER_WAIT / 2);
    drop(holder);

    let mut rest = String::new();
    said.read_to_string(&mut rest).expect("the rest");
    assert!(launch.wait().expect("the launch ends").success());
    rest
}

/// An older version starts itself again after an update with the arguments of
/// its own launch, while it still holds the folder.
#[test]
fn a_login_launch_behind_a_jotra_on_its_way_out_takes_its_place_and_shows_the_window() {
    let dir = tempfile::tempdir().expect("tempdir");
    let leaving = acquire(dir.path()).expect("running instance");

    let said = login_launch_behind(dir.path(), leaving);

    assert!(said.contains("claimed=true hidden=false"), "{said}");
}

/// A `jotra` command asks whether Jotra runs with a shared lock it lets go at
/// once.
#[test]
fn a_login_launch_that_meets_a_command_looking_for_jotra_stays_hidden() {
    let dir = tempfile::tempdir().expect("tempdir");
    drop(acquire(dir.path()).expect("the lock file"));
    let look = std::fs::File::open(lock_path(dir.path())).expect("the lock file");
    look.lock_shared().expect("the look");

    let said = login_launch_behind(dir.path(), look);

    assert!(said.contains("claimed=true hidden=true"), "{said}");
}
