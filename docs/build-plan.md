# Phase-by-Phase Build Plan

Run each phase in a fresh or compacted Claude Code session. Do not let Claude Code start the next phase until the current phase's Exit Gate passes.

## Phase 0: Workspace, CLAUDE.md, and Core Contracts

**Goal:** Lock down types, traits, and architectural invariants before any OS or LLM code exists.

**Deliverables:**

- Root `Cargo.toml` workspace with strict clippy lints and a size-optimized `[profile.release]` (`lto = true`, `codegen-units = 1`, `strip = true`, `opt-level = "z"`).
- `crates/core` defining `RgbaFrame` (backed by `Arc<[u8]>` so capture and JPEG encoding never clone full buffers), `Action` (Click, DoubleClick, Move, Type, KeyCombo, Scroll, FocusWindow), `RiskLevel` (Safe, ConfirmRequired), `DaemonState`, and TOML config structs.
- `crates/platform` containing only the `DesktopBackend` trait (`ScreenCapturer`, `InputInjector`, `PhysicalInputMonitor`, `HudOverlay`) plus a `MockBackend` for deterministic testing.

**Claude Code Instruction:** "Plan and scaffold the Cargo workspace, crates/core, and the DesktopBackend trait with a MockBackend. Do not implement OS-specific crates yet."

**Exit Gate:** `cargo test --workspace` passes using `MockBackend`; `cargo clippy --workspace -- -D warnings` is clean.

## Phase 1: Low-Latency Capture & Zero-Copy Frame Pipeline

**Goal:** Achieve fast screen capture (targeting under 10–15 ms at 1080p) on your primary dev OS.

**Deliverables:**

- Implement `ScreenCapturer` for your primary OS first:
  - macOS: ScreenCaptureKit
  - Windows: DXGI Desktop Duplication
  - Linux: X11 MIT-SHM (x11rb) first, Wayland (KWin ScreenShot2 / PipeWire) in Phase 6
- Shared RGBA buffer pipeline that downscales and JPEG-encodes directly without cloning the underlying frame.
- CLI commands: `doctor --json` (reports OS, monitors, DPI scaling, permissions) and `bench capture` (prints p50/p95 capture + encode latency).

**Claude Code Instruction:** "Implement ScreenCapturer for [your OS] in crates/platform and wire doctor --json and bench capture in crates/cli. Ensure RGBA frames are passed via Arc without cloning before resize."

**Exit Gate:** `doctor --json` outputs valid display/DPI metadata; `bench capture` runs 100 frames with p50 latency under 15 ms and writes a verifiable JPEG.

## Phase 2: Input Injection & Single-Writer Safety Daemon

**Goal:** Build reliable pointer/keyboard control paired with hardware-level human override.

**Deliverables:**

- Implement `InputInjector` (DPI-aware coordinate mapping, mouse/keyboard events, window ID activation—avoiding ambiguous title-only fallbacks).
- Implement `PhysicalInputMonitor` using low-level OS hooks that distinguish real hardware events from synthetic injected events.
- Build `crates/daemon` as a single-writer state machine: `Idle → Running → PausedByHuman → AwaitingConfirm → Stopped`
  - **Physical Takeover:** Mouse movement exceeding a configurable pixel deadband or any physical keypress immediately transitions to `PausedByHuman` and releases all held modifier keys.
  - **Instant Stop:** Double-Escape immediately halts the session.

**Claude Code Instruction:** "Implement InputInjector, PhysicalInputMonitor, and the single-writer daemon state machine in crates/daemon. Write exhaustive unit tests against MockBackend for deadband takeover, stuck-key release, and double-Escape."

**Exit Gate:** All state-machine tests pass; live manual test shows moving the physical mouse pauses an automated pointer loop in under 20 ms and leaves no modifier keys stuck.

## Phase 3: Click-Through HUD, Frame Exclusion & Fail-Closed Confirm Gate

**Goal:** Give the user visual feedback and an unbypassable local approval gate without polluting the model's screenshots.

**Deliverables:**

- Native transparent, always-on-top, click-through overlay (`HudOverlay`) supporting bounding boxes, target annotations, and a minimal status pill with a clickable Stop button.
- OS-level HUD capture exclusion: `NSWindowSharingNone` (macOS), `WDA_EXCLUDEFROMCAPTURE` (Windows), or compositor exclusion (Linux) so `ScreenCapturer` never captures the HUD.
- **Fail-Closed Local Confirm Gate:** Actions tagged `ConfirmRequired` (or matching destructive heuristics like form submits, shell executions, resets) freeze in `AwaitingConfirm` and render a local Confirm/Cancel card. Only a verified physical click on the HUD approves it; if the HUD is unavailable or physical origin cannot be verified, the daemon refuses the action.

**Claude Code Instruction:** "Implement HudOverlay with capture exclusion and the fail-closed Confirm gate. Enforce at the type/daemon level that neither MCP callers nor synthetic input events can transition AwaitingConfirm to approved."

**Exit Gate:** Capture a screenshot while the HUD is visible and verify zero HUD pixels appear; verify that a synthetic click aimed at the Confirm button is rejected by the daemon.

## Phase 4: Stdio MCP Server & Coding-Agent Bridge

**Goal:** Make your tool immediately usable inside Claude Code, Cursor, or Codex as a local computer-use server.

**Deliverables:**

- `crates/mcp` implementing stdio JSON-RPC with strict stderr-only logging (any stray `println!` breaks stdio MCP).
- Expose the 6 core tools:
  - `desktop_observe` (returns HUD-excluded screenshot + active window metadata)
  - `desktop_act` (executes typed action through the safety daemon)
  - `overlay_annotate` (draws temporary bounding boxes/labels on the HUD)
  - `session_status`
  - `session_resume`
  - `session_stop`
- CLI `connect claude-code` subcommand that registers the MCP server without overwriting existing user providers or env vars.

**Claude Code Instruction:** "Build crates/mcp exposing the 6 desktop tools over stdio, wired into the daemon. Add integration tests verifying JSON-RPC framing and ensuring PausedByHuman and AwaitingConfirm states propagate cleanly to tool responses."

**Exit Gate:** Register the binary in Claude Code, ask it to observe a test app and perform a safe click plus a confirm-gated action, and verify physical takeover cleanly interrupts the MCP session.

## Phase 5: 5-Role Inference Router & Standalone Agent Loop

**Goal:** Run standalone tasks with any model (local Ollama or cloud APIs) without needing an external MCP host.

**Deliverables:**

- `crates/router` implementing the 5 swappable roles:
  - Brain (required — vision + planning)
  - Decide, Motor, Verify, Speech (optional — default Motor/Verify run locally with zero CUDA)
- Provider adapters: OpenAI-compatible (covers DeepSeek, Ollama, vLLM), Anthropic (including extended thinking), and Gemini (REST + optional Gemini Live WebSocket for voice/periodic frames).
- **Repeat-Action Loop Guard:** Tracks recent `(action, screen_hash)` tuples and forces replanning or pauses if the agent repeats the same ineffective action 3 times.
- CLI `run --text-only "<task>"` loop.

**Claude Code Instruction:** "Implement crates/router with the Brain trait first, OpenAI-compatible and Anthropic adapters, and the repeat-action loop guard. Keep Decide, Motor, Verify, and Speech as optional trait hooks."

**Exit Gate:** `vardoger run --text-only` completes a multi-step GUI task end-to-end using Ollama or an API key, and a deliberately impossible UI state triggers the loop guard instead of spinning forever.

## Phase 6: TUI Console, Cross-Platform Parity & Binary Packaging

**Goal:** Polish into a distributable, cross-platform ~10–14 MB binary.

**Deliverables:**

- 4-view ratatui TUI (Live, Models, Activity, System) + `--json` parity across CLI subcommands (provider, daemon, session, history, usage).
- Port `crates/platform` to remaining OS targets behind Cargo feature flags (`x11`, `wayland`, `macos`, `windows`), keeping Wayland fail-closed where physical origin cannot be verified.
- GitHub Actions matrix build producing release archives + `SHA256SUMS`.

**Claude Code Instruction:** "Build the 4-view ratatui TUI over the daemon event stream, verify feature-gated builds for all targets, and add a release workflow generating SHA256SUMS."

**Exit Gate:** Release binary is under 15 MB, passes self-check, and cleanly handles daemon startup and shutdown from the TUI.
