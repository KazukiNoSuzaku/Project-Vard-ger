//! `vardoger bench capture`.

use std::time::{Duration, Instant};

use serde::Serialize;
use vardoger_core::{CaptureConfig, DisplayId};
use vardoger_encode::{EncodeOptions, JpegEncoder, probe_jpeg};
use vardoger_platform::{MockBackend, ScreenCapturer};

use crate::{BackendChoice, BenchCaptureArgs, CliResult, output};

/// Phase 1 exit-gate target for p50 capture latency.
const TARGET_P50_CAPTURE_MS: f64 = 15.0;

// The `_ms` suffix is deliberate: it puts the unit in the JSON keys.
#[allow(clippy::struct_field_names)]
#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
pub struct Summary {
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub mean_ms: f64,
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000.0
}

/// Nearest-rank percentiles over `samples` (which is sorted in place).
pub fn summarize(samples: &mut [Duration]) -> Option<Summary> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    let n = samples.len();
    let rank = |p: usize| samples[(n * p).div_ceil(100).clamp(1, n) - 1];
    let total: Duration = samples.iter().sum();
    #[allow(clippy::cast_precision_loss)] // sample counts are tiny
    let mean = ms(total) / n as f64;
    Some(Summary {
        p50_ms: ms(rank(50)),
        p95_ms: ms(rank(95)),
        max_ms: ms(samples[n - 1]),
        mean_ms: mean,
    })
}

#[derive(Serialize)]
struct FrameInfo {
    display: u32,
    width: u32,
    height: u32,
    scale_factor: f64,
}

#[derive(Serialize)]
struct JpegInfo {
    path: String,
    width: u32,
    height: u32,
    bytes: usize,
    quality: u8,
    verified: bool,
}

#[derive(Serialize)]
struct BenchReport {
    backend: &'static str,
    frames: u32,
    source: FrameInfo,
    /// First capture, which starts the capture stream; excluded from the stats.
    warmup_ms: f64,
    capture: Summary,
    encode: Summary,
    total: Summary,
    jpeg: JpegInfo,
    target_p50_capture_ms: f64,
    meets_target: bool,
}

pub fn capture(args: &BenchCaptureArgs) -> CliResult {
    let (backend, capturer): (&'static str, Box<dyn ScreenCapturer>) = match args.backend {
        BackendChoice::Native => (
            vardoger_platform::NATIVE_BACKEND,
            vardoger_platform::native_capturer()?,
        ),
        BackendChoice::Mock => ("mock", Box::new(MockBackend::new())),
    };

    let displays = capturer.displays()?;
    let display = match args.display {
        Some(id) => displays
            .iter()
            .find(|d| d.id == DisplayId(id))
            .ok_or_else(|| format!("no display with id {id}; see `vardoger doctor`"))?,
        None => displays
            .iter()
            .find(|d| d.is_primary)
            .or(displays.first())
            .ok_or("no displays found")?,
    };

    let defaults = CaptureConfig::default();
    let options = EncodeOptions {
        max_edge_px: args.max_edge.unwrap_or(defaults.max_edge_px),
        quality: args.quality.unwrap_or(defaults.jpeg_quality),
    };
    let mut encoder = JpegEncoder::new(options)?;

    let t = Instant::now();
    let warm = capturer.capture(display.id)?;
    let warmup = t.elapsed();
    let source = FrameInfo {
        display: display.id.0,
        width: warm.width(),
        height: warm.height(),
        scale_factor: warm.scale_factor(),
    };
    drop(warm);

    let n = args.frames as usize;
    let (mut cap, mut enc, mut tot) = (
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
    );
    let mut last = None;
    for _ in 0..n {
        let t0 = Instant::now();
        let frame = capturer.capture(display.id)?;
        let t1 = Instant::now();
        let jpeg = encoder.encode(&frame)?;
        let t2 = Instant::now();
        cap.push(t1 - t0);
        enc.push(t2 - t1);
        tot.push(t2 - t0);
        last = Some(jpeg);
    }
    let jpeg = last.ok_or("no frames captured")?;

    std::fs::write(&args.out, &jpeg.bytes)
        .map_err(|e| format!("writing {}: {e}", args.out.display()))?;
    // Verify what actually landed on disk, not the in-memory copy.
    let written = std::fs::read(&args.out)?;
    let verified = written == jpeg.bytes && probe_jpeg(&written) == Some((jpeg.width, jpeg.height));
    if !verified {
        return Err(format!(
            "{} is not a valid {}x{} JPEG",
            args.out.display(),
            jpeg.width,
            jpeg.height
        )
        .into());
    }

    let capture = summarize(&mut cap).ok_or("no samples")?;
    let report = BenchReport {
        backend,
        frames: args.frames,
        source,
        warmup_ms: ms(warmup),
        capture,
        encode: summarize(&mut enc).ok_or("no samples")?,
        total: summarize(&mut tot).ok_or("no samples")?,
        jpeg: JpegInfo {
            path: args.out.display().to_string(),
            width: jpeg.width,
            height: jpeg.height,
            bytes: jpeg.bytes.len(),
            quality: options.quality,
            verified,
        },
        target_p50_capture_ms: TARGET_P50_CAPTURE_MS,
        meets_target: capture.p50_ms < TARGET_P50_CAPTURE_MS,
    };

    if args.json {
        return output::json(&report);
    }
    print_human(&report);
    Ok(())
}

fn print_human(r: &BenchReport) {
    let s = &r.source;
    output::line(&format!(
        "bench capture: backend {}, display {} at {}x{} px (scale {:.2}x), {} frames",
        r.backend, s.display, s.width, s.height, s.scale_factor, r.frames
    ));
    output::line(&format!(
        "warm-up (stream start, excluded): {:.1} ms",
        r.warmup_ms
    ));
    output::line(&format!(
        "{:<8} {:>9} {:>9} {:>9} {:>9}",
        "", "p50", "p95", "max", "mean"
    ));
    for (name, x) in [
        ("capture", r.capture),
        ("encode", r.encode),
        ("total", r.total),
    ] {
        output::line(&format!(
            "{name:<8} {:>6.2} ms {:>6.2} ms {:>6.2} ms {:>6.2} ms",
            x.p50_ms, x.p95_ms, x.max_ms, x.mean_ms
        ));
    }
    let j = &r.jpeg;
    output::line(&format!(
        "jpeg: {}x{}, {:.1} KiB, quality {} -> {} (verified)",
        j.width,
        j.height,
        // Display only; precision loss on byte counts is irrelevant.
        {
            #[allow(clippy::cast_precision_loss)]
            let kib = j.bytes as f64 / 1024.0;
            kib
        },
        j.quality,
        j.path
    ));
    output::line(&format!(
        "target: p50 capture < {:.0} ms ... {}",
        r.target_p50_capture_ms,
        if r.meets_target { "PASS" } else { "FAIL" }
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn nearest_rank_percentiles() {
        let mut s: Vec<Duration> = (1..=100).rev().map(d).collect();
        let x = summarize(&mut s).unwrap();
        assert!((x.p50_ms - 50.0).abs() < 1e-9);
        assert!((x.p95_ms - 95.0).abs() < 1e-9);
        assert!((x.max_ms - 100.0).abs() < 1e-9);
        assert!((x.mean_ms - 50.5).abs() < 1e-9);
    }

    #[test]
    fn single_sample_and_empty() {
        let x = summarize(&mut [d(7)]).unwrap();
        assert!((x.p50_ms - 7.0).abs() < 1e-9 && (x.p95_ms - 7.0).abs() < 1e-9);
        assert!(summarize(&mut []).is_none());
    }
}
