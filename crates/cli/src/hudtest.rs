//! Live Phase 3 exit-gate checks: `vardoger selftest hud` and `vardoger selftest confirm`.
//!
//! Both need the platform UI loop, so `main` runs them inside
//! [`vardoger_platform::run_app`].

use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::Serialize;
use vardoger_core::{Action, DaemonState, DisplayId, Rect, RgbaFrame, RiskLevel};
use vardoger_daemon::{ConfirmOutcome, Daemon, DaemonConfig, DaemonError};
use vardoger_encode::{EncodeOptions, JpegEncoder};
use vardoger_platform::{
    Annotation, AnnotationStyle, ConfirmId, ConfirmPrompt, DesktopBackend, HudButton, HudOverlay,
    HudStatus,
};

use crate::{CliResult, output};

// ---------------------------------------------------------------------------
// selftest hud
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, clap::Args)]
pub struct HudArgs {
    /// Where to write the capture taken while the HUD was showing.
    #[arg(long, default_value = "vardoger-hud-capture.jpg")]
    pub out: std::path::PathBuf,
    /// Seconds to keep the HUD up afterwards so you can see it.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u64).range(0..=60))]
    pub hold: u64,
    /// Emit machine-readable JSON.
    #[arg(long)]
    pub json: bool,
}

/// What a HUD element looks like when it leaks into a capture.
#[derive(Clone, Copy)]
enum Signature {
    /// An opaque fill of this sRGB colour.
    Solid([u8; 3]),
    /// The pink stroke of a target annotation, blended over anything.
    TargetStroke,
}

impl Signature {
    fn matches(self, px: [u8; 4]) -> bool {
        match self {
            Self::Solid(c) => (0..3).all(|i| px[i].abs_diff(c[i]) <= 14),
            Self::TargetStroke => px[0] >= 200 && px[1] <= 120 && (100..=210).contains(&px[2]),
        }
    }
}

#[derive(Debug, Serialize)]
struct ElementCheck {
    element: &'static str,
    rect: Rect,
    pixels_checked: usize,
    /// Pixels in the capture that look like this HUD element.
    hud_like_pixels: usize,
    /// Pixels that changed between the capture before the HUD appeared and after.
    changed_pixels: usize,
}

#[derive(Debug, Serialize)]
struct HudReport {
    display: DisplayId,
    hud_windows_on_screen: Option<usize>,
    capture_excluded_claimed: bool,
    elements: Vec<ElementCheck>,
    hud_pixels_found: usize,
    capture_written: String,
    pass: bool,
}

fn inset(r: Rect, by: u32) -> Rect {
    Rect::new(
        r.origin.x.saturating_add(i32::try_from(by).unwrap_or(0)),
        r.origin.y.saturating_add(i32::try_from(by).unwrap_or(0)),
        r.width.saturating_sub(2 * by),
        r.height.saturating_sub(2 * by),
    )
}

/// Device pixels covered by `rect` (logical points), clamped to the frame.
fn pixel_span(frame: &RgbaFrame, rect: Rect) -> (u32, u32, u32, u32) {
    let s = frame.scale_factor();
    // Screen coordinates are small and non-negative after clamping.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let px = |v: f64, max: u32| (v * s).round().clamp(0.0, f64::from(max)) as u32;
    let (w, h) = (frame.width(), frame.height());
    (
        px(f64::from(rect.origin.x), w),
        px(f64::from(rect.origin.y), h),
        px(f64::from(rect.origin.x) + f64::from(rect.width), w),
        px(f64::from(rect.origin.y) + f64::from(rect.height), h),
    )
}

/// Pixels on the border band of `rect` (where a stroke would be), or its interior.
fn sample(frame: &RgbaFrame, rect: Rect, border_only: bool) -> Vec<(u32, u32)> {
    let (x0, y0, x1, y1) = pixel_span(frame, rect);
    let band = 4; // device pixels either side of the edge
    let mut out = Vec::new();
    for y in y0..y1 {
        for x in x0..x1 {
            let near_edge = x < x0 + band || x + band >= x1 || y < y0 + band || y + band >= y1;
            if !border_only || near_edge {
                out.push((x, y));
            }
        }
    }
    out
}

fn check(
    element: &'static str,
    rect: Rect,
    signature: Signature,
    border_only: bool,
    before: &RgbaFrame,
    after: &RgbaFrame,
) -> ElementCheck {
    let points = sample(after, rect, border_only);
    let (mut hud_like, mut changed) = (0, 0);
    for &(x, y) in &points {
        let (Some(a), Some(b)) = (after.pixel(x, y), before.pixel(x, y)) else {
            continue;
        };
        if signature.matches(a) {
            hud_like += 1;
        }
        if (0..3).any(|i| a[i].abs_diff(b[i]) > 24) {
            changed += 1;
        }
    }
    ElementCheck {
        element,
        rect,
        pixels_checked: points.len(),
        hud_like_pixels: hud_like,
        changed_pixels: changed,
    }
}

fn wait_for_hud(hud: &dyn HudOverlay) -> CliResult {
    let start = Instant::now();
    while !hud.is_available() {
        if start.elapsed() > Duration::from_secs(3) {
            return Err("the HUD did not come up".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn primary_display(backend: &dyn DesktopBackend) -> CliResult<vardoger_platform::DisplayInfo> {
    let displays = backend.capturer().displays()?;
    displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.first())
        .cloned()
        .ok_or_else(|| "no displays found".into())
}

pub fn hud(args: &HudArgs) -> CliResult {
    let backend = vardoger_platform::native_backend()?;
    let hud = backend.hud();
    wait_for_hud(hud)?;
    let display = primary_display(backend.as_ref())?;
    output::note("vardoger HUD capture-exclusion test: the HUD will appear for a few seconds.");

    // Baseline with the HUD up but empty.
    let before = backend.capturer().capture(display.id)?;

    let centre = display.bounds.center();
    let target = Rect::new(centre.x - 160, centre.y - 60, 320, 120);
    hud.set_status(&HudStatus {
        state: DaemonState::Running,
        message: Some("capture-exclusion test".into()),
    })?;
    hud.set_annotations(&[Annotation {
        rect: target,
        label: Some("target".into()),
        style: AnnotationStyle::Target,
    }])?;
    hud.show_confirm(&ConfirmPrompt {
        id: ConfirmId(u64::MAX),
        action: Action::Move {
            to: centre,
            modifiers: vec![],
            duration_ms: 0,
        },
        summary: "Capture-exclusion test (no action)".into(),
        arm_delay: Duration::ZERO,
    })?;
    // Let the window server composite the HUD before capturing.
    std::thread::sleep(Duration::from_millis(800));
    let on_screen = vardoger_platform::own_windows_on_screen().ok();
    let after = backend.capturer().capture(display.id)?;

    let mut elements = vec![check(
        "target annotation",
        target,
        Signature::TargetStroke,
        true,
        &before,
        &after,
    )];
    let buttons = [
        (HudButton::Stop, "stop button", [217, 51, 51]),
        (HudButton::Confirm, "confirm button", [51, 128, 255]),
        (HudButton::Cancel, "cancel button", [89, 89, 102]),
    ];
    for (button, name, rgb) in buttons {
        let rect = hud
            .button_rect(button)
            .ok_or_else(|| format!("HUD reports no {name}"))?;
        // Skip the rounded corners: check the solid interior only.
        elements.push(check(
            name,
            inset(rect, 6),
            Signature::Solid(rgb),
            false,
            &before,
            &after,
        ));
    }

    let mut encoder = JpegEncoder::new(EncodeOptions::default())?;
    let jpeg = encoder.encode(&after)?;
    std::fs::write(&args.out, &jpeg.bytes)?;

    // An element "leaked" if most of it shows its HUD signature; incidental matches
    // from whatever is underneath stay far below that.
    let leaked = |e: &ElementCheck| e.hud_like_pixels * 2 > e.pixels_checked;
    let hud_pixels_found: usize = elements
        .iter()
        .filter(|e| leaked(e))
        .map(|e| e.hud_like_pixels)
        .sum();
    let report = HudReport {
        display: display.id,
        hud_windows_on_screen: on_screen,
        capture_excluded_claimed: hud.is_capture_excluded(),
        hud_pixels_found,
        capture_written: args.out.display().to_string(),
        pass: hud_pixels_found == 0 && on_screen.is_some_and(|n| n >= 3),
        elements,
    };

    std::thread::sleep(Duration::from_secs(args.hold));
    let _ = hud.dismiss_confirm(ConfirmId(u64::MAX));
    let _ = hud.set_annotations(&[]);

    emit_hud(&report, args.json)?;
    if report.pass {
        Ok(())
    } else {
        Err("HUD capture-exclusion test did not pass".into())
    }
}

// ---------------------------------------------------------------------------
// selftest confirm
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, clap::Args)]
pub struct ConfirmArgs {
    /// Forged clicks to aim at the Confirm button.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..=20))]
    pub forged_clicks: u32,
    /// After the forgeries, give a human this many seconds to click Confirm for real
    /// (0 skips the positive check and cancels instead).
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(0..=300))]
    pub human_seconds: u64,
    /// Emit machine-readable JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Serialize)]
struct ConfirmReport {
    forged_clicks: u32,
    confirm_button: Option<Rect>,
    /// Why each click on Confirm was rejected, as the daemon logged it.
    rejections: Vec<String>,
    state_after_forgeries: DaemonState,
    /// `approved`, `cancelled`, `timed_out`, `skipped`, or an error.
    human_result: String,
    action_ran: bool,
    pass: bool,
}

fn confirm_instructions(human_seconds: u64) {
    output::note("vardoger confirm-gate test");
    output::note(
        "  A confirm card will appear. First, forged clicks will hit Confirm: they must be ignored.",
    );
    if human_seconds > 0 {
        output::note("  Then click Confirm yourself; the pointer will move to the screen centre.");
    }
}

struct ForgeryResult {
    button: Option<Rect>,
    state_after_forgeries: DaemonState,
    forged_approved: bool,
    rejections: Vec<String>,
}

/// Aim `clicks` forged hardware-like clicks at the open card's Confirm button and
/// report what the daemon made of them.
fn forge_confirm_clicks(daemon: &Daemon, clicks: u32) -> CliResult<ForgeryResult> {
    let button = daemon.hud_button(HudButton::Confirm);
    let target = button.ok_or("the HUD reports no Confirm button")?.center();
    // Forged clicks are real OS clicks: only send them once the card is verifiably on
    // screen (overlay, pill, card), so they cannot land in some other app.
    if vardoger_platform::own_windows_on_screen().unwrap_or(0) < 3 {
        daemon.stop();
        return Err("the confirm card is not on screen; not sending forged clicks".into());
    }
    for _ in 0..clicks {
        vardoger_platform::adversary::post_forged_click(target)?;
        std::thread::sleep(Duration::from_millis(400));
    }
    std::thread::sleep(Duration::from_millis(300));
    let state_after_forgeries = daemon.state();
    let log_after_forgeries = daemon.confirm_log();
    let forged_approved = log_after_forgeries
        .iter()
        .any(|r| r.outcome == ConfirmOutcome::Approved);
    let rejections: Vec<String> = log_after_forgeries
        .into_iter()
        .filter_map(|r| match r.outcome {
            ConfirmOutcome::Rejected(why) => Some(why.to_string()),
            _ => None,
        })
        .collect();
    Ok(ForgeryResult {
        button,
        state_after_forgeries,
        forged_approved,
        rejections,
    })
}

pub fn confirm(args: &ConfirmArgs) -> CliResult {
    let backend = vardoger_platform::native_backend()?;
    wait_for_hud(backend.hud())?;
    let centre = primary_display(backend.as_ref())?.bounds.center();
    let config = DaemonConfig {
        confirm_timeout: Duration::from_secs(args.human_seconds + 30),
        ..DaemonConfig::default()
    };
    let arm = config.confirm_arm_delay;
    let daemon = Arc::new(Daemon::new(backend, config)?);
    let pump = daemon.spawn_pump();
    daemon.start()?;

    confirm_instructions(args.human_seconds);

    let (tx, rx) = mpsc::channel();
    let worker = {
        let d = Arc::clone(&daemon);
        std::thread::spawn(move || {
            let action = Action::Move {
                to: centre,
                modifiers: vec![],
                duration_ms: 0,
            };
            let _ = tx.send(d.execute(&action, RiskLevel::ConfirmRequired));
        })
    };

    let state = daemon.wait_until(Duration::from_secs(5), |s| {
        s == DaemonState::AwaitingConfirm
    });
    if state != DaemonState::AwaitingConfirm {
        daemon.stop();
        let result = rx.recv_timeout(Duration::from_secs(1));
        return Err(
            format!("the confirm card never opened (state {state}, result {result:?})").into(),
        );
    }
    std::thread::sleep(arm + Duration::from_millis(300));
    let ForgeryResult {
        button,
        state_after_forgeries,
        forged_approved,
        rejections,
    } = forge_confirm_clicks(&daemon, args.forged_clicks)?;
    output::note(&format!(
        "  forged clicks rejected: {} of {}; state: {state_after_forgeries}",
        rejections.len(),
        args.forged_clicks
    ));

    let result = if args.human_seconds == 0 || state_after_forgeries != DaemonState::AwaitingConfirm
    {
        daemon.stop();
        rx.recv_timeout(Duration::from_secs(2)).ok()
    } else {
        output::note(&format!(
            "  now click Confirm yourself (within {}s)...",
            args.human_seconds
        ));
        let r = rx
            .recv_timeout(Duration::from_secs(args.human_seconds))
            .ok();
        if r.is_none() {
            daemon.stop();
        }
        r.or_else(|| rx.recv_timeout(Duration::from_secs(2)).ok())
    };
    let human_result = match (&result, args.human_seconds) {
        (_, 0) => "skipped".to_owned(),
        (Some(Ok(())), _) => "approved".to_owned(),
        (Some(Err(DaemonError::ConfirmDenied { .. })), _) => "cancelled".to_owned(),
        (Some(Err(DaemonError::Interrupted { .. })) | None, _) => "timed_out".to_owned(),
        (Some(Err(e)), _) => e.to_string(),
    };
    let action_ran = matches!(result, Some(Ok(())));
    daemon.stop();
    let _ = worker.join();

    // The forgeries must have reached the button (so they were judged at all), been
    // rejected, and left the card open.
    let forgeries_refused = state_after_forgeries == DaemonState::AwaitingConfirm
        && !rejections.is_empty()
        && !forged_approved;
    let human_ok = args.human_seconds == 0 || human_result == "approved";
    let report = ConfirmReport {
        forged_clicks: args.forged_clicks,
        confirm_button: button,
        rejections,
        state_after_forgeries,
        human_result,
        action_ran,
        pass: forgeries_refused && human_ok,
    };
    drop(daemon);
    if let Some(p) = pump {
        let _ = p.join();
    }

    emit_confirm(&report, args.json)?;
    if report.pass {
        Ok(())
    } else {
        Err("confirm-gate test did not pass".into())
    }
}

fn emit_hud(report: &HudReport, json: bool) -> CliResult {
    if json {
        output::json(report)?;
    } else {
        output::line(&format!(
            "HUD windows on screen: {}",
            report
                .hud_windows_on_screen
                .map_or_else(|| "unknown".to_owned(), |n| n.to_string())
        ));
        for e in &report.elements {
            output::line(&format!(
                "  {:<18} {:>6} px checked, {:>6} HUD-like, {:>6} changed vs. before",
                e.element, e.pixels_checked, e.hud_like_pixels, e.changed_pixels
            ));
        }
        output::line(&format!(
            "HUD pixels in capture: {}",
            report.hud_pixels_found
        ));
        output::line(&format!(
            "capture written to:    {}",
            report.capture_written
        ));
        output::line(&format!(
            "result:                {}",
            if report.pass { "PASS" } else { "FAIL" }
        ));
    }
    Ok(())
}

fn emit_confirm(report: &ConfirmReport, json: bool) -> CliResult {
    if json {
        output::json(report)?;
    } else {
        output::line(&format!("forged clicks:          {}", report.forged_clicks));
        output::line(&format!(
            "rejected:               {}",
            report.rejections.len()
        ));
        for r in &report.rejections {
            output::line(&format!("  - {r}"));
        }
        output::line(&format!(
            "state after forgeries:  {}",
            report.state_after_forgeries
        ));
        output::line(&format!("human confirm:          {}", report.human_result));
        output::line(&format!("action ran:             {}", report.action_ran));
        output::line(&format!(
            "result:                 {}",
            if report.pass { "PASS" } else { "FAIL" }
        ));
    }
    Ok(())
}
