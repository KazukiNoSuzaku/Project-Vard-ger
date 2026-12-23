//! A deterministic, in-memory [`DesktopBackend`] for tests.
//!
//! Behaviour that mirrors real backends:
//! - Every injected event is echoed to monitor subscribers tagged
//!   [`InputOrigin::Synthetic`] (or `Unknown` when origin verification is unavailable),
//!   just as OS input hooks observe injected events.
//! - Held keys and buttons are tracked, and [`InputInjector::release_all`] releases
//!   them in reverse press order.
//! - When the HUD is unavailable, every HUD call fails with
//!   [`PlatformError::HudUnavailable`].
//!
//! Time never advances on its own: tests set it with [`MockBackend::set_time`] or
//! [`MockBackend::advance`], and [`DesktopBackend::sleep`] advances it instantly. All
//! channels are synchronous, so events are visible to `try_recv` as soon as the
//! emitting call returns.
//!
//! To simulate a human acting *during* an automated action, schedule input with
//! [`MockBackend::schedule_input`]: it fires after N injected events or once the
//! clock reaches a time.

use std::collections::{BTreeSet, VecDeque};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use vardoger_core::{
    DisplayId, FrameSpec, Key, Modifier, MouseButton, Point, Rect, RgbaFrame, Timestamp, WindowId,
};

use crate::{
    Annotation, ConfirmId, ConfirmPrompt, DesktopBackend, DisplayInfo, HudButton, HudEvent,
    HudEventKind, HudOverlay, HudStatus, InputEvent, InputInjector, InputOrigin,
    OriginVerification, PhysicalEvent, PhysicalEventKind, PhysicalInputMonitor, PlatformError,
    PressState, Result, ScreenCapturer, WindowInfo,
};

const BACKEND: &str = "mock";

/// One recorded call to the mock's [`InputInjector`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InjectorCall {
    Inject(InputEvent),
    Focus(WindowId),
    /// Marks a `release_all` call; the individual releases follow as `Inject` entries.
    ReleaseAll,
}

/// When a [scheduled input](MockBackend::schedule_input) fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// Right after the Nth successful `inject` call from now (1 = the next one).
    AfterInjects(u64),
    /// As soon as the mock clock reaches this time.
    AtTime(Timestamp),
}

#[derive(Debug, Clone)]
enum ScheduledWhat {
    Input(PhysicalEventKind),
    /// A click on whichever HUD button of that kind is showing when it fires.
    HudClick(HudButton),
    /// An arbitrary HUD event, delivered without checks.
    HudEvent(HudEvent),
}

#[derive(Debug, Clone)]
struct Scheduled {
    trigger: Trigger,
    origin: InputOrigin,
    what: ScheduledWhat,
}

/// Operations that can be made to fail with [`MockBackend::fail_next`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MockOp {
    Displays,
    Windows,
    Capture,
    Inject,
    Focus,
    ReleaseAll,
    MonitorSubscribe,
    HudSubscribe,
    /// Any HUD drawing call: `set_status`, `set_annotations`, `show_confirm`, `dismiss_confirm`.
    HudDraw,
}

#[derive(Debug)]
struct State {
    now: Timestamp,
    displays: Vec<DisplayInfo>,
    scripted_frames: VecDeque<Arc<RgbaFrame>>,
    capture_count: u64,

    calls: Vec<InjectorCall>,
    pointer: Point,
    /// Held keys in press order.
    held_keys: Vec<Key>,
    held_buttons: BTreeSet<MouseButton>,
    windows: BTreeSet<WindowId>,
    focused: Option<WindowId>,

    origin_verification: OriginVerification,
    input_subscribers: Vec<Sender<PhysicalEvent>>,

    hud_available: bool,
    hud_capture_excluded: bool,
    hud_status: Option<HudStatus>,
    hud_annotations: Vec<Annotation>,
    hud_confirm: Option<ConfirmPrompt>,
    hud_subscribers: Vec<Sender<HudEvent>>,

    failures: Vec<(MockOp, PlatformError)>,
    inject_count: u64,
    scheduled: Vec<Scheduled>,
}

impl State {
    fn take_failure(&mut self, op: MockOp) -> Result<()> {
        match self.failures.iter().position(|(o, _)| *o == op) {
            Some(i) => Err(self.failures.remove(i).1),
            None => Ok(()),
        }
    }

    fn observed_origin(&self, claimed: InputOrigin) -> InputOrigin {
        match self.origin_verification {
            OriginVerification::Verified => claimed,
            OriginVerification::Unavailable => InputOrigin::Unknown,
        }
    }

    fn broadcast_input(&mut self, origin: InputOrigin, kind: PhysicalEventKind) {
        let event = PhysicalEvent {
            at: self.now,
            origin: self.observed_origin(origin),
            kind,
        };
        self.input_subscribers
            .retain(|tx| tx.send(event.clone()).is_ok());
    }

    fn observe(&mut self, origin: InputOrigin, kind: PhysicalEventKind) {
        if let PhysicalEventKind::PointerMoved { to, .. } = kind {
            self.pointer = to;
        }
        self.broadcast_input(origin, kind);
    }

    /// Fire every scheduled input whose trigger has been reached.
    fn fire_due(&mut self) {
        let (now, injects) = (self.now, self.inject_count);
        let (due, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.scheduled)
            .into_iter()
            .partition(|s| match s.trigger {
                Trigger::AfterInjects(n) => injects >= n,
                Trigger::AtTime(t) => now >= t,
            });
        self.scheduled = rest;
        for s in due {
            match s.what {
                ScheduledWhat::Input(kind) => self.observe(s.origin, kind),
                ScheduledWhat::HudClick(button) => {
                    let id = self.hud_confirm.as_ref().map(|c| c.id);
                    let kind = match (button, id) {
                        (HudButton::Stop, _) => Some(HudEventKind::StopClicked),
                        (HudButton::Confirm, Some(id)) => Some(HudEventKind::ConfirmClicked { id }),
                        (HudButton::Cancel, Some(id)) => Some(HudEventKind::CancelClicked { id }),
                        _ => None,
                    };
                    if let Some(kind) = kind {
                        self.click_hud(s.origin, kind);
                    }
                }
                ScheduledWhat::HudEvent(event) => self.broadcast_hud(event),
            }
        }
    }

    fn click_hud(&mut self, origin: InputOrigin, kind: HudEventKind) -> bool {
        let s = self;
        if !s.hud_available {
            return false;
        }
        let card_matches = |id: ConfirmId| s.hud_confirm.as_ref().is_some_and(|c| c.id == id);
        let deliverable = match kind {
            HudEventKind::StopClicked => true,
            HudEventKind::ConfirmClicked { id } | HudEventKind::CancelClicked { id } => {
                card_matches(id)
            }
        };
        if deliverable {
            // A real click on the HUD also passes through the input monitor, with the
            // same origin, just before the HUD reports it.
            let button = match kind {
                HudEventKind::StopClicked => HudButton::Stop,
                HudEventKind::ConfirmClicked { .. } => HudButton::Confirm,
                HudEventKind::CancelClicked { .. } => HudButton::Cancel,
            };
            let at = mock_button_rect(button).center();
            s.pointer = at;
            for kind in [
                PhysicalEventKind::ButtonPressed {
                    button: MouseButton::Left,
                    at,
                },
                PhysicalEventKind::ButtonReleased {
                    button: MouseButton::Left,
                    at,
                },
            ] {
                s.broadcast_input(origin, kind);
            }
            let event = HudEvent {
                at: s.now,
                origin: s.observed_origin(origin),
                kind,
            };
            s.broadcast_hud(event);
        }
        deliverable
    }

    fn broadcast_hud(&mut self, event: HudEvent) {
        self.hud_subscribers.retain(|tx| tx.send(event).is_ok());
    }

    fn hud_ready(&mut self, op: MockOp) -> Result<()> {
        if !self.hud_available {
            return Err(PlatformError::HudUnavailable);
        }
        self.take_failure(op)
    }

    /// Apply an injected event to the simulated desktop and echo it to the monitor.
    fn apply(&mut self, event: &InputEvent) {
        self.calls.push(InjectorCall::Inject(event.clone()));
        let echo: Vec<PhysicalEventKind> = match event {
            InputEvent::PointerMove { to } => {
                let (dx, dy) = (to.x - self.pointer.x, to.y - self.pointer.y);
                self.pointer = *to;
                vec![PhysicalEventKind::PointerMoved { to: *to, dx, dy }]
            }
            InputEvent::Button { button, state } => {
                let at = self.pointer;
                match state {
                    PressState::Down => {
                        self.held_buttons.insert(*button);
                        vec![PhysicalEventKind::ButtonPressed {
                            button: *button,
                            at,
                        }]
                    }
                    PressState::Up => {
                        self.held_buttons.remove(button);
                        vec![PhysicalEventKind::ButtonReleased {
                            button: *button,
                            at,
                        }]
                    }
                }
            }
            InputEvent::Scroll { dx, dy } => vec![PhysicalEventKind::Scrolled { dx: *dx, dy: *dy }],
            InputEvent::Key { key, state } => match state {
                PressState::Down => {
                    if !self.held_keys.contains(key) {
                        self.held_keys.push(*key);
                    }
                    vec![PhysicalEventKind::KeyPressed { key: *key }]
                }
                PressState::Up => {
                    self.held_keys.retain(|k| k != key);
                    vec![PhysicalEventKind::KeyReleased { key: *key }]
                }
            },
            InputEvent::Text { text } => text
                .chars()
                .flat_map(|c| {
                    let key = Key::Char(c);
                    [
                        PhysicalEventKind::KeyPressed { key },
                        PhysicalEventKind::KeyReleased { key },
                    ]
                })
                .collect(),
        };
        for kind in echo {
            self.broadcast_input(InputOrigin::Synthetic, kind);
        }
    }
}

/// See the [module docs](self). Cloning yields another handle to the same simulated
/// desktop, so a test can keep one handle while the code under test owns another.
#[derive(Debug, Clone)]
pub struct MockBackend {
    state: Arc<Mutex<State>>,
}

impl Default for MockBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MockBackend {
    /// One primary 640x400-point display at 2x scale (1280x800 pixels), HUD available
    /// and capture-excluded, origin verification available, windows 1..=3 open.
    pub fn new() -> Self {
        Self::with_displays(vec![DisplayInfo {
            id: DisplayId(1),
            name: "Mock Display".into(),
            bounds: Rect::new(0, 0, 640, 400),
            scale_factor: 2.0,
            is_primary: true,
        }])
    }

    pub fn with_displays(displays: Vec<DisplayInfo>) -> Self {
        let state = State {
            now: Timestamp::ZERO,
            displays,
            scripted_frames: VecDeque::new(),
            capture_count: 0,
            calls: Vec::new(),
            pointer: Point::default(),
            held_keys: Vec::new(),
            held_buttons: BTreeSet::new(),
            windows: (1..=3).map(WindowId).collect(),
            focused: None,
            origin_verification: OriginVerification::Verified,
            input_subscribers: Vec::new(),
            hud_available: true,
            hud_capture_excluded: true,
            hud_status: None,
            hud_annotations: Vec::new(),
            hud_confirm: None,
            hud_subscribers: Vec::new(),
            failures: Vec::new(),
            inject_count: 0,
            scheduled: Vec::new(),
        };
        Self {
            state: Arc::new(Mutex::new(state)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panicking test thread must not cascade into unrelated assertions.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // ---- clock ----

    pub fn now(&self) -> Timestamp {
        self.lock().now
    }

    /// Set the clock (firing any scheduled input that becomes due).
    pub fn set_time(&self, t: Timestamp) {
        let mut s = self.lock();
        s.now = t;
        s.fire_due();
    }

    /// Advance the clock (firing any scheduled input that becomes due).
    pub fn advance(&self, d: Duration) {
        let mut s = self.lock();
        s.now = s.now.saturating_add(d);
        s.fire_due();
    }

    // ---- scheduled input ----

    /// Deliver an observed input event later. `AfterInjects(n)` counts from now.
    pub fn schedule_input(&self, trigger: Trigger, origin: InputOrigin, kind: PhysicalEventKind) {
        let mut s = self.lock();
        let trigger = match trigger {
            Trigger::AfterInjects(n) => Trigger::AfterInjects(s.inject_count + n),
            t @ Trigger::AtTime(_) => t,
        };
        s.scheduled.push(Scheduled {
            trigger,
            origin,
            what: ScheduledWhat::Input(kind),
        });
        s.fire_due();
    }

    /// Click a HUD button later, as [`MockBackend::click_hud`] would: Confirm/Cancel
    /// target whichever card is showing when the trigger fires (no-op if none).
    pub fn schedule_hud_click(&self, trigger: Trigger, origin: InputOrigin, button: HudButton) {
        let mut s = self.lock();
        let trigger = match trigger {
            Trigger::AfterInjects(n) => Trigger::AfterInjects(s.inject_count + n),
            t @ Trigger::AtTime(_) => t,
        };
        s.scheduled.push(Scheduled {
            trigger,
            origin,
            what: ScheduledWhat::HudClick(button),
        });
        s.fire_due();
    }

    /// Deliver an arbitrary HUD event later, with no checks (forged origins, stale
    /// ids, impossible timestamps).
    pub fn schedule_hud_event_unchecked(&self, trigger: Trigger, event: HudEvent) {
        let mut s = self.lock();
        let trigger = match trigger {
            Trigger::AfterInjects(n) => Trigger::AfterInjects(s.inject_count + n),
            t @ Trigger::AtTime(_) => t,
        };
        s.scheduled.push(Scheduled {
            trigger,
            origin: event.origin,
            what: ScheduledWhat::HudEvent(event),
        });
        s.fire_due();
    }

    /// Successful `inject` calls so far.
    pub fn inject_count(&self) -> u64 {
        self.lock().inject_count
    }

    // ---- failure injection ----

    /// Make the next call of `op` fail with `error`. Queued failures for the same op
    /// are consumed in order.
    pub fn fail_next(&self, op: MockOp, error: PlatformError) {
        self.lock().failures.push((op, error));
    }

    // ---- capture ----

    /// Queue a frame to be returned (shared, not copied) by the next `capture` call,
    /// regardless of which display is requested.
    pub fn push_frame(&self, frame: Arc<RgbaFrame>) {
        self.lock().scripted_frames.push_back(frame);
    }

    pub fn capture_count(&self) -> u64 {
        self.lock().capture_count
    }

    // ---- injector observation ----

    /// Every injector call so far, in order.
    pub fn calls(&self) -> Vec<InjectorCall> {
        self.lock().calls.clone()
    }

    pub fn clear_calls(&self) {
        self.lock().calls.clear();
    }

    pub fn pointer(&self) -> Point {
        self.lock().pointer
    }

    /// Keys currently held down by the injector, in press order.
    pub fn held_keys(&self) -> Vec<Key> {
        self.lock().held_keys.clone()
    }

    pub fn held_buttons(&self) -> Vec<MouseButton> {
        self.lock().held_buttons.iter().copied().collect()
    }

    pub fn add_window(&self, window: WindowId) {
        self.lock().windows.insert(window);
    }

    pub fn close_window(&self, window: WindowId) {
        let mut s = self.lock();
        s.windows.remove(&window);
        if s.focused == Some(window) {
            s.focused = None;
        }
    }

    pub fn focused_window(&self) -> Option<WindowId> {
        self.lock().focused
    }

    // ---- physical input simulation ----

    pub fn set_origin_verification(&self, v: OriginVerification) {
        self.lock().origin_verification = v;
    }

    /// Simulate a human using real hardware. Observed as `Physical`, or `Unknown` when
    /// origin verification is unavailable.
    pub fn emit_physical(&self, kind: PhysicalEventKind) {
        self.emit_input(InputOrigin::Physical, kind);
    }

    /// Simulate an observed input event with a chosen origin (e.g. another program
    /// injecting input). The origin is still downgraded to `Unknown` when verification
    /// is unavailable.
    pub fn emit_input(&self, origin: InputOrigin, kind: PhysicalEventKind) {
        let mut s = self.lock();
        if let PhysicalEventKind::PointerMoved { to, .. } = kind {
            s.pointer = to;
        }
        s.broadcast_input(origin, kind);
    }

    // ---- HUD simulation ----

    pub fn set_hud_available(&self, available: bool) {
        let mut s = self.lock();
        s.hud_available = available;
        if !available {
            s.hud_confirm = None;
        }
    }

    pub fn set_hud_capture_excluded(&self, excluded: bool) {
        self.lock().hud_capture_excluded = excluded;
    }

    pub fn hud_status(&self) -> Option<HudStatus> {
        self.lock().hud_status.clone()
    }

    pub fn hud_annotations(&self) -> Vec<Annotation> {
        self.lock().hud_annotations.clone()
    }

    /// The confirm card currently shown, if any.
    pub fn hud_confirm(&self) -> Option<ConfirmPrompt> {
        self.lock().hud_confirm.clone()
    }

    /// Simulate a click on a HUD control, as a real HUD would report it: only if the
    /// HUD is available and, for confirm/cancel, only while that card is shown.
    /// Returns whether an event was emitted.
    pub fn click_hud(&self, origin: InputOrigin, kind: HudEventKind) -> bool {
        self.lock().click_hud(origin, kind)
    }

    /// Deliver an arbitrary HUD event with no checks, for adversarial tests (stale ids,
    /// forged origins).
    pub fn emit_hud_event_unchecked(&self, event: HudEvent) {
        self.lock().broadcast_hud(event);
    }
}

/// Fixed on-screen positions of the mock HUD's buttons.
fn mock_button_rect(button: HudButton) -> Rect {
    match button {
        HudButton::Stop => Rect::new(10, 10, 60, 20),
        HudButton::Confirm => Rect::new(100, 100, 80, 30),
        HudButton::Cancel => Rect::new(200, 100, 80, 30),
    }
}

/// Deterministic test pattern: R = x, G = y, B = capture sequence number, A = 255.
fn pattern_frame(display: &DisplayInfo, seq: u64, now: Timestamp) -> Result<Arc<RgbaFrame>> {
    let (w, h) = display.pixel_size();
    let mut buf = Vec::with_capacity(w as usize * h as usize * 4);
    #[allow(clippy::cast_possible_truncation)] // wrapping to u8 is the pattern
    let b = seq as u8;
    for y in 0..h {
        for x in 0..w {
            #[allow(clippy::cast_possible_truncation)]
            buf.extend_from_slice(&[x as u8, y as u8, b, 255]);
        }
    }
    let spec = FrameSpec::packed(w, h, display.scale_factor, display.id, now);
    Ok(Arc::new(RgbaFrame::new(spec, buf.into())?))
}

impl ScreenCapturer for MockBackend {
    fn displays(&self) -> Result<Vec<DisplayInfo>> {
        let mut s = self.lock();
        s.take_failure(MockOp::Displays)?;
        Ok(s.displays.clone())
    }

    /// Open windows as `Mock Window N` of `MockApp`, each 200x100 points at
    /// (40·N, 30·N); the focused one (if any) first.
    fn windows(&self) -> Result<Vec<WindowInfo>> {
        let mut s = self.lock();
        s.take_failure(MockOp::Windows)?;
        let info = |id: WindowId, focused: bool| {
            let n = i32::try_from(id.0).unwrap_or(0);
            WindowInfo {
                id,
                app: "MockApp".into(),
                title: Some(format!("Mock Window {}", id.0)),
                pid: 1000,
                bounds: Rect::new(40 * n, 30 * n, 200, 100),
                focused,
            }
        };
        let focused = s.focused;
        let mut out: Vec<WindowInfo> = focused.into_iter().map(|id| info(id, true)).collect();
        out.extend(
            s.windows
                .iter()
                .filter(|id| Some(**id) != focused)
                .map(|id| info(*id, false)),
        );
        Ok(out)
    }

    fn capture(&self, display: DisplayId) -> Result<Arc<RgbaFrame>> {
        let mut s = self.lock();
        s.take_failure(MockOp::Capture)?;
        let info = s
            .displays
            .iter()
            .find(|d| d.id == display)
            .cloned()
            .ok_or(PlatformError::UnknownDisplay(display))?;
        s.capture_count += 1;
        if let Some(frame) = s.scripted_frames.pop_front() {
            return Ok(frame);
        }
        pattern_frame(&info, s.capture_count, s.now)
    }
}

impl InputInjector for MockBackend {
    fn inject(&self, event: &InputEvent) -> Result<()> {
        let mut s = self.lock();
        s.take_failure(MockOp::Inject)?;
        s.apply(event);
        s.inject_count += 1;
        s.fire_due();
        Ok(())
    }

    fn focus_window(&self, window: WindowId) -> Result<()> {
        let mut s = self.lock();
        s.take_failure(MockOp::Focus)?;
        if !s.windows.contains(&window) {
            return Err(PlatformError::UnknownWindow(window));
        }
        s.calls.push(InjectorCall::Focus(window));
        s.focused = Some(window);
        Ok(())
    }

    fn release_all(&self) -> Result<()> {
        let mut s = self.lock();
        s.calls.push(InjectorCall::ReleaseAll);
        // A simulated failure leaves everything held, so tests can exercise the
        // daemon's handling of a release that did not happen.
        s.take_failure(MockOp::ReleaseAll)?;
        let keys: Vec<Key> = s.held_keys.iter().rev().copied().collect();
        for key in keys {
            s.apply(&InputEvent::Key {
                key,
                state: PressState::Up,
            });
        }
        let buttons: Vec<MouseButton> = s.held_buttons.iter().copied().collect();
        for button in buttons {
            s.apply(&InputEvent::Button {
                button,
                state: PressState::Up,
            });
        }
        Ok(())
    }

    fn pointer_position(&self) -> Result<Point> {
        Ok(self.lock().pointer)
    }

    fn held_keys(&self) -> Vec<Key> {
        self.lock().held_keys.clone()
    }

    fn os_modifier_state(&self) -> Option<Vec<Modifier>> {
        let s = self.lock();
        Some(
            s.held_keys
                .iter()
                .filter_map(|k| match k {
                    Key::Modifier(m) => Some(*m),
                    _ => None,
                })
                .collect(),
        )
    }
}

impl PhysicalInputMonitor for MockBackend {
    fn origin_verification(&self) -> OriginVerification {
        self.lock().origin_verification
    }

    fn subscribe(&self) -> Result<Receiver<PhysicalEvent>> {
        let mut s = self.lock();
        s.take_failure(MockOp::MonitorSubscribe)?;
        let (tx, rx) = mpsc::channel();
        s.input_subscribers.push(tx);
        Ok(rx)
    }
}

impl HudOverlay for MockBackend {
    fn is_available(&self) -> bool {
        self.lock().hud_available
    }

    fn is_capture_excluded(&self) -> bool {
        self.lock().hud_capture_excluded
    }

    fn set_status(&self, status: &HudStatus) -> Result<()> {
        let mut s = self.lock();
        s.hud_ready(MockOp::HudDraw)?;
        s.hud_status = Some(status.clone());
        Ok(())
    }

    fn set_annotations(&self, annotations: &[Annotation]) -> Result<()> {
        let mut s = self.lock();
        s.hud_ready(MockOp::HudDraw)?;
        s.hud_annotations = annotations.to_vec();
        Ok(())
    }

    fn show_confirm(&self, prompt: &ConfirmPrompt) -> Result<()> {
        let mut s = self.lock();
        s.hud_ready(MockOp::HudDraw)?;
        s.hud_confirm = Some(prompt.clone());
        Ok(())
    }

    fn dismiss_confirm(&self, id: ConfirmId) -> Result<()> {
        let mut s = self.lock();
        s.hud_ready(MockOp::HudDraw)?;
        if s.hud_confirm.as_ref().is_some_and(|c| c.id == id) {
            s.hud_confirm = None;
        }
        Ok(())
    }

    fn button_rect(&self, button: HudButton) -> Option<Rect> {
        let s = self.lock();
        let shown = s.hud_available && (button == HudButton::Stop || s.hud_confirm.is_some());
        shown.then(|| mock_button_rect(button))
    }

    fn subscribe(&self) -> Result<Receiver<HudEvent>> {
        let mut s = self.lock();
        s.hud_ready(MockOp::HudSubscribe)?;
        let (tx, rx) = mpsc::channel();
        s.hud_subscribers.push(tx);
        Ok(rx)
    }
}

impl DesktopBackend for MockBackend {
    fn name(&self) -> &'static str {
        BACKEND
    }

    fn now(&self) -> Timestamp {
        self.lock().now
    }

    fn sleep(&self, d: Duration) {
        self.advance(d);
    }

    fn capturer(&self) -> &dyn ScreenCapturer {
        self
    }

    fn injector(&self) -> &dyn InputInjector {
        self
    }

    fn monitor(&self) -> &dyn PhysicalInputMonitor {
        self
    }

    fn hud(&self) -> &dyn HudOverlay {
        self
    }
}
