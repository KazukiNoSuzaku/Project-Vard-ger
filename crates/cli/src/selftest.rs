//! `vardoger selftest takeover`: the live Phase 2 exit-gate check.
//!
//! Drives the pointer around a circle with Shift held while the human is asked to
//! grab the mouse, then reports how long the daemon took to pause and whether any
//! key was left held.

use std::f64::consts::TAU;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use vardoger_core::{Action, DaemonState, Modifier, Point, RiskLevel};
use vardoger_daemon::{Daemon, DaemonConfig, DaemonError, Reason, Transition};
use vardoger_platform::mock::{MockBackend, Trigger};
use vardoger_platform::{DesktopBackend, InputOrigin, PhysicalEventKind};

use crate::{BackendChoice, CliResult, output};

/// Phase 2 target: physical input to completed pause.
const TARGET_LATENCY_MS: f64 = 20.0;
/// Segments per lap of the circle.
const SEGMENTS: u32 = 24;

#[derive(Debug, clap::Args)]
pub struct TakeoverArgs {
    /// Give up if no takeover happens within this many seconds.
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u64).range(1..=300))]
    pub seconds: u64,
    /// Seconds of countdown before the pointer starts moving.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u64).range(0..=30))]
    pub countdown: u64,
    /// Circle radius, in points.
    #[arg(long, default_value_t = 150, value_parser = clap::value_parser!(u32).range(10..=2000))]
    pub radius: u32,
    /// Duration of one smooth move segment, in milliseconds.
    #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u32).range(16..=2000))]
    pub segment_ms: u32,
    /// Emit machine-readable JSON (instructions still go to stderr).
    #[arg(long)]
    pub json: bool,
    #[arg(long, value_enum, default_value_t = BackendChoice::Native, hide = true)]
    pub backend: BackendChoice,
}

#[derive(Debug, Serialize)]
struct TakeoverReport {
    backend: &'static str,
    /// How the loop ended: `takeover`, `double_escape`, `timeout`, or `error`.
    outcome: &'static str,
    /// What triggered the pause, e.g. `physical_pointer (14 px)`.
    trigger: Option<String>,
    latency_ms: Option<f64>,
    target_latency_ms: f64,
    moves_completed: u32,
    /// Keys vardoger's injector still believes are held, after a settle.
    held_keys: Vec<String>,
    /// Modifiers the OS reports down for the whole session (includes your own
    /// fingers), or `null` if the backend cannot tell.
    os_modifiers: Option<Vec<String>>,
    release_error: Option<String>,
    error: Option<String>,
    pass: bool,
}

pub fn takeover(args: &TakeoverArgs) -> CliResult {
    let (backend, centre): (Box<dyn DesktopBackend>, Point) = match args.backend {
        BackendChoice::Native => {
            let b = vardoger_platform::native_backend()?;
            let c = primary_centre(b.as_ref())?;
            (b, c)
        }
        BackendChoice::Mock => {
            let mock = MockBackend::new();
            // A human grabs the mouse a few segments in.
            mock.schedule_input(
                Trigger::AfterInjects(40),
                InputOrigin::Physical,
                PhysicalEventKind::PointerMoved {
                    to: Point::new(0, 0),
                    dx: 25,
                    dy: -10,
                },
            );
            let c = primary_centre(&mock)?;
            (Box::new(mock), c)
        }
    };

    let daemon = Arc::new(Daemon::new(backend, DaemonConfig::default())?);
    // Live input arrives on its own thread and needs the pump to be handled promptly.
    // Mock time only moves with the daemon's own steps, which already drain pending
    // input before each one, so a pump would only make the mock latency racy.
    let pump = match args.backend {
        BackendChoice::Native => daemon.spawn_pump(),
        BackendChoice::Mock => None,
    };

    instructions(args);
    countdown(args.countdown);

    daemon.start()?;
    let started = Instant::now();
    let deadline = Duration::from_secs(args.seconds);
    let mut moves_completed = 0u32;
    let mut error = None;
    let radius = f64::from(args.radius);

    loop {
        if started.elapsed() >= deadline {
            break;
        }
        let angle = TAU * f64::from(moves_completed % SEGMENTS + 1) / f64::from(SEGMENTS);
        let action = Action::Move {
            to: on_circle(centre, radius, angle),
            modifiers: vec![Modifier::Shift],
            duration_ms: args.segment_ms,
        };
        match daemon.execute(&action, RiskLevel::Safe) {
            Ok(()) => moves_completed += 1,
            Err(DaemonError::Interrupted { .. }) => break,
            Err(e) => {
                error = Some(e.to_string());
                break;
            }
        }
    }

    // Let the OS settle (and a second Escape arrive) before inspecting.
    std::thread::sleep(Duration::from_millis(150));
    daemon.process_pending();
    let transitions = daemon.transitions();
    let final_state = daemon.state();
    let held_keys = daemon.held_keys().iter().map(ToString::to_string).collect();
    let os_modifiers = daemon
        .os_modifier_state()
        .map(|m| m.iter().map(ToString::to_string).collect());

    let pause = transitions
        .iter()
        .find(|t| t.to == DaemonState::PausedByHuman);
    let outcome = if error.is_some() {
        "error"
    } else if pause.is_some() {
        "takeover"
    } else if final_state == DaemonState::Stopped {
        "double_escape"
    } else {
        "timeout"
    };
    daemon.stop();

    let report = build_report(
        daemon.backend_name(),
        outcome,
        pause,
        moves_completed,
        held_keys,
        os_modifiers,
        error,
    );
    drop(daemon);
    if let Some(pump) = pump {
        let _ = pump.join();
    }
    emit(&report, args.json)?;
    if report.pass {
        Ok(())
    } else {
        Err("takeover self-test did not pass".into())
    }
}

fn build_report(
    backend: &'static str,
    outcome: &'static str,
    pause: Option<&Transition>,
    moves_completed: u32,
    held_keys: Vec<String>,
    os_modifiers: Option<Vec<String>>,
    error: Option<String>,
) -> TakeoverReport {
    let latency_ms = pause
        .and_then(Transition::latency)
        .map(|d| d.as_secs_f64() * 1000.0);
    let pointer_triggered = matches!(
        pause.map(|t| &t.reason),
        Some(Reason::PhysicalPointer { .. })
    );
    let shift_clear = os_modifiers
        .as_ref()
        .is_none_or(|m: &Vec<String>| !m.iter().any(|s| s == "shift"));
    let release_error = pause.and_then(|t| t.release_error.as_ref().map(ToString::to_string));
    let pass = error.is_none()
        && pointer_triggered
        && latency_ms.is_some_and(|ms| ms < TARGET_LATENCY_MS)
        && held_keys.is_empty()
        && shift_clear
        && release_error.is_none();
    TakeoverReport {
        backend,
        outcome,
        trigger: pause.map(|t| describe(&t.reason)),
        latency_ms,
        target_latency_ms: TARGET_LATENCY_MS,
        moves_completed,
        held_keys,
        os_modifiers,
        release_error,
        error,
        pass,
    }
}

fn describe(reason: &Reason) -> String {
    match reason {
        Reason::PhysicalPointer { distance } => format!("physical_pointer ({distance} px)"),
        Reason::PhysicalKey { key } => format!("physical_key ({key})"),
        Reason::PhysicalButton { button } => format!("physical_button ({button:?})"),
        Reason::PhysicalScroll => "physical_scroll".into(),
        other => format!("{other:?}"),
    }
}

fn primary_centre(backend: &dyn DesktopBackend) -> CliResult<Point> {
    let displays = backend.capturer().displays()?;
    let d = displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.first())
        .ok_or("no displays found")?;
    let half = |n: u32| i32::try_from(n / 2).unwrap_or(i32::MAX);
    Ok(Point::new(
        d.bounds.origin.x.saturating_add(half(d.bounds.width)),
        d.bounds.origin.y.saturating_add(half(d.bounds.height)),
    ))
}

fn on_circle(centre: Point, radius: f64, angle: f64) -> Point {
    // Radius is at most 2000, so both offsets fit comfortably in i32.
    #[allow(clippy::cast_possible_truncation)]
    let offset = |v: f64| v.round() as i32;
    Point::new(
        centre.x.saturating_add(offset(radius * angle.cos())),
        centre.y.saturating_add(offset(radius * angle.sin())),
    )
}

fn instructions(args: &TakeoverArgs) {
    output::note("vardoger takeover self-test");
    output::note(&format!(
        "  The pointer will circle the centre of your main display with Shift held, for up to {}s.",
        args.seconds
    ));
    output::note(
        "  Grab and move your mouse/trackpad at any point: automation must pause at once.",
    );
    output::note("  Press Escape twice quickly to abort.");
}

fn countdown(seconds: u64) {
    for n in (1..=seconds).rev() {
        output::note(&format!("  starting in {n}..."));
        std::thread::sleep(Duration::from_secs(1));
    }
    if seconds > 0 {
        output::note("  go: move the mouse now.");
    }
}

fn emit(r: &TakeoverReport, json: bool) -> CliResult {
    if json {
        return output::json(r);
    }
    output::line(&format!("outcome:        {}", r.outcome));
    output::line(&format!(
        "trigger:        {}",
        r.trigger.as_deref().unwrap_or("none")
    ));
    output::line(&format!(
        "pause latency:  {} (target < {:.0} ms)",
        r.latency_ms
            .map_or_else(|| "n/a".to_owned(), |ms| format!("{ms:.2} ms")),
        r.target_latency_ms
    ));
    output::line(&format!("moves done:     {}", r.moves_completed));
    output::line(&format!("held keys:      {:?}", r.held_keys));
    output::line(&format!(
        "os modifiers:   {}",
        r.os_modifiers
            .as_ref()
            .map_or_else(|| "unknown".to_owned(), |m| format!("{m:?}"))
    ));
    if let Some(e) = &r.release_error {
        output::line(&format!("release error:  {e}"));
    }
    if let Some(e) = &r.error {
        output::line(&format!("error:          {e}"));
    }
    output::line(&format!(
        "result:         {}",
        if r.pass { "PASS" } else { "FAIL" }
    ));
    Ok(())
}
