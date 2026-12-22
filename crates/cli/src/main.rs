//! `vardoger`: command-line entry point.

mod bench;
mod doctor;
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
}

#[derive(Debug, Subcommand)]
enum SelftestTarget {
    /// Circle the pointer with Shift held; you move the mouse; report pause latency
    /// and any keys left held.
    Takeover(selftest::TakeoverArgs),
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
    }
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
