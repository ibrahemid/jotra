//! One Jotra per data folder: what a second launch does, and how the running
//! one hears it (ADR-033, amended 2026-10-14).
//!
//! `run` claims the folder before anything opens the database
//! ([`jotra_storage::instance::acquire`]). A launch that finds it held leaves
//! its paths as a request and waits for the running instance to take it; the
//! login item's asks for nothing and only waits. A relaunch races the process
//! it replaces, which still holds the folder while it exits, so the wait also
//! watches the lock: the moment it comes free the waiting launch claims it and
//! starts as the running instance itself. A process that is quitting stops
//! taking requests for the same reason.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use jotra_core::data_folder::DataFolderOrigin;
use jotra_core::file_ops::{arg_folder_from_iter, arg_paths_from_iter};
use jotra_core::instance::{held_folder_refusal, on_held_folder, Ask, HeldFolder, OpenRequest};
use jotra_core::notes::containment::lookup;
use jotra_core::startup::{args_read_in, is_login_launch, second_launch_asks, FolderAsk};
use jotra_storage::instance::{
    acquire, is_held, requests_dir, send_request, take_requests, InstanceLock, InstanceLockError,
};
use notify::{RecommendedWatcher, RecursiveMode};
use notify_debouncer_mini::{new_debouncer, DebounceEventResult, Debouncer};
use tauri::{AppHandle, Manager};
use tracing::{error, info};

use crate::commands::workspace::spawn_folder_watch;
use crate::events::{emit_event, JotraFrontendEvent};
use crate::poison::recover_poison;
use crate::startup::{ask_for_folder, open_asked_folder, AskedFolder};
use crate::state::AppState;

/// How long a second launch waits for the running instance to take its
/// request before it gives up and exits.
pub const HANDOVER_WAIT: Duration = Duration::from_secs(5);

/// How often the waiting launch looks.
pub const HANDOVER_POLL: Duration = Duration::from_millis(50);

/// How long the running instance's watcher coalesces request files.
const REQUEST_DEBOUNCE: Duration = Duration::from_millis(100);

/// How long a request waits for the files of the one before it to answer.
const REQUEST_ANSWER_LIMIT: Duration = Duration::from_millis(500);

/// What came of a launch that found the folder held.
#[derive(Debug)]
pub enum Handover {
    /// The running instance took the request.
    Delivered,
    /// The holder exited while this launch waited, and this launch now holds
    /// the folder: it starts as the running instance.
    TookOver(InstanceLock),
    /// Nothing took the request in time. It stays on disk for the running
    /// instance to find while it is still fresh.
    Unanswered,
    /// The request could not be written.
    NotSent,
}

/// Milliseconds since the Unix epoch, the stamp a request carries.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as i64)
        .unwrap_or(0)
}

/// The files a launch was given, then the folder, resolved against this
/// process's working folder ([`arg_paths_from_iter`], [`arg_folder_from_iter`]):
/// the running instance has a working folder of its own.
pub fn launch_paths<I>(args: I) -> Vec<String>
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().collect();
    let folder = arg_folder_from_iter(args.iter().cloned());
    arg_paths_from_iter(args)
        .into_iter()
        .chain(folder)
        .filter_map(|path| path.to_str().map(String::from))
        .collect()
}

/// Leaves `paths` and `links` for the process holding `jotra_dir` and waits up
/// to `wait` for them to be taken, claiming the folder instead if its holder
/// exits first.
pub fn hand_over(
    jotra_dir: &Path,
    paths: Vec<String>,
    links: Vec<String>,
    wait: Duration,
    poll: Duration,
) -> Handover {
    let request = OpenRequest {
        paths,
        sent_at_ms: now_ms(),
        links,
        ..OpenRequest::default()
    };
    let sent = match send_request(jotra_dir, &request) {
        Ok(sent) => sent,
        Err(error) => {
            eprintln!("jotra: could not reach the running Jotra: {error}");
            return Handover::NotSent;
        }
    };
    let deadline = Instant::now() + wait;
    loop {
        if !sent.exists() {
            return Handover::Delivered;
        }
        if let Ok(lock) = acquire(jotra_dir) {
            // Taken by nobody who is still running: this process opens the
            // paths itself, as the instance it now is.
            let _ = std::fs::remove_file(&sent);
            return Handover::TookOver(lock);
        }
        if Instant::now() >= deadline {
            return Handover::Unanswered;
        }
        std::thread::sleep(poll);
    }
}

/// Claims `jotra_dir` for this launch, or hands its arguments to the instance
/// holding it and ends the process. The login item's launch has none to hand
/// over ([`take_over_or_exit`]).
///
/// Returns the lock to hold for the life of the process, or `None` with the
/// reason when the folder cannot be locked at all (a filesystem without
/// advisory locks): Jotra then runs as it did before the lock existed, and the
/// caller logs why once logging is up.
pub fn claim_or_hand_over(jotra_dir: &Path) -> Result<InstanceLock, InstanceLockError> {
    match acquire(jotra_dir) {
        Err(InstanceLockError::Held) => {}
        claimed => return claimed,
    }
    let args = launch_args();
    if !second_launch_asks(&args) {
        return Ok(take_over_or_exit(jotra_dir));
    }
    let (paths, links) = launch_targets(args);
    hand_over_or_exit(jotra_dir, paths, links)
}

/// What claiming the folder for the app's own launch came to.
pub struct LaunchClaim {
    /// [`claim_or_hand_over`]'s answer.
    pub lock: Result<InstanceLock, InstanceLockError>,
    /// The context the app is built from, handed back unused.
    pub context: tauri::Context<tauri::Wry>,
    /// The login item started Jotra, so the window stays hidden until something
    /// asks for it. A launch that took the folder over from a running Jotra
    /// shows it: that one started itself again after an update.
    pub starts_hidden: bool,
}

/// [`claim_or_hand_over`] for the app's own launch.
///
/// A `tauri dev` build on the home folder ends with [`held_folder_refusal`]
/// instead of handing its paths to the installed app ([`on_held_folder`]). On
/// macOS a launch with no paths on its command line may have been handed files
/// by an Apple Event, which arrives only once an event loop runs, so the
/// launch runs one from `context` to hear it before handing over
/// ([`hand_over_apple_event_opens`]).
pub fn claim_for_launch(
    jotra_dir: &Path,
    origin: DataFolderOrigin,
    context: tauri::Context<tauri::Wry>,
) -> LaunchClaim {
    let args = launch_args();
    match acquire(jotra_dir) {
        Err(InstanceLockError::Held) => {}
        claimed => {
            return LaunchClaim {
                lock: claimed,
                context,
                starts_hidden: is_login_launch(&args),
            }
        }
    }
    if on_held_folder(tauri::is_dev(), origin) == HeldFolder::Refuse {
        eprintln!("{}", held_folder_refusal(jotra_dir));
        std::process::exit(1)
    }
    if !second_launch_asks(&args) {
        let is_jotra_running = is_held(jotra_dir);
        return LaunchClaim {
            lock: Ok(take_over_or_exit(jotra_dir)),
            context,
            starts_hidden: !is_jotra_running,
        };
    }
    let (paths, links) = launch_targets(args);
    #[cfg(target_os = "macos")]
    if paths.is_empty() && links.is_empty() {
        hand_over_apple_event_opens(jotra_dir, context)
    }
    LaunchClaim {
        lock: hand_over_or_exit(jotra_dir, paths, links),
        context,
        starts_hidden: false,
    }
}

/// This launch's command line, without the program.
fn launch_args() -> Vec<OsString> {
    std::env::args_os().skip(1).collect()
}

/// The files and `jotra://` links among `args`.
fn launch_targets(args: Vec<OsString>) -> (Vec<String>, Vec<String>) {
    let links = jotra_core::jotra_link::link_args(args.iter().cloned());
    (launch_paths(args), links)
}

/// What a second launch the single-instance plugin stopped asks of this
/// instance, from its command line `argv` and the folder `cwd` it ran in.
/// `None` when it asks for nothing ([`second_launch_asks`]).
pub fn second_launch_request(argv: Vec<String>, cwd: &str) -> Option<OpenRequest> {
    let args: Vec<OsString> = argv.into_iter().skip(1).map(OsString::from).collect();
    if !second_launch_asks(&args) {
        return None;
    }
    Some(OpenRequest {
        links: jotra_core::jotra_link::link_args(args.iter().cloned()),
        paths: launch_paths(args_read_in(Path::new(cwd), args)),
        ..OpenRequest::default()
    })
}

/// Waits for the instance holding `jotra_dir` to exit and claims the folder,
/// or ends the process without asking it for anything.
///
/// The folder comes free when that instance is on its way out, and when it was
/// only a command looking whether Jotra runs ([`is_held`]).
fn take_over_or_exit(jotra_dir: &Path) -> InstanceLock {
    let deadline = Instant::now() + HANDOVER_WAIT;
    loop {
        if let Ok(lock) = acquire(jotra_dir) {
            return lock;
        }
        if Instant::now() >= deadline {
            std::process::exit(0);
        }
        std::thread::sleep(HANDOVER_POLL);
    }
}

/// [`hand_over`] with the launch's own waits, ending the process unless the
/// holder exited and this launch now holds the folder.
fn hand_over_or_exit(
    jotra_dir: &Path,
    paths: Vec<String>,
    links: Vec<String>,
) -> Result<InstanceLock, InstanceLockError> {
    match hand_over(jotra_dir, paths, links, HANDOVER_WAIT, HANDOVER_POLL) {
        Handover::TookOver(lock) => Ok(lock),
        Handover::Delivered => std::process::exit(0),
        Handover::Unanswered => {
            eprintln!("jotra: the running Jotra did not answer; it opens the files when it can");
            std::process::exit(0)
        }
        Handover::NotSent => std::process::exit(1),
    }
}

/// How long a launch that found its folder held waits, once its event loop is
/// up, for the files an Apple Event hands it.
#[cfg(target_os = "macos")]
const APPLE_EVENT_WAIT: Duration = Duration::from_millis(500);

/// Runs a windowless event loop from `context` to hear the files and links an
/// Apple Event hands this launch, hands them to the instance holding
/// `jotra_dir`, and ends the process.
///
/// A holder that exits during the hand-over leaves this process holding the
/// folder with its one event loop already spent, so the launch starts the
/// bundle again with what it was handed ([`reopen_arguments`]).
#[cfg(target_os = "macos")]
fn hand_over_apple_event_opens(jotra_dir: &Path, mut context: tauri::Context<tauri::Wry>) -> ! {
    use std::sync::{Arc, Once};

    context.config_mut().app.windows.clear();
    let mut app = match tauri::Builder::default().build(context) {
        Ok(app) => app,
        Err(error) => {
            eprintln!("jotra: files handed to this launch could not be read: {error}");
            reopen_or_exit(jotra_dir, Vec::new(), Vec::new())
        }
    };
    app.set_activation_policy(tauri::ActivationPolicy::Accessory);
    let answered = Arc::new(Once::new());
    let jotra_dir = jotra_dir.to_path_buf();
    app.run(move |_, event| match event {
        tauri::RunEvent::Opened { urls } => {
            let (paths, links) = opened_targets(&urls);
            answered.call_once(|| reopen_or_exit(&jotra_dir, paths, links));
        }
        tauri::RunEvent::Ready => {
            let (answered, jotra_dir) = (Arc::clone(&answered), jotra_dir.clone());
            std::thread::spawn(move || {
                std::thread::sleep(APPLE_EVENT_WAIT);
                answered.call_once(|| reopen_or_exit(&jotra_dir, Vec::new(), Vec::new()));
            });
        }
        _ => {}
    });
    std::process::exit(0)
}

/// [`hand_over_or_exit`] for a launch whose event loop is spent: one that ends
/// up holding the folder opens the bundle again with `paths` and `links`.
#[cfg(target_os = "macos")]
fn reopen_or_exit(jotra_dir: &Path, paths: Vec<String>, links: Vec<String>) -> ! {
    let Ok(lock) = hand_over_or_exit(jotra_dir, paths.clone(), links.clone()) else {
        std::process::exit(1)
    };
    drop(lock);
    let bundle = std::env::current_exe()
        .ok()
        .and_then(|exe| jotra_core::bundle_rename::bundle_of_executable(&exe));
    let Some(bundle) = bundle else {
        eprintln!("jotra: this copy is not in an app bundle, so it cannot start again");
        std::process::exit(1)
    };
    let env = jotra_core::bundle_rename::relaunch_environment(std::env::vars_os());
    let targets: Vec<String> = paths.into_iter().chain(links).collect();
    match std::process::Command::new("/usr/bin/open")
        .args(reopen_arguments(&bundle, &env, &targets))
        .status()
    {
        Ok(status) if status.success() => std::process::exit(0),
        Ok(status) => {
            eprintln!("jotra: open could not start {}: {status}", bundle.display());
            std::process::exit(1)
        }
        Err(error) => {
            eprintln!("jotra: open could not start {}: {error}", bundle.display());
            std::process::exit(1)
        }
    }
}

/// The files and the `jotra://` links among the URLs an Apple Event opened.
pub fn opened_targets(urls: &[url::Url]) -> (Vec<String>, Vec<String>) {
    let paths = urls
        .iter()
        .filter(|url| url.scheme() == "file")
        .filter_map(|url| url.to_file_path().ok())
        .filter_map(|path| path.to_str().map(String::from))
        .collect();
    let links = urls
        .iter()
        .map(url::Url::as_str)
        .filter(|url| jotra_core::jotra_link::is_jotra_link(url))
        .map(String::from)
        .collect();
    (paths, links)
}

/// The `open` arguments that start `bundle` as a new instance with `env` and
/// hand it `targets` as an Apple Event, the way Finder hands a file.
pub fn reopen_arguments(
    bundle: &Path,
    env: &[(OsString, OsString)],
    targets: &[String],
) -> Vec<OsString> {
    let mut args = vec![OsString::from("-n")];
    for (name, value) in env {
        let mut entry = name.clone();
        entry.push("=");
        entry.push(value);
        args.extend([OsString::from("--env"), entry]);
    }
    args.extend([OsString::from("-a"), bundle.as_os_str().to_owned()]);
    args.extend(targets.iter().map(OsString::from));
    args
}

/// What a forwarded request asks the frontend to open, as authorized and
/// resolved paths with the line each one carries.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ForwardedOpens {
    /// The paths, resolved the way a launch argument is.
    pub paths: Vec<String>,
    /// The line to show for a path, keyed by the resolved path.
    pub lines: BTreeMap<String, u32>,
}

/// Authorizes and resolves each path of `request` as a launch argument is,
/// keeping its line beside the path it resolved to.
///
/// Each path is resolved on its own, so a refused path drops out with its
/// line rather than handing its line to the path after it.
pub fn authorize_request(state: &AppState, request: &OpenRequest) -> ForwardedOpens {
    let mut opens = ForwardedOpens::default();
    for raw in &request.paths {
        let resolved = crate::startup::authorize_and_canonicalize(
            &state.authorized_paths,
            std::slice::from_ref(raw),
        );
        let Some(path) = resolved.into_iter().next() else {
            continue;
        };
        if let Some(line) = request.lines.get(raw) {
            opens.lines.insert(path.clone(), *line);
        }
        opens.paths.push(path);
    }
    opens
}

/// Records the `jotra --wait` a request carries against the files it opens,
/// answering it at once when none of them could be opened.
pub fn register_wait(state: &AppState, request: &OpenRequest, opens: &ForwardedOpens) {
    let Some(token) = request.wait_token() else {
        return;
    };
    let keys = wait_keys(opens.paths.clone());
    let answer_now =
        recover_poison(state.cli_waits.lock(), "instance::register_wait").register(token, keys);
    if answer_now {
        jotra_storage::instance::release_wait(&state.jotra_dir, token);
    }
}

/// How long a close waits to hear where its files are, all of them together.
const WAIT_KEY_LIMIT: Duration = Duration::from_millis(250);

/// `paths` as the waits compare them ([`wait_key`]), looked up with none of
/// them waited for longer than [`WAIT_KEY_LIMIT`]. One on a disk that does not
/// answer keeps its spelling, which is the one its tab was opened under.
///
/// Called with no lock held: it asks the disk.
fn wait_keys(paths: Vec<String>) -> Vec<String> {
    let deadline = Instant::now() + WAIT_KEY_LIMIT;
    let keys = lookup::ask_each(paths.clone(), deadline, |path: String| wait_key(&path));
    paths
        .into_iter()
        .zip(keys)
        .map(|(path, key)| key.unwrap_or(path))
        .collect()
}

/// A path as the waits compare it: resolved the way an open resolves it, so a
/// tab's file and a request's path name one file the same way on every
/// platform.
///
/// A file no longer at the path, one just renamed or deleted, is named by its
/// resolved folder and its name.
fn wait_key(path: &str) -> String {
    let path = Path::new(path);
    if let Ok(resolved) = crate::security::canonicalize_for_authorization(path) {
        return resolved;
    }
    path.parent()
        .zip(path.file_name())
        .and_then(|(parent, name)| {
            let folder = crate::security::canonicalize_root(parent).ok()?;
            folder.join(name).into_os_string().into_string().ok()
        })
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Moves every `jotra --wait` on the file at `from` to `to`, where its tab
/// now shows it: closing that tab answers the command.
pub fn tab_moved(state: &AppState, from: &Path, to: &Path) {
    if recover_poison(state.cli_waits.lock(), "instance::tab_moved").is_empty() {
        return;
    }
    let keys = wait_keys(
        [from, to]
            .map(|path| path.to_string_lossy().into_owned())
            .to_vec(),
    );
    recover_poison(state.cli_waits.lock(), "instance::tab_moved").moved(&keys[0], &keys[1]);
}

/// Answers every `jotra --wait` whose last file is among `paths`, files the
/// window was handed and opened no tab for: a file the person declined to
/// open, or one Jotra refused.
///
/// A file an open tab still shows is left waiting for that tab.
pub fn tabs_not_opened(state: &AppState, paths: &[String]) {
    if paths.is_empty()
        || recover_poison(state.cli_waits.lock(), "instance::tabs_not_opened").is_empty()
    {
        return;
    }
    let unopened: Vec<String> = {
        let store = recover_poison(state.store.lock(), "instance::tabs_not_opened");
        paths
            .iter()
            .filter(|path| matches!(store.find_active_by_source_path(path), Ok(None)))
            .cloned()
            .collect()
    };
    tabs_closed(state, &unopened);
}

/// Answers every `jotra --wait` whose last file is among `closed`, the files
/// whose last tab has just closed.
///
/// Called after the close has let go of the store and the note's turn, so the
/// file's last write has landed before the waiting command returns.
pub fn tabs_closed(state: &AppState, closed: &[String]) {
    if closed.is_empty()
        || recover_poison(state.cli_waits.lock(), "instance::tabs_closed").is_empty()
    {
        return;
    }
    let keys = wait_keys(closed.to_vec());
    let answered = recover_poison(state.cli_waits.lock(), "instance::tabs_closed")
        .closed(keys.iter().map(String::as_str));
    for token in answered {
        info!("a waiting jotra command was answered");
        jotra_storage::instance::release_wait(&state.jotra_dir, &token);
    }
}

/// The folder among `paths`, the last when there are several, and the other
/// paths in the order they came. One folder is open at a time (ADR-016), so a
/// folder before the last is left out.
fn take_folder(paths: Vec<String>) -> (Option<String>, Vec<String>) {
    let is_folder = |path: &String| lookup::metadata(Path::new(path)).is_ok_and(|at| at.is_dir());
    let (mut folders, files): (Vec<String>, Vec<String>) = paths.into_iter().partition(is_folder);
    (folders.pop(), files)
}

/// The opens of a forwarded request the frontend should be told about now, or
/// `None` when there is nothing to tell yet.
///
/// A folder is opened here and announced by its own event, so it is neither
/// authorized nor parked. Each file is authorized and resolved as a launch
/// argument is ([`authorize_request`]). Before the frontend is ready they are
/// parked with the rest of the launch's opens, their lines beside them, and
/// delivered when it is.
pub fn route_forwarded(state: &AppState, request: &OpenRequest) -> Option<ForwardedOpens> {
    route_asked(state, request, &ask_for_folder(state)).opens
}

/// What the paths of a forwarded request came to.
#[derive(Debug, Default)]
struct Routed {
    /// What came of its folder, when it names one.
    folder: Option<AskedFolder>,
    names_files: bool,
    /// The opens the frontend should be told about now.
    opens: Option<ForwardedOpens>,
}

/// [`route_forwarded`] for a request that `asked` a while ago.
fn route_asked(state: &AppState, request: &OpenRequest, asked: &FolderAsk) -> Routed {
    if request.paths.is_empty() {
        return Routed::default();
    }
    let (folder, files) = take_folder(request.paths.clone());
    let folder = folder.map(|folder| open_asked_folder(state, asked, Path::new(&folder)));
    Routed {
        folder,
        names_files: !files.is_empty(),
        opens: route_files(
            state,
            &OpenRequest {
                paths: files,
                ..request.clone()
            },
        ),
    }
}

/// [`route_forwarded`] for a request that names files alone.
fn route_files(state: &AppState, request: &OpenRequest) -> Option<ForwardedOpens> {
    let opens = authorize_request(state, request);
    register_wait(state, request, &opens);
    if opens.paths.is_empty() {
        return None;
    }
    info!(
        count = opens.paths.len(),
        "files forwarded from a second launch"
    );
    // The flag is read under the lock it is flipped under
    // ([`crate::startup::mark_ready_and_drain`]), and the lines are there
    // before the drain can take the files.
    let mut pending = recover_poison(state.pending_opens.lock(), "instance::route_forwarded");
    if state.frontend_ready.load(Ordering::SeqCst) {
        return Some(opens);
    }
    pending.extend(opens.paths);
    recover_poison(state.pending_lines.lock(), "instance::route_forwarded").extend(opens.lines);
    None
}

/// Opens what a second launch or a `jotra` command `asked` for, follows the
/// `jotra://` links it carries, and brings the window forward, unless all of it
/// was a folder that came too late to open.
pub fn deliver_forwarded(app: &AppHandle, request: &OpenRequest, asked: &FolderAsk) {
    let state = app.state::<AppState>();
    let routed = route_asked(&state, request, asked);
    if let Some(opens) = routed.opens {
        let _ = emit_event(
            app,
            JotraFrontendEvent::PendingOpens {
                paths: opens.paths,
                lines: opens.lines,
            },
        );
    }
    if routed.folder == Some(AskedFolder::Opened) {
        spawn_folder_watch(app);
    }
    crate::links::follow(app, &request.links, false);
    let is_left = routed.folder == Some(AskedFolder::StaysClosed);
    if !is_left || routed.names_files || !request.links.is_empty() {
        bring_forward(app);
    }
}

/// Opens what the arguments of a second launch ask for, handed over on the main
/// thread on Windows: reading them asks the disk, which that thread does not
/// wait on (ADR-047).
pub fn take_second_launch(app: &AppHandle, argv: Vec<String>, cwd: String) {
    let app = app.clone();
    let asked = ask_for_folder(&app.state::<AppState>());
    tauri::async_runtime::spawn_blocking(move || {
        if let Some(request) = second_launch_request(argv, &cwd) {
            deliver_forwarded(&app, &request, &asked);
        }
    });
}

/// Does everything `request` `asked` for.
fn take_request(app: &AppHandle, request: &OpenRequest, asked: &FolderAsk) {
    for ask in request.asks(now_ms()) {
        match ask {
            Ask::Context(ask) => crate::open_context::answer_ask(app, ask),
            Ask::Review(ask) => {
                crate::write_review::show_review(app, ask, request.sent_at_ms, now_ms())
            }
            Ask::ReviewWithdrawn(ask) => crate::write_review::withdraw_review(app, ask),
            Ask::Rewrite(ask) => crate::rewrite_order::start_order(app, ask),
            Ask::Window => deliver_forwarded(app, request, asked),
        }
    }
}

/// Shows the main window, out of the Dock or the taskbar, and focuses it.
pub fn bring_forward(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Takes every request waiting in `jotra_dir` and hands each fresh one to
/// `deliver`, returning how many were delivered.
///
/// A process that is `leaving` takes nothing: the launch waiting on its
/// request claims the folder once this one has gone, and opens the paths
/// itself.
pub fn drain_requests(
    jotra_dir: &Path,
    now_ms: i64,
    leaving: bool,
    mut deliver: impl FnMut(OpenRequest),
) -> usize {
    if leaving {
        return 0;
    }
    let mut delivered = 0;
    for request in take_requests(jotra_dir) {
        if !request.is_fresh(now_ms) {
            info!("an open request older than a minute was dropped");
            if let Some(token) = request.wait_token() {
                jotra_storage::instance::release_wait(jotra_dir, token);
            }
            continue;
        }
        deliver(request);
        delivered += 1;
    }
    delivered
}

/// Owner of the requests watcher. Held in Tauri's managed state so the watch
/// lives as long as the app.
pub struct OpenRequestWatcher {
    _debouncer: Debouncer<RecommendedWatcher>,
}

/// Watches `<jotra_dir>/open-requests/` for a second launch's requests, and
/// takes what is already waiting there.
pub fn start_open_request_watcher(
    app: AppHandle,
    jotra_dir: PathBuf,
) -> Result<OpenRequestWatcher, Box<dyn std::error::Error>> {
    let (quitting, asked_of) = (app.clone(), app.clone());
    watch_requests(
        jotra_dir,
        move || quitting.state::<AppState>().quit.has_begun(),
        move || ask_for_folder(&asked_of.state::<AppState>()),
        move |request, asked| take_request(&app, request, asked),
    )
}

/// [`start_open_request_watcher`] with what is done for a request handed in,
/// and the place it has among the others, taken in the order they were sent.
///
/// Each request is done on a thread of its own, and the next one waits for it
/// no longer than [`REQUEST_ANSWER_LIMIT`]: a file on a share that stopped
/// answering would keep every later `jotra` command waiting (ADR-047).
fn watch_requests<P: Send + 'static>(
    jotra_dir: PathBuf,
    is_leaving: impl Fn() -> bool + Send + 'static,
    take_place: impl Fn() -> P + Send + 'static,
    take: impl Fn(&OpenRequest, &P) + Send + Sync + 'static,
) -> Result<OpenRequestWatcher, Box<dyn std::error::Error>> {
    let dir = requests_dir(&jotra_dir);
    std::fs::create_dir_all(&dir)?;
    let (tx, rx) = mpsc::channel::<DebounceEventResult>();
    let mut debouncer = new_debouncer(REQUEST_DEBOUNCE, tx)?;
    debouncer
        .watcher()
        .watch(&dir, RecursiveMode::NonRecursive)?;

    let take = Arc::new(take);
    std::thread::spawn(move || {
        let drain = || {
            drain_requests(&jotra_dir, now_ms(), is_leaving(), |request| {
                let (take, place) = (Arc::clone(&take), take_place());
                let deadline = Instant::now() + REQUEST_ANSWER_LIMIT;
                if lookup::ask(deadline, move || take(&request, &place)).is_none() {
                    info!("what a request names has not answered; it opens once it does");
                }
            });
        };
        // Registered first, then read: a request written in between is in
        // the folder for this look, and anything later raises an event.
        drain();
        while let Ok(result) = rx.recv() {
            match result {
                Ok(_) => drain(),
                Err(e) => error!("open request watcher error: {:?}", e),
            }
        }
    });

    Ok(OpenRequestWatcher {
        _debouncer: debouncer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jotra_storage::instance::{acquire, send_request};
    use std::sync::atomic::AtomicU64;

    #[test]
    fn the_files_and_links_an_apple_event_opens_are_told_apart() {
        let file = std::env::temp_dir().join("Plan.md");
        let urls = vec![
            url::Url::from_file_path(&file).expect("a file url"),
            url::Url::parse("jotra://open?path=Plan.md").expect("a link"),
            url::Url::parse("https://example.com/").expect("another url"),
        ];

        let (paths, links) = opened_targets(&urls);

        assert_eq!(paths, vec![file.to_string_lossy().into_owned()]);
        assert_eq!(links, vec!["jotra://open?path=Plan.md".to_string()]);
    }

    #[test]
    fn the_last_folder_is_taken_out_of_the_paths_and_the_rest_keep_their_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let at = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        for folder in ["first", "last"] {
            std::fs::create_dir(at(folder)).expect("folder");
        }
        std::fs::write(at("b.md"), "b").expect("file");

        let (folder, files) = take_folder(vec![at("first"), at("b.md"), at("last"), at("gone.md")]);

        assert_eq!(folder, Some(at("last")));
        assert_eq!(files, [at("b.md"), at("gone.md")]);
        assert_eq!(
            take_folder(vec![at("b.md")]),
            (None, vec![at("b.md")]),
            "no folder is taken where there is none"
        );
    }

    #[test]
    fn a_launch_left_holding_the_folder_reopens_the_bundle_with_what_it_was_handed() {
        let bundle = Path::new("/Applications/Jotra.app");
        let env = vec![(
            OsString::from("JOTRA_DATA_DIR"),
            OsString::from("/tmp/data"),
        )];
        let targets = vec!["/notes/Plan.md".to_string()];

        let args = reopen_arguments(bundle, &env, &targets);

        let expected: Vec<OsString> = [
            "-n",
            "--env",
            "JOTRA_DATA_DIR=/tmp/data",
            "-a",
            "/Applications/Jotra.app",
            "/notes/Plan.md",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        assert_eq!(args, expected);
    }

    #[test]
    fn a_launch_finding_the_folder_held_is_answered_when_its_request_is_taken() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _running = acquire(dir.path()).expect("running instance");
        let jotra_dir = dir.path().to_path_buf();
        let taker = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if !take_requests(&jotra_dir).is_empty() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let outcome = hand_over(
            dir.path(),
            vec!["/notes/a.md".to_string()],
            Vec::new(),
            Duration::from_secs(5),
            Duration::from_millis(10),
        );
        taker.join().expect("taker");
        assert!(matches!(outcome, Handover::Delivered), "{outcome:?}");
    }

    #[test]
    fn a_launch_claims_the_folder_when_its_holder_exits_mid_wait() {
        let dir = tempfile::tempdir().expect("tempdir");
        let running = acquire(dir.path()).expect("running instance");
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(running);
        });
        let outcome = hand_over(
            dir.path(),
            vec!["/notes/a.md".to_string()],
            Vec::new(),
            Duration::from_secs(5),
            Duration::from_millis(10),
        );
        releaser.join().expect("releaser");
        assert!(matches!(outcome, Handover::TookOver(_)), "{outcome:?}");
        assert!(
            take_requests(dir.path()).is_empty(),
            "the launch that took over removes its own request"
        );
    }

    #[test]
    fn a_launch_nobody_answers_leaves_its_request_and_gives_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _running = acquire(dir.path()).expect("running instance");
        let outcome = hand_over(
            dir.path(),
            vec!["/notes/a.md".to_string()],
            Vec::new(),
            Duration::from_millis(60),
            Duration::from_millis(10),
        );
        assert!(matches!(outcome, Handover::Unanswered), "{outcome:?}");
        assert_eq!(take_requests(dir.path()).len(), 1);
    }

    fn argv(args: &[&str]) -> Vec<String> {
        std::iter::once(&"jotra-tauri")
            .chain(args)
            .map(|arg| arg.to_string())
            .collect()
    }

    #[test]
    fn a_second_launch_has_its_paths_read_in_the_folder_it_ran_in() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (file, folder) = (dir.path().join("plan.md"), dir.path().join("notes"));
        std::fs::write(&file, "plan").expect("file");
        std::fs::create_dir(&folder).expect("folder");
        let links = ["jotra://open?path=Plan.md", "jotra:new?name=Plan"];

        let request = second_launch_request(
            argv(&["plan.md", links[0], "notes", links[1]]),
            &dir.path().to_string_lossy(),
        )
        .expect("it asks for something");

        let absolute = launch_paths([file.into_os_string(), folder.into_os_string()]);
        assert_eq!(absolute.len(), 2);
        assert_eq!(request.paths, absolute);
        assert_eq!(request.links, links);
    }

    #[test]
    fn a_second_launch_by_the_login_item_has_no_request() {
        assert_eq!(second_launch_request(argv(&["--login"]), "/"), None);
        assert!(second_launch_request(argv(&[]), "/").is_some());
    }

    /// A request for the file at `path`, left in `jotra_dir` now.
    fn leave_request(jotra_dir: &Path, path: &str) {
        let request = OpenRequest {
            paths: vec![path.to_string()],
            sent_at_ms: now_ms(),
            ..OpenRequest::default()
        };
        send_request(jotra_dir, &request).expect("left");
    }

    #[test]
    fn a_request_whose_file_does_not_answer_holds_back_none_behind_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        leave_request(dir.path(), "/share/silent.md");
        leave_request(dir.path(), "/here.md");
        let (answers_again, silent) = mpsc::channel::<()>();
        let silent = std::sync::Mutex::new(silent);
        let (opened, hears) = mpsc::channel();
        let places = AtomicU64::new(0);

        let _watcher = watch_requests(
            dir.path().to_path_buf(),
            || false,
            move || places.fetch_add(1, Ordering::SeqCst),
            move |request, place| {
                if request.paths == ["/share/silent.md"] {
                    let _ = silent.lock().expect("the share").recv();
                }
                let _ = opened.send((request.paths.clone(), *place));
            },
        )
        .expect("watched");

        let first = hears.recv_timeout(Duration::from_secs(5));
        answers_again.send(()).expect("the share is asked");
        let (paths, place) = first.expect("it waited for the share");
        assert_eq!((paths, place), (vec!["/here.md".to_string()], 1));
        let (paths, place) = hears
            .recv_timeout(Duration::from_secs(5))
            .expect("it opens late");
        assert_eq!((paths, place), (vec!["/share/silent.md".to_string()], 0));
    }

    #[test]
    fn a_quitting_instance_takes_no_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        let request = OpenRequest {
            paths: vec!["/notes/a.md".to_string()],
            sent_at_ms: 1_000,
            ..OpenRequest::default()
        };
        send_request(dir.path(), &request).expect("send");
        let mut delivered = Vec::new();
        assert_eq!(
            drain_requests(dir.path(), 1_000, true, |r| delivered.push(r.paths)),
            0
        );
        assert!(delivered.is_empty());
        assert_eq!(
            drain_requests(dir.path(), 1_000, false, |r| delivered.push(r.paths)),
            1
        );
        assert_eq!(delivered, vec![vec!["/notes/a.md".to_string()]]);
    }

    #[test]
    fn a_stale_request_is_dropped_unopened() {
        let dir = tempfile::tempdir().expect("tempdir");
        let request = OpenRequest {
            paths: vec!["/notes/a.md".to_string()],
            sent_at_ms: 0,
            ..OpenRequest::default()
        };
        send_request(dir.path(), &request).expect("send");
        let mut delivered = Vec::new();
        let now = jotra_core::instance::OPEN_REQUEST_FRESH_MS + 1;
        assert_eq!(
            drain_requests(dir.path(), now, false, |r| delivered.push(r.paths)),
            0
        );
        assert!(delivered.is_empty());
        assert!(
            take_requests(dir.path()).is_empty(),
            "a stale request is cleared"
        );
    }
}
