//! Environment report for `vardoger doctor`.

use serde::Serialize;

use crate::DisplayInfo;

/// Whether the OS has granted a permission to this process (or its responsible app,
/// e.g. the terminal it runs in).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionStatus {
    Granted,
    Denied,
    /// The OS could not tell, or has not asked the user yet.
    Unknown,
    /// This OS has no such permission.
    NotApplicable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Permissions {
    /// Needed to capture the screen.
    pub screen_recording: PermissionStatus,
    /// Needed to inject input (Phase 2).
    pub accessibility: PermissionStatus,
    /// Needed to observe physical input for takeover (Phase 2).
    pub input_monitoring: PermissionStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OsInfo {
    /// `std::env::consts::OS`, e.g. `"macos"`.
    pub family: &'static str,
    /// Marketing version, e.g. `"15.4.1"`, if known.
    pub version: Option<String>,
    /// `std::env::consts::ARCH`, e.g. `"aarch64"`.
    pub arch: &'static str,
}

impl OsInfo {
    pub fn current(version: Option<String>) -> Self {
        Self {
            family: std::env::consts::OS,
            version,
            arch: std::env::consts::ARCH,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SystemReport {
    pub os: OsInfo,
    /// Native backend name (see [`crate::NATIVE_BACKEND`]).
    pub backend: &'static str,
    /// Capture technology in use, e.g. `"screencapturekit"`.
    pub capture_api: Option<&'static str>,
    pub displays: Vec<DisplayInfo>,
    pub permissions: Permissions,
    /// Problems found while gathering the report. Empty means healthy.
    pub issues: Vec<String>,
}

impl SystemReport {
    /// Report for a target with no native backend.
    pub fn unsupported() -> Self {
        Self {
            os: OsInfo::current(None),
            backend: crate::NATIVE_BACKEND,
            capture_api: None,
            displays: Vec::new(),
            permissions: Permissions {
                screen_recording: PermissionStatus::Unknown,
                accessibility: PermissionStatus::Unknown,
                input_monitoring: PermissionStatus::Unknown,
            },
            issues: vec![format!(
                "no native backend for {} yet",
                std::env::consts::OS
            )],
        }
    }
}
