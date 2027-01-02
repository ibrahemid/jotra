//! `jotra rename` on a file the notes folder does not hold, through the built
//! binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

/// A project folder beside a notes folder and a data folder.
struct Project {
    dir: TempDir,
}

impl Project {
    fn with(files: &[&str]) -> Self {
        let project = Self {
            dir: TempDir::new().expect("tempdir"),
        };
        for folder in ["data", "notes", "project"] {
            std::fs::create_dir(project.dir.path().join(folder)).expect("mkdir");
        }
        for name in files {
            std::fs::write(project.folder().join(name), *name).expect("seed");
        }
        project
    }

    fn folder(&self) -> PathBuf {
        self.dir.path().join("project")
    }

    fn rename(&self, from: &str, to: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_jotra"))
            .args(["rename", from, to])
            .env_remove("JOTRA_GUI_BIN")
            .env("JOTRA_DATA_DIR", self.dir.path().join("data"))
            .env("JOTRA_NOTES_DIR", self.dir.path().join("notes"))
            .current_dir(self.folder())
            .output()
            .expect("run jotra")
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.folder())
            .expect("list")
            .map(|entry| {
                let name = entry.expect("entry").file_name();
                name.to_string_lossy().into_owned()
            })
            .collect();
        names.sort();
        names
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_file_outside_the_notes_folder_is_called_exactly_what_was_typed() {
    for (from, typed, becomes) in [
        ("util.js", "util.ts", "util.ts"),
        (".env.example", ".env", ".env"),
        ("main.rs", "engine", "engine.rs"),
        ("notes.md", "C# notes [draft].md", "C# notes [draft].md"),
        ("Dockerfile.dev", "Dockerfile", "Dockerfile"),
    ] {
        let project = Project::with(&[from]);

        let output = project.rename(from, typed);

        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(project.names(), [becomes], "{from} typed {typed:?}");
        let printed = String::from_utf8(output.stdout).expect("text");
        assert_eq!(
            Path::new(printed.trim()).file_name(),
            Some(becomes.as_ref())
        );
    }
}

#[test]
fn a_name_that_leaves_the_folder_is_refused_outside_the_notes_folder() {
    let project = Project::with(&["main.rs"]);

    for (typed, said) in [
        ("../main.rs", "jotra: A file name cannot contain \"/\".\n"),
        ("..", "jotra: A file cannot be named \"..\".\n"),
        ("  ", "jotra: That name is empty.\n"),
    ] {
        let output = project.rename("main.rs", typed);
        assert_eq!(output.status.code(), Some(1), "{typed}");
        assert_eq!(stderr(&output), said);
    }
    assert_eq!(project.names(), ["main.rs"]);
}

#[test]
fn a_name_taken_outside_the_notes_folder_is_refused() {
    let project = Project::with(&["a.rs", "b.rs"]);

    let output = project.rename("a.rs", "b.rs");

    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("A file named \"b.rs\" is already there."),
        "{}",
        stderr(&output)
    );
    assert_eq!(project.names(), ["a.rs", "b.rs"]);
}
