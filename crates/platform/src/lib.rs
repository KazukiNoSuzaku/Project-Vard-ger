//! The OS abstraction boundary.
//!
//! [`DesktopBackend`] bundles four capabilities that every OS port implements:
//! - [`ScreenCapturer`]: grab frames as `Arc<RgbaFrame>`.
//! - [`InputInjector`]: emit synthetic pointer/keyboard events. **Only `crates/daemon`
//!   may call this** (single-writer rule).
//! - [`PhysicalInputMonitor`]: observe real input, tagged with its [`InputOrigin`].
//! - [`HudOverlay`]: the click-through, capture-excluded overlay and confirm card.
//!
//! This crate contains only the contracts and [`MockBackend`]. OS backends are added
//! behind Cargo features in later phases.

mod error;
pub mod mock;

use std::sync::Arc;
use std::sync::mpsc::Receiver;

use vardoger_core::{
    Action, DaemonState, DisplayId, Key, MouseButton, Point, Rect, RgbaFrame, Timestamp, WindowId,
};

pub use error::PlatformError;
pub use mock::MockBackend;

pub type Result<T, E = PlatformError> = std::result::Result<T, E>;

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

/// A connected display.
#[derive(Debug, Clone, PartialEq)]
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

pub trait ScreenCapturer: Send + Sync {
    /// Connected displays.
    ///
    /// # Errors
    /// [`PlatformError::PermissionDenied`] if screen-recording permission is missing,
    /// or a backend error.
    fn displays(&self) -> Result<Vec<DisplayInfo>>;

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
    PointerMoved { to: Point },
    ButtonPressed { button: MouseButton, at: Point },
    ButtonReleased { button: MouseButton, at: Point },
    Scrolled { dx: i32, dy: i32 },
    KeyPressed { key: Key },
    KeyReleased { key: Key },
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
    fn capturer(&self) -> &dyn ScreenCapturer;
    fn injector(&self) -> &dyn InputInjector;
    fn monitor(&self) -> &dyn PhysicalInputMonitor;
    fn hud(&self) -> &dyn HudOverlay;
}
