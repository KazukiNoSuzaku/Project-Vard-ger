//! Contract tests for `MockBackend`, exercised through the `DesktopBackend` trait
//! object wherever possible so they double as checks on the trait surface.

use std::sync::Arc;
use std::time::Duration;

use vardoger_core::{
    Action, DaemonState, DisplayId, FrameSpec, Key, Modifier, MouseButton, Point, Rect, RgbaFrame,
    Timestamp, WindowId,
};
use vardoger_platform::mock::{InjectorCall, MockOp, Trigger};
use vardoger_platform::{
    Annotation, AnnotationStyle, ConfirmId, ConfirmPrompt, DesktopBackend, DisplayInfo,
    HudEventKind, HudStatus, InputEvent, InputOrigin, MockBackend, OriginVerification,
    PhysicalEventKind, PlatformError, PressState, ScreenCapturer,
};

fn backend() -> (MockBackend, Box<dyn DesktopBackend>) {
    let mock = MockBackend::new();
    (mock.clone(), Box::new(mock))
}

fn key(k: Key, state: PressState) -> InputEvent {
    InputEvent::Key { key: k, state }
}

const CTRL: Key = Key::Modifier(Modifier::Ctrl);
const SHIFT: Key = Key::Modifier(Modifier::Shift);

// ---- capture ----

#[test]
fn reports_displays_with_pixel_size() {
    let (_, b) = backend();
    let displays = b.capturer().displays().unwrap();
    assert_eq!(displays.len(), 1);
    assert_eq!(displays[0].pixel_size(), (1280, 800));
    assert!(displays[0].is_primary);
}

#[test]
fn capture_produces_deterministic_pattern() {
    let (mock, b) = backend();
    mock.set_time(Timestamp::from_millis(42));
    let f1 = b.capturer().capture(DisplayId(1)).unwrap();
    let f2 = b.capturer().capture(DisplayId(1)).unwrap();
    assert_eq!((f1.width(), f1.height()), (1280, 800));
    assert!((f1.scale_factor() - 2.0).abs() < f64::EPSILON);
    assert_eq!(f1.captured_at(), Timestamp::from_millis(42));
    assert_eq!(f1.pixel(3, 5), Some([3, 5, 1, 255]));
    assert_eq!(f2.pixel(3, 5), Some([3, 5, 2, 255]));
    assert_eq!(mock.capture_count(), 2);
}

#[test]
fn scripted_frames_are_shared_not_copied() {
    let (mock, b) = backend();
    let pixels: Arc<[u8]> = vec![9u8; 2 * 2 * 4].into();
    let frame = Arc::new(
        RgbaFrame::new(
            FrameSpec::packed(2, 2, 1.0, DisplayId(1), Timestamp::ZERO),
            pixels,
        )
        .unwrap(),
    );
    mock.push_frame(Arc::clone(&frame));
    let got = b.capturer().capture(DisplayId(1)).unwrap();
    assert!(Arc::ptr_eq(&got, &frame));
    // Queue drained: next capture falls back to the generated pattern.
    assert_eq!(b.capturer().capture(DisplayId(1)).unwrap().width(), 1280);
}

#[test]
fn capture_unknown_display_fails() {
    let (_, b) = backend();
    assert_eq!(
        b.capturer().capture(DisplayId(99)).unwrap_err(),
        PlatformError::UnknownDisplay(DisplayId(99))
    );
}

#[test]
fn multi_display_layout() {
    let mock = MockBackend::with_displays(vec![
        DisplayInfo {
            id: DisplayId(1),
            name: "A".into(),
            bounds: Rect::new(0, 0, 100, 50),
            scale_factor: 1.0,
            is_primary: true,
        },
        DisplayInfo {
            id: DisplayId(2),
            name: "B".into(),
            bounds: Rect::new(-150, 0, 150, 100),
            scale_factor: 1.5,
            is_primary: false,
        },
    ]);
    let frame = mock.capture(DisplayId(2)).unwrap();
    assert_eq!((frame.width(), frame.height()), (225, 150));
    assert_eq!(frame.display(), DisplayId(2));
}

#[test]
fn injected_failures_are_one_shot_and_ordered() {
    let (mock, b) = backend();
    mock.fail_next(
        MockOp::Capture,
        PlatformError::PermissionDenied("screen recording".into()),
    );
    mock.fail_next(
        MockOp::Capture,
        PlatformError::Backend {
            backend: "mock",
            message: "second".into(),
        },
    );
    assert!(matches!(
        b.capturer().capture(DisplayId(1)),
        Err(PlatformError::PermissionDenied(_))
    ));
    assert!(matches!(
        b.capturer().capture(DisplayId(1)),
        Err(PlatformError::Backend { .. })
    ));
    assert!(b.capturer().capture(DisplayId(1)).is_ok());
    assert_eq!(mock.capture_count(), 1, "failed captures are not counted");
}

// ---- injection ----

#[test]
fn tracks_pointer_and_held_state() {
    let (mock, b) = backend();
    let inj = b.injector();
    inj.inject(&InputEvent::PointerMove {
        to: Point::new(10, 20),
    })
    .unwrap();
    inj.inject(&InputEvent::Button {
        button: MouseButton::Left,
        state: PressState::Down,
    })
    .unwrap();
    inj.inject(&key(CTRL, PressState::Down)).unwrap();
    inj.inject(&key(CTRL, PressState::Down)).unwrap(); // auto-repeat: still held once
    assert_eq!(mock.pointer(), Point::new(10, 20));
    assert_eq!(mock.held_buttons(), vec![MouseButton::Left]);
    assert_eq!(mock.held_keys(), vec![CTRL]);

    inj.inject(&InputEvent::Button {
        button: MouseButton::Left,
        state: PressState::Up,
    })
    .unwrap();
    inj.inject(&key(CTRL, PressState::Up)).unwrap();
    assert_eq!(mock.held_buttons(), Vec::<MouseButton>::new());
    assert_eq!(mock.held_keys(), Vec::<Key>::new());
}

#[test]
fn release_all_releases_in_reverse_press_order() {
    let (mock, b) = backend();
    let inj = b.injector();
    for k in [CTRL, SHIFT, Key::Char('t')] {
        inj.inject(&key(k, PressState::Down)).unwrap();
    }
    inj.inject(&InputEvent::Button {
        button: MouseButton::Right,
        state: PressState::Down,
    })
    .unwrap();
    mock.clear_calls();

    inj.release_all().unwrap();
    assert_eq!(mock.held_keys(), Vec::<Key>::new());
    assert_eq!(mock.held_buttons(), Vec::<MouseButton>::new());
    assert_eq!(
        mock.calls(),
        vec![
            InjectorCall::ReleaseAll,
            InjectorCall::Inject(key(Key::Char('t'), PressState::Up)),
            InjectorCall::Inject(key(SHIFT, PressState::Up)),
            InjectorCall::Inject(key(CTRL, PressState::Up)),
            InjectorCall::Inject(InputEvent::Button {
                button: MouseButton::Right,
                state: PressState::Up
            }),
        ]
    );

    // Idempotent.
    inj.release_all().unwrap();
    assert_eq!(mock.calls().last(), Some(&InjectorCall::ReleaseAll));
}

#[test]
fn failed_release_all_leaves_keys_held() {
    let (mock, b) = backend();
    b.injector().inject(&key(CTRL, PressState::Down)).unwrap();
    mock.fail_next(
        MockOp::ReleaseAll,
        PlatformError::Backend {
            backend: "mock",
            message: "stuck".into(),
        },
    );
    assert!(b.injector().release_all().is_err());
    assert_eq!(mock.held_keys(), vec![CTRL]);
    b.injector().release_all().unwrap();
    assert_eq!(mock.held_keys(), Vec::<Key>::new());
}

#[test]
fn failed_inject_has_no_effect() {
    let (mock, b) = backend();
    mock.fail_next(
        MockOp::Inject,
        PlatformError::PermissionDenied("accessibility".into()),
    );
    assert!(b.injector().inject(&key(CTRL, PressState::Down)).is_err());
    assert_eq!(mock.held_keys(), Vec::<Key>::new());
    assert_eq!(mock.calls(), Vec::<InjectorCall>::new());
}

#[test]
fn focus_window_by_id_only() {
    let (mock, b) = backend();
    b.injector().focus_window(WindowId(2)).unwrap();
    assert_eq!(mock.focused_window(), Some(WindowId(2)));
    assert_eq!(
        b.injector().focus_window(WindowId(77)).unwrap_err(),
        PlatformError::UnknownWindow(WindowId(77))
    );
    assert_eq!(mock.focused_window(), Some(WindowId(2)));

    mock.close_window(WindowId(2));
    assert_eq!(mock.focused_window(), None);
    mock.add_window(WindowId(77));
    b.injector().focus_window(WindowId(77)).unwrap();
    assert_eq!(
        mock.calls(),
        vec![
            InjectorCall::Focus(WindowId(2)),
            InjectorCall::Focus(WindowId(77))
        ]
    );
}

// ---- physical input monitor ----

#[test]
fn injected_events_echo_as_synthetic() {
    let (mock, b) = backend();
    let rx = b.monitor().subscribe().unwrap();
    mock.set_time(Timestamp::from_millis(5));
    b.injector()
        .inject(&InputEvent::PointerMove {
            to: Point::new(1, 1),
        })
        .unwrap();
    b.injector()
        .inject(&InputEvent::Text { text: "hi".into() })
        .unwrap();

    let events: Vec<_> = rx.try_iter().collect();
    assert_eq!(events.len(), 5); // move + 2 x (press, release)
    assert!(
        events
            .iter()
            .all(|e| e.origin == InputOrigin::Synthetic && e.at == Timestamp::from_millis(5))
    );
    assert_eq!(
        events[0].kind,
        PhysicalEventKind::PointerMoved {
            to: Point::new(1, 1),
            dx: 1,
            dy: 1
        }
    );
    assert_eq!(
        events[1].kind,
        PhysicalEventKind::KeyPressed {
            key: Key::Char('h')
        }
    );
}

#[test]
fn physical_events_are_tagged_physical_and_timestamped() {
    let (mock, b) = backend();
    let rx = b.monitor().subscribe().unwrap();
    mock.emit_physical(PhysicalEventKind::PointerMoved {
        to: Point::new(3, 4),
        dx: 3,
        dy: 4,
    });
    mock.advance(Duration::from_millis(120));
    mock.emit_physical(PhysicalEventKind::KeyPressed { key: Key::escape() });

    let events: Vec<_> = rx.try_iter().collect();
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|e| e.origin == InputOrigin::Physical));
    assert_eq!(
        events[1].at.saturating_since(events[0].at),
        Duration::from_millis(120)
    );
    assert_eq!(
        mock.pointer(),
        Point::new(3, 4),
        "physical pointer moves update shared pointer state"
    );
}

#[test]
fn origin_downgrades_to_unknown_when_unverifiable() {
    let (mock, b) = backend();
    mock.set_origin_verification(OriginVerification::Unavailable);
    assert_eq!(
        b.monitor().origin_verification(),
        OriginVerification::Unavailable
    );
    let rx = b.monitor().subscribe().unwrap();
    mock.emit_physical(PhysicalEventKind::KeyPressed { key: Key::escape() });
    b.injector().inject(&key(CTRL, PressState::Down)).unwrap();
    assert!(rx.try_iter().all(|e| e.origin == InputOrigin::Unknown));
}

#[test]
fn every_subscriber_gets_every_event_and_dropped_ones_are_pruned() {
    let (mock, b) = backend();
    let rx1 = b.monitor().subscribe().unwrap();
    let rx2 = b.monitor().subscribe().unwrap();
    drop(b.monitor().subscribe().unwrap());
    mock.emit_input(
        InputOrigin::Synthetic,
        PhysicalEventKind::Scrolled { dx: 0, dy: 1 },
    );
    assert_eq!(rx1.try_iter().count(), 1);
    assert_eq!(rx2.try_iter().count(), 1);
}

#[test]
fn monitor_subscribe_can_fail() {
    let (mock, b) = backend();
    mock.fail_next(
        MockOp::MonitorSubscribe,
        PlatformError::PermissionDenied("input monitoring".into()),
    );
    assert!(b.monitor().subscribe().is_err());
    assert!(b.monitor().subscribe().is_ok());
}

// ---- HUD ----

fn prompt(id: u64) -> ConfirmPrompt {
    ConfirmPrompt {
        id: ConfirmId(id),
        action: Action::Click {
            at: Point::new(1, 1),
            button: MouseButton::Left,
            modifiers: vec![],
        },
        summary: "Submit form".into(),
        arm_delay: std::time::Duration::ZERO,
    }
}

#[test]
fn hud_draw_calls_are_recorded() {
    let (mock, b) = backend();
    let hud = b.hud();
    assert!(hud.is_available());
    assert!(hud.is_capture_excluded());
    let status = HudStatus {
        state: DaemonState::Running,
        message: Some("working".into()),
    };
    hud.set_status(&status).unwrap();
    let ann = vec![Annotation {
        rect: Rect::new(1, 2, 3, 4),
        label: Some("OK".into()),
        style: AnnotationStyle::Target,
    }];
    hud.set_annotations(&ann).unwrap();
    assert_eq!(mock.hud_status(), Some(status));
    assert_eq!(mock.hud_annotations(), ann);
    hud.set_annotations(&[]).unwrap();
    assert_eq!(mock.hud_annotations(), Vec::<Annotation>::new());
}

#[test]
fn confirm_card_lifecycle() {
    let (mock, b) = backend();
    let hud = b.hud();
    hud.show_confirm(&prompt(1)).unwrap();
    assert_eq!(mock.hud_confirm().map(|p| p.id), Some(ConfirmId(1)));
    hud.dismiss_confirm(ConfirmId(2)).unwrap(); // stale id: no effect
    assert!(mock.hud_confirm().is_some());
    hud.dismiss_confirm(ConfirmId(1)).unwrap();
    assert!(mock.hud_confirm().is_none());
}

#[test]
fn hud_clicks_carry_origin() {
    let (mock, b) = backend();
    let rx = b.hud().subscribe().unwrap();
    b.hud().show_confirm(&prompt(7)).unwrap();
    assert!(mock.click_hud(
        InputOrigin::Synthetic,
        HudEventKind::ConfirmClicked { id: ConfirmId(7) }
    ));
    assert!(mock.click_hud(
        InputOrigin::Physical,
        HudEventKind::ConfirmClicked { id: ConfirmId(7) }
    ));
    let origins: Vec<_> = rx.try_iter().map(|e| e.origin).collect();
    assert_eq!(origins, vec![InputOrigin::Synthetic, InputOrigin::Physical]);
}

#[test]
fn hud_clicks_only_hit_the_card_that_is_shown() {
    let (mock, b) = backend();
    let rx = b.hud().subscribe().unwrap();
    assert!(
        !mock.click_hud(
            InputOrigin::Physical,
            HudEventKind::ConfirmClicked { id: ConfirmId(1) }
        ),
        "no card shown"
    );
    b.hud().show_confirm(&prompt(2)).unwrap();
    assert!(
        !mock.click_hud(
            InputOrigin::Physical,
            HudEventKind::ConfirmClicked { id: ConfirmId(1) }
        ),
        "stale id"
    );
    assert!(mock.click_hud(
        InputOrigin::Physical,
        HudEventKind::CancelClicked { id: ConfirmId(2) }
    ));
    assert!(mock.click_hud(InputOrigin::Physical, HudEventKind::StopClicked));
    assert_eq!(rx.try_iter().count(), 2);
}

#[test]
fn hud_click_origin_is_unknown_when_unverifiable() {
    let (mock, b) = backend();
    mock.set_origin_verification(OriginVerification::Unavailable);
    let rx = b.hud().subscribe().unwrap();
    b.hud().show_confirm(&prompt(3)).unwrap();
    assert!(mock.click_hud(
        InputOrigin::Physical,
        HudEventKind::ConfirmClicked { id: ConfirmId(3) }
    ));
    assert_eq!(rx.try_recv().unwrap().origin, InputOrigin::Unknown);
}

#[test]
fn unavailable_hud_fails_closed() {
    let (mock, b) = backend();
    b.hud().show_confirm(&prompt(1)).unwrap();
    mock.set_hud_available(false);
    let hud = b.hud();
    assert!(!hud.is_available());
    assert!(mock.hud_confirm().is_none(), "card disappears with the HUD");
    assert_eq!(
        hud.show_confirm(&prompt(2)).unwrap_err(),
        PlatformError::HudUnavailable
    );
    assert_eq!(
        hud.set_status(&HudStatus {
            state: DaemonState::Idle,
            message: None
        })
        .unwrap_err(),
        PlatformError::HudUnavailable
    );
    assert_eq!(hud.subscribe().unwrap_err(), PlatformError::HudUnavailable);
    assert!(!mock.click_hud(InputOrigin::Physical, HudEventKind::StopClicked));
}

#[test]
fn hud_draw_failure_is_reported() {
    let (mock, b) = backend();
    mock.fail_next(
        MockOp::HudDraw,
        PlatformError::Backend {
            backend: "mock",
            message: "compositor".into(),
        },
    );
    assert!(b.hud().show_confirm(&prompt(1)).is_err());
    assert!(mock.hud_confirm().is_none());
}

#[test]
fn capture_exclusion_flag_is_reported() {
    let (mock, b) = backend();
    mock.set_hud_capture_excluded(false);
    assert!(!b.hud().is_capture_excluded());
}

// ---- trait-object plumbing ----

#[test]
fn backend_is_object_safe_and_shareable_across_threads() {
    let backend: Arc<dyn DesktopBackend> = Arc::new(MockBackend::new());
    assert_eq!(backend.name(), "mock");
    let b2 = Arc::clone(&backend);
    std::thread::spawn(move || b2.capturer().capture(DisplayId(1)).map(|f| f.width()))
        .join()
        .unwrap()
        .map(|w| assert_eq!(w, 1280))
        .unwrap();
}

// ---- scheduled input, clock, and injector extras ----

#[test]
fn scheduled_input_fires_after_n_injects() {
    let (mock, b) = backend();
    let rx = b.monitor().subscribe().unwrap();
    mock.schedule_input(
        Trigger::AfterInjects(2),
        InputOrigin::Physical,
        PhysicalEventKind::KeyPressed { key: Key::escape() },
    );
    let physical = |rx: &std::sync::mpsc::Receiver<vardoger_platform::PhysicalEvent>| {
        rx.try_iter()
            .filter(|e| e.origin == InputOrigin::Physical)
            .count()
    };
    b.injector()
        .inject(&InputEvent::PointerMove {
            to: Point::new(1, 1),
        })
        .unwrap();
    assert_eq!(physical(&rx), 0);
    b.injector()
        .inject(&InputEvent::PointerMove {
            to: Point::new(2, 2),
        })
        .unwrap();
    assert_eq!(physical(&rx), 1);
    assert_eq!(mock.inject_count(), 2);
}

#[test]
fn scheduled_input_fires_when_clock_reaches_time_including_backend_sleep() {
    let (mock, b) = backend();
    let rx = b.monitor().subscribe().unwrap();
    mock.schedule_input(
        Trigger::AtTime(Timestamp::from_millis(100)),
        InputOrigin::Physical,
        PhysicalEventKind::PointerMoved {
            to: Point::new(50, 50),
            dx: 50,
            dy: 50,
        },
    );
    b.sleep(Duration::from_millis(99));
    assert_eq!(rx.try_iter().count(), 0);
    assert_eq!(b.now(), Timestamp::from_millis(99));
    b.sleep(Duration::from_millis(1));
    let e = rx.try_recv().unwrap();
    assert_eq!(e.at, Timestamp::from_millis(100));
    assert_eq!(mock.pointer(), Point::new(50, 50));
}

#[test]
fn injector_reports_pointer_held_keys_and_os_modifiers() {
    let (_, b) = backend();
    let inj = b.injector();
    inj.inject(&InputEvent::PointerMove {
        to: Point::new(7, 8),
    })
    .unwrap();
    inj.inject(&key(SHIFT, PressState::Down)).unwrap();
    inj.inject(&key(Key::Char('a'), PressState::Down)).unwrap();
    assert_eq!(inj.pointer_position().unwrap(), Point::new(7, 8));
    assert_eq!(inj.held_keys(), vec![SHIFT, Key::Char('a')]);
    assert_eq!(inj.os_modifier_state(), Some(vec![Modifier::Shift]));
    inj.release_all().unwrap();
    assert_eq!(inj.os_modifier_state(), Some(vec![]));
}
