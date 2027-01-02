use jotra_core::file_ops::arg_paths_from_iter;
use jotra_core::startup::{args_read_in, is_login_launch, second_launch_asks, LOGIN_LAUNCH_ARG};
use std::ffi::OsString;
use std::path::Path;

#[test]
fn the_login_item_launch_is_recognised() {
    assert!(is_login_launch(["--login"]));
    assert!(is_login_launch([
        OsString::from("/tmp/a.txt"),
        OsString::from(LOGIN_LAUNCH_ARG)
    ]));
}

#[test]
fn an_ordinary_launch_is_not_a_login_launch() {
    assert!(!is_login_launch(Vec::<OsString>::new()));
    assert!(!is_login_launch(["/tmp/a.txt"]));
    assert!(!is_login_launch(["--login=1", "login"]));
}

#[test]
fn a_second_launch_asks_for_the_window_unless_the_login_item_made_it() {
    assert!(!second_launch_asks([LOGIN_LAUNCH_ARG]));
    assert!(!second_launch_asks(["/tmp/a.txt", LOGIN_LAUNCH_ARG]));
    assert!(second_launch_asks(Vec::<OsString>::new()));
    assert!(second_launch_asks(["/tmp/a.txt"]));
}

#[test]
fn a_relative_path_is_read_in_the_folder_its_launch_ran_in() {
    let cwd = Path::new("/work/project");
    let as_given = [
        "/tmp/a.txt",
        LOGIN_LAUNCH_ARG,
        "-psn_0_12345",
        "",
        "file:///tmp/b.txt",
        "jotra://open?path=c.md",
    ];
    assert_eq!(args_read_in(cwd, as_given.map(OsString::from)), as_given);
    assert_eq!(
        args_read_in(cwd, ["plan.md", "../notes", "."].map(OsString::from)),
        [cwd.join("plan.md"), cwd.join("../notes"), cwd.join(".")]
    );
}

#[test]
fn the_login_argument_is_never_read_as_a_file() {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(dir.path().join(LOGIN_LAUNCH_ARG), "not a note").unwrap();
    let cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(dir.path()).unwrap();
    let paths = arg_paths_from_iter([OsString::from(LOGIN_LAUNCH_ARG)]);
    std::env::set_current_dir(cwd).unwrap();
    assert!(paths.is_empty());
}
