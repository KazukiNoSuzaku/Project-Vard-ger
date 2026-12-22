//! Deterministic state-machine tests for the safety daemon, run against `MockBackend`.
//!
//! The mock's clock only moves when the daemon sleeps (or a test advances it), and
//! scheduled input lets a "human" act at an exact point inside an action.

// Integration-test helpers are not recognised as test code by clippy.
#![allow(clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use vardoger_core::{
    Action, DaemonState, Key, Modifier, MouseButton, Point, RiskLevel, Timestamp, WindowId,
};
use vardoger_daemon::{Daemon, DaemonConfig, DaemonError, Reason};
use vardoger_platform::mock::{InjectorCall, MockOp, Trigger};
use vardoger_platform::{
    InputEvent, InputOrigin, MockBackend, OriginVerification, PhysicalEventKind, PlatformError,
    PressState,
};

use DaemonState::{Idle, PausedByHuman, Running, Stopped};

const DEADBAND: u32 = 6;
/// The deadband as a signed pointer delta.
const DEADBAND_PX: i32 = 6;

fn config() -> DaemonConfig {
    DaemonConfig {
        takeover_deadband_px: DEADBAND,
        double_escape_window: Duration::from_millis(500),
        motion_decay: Duration::from_millis(500),
        step_delay: Duration::from_millis(5),
        move_step_interval: Duration::from_millis(10),
    }
}

fn setup() -> (MockBackend, Daemon) {
    let mock = MockBackend::new();
    let daemon = Daemon::new(Box::new(mock.clone()), config()).expect("daemon");
    (mock, daemon)
}

fn running() -> (MockBackend, Daemon) {
    let (mock, daemon) = setup();
    daemon.start().expect("start");
    (mock, daemon)
}

fn click(x: i32, y: i32) -> Action {
    Action::Click {
        at: Point::new(x, y),
        button: MouseButton::Left,
        modifiers: vec![],
    }
}

fn moved(dx: i32, dy: i32) -> PhysicalEventKind {
    PhysicalEventKind::PointerMoved {
        to: Point::new(300 + dx, 200 + dy),
        dx,
        dy,
    }
}

fn key_down(key: Key) -> PhysicalEventKind {
    PhysicalEventKind::KeyPressed { key }
}

const ESC: Key = Key::Named(vardoger_core::NamedKey::Escape);
const SHIFT: Key = Key::Modifier(Modifier::Shift);
const CTRL: Key = Key::Modifier(Modifier::Ctrl);

fn last_reason(d: &Daemon) -> Reason {
    d.transitions().last().expect("a transition").reason.clone()
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

#[test]
fn starts_idle_and_start_enters_running() {
    let (_, d) = setup();
    assert_eq!(d.state(), Idle);
    assert_eq!(d.start(), Ok(Running));
    assert_eq!(last_reason(&d), Reason::SessionStarted);
    assert_eq!(
        d.start(),
        Err(DaemonError::InvalidState {
            op: "start",
            state: Running
        })
    );
}

#[test]
fn actions_require_running() {
    let (mock, d) = setup();
    assert_eq!(
        d.execute(&click(1, 1), RiskLevel::Safe),
        Err(DaemonError::InvalidState {
            op: "act",
            state: Idle
        })
    );
    assert!(
        mock.calls().is_empty(),
        "nothing may be injected outside Running"
    );
}

#[test]
fn stop_releases_and_is_terminal_until_restart() {
    let (mock, d) = running();
    // Leave a key held via a direct backend call to simulate a partial action.
    vardoger_platform::InputInjector::inject(
        &mock,
        &InputEvent::Key {
            key: CTRL,
            state: PressState::Down,
        },
    )
    .unwrap();
    assert_eq!(d.stop(), Stopped);
    assert_eq!(mock.held_keys(), Vec::<Key>::new());
    assert_eq!(last_reason(&d), Reason::StopRequested);
    assert!(matches!(
        d.execute(&click(1, 1), RiskLevel::Safe),
        Err(DaemonError::InvalidState { state: Stopped, .. })
    ));
    assert_eq!(d.stop(), Stopped, "stop is idempotent");
    assert_eq!(
        d.start(),
        Ok(Running),
        "a new session may start after a stop"
    );
}

#[test]
fn stop_without_session_is_a_noop() {
    let (mock, d) = setup();
    assert_eq!(d.stop(), Idle);
    assert_eq!(d.transitions().len(), 0);
    assert_eq!(mock.calls().len(), 0);
}

#[test]
fn resume_only_from_paused() {
    let (mock, d) = running();
    assert_eq!(
        d.resume(),
        Err(DaemonError::InvalidState {
            op: "resume",
            state: Running
        })
    );
    mock.emit_physical(key_down(Key::Char('a')));
    d.process_pending();
    assert_eq!(d.state(), PausedByHuman);
    assert_eq!(d.resume(), Ok(Running));
    assert_eq!(last_reason(&d), Reason::Resumed);
}

#[test]
fn paused_never_resumes_on_its_own() {
    let (mock, d) = running();
    mock.emit_physical(key_down(Key::Char('a')));
    d.process_pending();
    mock.advance(Duration::from_secs(3600));
    d.process_pending();
    assert_eq!(d.state(), PausedByHuman);
    assert!(matches!(
        d.execute(&click(1, 1), RiskLevel::Safe),
        Err(DaemonError::InvalidState {
            state: PausedByHuman,
            ..
        })
    ));
}

// ---------------------------------------------------------------------------
// Action execution
// ---------------------------------------------------------------------------

#[test]
fn click_injects_move_then_press_and_release() {
    let (mock, d) = running();
    d.execute(&click(40, 50), RiskLevel::Safe).unwrap();
    assert_eq!(
        mock.calls(),
        vec![
            InjectorCall::Inject(InputEvent::PointerMove {
                to: Point::new(40, 50)
            }),
            InjectorCall::Inject(InputEvent::Button {
                button: MouseButton::Left,
                state: PressState::Down
            }),
            InjectorCall::Inject(InputEvent::Button {
                button: MouseButton::Left,
                state: PressState::Up
            }),
        ]
    );
    assert_eq!(d.state(), Running);
}

#[test]
fn own_synthetic_echoes_never_cause_takeover() {
    let (mock, d) = running();
    for i in 0..20 {
        d.execute(&click(i * 50, i * 30), RiskLevel::Safe).unwrap();
        d.execute(
            &Action::KeyCombo {
                combo: "ctrl+shift+t".parse().unwrap(),
            },
            RiskLevel::Safe,
        )
        .unwrap();
    }
    d.execute(
        &Action::Type {
            text: "hello world, this is a long line".into(),
        },
        RiskLevel::Safe,
    )
    .unwrap();
    d.process_pending();
    assert_eq!(d.state(), Running);
    assert_eq!(mock.held_keys(), Vec::<Key>::new());
}

#[test]
fn other_software_synthetic_input_is_ignored() {
    let (mock, d) = running();
    mock.emit_input(InputOrigin::Synthetic, moved(500, 500));
    mock.emit_input(InputOrigin::Synthetic, key_down(Key::Char('q')));
    mock.emit_input(InputOrigin::Synthetic, key_down(ESC));
    mock.emit_input(InputOrigin::Synthetic, key_down(ESC));
    d.process_pending();
    assert_eq!(d.state(), Running);
}

#[test]
fn invalid_actions_inject_nothing() {
    let (mock, d) = running();
    let bad = Action::Scroll {
        at: Point::default(),
        dx: 0,
        dy: 0,
        modifiers: vec![],
    };
    assert!(matches!(
        d.execute(&bad, RiskLevel::Safe),
        Err(DaemonError::Invalid(_))
    ));
    assert_eq!(mock.calls().len(), 0);
}

#[test]
fn confirm_required_fails_closed_even_with_a_hud() {
    let (mock, d) = running();
    assert!(vardoger_platform::HudOverlay::is_available(&mock));
    assert_eq!(
        d.execute(&click(1, 1), RiskLevel::ConfirmRequired),
        Err(DaemonError::ConfirmUnavailable)
    );
    assert_eq!(mock.calls().len(), 0);
    assert_eq!(d.state(), Running);
}

#[test]
fn focus_window_targets_ids_only() {
    let (mock, d) = running();
    d.execute(
        &Action::FocusWindow {
            window: WindowId(2),
        },
        RiskLevel::Safe,
    )
    .unwrap();
    assert_eq!(mock.focused_window(), Some(WindowId(2)));
    assert_eq!(
        d.execute(
            &Action::FocusWindow {
                window: WindowId(99)
            },
            RiskLevel::Safe
        ),
        Err(DaemonError::Platform(PlatformError::UnknownWindow(
            WindowId(99)
        )))
    );
}

#[test]
fn backend_failure_releases_keys_pressed_earlier_in_the_action() {
    // Steps of a shift-click: move (ok), shift down (ok), button down (fails).
    let mock = MockBackend::new();
    let d = Daemon::new(
        Box::new(FailAfter {
            mock: mock.clone(),
            after: 2,
        }),
        config(),
    )
    .unwrap();
    d.start().unwrap();
    let action = Action::Click {
        at: Point::new(5, 5),
        button: MouseButton::Left,
        modifiers: vec![Modifier::Shift],
    };
    let err = d.execute(&action, RiskLevel::Safe).unwrap_err();
    assert!(matches!(err, DaemonError::Platform(_)), "{err:?}");
    assert_eq!(
        mock.held_keys(),
        Vec::<Key>::new(),
        "Shift must not stay down after a failed action"
    );
    assert_eq!(d.state(), Running, "a backend error is not a takeover");
}

/// A backend wrapper whose `inject` fails after `after` successful calls.
#[derive(Debug, Clone)]
struct FailAfter {
    mock: MockBackend,
    after: u64,
}

impl vardoger_platform::InputInjector for FailAfter {
    fn inject(&self, event: &InputEvent) -> vardoger_platform::Result<()> {
        if self.mock.inject_count() >= self.after {
            return Err(PlatformError::Backend {
                backend: "mock",
                message: "injected failure".into(),
            });
        }
        vardoger_platform::InputInjector::inject(&self.mock, event)
    }
    fn focus_window(&self, w: WindowId) -> vardoger_platform::Result<()> {
        vardoger_platform::InputInjector::focus_window(&self.mock, w)
    }
    fn release_all(&self) -> vardoger_platform::Result<()> {
        vardoger_platform::InputInjector::release_all(&self.mock)
    }
    fn pointer_position(&self) -> vardoger_platform::Result<Point> {
        vardoger_platform::InputInjector::pointer_position(&self.mock)
    }
    fn held_keys(&self) -> Vec<Key> {
        vardoger_platform::InputInjector::held_keys(&self.mock)
    }
    fn os_modifier_state(&self) -> Option<Vec<Modifier>> {
        vardoger_platform::InputInjector::os_modifier_state(&self.mock)
    }
}

impl vardoger_platform::DesktopBackend for FailAfter {
    fn name(&self) -> &'static str {
        "fail-after"
    }
    fn now(&self) -> Timestamp {
        vardoger_platform::DesktopBackend::now(&self.mock)
    }
    fn sleep(&self, d: Duration) {
        vardoger_platform::DesktopBackend::sleep(&self.mock, d);
    }
    fn capturer(&self) -> &dyn vardoger_platform::ScreenCapturer {
        &self.mock
    }
    fn injector(&self) -> &dyn vardoger_platform::InputInjector {
        self
    }
    fn monitor(&self) -> &dyn vardoger_platform::PhysicalInputMonitor {
        &self.mock
    }
    fn hud(&self) -> &dyn vardoger_platform::HudOverlay {
        &self.mock
    }
}

// ---------------------------------------------------------------------------
// Physical takeover: pointer deadband
// ---------------------------------------------------------------------------

#[test]
fn pointer_motion_within_deadband_is_ignored() {
    let (mock, d) = running();
    mock.emit_physical(moved(3, -2));
    mock.emit_physical(moved(-3, 2)); // jitter cancels out
    mock.emit_physical(moved(DEADBAND_PX, 0)); // exactly at the deadband
    d.process_pending();
    assert_eq!(d.state(), Running);
}

#[test]
fn pointer_motion_beyond_deadband_takes_over() {
    let (mock, d) = running();
    mock.set_time(Timestamp::from_millis(1_000));
    mock.emit_physical(moved(0, DEADBAND_PX + 1));
    d.process_pending();
    assert_eq!(d.state(), PausedByHuman);
    let t = d.transitions().last().cloned().unwrap();
    assert_eq!(
        t.reason,
        Reason::PhysicalPointer {
            distance: DEADBAND + 1
        }
    );
    assert_eq!(t.trigger_at, Some(Timestamp::from_millis(1_000)));
}

#[test]
fn slow_drift_accumulates_into_a_takeover() {
    let (mock, d) = running();
    for _ in 0..DEADBAND {
        mock.advance(Duration::from_millis(50));
        mock.emit_physical(moved(1, 0));
        d.process_pending();
        assert_eq!(d.state(), Running);
    }
    mock.advance(Duration::from_millis(50));
    mock.emit_physical(moved(1, 0));
    d.process_pending();
    assert_eq!(d.state(), PausedByHuman);
}

#[test]
fn accumulated_motion_decays_after_stillness() {
    let (mock, d) = running();
    mock.emit_physical(moved(DEADBAND_PX, 0));
    mock.advance(Duration::from_millis(501)); // longer than motion_decay
    mock.emit_physical(moved(DEADBAND_PX, 0));
    d.process_pending();
    assert_eq!(
        d.state(),
        Running,
        "sensor jitter over time must not add up"
    );
}

#[test]
fn deadband_ignores_the_daemons_own_warps() {
    // Even huge synthetic jumps between small human nudges do not count.
    let (mock, d) = running();
    d.execute(&click(0, 0), RiskLevel::Safe).unwrap();
    mock.emit_physical(moved(2, 0));
    d.execute(&click(1_000, 800), RiskLevel::Safe).unwrap();
    mock.emit_physical(moved(2, 0));
    d.process_pending();
    assert_eq!(d.state(), Running);
}

#[test]
fn resume_resets_the_motion_accumulator() {
    let (mock, d) = running();
    mock.emit_physical(moved(DEADBAND_PX + 1, 0));
    d.process_pending();
    assert_eq!(d.state(), PausedByHuman);
    mock.emit_physical(moved(-DEADBAND_PX, 0)); // more motion while paused
    d.resume().unwrap();
    mock.emit_physical(moved(DEADBAND_PX, 0));
    d.process_pending();
    assert_eq!(d.state(), Running);
}

// ---------------------------------------------------------------------------
// Physical takeover: keys, clicks, scroll
// ---------------------------------------------------------------------------

#[test]
fn any_physical_key_press_takes_over() {
    for key in [
        Key::Char('a'),
        SHIFT,
        CTRL,
        Key::Named(vardoger_core::NamedKey::Enter),
        Key::Unmapped(179),
    ] {
        let (mock, d) = running();
        mock.emit_physical(key_down(key));
        d.process_pending();
        assert_eq!(d.state(), PausedByHuman, "{key:?}");
        assert_eq!(last_reason(&d), Reason::PhysicalKey { key });
    }
}

#[test]
fn physical_key_release_alone_does_not_take_over() {
    let (mock, d) = running();
    mock.emit_physical(PhysicalEventKind::KeyReleased { key: SHIFT });
    mock.emit_physical(PhysicalEventKind::ButtonReleased {
        button: MouseButton::Left,
        at: Point::default(),
    });
    d.process_pending();
    assert_eq!(d.state(), Running);
}

#[test]
fn physical_click_and_scroll_take_over() {
    let (mock, d) = running();
    mock.emit_physical(PhysicalEventKind::ButtonPressed {
        button: MouseButton::Right,
        at: Point::new(1, 1),
    });
    d.process_pending();
    assert_eq!(
        last_reason(&d),
        Reason::PhysicalButton {
            button: MouseButton::Right
        }
    );

    let (mock, d) = running();
    mock.emit_physical(PhysicalEventKind::Scrolled { dx: 0, dy: 1 });
    d.process_pending();
    assert_eq!(last_reason(&d), Reason::PhysicalScroll);
}

#[test]
fn unverifiable_origin_counts_as_physical_and_fails_safe() {
    let (mock, d) = running();
    mock.set_origin_verification(OriginVerification::Unavailable);
    // Even the daemon's own echo becomes `Unknown`, so automation pauses itself: safe,
    // if useless, which is the intended behaviour where origin cannot be verified.
    let err = d.execute(&click(10, 10), RiskLevel::Safe).unwrap_err();
    assert_eq!(
        err,
        DaemonError::Interrupted {
            state: PausedByHuman
        }
    );
    assert_eq!(mock.held_keys(), Vec::<Key>::new());
}

// ---------------------------------------------------------------------------
// Stuck-key release on takeover
// ---------------------------------------------------------------------------

#[test]
fn takeover_mid_key_combo_releases_modifiers_before_pausing() {
    let (mock, d) = running();
    // After ctrl and shift are down, the human presses a key.
    mock.schedule_input(
        Trigger::AfterInjects(2),
        InputOrigin::Physical,
        key_down(Key::Char('x')),
    );
    let combo = Action::KeyCombo {
        combo: "ctrl+shift+t".parse().unwrap(),
    };
    assert_eq!(
        d.execute(&combo, RiskLevel::Safe),
        Err(DaemonError::Interrupted {
            state: PausedByHuman
        })
    );

    let t = d.transitions().last().cloned().unwrap();
    assert_eq!(t.to, PausedByHuman);
    assert_eq!(
        t.held_after_release,
        Vec::<Key>::new(),
        "released before the state changed"
    );
    assert_eq!(t.release_error, None);
    assert_eq!(mock.held_keys(), Vec::<Key>::new());
    assert_eq!(
        vardoger_platform::InputInjector::os_modifier_state(&mock),
        Some(vec![])
    );

    // 't' was never pressed: the action stopped at the takeover.
    let pressed_t = mock.calls().iter().any(|c| {
        *c == InjectorCall::Inject(InputEvent::Key {
            key: Key::Char('t'),
            state: PressState::Down,
        })
    });
    assert!(!pressed_t);
    // The release happened, in reverse press order, after the ReleaseAll marker.
    let calls = mock.calls();
    let marker = calls
        .iter()
        .position(|c| *c == InjectorCall::ReleaseAll)
        .expect("release_all");
    let mut expected: Vec<InjectorCall> = calls[..marker]
        .iter()
        .filter_map(|c| match c {
            InjectorCall::Inject(InputEvent::Key {
                key,
                state: PressState::Down,
            }) => Some(InjectorCall::Inject(InputEvent::Key {
                key: *key,
                state: PressState::Up,
            })),
            _ => None,
        })
        .collect();
    expected.reverse();
    assert_eq!(expected.len(), 2, "ctrl and shift were down");
    assert_eq!(&calls[marker + 1..], expected.as_slice());
}

#[test]
fn takeover_mid_smooth_move_releases_held_modifier() {
    let (mock, d) = running();
    // A 1 s shift-held move; the human moves the mouse 300 ms in.
    mock.schedule_input(
        Trigger::AtTime(Timestamp::from_millis(300)),
        InputOrigin::Physical,
        moved(40, 0),
    );
    let action = Action::Move {
        to: Point::new(500, 0),
        modifiers: vec![Modifier::Shift],
        duration_ms: 1_000,
    };
    assert_eq!(
        d.execute(&action, RiskLevel::Safe),
        Err(DaemonError::Interrupted {
            state: PausedByHuman
        })
    );
    assert_eq!(mock.held_keys(), Vec::<Key>::new());
    let moves = mock
        .calls()
        .iter()
        .filter(|c| matches!(c, InjectorCall::Inject(InputEvent::PointerMove { .. })))
        .count();
    assert!(
        (25..=35).contains(&moves),
        "stopped about 30% of the way: {moves} of 100 steps"
    );
    assert_ne!(mock.pointer(), Point::new(500, 0));
}

#[test]
fn takeover_mid_typing_stops_remaining_chunks() {
    let (mock, d) = running();
    mock.schedule_input(
        Trigger::AfterInjects(1),
        InputOrigin::Physical,
        key_down(Key::Char('z')),
    );
    let text: String = "a".repeat(64); // four 16-char chunks
    assert!(matches!(
        d.execute(&Action::Type { text }, RiskLevel::Safe),
        Err(DaemonError::Interrupted { .. })
    ));
    let typed = mock
        .calls()
        .iter()
        .filter(|c| matches!(c, InjectorCall::Inject(InputEvent::Text { .. })))
        .count();
    assert_eq!(typed, 1);
}

#[test]
fn takeover_mid_drag_style_click_releases_mouse_button() {
    let (mock, d) = running();
    // Steps: move, (sleep), button down, button up. Human acts right after the press.
    mock.schedule_input(
        Trigger::AfterInjects(2),
        InputOrigin::Physical,
        moved(50, 50),
    );
    assert!(matches!(
        d.execute(&click(9, 9), RiskLevel::Safe),
        Err(DaemonError::Interrupted { .. })
    ));
    assert_eq!(mock.held_buttons(), Vec::<MouseButton>::new());
}

#[test]
fn failed_release_still_pauses_and_reports_the_error() {
    let (mock, d) = running();
    vardoger_platform::InputInjector::inject(
        &mock,
        &InputEvent::Key {
            key: CTRL,
            state: PressState::Down,
        },
    )
    .unwrap();
    mock.fail_next(
        MockOp::ReleaseAll,
        PlatformError::Backend {
            backend: "mock",
            message: "stuck".into(),
        },
    );
    mock.emit_physical(key_down(Key::Char('a')));
    d.process_pending();
    assert_eq!(
        d.state(),
        PausedByHuman,
        "never keep injecting because a release failed"
    );
    let t = d.transitions().last().cloned().unwrap();
    assert!(t.release_error.is_some());
    assert_eq!(
        t.held_after_release,
        vec![CTRL],
        "the stuck key is reported, not hidden"
    );
}

#[test]
fn dropping_the_daemon_releases_held_input() {
    let (mock, d) = running();
    vardoger_platform::InputInjector::inject(
        &mock,
        &InputEvent::Key {
            key: SHIFT,
            state: PressState::Down,
        },
    )
    .unwrap();
    drop(d);
    assert_eq!(mock.held_keys(), Vec::<Key>::new());
}

// ---------------------------------------------------------------------------
// Double-Escape instant stop
// ---------------------------------------------------------------------------

#[test]
fn double_escape_within_window_stops() {
    let (mock, d) = running();
    vardoger_platform::InputInjector::inject(
        &mock,
        &InputEvent::Key {
            key: SHIFT,
            state: PressState::Down,
        },
    )
    .unwrap();
    mock.set_time(Timestamp::from_millis(10_000));
    mock.emit_physical(key_down(ESC));
    mock.set_time(Timestamp::from_millis(10_300));
    mock.emit_physical(key_down(ESC));
    d.process_pending();
    assert_eq!(d.state(), Stopped);
    let ts = d.transitions();
    let n = ts.len();
    assert_eq!(
        ts[n - 2].reason,
        Reason::PhysicalKey { key: ESC },
        "first press already pauses"
    );
    assert_eq!(ts[n - 1].reason, Reason::DoubleEscape);
    assert_eq!(ts[n - 1].from, PausedByHuman);
    assert_eq!(mock.held_keys(), Vec::<Key>::new());
}

#[test]
fn double_escape_window_is_inclusive_and_strict_beyond() {
    let (mock, d) = running();
    mock.set_time(Timestamp::from_millis(0));
    mock.emit_physical(key_down(ESC));
    mock.set_time(Timestamp::from_millis(500));
    mock.emit_physical(key_down(ESC));
    d.process_pending();
    assert_eq!(d.state(), Stopped, "exactly at the window counts");

    let (mock, d) = running();
    mock.set_time(Timestamp::from_millis(0));
    mock.emit_physical(key_down(ESC));
    mock.set_time(Timestamp::from_millis(501));
    mock.emit_physical(key_down(ESC));
    d.process_pending();
    assert_eq!(d.state(), PausedByHuman, "too slow: just a takeover");
}

#[test]
fn slow_escapes_do_not_chain_into_a_stop() {
    let (mock, d) = running();
    for i in 0..5 {
        mock.set_time(Timestamp::from_millis(i * 600));
        mock.emit_physical(key_down(ESC));
    }
    d.process_pending();
    assert_eq!(d.state(), PausedByHuman);
}

#[test]
fn double_escape_while_paused_stops() {
    let (mock, d) = running();
    mock.emit_physical(moved(50, 0));
    d.process_pending();
    assert_eq!(d.state(), PausedByHuman);
    mock.advance(Duration::from_secs(10));
    mock.emit_physical(key_down(ESC));
    mock.advance(Duration::from_millis(100));
    mock.emit_physical(key_down(ESC));
    d.process_pending();
    assert_eq!(d.state(), Stopped);
}

#[test]
fn double_escape_mid_action_interrupts_it() {
    let (mock, d) = running();
    mock.schedule_input(
        Trigger::AtTime(Timestamp::from_millis(100)),
        InputOrigin::Physical,
        key_down(ESC),
    );
    mock.schedule_input(
        Trigger::AtTime(Timestamp::from_millis(150)),
        InputOrigin::Physical,
        key_down(ESC),
    );
    let action = Action::Move {
        to: Point::new(400, 0),
        modifiers: vec![Modifier::Alt],
        duration_ms: 1_000,
    };
    assert!(matches!(
        d.execute(&action, RiskLevel::Safe),
        Err(DaemonError::Interrupted { .. })
    ));
    // The first Escape interrupted the action; the human's second press follows.
    assert_eq!(d.state(), PausedByHuman);
    assert_eq!(mock.held_keys(), Vec::<Key>::new());
    mock.set_time(Timestamp::from_millis(150));
    d.process_pending();
    assert_eq!(d.state(), Stopped);
}

#[test]
fn escape_without_a_session_does_nothing() {
    let (mock, d) = setup();
    mock.emit_physical(key_down(ESC));
    mock.emit_physical(key_down(ESC));
    d.process_pending();
    assert_eq!(d.state(), Idle);
    assert_eq!(d.transitions().len(), 0);
}

#[test]
fn escape_before_start_does_not_count_toward_a_double_escape() {
    let (mock, d) = setup();
    mock.set_time(Timestamp::from_millis(0));
    mock.emit_physical(key_down(ESC));
    d.start().unwrap();
    mock.set_time(Timestamp::from_millis(100));
    mock.emit_physical(key_down(ESC));
    d.process_pending();
    assert_eq!(
        d.state(),
        PausedByHuman,
        "only one Escape happened during the session"
    );
}

// ---------------------------------------------------------------------------
// Construction and the live event pump
// ---------------------------------------------------------------------------

#[test]
fn daemon_refuses_to_exist_without_input_monitoring() {
    let mock = MockBackend::new();
    mock.fail_next(
        MockOp::MonitorSubscribe,
        PlatformError::PermissionDenied("input monitoring".into()),
    );
    let err = Daemon::new(Box::new(mock), config()).unwrap_err();
    assert!(matches!(
        err,
        DaemonError::Platform(PlatformError::PermissionDenied(_))
    ));
}

#[test]
fn pump_thread_handles_takeover_asynchronously() {
    let mock = MockBackend::new();
    let d = Arc::new(Daemon::new(Box::new(mock.clone()), config()).unwrap());
    let pump = d.spawn_pump().expect("pump");
    assert!(d.spawn_pump().is_none(), "only one pump");
    d.start().unwrap();
    vardoger_platform::InputInjector::inject(
        &mock,
        &InputEvent::Key {
            key: SHIFT,
            state: PressState::Down,
        },
    )
    .unwrap();
    mock.emit_physical(moved(100, 0));
    let state = d.wait_until(Duration::from_secs(2), |s| s == PausedByHuman);
    assert_eq!(state, PausedByHuman);
    assert_eq!(mock.held_keys(), Vec::<Key>::new());
    drop(d);
    pump.join().unwrap(); // exits once the daemon is gone
}

#[test]
fn history_is_bounded_but_sequence_keeps_counting() {
    let (mock, d) = running();
    for _ in 0..200 {
        mock.emit_physical(key_down(Key::Char('a')));
        d.process_pending();
        d.resume().unwrap();
    }
    let ts = d.transitions();
    assert_eq!(ts.len(), 256);
    assert_eq!(
        ts.last().unwrap().seq,
        400,
        "1 start + 200 x (pause, resume)"
    );
}
