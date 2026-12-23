//! Raise and focus a window by its `CGWindowID`. Never matches by title.
//!
//! 1. `CGWindowListCopyWindowInfo` maps the window id to its owning process.
//! 2. The app is brought frontmost via its AX element.
//! 3. Its AX windows are matched *by id* (`_AXUIElementGetWindow`) and the match is
//!    raised and made main.

use std::ptr::NonNull;

use objc2::runtime::AnyObject;
use objc2_application_services::{AXError, AXUIElement};
use objc2_core_foundation::{CFArray, CFBoolean, CFRetained, CFString, CFType, kCFBooleanTrue};
use objc2_core_graphics::{CGWindowListCopyWindowInfo, CGWindowListOption};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, ns_string};
use vardoger_core::{Rect, WindowId};

use super::BACKEND;
use crate::{PlatformError, Result, WindowInfo};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    /// Private but long-stable HIServices call mapping an AX window to its
    /// `CGWindowID`; the only reliable id-based match (used by most window managers).
    fn _AXUIElementGetWindow(element: &AXUIElement, out: *mut u32) -> AXError;
}

fn backend_err(message: impl Into<String>) -> PlatformError {
    PlatformError::Backend {
        backend: BACKEND,
        message: message.into(),
    }
}

fn owner_pid(id: WindowId) -> Result<i32> {
    let window = u32::try_from(id.0).map_err(|_| PlatformError::UnknownWindow(id))?;
    let list = CGWindowListCopyWindowInfo(CGWindowListOption::OptionIncludingWindow, window)
        .ok_or(PlatformError::UnknownWindow(id))?;
    // SAFETY: CFArray of CFDictionary is toll-free bridged to NSArray<NSDictionary>,
    // and `list` outlives this borrow.
    let list: &NSArray<NSDictionary<NSString, AnyObject>> =
        unsafe { &*CFRetained::as_ptr(&list).as_ptr().cast() };
    for info in list {
        let number = info
            .objectForKey(ns_string!("kCGWindowNumber"))
            .and_then(|n| n.downcast::<NSNumber>().ok());
        if number.map(|n| n.as_u32()) != Some(window) {
            continue;
        }
        let pid = info
            .objectForKey(ns_string!("kCGWindowOwnerPID"))
            .and_then(|n| n.downcast::<NSNumber>().ok())
            .ok_or_else(|| backend_err("window has no owner pid"))?;
        return Ok(pid.as_i32());
    }
    Err(PlatformError::UnknownWindow(id))
}

/// How many on-screen windows this process owns (the HUD's, in practice). Self-tests
/// use it to prove the HUD is really showing while a capture lacks it.
pub(crate) fn own_windows_on_screen() -> Result<usize> {
    let pid = i32::try_from(std::process::id()).unwrap_or(-1);
    let list = CGWindowListCopyWindowInfo(CGWindowListOption::OptionOnScreenOnly, 0)
        .ok_or_else(|| backend_err("CGWindowListCopyWindowInfo returned nothing"))?;
    // SAFETY: as in `owner_pid`.
    let list: &NSArray<NSDictionary<NSString, AnyObject>> =
        unsafe { &*CFRetained::as_ptr(&list).as_ptr().cast() };
    Ok(list
        .iter()
        .filter(|info| {
            info.objectForKey(ns_string!("kCGWindowOwnerPID"))
                .and_then(|n| n.downcast::<NSNumber>().ok())
                .is_some_and(|n| n.as_i32() == pid)
        })
        .count())
}

type WindowDict = NSDictionary<NSString, AnyObject>;

fn number(info: &WindowDict, key: &NSString) -> Option<objc2::rc::Retained<NSNumber>> {
    info.objectForKey(key)
        .and_then(|n| n.downcast::<NSNumber>().ok())
}

fn string(info: &WindowDict, key: &NSString) -> Option<String> {
    info.objectForKey(key)
        .and_then(|n| n.downcast::<NSString>().ok())
        .map(|s| s.to_string())
}

fn bounds(info: &WindowDict) -> Option<Rect> {
    let dict = info
        .objectForKey(ns_string!("kCGWindowBounds"))?
        .downcast::<NSDictionary>()
        .ok()?;
    // SAFETY: kCGWindowBounds is a CFDictionary of CFString -> CFNumber.
    let dict: &WindowDict = unsafe { &*objc2::rc::Retained::as_ptr(&dict).cast() };
    let f = |k: &NSString| number(dict, k).map(|n| n.as_f64());
    // Window bounds are small finite point values; rounding to i32/u32 is intended.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(Rect::new(
        f(ns_string!("X"))?.round() as i32,
        f(ns_string!("Y"))?.round() as i32,
        f(ns_string!("Width"))?.max(0.0).round() as u32,
        f(ns_string!("Height"))?.max(0.0).round() as u32,
    ))
}

/// The `CGWindowID` of the focused window of the frontmost app, and that app's pid.
fn focused() -> (Option<u64>, Option<i32>) {
    // SAFETY: creating the system-wide AX element is always valid.
    let system = unsafe { AXUIElement::new_system_wide() };
    let Ok(app) = copy_attribute(&system, "AXFocusedApplication") else {
        return (None, None);
    };
    let Some(app) = app.downcast_ref::<AXUIElement>() else {
        return (None, None);
    };
    let mut pid: i32 = 0;
    // SAFETY: valid element and out-pointer.
    let pid = (unsafe { app.pid(NonNull::from(&mut pid)) } == AXError::Success).then_some(pid);
    let window = copy_attribute(app, "AXFocusedWindow").ok().and_then(|w| {
        let w = w.downcast_ref::<AXUIElement>()?;
        let mut wid = 0u32;
        // SAFETY: valid element and out-pointer.
        (unsafe { _AXUIElementGetWindow(w, &raw mut wid) } == AXError::Success)
            .then_some(u64::from(wid))
    });
    (window, pid)
}

/// Normal (layer 0) on-screen windows of other processes, front to back.
pub(crate) fn windows() -> Result<Vec<WindowInfo>> {
    let own = i32::try_from(std::process::id()).unwrap_or(-1);
    let list = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        0,
    )
    .ok_or_else(|| backend_err("CGWindowListCopyWindowInfo returned nothing"))?;
    // SAFETY: as in `owner_pid`.
    let list: &NSArray<WindowDict> = unsafe { &*CFRetained::as_ptr(&list).as_ptr().cast() };
    let (ax_window, ax_pid) = focused();
    let mut out: Vec<WindowInfo> = list
        .iter()
        .filter_map(|info| {
            let layer = number(&info, ns_string!("kCGWindowLayer"))?.as_i64();
            let pid = number(&info, ns_string!("kCGWindowOwnerPID"))?.as_i32();
            if layer != 0 || pid == own {
                return None;
            }
            let bounds = bounds(&info)?;
            if bounds.width < 2 || bounds.height < 2 {
                return None;
            }
            Some(WindowInfo {
                id: WindowId(u64::from(
                    number(&info, ns_string!("kCGWindowNumber"))?.as_u32(),
                )),
                app: string(&info, ns_string!("kCGWindowOwnerName")).unwrap_or_default(),
                title: string(&info, ns_string!("kCGWindowName")).filter(|t| !t.is_empty()),
                pid,
                bounds,
                focused: false,
            })
        })
        .collect();
    // Prefer AX's exact focused window; else the frontmost window of the focused app.
    let target = ax_window
        .and_then(|id| out.iter().position(|w| w.id.0 == id))
        .or_else(|| ax_pid.and_then(|pid| out.iter().position(|w| w.pid == pid)));
    if let Some(i) = target {
        out[i].focused = true;
    }
    Ok(out)
}

fn ax_check(err: AXError, what: &str) -> Result<()> {
    if err == AXError::Success {
        Ok(())
    } else {
        Err(backend_err(format!("{what} failed: AXError {}", err.0)))
    }
}

fn copy_attribute(element: &AXUIElement, name: &str) -> Result<CFRetained<CFType>> {
    let attr = CFString::from_str(name);
    let mut out: *const CFType = std::ptr::null();
    // SAFETY: `out` is a valid out-pointer; on success it receives a +1 reference.
    let err = unsafe { element.copy_attribute_value(&attr, NonNull::from(&mut out)) };
    ax_check(err, name)?;
    let out = NonNull::new(out.cast_mut()).ok_or_else(|| backend_err(format!("{name} is null")))?;
    // SAFETY: AXUIElementCopyAttributeValue follows the Copy rule (+1 retained).
    Ok(unsafe { CFRetained::from_raw(out) })
}

fn set_true(element: &AXUIElement, name: &str) -> Result<()> {
    // SAFETY: reading an immutable CoreFoundation constant.
    let yes: &CFBoolean =
        unsafe { kCFBooleanTrue }.ok_or_else(|| backend_err("kCFBooleanTrue missing"))?;
    // SAFETY: setting a boolean attribute on a valid element.
    let err = unsafe { element.set_attribute_value(&CFString::from_str(name), yes) };
    ax_check(err, name)
}

pub fn focus(id: WindowId) -> Result<()> {
    let pid = owner_pid(id)?;
    // SAFETY: creating an AX element for a live pid is always valid.
    let app = unsafe { AXUIElement::new_application(pid) };
    // Bringing the app forward can fail for some apps (e.g. agents without a Dock
    // icon); the raise below still works, so this is best-effort.
    let _ = set_true(&app, "AXFrontmost");

    let windows = copy_attribute(&app, "AXWindows")?;
    let windows: &CFArray = windows
        .downcast_ref()
        .ok_or_else(|| backend_err("AXWindows is not an array"))?;
    for i in 0..windows.count() {
        // SAFETY: `i` is in bounds and AXWindows holds AXUIElements, borrowed from the
        // array which outlives this loop body.
        let element: &AXUIElement = unsafe { &*windows.value_at_index(i).cast::<AXUIElement>() };
        let mut wid = 0u32;
        // SAFETY: valid element and out-pointer.
        if unsafe { _AXUIElementGetWindow(element, &raw mut wid) } != AXError::Success
            || u64::from(wid) != id.0
        {
            continue;
        }
        let _ = set_true(element, "AXMain");
        // SAFETY: performing a standard action on a valid element.
        let err = unsafe { element.perform_action(&CFString::from_str("AXRaise")) };
        return ax_check(err, "AXRaise");
    }
    // The window exists (it has an owner) but AX cannot see it: minimized, on another
    // Space, or not a standard window. Report it rather than guessing another window.
    Err(PlatformError::UnknownWindow(id))
}
