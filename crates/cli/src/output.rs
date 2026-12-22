//! The only place the CLI writes to stdout/stderr. Centralizing it keeps the
//! workspace-wide `print_stdout`/`print_stderr` lints meaningful everywhere else
//! (notably in `crates/mcp`, where stdout belongs to JSON-RPC).

use std::io::Write;

use serde::Serialize;

use crate::CliResult;

/// Write one line to stdout.
pub fn line(s: &str) {
    let mut out = std::io::stdout().lock();
    // A closed pipe (e.g. `| head`) is not an error worth reporting.
    let _ = writeln!(out, "{s}");
}

/// Write `value` as pretty JSON to stdout.
pub fn json(value: &impl Serialize) -> CliResult {
    let text = serde_json::to_string_pretty(value)?;
    line(&text);
    Ok(())
}

/// Write a progress/instruction line to stderr, keeping stdout clean for results.
pub fn note(msg: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{msg}");
}

/// Write an error message to stderr.
pub fn error(msg: &str) {
    let _ = writeln!(std::io::stderr().lock(), "error: {msg}");
}
