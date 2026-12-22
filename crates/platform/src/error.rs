use thiserror::Error;
use vardoger_core::{DisplayId, FrameError, WindowId};

#[derive(Debug, Clone, PartialEq, Error)]
pub enum PlatformError {
    /// The OS denied a permission (screen recording, accessibility, input monitoring).
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("unknown display {0}")]
    UnknownDisplay(DisplayId),
    #[error("unknown window {0}")]
    UnknownWindow(WindowId),
    #[error("HUD overlay is unavailable")]
    HudUnavailable,
    #[error("not supported by the {backend} backend: {what}")]
    Unsupported { backend: &'static str, what: String },
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("{backend} backend error: {message}")]
    Backend {
        backend: &'static str,
        message: String,
    },
}
