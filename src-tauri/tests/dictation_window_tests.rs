//! What the main window ends: hiding, minimizing or closing it, or hiding the
//! application, stops the live session; a page load in it cancels a start in
//! progress; the watchdog that reads the window's state and the screen's lives
//! exactly as long as its session; and a quit waits longer for a live one.

#[path = "support/app_state.rs"]
mod app_state;

use std::future::{pending, ready, Ready};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use app_state::AppStateBuilder;
use jotra_core::events::bus::JotraEvent;
use jotra_core::recovery::{quit_flush_limit, QUIT_FLUSH_TIMEOUT};
use jotra_tauri_lib::dictation::screen::{AwakeDisplay, ScreenReader, ScreenState};
use jotra_tauri_lib::dictation::session::Controls;
use jotra_tauri_lib::dictation::window::{
    cancel_on_page_load, read_on_main_thread, read_window_state, sight_after, stop_after,
    stop_when_gone, stop_when_out_of_sight, Sight, SightWatch, WindowState, MAIN_WINDOW,
    WATCH_PERIOD,
};
use jotra_tauri_lib::dictation::{spawn_watched, DictationState};
use jotra_tauri_lib::quit::{flush_limit, QuitState};
use jotra_tauri_lib::relaunch::{shut_down_for_relaunch, RelaunchShutdown};
use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
use tauri::webview::PageLoadEvent;
use tauri::{Manager, PhysicalSize, WindowEvent};

fn app_with_window(label: &str) -> tauri::App<MockRuntime> {
    let app = mock_builder()
        .manage(DictationState::default())
        .build(mock_context(noop_assets()))
        .expect("mock app");
    tauri::WebviewWindowBuilder::new(&app, label, Default::default())
        .build()
        .expect("window");
    app
}

/// A main window with a live session, and the controls that session
/// watches.
fn live_session(app: &tauri::App<MockRuntime>) -> (u32, Controls) {
    let state = app.state::<DictationState>();
    let reservation = state.reserve().expect("the slot is free");
    let id = reservation.id();
    let controls = reservation.controls();
    reservation.keep();
    (id, controls)
}

#[test]
fn the_main_window_state_is_read_from_the_window() {
    let app = app_with_window(MAIN_WINDOW);
    let read = [
        read_window_state(app.handle()),
        tauri::async_runtime::block_on(read_on_main_thread(app.handle().clone()))
            .expect("the main thread answers"),
    ];
    for state in read {
        let (visible, minimized, app_hidden) = state.expect("a main window");
        assert_eq!((visible, minimized), (Some(true), Some(false)));
        assert_ne!(app_hidden, Some(true));
    }
    let without_main = app_with_window("capture");
    assert_eq!(read_window_state(without_main.handle()), None);
}

#[test]
fn closing_the_main_window_stops_the_live_session() {
    let app = app_with_window(MAIN_WINDOW);
    let (id, controls) = live_session(&app);

    assert_eq!(
        stop_when_out_of_sight(app.handle(), "capture", &WindowEvent::Destroyed),
        None
    );
    assert_eq!(
        stop_when_out_of_sight(app.handle(), MAIN_WINDOW, &WindowEvent::Focused(false)),
        None,
        "a window still on screen keeps the session"
    );
    assert!(!controls.stop.is_cancelled());

    assert_eq!(
        stop_when_out_of_sight(app.handle(), MAIN_WINDOW, &WindowEvent::Destroyed),
        Some(id)
    );
    assert!(controls.stop.is_cancelled());
    assert!(!controls.cancel.is_cancelled(), "a stop, not a cancel");
}

#[test]
fn a_hidden_or_minimized_main_window_stops_the_session_on_focus_or_resize() {
    let resized = WindowEvent::Resized(PhysicalSize::new(800, 600));
    for (event, state) in [
        (
            WindowEvent::Focused(false),
            (Some(false), Some(false), None),
        ),
        (WindowEvent::Focused(false), (Some(true), Some(true), None)),
        (
            WindowEvent::Focused(false),
            (Some(true), Some(false), Some(true)),
        ),
        (resized.clone(), (Some(true), Some(true), None)),
        (resized.clone(), (Some(false), Some(false), None)),
    ] {
        let app = app_with_window(MAIN_WINDOW);
        let (id, controls) = live_session(&app);
        assert_eq!(
            stop_after(app.handle(), MAIN_WINDOW, sight_after(&event), || Some(
                state
            )),
            Some(id),
            "{event:?} with {state:?}"
        );
        assert!(controls.stop.is_cancelled());
        assert!(!controls.cancel.is_cancelled(), "a stop, not a cancel");
    }
}

#[test]
fn a_main_window_on_screen_or_another_window_keeps_the_session() {
    let app = app_with_window(MAIN_WINDOW);
    let (_, controls) = live_session(&app);
    let on_screen = || Some((Some(true), Some(false), Some(false)));
    for event in [
        WindowEvent::Focused(false),
        WindowEvent::Resized(PhysicalSize::new(800, 600)),
    ] {
        assert_eq!(
            stop_after(app.handle(), MAIN_WINDOW, sight_after(&event), on_screen),
            None
        );
    }
    assert_eq!(
        stop_after(
            app.handle(),
            MAIN_WINDOW,
            sight_after(&WindowEvent::Focused(true)),
            || Some((Some(true), Some(true), Some(true)))
        ),
        None,
        "an event that changes nothing reads no state"
    );
    assert_eq!(
        stop_after(app.handle(), "capture", Sight::Gone, || None),
        None
    );
    assert!(!controls.stop.is_cancelled());
}

#[test]
fn a_minimized_main_window_or_a_hidden_application_stops_the_session() {
    let app = app_with_window(MAIN_WINDOW);
    assert_eq!(stop_when_gone(app.handle()), None, "nothing is live");
    let (id, controls) = live_session(&app);
    assert_eq!(stop_when_gone(app.handle()), Some(id));
    assert!(controls.stop.is_cancelled());
    assert!(!controls.cancel.is_cancelled());
}

const TICK: Duration = Duration::from_millis(5);

/// Waits up to five seconds for `done`.
async fn wait_for(what: &str, done: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !done() {
            tokio::time::sleep(TICK).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// A read that finds the main window on screen in an application hidden once
/// `hidden` is set, counting the reads in `reads`.
fn reader(
    hidden: &Arc<AtomicBool>,
    reads: &Arc<AtomicUsize>,
) -> impl Fn() -> Ready<Option<Option<WindowState>>> + Send + Sync + 'static {
    let (hidden, reads) = (Arc::clone(hidden), Arc::clone(reads));
    move || {
        reads.fetch_add(1, Ordering::SeqCst);
        let app_hidden = hidden.load(Ordering::SeqCst);
        ready(Some(Some((Some(true), Some(false), Some(app_hidden)))))
    }
}

/// A main window on screen in an application that is not hidden.
fn window_on_screen() -> Ready<Option<Option<WindowState>>> {
    ready(Some(Some((Some(true), Some(false), Some(false)))))
}

/// A screen the person is at.
const IN_USE: ScreenState = ScreenState {
    locked: Some(false),
    in_front: Some(true),
    asleep: Some(false),
};

fn screen_in_use() -> Ready<ScreenState> {
    ready(IN_USE)
}

/// Waits for the watchdog to end by itself.
async fn until_ended(watch: &mut SightWatch) {
    tokio::time::timeout(Duration::from_secs(5), &mut watch.0)
        .await
        .expect("the watchdog ends")
        .expect("the watchdog ran to its end");
}

#[test]
fn the_watchdog_stops_its_session_once_the_window_leaves_the_screen() {
    let app = app_with_window(MAIN_WINDOW);
    let (id, controls) = live_session(&app);
    let (hidden, reads) = (Arc::new(AtomicBool::new(false)), Arc::default());
    let window = reader(&hidden, &reads);
    let mut watch = SightWatch::with_readers(app.handle(), id, TICK, window, screen_in_use);
    tauri::async_runtime::block_on(async {
        wait_for("three reads", || reads.load(Ordering::SeqCst) >= 3).await;
        assert!(!controls.stop.is_cancelled(), "on screen keeps the session");
        hidden.store(true, Ordering::SeqCst);
        until_ended(&mut watch).await;
    });
    assert!(controls.stop.is_cancelled());
    assert!(!controls.cancel.is_cancelled(), "a stop, not a cancel");
}

#[test]
fn a_screen_nobody_can_be_at_stops_the_session_over_a_visible_window() {
    for (what, screen) in [
        (
            "locked",
            ScreenState {
                locked: Some(true),
                ..IN_USE
            },
        ),
        (
            "left to another user",
            ScreenState {
                in_front: Some(false),
                ..IN_USE
            },
        ),
        (
            "asleep",
            ScreenState {
                asleep: Some(true),
                ..IN_USE
            },
        ),
    ] {
        let app = app_with_window(MAIN_WINDOW);
        let (id, controls) = live_session(&app);
        let mut watch =
            SightWatch::with_readers(app.handle(), id, TICK, window_on_screen, move || {
                ready(screen)
            });
        tauri::async_runtime::block_on(until_ended(&mut watch));
        assert!(controls.stop.is_cancelled(), "{what}");
        assert!(!controls.cancel.is_cancelled(), "a stop, not a cancel");
    }
}

#[test]
fn a_screen_in_use_or_one_that_was_not_read_keeps_the_session() {
    for screen in [IN_USE, ScreenState::default()] {
        let app = app_with_window(MAIN_WINDOW);
        let (id, controls) = live_session(&app);
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&reads);
        let _watch =
            SightWatch::with_readers(app.handle(), id, TICK, window_on_screen, move || {
                counted.fetch_add(1, Ordering::SeqCst);
                ready(screen)
            });
        tauri::async_runtime::block_on(wait_for("three reads", || {
            reads.load(Ordering::SeqCst) >= 3
        }));
        assert!(!controls.stop.is_cancelled(), "{screen:?}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn the_lock_is_read_as_the_console_reports_it() {
    let root = std::process::Command::new("/usr/sbin/ioreg")
        .args(["-n", "Root", "-d1"])
        .output()
        .expect("ioreg runs");
    let root = String::from_utf8_lossy(&root.stdout).into_owned();
    let console = ["Yes", "No"]
        .into_iter()
        .find(|value| root.contains(&format!("\"IOConsoleLocked\" = {value}")));
    let read = tauri::async_runtime::block_on(ScreenReader::default().read());
    // A process outside a graphical session reads neither.
    if let (Some(console), Some(locked)) = (console, read.locked) {
        assert_eq!(locked, console == "Yes");
    }
}

#[test]
fn neither_read_waits_for_the_other_to_answer() {
    let locked = ScreenState {
        locked: Some(true),
        ..IN_USE
    };
    let app = app_with_window(MAIN_WINDOW);
    let (id, controls) = live_session(&app);
    let mut watch =
        SightWatch::with_readers(app.handle(), id, TICK, pending, move || ready(locked));
    tauri::async_runtime::block_on(until_ended(&mut watch));
    assert!(
        controls.stop.is_cancelled(),
        "locked while the main thread hangs"
    );

    app.state::<DictationState>().release(id);
    let (id, controls) = live_session(&app);
    let gone = || ready(Some(None));
    let mut watch = SightWatch::with_readers(app.handle(), id, TICK, gone, pending);
    tauri::async_runtime::block_on(until_ended(&mut watch));
    assert!(
        controls.stop.is_cancelled(),
        "no window while the system does not answer"
    );
}

#[test]
fn the_watchdog_ends_when_its_session_ends_or_is_asked_to_end() {
    let ends: [fn(&DictationState, u32); 3] = [
        DictationState::release,
        DictationState::stop,
        DictationState::cancel,
    ];
    for end in ends {
        let app = app_with_window(MAIN_WINDOW);
        let (id, _) = live_session(&app);
        let (hidden, reads) = (Arc::new(AtomicBool::new(false)), Arc::default());
        end(&app.state::<DictationState>(), id);
        let window = reader(&hidden, &reads);
        let mut watch = SightWatch::with_readers(app.handle(), id, TICK, window, screen_in_use);
        tauri::async_runtime::block_on(until_ended(&mut watch));
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "an ended session is not read"
        );
    }
}

#[test]
fn dropping_the_watchdog_ends_it() {
    let app = app_with_window(MAIN_WINDOW);
    let (id, controls) = live_session(&app);
    let (hidden, reads) = (Arc::new(AtomicBool::new(false)), Arc::default());
    let window = reader(&hidden, &reads);
    let watch = SightWatch::with_readers(app.handle(), id, TICK, window, screen_in_use);
    tauri::async_runtime::block_on(async {
        wait_for("a read", || reads.load(Ordering::SeqCst) >= 1).await;
        drop(watch);
        tokio::time::sleep(TICK * 10).await;
        let after_drop = reads.load(Ordering::SeqCst);
        hidden.store(true, Ordering::SeqCst);
        tokio::time::sleep(TICK * 10).await;
        assert_eq!(reads.load(Ordering::SeqCst), after_drop);
    });
    assert!(!controls.stop.is_cancelled());
}

#[test]
fn the_watchdog_reads_on_its_period_and_ends_with_the_session() {
    let app = app_with_window(MAIN_WINDOW);
    let (id, controls) = live_session(&app);
    let window = app.handle().clone();
    let mut watch = SightWatch::with_readers(
        app.handle(),
        id,
        WATCH_PERIOD,
        move || read_on_main_thread(window.clone()),
        // The screen of the machine that runs the tests may be locked.
        screen_in_use,
    );
    tauri::async_runtime::block_on(async {
        tokio::time::sleep(WATCH_PERIOD + WATCH_PERIOD / 2).await;
        assert!(
            !controls.stop.is_cancelled(),
            "the mock window is on screen"
        );
        app.state::<DictationState>().release(id);
        tokio::time::timeout(WATCH_PERIOD * 3, &mut watch.0)
            .await
            .expect("the watchdog ends")
            .expect("the watchdog ran to its end");
    });
}

/// One watched session at a time keeps the display awake, so what `pmset`
/// lists for this process is that session's.
static WATCHED: Mutex<()> = Mutex::new(());

#[test]
fn a_watched_session_with_no_main_window_ends_and_frees_its_slot() {
    let _watched = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
    let app = app_with_window("capture");
    let (id, controls) = live_session(&app);
    let stop = controls.stop.clone();
    let task = spawn_watched(app.handle(), id, async move { stop.cancelled().await });
    tauri::async_runtime::block_on(async {
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("the watchdog stops the session")
            .expect("the session ran to its end");
    });
    assert!(!controls.cancel.is_cancelled(), "a stop, not a cancel");
    assert!(!app.state::<DictationState>().is_busy(), "the slot is free");
}

#[test]
fn a_watched_session_that_panics_frees_its_slot() {
    let _watched = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
    let app = app_with_window(MAIN_WINDOW);
    let (id, _) = live_session(&app);
    let task = spawn_watched(app.handle(), id, async { panic!("the session failed") });
    assert!(tauri::async_runtime::block_on(task).is_err());
    assert!(!app.state::<DictationState>().is_busy());
}

#[test]
fn the_system_answers_for_the_screen_and_takes_a_hold_on_its_display() {
    let _watched = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
    let screen = ScreenReader::default();
    let display = AwakeDisplay::hold();
    tauri::async_runtime::block_on(async {
        for read in ["first", "second"] {
            tokio::time::timeout(Duration::from_secs(10), screen.read())
                .await
                .unwrap_or_else(|_| panic!("the {read} read was not answered"));
        }
    });
    drop(display);
}

/// Whether macOS lists this process among what keeps the display awake.
#[cfg(target_os = "macos")]
fn keeps_the_display_awake() -> bool {
    let listed = std::process::Command::new("/usr/bin/pmset")
        .args(["-g", "assertions"])
        .output()
        .expect("pmset runs");
    let own = format!("pid {}(", std::process::id());
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .any(|line| line.contains(&own) && line.contains("PreventUserIdleDisplaySleep"))
}

#[cfg(target_os = "macos")]
#[test]
fn the_display_stays_awake_until_the_session_ends() {
    let _watched = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
    let app = app_with_window(MAIN_WINDOW);
    let (id, _) = live_session(&app);
    let (end, ended) = tokio::sync::oneshot::channel::<()>();
    tauri::async_runtime::block_on(async {
        let let_go = || !keeps_the_display_awake();
        wait_for("an earlier session to let the display go", let_go).await;
        let task = spawn_watched(app.handle(), id, async move {
            let _ = ended.await;
        });
        wait_for("the display to be kept awake", keeps_the_display_awake).await;
        end.send(()).expect("the session still runs");
        task.await.expect("the session ran to its end");
        wait_for("the display to be let go", let_go).await;
    });
}

#[test]
fn a_quit_waits_longer_while_a_session_is_live() {
    let app = app_with_window(MAIN_WINDOW);
    assert_eq!(flush_limit(app.handle()), quit_flush_limit(false));
    let (id, _) = live_session(&app);
    assert_eq!(flush_limit(app.handle()), quit_flush_limit(true));
    app.state::<DictationState>().release(id);
    assert_eq!(flush_limit(app.handle()), quit_flush_limit(false));
}

/// Confirms the flush later than a quit with nothing dictated would wait.
fn confirm_late(quit: &Arc<QuitState>) {
    let window = Arc::clone(quit);
    std::thread::spawn(move || {
        std::thread::sleep(QUIT_FLUSH_TIMEOUT + Duration::from_millis(200));
        window.confirm_flush();
    });
}

#[test]
fn a_window_that_waited_for_the_session_still_answers_the_quit() {
    let app = app_with_window(MAIN_WINDOW);
    let _live = live_session(&app);
    let quit = Arc::new(QuitState::new());
    let limit = flush_limit(app.handle());
    confirm_late(&quit);
    assert!(quit.wait_for_flush(limit));
}

#[test]
fn each_quit_reads_its_limit_before_it_asks_the_window() {
    // Both paths need a running app, so their order is read from the source.
    for source in [
        include_str!("../src/lib.rs"),
        include_str!("../src/quit_macos.rs"),
    ] {
        let (_, after) = source
            .split_once("quit::flush_limit(")
            .expect("the limit is read");
        let (_, after) = after
            .split_once("JotraEvent::FlushBeforeQuit")
            .expect("then the window is asked");
        assert!(after.contains(".wait_for_flush(flush_limit)"));
    }
}

#[test]
fn a_relaunch_waits_for_the_window_as_long_as_it_is_told() {
    let dir = tempfile::tempdir().expect("a folder");
    let state = AppStateBuilder::new(dir.path()).build();
    state.frontend_ready.store(true, Ordering::SeqCst);
    let quit = Arc::clone(&state.quit);
    state.event_bus.subscribe(move |event| {
        if matches!(event, JotraEvent::FlushBeforeQuit) {
            confirm_late(&quit);
        }
    });
    let mut flushed = false;
    let outcome = shut_down_for_relaunch(&state, quit_flush_limit(true), || {
        flushed = state.quit.wait_for_flush(Duration::ZERO);
    });
    assert_eq!(outcome, RelaunchShutdown::Finished);
    assert!(flushed, "the window had not answered yet");
}

#[cfg(target_os = "macos")]
#[test]
fn appkit_reporting_the_main_window_minimized_stops_the_session() {
    use jotra_tauri_lib::dictation::window::observe_minimize;
    use objc2::rc::Retained;
    use objc2::runtime::NSObject;
    use objc2_app_kit::NSWindowDidMiniaturizeNotification;
    use objc2_foundation::NSNotificationCenter;

    let app = app_with_window(MAIN_WINDOW);
    let (_, controls) = live_session(&app);
    let main = NSObject::new();
    let other = NSObject::new();
    let main_ptr = Retained::as_ptr(&main) as usize;
    observe_minimize(app.handle(), move |_, window| window as usize == main_ptr);

    let post = |window: &NSObject| {
        // SAFETY: the name is AppKit's constant and any object may carry it.
        unsafe {
            NSNotificationCenter::defaultCenter()
                .postNotificationName_object(NSWindowDidMiniaturizeNotification, Some(window));
        }
    };
    post(&other);
    assert!(
        !controls.stop.is_cancelled(),
        "another window was minimized"
    );
    post(&main);
    assert!(controls.stop.is_cancelled());
    assert!(!controls.cancel.is_cancelled());
}

#[cfg(target_os = "macos")]
#[test]
fn appkit_reporting_the_application_hidden_stops_the_session() {
    use jotra_tauri_lib::dictation::window::observe_app_hide;
    use objc2::runtime::NSObject;
    use objc2_app_kit::NSApplicationDidHideNotification;
    use objc2_foundation::NSNotificationCenter;

    let app = app_with_window(MAIN_WINDOW);
    let (_, controls) = live_session(&app);
    observe_app_hide(app.handle());
    assert!(!controls.stop.is_cancelled());
    // SAFETY: the name is AppKit's constant and any object may carry it.
    unsafe {
        NSNotificationCenter::defaultCenter()
            .postNotificationName_object(NSApplicationDidHideNotification, Some(&NSObject::new()));
    }
    assert!(controls.stop.is_cancelled());
    assert!(!controls.cancel.is_cancelled());
}

#[test]
fn a_page_load_in_the_main_window_cancels_a_start_in_progress() {
    let app = app_with_window(MAIN_WINDOW);
    let state = app.state::<DictationState>();
    let reservation = state.reserve().expect("the slot is free");
    let controls = reservation.controls();

    assert_eq!(
        cancel_on_page_load(app.handle(), "capture", PageLoadEvent::Started),
        None
    );
    assert!(!controls.cancel.is_cancelled());
    assert_eq!(
        cancel_on_page_load(app.handle(), MAIN_WINDOW, PageLoadEvent::Started),
        Some(reservation.id())
    );
    assert!(controls.cancel.is_cancelled());
}
