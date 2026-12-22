//! macOS backend: CoreGraphics for display metadata, ScreenCaptureKit for capture.
//!
//! FFI requires `unsafe`; every block carries a `SAFETY:` comment.
#![allow(unsafe_code)]

mod capture;
mod displays;
mod hud;
mod input;
mod keycodes;
mod monitor;
mod permissions;
mod window;

pub use capture::MacCapturer;
pub use hud::MacHud;
pub(crate) use hud::run_app;
pub use input::MacInjector;
pub(crate) use input::post_forged_click;
pub use monitor::MacMonitor;
pub use permissions::request_missing as request_permissions;
pub(crate) use window::own_windows_on_screen;

use std::time::Duration;

use objc2_foundation::NSProcessInfo;
use vardoger_core::Timestamp;

use crate::report::{OsInfo, PermissionStatus, SystemReport};
use crate::{
    DesktopBackend, HudOverlay, InputInjector, PhysicalInputMonitor, Result, ScreenCapturer, clock,
};

const BACKEND: &str = "macos";

/// A CoreFoundation/Objective-C object moved or shared between threads.
pub(crate) struct SendBox<T>(pub T);
// SAFETY: used only for CF/ObjC objects that Apple documents as thread-safe:
// ScreenCaptureKit objects, NSError, CVPixelBuffer, CGEventSource, CFMachPort and
// CFRunLoop (whose `stop` is explicitly callable from other threads).
unsafe impl<T> Send for SendBox<T> {}
// SAFETY: as above; shared access only calls thread-safe methods.
unsafe impl<T> Sync for SendBox<T> {}

/// The application that owns TCC permissions for this process: the terminal or IDE it
/// was launched from, not the `vardoger` binary itself.
const PERMISSION_HINT: &str = "grant it to the app you run vardoger from (Terminal, iTerm, VS Code, ...) \
in System Settings > Privacy & Security, then restart that app";

fn os_version() -> String {
    let v = NSProcessInfo::processInfo().operatingSystemVersion();
    format!("{}.{}.{}", v.majorVersion, v.minorVersion, v.patchVersion)
}

pub fn system_report() -> SystemReport {
    let mut issues = Vec::new();
    let displays = displays::displays().unwrap_or_else(|e| {
        issues.push(format!("could not enumerate displays: {e}"));
        Vec::new()
    });
    if displays.is_empty() && issues.is_empty() {
        issues.push("no active displays".to_owned());
    }

    let permissions = permissions::check();
    for (status, name, purpose) in [
        (
            permissions.screen_recording,
            "Screen & System Audio Recording",
            "screen capture",
        ),
        (permissions.accessibility, "Accessibility", "input control"),
        (
            permissions.input_monitoring,
            "Input Monitoring",
            "physical takeover detection",
        ),
    ] {
        if status != PermissionStatus::Granted {
            issues.push(format!(
                "{name} permission is {status:?} (needed for {purpose}): {PERMISSION_HINT}"
            ));
        }
    }

    SystemReport {
        os: OsInfo::current(Some(os_version())),
        backend: BACKEND,
        capture_api: Some("screencapturekit"),
        displays,
        permissions,
        issues,
    }
}

/// The macOS [`DesktopBackend`]: ScreenCaptureKit capture, CoreGraphics input, an
/// event-tap monitor, and the AppKit HUD (live only inside [`crate::run_app`]).
#[derive(Debug)]
pub struct MacBackend {
    capturer: MacCapturer,
    injector: MacInjector,
    monitor: MacMonitor,
    hud: MacHud,
}

impl MacBackend {
    /// # Errors
    /// A backend error if the input event source cannot be created.
    pub fn new() -> Result<Self> {
        Ok(Self {
            capturer: MacCapturer::new(),
            injector: MacInjector::new()?,
            monitor: MacMonitor::new(),
            hud: MacHud,
        })
    }
}

impl DesktopBackend for MacBackend {
    fn name(&self) -> &'static str {
        BACKEND
    }

    fn now(&self) -> Timestamp {
        clock::now()
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }

    fn capturer(&self) -> &dyn ScreenCapturer {
        &self.capturer
    }

    fn injector(&self) -> &dyn InputInjector {
        &self.injector
    }

    fn monitor(&self) -> &dyn PhysicalInputMonitor {
        &self.monitor
    }

    fn hud(&self) -> &dyn HudOverlay {
        &self.hud
    }
}
