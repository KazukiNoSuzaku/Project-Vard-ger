# Project Invariants

## Architecture
- Strict Cargo workspace boundaries: `cli` and `mcp` NEVER import OS-specific APIs directly; everything routes through `daemon` -> `platform`.
- Single-writer daemon: Only `crates/daemon` may invoke `InputInjector`.
- Zero-copy frames: Pass screen captures as `Arc<RgbaFrame>`. Never clone full RGBA buffers before downscaling/encoding.

## Safety (Non-Negotiable)
- Fail-closed confirmation: If HUD is unavailable or physical input origin cannot be verified, `ConfirmRequired` actions MUST fail closed (`Unavailable`).
- MCP callers and synthetic input events must NEVER be able to approve a Confirm gate.
- Physical takeover must release all held modifier keys before transitioning to `PausedByHuman`.

## Protocol & Quality
- In `crates/mcp`, stdout is strictly reserved for JSON-RPC. All logs/diagnostics go to stderr via `tracing`.
- Every new state transition or safety rule requires a deterministic unit test using `MockBackend`.
- Run `cargo clippy --workspace -- -D warnings` and `cargo test --workspace` before marking any phase complete.

# Working in this repo

- The phased roadmap is in `docs/build-plan.md`. Work one phase at a time; do not start the next phase until the current phase's Exit Gate passes.
- The app and its CLI binary are both named `vardoger` (e.g. `vardoger doctor --json`, `vardoger run --text-only`). Crates live in `crates/<name>` with package names `vardoger-<name>` (import as `vardoger_<name>`); `crates/cli` must set `[[bin]] name = "vardoger"`.
- Lints are set once in the root `Cargo.toml` `[workspace.lints]`; every crate opts in with `[lints] workspace = true`. Do not weaken them per crate; use a narrowly scoped `#[allow(...)]` with a comment explaining why. OS-backend modules that need FFI may `#![allow(unsafe_code)]` at module level only.
- Time in contracts uses `vardoger_core::Timestamp` (monotonic microseconds), never `Instant`, so `MockBackend` tests stay deterministic.
- Do not set `panic = "abort"` in release: unwinding runs `Drop`, which backends rely on to release held keys.
