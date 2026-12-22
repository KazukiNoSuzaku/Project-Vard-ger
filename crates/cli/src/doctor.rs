//! `vardoger doctor`.

use serde::Serialize;
use vardoger_platform::{PermissionStatus, SystemReport};

use crate::{CliResult, output};

#[derive(Serialize)]
struct DoctorOutput {
    vardoger_version: &'static str,
    #[serde(flatten)]
    report: SystemReport,
}

fn status(s: PermissionStatus) -> &'static str {
    match s {
        PermissionStatus::Granted => "granted",
        PermissionStatus::Denied => "DENIED",
        PermissionStatus::Unknown => "unknown",
        PermissionStatus::NotApplicable => "n/a",
    }
}

pub fn run(json: bool, request_permissions: bool) -> CliResult {
    if request_permissions {
        vardoger_platform::request_permissions();
    }
    let report = vardoger_platform::system_report();
    if json {
        return output::json(&DoctorOutput {
            vardoger_version: env!("CARGO_PKG_VERSION"),
            report,
        });
    }

    let os = &report.os;
    output::line(&format!("vardoger {}", env!("CARGO_PKG_VERSION")));
    output::line(&format!(
        "os:       {} {} ({})",
        os.family,
        os.version.as_deref().unwrap_or("unknown version"),
        os.arch
    ));
    output::line(&format!(
        "backend:  {} / {}",
        report.backend,
        report.capture_api.unwrap_or("none")
    ));
    output::line("displays:");
    for d in &report.displays {
        let (pw, ph) = d.pixel_size();
        output::line(&format!(
            "  [{}] {}{}: {}x{} pt at ({}, {}), scale {:.2}x -> {}x{} px",
            d.id.0,
            d.name,
            if d.is_primary { " (primary)" } else { "" },
            d.bounds.width,
            d.bounds.height,
            d.bounds.origin.x,
            d.bounds.origin.y,
            d.scale_factor,
            pw,
            ph
        ));
    }
    let p = &report.permissions;
    output::line("permissions:");
    output::line(&format!(
        "  screen recording: {}",
        status(p.screen_recording)
    ));
    output::line(&format!("  accessibility:    {}", status(p.accessibility)));
    output::line(&format!(
        "  input monitoring: {}",
        status(p.input_monitoring)
    ));
    if !report.issues.is_empty() {
        output::line("issues:");
        for issue in &report.issues {
            output::line(&format!("  - {issue}"));
        }
    }
    Ok(())
}
