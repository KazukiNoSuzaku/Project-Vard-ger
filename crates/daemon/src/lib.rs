//! The single-writer safety daemon.
//!
//! [`Daemon`] owns the [`DesktopBackend`] and is the **only** code that calls its
//! `InputInjector`. Every action is broken into primitive steps; before each step the
//! daemon drains physical-input events and re-checks its state, so a human can take
//! over between any two primitives.
//!
//! ```text
//!            start                 physical input               resume
//!   Idle ───────────▶ Running ─────────────────────▶ PausedByHuman ──▶ Running
//!     ▲                  │  ╲                                  │
//!     │ start            │   ╲ ConfirmRequired                 │
//!     │                  │    ▶ AwaitingConfirm ──▶ Running    │
//!     │                  │      (physical click on Confirm;    │
//!     │                  │       Cancel/Escape/timeout return  │
//!     │                  │       to Running without acting)    │
//!     │                  ▼                                     ▼
//!     └──────────── Stopped ◀── double-Escape / Stop / stop() ─┘
//! ```
//!
//! Safety rules enforced here:
//! - **Takeover:** physical pointer motion beyond the deadband (accumulated from the
//!   device's own deltas, so the daemon's warps never count), or any physical key,
//!   click, or scroll, moves `Running` to `PausedByHuman`.
//! - **Release before pause:** every held key and button is released *before* the
//!   state changes, so a human never inherits a stuck modifier.
//! - **Instant stop:** two physical Escape presses within the window stop the session
//!   from any active state.
//! - **Fail-closed confirm gate:** `ConfirmRequired` actions (declared by the caller or
//!   flagged by [`vardoger_core::destructive_reason`]) run only after a verified
//!   physical click on the HUD; see [`confirm`]. With no HUD, or no way to verify
//!   input origin, they are refused. Nothing in the public API can approve.
//! - **No daemon without takeover detection:** construction fails without input
//!   monitoring.

pub mod confirm;
mod plan;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use thiserror::Error;
use vardoger_core::{
    Action, ActionError, DaemonState, DisplayId, Key, MouseButton, NamedKey, RgbaFrame, RiskLevel,
    SafetyConfig, Timestamp, classify_risk, destructive_reason,
};
use vardoger_platform::{
    Annotation, ConfirmId, ConfirmPrompt, DesktopBackend, DisplayInfo, HudEvent, HudEventKind,
    HudStatus, InputOrigin, OriginVerification, PhysicalEvent, PhysicalEventKind, PlatformError,
    WindowInfo,
};

use confirm::Pending;
pub use confirm::{PhysicalApproval, Rejection};

use plan::Step;

/// How many transitions [`Daemon::transitions`] keeps.
const HISTORY_LIMIT: usize = 256;

/// Tunables for the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonConfig {
    /// Accumulated physical pointer motion (logical px, max-axis) that triggers takeover.
    pub takeover_deadband_px: u32,
    /// Two physical Escape presses within this window stop the session.
    pub double_escape_window: Duration,
    /// The motion accumulator resets after this long without physical motion, so
    /// sensor jitter over minutes never adds up to a takeover.
    pub motion_decay: Duration,
    /// Pause between primitives of one action (lets apps register hover before a click).
    pub step_delay: Duration,
    /// Interval between intermediate points of a smooth move.
    pub move_step_interval: Duration,
    /// An open confirm card is cancelled (never approved) after this long.
    pub confirm_timeout: Duration,
    /// Confirm clicks sooner than this after the card appears are rejected.
    pub confirm_arm_delay: Duration,
    /// The monitor's physical press must precede the HUD click by at most this much.
    pub confirm_press_window: Duration,
    /// After an approval, physical pointer motion is ignored this long, so moving the
    /// hand off the Confirm button does not immediately pause the approved action.
    /// Keys, clicks, and scrolls still take over at once.
    pub post_confirm_motion_grace: Duration,
    /// How often a waiting confirm gate re-checks for clicks and state changes.
    pub confirm_poll: Duration,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self::from(&SafetyConfig::default())
    }
}

impl From<&SafetyConfig> for DaemonConfig {
    fn from(c: &SafetyConfig) -> Self {
        Self {
            takeover_deadband_px: c.takeover_deadband_px,
            double_escape_window: Duration::from_millis(c.double_escape_window_ms),
            motion_decay: Duration::from_millis(500),
            step_delay: Duration::from_millis(8),
            move_step_interval: Duration::from_millis(8),
            confirm_timeout: Duration::from_secs(c.confirm_timeout_secs),
            confirm_arm_delay: Duration::from_millis(600),
            confirm_press_window: Duration::from_secs(5),
            post_confirm_motion_grace: Duration::from_millis(400),
            confirm_poll: Duration::from_millis(5),
        }
    }
}

/// Why a transition happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    SessionStarted,
    /// Physical pointer motion exceeded the deadband.
    PhysicalPointer {
        distance: u32,
    },
    PhysicalKey {
        key: Key,
    },
    PhysicalButton {
        button: MouseButton,
    },
    PhysicalScroll,
    DoubleEscape,
    Resumed,
    StopRequested,
    /// The HUD's Stop button.
    StopClicked,
    /// A `ConfirmRequired` action opened a confirm card.
    ConfirmRequested {
        id: ConfirmId,
    },
    /// A verified physical click on Confirm.
    ConfirmApproved {
        id: ConfirmId,
    },
    /// Cancel was clicked or Escape pressed.
    ConfirmCancelled {
        id: ConfirmId,
    },
    ConfirmTimedOut {
        id: ConfirmId,
    },
    /// The HUD failed or disappeared while the card was open.
    ConfirmUnavailable {
        id: ConfirmId,
    },
}

impl Reason {
    /// Whether a human caused this transition (physical input or a HUD click), as
    /// opposed to the caller or a timeout.
    pub const fn is_human(&self) -> bool {
        matches!(
            self,
            Self::PhysicalPointer { .. }
                | Self::PhysicalKey { .. }
                | Self::PhysicalButton { .. }
                | Self::PhysicalScroll
                | Self::DoubleEscape
                | Self::StopClicked
                | Self::ConfirmApproved { .. }
                | Self::ConfirmCancelled { .. }
        )
    }
}

/// One state change, as recorded in [`Daemon::transitions`].
#[derive(Debug, Clone, PartialEq)]
pub struct Transition {
    /// Monotonic sequence number (never reused, survives history truncation).
    pub seq: u64,
    pub from: DaemonState,
    pub to: DaemonState,
    pub reason: Reason,
    /// When the input that caused it happened (for physical triggers).
    pub trigger_at: Option<Timestamp>,
    /// When the transition completed (after keys were released).
    pub at: Timestamp,
    /// Keys the injector still reported held after the release, i.e. just before the
    /// state changed. Empty unless releasing failed.
    pub held_after_release: Vec<Key>,
    /// Error from releasing held input, if it failed.
    pub release_error: Option<PlatformError>,
}

impl Transition {
    /// Time from the triggering input to the completed transition.
    pub fn latency(&self) -> Option<Duration> {
        self.trigger_at.map(|t| self.at.saturating_since(t))
    }
}

#[derive(Debug, Clone, PartialEq, Error)]
pub enum DaemonError {
    #[error("cannot {op} while {state}")]
    InvalidState {
        op: &'static str,
        state: DaemonState,
    },
    /// The session left `Running` (takeover or stop) before the action finished.
    /// Everything the action held down has been released.
    #[error("interrupted: session is now {state}")]
    Interrupted { state: DaemonState },
    #[error("invalid action: {0}")]
    Invalid(#[from] ActionError),
    /// Confirm-gated actions fail closed: without a HUD that can show the card, or
    /// without verifiable input origin, nobody could approve them.
    #[error(
        "confirmation unavailable: this action needs a physical click on the HUD, which is not available, so it is refused"
    )]
    ConfirmUnavailable,
    /// The human cancelled the confirm card. Nothing was injected.
    #[error("the user declined the action (confirm {})", id.0)]
    ConfirmDenied { id: ConfirmId },
    /// Nobody confirmed in time. Nothing was injected.
    #[error("the confirm card timed out (confirm {})", id.0)]
    ConfirmTimedOut { id: ConfirmId },
    #[error(transparent)]
    Platform(#[from] PlatformError),
}

/// What happened to one click on (or decision about) a confirm card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmOutcome {
    Approved,
    Rejected(Rejection),
    Cancelled,
    TimedOut,
    /// The card went away because the session stopped or the HUD failed.
    Abandoned,
}

/// One entry of [`Daemon::confirm_log`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmRecord {
    /// The card involved, if any card was open.
    pub id: Option<ConfirmId>,
    pub at: Timestamp,
    /// Origin of the click, for click outcomes.
    pub origin: Option<InputOrigin>,
    pub outcome: ConfirmOutcome,
}

/// How an open card was resolved, handed from the event handler to the waiting action.
#[derive(Debug)]
enum Decision {
    Approved(PhysicalApproval),
    Cancelled,
}

#[derive(Debug, Default)]
struct Motion {
    dx: i64,
    dy: i64,
    last_at: Option<Timestamp>,
}

impl Motion {
    fn distance(&self) -> u32 {
        u32::try_from(self.dx.unsigned_abs().max(self.dy.unsigned_abs())).unwrap_or(u32::MAX)
    }
}

#[derive(Debug)]
struct Inner {
    state: DaemonState,
    motion: Motion,
    last_escape: Option<Timestamp>,
    history: Vec<Transition>,
    next_seq: u64,
    pending: Option<Pending>,
    decision: Option<Decision>,
    next_confirm_id: u64,
    confirm_log: Vec<ConfirmRecord>,
    /// Physical events at or before this time are ignored (the approving click).
    ignore_through: Option<Timestamp>,
    /// Physical pointer motion before this time is ignored (post-approval grace).
    motion_grace_until: Option<Timestamp>,
}

/// See the [crate docs](crate).
pub struct Daemon {
    backend: Box<dyn DesktopBackend>,
    config: DaemonConfig,
    inner: Mutex<Inner>,
    changed: Condvar,
    /// Physical-input events; taken by [`Daemon::spawn_pump`] when a pump thread runs.
    events: Mutex<Option<Receiver<PhysicalEvent>>>,
    /// HUD clicks; taken by the pump too. `None` with no pump means not subscribed yet.
    hud_events: Mutex<Option<Receiver<HudEvent>>>,
    hud_pumped: AtomicBool,
    /// Serializes whole actions so primitives of two actions never interleave.
    exec: Mutex<()>,
    pump_running: AtomicBool,
}

impl std::fmt::Debug for Daemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Daemon")
            .field("backend", &self.backend.name())
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn is_escape(key: Key) -> bool {
    key == Key::Named(NamedKey::Escape)
}

impl Daemon {
    /// Take ownership of `backend` and subscribe to physical input.
    ///
    /// # Errors
    /// Fails if the input monitor cannot be subscribed: without takeover detection the
    /// daemon refuses to exist at all.
    pub fn new(
        backend: Box<dyn DesktopBackend>,
        config: DaemonConfig,
    ) -> Result<Self, DaemonError> {
        let events = backend.monitor().subscribe()?;
        // The HUD may come up later; confirm gates subscribe lazily if this fails.
        let hud_events = backend.hud().subscribe().ok();
        Ok(Self {
            backend,
            config,
            inner: Mutex::new(Inner {
                state: DaemonState::Idle,
                motion: Motion::default(),
                last_escape: None,
                history: Vec::new(),
                next_seq: 0,
                pending: None,
                decision: None,
                next_confirm_id: 1,
                confirm_log: Vec::new(),
                ignore_through: None,
                motion_grace_until: None,
            }),
            changed: Condvar::new(),
            events: Mutex::new(Some(events)),
            hud_events: Mutex::new(hud_events),
            hud_pumped: AtomicBool::new(false),
            exec: Mutex::new(()),
            pump_running: AtomicBool::new(false),
        })
    }

    pub fn config(&self) -> DaemonConfig {
        self.config
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend.name()
    }

    pub fn state(&self) -> DaemonState {
        lock(&self.inner).state
    }

    /// Recent transitions, oldest first.
    pub fn transitions(&self) -> Vec<Transition> {
        lock(&self.inner).history.clone()
    }

    /// The most recent transition, if any.
    pub fn last_transition(&self) -> Option<Transition> {
        lock(&self.inner).history.last().cloned()
    }

    /// The confirm card currently waiting for the human, if any.
    pub fn pending_confirm(&self) -> Option<ConfirmId> {
        lock(&self.inner).pending.map(|p| p.id)
    }

    /// Whether the HUD can currently show annotations and confirm cards.
    pub fn hud_available(&self) -> bool {
        self.backend.hud().is_available()
    }

    // ---- observation (read-only; allowed in every state) ----

    /// Connected displays.
    ///
    /// # Errors
    /// A backend error (e.g. missing screen-recording permission).
    pub fn displays(&self) -> Result<Vec<DisplayInfo>, DaemonError> {
        Ok(self.backend.capturer().displays()?)
    }

    /// Capture `display`. The frame never contains the HUD.
    ///
    /// # Errors
    /// A backend error.
    pub fn capture(&self, display: DisplayId) -> Result<Arc<RgbaFrame>, DaemonError> {
        Ok(self.backend.capturer().capture(display)?)
    }

    /// Application windows on screen, front to back.
    ///
    /// # Errors
    /// A backend error.
    pub fn windows(&self) -> Result<Vec<WindowInfo>, DaemonError> {
        Ok(self.backend.capturer().windows()?)
    }

    /// Replace the HUD's annotations (empty clears them). Drawing never injects input,
    /// so it is allowed in every state.
    ///
    /// # Errors
    /// [`PlatformError::HudUnavailable`] or a backend error.
    pub fn annotate(&self, annotations: &[Annotation]) -> Result<(), DaemonError> {
        Ok(self.backend.hud().set_annotations(annotations)?)
    }

    /// Where a HUD button is on screen, if shown (read-only; for self-tests).
    pub fn hud_button(&self, button: vardoger_platform::HudButton) -> Option<vardoger_core::Rect> {
        self.backend.hud().button_rect(button)
    }

    /// Every confirm decision and rejected Confirm click, oldest first.
    pub fn confirm_log(&self) -> Vec<ConfirmRecord> {
        lock(&self.inner).confirm_log.clone()
    }

    /// Keys the injector is currently holding.
    pub fn held_keys(&self) -> Vec<Key> {
        self.backend.injector().held_keys()
    }

    /// Modifiers the OS considers held, if the backend can tell.
    pub fn os_modifier_state(&self) -> Option<Vec<vardoger_core::Modifier>> {
        self.backend.injector().os_modifier_state()
    }

    /// Block until `pred(state)` holds or `timeout` elapses (real time). Returns the
    /// final state.
    pub fn wait_until(&self, timeout: Duration, pred: impl Fn(DaemonState) -> bool) -> DaemonState {
        let guard = lock(&self.inner);
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, timeout, |i| !pred(i.state))
            .unwrap_or_else(PoisonError::into_inner);
        guard.state
    }

    // ---- transitions ----

    fn record(
        &self,
        inner: &mut Inner,
        to: DaemonState,
        reason: Reason,
        trigger_at: Option<Timestamp>,
        release_error: Option<PlatformError>,
    ) {
        let t = Transition {
            seq: inner.next_seq,
            from: inner.state,
            to,
            reason,
            trigger_at,
            at: self.backend.now(),
            held_after_release: self.backend.injector().held_keys(),
            release_error,
        };
        inner.next_seq += 1;
        inner.state = to;
        if inner.history.len() == HISTORY_LIMIT {
            inner.history.remove(0);
        }
        inner.history.push(t);
        // Best effort: the HUD is feedback, not a safety mechanism.
        let _ = self.backend.hud().set_status(&HudStatus {
            state: to,
            message: None,
        });
        self.changed.notify_all();
    }

    fn log_confirm(
        &self,
        inner: &mut Inner,
        id: Option<ConfirmId>,
        origin: Option<InputOrigin>,
        outcome: ConfirmOutcome,
    ) {
        if inner.confirm_log.len() == HISTORY_LIMIT {
            inner.confirm_log.remove(0);
        }
        inner.confirm_log.push(ConfirmRecord {
            id,
            at: self.backend.now(),
            origin,
            outcome,
        });
    }

    /// Release everything, *then* change state. The caller holds the inner lock, so no
    /// injection can slip in between.
    fn release_then(
        &self,
        inner: &mut Inner,
        to: DaemonState,
        reason: Reason,
        trigger_at: Option<Timestamp>,
    ) {
        let release_error = self.backend.injector().release_all().err();
        self.record(inner, to, reason, trigger_at, release_error);
    }

    /// `Idle`/`Stopped` → `Running`.
    ///
    /// # Errors
    /// [`DaemonError::InvalidState`] from any other state.
    pub fn start(&self) -> Result<DaemonState, DaemonError> {
        // Input from before the session (including the keystroke that launched it) is
        // not a takeover; let it be handled, then discard leftover motion.
        self.process_pending();
        let mut inner = lock(&self.inner);
        match inner.state {
            DaemonState::Idle | DaemonState::Stopped => {
                inner.motion = Motion::default();
                inner.last_escape = None;
                self.record(
                    &mut inner,
                    DaemonState::Running,
                    Reason::SessionStarted,
                    None,
                    None,
                );
                Ok(inner.state)
            }
            state => Err(DaemonError::InvalidState { op: "start", state }),
        }
    }

    /// `PausedByHuman` → `Running`. Only an explicit call resumes; time never does.
    ///
    /// # Errors
    /// [`DaemonError::InvalidState`] from any other state.
    pub fn resume(&self) -> Result<DaemonState, DaemonError> {
        self.process_pending();
        let mut inner = lock(&self.inner);
        match inner.state {
            DaemonState::PausedByHuman => {
                inner.motion = Motion::default();
                self.record(
                    &mut inner,
                    DaemonState::Running,
                    Reason::Resumed,
                    None,
                    None,
                );
                Ok(inner.state)
            }
            state => Err(DaemonError::InvalidState {
                op: "resume",
                state,
            }),
        }
    }

    /// End the session from any active state, releasing all held input. A no-op when
    /// there is no session.
    pub fn stop(&self) -> DaemonState {
        let mut inner = lock(&self.inner);
        match inner.state {
            DaemonState::Idle | DaemonState::Stopped => inner.state,
            _ => {
                self.abandon_pending(&mut inner);
                self.release_then(
                    &mut inner,
                    DaemonState::Stopped,
                    Reason::StopRequested,
                    None,
                );
                inner.state
            }
        }
    }

    // ---- physical input ----

    /// Handle all queued physical-input events. Called automatically before every
    /// action step; a no-op while a pump thread owns the event stream.
    pub fn process_pending(&self) {
        let events: Vec<PhysicalEvent> = lock(&self.events)
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for e in &events {
            self.handle_event(e);
        }
        let clicks: Vec<HudEvent> = lock(&self.hud_events)
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for e in &clicks {
            self.handle_hud_event(e);
        }
    }

    fn handle_event(&self, e: &PhysicalEvent) {
        // Our own injections (and other software's) are never a human taking over.
        // `Unknown` origin counts as physical: pausing wrongly is safe, missing a human
        // is not.
        if e.origin == InputOrigin::Synthetic {
            return;
        }
        let mut inner = lock(&self.inner);
        let active = !matches!(inner.state, DaemonState::Idle | DaemonState::Stopped);
        if !active {
            return;
        }
        // The physical click that approved a confirm card is not a takeover.
        if inner.ignore_through.is_some_and(|t| e.at <= t) {
            return;
        }

        if let PhysicalEventKind::KeyPressed { key } = e.kind
            && is_escape(key)
        {
            let within = inner.last_escape.is_some_and(|prev| {
                e.at.saturating_since(prev) <= self.config.double_escape_window
            });
            if within {
                inner.last_escape = None;
                self.abandon_pending(&mut inner);
                self.release_then(
                    &mut inner,
                    DaemonState::Stopped,
                    Reason::DoubleEscape,
                    Some(e.at),
                );
                return;
            }
            inner.last_escape = Some(e.at);
        }

        if inner.state == DaemonState::AwaitingConfirm {
            self.handle_event_awaiting_confirm(&mut inner, e);
            return;
        }
        if inner.state != DaemonState::Running {
            return;
        }
        let reason = match e.kind {
            PhysicalEventKind::PointerMoved { .. }
                if inner.motion_grace_until.is_some_and(|t| e.at < t) =>
            {
                return;
            }
            PhysicalEventKind::PointerMoved { dx, dy, .. } => {
                let decay = self.config.motion_decay;
                if inner
                    .motion
                    .last_at
                    .is_some_and(|t| e.at.saturating_since(t) > decay)
                {
                    inner.motion = Motion::default();
                }
                inner.motion.dx += i64::from(dx);
                inner.motion.dy += i64::from(dy);
                inner.motion.last_at = Some(e.at);
                let distance = inner.motion.distance();
                if distance <= self.config.takeover_deadband_px {
                    return;
                }
                Reason::PhysicalPointer { distance }
            }
            PhysicalEventKind::KeyPressed { key } => Reason::PhysicalKey { key },
            PhysicalEventKind::ButtonPressed { button, .. } => Reason::PhysicalButton { button },
            PhysicalEventKind::Scrolled { .. } => Reason::PhysicalScroll,
            PhysicalEventKind::KeyReleased { .. } | PhysicalEventKind::ButtonReleased { .. } => {
                return;
            }
        };
        self.release_then(&mut inner, DaemonState::PausedByHuman, reason, Some(e.at));
    }

    /// While a card is open the human must be free to reach for it, so motion and
    /// clicks never pause. A physical left press is remembered as corroboration for a
    /// Confirm click; a single Escape cancels the card.
    fn handle_event_awaiting_confirm(&self, inner: &mut Inner, e: &PhysicalEvent) {
        match e.kind {
            PhysicalEventKind::ButtonPressed {
                button: MouseButton::Left,
                ..
            } if e.origin == InputOrigin::Physical => {
                if let Some(p) = inner.pending.as_mut() {
                    p.physical_press = Some(e.at);
                }
            }
            PhysicalEventKind::KeyPressed { key } if is_escape(key) => {
                self.cancel_pending(inner, e.at);
            }
            _ => {}
        }
    }

    fn cancel_pending(&self, inner: &mut Inner, at: Timestamp) {
        if let Some(p) = inner.pending.take() {
            self.log_confirm(inner, Some(p.id), None, ConfirmOutcome::Cancelled);
            inner.decision = Some(Decision::Cancelled);
            inner.motion = Motion::default();
            self.record(
                inner,
                DaemonState::Running,
                Reason::ConfirmCancelled { id: p.id },
                Some(at),
                None,
            );
        }
    }

    fn handle_hud_event(&self, e: &HudEvent) {
        let mut inner = lock(&self.inner);
        match e.kind {
            // Stopping is always safe, so the Stop button works from any origin.
            HudEventKind::StopClicked => {
                if !matches!(inner.state, DaemonState::Idle | DaemonState::Stopped) {
                    self.abandon_pending(&mut inner);
                    self.release_then(
                        &mut inner,
                        DaemonState::Stopped,
                        Reason::StopClicked,
                        Some(e.at),
                    );
                }
            }
            // Cancelling is the safe direction too; it only has to name the open card.
            HudEventKind::CancelClicked { id } => {
                if inner.state == DaemonState::AwaitingConfirm
                    && inner.pending.is_some_and(|p| p.id == id)
                {
                    self.cancel_pending(&mut inner, e.at);
                }
            }
            HudEventKind::ConfirmClicked { id } => {
                let pending = if inner.state == DaemonState::AwaitingConfirm {
                    inner.pending
                } else {
                    None
                };
                let verdict = confirm::verify(
                    pending.as_ref(),
                    id,
                    e,
                    self.backend.monitor().origin_verification(),
                    self.config.confirm_press_window,
                );
                match verdict {
                    Ok(approval) => {
                        inner.pending = None;
                        self.log_confirm(
                            &mut inner,
                            Some(id),
                            Some(e.origin),
                            ConfirmOutcome::Approved,
                        );
                        inner.ignore_through = Some(approval.at());
                        inner.motion = Motion::default();
                        inner.motion_grace_until = Some(
                            approval
                                .at()
                                .saturating_add(self.config.post_confirm_motion_grace),
                        );
                        self.record(
                            &mut inner,
                            DaemonState::Running,
                            Reason::ConfirmApproved { id },
                            Some(approval.at()),
                            None,
                        );
                        inner.decision = Some(Decision::Approved(approval));
                    }
                    Err(why) => {
                        let open = pending.map(|p| p.id);
                        self.log_confirm(
                            &mut inner,
                            open,
                            Some(e.origin),
                            ConfirmOutcome::Rejected(why),
                        );
                    }
                }
            }
        }
    }

    /// Forget an open card without approving it (session stopping).
    fn abandon_pending(&self, inner: &mut Inner) {
        if let Some(p) = inner.pending.take() {
            self.log_confirm(inner, Some(p.id), None, ConfirmOutcome::Abandoned);
            inner.decision = None;
        }
    }

    /// Process physical input on a background thread as it arrives, for minimum
    /// takeover latency. The thread holds only a weak reference and exits when the
    /// daemon is dropped.
    ///
    /// Returns `None` if a pump is already running.
    pub fn spawn_pump(self: &Arc<Self>) -> Option<JoinHandle<()>> {
        if self.pump_running.swap(true, Ordering::AcqRel) {
            return None;
        }
        let rx = lock(&self.events).take()?;
        // HUD clicks (the Stop button above all) get their own thread so they are
        // handled even while no action is running.
        if let Some(hud_rx) = lock(&self.hud_events).take() {
            self.hud_pumped.store(true, Ordering::Release);
            let weak = Arc::downgrade(self);
            let _ = spawn_named("vardoger-hud-pump", move || {
                pump(&hud_rx, &weak, Self::handle_hud_event);
            });
        }
        let weak: Weak<Self> = Arc::downgrade(self);
        spawn_named("vardoger-daemon-pump", move || {
            pump(&rx, &weak, Self::handle_event);
        })
    }

    // ---- actions ----

    /// Execute one action through the safety checks.
    ///
    /// `risk` is the caller's classification; built-in heuristics
    /// ([`vardoger_core::destructive_reason`]) can only raise it. A `ConfirmRequired`
    /// action blocks in `AwaitingConfirm` until the human decides on the HUD.
    ///
    /// # Errors
    /// - [`DaemonError::Invalid`] for a malformed action (nothing is injected).
    /// - [`DaemonError::ConfirmUnavailable`] if confirmation is required but no HUD can
    ///   show the card or input origin cannot be verified (fail closed).
    /// - [`DaemonError::ConfirmDenied`] / [`DaemonError::ConfirmTimedOut`] if the human
    ///   cancelled or nobody answered; nothing was injected.
    /// - [`DaemonError::InvalidState`] if the session is not `Running`.
    /// - [`DaemonError::Interrupted`] if a human took over or the session stopped
    ///   mid-action (or while the card was open); all held input has been released.
    /// - [`DaemonError::Platform`] if the backend failed; held input is released and
    ///   the session stays `Running`.
    pub fn execute(&self, action: &Action, risk: RiskLevel) -> Result<(), DaemonError> {
        action.validate()?;
        let risk = risk.escalate(classify_risk(action));
        let _exec = lock(&self.exec);
        self.process_pending();
        let state = self.state();
        if state != DaemonState::Running {
            return Err(DaemonError::InvalidState { op: "act", state });
        }
        if risk.requires_confirm() {
            let approval = self.await_confirm(action)?;
            return self.perform(action, Some(&approval));
        }
        self.perform(action, None)
    }

    /// Open a confirm card and wait for the human. Returns only with a verified
    /// physical approval for this card.
    fn await_confirm(&self, action: &Action) -> Result<PhysicalApproval, DaemonError> {
        let hud = self.backend.hud();
        if !hud.is_available()
            || self.backend.monitor().origin_verification() != OriginVerification::Verified
        {
            return Err(DaemonError::ConfirmUnavailable);
        }
        if !self.hud_pumped.load(Ordering::Acquire) {
            let mut rx = lock(&self.hud_events);
            if rx.is_none() {
                *rx = Some(
                    hud.subscribe()
                        .map_err(|_| DaemonError::ConfirmUnavailable)?,
                );
            }
        }

        let (id, deadline) = {
            let mut inner = lock(&self.inner);
            if inner.state != DaemonState::Running {
                return Err(DaemonError::InvalidState {
                    op: "act",
                    state: inner.state,
                });
            }
            let id = ConfirmId(inner.next_confirm_id);
            inner.next_confirm_id += 1;
            let shown_at = self.backend.now();
            inner.pending = Some(Pending {
                id,
                shown_at,
                arm_delay: self.config.confirm_arm_delay,
                physical_press: None,
            });
            inner.decision = None;
            self.release_then(
                &mut inner,
                DaemonState::AwaitingConfirm,
                Reason::ConfirmRequested { id },
                None,
            );
            (id, shown_at.saturating_add(self.config.confirm_timeout))
        };
        let prompt = ConfirmPrompt {
            id,
            action: action.clone(),
            summary: confirm::summarize(action, destructive_reason(action)),
            arm_delay: self.config.confirm_arm_delay,
        };
        if hud.show_confirm(&prompt).is_err() {
            self.close_pending(
                id,
                Reason::ConfirmUnavailable { id },
                ConfirmOutcome::Abandoned,
            );
            return Err(DaemonError::ConfirmUnavailable);
        }

        let result = loop {
            self.process_pending();
            {
                let mut inner = lock(&self.inner);
                match inner.decision.take() {
                    Some(Decision::Approved(a)) if a.id() == id => break Ok(a),
                    Some(Decision::Cancelled) => break Err(DaemonError::ConfirmDenied { id }),
                    Some(Decision::Approved(_)) | None => {}
                }
                if inner.state != DaemonState::AwaitingConfirm {
                    break Err(DaemonError::Interrupted { state: inner.state });
                }
            }
            if !hud.is_available() {
                self.close_pending(
                    id,
                    Reason::ConfirmUnavailable { id },
                    ConfirmOutcome::Abandoned,
                );
                break Err(DaemonError::ConfirmUnavailable);
            }
            if self.backend.now() >= deadline {
                self.close_pending(id, Reason::ConfirmTimedOut { id }, ConfirmOutcome::TimedOut);
                break Err(DaemonError::ConfirmTimedOut { id });
            }
            self.backend.sleep(self.config.confirm_poll);
        };
        let _ = hud.dismiss_confirm(id);
        result
    }

    /// Return from `AwaitingConfirm` to `Running` without approving, if card `id` is
    /// still the open one.
    fn close_pending(&self, id: ConfirmId, reason: Reason, outcome: ConfirmOutcome) {
        let mut inner = lock(&self.inner);
        if inner.state == DaemonState::AwaitingConfirm && inner.pending.is_some_and(|p| p.id == id)
        {
            inner.pending = None;
            self.log_confirm(&mut inner, Some(id), None, outcome);
            inner.motion = Motion::default();
            self.record(&mut inner, DaemonState::Running, reason, None, None);
        }
    }

    /// Run the primitives of `action`. A confirm-gated action can only reach here with
    /// the approval for its own card, which `execute` drops afterwards: one click
    /// authorizes one action.
    fn perform(
        &self,
        action: &Action,
        approval: Option<&PhysicalApproval>,
    ) -> Result<(), DaemonError> {
        let _ = approval;
        let start = self.backend.injector().pointer_position()?;
        let steps = plan::plan(action, start, &self.config);
        for step in &steps {
            if let Err(e) = self.run_step(step) {
                // A partial action may hold keys; if the session is still running (a
                // backend error rather than a takeover), release them now.
                let inner = lock(&self.inner);
                if inner.state == DaemonState::Running {
                    let _ = self.backend.injector().release_all();
                }
                return Err(e);
            }
        }
        Ok(())
    }

    fn run_step(&self, step: &Step) -> Result<(), DaemonError> {
        if let Step::Sleep(d) = step {
            self.backend.sleep(*d);
            return Ok(());
        }
        self.process_pending();
        let inner = lock(&self.inner);
        if inner.state != DaemonState::Running {
            return Err(DaemonError::Interrupted { state: inner.state });
        }
        // Injection happens under the state lock, so a takeover either fully precedes
        // this primitive or fully follows it.
        let injector = self.backend.injector();
        match step {
            Step::Inject(event) => injector.inject(event)?,
            Step::Focus(window) => injector.focus_window(*window)?,
            Step::Sleep(_) => {}
        }
        Ok(())
    }
}

fn spawn_named(name: &str, f: impl FnOnce() + Send + 'static) -> Option<JoinHandle<()>> {
    std::thread::Builder::new().name(name.into()).spawn(f).ok()
}

/// Feed events to `handle` until the channel closes or the daemon is dropped.
fn pump<E>(rx: &Receiver<E>, weak: &Weak<Daemon>, handle: fn(&Daemon, &E)) {
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(e) => match weak.upgrade() {
                Some(d) => handle(&d, &e),
                None => return,
            },
            Err(RecvTimeoutError::Timeout) => {
                if weak.strong_count() == 0 {
                    return;
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Never leave input held when the daemon goes away, including on unwind.
        let _ = self.backend.injector().release_all();
    }
}
