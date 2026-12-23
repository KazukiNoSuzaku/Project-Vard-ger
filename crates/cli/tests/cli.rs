//! End-to-end tests of the `vardoger` binary.

// Clippy's test exemptions cover `#[test]` fns but not helpers in integration tests.
#![allow(clippy::expect_used, clippy::panic)]

use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;

fn vardoger(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_vardoger"))
        .args(args)
        .output()
        .expect("failed to run vardoger")
}

fn json_stdout(out: &Output) -> Value {
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("stdout is a single JSON document")
}

fn temp_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("vardoger-test-{}-{name}", std::process::id()))
}

#[test]
fn doctor_json_reports_environment() {
    let v = json_stdout(&vardoger(&["doctor", "--json"]));
    assert_eq!(v["vardoger_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(v["os"]["family"], std::env::consts::OS);
    assert_eq!(v["os"]["arch"], std::env::consts::ARCH);
    for key in ["screen_recording", "accessibility", "input_monitoring"] {
        let s = v["permissions"][key].as_str().unwrap_or_default();
        assert!(
            ["granted", "denied", "unknown", "not_applicable"].contains(&s),
            "{key} = {s}"
        );
    }
    assert!(v["issues"].is_array());
    let displays = v["displays"].as_array().expect("displays array");
    if cfg!(target_os = "macos") {
        assert_eq!(v["backend"], "macos");
        assert_ne!(displays.len(), 0);
        assert_eq!(
            displays.iter().filter(|d| d["is_primary"] == true).count(),
            1
        );
        for d in displays {
            assert!(d["scale_factor"].as_f64().unwrap() >= 1.0, "{d}");
            assert!(d["bounds"]["width"].as_u64().unwrap() > 0, "{d}");
        }
    }
}

#[test]
fn doctor_human_output() {
    let out = vardoger(&["doctor"]);
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("displays:") && text.contains("permissions:"),
        "{text}"
    );
}

#[test]
fn bench_capture_with_mock_backend_writes_verified_jpeg() {
    let path = temp_path("bench.jpg");
    let p = path.to_str().unwrap();
    let v = json_stdout(&vardoger(&[
        "bench",
        "capture",
        "--backend",
        "mock",
        "--frames",
        "5",
        "--out",
        p,
        "--json",
    ]));
    assert_eq!(v["backend"], "mock");
    assert_eq!(v["frames"], 5);
    assert_eq!(v["source"]["width"], 1280);
    assert_eq!(v["source"]["height"], 800);
    assert_eq!(v["jpeg"]["verified"], true);
    for stage in ["capture", "encode", "total"] {
        let s = &v[stage];
        assert!(
            s["p50_ms"].as_f64().unwrap() <= s["p95_ms"].as_f64().unwrap(),
            "{stage}: {s}"
        );
        assert!(
            s["p95_ms"].as_f64().unwrap() <= s["max_ms"].as_f64().unwrap(),
            "{stage}: {s}"
        );
    }
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(&bytes[..2], &[0xFF, 0xD8]);
    assert_eq!(&bytes[bytes.len() - 2..], &[0xFF, 0xD9]);
    std::fs::remove_file(&path).ok();
}

#[test]
fn bench_capture_downscales_to_max_edge() {
    let path = temp_path("small.jpg");
    let v = json_stdout(&vardoger(&[
        "bench",
        "capture",
        "--backend",
        "mock",
        "--frames",
        "2",
        "--max-edge",
        "640",
        "--quality",
        "50",
        "--json",
        "--out",
        path.to_str().unwrap(),
    ]));
    assert_eq!(
        (v["jpeg"]["width"].as_u64(), v["jpeg"]["height"].as_u64()),
        (Some(640), Some(400))
    );
    assert_eq!(v["jpeg"]["quality"], 50);
    std::fs::remove_file(&path).ok();
}

#[test]
fn bench_rejects_bad_arguments() {
    for args in [
        &["bench", "capture", "--backend", "mock", "--frames", "0"][..],
        &["bench", "capture", "--backend", "mock", "--quality", "101"],
        &[
            "bench",
            "capture",
            "--backend",
            "mock",
            "--display",
            "999",
            "--out",
            "/dev/null",
        ],
    ] {
        let out = vardoger(args);
        assert!(!out.status.success(), "{args:?} should fail");
        assert!(
            out.stdout.is_empty(),
            "errors must not pollute stdout: {args:?}"
        );
    }
}

#[test]
fn selftest_takeover_on_mock_pauses_and_leaves_nothing_held() {
    let v = json_stdout(&vardoger(&[
        "selftest",
        "takeover",
        "--backend",
        "mock",
        "--countdown",
        "0",
        "--json",
    ]));
    assert_eq!(v["backend"], "mock");
    assert_eq!(v["outcome"], "takeover");
    assert!(
        v["trigger"]
            .as_str()
            .unwrap_or_default()
            .starts_with("physical_pointer")
    );
    assert!(v["moves_completed"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(v["held_keys"], serde_json::json!([]));
    assert_eq!(v["os_modifiers"], serde_json::json!([]));
    assert_eq!(v["pass"], true);
}

// ---------------------------------------------------------------------------
// vardoger mcp
// ---------------------------------------------------------------------------

/// Drive `vardoger mcp` over real pipes: stdout must contain nothing but JSON-RPC
/// messages, one per line, while logs go to stderr.
#[test]
fn mcp_stdout_is_pure_json_rpc_and_logs_go_to_stderr() {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = Command::new(env!("CARGO_BIN_EXE_vardoger"))
        .args(["mcp", "--backend", "mock"])
        .env("VARDOGER_LOG", "debug")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn vardoger mcp");
    let requests = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"desktop_observe","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"desktop_act","arguments":{"action":{"action":"click","at":{"x":100,"y":100}},"risk":"safe"}}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"session_stop","arguments":{}}}"#,
    ];
    {
        let mut stdin = child.stdin.take().expect("stdin");
        for r in requests {
            writeln!(stdin, "{r}").expect("write request");
        }
        // Dropping stdin is the client disconnecting.
    }
    let out = child.wait_with_output().expect("wait");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8(out.stdout).expect("utf-8 stdout");
    let replies: Vec<Value> = stdout
        .lines()
        .map(|l| {
            serde_json::from_str(l).unwrap_or_else(|e| panic!("non-JSON on stdout ({e}): {l:.200}"))
        })
        .collect();
    assert_eq!(
        replies.len(),
        5,
        "one reply per request, none for the notification"
    );
    assert!(
        replies
            .iter()
            .all(|r| r["jsonrpc"] == "2.0" && r.get("error").is_none()),
        "{stdout:.500}"
    );
    let mut ids: Vec<i64> = replies
        .iter()
        .map(|r| r["id"].as_i64().expect("id"))
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, [1, 2, 3, 4, 5]);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("MCP server ready"),
        "logs belong on stderr: {stderr}"
    );
    assert!(stderr.contains("client disconnected"), "{stderr}");
}

// ---------------------------------------------------------------------------
// vardoger connect claude-code
// ---------------------------------------------------------------------------

fn temp_dir(name: &str) -> PathBuf {
    let d = temp_path(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("create temp dir");
    d
}

fn our_exe() -> String {
    PathBuf::from(env!("CARGO_BIN_EXE_vardoger"))
        .canonicalize()
        .expect("canonical exe")
        .to_string_lossy()
        .into_owned()
}

#[test]
fn connect_project_scope_merges_into_mcp_json() {
    let dir = temp_dir("connect-project");
    let path = dir.join(".mcp.json");
    std::fs::write(
        &path,
        r#"{"mcpServers":{"github":{"command":"gh-mcp","env":{"GITHUB_TOKEN":"keep-me"}}},"zFirst":1}"#,
    )
    .expect("seed .mcp.json");
    let dir_s = dir.to_string_lossy().into_owned();
    let args = [
        "connect",
        "claude-code",
        "--scope",
        "project",
        "--project-dir",
        &dir_s,
        "--json",
    ];

    let dry = json_stdout(&vardoger(&[&args[..], &["--dry-run"]].concat()));
    assert_eq!(dry["outcome"], "added");
    assert!(
        !std::fs::read_to_string(&path)
            .expect("read")
            .contains("vardoger"),
        "dry run writes nothing"
    );

    let v = json_stdout(&vardoger(&args));
    assert_eq!(v["outcome"], "added");
    let doc: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("valid JSON");
    assert_eq!(
        doc["mcpServers"]["github"]["env"]["GITHUB_TOKEN"],
        "keep-me"
    );
    assert_eq!(doc["zFirst"], 1);
    assert_eq!(doc["mcpServers"]["vardoger"]["command"], our_exe());
    assert_eq!(
        doc["mcpServers"]["vardoger"]["args"],
        serde_json::json!(["mcp"])
    );
    assert!(doc["mcpServers"]["vardoger"].get("env").is_none());

    // Idempotent.
    assert_eq!(
        json_stdout(&vardoger(&args))["outcome"],
        "already_registered"
    );
}

#[test]
fn connect_refuses_to_replace_a_different_server_without_force() {
    let dir = temp_dir("connect-conflict");
    let path = dir.join(".mcp.json");
    let original = r#"{"mcpServers":{"vardoger":{"command":"/somewhere/else"}}}"#;
    std::fs::write(&path, original).expect("seed");
    let dir_s = dir.to_string_lossy().into_owned();
    let args = [
        "connect",
        "claude-code",
        "--scope",
        "project",
        "--project-dir",
        &dir_s,
        "--json",
    ];

    let out = vardoger(&args);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--force"));
    assert_eq!(
        std::fs::read_to_string(&path).expect("read"),
        original,
        "untouched"
    );

    let v = json_stdout(&vardoger(&[&args[..], &["--force"]].concat()));
    assert_eq!(v["outcome"], "replaced");
}

/// User scope goes through the `claude` CLI. A fake `claude` records its arguments.
#[cfg(unix)]
#[test]
fn connect_user_scope_uses_claude_mcp_add_json() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("connect-user");
    let log = dir.join("calls.log");
    let fake = dir.join("claude");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$2\" = get ]; then exit 1; fi\nexit 0\n",
            log.display()
        ),
    )
    .expect("write fake claude");
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let fake_s = fake.to_string_lossy().into_owned();

    let v = json_stdout(&vardoger(&[
        "connect",
        "claude-code",
        "--claude-bin",
        &fake_s,
        "--json",
    ]));
    assert_eq!(v["outcome"], "added");
    assert_eq!(v["scope"], "user");
    let calls = std::fs::read_to_string(&log).expect("calls");
    let lines: Vec<&str> = calls.lines().collect();
    assert_eq!(lines.len(), 2, "{calls}");
    assert_eq!(lines[0], "mcp get vardoger");
    assert!(
        lines[1].starts_with("mcp add-json vardoger {"),
        "{}",
        lines[1]
    );
    assert!(
        lines[1].contains(&our_exe()) && lines[1].ends_with(" -s user"),
        "{}",
        lines[1]
    );
    assert!(
        !lines[1].contains("\"env\""),
        "never sets env: {}",
        lines[1]
    );
}
