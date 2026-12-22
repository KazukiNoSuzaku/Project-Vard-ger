//! The AppKit HUD: status pill, annotations, and the local confirm card.
//!
//! Three borderless windows, all at screen-saver level, on every Space, and with
//! `NSWindowSharingNone`:
//! - a full-screen **overlay** for annotations that ignores the mouse entirely
//!   (click-through);
//! - a small **pill** showing the daemon state with a Stop button;
//! - the **confirm card** with Confirm/Cancel, shown only while a gate is open.
//!
//! The pill and card are non-activating panels, so clicking them never steals focus
//! from the app being automated. AppKit lives on the main thread: [`run_app`] runs the
//! application loop there, and every [`HudOverlay`] call from other threads updates a
//! shared model and schedules a redraw on the main queue. Without the loop the HUD
//! reports itself unavailable, and confirm gates fail closed.
//!
//! Each click is classified from the `CGEvent` behind its `NSEvent` with
//! [`super::monitor::strict_origin`]: only events with every hardware marker count as
//! physical, so a forged click on Confirm is reported as synthetic and the daemon
//! rejects it.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, MutexGuard, PoisonError};

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSBezierPath, NSColor,
    NSEvent, NSEventModifierFlags, NSEventType, NSFont, NSFontAttributeName,
    NSForegroundColorAttributeName, NSPanel, NSResponder, NSScreen, NSStringDrawing, NSView,
    NSWindow, NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask,
};
use objc2_foundation::{NSDictionary, NSObject, NSPoint, NSRect, NSSize, NSString};
use vardoger_core::{DaemonState, Rect, Timestamp};

use super::monitor::strict_origin;
use crate::{
    Annotation, AnnotationStyle, ConfirmId, ConfirmPrompt, HudButton, HudEvent, HudEventKind,
    HudOverlay, HudStatus, InputOrigin, PlatformError, Result, clock,
};

/// `kCGScreenSaverWindowLevel`: above full-screen apps and the menu bar.
const OVERLAY_LEVEL: isize = 1000;
const PANEL_LEVEL: isize = 1001;

const PILL_SIZE: (f64, f64) = (300.0, 34.0);
const PILL_TOP: f64 = 44.0;
const CARD_SIZE: (f64, f64) = (440.0, 150.0);
const CARD_TOP: f64 = 90.0;
const BUTTON_SIZE: (f64, f64) = (110.0, 32.0);
const STOP_SIZE: (f64, f64) = (60.0, 24.0);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// Shared model (any thread)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Model {
    status: Option<HudStatus>,
    annotations: Vec<Annotation>,
    confirm: Option<(ConfirmPrompt, Timestamp)>,
    /// Main display height in points, for AppKit's bottom-left coordinates.
    screen_height: f64,
    screen_width: f64,
}

static MODEL: Mutex<Model> = Mutex::new(Model {
    status: None,
    annotations: Vec::new(),
    confirm: None,
    screen_height: 0.0,
    screen_width: 0.0,
});
static SUBSCRIBERS: Mutex<Vec<Sender<HudEvent>>> = Mutex::new(Vec::new());
/// The app loop is running and the windows exist.
static LIVE: AtomicBool = AtomicBool::new(false);
/// Bumped whenever HUD windows appear, so the capturer refreshes its exclusions.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Changes whenever the HUD's windows are (re)created.
pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

pub(crate) fn is_live() -> bool {
    LIVE.load(Ordering::Acquire)
}

fn broadcast(event: HudEvent) {
    lock(&SUBSCRIBERS).retain(|tx| tx.send(event).is_ok());
}

// ---------------------------------------------------------------------------
// Layout (global CoreGraphics points: origin top-left of the main display)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Frame {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Frame {
    fn contains(self, x: f64, y: f64) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    fn ns(self) -> NSRect {
        NSRect::new(NSPoint::new(self.x, self.y), NSSize::new(self.w, self.h))
    }

    /// As an AppKit window frame (bottom-left origin).
    fn appkit(self, screen_height: f64) -> NSRect {
        NSRect::new(
            NSPoint::new(self.x, screen_height - self.y - self.h),
            NSSize::new(self.w, self.h),
        )
    }

    // Screen geometry is far inside i32/u32 range.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn rect(self) -> Rect {
        Rect::new(
            self.x.round() as i32,
            self.y.round() as i32,
            self.w.round() as u32,
            self.h.round() as u32,
        )
    }
}

fn pill_frame(m: &Model) -> Frame {
    Frame {
        x: ((m.screen_width - PILL_SIZE.0) / 2.0).round(),
        y: PILL_TOP,
        w: PILL_SIZE.0,
        h: PILL_SIZE.1,
    }
}

fn card_frame(m: &Model) -> Frame {
    Frame {
        x: ((m.screen_width - CARD_SIZE.0) / 2.0).round(),
        y: CARD_TOP,
        w: CARD_SIZE.0,
        h: CARD_SIZE.1,
    }
}

/// Button frames in their window's (flipped) view coordinates.
fn local_button(button: HudButton) -> Frame {
    match button {
        HudButton::Stop => Frame {
            x: PILL_SIZE.0 - STOP_SIZE.0 - 6.0,
            y: (PILL_SIZE.1 - STOP_SIZE.1) / 2.0,
            w: STOP_SIZE.0,
            h: STOP_SIZE.1,
        },
        HudButton::Cancel => Frame {
            x: CARD_SIZE.0 - 2.0 * BUTTON_SIZE.0 - 28.0,
            y: CARD_SIZE.1 - BUTTON_SIZE.1 - 16.0,
            w: BUTTON_SIZE.0,
            h: BUTTON_SIZE.1,
        },
        HudButton::Confirm => Frame {
            x: CARD_SIZE.0 - BUTTON_SIZE.0 - 16.0,
            y: CARD_SIZE.1 - BUTTON_SIZE.1 - 16.0,
            w: BUTTON_SIZE.0,
            h: BUTTON_SIZE.1,
        },
    }
}

fn global_button(m: &Model, button: HudButton) -> Option<Rect> {
    let window = match button {
        HudButton::Stop => {
            m.status.as_ref()?;
            pill_frame(m)
        }
        HudButton::Confirm | HudButton::Cancel => {
            m.confirm.as_ref()?;
            card_frame(m)
        }
    };
    let b = local_button(button);
    Some(
        Frame {
            x: window.x + b.x,
            y: window.y + b.y,
            ..b
        }
        .rect(),
    )
}

fn armed(m: &Model) -> bool {
    m.confirm
        .as_ref()
        .is_some_and(|(p, shown)| clock::now().saturating_since(*shown) >= p.arm_delay)
}

// ---------------------------------------------------------------------------
// The view (main thread)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewKind {
    Overlay,
    Pill,
    Card,
}

struct ViewIvars {
    kind: ViewKind,
    /// The button under the last mouse-down, and that event's origin.
    pressed: Cell<Option<(HudButton, InputOrigin)>>,
}

define_class!(
    // SAFETY: NSView may be subclassed; we override only drawing and mouse methods,
    // with their documented signatures, and never call them off the main thread.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "VardogerHudView"]
    #[ivars = ViewIvars]
    struct HudView;

    impl HudView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let m = lock(&MODEL);
            match self.ivars().kind {
                ViewKind::Overlay => draw_overlay(&m),
                ViewKind::Pill => draw_pill(&m, self.pressed_button()),
                ViewKind::Card => draw_card(&m, self.pressed_button()),
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let hit = self.hit(event);
            self.ivars()
                .pressed
                .set(hit.map(|b| (b, event_origin(event))));
            self.setNeedsDisplay(true);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            let pressed = self.ivars().pressed.take();
            self.setNeedsDisplay(true);
            let Some((button, down_origin)) = pressed else {
                return;
            };
            if self.hit(event) != Some(button) {
                return; // dragged off the button: no click
            }
            // Physical only if both halves of the click were.
            let origin = match (down_origin, event_origin(event)) {
                (InputOrigin::Physical, InputOrigin::Physical) => InputOrigin::Physical,
                (InputOrigin::Synthetic, _) | (_, InputOrigin::Synthetic) => InputOrigin::Synthetic,
                _ => InputOrigin::Unknown,
            };
            let kind = {
                let m = lock(&MODEL);
                let id = m.confirm.as_ref().map(|(p, _)| p.id);
                match (button, id) {
                    (HudButton::Stop, _) => Some(HudEventKind::StopClicked),
                    (HudButton::Confirm, Some(id)) => Some(HudEventKind::ConfirmClicked { id }),
                    (HudButton::Cancel, Some(id)) => Some(HudEventKind::CancelClicked { id }),
                    _ => None,
                }
            };
            if let Some(kind) = kind {
                broadcast(HudEvent {
                    at: clock::now(),
                    origin,
                    kind,
                });
            }
        }
    }
);

impl HudView {
    fn new(mtm: MainThreadMarker, kind: ViewKind, frame: NSRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ViewIvars {
            kind,
            pressed: Cell::new(None),
        });
        // SAFETY: `initWithFrame:` is NSView's designated initializer.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn pressed_button(&self) -> Option<HudButton> {
        self.ivars().pressed.get().map(|(b, _)| b)
    }

    fn hit(&self, event: &NSEvent) -> Option<HudButton> {
        let p = self.convertPoint_fromView(event.locationInWindow(), None);
        let candidates: &[HudButton] = match self.ivars().kind {
            ViewKind::Overlay => &[],
            ViewKind::Pill => &[HudButton::Stop],
            ViewKind::Card => &[HudButton::Confirm, HudButton::Cancel],
        };
        let m = lock(&MODEL);
        candidates.iter().copied().find(|&b| {
            local_button(b).contains(p.x, p.y)
                && match b {
                    HudButton::Stop => m.status.is_some(),
                    HudButton::Confirm => armed(&m),
                    HudButton::Cancel => m.confirm.is_some(),
                }
        })
    }
}

fn event_origin(event: &NSEvent) -> InputOrigin {
    event
        .CGEvent()
        .map_or(InputOrigin::Unknown, |e| strict_origin(&e))
}

// ---------------------------------------------------------------------------
// Drawing (main thread, inside drawRect:)
// ---------------------------------------------------------------------------

fn rgba(r: f64, g: f64, b: f64, a: f64) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, a)
}

fn text(s: &str, at: NSPoint, size: f64, bold: bool, color: &NSColor) {
    let font = if bold {
        NSFont::boldSystemFontOfSize(size)
    } else {
        NSFont::systemFontOfSize(size)
    };
    let font: &AnyObject = &font;
    let color: &AnyObject = color;
    // SAFETY: the attribute keys are AppKit constants; values have the documented types.
    let keys = unsafe { [NSFontAttributeName, NSForegroundColorAttributeName] };
    let attrs = NSDictionary::from_slices(&keys, &[font, color]);
    // SAFETY: drawing an NSString with a valid attribute dictionary inside drawRect:.
    unsafe { NSString::from_str(s).drawAtPoint_withAttributes(at, Some(&attrs)) };
}

fn rounded(f: Frame, radius: f64) -> Retained<NSBezierPath> {
    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(f.ns(), radius, radius)
}

fn button(f: Frame, label: &str, fill: &NSColor, enabled: bool, pressed: bool) {
    let alpha = if enabled { 1.0 } else { 0.35 };
    fill.colorWithAlphaComponent(if pressed { alpha * 0.7 } else { alpha })
        .setFill();
    rounded(f, 6.0).fill();
    let size = 13.0;
    // Roughly centred; exact metrics are not worth a layout pass here.
    #[allow(clippy::cast_precision_loss)]
    let approx_width = label.chars().count() as f64 * size * 0.55;
    text(
        label,
        NSPoint::new(
            f.x + (f.w - approx_width) / 2.0,
            f.y + (f.h - size) / 2.0 - 2.0,
        ),
        size,
        true,
        &rgba(1.0, 1.0, 1.0, alpha),
    );
}

fn draw_overlay(m: &Model) {
    for a in &m.annotations {
        let f = Frame {
            x: f64::from(a.rect.origin.x),
            y: f64::from(a.rect.origin.y),
            w: f64::from(a.rect.width),
            h: f64::from(a.rect.height),
        };
        let color = match a.style {
            AnnotationStyle::Box => rgba(0.2, 0.6, 1.0, 0.95),
            AnnotationStyle::Target => rgba(1.0, 0.25, 0.6, 0.95),
        };
        color.setStroke();
        let path = rounded(f, 4.0);
        path.setLineWidth(if a.style == AnnotationStyle::Target {
            3.0
        } else {
            2.0
        });
        path.stroke();
        if let Some(label) = &a.label {
            let tag = Frame {
                x: f.x,
                y: (f.y - 20.0).max(0.0),
                #[allow(clippy::cast_precision_loss)]
                w: label.chars().count() as f64 * 7.0 + 12.0,
                h: 18.0,
            };
            color.setFill();
            rounded(tag, 4.0).fill();
            text(
                label,
                NSPoint::new(tag.x + 6.0, tag.y + 2.0),
                11.0,
                true,
                &rgba(1.0, 1.0, 1.0, 1.0),
            );
        }
    }
}

fn state_style(state: DaemonState) -> (&'static str, Retained<NSColor>) {
    match state {
        DaemonState::Idle => ("Idle", rgba(0.55, 0.55, 0.6, 1.0)),
        DaemonState::Running => ("Running", rgba(0.2, 0.75, 0.35, 1.0)),
        DaemonState::PausedByHuman => ("Paused: you took over", rgba(0.95, 0.65, 0.1, 1.0)),
        DaemonState::AwaitingConfirm => ("Waiting for you", rgba(0.3, 0.55, 1.0, 1.0)),
        DaemonState::Stopped => ("Stopped", rgba(0.9, 0.25, 0.25, 1.0)),
    }
}

fn draw_pill(m: &Model, pressed: Option<HudButton>) {
    let Some(status) = &m.status else { return };
    let bg = Frame {
        x: 0.0,
        y: 0.0,
        w: PILL_SIZE.0,
        h: PILL_SIZE.1,
    };
    rgba(0.08, 0.08, 0.1, 0.88).setFill();
    rounded(bg, PILL_SIZE.1 / 2.0).fill();
    let (label, color) = state_style(status.state);
    color.setFill();
    NSBezierPath::bezierPathWithOvalInRect(
        Frame {
            x: 14.0,
            y: PILL_SIZE.1 / 2.0 - 5.0,
            w: 10.0,
            h: 10.0,
        }
        .ns(),
    )
    .fill();
    let line = status.message.as_deref().map_or_else(
        || format!("vardoger · {label}"),
        |msg| format!("{label} · {msg}"),
    );
    text(
        &line,
        NSPoint::new(32.0, PILL_SIZE.1 / 2.0 - 8.0),
        12.5,
        false,
        &rgba(1.0, 1.0, 1.0, 0.95),
    );
    button(
        local_button(HudButton::Stop),
        "Stop",
        &rgba(0.85, 0.2, 0.2, 1.0),
        true,
        pressed == Some(HudButton::Stop),
    );
}

fn draw_card(m: &Model, pressed: Option<HudButton>) {
    let Some((prompt, _)) = &m.confirm else {
        return;
    };
    let bg = Frame {
        x: 0.0,
        y: 0.0,
        w: CARD_SIZE.0,
        h: CARD_SIZE.1,
    };
    rgba(0.1, 0.1, 0.13, 0.96).setFill();
    rounded(bg, 12.0).fill();
    rgba(0.3, 0.55, 1.0, 1.0).setStroke();
    let border = rounded(bg, 12.0);
    border.setLineWidth(2.0);
    border.stroke();
    text(
        "vardoger wants to:",
        NSPoint::new(18.0, 16.0),
        12.0,
        false,
        &rgba(1.0, 1.0, 1.0, 0.7),
    );
    let summary: String = prompt.summary.chars().take(60).collect();
    text(
        &summary,
        NSPoint::new(18.0, 38.0),
        16.0,
        true,
        &rgba(1.0, 1.0, 1.0, 1.0),
    );
    text(
        "Only a real click here approves it.",
        NSPoint::new(18.0, 66.0),
        11.0,
        false,
        &rgba(1.0, 1.0, 1.0, 0.55),
    );
    button(
        local_button(HudButton::Cancel),
        "Cancel",
        &rgba(0.35, 0.35, 0.4, 1.0),
        true,
        pressed == Some(HudButton::Cancel),
    );
    button(
        local_button(HudButton::Confirm),
        "Confirm",
        &rgba(0.2, 0.5, 1.0, 1.0),
        armed(m),
        pressed == Some(HudButton::Confirm),
    );
}

// ---------------------------------------------------------------------------
// Windows (main thread)
// ---------------------------------------------------------------------------

struct Ui {
    overlay: Retained<NSWindow>,
    pill: Retained<NSPanel>,
    card: Retained<NSPanel>,
    overlay_view: Retained<HudView>,
    pill_view: Retained<HudView>,
    card_view: Retained<HudView>,
    /// The card currently shown and when it was armed, to re-arm on a new id.
    shown_card: Cell<Option<ConfirmId>>,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn configure(window: &NSWindow, level: isize) {
    window.setOpaque(false);
    window.setBackgroundColor(Some(&NSColor::clearColor()));
    window.setHasShadow(false);
    window.setLevel(level);
    window.setSharingType(NSWindowSharingType::None);
    window.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    window.setHidesOnDeactivate(false);
    // SAFETY: we own these windows through `Retained` and never `close` them while
    // other references exist; disabling release-on-close avoids a double release.
    unsafe { window.setReleasedWhenClosed(false) };
}

fn panel(mtm: MainThreadMarker, frame: NSRect, view: &HudView) -> Retained<NSPanel> {
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        frame,
        NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    configure(&panel, PANEL_LEVEL);
    panel.setFloatingPanel(true);
    panel.setBecomesKeyOnlyIfNeeded(true);
    panel.setContentView(Some(view));
    panel
}

/// Create the HUD windows. Main thread only.
fn install(mtm: MainThreadMarker) -> Result<()> {
    let screen = NSScreen::mainScreen(mtm).ok_or_else(|| PlatformError::Backend {
        backend: super::BACKEND,
        message: "no main screen for the HUD".into(),
    })?;
    let sf = screen.frame();
    let full = NSRect::new(NSPoint::new(0.0, 0.0), sf.size);
    {
        let mut m = lock(&MODEL);
        m.screen_width = sf.size.width;
        m.screen_height = sf.size.height;
    }
    let (pill_f, card_f, h) = {
        let m = lock(&MODEL);
        (pill_frame(&m), card_frame(&m), m.screen_height)
    };

    let overlay_view = HudView::new(mtm, ViewKind::Overlay, full);
    // SAFETY: designated initializer with valid arguments.
    let overlay = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            sf,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    configure(&overlay, OVERLAY_LEVEL);
    overlay.setIgnoresMouseEvents(true);
    overlay.setContentView(Some(&overlay_view));

    let pill_view = HudView::new(mtm, ViewKind::Pill, local(pill_f));
    let pill = panel(mtm, pill_f.appkit(h), &pill_view);
    let card_view = HudView::new(mtm, ViewKind::Card, local(card_f));
    let card = panel(mtm, card_f.appkit(h), &card_view);

    overlay.orderFrontRegardless();
    UI.with_borrow_mut(|ui| {
        *ui = Some(Ui {
            overlay,
            pill,
            card,
            overlay_view,
            pill_view,
            card_view,
            shown_card: Cell::new(None),
        });
    });
    refresh_now();
    LIVE.store(true, Ordering::Release);
    GENERATION.fetch_add(1, Ordering::AcqRel);
    Ok(())
}

fn local(f: Frame) -> NSRect {
    NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(f.w, f.h))
}

fn uninstall() {
    LIVE.store(false, Ordering::Release);
    UI.with_borrow_mut(|ui| {
        if let Some(ui) = ui.take() {
            ui.card.orderOut(None);
            ui.pill.orderOut(None);
            ui.overlay.orderOut(None);
        }
    });
}

/// Bring the windows in line with the model. Main thread only.
fn refresh_now() {
    UI.with_borrow(|ui| {
        let Some(ui) = ui else { return };
        let (has_status, card) = {
            let m = lock(&MODEL);
            (m.status.is_some(), m.confirm.as_ref().map(|(p, _)| p.id))
        };
        if has_status {
            ui.pill.orderFrontRegardless();
        } else {
            ui.pill.orderOut(None);
        }
        if card.is_some() {
            if ui.shown_card.get() != card {
                ui.card_view.ivars().pressed.set(None);
            }
            ui.card.orderFrontRegardless();
        } else {
            ui.card.orderOut(None);
        }
        ui.shown_card.set(card);
        ui.overlay_view.setNeedsDisplay(true);
        ui.pill_view.setNeedsDisplay(true);
        ui.card_view.setNeedsDisplay(true);
    });
}

fn schedule_refresh() {
    DispatchQueue::main().exec_async(refresh_now);
}

/// Redraw the card once its arm delay has passed, so Confirm visibly enables.
fn schedule_arm_redraw(delay: std::time::Duration) {
    // A little slack so the redraw lands after the deadline, not just before it.
    let delay = delay + std::time::Duration::from_millis(20);
    if let Ok(when) = dispatch2::DispatchTime::try_from(delay) {
        let _ = DispatchQueue::main().after(when, refresh_now);
    }
}

// ---------------------------------------------------------------------------
// Application loop
// ---------------------------------------------------------------------------

/// Stops the app loop when dropped, so a panicking worker cannot hang the process.
struct StopOnDrop;

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        DispatchQueue::main().exec_async(|| {
            // SAFETY: this block runs on the main queue, i.e. the main thread.
            let mtm = unsafe { MainThreadMarker::new_unchecked() };
            let app = NSApplication::sharedApplication(mtm);
            app.stop(None);
            // `stop:` takes effect after the next event; post one so `run` returns now.
            if let Some(event) = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
                NSEventType::ApplicationDefined,
                NSPoint::new(0.0, 0.0),
                NSEventModifierFlags::empty(),
                0.0,
                0,
                None,
                0,
                0,
                0,
            ) {
                app.postEvent_atStart(&event, true);
            }
        });
    }
}

pub(crate) fn run_app<R: Send + 'static>(work: impl FnOnce() -> R + Send + 'static) -> Result<R> {
    let mtm = MainThreadMarker::new().ok_or_else(|| PlatformError::Backend {
        backend: super::BACKEND,
        message: "run_app must be called on the main thread".into(),
    })?;
    let app = NSApplication::sharedApplication(mtm);
    // An accessory app: no Dock icon, no menu bar, never activates on its own.
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();
    install(mtm)?;

    let (tx, rx) = mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("vardoger-main-work".into())
        .spawn(move || {
            let _stop = StopOnDrop;
            let _ = tx.send(work());
        })
        .map_err(|e| PlatformError::Backend {
            backend: super::BACKEND,
            message: format!("could not start worker thread: {e}"),
        })?;
    app.run();
    uninstall();
    if let Err(panic) = worker.join() {
        std::panic::resume_unwind(panic);
    }
    rx.recv().map_err(|_| PlatformError::Backend {
        backend: super::BACKEND,
        message: "worker exited without a result".into(),
    })
}

// ---------------------------------------------------------------------------
// HudOverlay
// ---------------------------------------------------------------------------

/// Handle to the process-wide HUD. Cheap; all instances share one set of windows.
#[derive(Debug, Default)]
pub struct MacHud;

fn ready() -> Result<()> {
    if is_live() {
        Ok(())
    } else {
        Err(PlatformError::HudUnavailable)
    }
}

impl HudOverlay for MacHud {
    fn is_available(&self) -> bool {
        is_live()
    }

    fn is_capture_excluded(&self) -> bool {
        // Every HUD window is `NSWindowSharingNone`, and vardoger's own capturer
        // excludes this application's windows from its content filter.
        is_live()
    }

    fn set_status(&self, status: &HudStatus) -> Result<()> {
        ready()?;
        lock(&MODEL).status = Some(status.clone());
        schedule_refresh();
        Ok(())
    }

    fn set_annotations(&self, annotations: &[Annotation]) -> Result<()> {
        ready()?;
        lock(&MODEL).annotations = annotations.to_vec();
        schedule_refresh();
        Ok(())
    }

    fn show_confirm(&self, prompt: &ConfirmPrompt) -> Result<()> {
        ready()?;
        lock(&MODEL).confirm = Some((prompt.clone(), clock::now()));
        schedule_refresh();
        schedule_arm_redraw(prompt.arm_delay);
        Ok(())
    }

    fn dismiss_confirm(&self, id: ConfirmId) -> Result<()> {
        ready()?;
        let mut m = lock(&MODEL);
        if m.confirm.as_ref().is_some_and(|(p, _)| p.id == id) {
            m.confirm = None;
        }
        drop(m);
        schedule_refresh();
        Ok(())
    }

    fn button_rect(&self, button: HudButton) -> Option<Rect> {
        if !is_live() {
            return None;
        }
        global_button(&lock(&MODEL), button)
    }

    fn subscribe(&self) -> Result<Receiver<HudEvent>> {
        // Subscribing works before the loop starts, so a daemon built early still
        // hears clicks once the HUD comes up.
        let (tx, rx) = mpsc::channel();
        lock(&SUBSCRIBERS).push(tx);
        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buttons_sit_inside_their_windows() {
        let m = Model {
            screen_width: 1470.0,
            screen_height: 956.0,
            ..Model::default()
        };
        let pill = pill_frame(&m);
        let card = card_frame(&m);
        let stop = local_button(HudButton::Stop);
        assert!(stop.x >= 0.0 && stop.x + stop.w <= pill.w && stop.y + stop.h <= pill.h);
        for b in [HudButton::Confirm, HudButton::Cancel] {
            let f = local_button(b);
            assert!(f.x >= 0.0 && f.x + f.w <= card.w && f.y + f.h <= card.h);
        }
        let (c, x) = (
            local_button(HudButton::Cancel),
            local_button(HudButton::Confirm),
        );
        assert!(c.x + c.w < x.x, "cancel and confirm do not overlap");
    }

    #[test]
    fn appkit_frames_flip_the_y_axis() {
        let f = Frame {
            x: 10.0,
            y: 20.0,
            w: 100.0,
            h: 30.0,
        };
        let r = f.appkit(900.0);
        assert!((r.origin.y - 850.0).abs() < f64::EPSILON);
    }
}
