//! The screen on macOS: Quartz says whether the session is locked, whether it
//! is the one on the console and whether the display sleeps, and a process
//! activity keeps the display awake.

use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_graphics::{
    kCGNullDirectDisplay, CGDisplayIsAsleep, CGMainDisplayID, CGSessionCopyCurrentDictionary,
};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};

/// True while the lock screen shows, and absent otherwise. No header names it.
const LOCKED: &str = "CGSSessionScreenIsLocked";
/// The value of `kCGSessionOnConsoleKey`: false while another user is in
/// front.
const ON_CONSOLE: &str = "kCGSSessionOnConsoleKey";

/// Reads the screen of the session this process runs in.
pub struct Screen;

impl Screen {
    /// Ready to read; macOS keeps nothing open between reads.
    pub fn open() -> Self {
        Self
    }

    /// Whether the session is locked, whether it is the one in front, and
    /// whether the display sleeps. `None` for what the system did not say.
    pub fn read(&self) -> (Option<bool>, Option<bool>, Option<bool>) {
        let (locked, in_front) = match session() {
            Some(session) => (
                Some(flag(&session, LOCKED).unwrap_or(false)),
                flag(&session, ON_CONSOLE),
            ),
            None => (None, None),
        };
        (locked, in_front, is_display_asleep())
    }
}

/// What Quartz knows of this session; `None` outside a graphical one.
fn session() -> Option<CFRetained<CFDictionary<CFString, CFType>>> {
    let session = CGSessionCopyCurrentDictionary()?;
    // SAFETY: Quartz keys this dictionary by strings, and each of its values
    // is a Core Foundation object.
    Some(unsafe { CFRetained::cast_unchecked(session) })
}

/// The flag `session` holds under `key`, as a boolean or a number.
fn flag(session: &CFDictionary<CFString, CFType>, key: &str) -> Option<bool> {
    let value = session.get(&CFString::from_str(key))?;
    match value.downcast_ref::<CFBoolean>() {
        Some(flag) => Some(flag.as_bool()),
        None => value
            .downcast_ref::<CFNumber>()
            .and_then(CFNumber::as_i64)
            .map(|number| number != 0),
    }
}

/// Whether the main display sleeps. A Mac with no display has none to ask:
/// Quartz would call that one asleep.
fn is_display_asleep() -> Option<bool> {
    let display = CGMainDisplayID();
    (display != kCGNullDirectDisplay).then(|| CGDisplayIsAsleep(display))
}

/// Keeps the display from going to sleep by itself until dropped.
pub struct DisplayHold(Retained<ProtocolObject<dyn NSObjectProtocol>>);

impl DisplayHold {
    /// Takes the hold; `reason` names it where the system lists what keeps
    /// the display awake.
    pub fn take(reason: &str) -> Option<Self> {
        Some(Self(
            NSProcessInfo::processInfo().beginActivityWithOptions_reason(
                NSActivityOptions::IdleDisplaySleepDisabled,
                &NSString::from_str(reason),
            ),
        ))
    }
}

impl Drop for DisplayHold {
    fn drop(&mut self) {
        // SAFETY: this is the object `beginActivity` returned, ended once.
        unsafe { NSProcessInfo::processInfo().endActivity(&self.0) };
    }
}
