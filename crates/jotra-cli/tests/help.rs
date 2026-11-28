use std::process::Command;

#[test]
fn help_describes_the_title_flag_as_the_piped_file_name() {
    let output = Command::new(env!("CARGO_BIN_EXE_jotra"))
        .arg("--help")
        .output()
        .expect("failed to run the jotra binary");
    assert!(
        output.status.success(),
        "jotra --help exited with {:?}",
        output.status.code()
    );

    let help = String::from_utf8(output.stdout).expect("jotra --help wrote non-UTF-8 output");
    let title_line = help
        .lines()
        .find(|line| line.trim_start().starts_with("--title"))
        .unwrap_or_else(|| panic!("no --title line in:\n{help}"));
    assert!(
        title_line.contains("Name of the file piped stdin is saved to"),
        "unexpected --title help: {title_line}"
    );
    assert!(!help.contains("buffer"), "help still says buffer:\n{help}");
}

/// What `jotra <args>` prints, with every run of white space as one space.
fn help_of(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_jotra"))
        .args(args)
        .output()
        .expect("failed to run the jotra binary");
    assert!(
        output.status.success(),
        "{args:?} exited with {:?}",
        output.status.code()
    );
    String::from_utf8(output.stdout)
        .expect("help is UTF-8")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn append_help_keeps_a_version_only_for_a_file_in_the_apps_folder() {
    let help = help_of(&["--help"]);
    assert!(
        help.contains(
            "Add piped stdin to the end of a file, keeping a version of what it held when the \
             file is in the app's notes folder"
        ),
        "{help}"
    );
}

#[test]
fn mcp_help_says_the_notes_folder_variable_is_read_and_written() {
    let help = help_of(&["mcp", "--help"]);
    assert!(
        help.contains("JOTRA_NOTES_DIR The folder to read and write, overriding the setting."),
        "{help}"
    );
}
