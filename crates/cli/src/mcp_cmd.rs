//! `vardoger mcp`: serve the desktop tools over stdio MCP.
//!
//! stdout carries JSON-RPC only. Logs go to stderr through `tracing` (level from
//! `VARDOGER_LOG`, default `info`).

use std::sync::Arc;

use vardoger_daemon::{Daemon, DaemonConfig};
use vardoger_mcp::{Tools, ToolsConfig};

use crate::{BackendChoice, CliResult};

#[derive(Debug, Clone, clap::Args)]
pub struct McpArgs {
    #[arg(long, value_enum, default_value_t = BackendChoice::Native, hide = true)]
    pub backend: BackendChoice,
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("VARDOGER_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}

pub fn serve(args: &McpArgs) -> CliResult {
    init_logging();
    let backend: Box<dyn vardoger_platform::DesktopBackend> = match args.backend {
        BackendChoice::Native => vardoger_platform::native_backend()?,
        BackendChoice::Mock => Box::new(vardoger_platform::MockBackend::new()),
    };
    let daemon = Arc::new(Daemon::new(backend, DaemonConfig::default())?);
    // The mock's clock is scripted; a pump thread would race it.
    if args.backend == BackendChoice::Native {
        daemon.spawn_pump();
    }
    let tools = Arc::new(Tools::new(daemon, ToolsConfig::default())?);
    tracing::info!(
        backend = tools.daemon().backend_name(),
        "vardoger MCP server ready on stdio"
    );
    vardoger_mcp::serve(&tools, std::io::stdin().lock(), std::io::stdout());
    Ok(())
}
