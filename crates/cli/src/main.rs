//! `vardoger`: command-line entry point.

mod bench;
mod connect;
mod doctor;
mod hudtest;
mod mcp_cmd;
mod output;
mod selftest;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

pub type CliResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Parser)]
#[command(
    name = "vardoger",
    version,
    about = "Local computer-use agent with a hardware-level human override"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Report OS, displays, DPI scaling, and permissions.
    Doctor {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
        /// Show the OS prompts for missing permissions, adding this terminal/IDE to the
        /// relevant System Settings lists.
        #[arg(long)]
        request_permissions: bool,
    },
    /// Measure pipeline performance.
    Bench {
        #[command(subcommand)]
        target: BenchTarget,
    },
    /// Live checks that need a human at the keyboard.
    Selftest {
        #[command(subcommand)]
        target: SelftestTarget,
    },
    /// Serve the desktop tools to a coding agent over stdio MCP.
    Mcp(mcp_cmd::McpArgs),
    /// Register `vardoger mcp` with a coding agent.
    Connect {
        #[command(subcommand)]
        target: ConnectTarget,
    },
}

#[derive(Debug, Subcommand)]
enum ConnectTarget {
    /// Add vardoger to Claude Code's MCP servers (keeps all existing servers and env).
    ClaudeCode(connect::ClaudeCodeArgs),
}

#[derive(Debug, Subcommand)]
enum SelftestTarget {
    /// Circle the pointer with Shift held; you move the mouse; report pause latency
    /// and any keys left held.
    Takeover(selftest::TakeoverArgs),
    /// Show the HUD, capture the screen, and verify no HUD pixels are in the capture.
    Hud(hudtest::HudArgs),
    /// Open a confirm card, aim forged clicks at Confirm (must be rejected), then let
    /// you approve it with a real click.
    Confirm(hudtest::ConfirmArgs),
}

#[derive(Debug, Subcommand)]
enum BenchTarget {
    /// Capture + downscale + JPEG-encode N frames and report p50/p95 latency.
    Capture(BenchCaptureArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BackendChoice {
    Native,
    /// Deterministic in-memory backend (for tests).
    Mock,
}

#[derive(Debug, clap::Args)]
pub struct BenchCaptureArgs {
    /// Number of measured frames (a warm-up capture is taken first and excluded).
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=10_000))]
    pub frames: u32,
    /// Display id to capture (see `vardoger doctor`). Defaults to the primary display.
    #[arg(long)]
    pub display: Option<u32>,
    /// Where to write the last encoded frame.
    #[arg(long, default_value = "vardoger-bench.jpg")]
    pub out: PathBuf,
    /// Longest edge of the encoded image, in pixels.
    #[arg(long)]
    pub max_edge: Option<u32>,
    /// JPEG quality, 1-100.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
    pub quality: Option<u8>,
    /// Emit machine-readable JSON.
    #[arg(long)]
    pub json: bool,
    #[arg(long, value_enum, default_value_t = BackendChoice::Native, hide = true)]
    pub backend: BackendChoice,
}

fn run(cli: Cli) -> CliResult {
    match cli.command {
        Command::Doctor {
            json,
            request_permissions,
        } => doctor::run(json, request_permissions),
        Command::Bench {
            target: BenchTarget::Capture(args),
        } => bench::capture(&args),
        Command::Selftest {
            target: SelftestTarget::Takeover(args),
        } => selftest::takeover(&args),
        Command::Selftest {
            target: SelftestTarget::Hud(args),
        } => with_ui(move || hudtest::hud(&args)),
        Command::Selftest {
            target: SelftestTarget::Confirm(args),
        } => with_ui(move || hudtest::confirm(&args)),
        Command::Mcp(args) if args.backend == BackendChoice::Mock => mcp_cmd::serve(&args),
        Command::Mcp(args) => with_ui(move || mcp_cmd::serve(&args)),
        Command::Connect {
            target: ConnectTarget::ClaudeCode(args),
        } => connect::claude_code(&args),
    }
}

/// Run `work` with the platform UI loop on the main thread (the HUD needs it).
fn with_ui(work: impl FnOnce() -> CliResult + Send + 'static) -> CliResult {
    // Errors cross threads as strings: `Box<dyn Error>` is not `Send`.
    vardoger_platform::run_app(move || work().map_err(|e| e.to_string()))?.map_err(Into::into)
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            output::error(&e.to_string());
            ExitCode::FAILURE
        }
    }
}
