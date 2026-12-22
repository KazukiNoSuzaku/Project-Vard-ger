//! Synthetic input via CoreGraphics events.
//!
//! Every event comes from a *private* `CGEventSource` and carries
//! [`VARDOGER_EVENT_TAG`] in `kCGEventSourceUserData`, so our own event tap can
//! recognize and ignore it. Coordinates are global display points, the same space as
//! `vardoger_core::Point`, so no DPI scaling is needed on macOS.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use objc2_core_foundation::{CFRetained, CGPoint};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
    CGEventType, CGMouseButton, CGScrollEventUnit,
};
use vardoger_core::{Key, Modifier, MouseButton, Point, WindowId};

use super::{BACKEND, PERMISSION_HINT, SendBox, keycodes, permissions, window};
use crate::report::PermissionStatus;
use crate::{InputEvent, InputInjector, PlatformError, PressState, Result};

/// Marks events posted by vardoger ("VARDOG" in ASCII).
pub const VARDOGER_EVENT_TAG: i64 = 0x5641_5244_4F47;

/// Max UTF-16 units per Unicode keyboard event (larger strings get truncated by apps).
const TEXT_CHUNK_UTF16: usize = 20;
/// Clicks closer together than this (in time and space) count as multi-clicks.
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);
const MULTI_CLICK_RADIUS: u32 = 4;

fn backend_err(message: impl Into<String>) -> PlatformError {
    PlatformError::Backend {
        backend: BACKEND,
        message: message.into(),
    }
}

fn modifier_mask(m: Modifier) -> CGEventFlags {
    match m {
        Modifier::Shift => CGEventFlags::MaskShift,
        Modifier::Ctrl => CGEventFlags::MaskControl,
        Modifier::Alt => CGEventFlags::MaskAlternate,
        Modifier::Meta => CGEventFlags::MaskCommand,
    }
}

fn cg_point(p: Point) -> CGPoint {
    CGPoint {
        x: f64::from(p.x),
        y: f64::from(p.y),
    }
}

// Screen coordinates are far inside i32 range.
#[allow(clippy::cast_possible_truncation)]
fn from_cg_point(p: CGPoint) -> Point {
    Point::new(p.x.round() as i32, p.y.round() as i32)
}

#[derive(Debug, Default)]
struct State {
    held_keys: Vec<Key>,
    held_buttons: Vec<MouseButton>,
    /// Last button press, for multi-click counting: (button, where, when, count).
    last_down: Option<(MouseButton, Point, Instant, i64)>,
    /// Click count of the button currently held, reused for its release event.
    current_click_count: i64,
}

impl State {
    fn flags(&self) -> CGEventFlags {
        self.held_keys
            .iter()
            .fold(CGEventFlags::empty(), |acc, k| match k {
                Key::Modifier(m) => acc | modifier_mask(*m),
                _ => acc,
            })
    }
}

pub struct MacInjector {
    source: SendBox<CFRetained<CGEventSource>>,
    state: Mutex<State>,
}

impl std::fmt::Debug for MacInjector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacInjector")
            .field("state", &*self.lock())
            .finish_non_exhaustive()
    }
}

impl MacInjector {
    /// # Errors
    /// A backend error if the event source cannot be created.
    pub fn new() -> Result<Self> {
        let source = CGEventSource::new(CGEventSourceStateID::Private)
            .ok_or_else(|| backend_err("could not create a private CGEventSource"))?;
        CGEventSource::set_user_data(Some(&source), VARDOGER_EVENT_TAG);
        Ok(Self {
            source: SendBox(source),
            state: Mutex::new(State::default()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn require_accessibility() -> Result<()> {
        // Without Accessibility, CGEventPost silently drops events; fail loudly instead.
        if permissions::accessibility() == PermissionStatus::Granted {
            Ok(())
        } else {
            Err(PlatformError::PermissionDenied(format!(
                "Accessibility is not granted: {PERMISSION_HINT}"
            )))
        }
    }

    fn post(event: Option<CFRetained<CGEvent>>, flags: CGEventFlags) -> Result<()> {
        let event = event.ok_or_else(|| backend_err("CGEvent creation failed"))?;
        let e = Some(&*event);
        CGEvent::set_integer_value_field(e, CGEventField::EventSourceUserData, VARDOGER_EVENT_TAG);
        CGEvent::set_flags(e, flags);
        CGEvent::post(CGEventTapLocation::HIDEventTap, e);
        Ok(())
    }

    fn mouse_types(button: MouseButton) -> (CGMouseButton, CGEventType, CGEventType, CGEventType) {
        match button {
            MouseButton::Left => (
                CGMouseButton::Left,
                CGEventType::LeftMouseDown,
                CGEventType::LeftMouseUp,
                CGEventType::LeftMouseDragged,
            ),
            MouseButton::Right => (
                CGMouseButton::Right,
                CGEventType::RightMouseDown,
                CGEventType::RightMouseUp,
                CGEventType::RightMouseDragged,
            ),
            MouseButton::Middle => (
                CGMouseButton::Center,
                CGEventType::OtherMouseDown,
                CGEventType::OtherMouseUp,
                CGEventType::OtherMouseDragged,
            ),
        }
    }

    fn move_pointer(&self, s: &State, to: Point) -> Result<()> {
        // While a button is held, macOS expects "dragged" events, not plain moves.
        let (button, ty) = match s.held_buttons.first() {
            Some(&b) => {
                let (cg, _, _, drag) = Self::mouse_types(b);
                (cg, drag)
            }
            None => (CGMouseButton::Left, CGEventType::MouseMoved),
        };
        Self::post(
            CGEvent::new_mouse_event(Some(&self.source.0), ty, cg_point(to), button),
            s.flags(),
        )
    }

    fn button(&self, s: &mut State, button: MouseButton, state: PressState) -> Result<()> {
        let at = self.pointer_position()?;
        let (cg, down, up, _) = Self::mouse_types(button);
        let ty = match state {
            PressState::Down => {
                let now = Instant::now();
                let count = match s.last_down {
                    Some((prev_button, prev_at, prev_time, prev_count))
                        if prev_button == button
                            && now.duration_since(prev_time) <= MULTI_CLICK_INTERVAL
                            && prev_at.chebyshev_distance(at) <= MULTI_CLICK_RADIUS =>
                    {
                        prev_count + 1
                    }
                    _ => 1,
                };
                s.last_down = Some((button, at, now, count));
                s.current_click_count = count;
                down
            }
            PressState::Up => up,
        };
        let event = CGEvent::new_mouse_event(Some(&self.source.0), ty, cg_point(at), cg);
        if let Some(e) = event.as_deref() {
            CGEvent::set_integer_value_field(
                Some(e),
                CGEventField::MouseEventClickState,
                s.current_click_count.max(1),
            );
        }
        Self::post(event, s.flags())?;
        match state {
            PressState::Down => {
                if !s.held_buttons.contains(&button) {
                    s.held_buttons.push(button);
                }
            }
            PressState::Up => s.held_buttons.retain(|b| *b != button),
        }
        Ok(())
    }

    fn key(&self, s: &mut State, key: Key, state: PressState) -> Result<()> {
        let (code, needs_shift) =
            keycodes::to_keycode(key).ok_or_else(|| PlatformError::Unsupported {
                backend: BACKEND,
                what: format!("key {key}"),
            })?;
        let down = state == PressState::Down;
        // Update held state first so a modifier's own event carries its flag on press
        // and drops it on release, matching what hardware produces.
        match state {
            PressState::Down => {
                if !s.held_keys.contains(&key) {
                    s.held_keys.push(key);
                }
            }
            PressState::Up => s.held_keys.retain(|k| *k != key),
        }
        let mut flags = s.flags();
        if needs_shift {
            flags |= CGEventFlags::MaskShift;
        }
        Self::post(
            CGEvent::new_keyboard_event(Some(&self.source.0), code, down),
            flags,
        )
    }

    fn tap_key(&self, s: &mut State, key: Key) -> Result<()> {
        self.key(s, key, PressState::Down)?;
        self.key(s, key, PressState::Up)
    }

    fn text(&self, s: &mut State, text: &str) -> Result<()> {
        let mut run = String::new();
        for c in text.chars() {
            match c {
                '\n' | '\t' => {
                    self.unicode(&run)?;
                    run.clear();
                    let named = if c == '\n' {
                        vardoger_core::NamedKey::Enter
                    } else {
                        vardoger_core::NamedKey::Tab
                    };
                    self.tap_key(s, Key::Named(named))?;
                }
                _ => run.push(c),
            }
        }
        self.unicode(&run)
    }

    fn unicode(&self, text: &str) -> Result<()> {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        for chunk in utf16.chunks(TEXT_CHUNK_UTF16) {
            for down in [true, false] {
                let event = CGEvent::new_keyboard_event(Some(&self.source.0), 0, down);
                if let Some(e) = event.as_deref() {
                    // SAFETY: `chunk` is a valid UTF-16 buffer of `chunk.len()` units that
                    // outlives the call; CoreGraphics copies it.
                    unsafe {
                        CGEvent::keyboard_set_unicode_string(
                            Some(e),
                            chunk.len() as _,
                            chunk.as_ptr(),
                        );
                    }
                }
                // Typed text ignores any held modifiers: it must arrive verbatim.
                Self::post(event, CGEventFlags::empty())?;
            }
        }
        Ok(())
    }

    fn scroll(s: &State, source: &CGEventSource, dx: i32, dy: i32) -> Result<()> {
        // CoreGraphics: positive wheel1 scrolls up, positive wheel2 scrolls left.
        let event = CGEvent::new_scroll_wheel_event2(
            Some(source),
            CGScrollEventUnit::Line,
            2,
            dy.saturating_neg(),
            dx.saturating_neg(),
            0,
        );
        Self::post(event, s.flags())
    }
}

impl InputInjector for MacInjector {
    fn inject(&self, event: &InputEvent) -> Result<()> {
        Self::require_accessibility()?;
        let mut s = self.lock();
        match event {
            InputEvent::PointerMove { to } => self.move_pointer(&s, *to),
            InputEvent::Button { button, state } => self.button(&mut s, *button, *state),
            InputEvent::Scroll { dx, dy } => Self::scroll(&s, &self.source.0, *dx, *dy),
            InputEvent::Key { key, state } => self.key(&mut s, *key, *state),
            InputEvent::Text { text } => self.text(&mut s, text),
        }
    }

    fn focus_window(&self, id: WindowId) -> Result<()> {
        Self::require_accessibility()?;
        window::focus(id)
    }

    fn release_all(&self) -> Result<()> {
        let mut s = self.lock();
        let mut first_err = None;
        for key in s.held_keys.clone().into_iter().rev() {
            if let Err(e) = self.key(&mut s, key, PressState::Up) {
                first_err.get_or_insert(e);
            }
        }
        for button in s.held_buttons.clone() {
            if let Err(e) = self.button(&mut s, button, PressState::Up) {
                first_err.get_or_insert(e);
            }
        }
        // Even if posting failed, forget the state: retrying a dead release forever
        // helps nobody, and `os_modifier_state` reports what the OS still thinks.
        s.held_keys.clear();
        s.held_buttons.clear();
        first_err.map_or(Ok(()), Err)
    }

    fn pointer_position(&self) -> Result<Point> {
        let event = CGEvent::new(None).ok_or_else(|| backend_err("CGEventCreate failed"))?;
        Ok(from_cg_point(CGEvent::location(Some(&event))))
    }

    fn held_keys(&self) -> Vec<Key> {
        self.lock().held_keys.clone()
    }

    fn os_modifier_state(&self) -> Option<Vec<Modifier>> {
        let flags = CGEventSource::flags_state(CGEventSourceStateID::CombinedSessionState);
        Some(
            Modifier::ALL
                .into_iter()
                .filter(|m| flags.contains(modifier_mask(*m)))
                .collect(),
        )
    }
}

impl Drop for MacInjector {
    fn drop(&mut self) {
        // Never leave keys down when the injector goes away (including on panic unwind).
        let _ = self.release_all();
    }
}

/// Post an untagged left click at `at` through a HID-system-state source: the most
/// hardware-like input another process could forge. Only for adversarial self-tests;
/// see [`crate::adversary`].
pub(crate) fn post_forged_click(at: Point) -> Result<()> {
    MacInjector::require_accessibility()?;
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .ok_or_else(|| backend_err("could not create a HID event source"))?;
    let p = cg_point(at);
    for ty in [
        CGEventType::MouseMoved,
        CGEventType::LeftMouseDown,
        CGEventType::LeftMouseUp,
    ] {
        let e = CGEvent::new_mouse_event(Some(&source), ty, p, CGMouseButton::Left)
            .ok_or_else(|| backend_err("could not create a mouse event"))?;
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&e));
        std::thread::sleep(Duration::from_millis(30));
    }
    Ok(())
}
