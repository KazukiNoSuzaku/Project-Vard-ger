//! Core contracts shared by every Vardøger crate.
//!
//! This crate is OS-agnostic and has no I/O beyond parsing config text. It defines:
//! - [`RgbaFrame`]: a captured screen frame whose pixels live in a shared `Arc<[u8]>`.
//! - [`Action`]: the typed set of things the agent may do to the desktop.
//! - [`RiskLevel`]: whether an action may run directly or must pass the local confirm gate.
//! - [`DaemonState`]: the states of the single-writer safety daemon.
//! - [`Config`]: TOML configuration.

pub mod action;
pub mod config;
pub mod frame;
pub mod geometry;
pub mod risk;
pub mod state;
pub mod time;

pub use action::{
    Action, ActionError, Key, KeyCombo, KeyParseError, Modifier, MouseButton, NamedKey,
};
pub use config::{CaptureConfig, Config, ConfigError, HudConfig, SafetyConfig};
pub use frame::{FrameError, FrameSpec, RgbaFrame};
pub use geometry::{DisplayId, Point, Rect, WindowId};
pub use risk::{RiskLevel, classify as classify_risk, destructive_reason};
pub use state::DaemonState;
pub use time::Timestamp;
