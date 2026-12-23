//! Stdio MCP server: exposes the desktop to coding agents (Claude Code, Cursor, Codex)
//! as six tools, every one of which goes through the safety [`Daemon`].
//!
//! - `desktop_observe`: HUD-free screenshot plus display and window metadata.
//! - `desktop_act`: one typed [`vardoger_core::Action`], executed by the daemon.
//! - `overlay_annotate`: temporary boxes and labels on the HUD.
//! - `session_status`, `session_resume`, `session_stop`.
//!
//! **stdout belongs to JSON-RPC.** Nothing in this crate prints; diagnostics go
//! through `tracing`, which the binary routes to stderr. Messages are newline-delimited
//! JSON, one per line, as the MCP stdio transport specifies.
//!
//! Safety lives in the daemon, not here: this crate cannot inject input, cannot
//! approve a confirm card (nothing in the daemon's API can), and reports
//! `PausedByHuman` / `AwaitingConfirm` / `Stopped` back to the agent as plain tool
//! results so it stops and waits for the human instead of retrying.
//!
//! [`Daemon`]: vardoger_daemon::Daemon

mod coords;
pub mod jsonrpc;
mod schema;
mod tools;

pub use jsonrpc::{PROTOCOL_VERSIONS, serve};
pub use tools::{Tools, ToolsConfig};
