//! End-to-end tests of the `vardoger` binary.

// Clippy's test exemptions cover `#[test]` fns but not helpers in integration tests.
#![allow(clippy::expect_used)]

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
