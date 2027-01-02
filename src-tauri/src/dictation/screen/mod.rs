//! The screen the main window is on: whether the person can be looking at it,
//! and keeping its display awake while they dictate.
//!
//! Each system answers in its own way, in a file that names nothing else of
//! this crate, so it can be type-checked for its target alone.

#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;
#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod platform;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[path = "linux.rs"]
mod platform;

use std::sync::mpsc;
use std::sync::{Arc, OnceLock};

/// The name the system lists the session under among what keeps the display
/// awake.
const AWAKE_REASON: &str = "Dictating";

/// What the system says about the screen; `None` for what it did not say.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScreenState {
    /// Whether the screen is locked.
    pub locked: Option<bool>,
    /// Whether this user's session is the one in front.
    pub in_front: Option<bool>,
    /// Whether the display is asleep.
    pub asleep: Option<bool>,
}

impl ScreenState {
    /// Why nobody can be looking at the window, `None` when somebody can. What
    /// could not be read counts as present.
    pub fn out_of_sight(&self) -> Option<&'static str> {
        if self.locked == Some(true) {
            Some("the screen is locked")
        } else if self.in_front == Some(false) {
            Some("another user is in front")
        } else if self.asleep == Some(true) {
            Some("the display is asleep")
        } else {
            None
        }
    }
}

/// Reads the screen, keeping what the system needs open from one read to the
/// next.
#[derive(Clone, Default)]
pub struct ScreenReader {
    screen: Arc<OnceLock<platform::Screen>>,
}

impl ScreenReader {
    /// The screen's state now. Read on a blocking thread, since a system
    /// service answers it.
    pub async fn read(&self) -> ScreenState {
        let screen = Arc::clone(&self.screen);
        let read = tauri::async_runtime::spawn_blocking(move || {
            let (locked, in_front, asleep) = screen.get_or_init(platform::Screen::open).read();
            ScreenState {
                locked,
                in_front,
                asleep,
            }
        });
        read.await.unwrap_or_else(|error| {
            tracing::warn!(error = %error, "dictation: the screen could not be read");
            ScreenState::default()
        })
    }
}

/// Keeps the display from going to sleep by itself until dropped, where the
/// system allows it.
pub struct AwakeDisplay {
    /// The holding thread ends once this is gone.
    _held: mpsc::Sender<()>,
}

impl AwakeDisplay {
    /// Takes the hold on a thread of its own, which lets it go too: a hold
    /// cannot move between threads on every system, and a desktop may be slow
    /// to grant one.
    pub fn hold() -> Self {
        let (held, released) = mpsc::channel();
        let holding = std::thread::Builder::new()
            .name("dictation-display".to_string())
            .spawn(move || {
                let hold = platform::DisplayHold::take(AWAKE_REASON);
                if hold.is_none() {
                    tracing::warn!("dictation: the display cannot be kept awake");
                }
                let _ = released.recv();
            });
        if let Err(error) = holding {
            tracing::warn!(error = %error, "dictation: the display cannot be kept awake");
        }
        Self { _held: held }
    }
}
