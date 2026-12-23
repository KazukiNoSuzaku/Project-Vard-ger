//! The OS abstraction boundary.
//!
//! [`DesktopBackend`] bundles four capabilities that every OS port implements:
//! - [`ScreenCapturer`]: grab frames as `Arc<RgbaFrame>`.
//! - [`InputInjector`]: emit synthetic pointer/keyboard events. **Only `crates/daemon`
//!   may call this** (single-writer rule).
//! - [`PhysicalInputMonitor`]: observe real input, tagged with its [`InputOrigin`].
//! - [`HudOverlay`]: the click-through, capture-excluded overlay and confirm card.
//!
//! It also provides [`MockBackend`] for tests and, per OS, native implementations
//! reached only through [`native_capturer`] and [`system_report`], so callers never
//! touch OS APIs directly.

pub mod clock;
mod error;
pub mod mock;
mod null_hud;
pub mod report;

#[cfg(target_os = "macos")]
mod macos;

use std::sync::Arc;
use std::sync::mpsc::Receiver;

use std::time::Duration;

use vardoger_core::{
    Action, DaemonState, DisplayId, Key, Modifier, MouseButton, Point, Rect, RgbaFrame, Timestamp,
    WindowId,
};

pub use error::PlatformError;
pub use mock::MockBackend;
pub use null_hud::NullHud;
pub use report::{OsInfo, PermissionStatus, Permissions, SystemReport};

pub type Result<T, E = PlatformError> = std::result::Result<T, E>;

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

/// A connected display.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct DisplayInfo {
    pub id: DisplayId,
    pub name: String,
    /// Position and size in logical desktop coordinates.
    pub bounds: Rect,
    /// Physical pixels per logical point.
    pub scale_factor: f64,
    pub is_primary: bool,
}

impl DisplayInfo {
    /// Size of a full-resolution capture of this display, in physical pixels.
    pub fn pixel_size(&self) -> (u32, u32) {
        // Truncation is intended: scale factors are small positives and bounds are
        // display-sized, so the products fit comfortably in u32.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let scale = |v: u32| (f64::from(v) * self.scale_factor).round() as u32;
        (scale(self.bounds.width), scale(self.bounds.height))
    }
}

/// An on-screen application window (never one of vardoger's own HUD windows).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WindowInfo {
    /// Stable id, usable with [`Action::FocusWindow`].
    pub id: WindowId,
    /// Owning application's name.
    pub app: String,
    /// Window title, if the OS reveals it (macOS needs screen-recording permission).
    pub title: Option<String>,
    pub pid: i32,
    /// Position and size in logical desktop coordinates.
    pub bounds: Rect,
    /// Whether this is the focused window of the frontmost application.
    pub focused: bool,
}

pub trait ScreenCapturer: Send + Sync {
    /// Connected displays.
    ///
    /// # Errors
    /// [`PlatformError::PermissionDenied`] if screen-recording permission is missing,
    /// or a backend error.
    fn displays(&self) -> Result<Vec<DisplayInfo>>;

    /// Normal application windows on screen, front to back, excluding the HUD.
    ///
    /// # Errors
    /// A backend error.
    fn windows(&self) -> Result<Vec<WindowInfo>>;

    /// Capture one frame of `display`. The HUD must never appear in it.
    ///
    /// # Errors
    /// [`PlatformError::UnknownDisplay`], [`PlatformError::PermissionDenied`], or a
    /// backend error.
    fn capture(&self, display: DisplayId) -> Result<Arc<RgbaFrame>>;
}

// ---------------------------------------------------------------------------
// Input injection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PressState {
    Down,
    Up,
}

/// A primitive synthetic input event. The daemon decomposes each [`Action`] into these
/// so it can check for human takeover between primitives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    /// Move the pointer to a logical desktop coordinate.
    PointerMove {
        to: Point,
    },
    Button {
        button: MouseButton,
        state: PressState,
    },
    /// Scroll by wheel lines at the current pointer position.
    Scroll {
        dx: i32,
        dy: i32,
    },
    Key {
        key: Key,
        state: PressState,
    },
    /// Type text via the OS's Unicode input path (not as key presses).
    Text {
        text: String,
    },
}

pub trait InputInjector: Send + Sync {
    /// Emit one synthetic event. Implementations must track which keys and buttons
    /// they hold down so that [`Self::release_all`] can undo them.
    ///
    /// # Errors
    /// [`PlatformError::PermissionDenied`] without accessibility/input permission, or a
    /// backend error.
    fn inject(&self, event: &InputEvent) -> Result<()>;

    /// Raise and focus a window by id. Never falls back to title matching.
    ///
    /// # Errors
    /// [`PlatformError::UnknownWindow`] if the id does not name a live window.
    fn focus_window(&self, window: WindowId) -> Result<()>;

    /// Release every key and button this injector currently holds down. Called on
    /// takeover, stop, and drop. Must be idempotent and must attempt every release
    /// even if one fails.
    ///
    /// # Errors
    /// The first backend error encountered, after all releases were attempted.
    fn release_all(&self) -> Result<()>;

    /// Current pointer position in logical desktop coordinates.
    ///
    /// # Errors
    /// A backend error.
    fn pointer_position(&self) -> Result<Point>;

    /// Keys this injector is holding down, in press order.
    fn held_keys(&self) -> Vec<Key>;

    /// Modifiers the *OS* currently considers held (from any source), if the backend
    /// can tell. Used to verify that nothing is left stuck after a takeover.
    fn os_modifier_state(&self) -> Option<Vec<Modifier>>;
}

// ---------------------------------------------------------------------------
// Physical input monitoring
// ---------------------------------------------------------------------------

/// Where an observed input event came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputOrigin {
    /// Verified as coming from real hardware.
    Physical,
    /// Verified as injected by software (ours or anyone else's).
    Synthetic,
    /// The backend cannot tell. Safety logic must treat this as **not** physical for
    /// approvals, and as physical for takeover (fail safe both ways).
    Unknown,
}

/// Whether a monitor can tell physical input from synthetic input at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OriginVerification {
    Verified,
    /// E.g. Wayland without a trusted input path. Confirm gates must fail closed.
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhysicalEventKind {
    /// Pointer moved to `to`. `dx`/`dy` is the device's own relative motion, which
    /// excludes warps by injected events; the takeover deadband accumulates these.
    PointerMoved {
        to: Point,
        dx: i32,
        dy: i32,
    },
    ButtonPressed {
        button: MouseButton,
        at: Point,
    },
    ButtonReleased {
        button: MouseButton,
        at: Point,
    },
    Scrolled {
        dx: i32,
        dy: i32,
    },
    KeyPressed {
        key: Key,
    },
    KeyReleased {
        key: Key,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalEvent {
    pub at: Timestamp,
    pub origin: InputOrigin,
    pub kind: PhysicalEventKind,
}

pub trait PhysicalInputMonitor: Send + Sync {
    fn origin_verification(&self) -> OriginVerification;

    /// Subscribe to all observed input events, including synthetic ones (tagged as
    /// such). Each call returns an independent receiver.
    ///
    /// # Errors
    /// [`PlatformError::PermissionDenied`] without input-monitoring permission, or a
    /// backend error.
    fn subscribe(&self) -> Result<Receiver<PhysicalEvent>>;
}

// ---------------------------------------------------------------------------
// HUD overlay
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HudStatus {
    pub state: DaemonState,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnnotationStyle {
    /// A generic bounding box.
    Box,
    /// The element the next action will hit.
    Target,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Annotation {
    pub rect: Rect,
    pub label: Option<String>,
    pub style: AnnotationStyle,
}

/// Identifies one confirm request so a stale click cannot approve a newer action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConfirmId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmPrompt {
    pub id: ConfirmId,
    pub action: Action,
    /// Human-readable description of what will happen.
    pub summary: String,
    /// Clicks on Confirm sooner than this after the card appears are ignored, so a
    /// click already in flight when the card pops up cannot approve it. The HUD draws
    /// the button disabled until then.
    pub arm_delay: Duration,
}

/// The clickable parts of the HUD.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HudButton {
    Stop,
    Confirm,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudEventKind {
    StopClicked,
    ConfirmClicked { id: ConfirmId },
    CancelClicked { id: ConfirmId },
}

/// A click on the HUD. Carrying `origin` lets the daemon reject anything that is not a
/// verified physical click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudEvent {
    pub at: Timestamp,
    pub origin: InputOrigin,
    pub kind: HudEventKind,
}

pub trait HudOverlay: Send + Sync {
    /// Whether the overlay is currently shown and able to receive clicks.
    fn is_available(&self) -> bool;

    /// Whether the OS guarantees the overlay is excluded from screen capture.
    fn is_capture_excluded(&self) -> bool;

    /// # Errors
    /// [`PlatformError::HudUnavailable`] or a backend error.
    fn set_status(&self, status: &HudStatus) -> Result<()>;

    /// Replace all annotations. An empty slice clears them.
    ///
    /// # Errors
    /// [`PlatformError::HudUnavailable`] or a backend error.
    fn set_annotations(&self, annotations: &[Annotation]) -> Result<()>;

    /// Show the confirm card. Replaces any card already shown.
    ///
    /// # Errors
    /// [`PlatformError::HudUnavailable`] or a backend error. Callers must treat any
    /// error as a refusal of the action.
    fn show_confirm(&self, prompt: &ConfirmPrompt) -> Result<()>;

    /// Hide the confirm card if it still shows `id`.
    ///
    /// # Errors
    /// A backend error.
    fn dismiss_confirm(&self, id: ConfirmId) -> Result<()>;

    /// Where `button` currently is on screen (global logical points), if shown. Used
    /// by self-tests to aim at the HUD; the daemon never needs it.
    fn button_rect(&self, button: HudButton) -> Option<Rect>;

    /// Subscribe to HUD clicks. Each call returns an independent receiver.
    ///
    /// # Errors
    /// [`PlatformError::HudUnavailable`] or a backend error.
    fn subscribe(&self) -> Result<Receiver<HudEvent>>;
}

// ---------------------------------------------------------------------------
// Bundle
// ---------------------------------------------------------------------------

/// Everything the daemon needs from the OS. Object-safe so the backend can be chosen
/// at runtime (e.g. X11 vs Wayland).
pub trait DesktopBackend: Send + Sync {
    /// Short identifier, e.g. `"mock"`, `"macos"`, `"x11"`.
    fn name(&self) -> &'static str;
    /// Current time on this backend's clock (the mock's is scripted).
    fn now(&self) -> Timestamp;
    /// Wait for `d` on this backend's clock (the mock advances time instantly).
    fn sleep(&self, d: Duration);
    fn capturer(&self) -> &dyn ScreenCapturer;
    fn injector(&self) -> &dyn InputInjector;
    fn monitor(&self) -> &dyn PhysicalInputMonitor;
    fn hud(&self) -> &dyn HudOverlay;
}

// ---------------------------------------------------------------------------
// Native backend entry points
// ---------------------------------------------------------------------------

/// Name of the native backend compiled for this target, or `"none"`.
pub const NATIVE_BACKEND: &str = if cfg!(target_os = "macos") {
    "macos"
} else {
    "none"
};

/// The native screen capturer for this OS.
///
/// # Errors
/// [`PlatformError::Unsupported`] on targets without a native backend yet.
pub fn native_capturer() -> Result<Box<dyn ScreenCapturer>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::MacCapturer::new()))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(PlatformError::Unsupported {
            backend: NATIVE_BACKEND,
            what: "screen capture".into(),
        })
    }
}

/// The full native backend for this OS. Until the native HUD lands (Phase 3) it uses
/// [`NullHud`], so every confirm-gated action fails closed.
///
/// # Errors
/// [`PlatformError::Unsupported`] on targets without a native backend yet, or a
/// permission/backend error starting input monitoring.
pub fn native_backend() -> Result<Box<dyn DesktopBackend>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::MacBackend::new()?))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(PlatformError::Unsupported {
            backend: NATIVE_BACKEND,
            what: "desktop control".into(),
        })
    }
}

/// OS, display, and permission facts for `vardoger doctor`. Never prompts for
/// permissions and never fails: problems are reported in the result.
pub fn system_report() -> SystemReport {
    #[cfg(target_os = "macos")]
    {
        macos::system_report()
    }
    #[cfg(not(target_os = "macos"))]
    {
        SystemReport::unsupported()
    }
}

/// Run `work` on a background thread while the calling (main) thread runs the
/// platform UI loop the HUD needs, and return its result. On macOS this must be
/// called from the process's main thread; without it the HUD is unavailable and
/// every confirm gate fails closed. Elsewhere it simply runs `work`.
///
/// # Errors
/// [`PlatformError::Backend`] if called off the main thread on macOS. A panic in
/// `work` is propagated.
pub fn run_app<R: Send + 'static>(work: impl FnOnce() -> R + Send + 'static) -> Result<R> {
    #[cfg(target_os = "macos")]
    {
        macos::run_app(work)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(work())
    }
}

/// How many windows of this process are on screen right now (the HUD's). Lets a
/// self-test show the HUD is visible to the human while absent from captures.
///
/// # Errors
/// [`PlatformError::Unsupported`] where the OS offers no window list, or a backend
/// error.
pub fn own_windows_on_screen() -> Result<usize> {
    #[cfg(target_os = "macos")]
    {
        macos::own_windows_on_screen()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(PlatformError::Unsupported {
            backend: NATIVE_BACKEND,
            what: "window list".into(),
        })
    }
}

/// Simulates a hostile local process, for self-tests that prove the confirm gate
/// rejects forged input. Nothing in vardoger's normal operation calls this; the
/// daemon remains the only user of [`InputInjector`].
pub mod adversary {
    use vardoger_core::Point;

    use crate::Result;

    /// Post a left click at `at` the way another program could: untagged, through
    /// the HID system state, i.e. as close to hardware as software can get.
    ///
    /// # Errors
    /// [`crate::PlatformError::Unsupported`] off macOS, or a backend error.
    pub fn post_forged_click(at: Point) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            crate::macos::post_forged_click(at)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = at;
            Err(crate::PlatformError::Unsupported {
                backend: crate::NATIVE_BACKEND,
                what: "forged input".into(),
            })
        }
    }
}

/// Trigger the OS prompts for any missing permissions (no-op where the OS has none).
/// Grants usually take effect only after the hosting app (terminal/IDE) restarts.
pub fn request_permissions() {
    #[cfg(target_os = "macos")]
    macos::request_permissions();
}
