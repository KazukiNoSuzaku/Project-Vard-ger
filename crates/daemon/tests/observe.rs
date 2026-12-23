//! Read-only daemon surface used by the MCP server: observation, annotations, and
//! status accessors. None of it may inject input or change state.

// Clippy's test exemptions cover `#[test]` fns but not helpers in integration tests.
#![allow(clippy::unwrap_used)]

use vardoger_core::{DaemonState, DisplayId, Key, Rect, WindowId};
use vardoger_daemon::{Daemon, DaemonConfig, Reason};
use vardoger_platform::mock::MockOp;
use vardoger_platform::{
    Annotation, AnnotationStyle, InputOrigin, MockBackend, PhysicalEventKind, PlatformError,
};

fn daemon(mock: &MockBackend) -> Daemon {
    Daemon::new(Box::new(mock.clone()), DaemonConfig::default()).unwrap()
}

#[test]
fn observation_works_in_every_state_and_injects_nothing() {
    let mock = MockBackend::new();
    let d = daemon(&mock);
    let check = |d: &Daemon| {
        assert_eq!(d.displays().unwrap().len(), 1);
        let frame = d.capture(DisplayId(1)).unwrap();
        assert_eq!((frame.width(), frame.height()), (1280, 800));
        assert_eq!(d.windows().unwrap().len(), 3);
    };
    check(&d); // idle
    d.start().unwrap();
    check(&d); // running
    mock.emit_physical(PhysicalEventKind::KeyPressed {
        key: Key::Char('a'),
    });
    d.process_pending();
    assert_eq!(d.state(), DaemonState::PausedByHuman);
    check(&d);
    d.stop();
    check(&d);
    assert_eq!(mock.inject_count(), 0);
}

#[test]
fn observation_errors_are_reported_not_swallowed() {
    let mock = MockBackend::new();
    let d = daemon(&mock);
    mock.fail_next(
        MockOp::Capture,
        PlatformError::PermissionDenied("screen recording".into()),
    );
    assert!(d.capture(DisplayId(1)).is_err());
    assert!(d.capture(DisplayId(9)).is_err(), "unknown display");
    mock.fail_next(MockOp::Windows, PlatformError::HudUnavailable);
    assert!(d.windows().is_err());
}

#[test]
fn windows_list_the_focused_window_first() {
    let mock = MockBackend::new();
    let d = daemon(&mock);
    assert!(d.windows().unwrap().iter().all(|w| !w.focused));
    d.start().unwrap();
    d.execute(
        &vardoger_core::Action::FocusWindow {
            window: WindowId(3),
        },
        vardoger_core::RiskLevel::Safe,
    )
    .unwrap();
    let ws = d.windows().unwrap();
    assert_eq!(ws[0].id, WindowId(3));
    assert!(ws[0].focused);
    assert_eq!(ws.iter().filter(|w| w.focused).count(), 1);
}

#[test]
fn annotate_draws_on_the_hud_without_touching_state() {
    let mock = MockBackend::new();
    let d = daemon(&mock);
    let a = Annotation {
        rect: Rect::new(1, 2, 3, 4),
        label: Some("x".into()),
        style: AnnotationStyle::Box,
    };
    d.annotate(std::slice::from_ref(&a)).unwrap();
    assert_eq!(mock.hud_annotations(), vec![a]);
    d.annotate(&[]).unwrap();
    assert_eq!(mock.hud_annotations().len(), 0);
    assert_eq!(d.state(), DaemonState::Idle);
    assert_eq!(d.transitions().len(), 0);
    mock.set_hud_available(false);
    assert!(d.annotate(&[]).is_err());
}

#[test]
fn status_accessors_track_the_last_transition() {
    let mock = MockBackend::new();
    let d = daemon(&mock);
    assert!(d.last_transition().is_none());
    assert_eq!(d.pending_confirm(), None);
    assert!(d.hud_available());
    d.start().unwrap();
    assert_eq!(d.last_transition().unwrap().reason, Reason::SessionStarted);
    mock.emit_input(
        InputOrigin::Physical,
        PhysicalEventKind::Scrolled { dx: 0, dy: 3 },
    );
    d.process_pending();
    let t = d.last_transition().unwrap();
    assert_eq!(t.reason, Reason::PhysicalScroll);
    assert!(t.reason.is_human());
    d.resume().unwrap();
    d.stop();
    let t = d.last_transition().unwrap();
    assert_eq!(t.reason, Reason::StopRequested);
    assert!(!t.reason.is_human(), "a caller's stop is not the human's");
}

#[test]
fn only_human_causes_count_as_human() {
    use vardoger_platform::ConfirmId;
    let id = ConfirmId(1);
    let human = [
        Reason::PhysicalPointer { distance: 9 },
        Reason::PhysicalKey {
            key: Key::Char('a'),
        },
        Reason::PhysicalButton {
            button: vardoger_core::MouseButton::Left,
        },
        Reason::PhysicalScroll,
        Reason::DoubleEscape,
        Reason::StopClicked,
        Reason::ConfirmApproved { id },
        Reason::ConfirmCancelled { id },
    ];
    let not_human = [
        Reason::SessionStarted,
        Reason::Resumed,
        Reason::StopRequested,
        Reason::ConfirmRequested { id },
        Reason::ConfirmTimedOut { id },
        Reason::ConfirmUnavailable { id },
    ];
    assert!(human.iter().all(Reason::is_human));
    assert!(!not_human.iter().any(Reason::is_human));
}
