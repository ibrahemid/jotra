//! The screen on Windows: the session's own record says whether it is locked
//! or another user is in front, the power manager reports when the display
//! turns off, and a power request keeps it on.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE};
use windows::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRequestDisplayRequired, PowerSetRequest,
    PowerSettingRegisterNotification, PowerSettingUnregisterNotification,
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY, POWERBROADCAST_SETTING,
};
use windows::Win32::System::RemoteDesktop::{
    WTSDisconnected, WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSQuerySessionInformationW,
    WTSSessionInfoEx, WTSINFOEXW, WTSINFOEX_LEVEL1_W, WTS_CURRENT_SERVER_HANDLE,
    WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK,
};
use windows::Win32::System::SystemServices::{
    GUID_CONSOLE_DISPLAY_STATE, POWER_REQUEST_CONTEXT_VERSION,
};
use windows::Win32::System::Threading::{
    POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
};
use windows::Win32::UI::WindowsAndMessaging::{DEVICE_NOTIFY_CALLBACK, PBT_POWERSETTINGCHANGE};

/// The display state the power manager last reported: off, on or dimmed.
static DISPLAY: AtomicU32 = AtomicU32::new(NOT_REPORTED);
const DISPLAY_OFF: u32 = 0;
const NOT_REPORTED: u32 = u32::MAX;

/// Reads the screen of the session this process runs in.
pub struct Screen {
    /// The registration that keeps [`DISPLAY`] current.
    reports: Option<HPOWERNOTIFY>,
}

impl Screen {
    /// Asks the power manager to report the display, which it does at once
    /// and on every change until the value is dropped.
    pub fn open() -> Self {
        DISPLAY.store(NOT_REPORTED, Ordering::SeqCst);
        let mut recipient = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(on_display_state),
            Context: ptr::null_mut(),
        };
        let mut registration: *mut c_void = ptr::null_mut();
        // SAFETY: both pointers are live for the call, which copies what the
        // first one holds; the callback is a function with no state of its
        // own, so it may run until the registration ends.
        let status = unsafe {
            PowerSettingRegisterNotification(
                &GUID_CONSOLE_DISPLAY_STATE,
                DEVICE_NOTIFY_CALLBACK,
                HANDLE(ptr::from_mut(&mut recipient).cast()),
                &mut registration,
            )
        };
        Self {
            reports: (status == ERROR_SUCCESS).then_some(HPOWERNOTIFY(registration as isize)),
        }
    }

    /// Whether the session is locked, whether it is the one in front, and
    /// whether the display is off. `None` for what the system did not say.
    pub fn read(&self) -> (Option<bool>, Option<bool>, Option<bool>) {
        let Some(session) = session() else {
            return (None, None, None);
        };
        let locked = match session.SessionFlags as u32 {
            WTS_SESSIONSTATE_LOCK => Some(true),
            WTS_SESSIONSTATE_UNLOCK => Some(false),
            _ => None,
        };
        // Switching users disconnects the session that was in front.
        let in_front = session.SessionState != WTSDisconnected;
        // The report is about the machine's own display, which a person
        // working over Remote Desktop is not looking at.
        // SAFETY: takes no arguments and reads one number.
        let at_console = session.SessionId == unsafe { WTSGetActiveConsoleSessionId() };
        let asleep = match DISPLAY.load(Ordering::SeqCst) {
            NOT_REPORTED => None,
            state => at_console.then_some(state == DISPLAY_OFF),
        };
        (locked, Some(in_front), asleep)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if let Some(reports) = self.reports.take() {
            // SAFETY: the registration is this value's own and ends once.
            let _ = unsafe { PowerSettingUnregisterNotification(reports) };
        }
    }
}

/// Keeps the display state the power manager reports, on a thread of its own.
unsafe extern "system" fn on_display_state(
    _context: *const c_void,
    kind: u32,
    setting: *const c_void,
) -> u32 {
    if kind != PBT_POWERSETTINGCHANGE || setting.is_null() {
        return ERROR_SUCCESS.0;
    }
    let setting = setting.cast::<POWERBROADCAST_SETTING>();
    // SAFETY: with this kind the system passes a power setting that lives for
    // the call and whose data is as long as it says.
    unsafe {
        if (*setting).PowerSetting == GUID_CONSOLE_DISPLAY_STATE
            && (*setting).DataLength as usize >= size_of::<u32>()
        {
            let state = ptr::addr_of!((*setting).Data).cast::<u32>();
            DISPLAY.store(state.read_unaligned(), Ordering::SeqCst);
        }
    }
    ERROR_SUCCESS.0
}

/// The system's record of this process's session.
fn session() -> Option<WTSINFOEX_LEVEL1_W> {
    let mut record = PWSTR::null();
    let mut len = 0;
    // SAFETY: both out pointers are live for the call.
    unsafe {
        WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut record,
            &mut len,
        )
    }
    .ok()?;
    if record.is_null() {
        return None;
    }
    let info = (len as usize >= size_of::<WTSINFOEXW>()).then(|| {
        // SAFETY: the record is at least as long as the structure read.
        unsafe { record.0.cast::<WTSINFOEXW>().read_unaligned() }
    });
    // SAFETY: the call above allocated the record, and nothing reads it after.
    unsafe { WTSFreeMemory(record.0.cast()) };
    let info = info.filter(|info| info.Level == 1)?;
    // SAFETY: a record of level 1 holds this member.
    Some(unsafe { info.Data.WTSInfoExLevel1 })
}

/// Keeps the display from turning off by itself until dropped.
pub struct DisplayHold(HANDLE);

impl DisplayHold {
    /// Takes the hold; `reason` names it where the system lists what keeps
    /// the display on. `None` where the system refuses it.
    pub fn take(reason: &str) -> Option<Self> {
        let mut reason: Vec<u16> = reason.encode_utf16().chain([0]).collect();
        let context = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: PWSTR(reason.as_mut_ptr()),
            },
        };
        // SAFETY: the context and its text are live for the call, which
        // copies them.
        let hold = Self(unsafe { PowerCreateRequest(&context) }.ok()?);
        // SAFETY: the request is live until `drop` closes it.
        unsafe { PowerSetRequest(hold.0, PowerRequestDisplayRequired) }.ok()?;
        Some(hold)
    }
}

impl Drop for DisplayHold {
    fn drop(&mut self) {
        // SAFETY: the request is this value's own and is closed once.
        unsafe {
            let _ = PowerClearRequest(self.0, PowerRequestDisplayRequired);
            let _ = CloseHandle(self.0);
        }
    }
}
