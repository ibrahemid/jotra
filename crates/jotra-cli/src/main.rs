use std::ffi::OsString;
use std::fmt::Display;
use std::io;
use std::path::PathBuf;
use std::process;

use jotra_cli::args::{self, Invocation};
use jotra_cli::handoff::{self, Delivered};
use jotra_cli::mcp;
use jotra_cli::output::{system_words, write_stderr, write_stdout};
use jotra_cli::verbs::{self, OpenPlan};
use jotra_cli::{
    is_empty_payload, no_path_action, piped_note_stem, piped_text, read_files_config,
    read_notes_root_from_config, read_pipe, resolve_app_notes_dir, resolve_notes_dir,
    resolve_targets, split_line_targets, stdin_kind, verb_stdin, write_piped_note, NoPathAction,
    OpenTarget, VerbStdin,
};
use jotra_core::data_folder::{DataFolder, DataFolderSources};
use jotra_core::mcp_dialect::{select_dialect, COMMAND_NAME_VAR};
use jotra_core::user_variables::{read_user_variable, UserVariable};

#[cfg(not(target_os = "macos"))]
use jotra_cli::{is_failed_startup, resolve_gui_launch, GuiLaunch, GUI_BIN_ENV};
#[cfg(not(target_os = "macos"))]
use std::path::Path;
#[cfg(not(target_os = "macos"))]
use std::thread;
#[cfg(not(target_os = "macos"))]
use std::time::Duration;

#[cfg(target_os = "macos")]
use jotra_cli::macos_open_args;

#[cfg(target_os = "macos")]
const MACOS_BUNDLE_ID: &str = "com.writ.editor";

fn main() {
    // Keeps the signature in the binary, where the app's install looks for it
    // before it replaces a file named `jotra` (ADR-017).
    std::hint::black_box(jotra_core::cli_install::CLI_SIGNATURE);

    let invocation = match args::parse_invocation(std::env::args_os()) {
        Ok(invocation) => invocation,
        Err(error) => error.exit(),
    };
    match invocation {
        Invocation::Mcp => run_mcp(),
        Invocation::Verb(verb) => run_verb(verb),
        Invocation::Open {
            paths,
            title,
            wait,
            no_open,
        } => open_paths(paths, title, wait, no_open),
    }
}

/// The file-opening path: open files or a folder, read piped stdin, or launch
/// the app.
fn open_paths(paths: Vec<OsString>, title: Option<String>, wait: bool, no_open: bool) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let stdin = stdin_kind();
    let dash_given = paths.len() == 1 && paths[0] == "-";
    if no_open && !(paths.is_empty() || dash_given) {
        exit_with(
            verbs::EXIT_USAGE,
            "--no-open is for piped text; a file given by path is already saved",
        );
    }

    let (paths, lines) = split_line_targets(&paths, &cwd);
    let target = match resolve_targets(&paths, &cwd, title) {
        Ok(t) => t,
        Err(error) => exit_with(verbs::EXIT_USAGE, error),
    };

    match target {
        OpenTarget::Files(paths) => {
            open_plan(&OpenPlan { paths, lines, wait });
        }
        OpenTarget::Workspace(dir) => {
            if wait {
                exit_with(
                    verbs::EXIT_USAGE,
                    format_args!("--wait waits for files, and {} is a folder", dir.display()),
                );
            }
            open_plan(&OpenPlan {
                paths: vec![dir],
                ..OpenPlan::default()
            });
        }
        OpenTarget::Stdin { title } => match no_path_action(stdin, dash_given) {
            NoPathAction::LaunchApp => open_plan(&OpenPlan::default()),
            NoPathAction::NothingPiped => exit_with(
                verbs::EXIT_USAGE,
                "`-` was given but nothing is piped to stdin\n\
                 Usage: jotra [PATH...]  or pipe content via stdin",
            ),
            NoPathAction::ReadStdin => {
                let content = read_piped_stdin(true).unwrap_or_default();

                if is_empty_payload(&content) {
                    if no_open {
                        write_stderr("jotra: nothing was piped, so nothing was saved\n");
                    }
                    return;
                }

                let (data_folder, notes_dir) = jotra_paths();
                let jotra_dir = data_folder.folder;
                let stem = piped_note_stem(title.as_deref(), chrono::Utc::now());
                let extension = read_files_config(&jotra_dir).default_extension;
                let dest =
                    match write_piped_note(&notes_dir, &jotra_dir, &stem, extension, &content) {
                        Ok(dest) => dest,
                        Err(error) => exit_with(
                            verbs::EXIT_FAILED,
                            format_args!(
                                "cannot write to {}: {}",
                                notes_dir.display(),
                                verbs::plain_storage_reason(&error)
                            ),
                        ),
                    };

                if no_open {
                    print_or_exit(&format!("{}\n", dest.display()));
                    return;
                }
                open_plan(&OpenPlan {
                    paths: vec![dest],
                    wait,
                    ..OpenPlan::default()
                });
            }
        },
    }
}

/// Opens `plan` in the app, through the folder the running app takes
/// requests from when it runs ([`handoff::deliver`]), and exits 1 when it was
/// not opened.
fn open_plan(plan: &OpenPlan) {
    // `open` names the app and not a copy of it. Elsewhere the started binary
    // inherits the variable and hands over to the copy on that folder itself.
    let names_folder = cfg!(target_os = "macos") && data_dir_variable().is_some();
    match handoff::deliver(
        &data_folder().folder,
        plan,
        names_folder,
        launch_jotra,
        handoff::Timings::default(),
    ) {
        Ok(Delivered::Opened | Delivered::Closed | Delivered::AppEnded) => {}
        Err(error) => exit_with(verbs::EXIT_FAILED, error),
    }
}

/// The data folder holding the index and `config.toml`, and the notes folder.
///
/// Both are resolved from the same sources in the same order the app resolves
/// them from, so the CLI and the app never disagree about where a note goes or
/// which index describes it.
/// A notes folder that cannot be resolved stops the command here rather than
/// letting it write somewhere the app would never look. The refusal names the
/// path, which is the thing the user can go and fix.
fn jotra_paths() -> (DataFolder, PathBuf) {
    let data_folder = data_folder();
    let home = dirs::home_dir();
    let configured = read_notes_root_from_config(&data_folder.folder);
    let env_override = notes_dir_variable();

    match resolve_notes_dir(
        env_override.as_deref(),
        configured.as_deref(),
        Some(&data_folder.notes_default),
        home.as_deref(),
    ) {
        Ok(notes) => (data_folder, notes),
        Err(error) => exit_with(verbs::EXIT_FAILED, error),
    }
}

/// The data folder holding the index, `config.toml` and the requests the
/// running app takes, chosen the way the app chooses it (ADR-059).
fn data_folder() -> DataFolder {
    let variable = data_dir_variable();
    let home = dirs::home_dir();
    let sources = DataFolderSources {
        variable: variable.as_deref(),
        home: home.as_deref(),
    };
    match jotra_storage::data_folder::locate_data_folder(sources) {
        Ok(folder) => folder,
        Err(error) => exit_with(verbs::EXIT_FAILED, error),
    }
}

/// The data folder the environment names, under either variable name.
fn data_dir_variable() -> Option<PathBuf> {
    read_user_variable(UserVariable::DataDir, |name| std::env::var_os(name)).map(PathBuf::from)
}

/// The notes folder the environment names, under either variable name.
fn notes_dir_variable() -> Option<String> {
    read_user_variable(UserVariable::NotesDir, |name| std::env::var_os(name))
        .and_then(|value| value.into_string().ok())
}

/// Serves the MCP server on stdio and exits. Never returns: a client owns this
/// process for as long as it holds the pipe.
///
/// The index is opened read-only and is never created here, so a folder the app
/// has not indexed yet serves its notes and refuses the index-derived tools
/// until the app builds one, rather than writing a database a second process
/// would then be sharing.
fn run_mcp() -> ! {
    let (data_folder, notes_dir) = jotra_paths();
    let jotra_dir = data_folder.folder.clone();
    // The gate reads `[mcp]` itself, on every call: this process is long-lived
    // and an approval granted in the app has to reach it without a restart
    // (ADR-031 rule 3.5). The folder is read again whenever the settings
    // change, for the same reason, unless `JOTRA_NOTES_DIR` pins it.
    let gate = Box::new(jotra_mcp::consent::ConfigGate::new(&jotra_dir));
    let app_folder = Box::new(mcp::ConfiguredAppFolder {
        jotra_dir: jotra_dir.clone(),
        notes_default: Some(data_folder.notes_default.clone()),
        home: dirs::home_dir(),
    });
    let db_path = data_folder.index.clone();
    let opened = if mcp::notes_dir_is_pinned(notes_dir_variable().as_deref()) {
        jotra_mcp::tools::ToolHost::open(&notes_dir, &db_path, &jotra_dir, app_folder, gate)
    } else {
        jotra_mcp::tools::ToolHost::open_following_app(&db_path, &jotra_dir, app_folder, gate)
    };
    let host = match opened {
        Ok(host) => host
            .with_opener(Box::new(mcp::LinkHandoff {
                jotra_dir: jotra_dir.clone(),
                launch: start_jotra_quietly,
            }))
            .with_context_source(Box::new(mcp::ContextHandoff {
                jotra_dir: jotra_dir.clone(),
            }))
            .with_review_source(Box::new(mcp::ReviewHandoff {
                jotra_dir: jotra_dir.clone(),
            })),
        Err(error) => exit_with(verbs::EXIT_FAILED, error),
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => exit_with(
            verbs::EXIT_FAILED,
            format_args!("the server could not start: {error}"),
        ),
    };
    let dialect = select_dialect(
        std::env::var_os(COMMAND_NAME_VAR).as_deref(),
        std::env::args_os().next().as_deref(),
    );
    match runtime.block_on(jotra_mcp::server::serve_stdio(host, dialect)) {
        Ok(()) => process::exit(verbs::EXIT_OK),
        Err(error) => exit_with(verbs::EXIT_FAILED, error),
    }
}

/// Runs a note verb and exits. Never returns: the verbs are a surface of their
/// own and none of them falls through to the file-opening path.
fn run_verb(verb: verbs::Verb) -> ! {
    let (data_folder, notes_dir) = jotra_paths();
    let jotra_dir = data_folder.folder.clone();
    let stdin = if verb.reads_stdin() {
        read_piped_stdin(verb.waits_for_stdin())
    } else {
        None
    };
    let context = verbs::Context {
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        notes_dir,
        db_path: data_folder.index.clone(),
        now: chrono::Utc::now(),
        default_extension: read_files_config(&jotra_dir).default_extension,
        app_notes_dir: resolve_app_notes_dir(
            &jotra_dir,
            Some(&data_folder.notes_default),
            dirs::home_dir().as_deref(),
        ),
        jotra_dir: jotra_dir.clone(),
        stdin,
    };

    let outcome = verbs::run(verb, &context);
    if outcome.code == verbs::EXIT_OK {
        if let Some(plan) = &outcome.open {
            open_plan(plan);
        }
    }
    print_or_exit(&outcome.stdout);
    write_stderr(&outcome.stderr);
    process::exit(outcome.code);
}

/// Prints `text` on stdout, and exits 1 with the reason on stderr when not all
/// of it could be written.
fn print_or_exit(text: &str) {
    if let Err(error) = write_stdout(text) {
        exit_with(
            verbs::EXIT_FAILED,
            format_args!("the output could not be written: {}", system_words(&error)),
        );
    }
}

/// Says `message` on stderr and ends the command with `code`.
fn exit_with(code: i32, message: impl Display) -> ! {
    write_stderr(&format!("jotra: {message}\n"));
    process::exit(code);
}

/// The text piped to stdin, or `None` when stdin is a terminal or nothing a
/// pipe could fill.
///
/// With `dash_given`, and for a bare `jotra`, a pipe is read until it ends,
/// however long its writer takes, and stderr says the command is waiting once
/// [`jotra_cli::PIPE_FIRST_BYTE_WAIT`] passes with nothing come. Without it, a
/// pipe with nothing in it for that long ends the command with exit 1; `-`
/// given with nothing piped exits 2. A failed read or bytes that are not text
/// end the command with exit 1. Each of these exits before anything is written.
fn read_piped_stdin(dash_given: bool) -> Option<String> {
    let wait = match verb_stdin(stdin_kind(), dash_given) {
        VerbStdin::Read(wait) => wait,
        VerbStdin::Nothing => return None,
        VerbStdin::NothingPiped => exit_with(
            verbs::EXIT_USAGE,
            "`-` was given but nothing is piped to stdin",
        ),
    };
    let piped = match read_pipe(io::stdin(), wait, || {
        write_stderr("jotra: waiting for stdin to close\n")
    }) {
        Ok(bytes) => bytes,
        Err(error) => exit_with(verbs::EXIT_FAILED, error),
    };
    match piped_text(&piped) {
        Some(text) => Some(text),
        None => exit_with(verbs::EXIT_FAILED, "stdin is not text"),
    }
}

/// The `open` command that starts the app on the data folder this command
/// uses ([`jotra_cli::macos_open_args`]).
#[cfg(target_os = "macos")]
fn macos_open(paths: &[PathBuf]) -> process::Command {
    let named = data_dir_variable().map(|_| {
        let folder = data_folder().folder;
        std::path::absolute(&folder).unwrap_or(folder)
    });
    let mut command = process::Command::new("open");
    command.args(macos_open_args(MACOS_BUNDLE_ID, named.as_deref(), paths));
    command
}

/// Starts Jotra with nothing to open, for `jotra mcp`, answering whether it did.
///
/// Every stream of the started process is closed: this process's stdout is
/// the protocol, and a byte from anything else on it ends the client's
/// session.
#[cfg(target_os = "macos")]
fn start_jotra_quietly() -> bool {
    macos_open(&[])
        .stdin(process::Stdio::null())
        .stdout(process::Stdio::null())
        .stderr(process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Starts Jotra with nothing to open, for `jotra mcp`, answering whether it did.
///
/// Every stream of the started process is closed: this process's stdout is
/// the protocol, and a byte from anything else on it ends the client's
/// session.
#[cfg(not(target_os = "macos"))]
fn start_jotra_quietly() -> bool {
    let current_exe = std::env::current_exe().ok();
    let env_override = gui_bin_variable();
    let GuiLaunch::Binary(bin) = resolve_gui_launch(
        env_override.as_deref(),
        current_exe.as_deref(),
        recorded_app_image,
    ) else {
        return false;
    };
    let mut command = process::Command::new(bin);
    remove_gui_bin_variable(&mut command);
    command
        .stdin(process::Stdio::null())
        .stdout(process::Stdio::null())
        .stderr(process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.spawn().is_ok()
}

/// Open `paths` in Jotra, or launch Jotra with no document when `paths` is empty.
#[cfg(target_os = "macos")]
fn launch_jotra(paths: &[PathBuf]) {
    match macos_open(paths).status() {
        Ok(status) if status.success() => {}
        // `open` has already written its own diagnostic to stderr.
        Ok(_) => process::exit(1),
        Err(error) => exit_with(
            verbs::EXIT_FAILED,
            format_args!("could not open the Jotra app: {error}"),
        ),
    }
}

/// Open `paths` in Jotra, or launch Jotra with no document when `paths` is empty.
///
/// The application registers its file associations at `Alternate` rank, so the
/// desktop default handler for a path is generally not Jotra. The resolved
/// binary is launched directly; a running instance picks the paths up through
/// tauri-plugin-single-instance.
#[cfg(not(target_os = "macos"))]
fn launch_jotra(paths: &[PathBuf]) {
    let current_exe = std::env::current_exe().ok();
    let env_override = gui_bin_variable();

    match resolve_gui_launch(
        env_override.as_deref(),
        current_exe.as_deref(),
        recorded_app_image,
    ) {
        GuiLaunch::Binary(bin) => spawn_gui(&bin, paths),
        GuiLaunch::OsDefault => {
            if paths.is_empty() {
                exit_with(
                    verbs::EXIT_FAILED,
                    format_args!(
                        "could not locate the Jotra app\n\
                         Set {GUI_BIN_ENV} to the Jotra app binary so the jotra command can launch it."
                    ),
                );
            }
            write_stderr(
                "jotra: could not locate the Jotra app, opening with the desktop default\n",
            );
            for path in paths {
                open_with_os_default(path);
            }
        }
    }
}

/// The AppImage the app recorded in the data folder this command uses.
#[cfg(not(target_os = "macos"))]
fn recorded_app_image() -> Option<PathBuf> {
    let variable = data_dir_variable();
    let home = dirs::home_dir();
    let sources = DataFolderSources {
        variable: variable.as_deref(),
        home: home.as_deref(),
    };
    let data_folder = jotra_storage::data_folder::locate_data_folder(sources).ok()?;
    jotra_storage::app_image::recorded_app_image(&data_folder.folder)
}

/// The app binary the environment names, under either variable name.
#[cfg(not(target_os = "macos"))]
fn gui_bin_variable() -> Option<PathBuf> {
    read_user_variable(UserVariable::GuiBin, |name| std::env::var_os(name)).map(PathBuf::from)
}

/// Keeps both names of the app-binary variable from the app `command` starts.
#[cfg(not(target_os = "macos"))]
fn remove_gui_bin_variable(command: &mut process::Command) {
    for name in UserVariable::GuiBin.names() {
        command.env_remove(name);
    }
}

/// How long to watch a spawned app process before treating it as started.
#[cfg(not(target_os = "macos"))]
const STARTUP_WINDOW: Duration = Duration::from_millis(300);

#[cfg(not(target_os = "macos"))]
fn spawn_gui(bin: &Path, paths: &[PathBuf]) {
    let mut command = process::Command::new(bin);
    // A launcher named by JOTRA_GUI_BIN may run this CLI in turn, which would
    // resolve the same launcher again if the variable were inherited.
    remove_gui_bin_variable(&mut command);
    command
        .args(paths)
        .stdin(process::Stdio::null())
        .stdout(process::Stdio::null())
        .stderr(process::Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => exit_with(
            verbs::EXIT_FAILED,
            format_args!("could not launch {}: {error}", bin.display()),
        ),
    };

    thread::sleep(STARTUP_WINDOW);
    if let Ok(Some(status)) = child.try_wait() {
        if is_failed_startup(Some(status.success())) {
            exit_with(
                verbs::EXIT_FAILED,
                format_args!(
                    "{} exited without opening anything ({status})",
                    bin.display()
                ),
            );
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn open_with_os_default(path: &Path) {
    if let Err(error) = process::Command::new("xdg-open").arg(path).status() {
        exit_with(
            verbs::EXIT_FAILED,
            format_args!("failed to open {}: {error}", path.display()),
        );
    }
}

#[cfg(windows)]
fn open_with_os_default(path: &Path) {
    if let Err(code) = jotra_cli::shell_open(path) {
        exit_with(
            verbs::EXIT_FAILED,
            format_args!("failed to open {} (error {code})", path.display()),
        );
    }
}
