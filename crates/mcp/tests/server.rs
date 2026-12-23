//! End-to-end tests of the MCP server on `MockBackend`: JSON-RPC framing over a byte
//! stream, and safety states (`PausedByHuman`, `AwaitingConfirm`, `Stopped`)
//! surfacing in tool results.

// Clippy's test exemptions cover `#[test]` fns but not the helpers here, which panic
// on purpose and take owned JSON so call sites stay readable.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::needless_pass_by_value
)]

use std::io::{Cursor, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};
use vardoger_core::{Key, NamedKey, Point, Timestamp, WindowId};
use vardoger_daemon::{Daemon, DaemonConfig};
use vardoger_mcp::{PROTOCOL_VERSIONS, Tools, ToolsConfig, serve};
use vardoger_platform::mock::{InjectorCall, Trigger};
use vardoger_platform::{HudButton, InputEvent, InputOrigin, MockBackend, PhysicalEventKind};

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn tools_with(mock: &MockBackend, config: DaemonConfig) -> Arc<Tools> {
    let daemon = Daemon::new(Box::new(mock.clone()), config).unwrap();
    Arc::new(Tools::new(Arc::new(daemon), ToolsConfig::default()).unwrap())
}

fn tools(mock: &MockBackend) -> Arc<Tools> {
    tools_with(mock, DaemonConfig::default())
}

/// Feed `lines` to the server and return every line it wrote, parsed. Asserts that
/// each output line is exactly one JSON value (the stdio framing rule).
fn exchange(tools: Arc<Tools>, lines: &[&str]) -> Vec<Value> {
    let input = lines.join("\n") + "\n";
    let out = SharedBuf::default();
    serve(&tools, Cursor::new(input.into_bytes()), out.clone());
    let bytes = out.0.lock().unwrap().clone();
    let text = String::from_utf8(bytes).expect("stdout must be UTF-8");
    assert!(
        text.is_empty() || text.ends_with('\n'),
        "every message ends with a newline"
    );
    text.lines()
        .map(|l| {
            serde_json::from_str(l)
                .unwrap_or_else(|e| panic!("not one JSON value per line ({e}): {l}"))
        })
        .collect()
}

fn by_id(replies: &[Value], id: &Value) -> Value {
    replies
        .iter()
        .find(|r| &r["id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("no reply with id {id}: {replies:?}"))
}

fn call(tools: &Tools, name: &str, args: Value) -> Value {
    tools
        .call(name, &args)
        .unwrap_or_else(|| panic!("unknown tool {name}"))
}

/// The JSON data of a tool result (`structuredContent`), plus whether it is an error.
fn data(result: &Value) -> (bool, Value) {
    let text = result["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["type"] == "text")
        .expect("a text block");
    let parsed: Value = serde_json::from_str(text["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        parsed, result["structuredContent"],
        "text mirrors structuredContent"
    );
    (result["isError"].as_bool().unwrap(), parsed)
}

fn ok(result: &Value) -> Value {
    let (is_error, d) = data(result);
    assert!(!is_error, "expected success, got {d}");
    d
}

fn error_code(result: &Value) -> String {
    let (is_error, d) = data(result);
    assert!(is_error, "expected an error, got {d}");
    d["error"].as_str().unwrap().to_owned()
}

fn state(result: &Value) -> String {
    let (_, d) = data(result);
    let s = if d.get("session").is_some() {
        &d["session"]["state"]
    } else {
        &d["state"]
    };
    s.as_str().unwrap().to_owned()
}

fn ms(n: u64) -> Trigger {
    Trigger::AtTime(Timestamp::from_millis(n))
}

fn injected(mock: &MockBackend) -> usize {
    mock.calls()
        .iter()
        .filter(|c| matches!(c, InjectorCall::Inject(_)))
        .count()
}

fn click_logical(x: i32, y: i32, risk: &str) -> Value {
    json!({ "action": { "action": "click", "at": { "x": x, "y": y } }, "risk": risk, "coords": "logical" })
}

const ESC: Key = Key::Named(NamedKey::Escape);

// ---------------------------------------------------------------------------
// JSON-RPC framing
// ---------------------------------------------------------------------------

#[test]
fn initialize_negotiates_the_protocol_version() {
    let mock = MockBackend::new();
    let replies = exchange(
        tools(&mock),
        &[
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
        ],
    );
    let first = by_id(&replies, &json!(1));
    assert_eq!(first["jsonrpc"], "2.0");
    assert_eq!(first["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(first["result"]["serverInfo"]["name"], "vardoger");
    assert!(first["result"]["capabilities"]["tools"].is_object());
    assert!(
        first["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("confirm_required")
    );
    // An unknown version gets our newest one; the client decides whether to proceed.
    assert_eq!(
        by_id(&replies, &json!(2))["result"]["protocolVersion"],
        PROTOCOL_VERSIONS[0]
    );
}

#[test]
fn notifications_and_client_responses_get_no_reply() {
    let mock = MockBackend::new();
    let replies = exchange(
        tools(&mock),
        &[
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":9}}"#,
            r#"{"jsonrpc":"2.0","id":5,"result":{}}"#,
            "",
            r#"{"jsonrpc":"2.0","id":"p","method":"ping"}"#,
        ],
    );
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["id"], "p", "string ids are echoed unchanged");
    assert_eq!(replies[0]["result"], json!({}));
}

#[test]
fn malformed_input_gets_standard_errors() {
    let mock = MockBackend::new();
    let replies = exchange(
        tools(&mock),
        &[
            "{not json",
            "[1,2]",
            r#"{"jsonrpc":"1.0","id":3,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"resources/list"}"#,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"approve_confirm","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":{"x":1},"method":"ping"}"#,
            "[]",
        ],
    );
    let code = |r: &Value| r["error"]["code"].as_i64().unwrap();
    assert_eq!(replies.len(), 7);
    // tools/call is answered from its own thread, so take it out before checking order.
    assert_eq!(
        code(&by_id(&replies, &json!(6))),
        -32602,
        "there is no approval tool"
    );
    let rest: Vec<&Value> = replies.iter().filter(|r| r["id"] != json!(6)).collect();
    assert_eq!(code(rest[0]), -32700);
    assert_eq!(rest[0]["id"], Value::Null);
    // A batch of non-objects: one Invalid Request per element, answered as a batch.
    let batch = rest[1].as_array().unwrap();
    assert_eq!(batch.len(), 2);
    assert!(batch.iter().all(|r| code(r) == -32600));
    assert_eq!(code(rest[2]), -32600);
    assert_eq!(rest[2]["id"], 3);
    assert_eq!(code(rest[3]), -32601);
    assert_eq!(rest[3]["id"], 4);
    assert_eq!(code(rest[4]), -32600, "object ids are invalid");
    assert_eq!(rest[4]["id"], Value::Null);
    assert_eq!(code(rest[5]), -32600, "empty batch");
}

#[test]
fn batches_are_answered_as_batches() {
    let mock = MockBackend::new();
    let replies = exchange(
        tools(&mock),
        &[
            r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","id":2,"method":"tools/list"}]"#,
        ],
    );
    assert_eq!(replies.len(), 1);
    let batch = replies[0].as_array().unwrap();
    assert_eq!(batch.len(), 2, "the notification gets no entry");
    assert_eq!(
        by_id(batch, &json!(2))["result"]["tools"]
            .as_array()
            .unwrap()
            .len(),
        6
    );
}

#[test]
fn tools_list_has_exactly_the_six_tools_with_object_schemas() {
    let mock = MockBackend::new();
    let replies = exchange(
        tools(&mock),
        &[r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#],
    );
    let list = replies[0]["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = list.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "desktop_act",
            "desktop_observe",
            "overlay_annotate",
            "session_resume",
            "session_status",
            "session_stop"
        ]
    );
    for t in list {
        assert_eq!(t["inputSchema"]["type"], "object", "{}", t["name"]);
        assert!(t["description"].as_str().unwrap().len() > 20);
    }
    let act = list.iter().find(|t| t["name"] == "desktop_act").unwrap();
    assert_eq!(act["inputSchema"]["required"], json!(["action", "risk"]));
}

#[test]
fn tool_calls_over_the_wire_return_call_tool_results() {
    let mock = MockBackend::new();
    let replies = exchange(
        tools(&mock),
        &[
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_observe","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"session_status"}}"#,
        ],
    );
    let observe = by_id(&replies, &json!(2))["result"].clone();
    let image = observe["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["type"] == "image")
        .unwrap()
        .clone();
    assert_eq!(image["mimeType"], "image/jpeg");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(image["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(vardoger_encode::probe_jpeg(&bytes), Some((1280, 800)));
    assert_eq!(
        ok(&observe)["image"],
        json!({ "width": 1280, "height": 800 })
    );
    assert_eq!(state(&by_id(&replies, &json!(3))["result"]), "idle");
}

#[test]
fn client_disconnect_stops_the_session() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    ok(&call(&t, "desktop_act", click_logical(5, 5, "safe")));
    assert_eq!(t.daemon().state(), vardoger_core::DaemonState::Running);
    exchange(Arc::clone(&t), &[]);
    assert_eq!(t.daemon().state(), vardoger_core::DaemonState::Stopped);
}

// ---------------------------------------------------------------------------
// observe / act / annotate
// ---------------------------------------------------------------------------

#[test]
fn observe_reports_display_windows_and_the_active_window() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    ok(&call(
        &t,
        "desktop_act",
        json!({ "action": { "action": "focus_window", "window": 2 }, "risk": "safe" }),
    ));
    assert_eq!(mock.focused_window(), Some(WindowId(2)));
    let d = ok(&call(&t, "desktop_observe", json!({})));
    assert_eq!(d["display"]["id"], 1);
    assert_eq!(
        d["display"]["bounds_logical"],
        json!({ "x": 0, "y": 0, "width": 640, "height": 400 })
    );
    assert_eq!(d["active_window"]["id"], 2);
    assert_eq!(d["active_window"]["title"], "Mock Window 2");
    // Window bounds are given in screenshot pixels (2x here): (80, 60, 200, 100) points.
    assert_eq!(
        d["active_window"]["bounds"],
        json!({ "x": 160, "y": 120, "width": 400, "height": 200 })
    );
    assert_eq!(d["windows"].as_array().unwrap().len(), 3);
    assert_eq!(d["session"]["state"], "running");
}

#[test]
fn screenshot_coordinates_are_mapped_to_desktop_points() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    ok(&call(&t, "desktop_observe", json!({})));
    let d = ok(&call(
        &t,
        "desktop_act",
        json!({ "action": { "action": "click", "at": { "x": 200, "y": 100 } }, "risk": "safe" }),
    ));
    assert_eq!(d["done"], true);
    assert_eq!(
        mock.pointer(),
        Point::new(100, 50),
        "1280x800 image of a 640x400-point display"
    );
    assert!(
        mock.calls()
            .contains(&InjectorCall::Inject(InputEvent::PointerMove {
                to: Point::new(100, 50)
            }))
    );
}

#[test]
fn screenshot_coordinates_need_an_observation_and_must_be_inside_it() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    let click =
        json!({ "action": { "action": "click", "at": { "x": 10, "y": 10 } }, "risk": "safe" });
    assert_eq!(
        error_code(&call(&t, "desktop_act", click.clone())),
        "observe_first"
    );
    ok(&call(&t, "desktop_observe", json!({})));
    let outside =
        json!({ "action": { "action": "click", "at": { "x": 1280, "y": 10 } }, "risk": "safe" });
    assert_eq!(
        error_code(&call(&t, "desktop_act", outside)),
        "invalid_arguments"
    );
    assert_eq!(injected(&mock), 0, "nothing injected for refused calls");
    ok(&call(&t, "desktop_act", click));
}

#[test]
fn bad_arguments_are_tool_errors_and_inject_nothing() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    let cases = [
        json!({ "action": { "action": "click", "at": { "x": 1, "y": 1 } }, "coords": "logical" }),
        json!({ "action": { "action": "click", "at": { "x": 1, "y": 1 } }, "risk": "low", "coords": "logical" }),
        json!({ "action": { "action": "teleport" }, "risk": "safe" }),
        json!({ "action": { "action": "type", "text": "" }, "risk": "safe" }),
        json!({ "action": { "action": "type", "text": "x" }, "risk": "safe", "approved": true }),
        json!("click"),
    ];
    for args in cases {
        let code = error_code(&call(&t, "desktop_act", args.clone()));
        assert!(
            code == "invalid_arguments" || code == "invalid_action",
            "{args}: {code}"
        );
    }
    assert_eq!(injected(&mock), 0);
    assert_eq!(
        t.daemon().state(),
        vardoger_core::DaemonState::Idle,
        "refused calls start no session"
    );
}

#[test]
fn annotations_are_mapped_drawn_and_expire() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    ok(&call(&t, "desktop_observe", json!({})));
    let d = ok(&call(
        &t,
        "overlay_annotate",
        json!({ "boxes": [{ "x": 200, "y": 100, "width": 40, "height": 20, "label": "Save", "style": "target" }], "ttl_ms": 50 }),
    ));
    assert_eq!(d["shown"], 1);
    let drawn = mock.hud_annotations();
    assert_eq!(drawn.len(), 1);
    assert_eq!(drawn[0].rect, vardoger_core::Rect::new(100, 50, 20, 10));
    assert_eq!(drawn[0].label.as_deref(), Some("Save"));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !mock.hud_annotations().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "annotations never expired"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(injected(&mock), 0, "annotating never injects input");
}

#[test]
fn a_newer_annotation_is_not_cleared_by_an_older_ttl() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    let boxes = |label: &str, ttl: u64| json!({ "boxes": [{ "x": 1, "y": 1, "width": 5, "height": 5, "label": label }], "ttl_ms": ttl, "coords": "logical" });
    ok(&call(&t, "overlay_annotate", boxes("old", 30)));
    ok(&call(&t, "overlay_annotate", boxes("new", 0)));
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(mock.hud_annotations()[0].label.as_deref(), Some("new"));
    ok(&call(&t, "overlay_annotate", json!({ "boxes": [] })));
    assert_eq!(mock.hud_annotations().len(), 0);
}

#[test]
fn annotate_without_a_hud_is_a_tool_error() {
    let mock = MockBackend::new();
    mock.set_hud_available(false);
    let t = tools(&mock);
    let r = call(
        &t,
        "overlay_annotate",
        json!({ "boxes": [{ "x": 1, "y": 1, "width": 5, "height": 5 }], "coords": "logical" }),
    );
    assert_eq!(error_code(&r), "hud_unavailable");
}

// ---------------------------------------------------------------------------
// PausedByHuman
// ---------------------------------------------------------------------------

fn glide() -> Value {
    json!({ "action": { "action": "move", "to": { "x": 600, "y": 300 }, "duration_ms": 500 }, "risk": "safe", "coords": "logical" })
}

#[test]
fn takeover_mid_action_is_reported_and_blocks_until_resume() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    mock.schedule_input(
        Trigger::AfterInjects(3),
        InputOrigin::Physical,
        PhysicalEventKind::PointerMoved {
            to: Point::new(10, 10),
            dx: 40,
            dy: 40,
        },
    );
    let r = call(&t, "desktop_act", glide());
    assert_eq!(error_code(&r), "paused_by_human");
    let (_, d) = data(&r);
    assert!(d["message"].as_str().unwrap().contains("interrupted"));
    assert_eq!(d["session"]["state"], "paused_by_human");
    assert_eq!(d["session"]["last_change"]["reason"], "user_moved_mouse");
    assert_eq!(d["session"]["last_change"]["by_user"], true);
    assert_eq!(mock.held_keys().len(), 0);

    // Further actions are refused, not queued, and inject nothing.
    let before = injected(&mock);
    assert_eq!(
        error_code(&call(&t, "desktop_act", click_logical(5, 5, "safe"))),
        "paused_by_human"
    );
    assert_eq!(injected(&mock), before);
    assert_eq!(
        state(&call(&t, "session_status", json!({}))),
        "paused_by_human"
    );

    assert_eq!(state(&call(&t, "session_resume", json!({}))), "running");
    ok(&call(&t, "desktop_act", click_logical(5, 5, "safe")));
}

#[test]
fn takeover_between_calls_shows_in_status_and_observe() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    ok(&call(&t, "desktop_act", click_logical(5, 5, "safe")));
    mock.emit_physical(PhysicalEventKind::KeyPressed {
        key: Key::Char('a'),
    });
    let s = ok(&call(&t, "session_status", json!({})));
    assert_eq!(s["state"], "paused_by_human");
    assert_eq!(s["last_change"]["reason"], "user_pressed_key");
    assert!(s["guidance"].as_str().unwrap().contains("session_resume"));
    let o = ok(&call(&t, "desktop_observe", json!({})));
    assert_eq!(
        o["session"]["state"], "paused_by_human",
        "observing still works while paused"
    );
}

#[test]
fn modifiers_held_by_an_interrupted_action_are_released() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    mock.schedule_input(
        Trigger::AfterInjects(4),
        InputOrigin::Physical,
        PhysicalEventKind::PointerMoved {
            to: Point::new(10, 10),
            dx: 40,
            dy: 0,
        },
    );
    let shift_glide = json!({ "action": { "action": "move", "to": { "x": 600, "y": 300 }, "modifiers": ["shift"], "duration_ms": 500 }, "risk": "safe", "coords": "logical" });
    assert_eq!(
        error_code(&call(&t, "desktop_act", shift_glide)),
        "paused_by_human"
    );
    assert_eq!(mock.held_keys().len(), 0);
}

// ---------------------------------------------------------------------------
// Stopped
// ---------------------------------------------------------------------------

#[test]
fn double_escape_stop_is_sticky_for_the_agent() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    ok(&call(&t, "desktop_act", click_logical(5, 5, "safe")));
    mock.emit_physical(PhysicalEventKind::KeyPressed { key: ESC });
    mock.emit_physical(PhysicalEventKind::KeyReleased { key: ESC });
    mock.emit_physical(PhysicalEventKind::KeyPressed { key: ESC });
    let s = ok(&call(&t, "session_status", json!({})));
    assert_eq!(s["state"], "stopped");
    assert_eq!(s["last_change"]["reason"], "user_double_escape");
    assert_eq!(
        error_code(&call(&t, "session_resume", json!({}))),
        "stopped_by_user"
    );
    assert_eq!(
        error_code(&call(&t, "desktop_act", click_logical(5, 5, "safe"))),
        "stopped_by_user"
    );
    assert_eq!(t.daemon().state(), vardoger_core::DaemonState::Stopped);
}

#[test]
fn hud_stop_button_is_sticky_too() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    ok(&call(&t, "desktop_act", click_logical(5, 5, "safe")));
    assert!(mock.click_hud(
        InputOrigin::Physical,
        vardoger_platform::HudEventKind::StopClicked
    ));
    assert_eq!(
        error_code(&call(&t, "session_resume", json!({}))),
        "stopped_by_user"
    );
}

#[test]
fn agent_stop_can_be_resumed_by_the_agent() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    ok(&call(&t, "desktop_act", click_logical(5, 5, "safe")));
    ok(&call(
        &t,
        "overlay_annotate",
        json!({ "boxes": [{ "x": 1, "y": 1, "width": 5, "height": 5 }], "coords": "logical", "ttl_ms": 0 }),
    ));
    assert_eq!(state(&call(&t, "session_stop", json!({}))), "stopped");
    assert_eq!(mock.hud_annotations().len(), 0, "stop clears the overlay");
    assert_eq!(
        error_code(&call(&t, "desktop_act", click_logical(5, 5, "safe"))),
        "session_stopped"
    );
    assert_eq!(state(&call(&t, "session_resume", json!({}))), "running");
    ok(&call(&t, "desktop_act", click_logical(5, 5, "safe")));
    // Stopping twice is harmless.
    call(&t, "session_stop", json!({}));
    assert_eq!(state(&call(&t, "session_stop", json!({}))), "stopped");
}

// ---------------------------------------------------------------------------
// AwaitingConfirm
// ---------------------------------------------------------------------------

#[test]
fn physical_confirm_lets_a_gated_action_run() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    mock.schedule_hud_click(ms(700), InputOrigin::Physical, HudButton::Confirm);
    let d = ok(&call(
        &t,
        "desktop_act",
        click_logical(40, 40, "confirm_required"),
    ));
    assert_eq!(d["confirmed_by_user"], true);
    assert_eq!(mock.pointer(), Point::new(40, 40));
    assert_eq!(d["session"]["state"], "running");
}

#[test]
fn cancel_is_reported_as_declined_and_nothing_runs() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    mock.schedule_hud_click(ms(700), InputOrigin::Physical, HudButton::Cancel);
    let r = call(&t, "desktop_act", click_logical(40, 40, "confirm_required"));
    assert_eq!(error_code(&r), "declined_by_user");
    assert_eq!(injected(&mock), 0);
    assert_eq!(state(&r), "running", "declining does not end the session");
}

#[test]
fn destructive_text_declared_safe_still_needs_the_human() {
    let mock = MockBackend::new();
    let t = tools(&mock);
    mock.schedule_hud_click(ms(700), InputOrigin::Physical, HudButton::Confirm);
    let d = ok(&call(
        &t,
        "desktop_act",
        json!({ "action": { "action": "type", "text": "rm -rf build" }, "risk": "safe" }),
    ));
    assert_eq!(d["confirmed_by_user"], true);
    assert!(d["note"].as_str().unwrap().contains("destructive"));
}

#[test]
fn synthetic_confirm_clicks_never_approve() {
    let mock = MockBackend::new();
    let t = tools_with(
        &mock,
        DaemonConfig {
            confirm_timeout: Duration::from_secs(3),
            ..DaemonConfig::default()
        },
    );
    for at in [700, 900, 1200] {
        mock.schedule_hud_click(ms(at), InputOrigin::Synthetic, HudButton::Confirm);
    }
    let r = call(&t, "desktop_act", click_logical(40, 40, "confirm_required"));
    assert_eq!(error_code(&r), "confirm_timed_out");
    assert_eq!(injected(&mock), 0);
}

#[test]
fn no_hud_means_confirm_unavailable() {
    let mock = MockBackend::new();
    mock.set_hud_available(false);
    let t = tools(&mock);
    let r = call(&t, "desktop_act", click_logical(40, 40, "confirm_required"));
    assert_eq!(error_code(&r), "confirm_unavailable");
    assert_eq!(injected(&mock), 0);
}

/// While a gated action blocks, other tool calls still answer: status shows the
/// waiting card, a second action is refused, and `session_stop` ends the wait.
#[test]
fn awaiting_confirm_is_visible_concurrently_and_stop_ends_it() {
    let mock = MockBackend::new();
    let t = tools_with(
        &mock,
        DaemonConfig {
            confirm_timeout: Duration::from_secs(1_000_000),
            ..DaemonConfig::default()
        },
    );
    let waiter = {
        let t = Arc::clone(&t);
        std::thread::spawn(move || {
            call(&t, "desktop_act", click_logical(40, 40, "confirm_required"))
        })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        let s = ok(&call(&t, "session_status", json!({})));
        if s["state"] == "awaiting_confirm" {
            break s;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "never reached awaiting_confirm"
        );
        std::thread::sleep(Duration::from_millis(2));
    };
    assert_eq!(status["pending_confirm"], 1);
    assert!(status["guidance"].as_str().unwrap().contains("Confirm"));

    assert_eq!(
        error_code(&call(&t, "desktop_act", click_logical(5, 5, "safe"))),
        "awaiting_confirm"
    );
    assert_eq!(
        error_code(&call(&t, "session_resume", json!({}))),
        "awaiting_confirm",
        "resume cannot approve"
    );

    assert_eq!(state(&call(&t, "session_stop", json!({}))), "stopped");
    let r = waiter.join().unwrap();
    assert_eq!(error_code(&r), "session_stopped");
    assert_eq!(injected(&mock), 0);
}

/// The same through the wire: the blocked call does not stall the server.
#[test]
fn a_blocked_call_does_not_stall_the_stdio_loop() {
    let mock = MockBackend::new();
    let t = tools_with(
        &mock,
        DaemonConfig {
            confirm_timeout: Duration::from_secs(1_000_000),
            ..DaemonConfig::default()
        },
    );
    let (reader, mut writer) = std::io::pipe().unwrap();
    let out = SharedBuf::default();
    let server = {
        let (t, out) = (Arc::clone(&t), out.clone());
        std::thread::spawn(move || serve(&t, std::io::BufReader::new(reader), out))
    };
    let send = |w: &mut std::io::PipeWriter, s: &str| writeln!(w, "{s}").unwrap();
    send(
        &mut writer,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"desktop_act","arguments":{"action":{"action":"click","at":{"x":40,"y":40}},"risk":"confirm_required","coords":"logical"}}}"#,
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while t.daemon().state() != vardoger_core::DaemonState::AwaitingConfirm {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    send(
        &mut writer,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"session_status","arguments":{}}}"#,
    );
    // The status reply arrives while the act call is still blocked.
    while !String::from_utf8_lossy(&out.0.lock().unwrap()).contains(r#""id":2"#) {
        assert!(
            std::time::Instant::now() < deadline,
            "status never answered"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    send(
        &mut writer,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"session_stop","arguments":{}}}"#,
    );
    drop(writer);
    server.join().unwrap();
    let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
    let replies: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(replies.len(), 3);
    assert_eq!(
        state(&by_id(&replies, &json!(2))["result"]),
        "awaiting_confirm"
    );
    assert_eq!(
        error_code(&by_id(&replies, &json!(1))["result"]),
        "session_stopped"
    );
    // The blocked call answered last.
    assert_eq!(replies[2]["id"], 1);
}
