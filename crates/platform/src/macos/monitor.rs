//! Physical input monitoring with a listen-only `CGEventTap`.
//!
//! The tap runs on a dedicated thread with its own `CFRunLoop` and fans events out to
//! subscribers. It observes but never modifies or blocks input.
//!
//! Origin classification is deliberately biased toward `Physical`: an event counts as
//! `Synthetic` only if it carries vardoger's tag or was *not* produced by the HID
//! system state (software posts through combined-session or private states). A
//! misclassification therefore causes a spurious pause, never a missed takeover.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use objc2_core_foundation::{
    CFMachPort, CFRetained, CFRunLoop, kCFRunLoopCommonModes, kCFRunLoopDefaultMode,
};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventMask, CGEventSourceStateID, CGEventTapLocation,
    CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy, CGEventType,
};
use vardoger_core::{Key, Modifier, MouseButton, Point, Timestamp};

use super::input::VARDOGER_EVENT_TAG;
use super::{BACKEND, PERMISSION_HINT, SendBox, keycodes};
use crate::{
    InputOrigin, OriginVerification, PhysicalEvent, PhysicalEventKind, PhysicalInputMonitor,
    PlatformError, Result, clock,
};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[repr(C)]
#[derive(Default)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    safe fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
}

/// State shared with the C callback.
struct Shared {
    subscribers: Mutex<Vec<Sender<PhysicalEvent>>>,
    /// The tap itself, so the callback can re-enable it if the system disables it.
    tap: Mutex<Option<SendBox<CFRetained<CFMachPort>>>>,
    timebase: (u64, u64),
    stop: AtomicBool,
}

impl Shared {
    fn broadcast(&self, event: &PhysicalEvent) {
        lock(&self.subscribers).retain(|tx| tx.send(event.clone()).is_ok());
    }

    /// Convert a CGEvent timestamp (mach ticks) to our clock, so latency measurements
    /// include the time the event spent reaching the tap. Falls back to "now" if the
    /// value looks implausible.
    fn event_time(&self, event_ticks: u64) -> Timestamp {
        let now = clock::now();
        let (numer, denom) = self.timebase;
        let age_ticks = mach_absolute_time().saturating_sub(event_ticks);
        let age_ns = u128::from(age_ticks) * u128::from(numer) / u128::from(denom.max(1));
        let age = Duration::from_nanos(u64::try_from(age_ns).unwrap_or(u64::MAX));
        if event_ticks == 0 || age > Duration::from_secs(1) {
            return now;
        }
        Timestamp::from_micros(
            now.as_micros()
                .saturating_sub(u64::try_from(age.as_micros()).unwrap_or(0)),
        )
    }
}

fn mask(types: &[CGEventType]) -> CGEventMask {
    types.iter().fold(0, |m, t| m | (1u64 << t.0))
}

const WATCHED: &[CGEventType] = &[
    CGEventType::MouseMoved,
    CGEventType::LeftMouseDown,
    CGEventType::LeftMouseUp,
    CGEventType::RightMouseDown,
    CGEventType::RightMouseUp,
    CGEventType::OtherMouseDown,
    CGEventType::OtherMouseUp,
    CGEventType::LeftMouseDragged,
    CGEventType::RightMouseDragged,
    CGEventType::OtherMouseDragged,
    CGEventType::ScrollWheel,
    CGEventType::KeyDown,
    CGEventType::KeyUp,
    CGEventType::FlagsChanged,
];

fn modifier_flag(m: Modifier) -> CGEventFlags {
    match m {
        Modifier::Shift => CGEventFlags::MaskShift,
        Modifier::Ctrl => CGEventFlags::MaskControl,
        Modifier::Alt => CGEventFlags::MaskAlternate,
        Modifier::Meta => CGEventFlags::MaskCommand,
    }
}

fn int_field(e: &CGEvent, f: CGEventField) -> i64 {
    CGEvent::integer_value_field(Some(e), f)
}

fn clamp_i32(v: i64) -> i32 {
    i32::try_from(v).unwrap_or(if v < 0 { i32::MIN } else { i32::MAX })
}

fn keycode(e: &CGEvent) -> u16 {
    u16::try_from(int_field(e, CGEventField::KeyboardEventKeycode)).unwrap_or(u16::MAX)
}

fn origin(e: &CGEvent) -> InputOrigin {
    let tagged = int_field(e, CGEventField::EventSourceUserData) == VARDOGER_EVENT_TAG;
    let from_hid = int_field(e, CGEventField::EventSourceStateID)
        == i64::from(CGEventSourceStateID::HIDSystemState.0);
    if tagged || !from_hid {
        InputOrigin::Synthetic
    } else {
        InputOrigin::Physical
    }
}

/// Strict classification for approvals: `Physical` only if the event carries every
/// hardware marker (untagged, posted through the HID system state, and with no
/// posting process). Software can mimic the first two, but `CGEventPost` stamps the
/// caller's pid into `kCGEventSourceUnixProcessID`, which genuine hardware events
/// leave at 0. A false negative here makes a confirm gate fail closed, never open.
pub(crate) fn strict_origin(e: &CGEvent) -> InputOrigin {
    let tagged = int_field(e, CGEventField::EventSourceUserData) == VARDOGER_EVENT_TAG;
    let from_hid = int_field(e, CGEventField::EventSourceStateID)
        == i64::from(CGEventSourceStateID::HIDSystemState.0);
    let posted_by_process = int_field(e, CGEventField::EventSourceUnixProcessID) != 0;
    if tagged || !from_hid || posted_by_process {
        InputOrigin::Synthetic
    } else {
        InputOrigin::Physical
    }
}

// Screen coordinates are far inside i32 range.
#[allow(clippy::cast_possible_truncation)]
fn location(e: &CGEvent) -> Point {
    let p = CGEvent::location(Some(e));
    Point::new(p.x.round() as i32, p.y.round() as i32)
}

fn translate(ty: CGEventType, e: &CGEvent) -> Option<PhysicalEventKind> {
    let button = |b| (b, location(e));
    Some(match ty {
        CGEventType::MouseMoved
        | CGEventType::LeftMouseDragged
        | CGEventType::RightMouseDragged
        | CGEventType::OtherMouseDragged => PhysicalEventKind::PointerMoved {
            to: location(e),
            dx: clamp_i32(int_field(e, CGEventField::MouseEventDeltaX)),
            dy: clamp_i32(int_field(e, CGEventField::MouseEventDeltaY)),
        },
        CGEventType::LeftMouseDown | CGEventType::RightMouseDown | CGEventType::OtherMouseDown => {
            let (button, at) = button(mouse_button(ty));
            PhysicalEventKind::ButtonPressed { button, at }
        }
        CGEventType::LeftMouseUp | CGEventType::RightMouseUp | CGEventType::OtherMouseUp => {
            let (button, at) = button(mouse_button(ty));
            PhysicalEventKind::ButtonReleased { button, at }
        }
        CGEventType::ScrollWheel => PhysicalEventKind::Scrolled {
            dx: clamp_i32(-int_field(e, CGEventField::ScrollWheelEventDeltaAxis2)),
            dy: clamp_i32(-int_field(e, CGEventField::ScrollWheelEventDeltaAxis1)),
        },
        CGEventType::KeyDown => {
            // Auto-repeat is not a new press: holding Escape must not count as two.
            if int_field(e, CGEventField::KeyboardEventAutorepeat) != 0 {
                return None;
            }
            PhysicalEventKind::KeyPressed {
                key: keycodes::from_keycode(keycode(e)),
            }
        }
        CGEventType::KeyUp => PhysicalEventKind::KeyReleased {
            key: keycodes::from_keycode(keycode(e)),
        },
        CGEventType::FlagsChanged => {
            let code = keycode(e);
            match keycodes::modifier_for_keycode(code) {
                Some(m) => {
                    let key = Key::Modifier(m);
                    if CGEvent::flags(Some(e)).contains(modifier_flag(m)) {
                        PhysicalEventKind::KeyPressed { key }
                    } else {
                        PhysicalEventKind::KeyReleased { key }
                    }
                }
                // Caps Lock / Fn toggles: report as a press of an unmapped key.
                None => PhysicalEventKind::KeyPressed {
                    key: Key::Unmapped(code),
                },
            }
        }
        _ => return None,
    })
}

fn mouse_button(ty: CGEventType) -> MouseButton {
    match ty {
        CGEventType::RightMouseDown | CGEventType::RightMouseUp => MouseButton::Right,
        CGEventType::OtherMouseDown | CGEventType::OtherMouseUp => MouseButton::Middle,
        _ => MouseButton::Left,
    }
}

unsafe extern "C-unwind" fn tap_callback(
    _proxy: CGEventTapProxy,
    ty: CGEventType,
    event: NonNull<CGEvent>,
    user_info: *mut c_void,
) -> *mut CGEvent {
    // SAFETY: `user_info` is the `Arc<Shared>` pointer installed by `start`, kept alive
    // until after the run loop (and so this callback) has stopped.
    let shared = unsafe { &*user_info.cast::<Shared>() };
    if ty == CGEventType::TapDisabledByTimeout || ty == CGEventType::TapDisabledByUserInput {
        if let Some(tap) = lock(&shared.tap).as_ref() {
            CGEvent::tap_enable(&tap.0, true);
        }
        return event.as_ptr();
    }
    // SAFETY: CoreGraphics passes a valid event for the duration of the callback.
    let e = unsafe { event.as_ref() };
    if let Some(kind) = translate(ty, e) {
        let at = shared.event_time(CGEvent::timestamp(Some(e)));
        shared.broadcast(&PhysicalEvent {
            at,
            origin: origin(e),
            kind,
        });
    }
    // Listen-only taps must return the event unchanged.
    event.as_ptr()
}

struct Running {
    thread: JoinHandle<()>,
    run_loop: SendBox<CFRetained<CFRunLoop>>,
    shared_ptr: SendBox<*const Shared>,
}

/// `CGEventTap`-backed [`PhysicalInputMonitor`]. The tap starts on first subscribe.
pub struct MacMonitor {
    shared: Arc<Shared>,
    running: Mutex<Option<Running>>,
}

impl std::fmt::Debug for MacMonitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacMonitor")
            .field("running", &lock(&self.running).is_some())
            .finish_non_exhaustive()
    }
}

impl Default for MacMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl MacMonitor {
    pub fn new() -> Self {
        let mut tb = MachTimebaseInfo::default();
        // SAFETY: valid out-pointer.
        let ok = unsafe { mach_timebase_info(&raw mut tb) } == 0;
        let timebase = if ok && tb.denom != 0 {
            (u64::from(tb.numer), u64::from(tb.denom))
        } else {
            (1, 1)
        };
        Self {
            shared: Arc::new(Shared {
                subscribers: Mutex::new(Vec::new()),
                tap: Mutex::new(None),
                timebase,
                stop: AtomicBool::new(false),
            }),
            running: Mutex::new(None),
        }
    }

    fn ensure_started(&self) -> Result<()> {
        let mut running = lock(&self.running);
        if running.is_some() {
            return Ok(());
        }
        let shared_ptr = Arc::into_raw(Arc::clone(&self.shared));
        let user_info = SendBox(shared_ptr);
        let shared = Arc::clone(&self.shared);
        let (tx, rx) = mpsc::sync_channel::<Result<SendBox<CFRetained<CFRunLoop>>>>(1);

        let thread = std::thread::Builder::new()
            .name("vardoger-input-tap".into())
            .spawn(move || {
                let user_info = user_info;
                // SAFETY: valid callback and a user_info pointer that outlives the tap.
                let tap = unsafe {
                    CGEvent::tap_create(
                        CGEventTapLocation::HIDEventTap,
                        CGEventTapPlacement::HeadInsertEventTap,
                        CGEventTapOptions::ListenOnly,
                        mask(WATCHED),
                        Some(tap_callback),
                        user_info.0.cast_mut().cast(),
                    )
                };
                let Some(tap) = tap else {
                    let _ = tx.send(Err(PlatformError::PermissionDenied(format!(
                        "could not create an input event tap; Input Monitoring is likely not granted: {PERMISSION_HINT}"
                    ))));
                    return;
                };
                let (Some(source), Some(run_loop)) =
                    (CFMachPort::new_run_loop_source(None, Some(&tap), 0), CFRunLoop::current())
                else {
                    let _ = tx.send(Err(PlatformError::Backend { backend: BACKEND, message: "event tap run loop setup failed".into() }));
                    return;
                };
                // SAFETY: reading an immutable CoreFoundation constant.
                run_loop.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
                CGEvent::tap_enable(&tap, true);
                *lock(&shared.tap) = Some(SendBox(tap));
                let _ = tx.send(Ok(SendBox(run_loop)));
                // Run in short slices so a stop request is honored even if it arrives
                // before the loop first starts (CFRunLoopStop would then be lost).
                while !shared.stop.load(Ordering::Acquire) {
                    // SAFETY: reading an immutable CoreFoundation constant.
                    let _ = CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, 0.25, false);
                }
                // Stopped: disable and drop the tap before the shared state is freed.
                if let Some(tap) = lock(&shared.tap).take() {
                    CGEvent::tap_enable(&tap.0, false);
                }
            })
            .map_err(|e| PlatformError::Backend { backend: BACKEND, message: format!("spawning tap thread: {e}") })?;

        let started = rx.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|_| {
            Err(PlatformError::Backend {
                backend: BACKEND,
                message: "event tap did not start".into(),
            })
        });
        match started {
            Ok(run_loop) => {
                *running = Some(Running {
                    thread,
                    run_loop,
                    shared_ptr: SendBox(shared_ptr),
                });
                Ok(())
            }
            Err(e) => {
                let _ = thread.join();
                // SAFETY: the thread has exited without installing the tap, so nothing
                // else references this pointer; reclaim the Arc it was made from.
                drop(unsafe { Arc::from_raw(shared_ptr) });
                Err(e)
            }
        }
    }
}

impl PhysicalInputMonitor for MacMonitor {
    fn origin_verification(&self) -> OriginVerification {
        OriginVerification::Verified
    }

    fn subscribe(&self) -> Result<Receiver<PhysicalEvent>> {
        self.ensure_started()?;
        let (tx, rx) = mpsc::channel();
        lock(&self.shared.subscribers).push(tx);
        Ok(rx)
    }
}

impl Drop for MacMonitor {
    fn drop(&mut self) {
        if let Some(r) = lock(&self.running).take() {
            self.shared.stop.store(true, Ordering::Release);
            r.run_loop.0.stop();
            let _ = r.thread.join();
            // SAFETY: the tap thread has exited and disabled the tap, so the callback
            // can no longer run; reclaim the Arc leaked for `user_info`.
            drop(unsafe { Arc::from_raw(r.shared_ptr.0) });
        }
    }
}
