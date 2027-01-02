//! The screen on Linux: logind says whether the session is locked and whether
//! it is the one in front, and the desktop's screen saver service keeps the
//! display awake. No service common to the desktops says that it sleeps.

use std::time::Duration;

use zbus::blocking::connection::Builder;
use zbus::blocking::Connection;
use zbus::zvariant::OwnedValue;

const LOGIND: &str = "org.freedesktop.login1";
const LOGIND_SESSION: &str = "org.freedesktop.login1.Session";
/// The session of the process that asks, or its user's graphical session for
/// one the desktop started outside it.
const OWN_SESSION: &str = "/org/freedesktop/login1/session/auto";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const SCREEN_SAVER: &str = "org.freedesktop.ScreenSaver";
const SCREEN_SAVER_PATH: &str = "/org/freedesktop/ScreenSaver";
/// The name the desktop lists the hold under.
const APP: &str = "Jotra";
/// How long logind has to answer one read.
const READ_LIMIT: Duration = Duration::from_secs(1);
/// How long the desktop has to start its screen saver service and answer.
const HOLD_LIMIT: Duration = Duration::from_secs(10);

/// Reads the screen of the session this process runs in.
pub struct Screen {
    bus: Option<Connection>,
}

impl Screen {
    /// Connects to the system bus. Without one nothing can be read.
    pub fn open() -> Self {
        Self {
            bus: Builder::system()
                .and_then(|bus| bus.method_timeout(READ_LIMIT).build())
                .ok(),
        }
    }

    /// Whether the session is locked, whether it is the one in front, and
    /// whether the display sleeps, which is never known here. `None` for what
    /// the system did not say.
    pub fn read(&self) -> (Option<bool>, Option<bool>, Option<bool>) {
        (self.session("LockedHint"), self.session("Active"), None)
    }

    /// A flag logind keeps for the session.
    fn session(&self, property: &str) -> Option<bool> {
        let answer = self
            .bus
            .as_ref()?
            .call_method(
                Some(LOGIND),
                OWN_SESSION,
                Some(PROPERTIES),
                "Get",
                &(LOGIND_SESSION, property),
            )
            .ok()?;
        let value: OwnedValue = answer.body().deserialize().ok()?;
        value.try_into().ok()
    }
}

/// Keeps the display from going to sleep by itself until dropped.
pub struct DisplayHold {
    /// The desktop also ends the hold when this connection closes.
    bus: Connection,
    cookie: u32,
}

impl DisplayHold {
    /// Takes the hold; `reason` names it where the desktop lists what keeps
    /// the display awake. `None` where the desktop has no such service.
    pub fn take(reason: &str) -> Option<Self> {
        let bus = Builder::session()
            .and_then(|bus| bus.method_timeout(HOLD_LIMIT).build())
            .ok()?;
        let answer = bus
            .call_method(
                Some(SCREEN_SAVER),
                SCREEN_SAVER_PATH,
                Some(SCREEN_SAVER),
                "Inhibit",
                &(APP, reason),
            )
            .ok()?;
        let cookie = answer.body().deserialize().ok()?;
        Some(Self { bus, cookie })
    }
}

impl Drop for DisplayHold {
    fn drop(&mut self) {
        let _ = self.bus.call_method(
            Some(SCREEN_SAVER),
            SCREEN_SAVER_PATH,
            Some(SCREEN_SAVER),
            "UnInhibit",
            &self.cookie,
        );
    }
}
