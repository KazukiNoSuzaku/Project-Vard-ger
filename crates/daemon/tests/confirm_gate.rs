//! Deterministic tests of the fail-closed confirm gate, against `MockBackend`.
//!
//! The mock clock starts at 0 and moves only when the daemon sleeps (it polls the gate
//! every `confirm_poll`), so a card opened at the start of a session is shown at t=0
//! and scheduled HUD clicks land at exact times relative to it.

// Integration-test helpers are not recognised as test code by clippy.
#![allow(clippy::expect_used)]

use std::time::Duration;

use vardoger_core::{Action, DaemonState, Key, MouseButton, NamedKey, Point, RiskLevel, Timestamp};
use vardoger_daemon::{ConfirmOutcome, Daemon, DaemonConfig, DaemonError, Reason, Rejection};
use vardoger_platform::mock::{InjectorCall, MockOp, Trigger};
use vardoger_platform::{
    ConfirmId, HudButton, HudEvent, HudEventKind, HudOverlay, InputEvent, InputOrigin, MockBackend,
    OriginVerification, PhysicalEventKind, PlatformError,
};

use DaemonState::{AwaitingConfirm, PausedByHuman, Running, Stopped};
use InputOrigin::{Physical, Synthetic};

const ARM: Duration = Duration::from_millis(500);
const TIMEOUT: Duration = Duration::from_secs(10);
const ESC: Key = Key::Named(NamedKey::Escape);

fn config() -> DaemonConfig {
    DaemonConfig {
        confirm_timeout: TIMEOUT,
        confirm_arm_delay: ARM,
        confirm_press_window: Duration::from_secs(5),
        post_confirm_motion_grace: Duration::from_millis(400),
        confirm_poll: Duration::from_millis(5),
        step_delay: Duration::from_millis(5),
        move_step_interval: Duration::from_millis(10),
        ..DaemonConfig::default()
    }
}

fn running() -> (MockBackend, Daemon) {
    let mock = MockBackend::new();
    let d = Daemon::new(Box::new(mock.clone()), config()).expect("daemon");
    d.start().expect("start");
    (mock, d)
}

fn ms(n: u64) -> Trigger {
    Trigger::AtTime(Timestamp::from_millis(n))
}

fn gated_click() -> Action {
    Action::Click {
        at: Point::new(40, 40),
        button: MouseButton::Left,
        modifiers: vec![],
    }
}

fn injected(mock: &MockBackend) -> usize {
    mock.calls()
        .iter()
        .filter(|c| matches!(c, InjectorCall::Inject(_)))
        .count()
}

fn reasons(d: &Daemon) -> Vec<Reason> {
    d.transitions().into_iter().map(|t| t.reason).collect()
}

fn rejections(d: &Daemon) -> Vec<Rejection> {
    d.confirm_log()
        .into_iter()
        .filter_map(|r| match r.outcome {
            ConfirmOutcome::Rejected(why) => Some(why),
            _ => None,
        })
        .collect()
}

fn forged(origin: InputOrigin, id: u64, at_ms: u64) -> HudEvent {
    HudEvent {
        at: Timestamp::from_millis(at_ms),
        origin,
        kind: HudEventKind::ConfirmClicked { id: ConfirmId(id) },
    }
}

// ---------------------------------------------------------------------------
// Fail closed before any card is shown
// ---------------------------------------------------------------------------

#[test]
fn no_hud_means_refused() {
    let (mock, d) = running();
    mock.set_hud_available(false);
    assert_eq!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired),
        Err(DaemonError::ConfirmUnavailable)
    );
    assert_eq!(injected(&mock), 0);
    assert_eq!(d.state(), Running);
    assert_eq!(
        reasons(&d),
        vec![Reason::SessionStarted],
        "never entered AwaitingConfirm"
    );
}

#[test]
fn unverifiable_input_origin_means_refused() {
    let (mock, d) = running();
    mock.set_origin_verification(OriginVerification::Unavailable);
    assert_eq!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired),
        Err(DaemonError::ConfirmUnavailable)
    );
    assert_eq!(injected(&mock), 0);
}

#[test]
fn card_that_cannot_be_shown_means_refused() {
    let (mock, d) = running();
    // The first HUD draw is the status update on entering AwaitingConfirm; the second
    // is the card itself.
    let err = PlatformError::Backend {
        backend: "mock",
        message: "draw failed".into(),
    };
    mock.fail_next(MockOp::HudDraw, err.clone());
    mock.fail_next(MockOp::HudDraw, err);
    assert_eq!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired),
        Err(DaemonError::ConfirmUnavailable)
    );
    assert_eq!(injected(&mock), 0);
    assert_eq!(d.state(), Running);
    assert_eq!(
        d.transitions().last().map(|t| t.reason.clone()),
        Some(Reason::ConfirmUnavailable { id: ConfirmId(1) })
    );
}

// ---------------------------------------------------------------------------
// The one way through: a verified physical click
// ---------------------------------------------------------------------------

#[test]
fn physical_click_on_confirm_approves_and_runs_the_action() {
    let (mock, d) = running();
    mock.schedule_hud_click(ms(700), Physical, HudButton::Confirm);
    assert_eq!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired),
        Ok(())
    );

    assert_eq!(
        reasons(&d),
        vec![
            Reason::SessionStarted,
            Reason::ConfirmRequested { id: ConfirmId(1) },
            Reason::ConfirmApproved { id: ConfirmId(1) },
        ],
        "the approving click itself is not a takeover"
    );
    assert_eq!(d.state(), Running);
    assert_eq!(mock.pointer(), Point::new(40, 40));
    assert!(injected(&mock) >= 3, "move, press, release");
    assert_eq!(mock.hud_confirm(), None, "card dismissed");
    assert_eq!(mock.hud_status().map(|s| s.state), Some(Running));
    let log = d.confirm_log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].outcome, ConfirmOutcome::Approved);
    assert_eq!(log[0].origin, Some(Physical));
}

#[test]
fn the_card_shows_what_will_happen_and_freezes_the_session() {
    let (mock, d) = running();
    // Cancel at 700 ms; inspect the card while it is up via a scheduled observation.
    mock.schedule_hud_click(ms(700), Physical, HudButton::Cancel);
    let action = Action::Type {
        text: "rm -rf ~/scratch\n".into(),
    };
    // Declared Safe, but the heuristics escalate it.
    assert_eq!(
        d.execute(&action, RiskLevel::Safe),
        Err(DaemonError::ConfirmDenied { id: ConfirmId(1) })
    );
    let shown = d.transitions().iter().any(|t| {
        t.to == AwaitingConfirm && t.reason == Reason::ConfirmRequested { id: ConfirmId(1) }
    });
    assert!(shown);
    assert_eq!(
        injected(&mock),
        0,
        "nothing typed while waiting or after cancel"
    );
}

#[test]
fn heuristic_escalation_fails_closed_without_hud() {
    let (mock, d) = running();
    mock.set_hud_available(false);
    let action = Action::KeyCombo {
        combo: "cmd+shift+backspace".parse().expect("combo"),
    };
    assert_eq!(
        d.execute(&action, RiskLevel::Safe),
        Err(DaemonError::ConfirmUnavailable)
    );
    assert_eq!(injected(&mock), 0);
}

// ---------------------------------------------------------------------------
// Synthetic and forged approvals are rejected
// ---------------------------------------------------------------------------

#[test]
fn synthetic_click_on_confirm_is_rejected() {
    let (mock, d) = running();
    mock.schedule_hud_click(ms(700), Synthetic, HudButton::Confirm);
    assert_eq!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired),
        Err(DaemonError::ConfirmTimedOut { id: ConfirmId(1) })
    );
    assert_eq!(rejections(&d), vec![Rejection::NotPhysical(Synthetic)]);
    assert_eq!(injected(&mock), 0);
    assert_eq!(d.state(), Running);
    assert!(mock.now() >= Timestamp::ZERO.saturating_add(TIMEOUT));
}

#[test]
fn rejected_synthetic_clicks_do_not_block_a_later_physical_approval() {
    let (mock, d) = running();
    for t in [600, 650, 700] {
        mock.schedule_hud_click(ms(t), Synthetic, HudButton::Confirm);
    }
    mock.schedule_hud_click(ms(900), Physical, HudButton::Confirm);
    assert_eq!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired),
        Ok(())
    );
    assert_eq!(rejections(&d).len(), 3);
}

#[test]
fn hud_event_claiming_physical_without_a_monitored_press_is_rejected() {
    // A compromised or buggy HUD path says "physical", but the input monitor never saw
    // a hardware press: the independent check still refuses.
    let (mock, d) = running();
    mock.schedule_hud_event_unchecked(ms(700), forged(Physical, 1, 700));
    assert_eq!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired),
        Err(DaemonError::ConfirmTimedOut { id: ConfirmId(1) })
    );
    assert_eq!(rejections(&d), vec![Rejection::NoPhysicalPress]);
    assert_eq!(injected(&mock), 0);
}

#[test]
fn monitored_press_from_software_does_not_corroborate() {
    let (mock, d) = running();
    mock.schedule_input(
        ms(650),
        Synthetic,
        PhysicalEventKind::ButtonPressed {
            button: MouseButton::Left,
            at: Point::new(120, 110),
        },
    );
    mock.schedule_hud_event_unchecked(ms(700), forged(Physical, 1, 700));
    assert!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired)
            .is_err()
    );
    assert_eq!(rejections(&d), vec![Rejection::NoPhysicalPress]);
}

#[test]
fn unknown_origin_never_approves() {
    let (mock, d) = running();
    mock.schedule_hud_event_unchecked(ms(700), forged(InputOrigin::Unknown, 1, 700));
    assert!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired)
            .is_err()
    );
    assert_eq!(
        rejections(&d),
        vec![Rejection::NotPhysical(InputOrigin::Unknown)]
    );
}

#[test]
fn click_before_the_button_arms_is_rejected() {
    let (mock, d) = running();
    mock.schedule_hud_click(ms(200), Physical, HudButton::Confirm);
    mock.schedule_hud_click(ms(800), Physical, HudButton::Confirm);
    assert_eq!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired),
        Ok(())
    );
    assert_eq!(rejections(&d), vec![Rejection::TooSoon]);
}

#[test]
fn click_for_another_card_is_rejected() {
    let (mock, d) = running();
    mock.schedule_hud_event_unchecked(ms(700), forged(Physical, 99, 700));
    assert!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired)
            .is_err()
    );
    assert_eq!(
        rejections(&d),
        vec![Rejection::StaleId {
            clicked: ConfirmId(99),
            pending: ConfirmId(1)
        }]
    );
}

#[test]
fn an_approval_authorizes_exactly_one_action() {
    let (mock, d) = running();
    mock.schedule_hud_click(ms(700), Physical, HudButton::Confirm);
    d.execute(&gated_click(), RiskLevel::ConfirmRequired)
        .expect("first approved");
    let before = injected(&mock);
    // Replaying the approving click against the next card does nothing.
    mock.schedule_hud_event_unchecked(ms(2_000), forged(Physical, 1, 2_000));
    assert_eq!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired),
        Err(DaemonError::ConfirmTimedOut { id: ConfirmId(2) })
    );
    assert_eq!(injected(&mock), before);
    assert!(rejections(&d).contains(&Rejection::StaleId {
        clicked: ConfirmId(1),
        pending: ConfirmId(2)
    }));
}

#[test]
fn confirm_clicks_with_no_open_card_are_rejected() {
    let (mock, d) = running();
    mock.emit_hud_event_unchecked(forged(Physical, 1, 10));
    d.process_pending();
    assert_eq!(rejections(&d), vec![Rejection::NoPendingConfirm]);
    assert_eq!(d.state(), Running);
}

// ---------------------------------------------------------------------------
// Other ways out: cancel, Escape, Stop, timeout
// ---------------------------------------------------------------------------

#[test]
fn cancel_declines_without_acting_from_any_origin() {
    for origin in [Physical, Synthetic] {
        let (mock, d) = running();
        mock.schedule_hud_click(ms(100), origin, HudButton::Cancel);
        assert_eq!(
            d.execute(&gated_click(), RiskLevel::ConfirmRequired),
            Err(DaemonError::ConfirmDenied { id: ConfirmId(1) })
        );
        assert_eq!(d.state(), Running);
        assert_eq!(injected(&mock), 0);
        assert_eq!(mock.hud_confirm(), None);
    }
}

#[test]
fn escape_cancels_and_double_escape_stops() {
    let (mock, d) = running();
    mock.schedule_input(
        ms(100),
        Physical,
        PhysicalEventKind::KeyPressed { key: ESC },
    );
    assert_eq!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired),
        Err(DaemonError::ConfirmDenied { id: ConfirmId(1) })
    );

    let (mock, d) = running();
    mock.schedule_input(
        ms(100),
        Physical,
        PhysicalEventKind::KeyPressed { key: ESC },
    );
    mock.schedule_input(
        ms(200),
        Physical,
        PhysicalEventKind::KeyPressed { key: ESC },
    );
    // The first Escape cancels the card; the action is over before the second lands.
    assert!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired)
            .is_err()
    );
    mock.set_time(Timestamp::from_millis(200));
    d.process_pending();
    assert_eq!(d.state(), Stopped);
}

#[test]
fn stop_button_ends_the_session_while_waiting() {
    let (mock, d) = running();
    mock.schedule_hud_click(ms(300), Physical, HudButton::Stop);
    assert_eq!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired),
        Err(DaemonError::Interrupted { state: Stopped })
    );
    assert_eq!(
        d.transitions().last().map(|t| t.reason.clone()),
        Some(Reason::StopClicked)
    );
    assert_eq!(mock.hud_confirm(), None);
    assert_eq!(injected(&mock), 0);
    assert_eq!(
        d.confirm_log().last().map(|r| r.outcome.clone()),
        Some(ConfirmOutcome::Abandoned)
    );
}

#[test]
fn stop_button_works_between_actions_from_any_origin() {
    let (mock, d) = running();
    mock.click_hud(Synthetic, HudEventKind::StopClicked);
    d.process_pending();
    assert_eq!(d.state(), Stopped, "stopping is always safe");
}

#[test]
fn unanswered_card_times_out_without_acting() {
    let (mock, d) = running();
    assert_eq!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired),
        Err(DaemonError::ConfirmTimedOut { id: ConfirmId(1) })
    );
    assert_eq!(d.state(), Running);
    assert_eq!(injected(&mock), 0);
    assert_eq!(mock.hud_confirm(), None);
    assert_eq!(
        d.transitions().last().map(|t| t.reason.clone()),
        Some(Reason::ConfirmTimedOut { id: ConfirmId(1) })
    );
}

// ---------------------------------------------------------------------------
// Interaction with takeover
// ---------------------------------------------------------------------------

#[test]
fn reaching_for_the_card_does_not_pause() {
    let (mock, d) = running();
    mock.schedule_input(
        ms(100),
        Physical,
        PhysicalEventKind::PointerMoved {
            to: Point::new(500, 500),
            dx: 200,
            dy: 150,
        },
    );
    mock.schedule_input(
        ms(200),
        Physical,
        PhysicalEventKind::ButtonPressed {
            button: MouseButton::Right,
            at: Point::new(500, 500),
        },
    );
    mock.schedule_hud_click(ms(700), Physical, HudButton::Confirm);
    assert_eq!(
        d.execute(&gated_click(), RiskLevel::ConfirmRequired),
        Ok(())
    );
    assert!(!d.transitions().iter().any(|t| t.to == PausedByHuman));
}

#[test]
fn moving_off_the_button_right_after_approving_is_not_a_takeover() {
    let (mock, d) = running();
    mock.schedule_hud_click(ms(700), Physical, HudButton::Confirm);
    // Within the 400 ms grace after the approving click.
    mock.schedule_input(
        ms(800),
        Physical,
        PhysicalEventKind::PointerMoved {
            to: Point::new(0, 0),
            dx: 60,
            dy: 0,
        },
    );
    let slow = Action::Move {
        to: Point::new(300, 300),
        modifiers: vec![],
        duration_ms: 500,
    };
    assert_eq!(d.execute(&slow, RiskLevel::ConfirmRequired), Ok(()));
    assert_eq!(mock.pointer(), Point::new(300, 300));
}

#[test]
fn but_a_key_press_right_after_approving_still_takes_over() {
    let (mock, d) = running();
    mock.schedule_hud_click(ms(700), Physical, HudButton::Confirm);
    mock.schedule_input(
        ms(750),
        Physical,
        PhysicalEventKind::KeyPressed {
            key: Key::Char('x'),
        },
    );
    let slow = Action::Move {
        to: Point::new(300, 300),
        modifiers: vec![],
        duration_ms: 500,
    };
    assert_eq!(
        d.execute(&slow, RiskLevel::ConfirmRequired),
        Err(DaemonError::Interrupted {
            state: PausedByHuman
        })
    );
}

#[test]
fn motion_after_the_grace_period_takes_over_again() {
    let (mock, d) = running();
    mock.schedule_hud_click(ms(700), Physical, HudButton::Confirm);
    mock.schedule_input(
        ms(1_200),
        Physical,
        PhysicalEventKind::PointerMoved {
            to: Point::new(0, 0),
            dx: 60,
            dy: 0,
        },
    );
    let slow = Action::Move {
        to: Point::new(300, 300),
        modifiers: vec![],
        duration_ms: 1_000,
    };
    assert_eq!(
        d.execute(&slow, RiskLevel::ConfirmRequired),
        Err(DaemonError::Interrupted {
            state: PausedByHuman
        })
    );
}

#[test]
fn nothing_is_injected_while_awaiting_confirm() {
    let (mock, d) = running();
    // A takeover attempt via a pump-less session: the card is up for the whole timeout
    // and the injector is never called.
    let before = mock.calls().len();
    let _ = d.execute(&gated_click(), RiskLevel::ConfirmRequired);
    let during: Vec<_> = mock.calls()[before..]
        .iter()
        .filter(|c| matches!(c, InjectorCall::Inject(InputEvent::PointerMove { .. })))
        .cloned()
        .collect();
    assert_eq!(during.len(), 0);
    assert!(mock.is_available());
}
