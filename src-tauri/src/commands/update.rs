//! In-app updater IPC surface.
//!
//! The updater *mechanism* lives here (checking, downloading, installing via
//! `tauri-plugin-updater`); the *policy* — which phase transitions are legal —
//! lives in [`jotra_core::update`]. Every observed step is fed through the
//! phase machine and mirrored to the frontend as a `jotra://update-status`
//! event carrying the full [`UpdatePhase`].

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jotra_core::update::auto_check::{
    last_known_check, next_silent_check_step, SilentCheckStep, RESIDENT_WAKE_INTERVAL_MS,
};
use jotra_core::update::install::{
    is_managed, InstallFacts, MARKER_SEARCH_LEVELS, PACKAGE_MANAGER_MARKER,
};
use jotra_core::update::{Start, UpdateEvent, UpdateFailure, UpdatePhase};
use tauri::{AppHandle, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};

/// File under the Jotra data dir holding the epoch-ms of the last silent
/// update check. Kept out of `config.toml` so interval bookkeeping never
/// rewrites the user's editable config or races the frontend's config writes.
const LAST_CHECK_FILE: &str = ".update_check";

/// Current time as epoch milliseconds, or `0` if the clock is before the Unix
/// epoch (which makes the gate treat the check as due rather than panicking).
pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Reads the last silent-check timestamp, or `None` if it has never run or
/// the marker is missing/unparseable.
pub fn read_last_check_ms(jotra_dir: &Path) -> Option<u64> {
    std::fs::read_to_string(jotra_dir.join(LAST_CHECK_FILE))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// Records the silent-check timestamp. Best-effort: a write failure only means
/// the next launch may check again, so it is logged, not propagated.
pub fn write_last_check_ms(jotra_dir: &Path, ms: u64) {
    if let Err(e) = std::fs::write(jotra_dir.join(LAST_CHECK_FILE), ms.to_string()) {
        tracing::debug!(error = %e, "failed to record last update-check time");
    }
}

use crate::events::{emit_event, JotraFrontendEvent};
use crate::poison::recover_poison;
use crate::relaunch::RelaunchShutdown;
use crate::state::AppState;

const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(100);

/// Delay before the first silent check after launch.
const FIRST_SILENT_CHECK_DELAY: Duration = Duration::from_secs(5);

/// How long a check waits for the update server before it ends as failed, and
/// how long a download goes on with nothing arriving.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// What [`sanitize_update_error`] answers for an error with no text.
const UPDATE_FAILED: &str = "Update failed.";

/// The facts [`is_managed`] decides on, read from the disk and the
/// environment.
///
/// - `exe`: the running executable.
/// - `appimage`: the `APPIMAGE` path the AppImage runtime set, if any.
/// - `replaces_in_place`: whether the updater overwrites the running file
///   itself (the Linux AppImage path).
///
/// The updater replaces `appimage` when it is set and `exe` otherwise; the
/// directory holding that file must be writable.
pub fn read_install_facts(
    exe: &Path,
    appimage: Option<&Path>,
    replaces_in_place: bool,
) -> InstallFacts {
    let target = appimage.unwrap_or(exe);
    let target_writable = target.parent().is_some_and(dir_is_writable);
    InstallFacts {
        package_manager_marker: has_package_marker(exe),
        replaces_in_place,
        appimage_env: appimage.is_some(),
        target_writable,
    }
}

/// Whether a package manager left its marker in the tree `exe` runs from: in
/// its own directory or up to [`MARKER_SEARCH_LEVELS`] above it.
pub(crate) fn has_package_marker(exe: &Path) -> bool {
    exe.ancestors()
        .skip(1)
        .take(MARKER_SEARCH_LEVELS + 1)
        .any(|dir| dir.join(PACKAGE_MANAGER_MARKER).is_file())
}

#[cfg(unix)]
pub(crate) fn dir_is_writable(dir: &Path) -> bool {
    rustix::fs::access(
        dir,
        rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
    )
    .is_ok()
}

#[cfg(not(unix))]
pub(crate) fn dir_is_writable(_dir: &Path) -> bool {
    true
}

/// Whether the running Jotra was installed by a package manager, so an update
/// is reported as [`UpdatePhase::Managed`] and never downloaded.
fn running_install_is_managed() -> bool {
    let exe = match tauri::utils::platform::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            tracing::warn!(error = %e, "could not resolve the running executable");
            return false;
        }
    };
    let appimage = std::env::var_os("APPIMAGE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let facts = read_install_facts(&exe, appimage.as_deref(), updater_replaces_in_place());
    let managed = is_managed(&facts);
    if managed {
        tracing::debug!(?facts, "install is managed by a package manager");
    }
    managed
}

/// Whether tauri-plugin-updater overwrites the running file itself: on Linux
/// for every bundle but `.deb` and `.rpm`, which it hands to dpkg or rpm.
fn updater_replaces_in_place() -> bool {
    use tauri::utils::config::BundleType;
    cfg!(target_os = "linux")
        && !matches!(
            tauri::utils::platform::bundle_type(),
            Some(BundleType::Deb | BundleType::Rpm)
        )
}

/// Runs the silent update check for as long as the app is up: the first a
/// few seconds after launch, then whenever
/// [`next_silent_check_step`] says one is due. Runs on its own thread, which
/// sleeps between looks at the clock. The last check is also kept in memory,
/// so a data directory that refuses the timestamp cannot make it check again
/// at once.
pub fn run_silent_checks(app: AppHandle) {
    std::thread::sleep(FIRST_SILENT_CHECK_DELAY);
    let mut last_run_ms: Option<u64> = None;
    loop {
        let (auto_check, jotra_dir) = {
            let state = app.state::<AppState>();
            let cfg = recover_poison(state.config.lock(), "commands::update::run_silent_checks");
            (cfg.updater.auto_check, state.jotra_dir.clone())
        };
        let now_ms = now_epoch_ms();
        let last_ms = last_known_check(read_last_check_ms(&jotra_dir), last_run_ms);
        match next_silent_check_step(auto_check, last_ms, now_ms) {
            SilentCheckStep::CheckNow => {
                let ran = tauri::async_runtime::block_on(check_silently(
                    Phases::of(&app),
                    ask_server(&app),
                ));
                if ran {
                    last_run_ms = Some(now_ms);
                    write_last_check_ms(&jotra_dir, now_ms);
                } else {
                    std::thread::sleep(Duration::from_millis(RESIDENT_WAKE_INTERVAL_MS));
                }
            }
            SilentCheckStep::Wait(ms) => std::thread::sleep(Duration::from_millis(ms)),
        }
    }
}

/// Checks for an update the person asked for, and shows them every outcome.
///
/// A silent check already under way answers for this one, so the server is
/// asked once.
#[tauri::command]
pub async fn check_for_update(app: AppHandle) -> Result<(), String> {
    check(Phases::of(&app), ask_server(&app)).await;
    Ok(())
}

/// Downloads and installs the update on offer, streaming throttled progress
/// to the frontend, then stages the app for restart.
///
/// Runs from an offered update only, so a second click finds the phase the
/// first one left and downloads nothing.
#[tauri::command]
pub async fn download_and_install_update(app: AppHandle) -> Result<(), String> {
    let phases = Phases::of(&app);
    install(phases, ask_server(&app), |update| download(phases, update)).await;
    Ok(())
}

/// Dismisses the update surface, returning the phase to idle. An installed
/// update stays ready until the restart, so a later check offers that and not
/// the same version again.
///
/// Async so it waits for the phase off the main thread, which delivers what
/// the holder of the phase is telling the window.
#[tauri::command]
pub async fn dismiss_update(app: AppHandle) {
    Phases::of(&app).dismiss();
}

/// Relaunches the app to apply a staged update.
///
/// The window flushes and Rust's shutdown work runs before the restart is
/// requested ([`crate::relaunch::shut_down_for_relaunch`]). Async so the wait
/// runs off the main thread, where the window's answer is handled.
#[tauri::command]
pub async fn restart_app(app: AppHandle) {
    tracing::info!("restarting to apply update");
    let handle = app.clone();
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        let state = handle.state::<AppState>();
        let flush_limit = crate::quit::flush_limit(&handle);
        crate::relaunch::shut_down_for_relaunch(&state, flush_limit, || {
            crate::finish_shutdown(&handle)
        })
    })
    .await;
    match outcome {
        Ok(RelaunchShutdown::Finished) => app.request_restart(),
        // A quit is already taking the process down.
        Ok(RelaunchShutdown::AlreadyLeaving) => {}
        // The person stays. The update is ready for the next restart.
        Ok(RelaunchShutdown::CalledOff) => crate::resume_after_quit(&app),
        // The person asked for the restart; the failure is logged.
        Err(e) => {
            tracing::warn!(error = %e, "the shutdown before the restart did not finish");
            app.request_restart();
        }
    }
}

/// The window that mirrors the update phase. A trait so the steps of a check
/// and an install can be tested without one.
trait PhaseWindow: Sync {
    fn show_phase(&self, phase: &UpdatePhase);
}

impl PhaseWindow for AppHandle {
    fn show_phase(&self, phase: &UpdatePhase) {
        if let Err(e) = emit_event(self, JotraFrontendEvent::UpdateStatus(phase.clone())) {
            tracing::warn!(error = %e, "failed to emit update status");
        }
    }
}

/// The update phase the commands share, and the window that mirrors it.
///
/// A move and the showing of it share one hold of the lock, so the window
/// hears the phases in the order they were reached, whichever thread reached
/// them.
#[derive(Clone, Copy)]
struct Phases<'a> {
    held: &'a Mutex<UpdatePhase>,
    window: &'a dyn PhaseWindow,
}

impl<'a> Phases<'a> {
    fn of(app: &'a AppHandle) -> Self {
        Self {
            held: &app.state::<AppState>().inner().update_phase,
            window: app,
        }
    }

    /// Starts what the person asked for, when the phase lets it run. Either
    /// way the window is shown the phase that leaves. `if_dropped` is how a run
    /// that stops before its end is told.
    fn start(
        self,
        ask: impl FnOnce(&UpdatePhase) -> Start,
        if_dropped: UpdateFailure,
    ) -> Option<Run<'a>> {
        let mut held = recover_poison(self.held.lock(), "commands::update::start");
        let start = ask(&held);
        self.move_to(&mut held, start.phase);
        start.runs.then(|| Run {
            phases: self,
            if_dropped,
            ended: false,
        })
    }

    /// Starts a check nobody asked for, when the phase lets it run.
    fn start_silently(self) -> Option<Run<'a>> {
        let mut held = recover_poison(self.held.lock(), "commands::update::start_silently");
        let checking = held.start_silent_check()?;
        self.move_to(&mut held, checking);
        Some(Run {
            phases: self,
            if_dropped: UpdateFailure::CheckFailed,
            ended: false,
        })
    }

    /// Feeds `events` to the phase machine, shows the phase they lead to and
    /// answers it. An event the phase refuses is logged and left out.
    fn advance(&self, events: impl IntoIterator<Item = UpdateEvent>) -> UpdatePhase {
        let mut held = recover_poison(self.held.lock(), "commands::update::advance");
        self.advance_from(&mut held, events);
        held.clone()
    }

    /// [`Self::advance`] on the phase the caller holds.
    fn advance_from(&self, held: &mut UpdatePhase, events: impl IntoIterator<Item = UpdateEvent>) {
        let mut reached = held.clone();
        for event in events {
            match reached.apply(event) {
                Ok(next) => reached = next,
                Err(illegal) => tracing::warn!(%illegal, "ignored illegal update transition"),
            }
        }
        self.move_to(held, reached);
    }

    /// Puts away what the window shows. An installed update stays ready, and
    /// showing that again would bring back the banner the window has hidden.
    fn dismiss(&self) {
        let mut held = recover_poison(self.held.lock(), "commands::update::dismiss");
        if *held != UpdatePhase::Ready {
            self.advance_from(&mut held, [UpdateEvent::Dismissed]);
        }
    }

    fn move_to(&self, held: &mut UpdatePhase, next: UpdatePhase) {
        if next.is_shown_after(held) {
            self.window.show_phase(&next);
        }
        *held = next;
    }
}

/// A check or an install under way. The phase refuses every other start until
/// it ends, so one dropped before that, by a panic, ends as failed.
struct Run<'a> {
    phases: Phases<'a>,
    if_dropped: UpdateFailure,
    ended: bool,
}

impl Run<'_> {
    /// Ends the run with `event`, and answers the phase that leaves.
    fn end(mut self, event: UpdateEvent) -> UpdatePhase {
        self.ended = true;
        self.phases.advance([event])
    }
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        tracing::warn!("an update check or install stopped before it ended");
        self.phases.advance([errored(self.if_dropped)]);
    }
}

/// The event that ends a check or an install with what the person is told.
fn errored(failure: UpdateFailure) -> UpdateEvent {
    UpdateEvent::Errored {
        message: failure.sentence().to_string(),
    }
}

/// An update the server offers this install.
struct Offer<P> {
    version: String,
    /// The package manager that installed Jotra delivers it ([`is_managed`]).
    managed: bool,
    /// What an install downloads.
    package: P,
}

/// Why a check or an install failed.
#[derive(Debug, PartialEq, Eq)]
struct Failure {
    /// What the person is told.
    told: UpdateFailure,
    /// What the updater reported, for the log.
    detail: String,
}

impl Failure {
    /// What `error` comes to, told as `otherwise` when it is neither the
    /// server nor the signature.
    fn of(error: &tauri_plugin_updater::Error, otherwise: UpdateFailure) -> Self {
        Self {
            told: failure_of(error, otherwise),
            detail: sanitize_update_error(&with_causes(error)),
        }
    }
}

/// What a check came back with: an offer, no newer version, or why it failed.
type Answer<P> = Result<Option<Offer<P>>, Failure>;

/// Runs a check the person asked for. `ask` is awaited only when the phase
/// lets the check run ([`UpdatePhase::start_check`]).
async fn check<P>(phases: Phases<'_>, ask: impl Future<Output = Answer<P>>) {
    if let Some(run) = phases.start(UpdatePhase::start_check, UpdateFailure::CheckFailed) {
        end_check(run, ask.await);
    }
}

/// Runs a check nobody asked for, and says whether it ran: one starts only
/// while no update phase is showing or in flight
/// ([`UpdatePhase::start_silent_check`]).
async fn check_silently<P>(phases: Phases<'_>, ask: impl Future<Output = Answer<P>>) -> bool {
    let Some(run) = phases.start_silently() else {
        tracing::debug!("silent update check skipped: an update phase is showing");
        return false;
    };
    end_check(run, ask.await);
    true
}

/// Ends a check with the server's answer. A silent check that failed is logged
/// at debug level: before a release there is no feed to answer it, and every
/// launch would warn.
fn end_check<P>(run: Run<'_>, answer: Answer<P>) {
    match answer {
        Ok(Some(offer)) => {
            tracing::info!(version = %offer.version, "update available");
            run.end(UpdateEvent::UpdateFound {
                version: offer.version,
                managed: offer.managed,
            });
        }
        Ok(None) => {
            tracing::debug!("no update available");
            run.end(UpdateEvent::NoUpdate);
        }
        Err(Failure { told, detail }) => match run.end(errored(told)) {
            UpdatePhase::Idle => tracing::debug!(error = %detail, "silent update check failed"),
            _ => tracing::warn!(error = %detail, "update check failed"),
        },
    }
}

/// Installs the update on offer: asks the server for it again, then hands the
/// package to `download`. Nothing is asked unless the phase lets the install
/// run ([`UpdatePhase::start_install`]).
async fn install<P, D>(
    phases: Phases<'_>,
    ask: impl Future<Output = Answer<P>>,
    download: impl FnOnce(P) -> D,
) where
    D: Future<Output = Result<(), Failure>>,
{
    let Some(run) = phases.start(UpdatePhase::start_install, UpdateFailure::InstallFailed) else {
        return;
    };
    let offer = match ask.await {
        Ok(Some(offer)) if !offer.managed => offer,
        answer => return end_check(run, answer),
    };
    phases.advance([
        UpdateEvent::UpdateFound {
            version: offer.version,
            managed: false,
        },
        UpdateEvent::DownloadStarted { total: None },
    ]);
    match download(offer.package).await {
        Ok(()) => {
            run.end(UpdateEvent::InstallCompleted);
            tracing::info!("update installed; awaiting restart");
        }
        Err(Failure { told, detail }) => {
            run.end(errored(told));
            tracing::warn!(error = %detail, "update install failed");
        }
    }
}

/// Downloads `update` and installs it, moving the phase as it goes.
async fn download(phases: Phases<'_>, update: Update) -> Result<(), Failure> {
    let mut downloaded: u64 = 0;
    let mut last_emit = Instant::now();
    update
        .download_and_install(
            |chunk_len, total| {
                downloaded += chunk_len as u64;
                if last_emit.elapsed() >= PROGRESS_EMIT_INTERVAL {
                    last_emit = Instant::now();
                    phases.advance([UpdateEvent::DownloadProgressed { downloaded, total }]);
                }
            },
            || {
                phases.advance([UpdateEvent::DownloadCompleted]);
            },
        )
        .await
        .map_err(|e| Failure::of(&e, UpdateFailure::InstallFailed))
}

/// Asks the update server what it offers this install.
async fn ask_server(app: &AppHandle) -> Answer<Update> {
    let updater = build_updater(app).map_err(|e| Failure::of(&e, UpdateFailure::CheckFailed))?;
    let found = answer_within(CHECK_TIMEOUT, updater.check()).await?;
    Ok(found.map(|package| Offer {
        version: package.version.clone(),
        managed: running_install_is_managed(),
        package,
    }))
}

/// The server's answer, or why the check ended without one: what it failed
/// with, or `limit` passing first.
async fn answer_within<T>(
    limit: Duration,
    check: impl Future<Output = tauri_plugin_updater::Result<T>>,
) -> Result<T, Failure> {
    match tokio::time::timeout(limit, check).await {
        Ok(answer) => answer.map_err(|e| Failure::of(&e, UpdateFailure::CheckFailed)),
        Err(_) => Err(Failure {
            told: UpdateFailure::Unreachable,
            detail: format!("no answer within {limit:?}"),
        }),
    }
}

/// What the person is told `error` was: `otherwise`, unless the server could
/// not be reached or the signature was refused.
pub fn failure_of(error: &tauri_plugin_updater::Error, otherwise: UpdateFailure) -> UpdateFailure {
    use tauri_plugin_updater::Error as E;
    match error {
        E::Reqwest(_) | E::Network(_) | E::ReleaseNotFound => UpdateFailure::Unreachable,
        E::Minisign(_)
        | E::Base64(_)
        | E::SignatureUtf8(_)
        | E::SignedVersionMismatch { .. }
        | E::MissingSignedVersion => UpdateFailure::SignatureRefused,
        _ => otherwise,
    }
}

/// `error` and each cause under it. The HTTP client's own text names the
/// request and leaves out what went wrong with it.
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(under) = cause {
        text.push_str(": ");
        text.push_str(&under.to_string());
        cause = under.source();
    }
    text
}

/// Builds an [`Updater`](tauri_plugin_updater::Updater) from the bundled
/// config. In debug builds only, `JOTRA_UPDATER_ENDPOINT` (and optional
/// `JOTRA_UPDATER_PUBKEY`) override the endpoint for the local test loop.
///
/// The override branch is compiled out of release builds: a release binary
/// must never let an environment variable redirect the update source or the
/// verification key, which would be a supply-chain hole.
fn build_updater(app: &AppHandle) -> tauri_plugin_updater::Result<tauri_plugin_updater::Updater> {
    #[cfg(debug_assertions)]
    {
        if let Ok(endpoint) = std::env::var("JOTRA_UPDATER_ENDPOINT") {
            match url::Url::parse(&endpoint) {
                Ok(parsed) => {
                    let mut builder = updater_builder(app).endpoints(vec![parsed])?;
                    if let Ok(pubkey) = std::env::var("JOTRA_UPDATER_PUBKEY") {
                        builder = builder.pubkey(pubkey);
                    }
                    tracing::warn!("using debug-only updater endpoint override");
                    return builder.build();
                }
                Err(e) => {
                    tracing::warn!(error = %e, "invalid JOTRA_UPDATER_ENDPOINT; ignoring override");
                }
            }
        }
    }
    updater_builder(app).build()
}

/// Has a client end a request once nothing has arrived for `limit`. One that
/// is slow and still receives goes on.
fn ends_when_silent_for(
    limit: Duration,
) -> impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    move |client| client.read_timeout(limit)
}

/// The plugin's builder with a client that gives up on a silent server, and
/// the shutdown the Windows installer needs.
///
/// On Windows the plugin ends the process with `std::process::exit` after
/// starting the installer, so no exit event reaches `lib.rs`. The hook runs
/// the handshake and the shutdown work first
/// ([`crate::relaunch::shut_down_for_relaunch`]), off the main thread inside
/// the async install command. The plugin's own hook, which this replaces,
/// releases the app's resources and still runs last.
fn updater_builder(app: &AppHandle) -> tauri_plugin_updater::UpdaterBuilder {
    let handle = app.clone();
    let builder = app
        .updater_builder()
        .configure_client(ends_when_silent_for(CHECK_TIMEOUT));
    builder.on_before_exit(move || {
        let state = handle.state::<AppState>();
        // The installer has started, and the process ends whatever the person
        // would answer.
        state.quit.refuse_holds();
        let flush_limit = crate::quit::flush_limit(&handle);
        crate::relaunch::shut_down_for_relaunch(&state, flush_limit, || {
            crate::finish_shutdown(&handle)
        });
        handle.cleanup_before_exit();
        crate::logging::flush_logs();
    })
}

/// Redacts URLs from an updater error string so endpoints (which may later
/// carry signed query parameters or tokens) never reach the logs. The window
/// is never shown that string ([`UpdateFailure`]).
///
/// Plain, secret-free messages pass through with whitespace collapsed. An
/// empty result falls back to a generic message.
pub fn sanitize_update_error(raw: &str) -> String {
    const REDACTED: &str = "<redacted-url>";

    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while !rest.is_empty() {
        if rest.starts_with("http://") || rest.starts_with("https://") {
            out.push_str(REDACTED);
            let end = rest
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '(' | ')' | '"' | '\'' | '<' | '>' | ',')
                })
                .unwrap_or(rest.len());
            rest = &rest[end..];
        } else {
            let mut chars = rest.chars();
            let c = chars.next().expect("rest is non-empty");
            out.push(c);
            rest = chars.as_str();
        }
    }

    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        UPDATE_FAILED.to_string()
    } else {
        collapsed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tauri::async_runtime::block_on;

    const CHECKING: UpdatePhase = UpdatePhase::Checking { silent: false };

    fn available() -> UpdatePhase {
        UpdatePhase::Available {
            version: "1.2.0".to_string(),
        }
    }

    fn failed(message: &str) -> UpdatePhase {
        UpdatePhase::Failed {
            message: message.to_string(),
        }
    }

    fn network_down() -> Failure {
        Failure {
            told: UpdateFailure::Unreachable,
            detail: "network down".to_string(),
        }
    }

    fn offer() -> Offer<()> {
        Offer {
            version: "1.2.0".to_string(),
            managed: false,
            package: (),
        }
    }

    /// What the plugin answers with no network: the HTTP client's own error,
    /// with the address in it.
    fn no_network() -> tauri_plugin_updater::Error {
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let request = async {
            local_client(Duration::from_secs(20))
                .get(format!("http://{closed}/latest.json"))
                .send()
                .await
        };
        tauri_plugin_updater::Error::Reqwest(block_on(request).expect_err("nothing listens there"))
    }

    /// The client [`updater_builder`] has the plugin use, with a limit of its
    /// own and no proxy.
    fn local_client(limit: Duration) -> reqwest::Client {
        jotra_ai::connection::ensure_crypto_provider();
        ends_when_silent_for(limit)(reqwest::Client::builder().no_proxy())
            .build()
            .unwrap()
    }

    /// Answers one request on this machine with `bytes` bytes, one each
    /// `pause`, under a length of `promised`, and holds the connection until
    /// the client lets go.
    fn serve_slowly(promised: usize, bytes: usize, pause: Duration) -> String {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {promised}\r\n\r\n");
            let _ = stream.write_all(head.as_bytes());
            for _ in 0..bytes {
                std::thread::sleep(pause);
                let _ = stream.write_all(b"x");
            }
            while stream.read(&mut request).is_ok_and(|read| read > 0) {}
        });
        format!("http://{address}/Jotra.app.tar.gz")
    }

    /// The bytes at `url`, or the error the download ended with. Fails the
    /// test when the download does not end.
    fn download_from(url: &str, limit: Duration) -> Result<usize, reqwest::Error> {
        block_on(async {
            tokio::time::timeout(Duration::from_secs(20), async {
                let response = local_client(limit).get(url).send().await?;
                Ok(response.bytes().await?.len())
            })
            .await
            .expect("the download never ended")
        })
    }

    /// A window that keeps every phase it is shown.
    #[derive(Default)]
    struct Shown(Mutex<Vec<UpdatePhase>>);

    impl PhaseWindow for Shown {
        fn show_phase(&self, phase: &UpdatePhase) {
            self.0.lock().unwrap().push(phase.clone());
        }
    }

    /// The phase the commands share, the window over it, and how often the
    /// server was asked and a package downloaded.
    struct Desk {
        held: Mutex<UpdatePhase>,
        window: Shown,
        requests: AtomicUsize,
        downloads: AtomicUsize,
    }

    impl Desk {
        fn at(phase: UpdatePhase) -> Self {
            Self {
                held: Mutex::new(phase),
                window: Shown::default(),
                requests: AtomicUsize::new(0),
                downloads: AtomicUsize::new(0),
            }
        }

        fn phases(&self) -> Phases<'_> {
            Phases {
                held: &self.held,
                window: &self.window,
            }
        }

        fn phase(&self) -> UpdatePhase {
            self.held.lock().unwrap().clone()
        }

        fn shown(&self) -> Vec<UpdatePhase> {
            self.window.0.lock().unwrap().clone()
        }

        fn requests(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }

        async fn ask(&self, answer: Answer<()>) -> Answer<()> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            answer
        }

        /// The Install button, with a server that answers and a package that
        /// installs.
        async fn click_install(&self) {
            install(self.phases(), self.ask(Ok(Some(offer()))), |()| {
                self.download()
            })
            .await;
        }

        async fn download(&self) -> Result<(), Failure> {
            self.downloads.fetch_add(1, Ordering::SeqCst);
            self.phases().advance([UpdateEvent::DownloadCompleted]);
            Ok(())
        }
    }

    #[test]
    fn redacts_https_endpoint_but_keeps_status() {
        let out = sanitize_update_error(
            "failed to fetch https://github.com/ibrahemid/jotra/releases/latest/download/latest.json: status 404",
        );
        assert!(!out.contains("github.com"), "url leaked: {out}");
        assert!(!out.contains("https://"), "scheme leaked: {out}");
        assert!(out.contains("404"), "lost the useful detail: {out}");
    }

    #[test]
    fn redacts_url_wrapped_in_parens() {
        let out = sanitize_update_error("error sending request for url (https://example.com/x/y)");
        assert!(!out.contains("example.com"), "url leaked: {out}");
        assert!(out.contains("error sending request"));
    }

    #[test]
    fn plain_message_passes_through() {
        let out = sanitize_update_error("signature verification failed");
        assert_eq!(out, "signature verification failed");
    }

    #[test]
    fn whitespace_only_becomes_generic() {
        let out = sanitize_update_error("   \n  ");
        assert_eq!(out, "Update failed.");
    }

    #[test]
    fn visibility_policy_covers_every_outcome() {
        // (answer, shown at the end of a check nobody asked for)
        type Case = (fn() -> Answer<()>, bool);
        let cases: [Case; 3] = [
            (|| Ok(Some(offer())), true),
            (|| Ok(None), false),
            (|| Err(network_down()), false),
        ];
        for (answer, shown_when_silent) in cases {
            let asked_for = Desk::at(UpdatePhase::Idle);
            block_on(check(asked_for.phases(), async { answer() }));
            assert_eq!(asked_for.shown(), [CHECKING, asked_for.phase()]);

            let silent = Desk::at(UpdatePhase::Idle);
            block_on(check_silently(silent.phases(), async { answer() }));
            assert_eq!(silent.shown().len(), usize::from(shown_when_silent));
        }
    }

    #[test]
    fn a_second_click_on_install_asks_for_nothing_and_downloads_nothing() {
        let desk = Desk::at(available());
        block_on(install(
            desk.phases(),
            async {
                assert_eq!(desk.shown(), [CHECKING], "the button goes at the click");
                desk.click_install().await;
                desk.ask(Ok(Some(offer()))).await
            },
            |()| async {
                desk.click_install().await;
                desk.download().await
            },
        ));

        assert_eq!(desk.requests(), 1);
        assert_eq!(desk.downloads.load(Ordering::SeqCst), 1);
        assert_eq!(desk.phase(), UpdatePhase::Ready);
    }

    #[test]
    fn a_click_the_phase_refuses_is_answered_with_the_phase_as_it_is() {
        for phase in [
            CHECKING,
            UpdatePhase::Downloading {
                downloaded: 10,
                total: Some(20),
            },
            UpdatePhase::Installing,
            UpdatePhase::Ready,
        ] {
            let desk = Desk::at(phase.clone());
            block_on(async {
                desk.click_install().await;
                check(desk.phases(), desk.ask(Ok(None))).await;
            });
            assert_eq!(desk.requests(), 0, "{phase:?}");
            assert_eq!(desk.shown(), [phase.clone(), phase.clone()]);
            assert_eq!(desk.phase(), phase);
        }
    }

    #[test]
    fn a_check_while_an_update_downloads_does_not_fail_the_download() {
        let desk = Desk::at(available());
        block_on(install(
            desk.phases(),
            desk.ask(Ok(Some(offer()))),
            |()| async {
                check(desk.phases(), desk.ask(Err(network_down()))).await;
                assert!(matches!(desk.phase(), UpdatePhase::Downloading { .. }));
                desk.download().await
            },
        ));

        assert_eq!(desk.requests(), 1);
        assert_eq!(desk.phase(), UpdatePhase::Ready);
    }

    #[test]
    fn a_check_over_a_silent_one_asks_once_and_is_answered_by_its_end() {
        let cases: [(Answer<()>, UpdatePhase); 3] = [
            (Ok(None), UpdatePhase::UpToDate),
            (
                Err(network_down()),
                failed("Could not reach the update server."),
            ),
            (Ok(Some(offer())), available()),
        ];
        for (answer, ended) in cases {
            let desk = Desk::at(UpdatePhase::Idle);
            let ran = block_on(check_silently(desk.phases(), async {
                assert!(desk.shown().is_empty(), "nobody is told of a silent check");
                check(desk.phases(), desk.ask(Ok(None))).await;
                desk.ask(answer).await
            }));

            assert!(ran);
            assert_eq!(desk.requests(), 1);
            assert_eq!(desk.shown(), [CHECKING, ended]);
        }
    }

    #[test]
    fn later_on_an_installed_update_tells_the_window_nothing_and_a_check_offers_the_restart() {
        let desk = Desk::at(UpdatePhase::Ready);
        desk.phases().dismiss();
        assert!(desk.shown().is_empty(), "the window has hidden its banner");
        assert_eq!(desk.phase(), UpdatePhase::Ready);

        block_on(async {
            assert!(!check_silently(desk.phases(), desk.ask(Ok(Some(offer())))).await);
            check(desk.phases(), desk.ask(Ok(Some(offer())))).await;
        });
        assert_eq!(desk.requests(), 0, "the version just installed is not new");
        assert_eq!(desk.shown(), [UpdatePhase::Ready]);
    }

    #[test]
    fn a_dismissal_of_anything_else_is_shown() {
        for phase in [
            UpdatePhase::UpToDate,
            available(),
            failed("Could not reach the update server."),
        ] {
            let desk = Desk::at(phase);
            desk.phases().dismiss();
            assert_eq!(desk.shown(), [UpdatePhase::Idle]);
        }
        let checking = Desk::at(CHECKING);
        checking.phases().dismiss();
        assert_eq!(checking.shown(), [CHECKING], "the check is still out");
    }

    #[test]
    fn a_check_with_no_network_says_the_server_could_not_be_reached() {
        let offline = no_network();
        assert!(offline.to_string().contains("http://127.0.0.1"));
        let desk = Desk::at(UpdatePhase::Idle);
        block_on(check(
            desk.phases(),
            answer_within(CHECK_TIMEOUT, async {
                Err::<Option<Offer<()>>, _>(offline)
            }),
        ));
        assert_eq!(desk.phase(), failed("Could not reach the update server."));
    }

    #[test]
    fn the_person_is_told_what_failed_in_one_of_four_sentences() {
        use tauri_plugin_updater::Error as E;
        let unreachable = ["Could not reach the update server."; 2];
        let refused = ["The update did not pass its signature check."; 2];
        let anything_else = [
            "Jotra could not check for updates.",
            "The update could not be installed.",
        ];
        for (error, told) in [
            (no_network(), unreachable),
            (E::Network("status: 503".to_string()), unreachable),
            (E::ReleaseNotFound, unreachable),
            (E::SignatureUtf8("?".to_string()), refused),
            (E::MissingSignedVersion, refused),
            (
                E::SignedVersionMismatch {
                    signed: "1.1.0".to_string(),
                    announced: "1.2.0".to_string(),
                },
                refused,
            ),
            (E::TempDirNotFound, anything_else),
            (E::TargetNotFound("darwin".to_string()), anything_else),
        ] {
            let ended = [UpdateFailure::CheckFailed, UpdateFailure::InstallFailed]
                .map(|otherwise| failure_of(&error, otherwise).sentence());
            assert_eq!(ended, told, "{error}");
        }
    }

    #[test]
    fn a_download_that_receives_nothing_more_ends() {
        let url = serve_slowly(10, 1, Duration::ZERO);
        let error = download_from(&url, Duration::from_millis(300)).expect_err("it stalled");
        assert!(error.is_timeout(), "{error:?}");
    }

    #[test]
    fn a_slow_download_that_still_moves_goes_on_past_the_limit() {
        let limit = Duration::from_secs(3);
        let started = Instant::now();
        let url = serve_slowly(8, 8, Duration::from_millis(400));
        assert_eq!(download_from(&url, limit).expect("the whole file"), 8);
        assert!(started.elapsed() > limit);
    }

    #[test]
    fn an_install_that_finds_a_managed_update_downloads_nothing() {
        let desk = Desk::at(available());
        let managed = Offer {
            managed: true,
            ..offer()
        };
        block_on(install(desk.phases(), desk.ask(Ok(Some(managed))), |()| {
            desk.download()
        }));

        assert_eq!(desk.downloads.load(Ordering::SeqCst), 0);
        assert_eq!(
            desk.phase(),
            UpdatePhase::Managed {
                version: "1.2.0".to_string()
            }
        );
    }

    #[test]
    fn a_download_that_fails_says_why() {
        let desk = Desk::at(available());
        block_on(install(
            desk.phases(),
            desk.ask(Ok(Some(offer()))),
            |()| async {
                Err(Failure::of(
                    &tauri_plugin_updater::Error::MissingSignedVersion,
                    UpdateFailure::InstallFailed,
                ))
            },
        ));
        assert_eq!(
            desk.phase(),
            failed("The update did not pass its signature check.")
        );
        assert_eq!(desk.shown().last(), Some(&desk.phase()));
    }

    #[test]
    fn the_log_says_what_went_wrong_with_the_request_and_not_where_it_went() {
        let detail = Failure::of(&no_network(), UpdateFailure::CheckFailed).detail;
        assert!(detail.contains("<redacted-url>"), "{detail}");
        assert!(!detail.contains("latest.json"), "{detail}");
        assert!(detail.contains("os error"), "{detail}");
    }

    #[test]
    fn a_check_dropped_before_it_ends_leaves_the_next_one_free_to_start() {
        let desk = Desk::at(UpdatePhase::Idle);
        block_on(async {
            let dropped = check(desk.phases(), std::future::pending::<Answer<()>>());
            tokio::time::timeout(Duration::from_millis(10), dropped)
                .await
                .expect_err("the server never answers");
        });
        assert_eq!(desk.phase(), failed("Jotra could not check for updates."));
        assert_eq!(desk.shown().last(), Some(&desk.phase()));

        block_on(check(desk.phases(), desk.ask(Ok(None))));
        assert_eq!(desk.requests(), 1);
        assert_eq!(desk.phase(), UpdatePhase::UpToDate);
    }

    #[test]
    fn a_check_the_server_never_answers_ends_as_failed() {
        let silent_server = std::future::pending::<tauri_plugin_updater::Result<()>>();
        let answer = block_on(async {
            tokio::time::timeout(
                Duration::from_secs(5),
                answer_within(Duration::from_millis(10), silent_server),
            )
            .await
        });
        let failure = answer.expect("the check ends").expect_err("no answer");
        assert_eq!(failure.told, UpdateFailure::Unreachable);
    }

    #[test]
    fn an_install_dropped_before_it_ends_says_it_was_not_installed() {
        let desk = Desk::at(available());
        block_on(async {
            let dropped = install(desk.phases(), desk.ask(Ok(Some(offer()))), |()| {
                std::future::pending::<Result<(), Failure>>()
            });
            tokio::time::timeout(Duration::from_millis(10), dropped)
                .await
                .expect_err("the download never ends");
        });
        assert_eq!(desk.phase(), failed("The update could not be installed."));
    }

    fn appimage_tree(root: &Path) -> PathBuf {
        let bin = root.join("usr").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("jotra-tauri");
        std::fs::write(&exe, b"").unwrap();
        exe
    }

    #[test]
    fn a_marker_at_the_root_of_the_install_tree_makes_the_install_managed() {
        let dir = tempfile::tempdir().unwrap();
        let exe = appimage_tree(dir.path());
        let appimage = dir.path().join("Jotra.AppImage");
        assert!(!read_install_facts(&exe, Some(&appimage), true).package_manager_marker);

        std::fs::write(dir.path().join(PACKAGE_MANAGER_MARKER), "pacman\n").unwrap();
        let facts = read_install_facts(&exe, Some(&appimage), true);
        assert!(facts.package_manager_marker);
        assert!(is_managed(&facts));
    }

    #[test]
    fn a_marker_above_the_install_tree_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let exe = appimage_tree(&dir.path().join("jotra"));
        std::fs::write(dir.path().join(PACKAGE_MANAGER_MARKER), "pacman\n").unwrap();
        assert!(!read_install_facts(&exe, None, true).package_manager_marker);
    }

    #[test]
    fn an_unpacked_tree_launched_without_appimage_is_managed() {
        let dir = tempfile::tempdir().unwrap();
        let exe = appimage_tree(dir.path());
        let facts = read_install_facts(&exe, None, true);
        assert!(!facts.appimage_env);
        assert!(facts.target_writable);
        assert!(is_managed(&facts));
        assert!(!is_managed(&read_install_facts(&exe, None, false)));
    }

    #[cfg(unix)]
    #[test]
    fn an_appimage_in_a_directory_the_user_cannot_write_is_managed() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let exe = appimage_tree(&dir.path().join("mounted"));
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let appimage = locked.join("Jotra.AppImage");
        std::fs::write(&appimage, b"").unwrap();

        let writable = read_install_facts(&exe, Some(&appimage), true);
        assert!(writable.target_writable);
        assert!(!is_managed(&writable));

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let root_ignores_modes = std::fs::write(locked.join("probe"), b"").is_ok();
        let facts = read_install_facts(&exe, Some(&appimage), true);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if root_ignores_modes {
            return;
        }
        assert!(!facts.target_writable);
        assert!(is_managed(&facts));
    }

    #[test]
    fn silent_check_only_surfaces_an_available_update() {
        // The whole reason the silent path exists: nothing user-visible unless
        // there is a real update to show.
        for quiet in [Ok(None), Err(network_down())] {
            let desk = Desk::at(UpdatePhase::Idle);
            assert!(block_on(check_silently(desk.phases(), desk.ask(quiet))));
            assert!(desk.shown().is_empty());
            assert_eq!(desk.phase(), UpdatePhase::Idle);
        }
        let desk = Desk::at(UpdatePhase::Idle);
        block_on(check_silently(desk.phases(), desk.ask(Ok(Some(offer())))));
        assert_eq!(desk.shown(), [available()]);
    }

    #[test]
    fn a_silent_check_leaves_a_showing_phase_alone() {
        for phase in [available(), CHECKING, UpdatePhase::Ready] {
            let desk = Desk::at(phase.clone());
            assert!(!block_on(check_silently(desk.phases(), desk.ask(Ok(None)))));
            assert_eq!(desk.requests(), 0);
            assert!(desk.shown().is_empty());
            assert_eq!(desk.phase(), phase);
        }
    }
}
