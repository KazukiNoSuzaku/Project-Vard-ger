//! TCC permission checks. `check` only queries; the `request_*` functions may prompt.

use std::ffi::c_void;
use std::sync::Once;

use objc2::rc::Retained;
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_foundation::{NSDictionary, NSNumber, NSString};

use crate::report::{PermissionStatus, Permissions};

// IOHIDRequestType / IOHIDAccessType from <IOKit/hidsystem/IOHIDLib.h>.
const IOHID_REQUEST_TYPE_LISTEN_EVENT: u32 = 1;
const IOHID_ACCESS_TYPE_GRANTED: u32 = 0;
const IOHID_ACCESS_TYPE_DENIED: u32 = 1;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    /// Returns a `Boolean` (u8): whether this process is trusted for Accessibility.
    safe fn AXIsProcessTrusted() -> u8;
    /// Like `AXIsProcessTrusted`, but with `{AXTrustedCheckOptionPrompt: true}` shows the
    /// system prompt and adds the app to the Accessibility list.
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> u8;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    /// Checks (without prompting) whether this process may listen to HID events.
    safe fn IOHIDCheckAccess(request_type: u32) -> u32;
    /// Prompts (once per app) for HID access and adds the app to the Input Monitoring list.
    safe fn IOHIDRequestAccess(request_type: u32) -> u8;
}

pub fn screen_recording() -> PermissionStatus {
    if CGPreflightScreenCaptureAccess() {
        PermissionStatus::Granted
    } else {
        PermissionStatus::Denied
    }
}

/// Ask macOS to prompt for Screen Recording, at most once per process. The first time
/// this shows the system dialog and lists the hosting app in System Settings; a grant
/// only takes effect after that app restarts, so callers still fail this attempt.
pub fn request_screen_recording_once() {
    static REQUESTED: Once = Once::new();
    REQUESTED.call_once(|| {
        CGRequestScreenCaptureAccess();
    });
}

/// Ask macOS to prompt for every permission vardoger needs that is not yet granted.
/// Each prompt also lists the hosting app in System Settings so the user can toggle it.
/// Grants take effect after the hosting app restarts.
pub fn request_missing() {
    let current = check();
    if current.screen_recording != PermissionStatus::Granted {
        CGRequestScreenCaptureAccess();
    }
    if current.accessibility != PermissionStatus::Granted {
        // The value of `kAXTrustedCheckOptionPrompt`.
        let key = NSString::from_str("AXTrustedCheckOptionPrompt");
        let yes = NSNumber::new_bool(true);
        let options: Retained<NSDictionary<NSString, NSNumber>> =
            NSDictionary::from_slices(&[&*key], &[&*yes]);
        // SAFETY: NSDictionary is toll-free bridged to CFDictionaryRef, and `options`
        // outlives the call.
        unsafe { AXIsProcessTrustedWithOptions(Retained::as_ptr(&options).cast()) };
    }
    if current.input_monitoring != PermissionStatus::Granted {
        IOHIDRequestAccess(IOHID_REQUEST_TYPE_LISTEN_EVENT);
    }
}

pub fn accessibility() -> PermissionStatus {
    if AXIsProcessTrusted() != 0 {
        PermissionStatus::Granted
    } else {
        PermissionStatus::Denied
    }
}

pub fn input_monitoring() -> PermissionStatus {
    match IOHIDCheckAccess(IOHID_REQUEST_TYPE_LISTEN_EVENT) {
        IOHID_ACCESS_TYPE_GRANTED => PermissionStatus::Granted,
        IOHID_ACCESS_TYPE_DENIED => PermissionStatus::Denied,
        _ => PermissionStatus::Unknown,
    }
}

pub fn check() -> Permissions {
    Permissions {
        screen_recording: screen_recording(),
        accessibility: accessibility(),
        input_monitoring: input_monitoring(),
    }
}
