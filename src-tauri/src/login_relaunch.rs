//! What macOS does about Jotra at login by itself.
//!
//! macOS starts the apps that were running at logout again at the next login,
//! with no arguments. While the login item is on, launchd starts Jotra with
//! [`jotra_core::startup::LOGIN_LAUNCH_ARG`], which keeps the window hidden,
//! and a second start by macOS would show it. So this process is left out of
//! that relaunch for as long as the login item is on.

use std::sync::atomic::{AtomicBool, Ordering};

use tauri::AppHandle;

/// What macOS is asked about starting this process again at login. A trait so
/// the asks can be counted without it.
pub trait LoginRelaunch {
    /// Leaves this process out of the apps started again.
    fn disable(&self);
    /// Takes one [`Self::disable`] back.
    fn enable(&self);
}

/// Leaves this process out of the relaunch when the login item comes on, and
/// puts it back when the item goes. AppKit counts the asks, so `left_out`,
/// whether it is out now, lets only a change through.
pub fn settle(left_out: &AtomicBool, entry_on: bool, system: &impl LoginRelaunch) {
    if left_out.swap(entry_on, Ordering::AcqRel) == entry_on {
        return;
    }
    if entry_on {
        system.disable();
    } else {
        system.enable();
    }
}

/// [`settle`] for the running app, on the main thread. Only macOS starts an
/// app again by itself; elsewhere this does nothing.
#[cfg(target_os = "macos")]
pub fn follow(app: &AppHandle, entry_on: bool) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;

    static LEFT_OUT: AtomicBool = AtomicBool::new(false);

    let asked = app.run_on_main_thread(move || {
        let Some(main_thread) = MainThreadMarker::new() else {
            return;
        };
        let application = NSApplication::sharedApplication(main_thread);
        settle(&LEFT_OUT, entry_on, &*application);
    });
    if let Err(error) = asked {
        tracing::warn!(%error, "macOS was not told whether to start Jotra again at login");
    }
}

/// [`settle`] for the running app, on the main thread. Only macOS starts an
/// app again by itself; elsewhere this does nothing.
#[cfg(not(target_os = "macos"))]
pub fn follow(_app: &AppHandle, _entry_on: bool) {}

#[cfg(target_os = "macos")]
impl LoginRelaunch for objc2_app_kit::NSApplication {
    fn disable(&self) {
        self.disableRelaunchOnLogin();
    }

    fn enable(&self) {
        self.enableRelaunchOnLogin();
    }
}
