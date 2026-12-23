//! Screen capture with ScreenCaptureKit.
//!
//! Each display gets one long-lived `SCStream`. ScreenCaptureKit pushes a new
//! `CVPixelBuffer` whenever the screen changes; the output handler only *retains* the
//! latest one (no pixel work on the hot path). `capture()` then converts that buffer
//! from BGRA straight into a freshly allocated, packed RGBA `Arc<[u8]>`. That single
//! pass, out of OS memory, is the only copy of the pixels; everything downstream
//! borrows the `Arc`.
//!
//! Because SCK only delivers frames when content changes, the latest buffer *is* the
//! current screen contents, so `capture()` never waits for a vsync.

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::kCGColorSpaceSRGB;
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelFormatType_32BGRA, kCVReturnSuccess,
};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCRunningApplication, SCShareableContent, SCStream,
    SCStreamConfiguration, SCStreamDelegate, SCStreamOutput, SCStreamOutputType, SCWindow,
};
use vardoger_core::{DisplayId, FrameSpec, RgbaFrame, Timestamp};

use super::{BACKEND, PERMISSION_HINT, SendBox, displays, hud, permissions};
use crate::report::PermissionStatus;
use crate::{DisplayInfo, PlatformError, Result, ScreenCapturer, WindowInfo, clock};

const SCK_TIMEOUT: Duration = Duration::from_secs(5);
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
/// Upper bound on delivery rate; SCK sends nothing at all while the screen is static.
const MAX_FPS: i32 = 60;
/// Buffers SCK may have in flight. We hold at most one, so 4 leaves headroom.
const QUEUE_DEPTH: isize = 4;
/// `SCStreamErrorUserDeclined`.
const SC_ERROR_USER_DECLINED: isize = -3801;

fn backend_err(message: impl Into<String>) -> PlatformError {
    PlatformError::Backend {
        backend: BACKEND,
        message: message.into(),
    }
}

fn permission_err() -> PlatformError {
    PlatformError::PermissionDenied(format!(
        "Screen Recording is not granted: {PERMISSION_HINT}"
    ))
}

fn ns_error(e: &NSError) -> PlatformError {
    if e.code() == SC_ERROR_USER_DECLINED {
        permission_err()
    } else {
        backend_err(format!("{} (code {})", e.localizedDescription(), e.code()))
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// Stream output: retains the latest pixel buffer
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SharedState {
    latest: Option<SendBox<CFRetained<CVPixelBuffer>>>,
    received_at: Timestamp,
    frames_received: u64,
    stopped: Option<String>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<SharedState>,
    frame_ready: Condvar,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and StreamOutput does not
    // implement Drop.
    #[unsafe(super(NSObject))]
    #[name = "VardogerStreamOutput"]
    #[ivars = Arc<Shared>]
    struct StreamOutput;

    unsafe impl NSObjectProtocol for StreamOutput {}

    unsafe impl SCStreamOutput for StreamOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            // SAFETY: SCK hands us a valid sample buffer for the duration of this call;
            // `image_buffer` retains the pixel buffer so it outlives the callback.
            // Idle/blank frames carry no image buffer and are skipped, leaving the
            // previous (still current) frame in place.
            let Some(image) = (unsafe { sample.image_buffer() }) else {
                return;
            };
            let shared = self.ivars();
            {
                let mut s = lock(&shared.state);
                s.latest = Some(SendBox(image));
                s.received_at = clock::now();
                s.frames_received += 1;
            }
            shared.frame_ready.notify_all();
        }
    }

    unsafe impl SCStreamDelegate for StreamOutput {
        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop(&self, _stream: &SCStream, error: &NSError) {
            let shared = self.ivars();
            lock(&shared.state).stopped = Some(ns_error(error).to_string());
            shared.frame_ready.notify_all();
        }
    }
);

impl StreamOutput {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(shared);
        // SAFETY: calling NSObject's designated initializer on a freshly allocated object.
        unsafe { msg_send![super(this), init] }
    }
}

// ---------------------------------------------------------------------------
// Pixel conversion
// ---------------------------------------------------------------------------

/// Convert BGRA rows (possibly padded to `stride` bytes) into a packed RGBA buffer,
/// allocated directly as the `Arc<[u8]>` the frame will own.
fn bgra_to_rgba_packed(
    src: &[u8],
    width: usize,
    height: usize,
    stride: usize,
) -> Result<Arc<[u8]>> {
    let row_bytes = width
        .checked_mul(4)
        .ok_or_else(|| backend_err("frame width overflow"))?;
    let needed = stride
        .checked_mul(height.saturating_sub(1))
        .and_then(|n| n.checked_add(row_bytes))
        .ok_or_else(|| backend_err("frame size overflow"))?;
    if height == 0 || stride < row_bytes || src.len() < needed {
        return Err(backend_err(format!(
            "pixel buffer too small: {}x{height} stride {stride}, {} bytes",
            width,
            src.len()
        )));
    }
    let len = row_bytes * height;
    // SAFETY: zero is a valid `u8`, so a zeroed allocation is fully initialized.
    let mut out: Arc<[u8]> = unsafe { Arc::<[u8]>::new_zeroed_slice(len).assume_init() };
    // The Arc was just created, so it is unique: `make_mut` returns it without cloning.
    let dst = Arc::make_mut(&mut out);
    for (src_row, dst_row) in src.chunks(stride).zip(dst.chunks_exact_mut(row_bytes)) {
        let (src_px, _) = src_row[..row_bytes].as_chunks::<4>();
        let (dst_px, _) = dst_row.as_chunks_mut::<4>();
        for (&[b, g, r, a], d) in src_px.iter().zip(dst_px) {
            *d = [r, g, b, a];
        }
    }
    Ok(out)
}

/// Unlocks a pixel buffer's base address when dropped.
struct BaseAddressLock<'a>(&'a CVPixelBuffer);

impl Drop for BaseAddressLock<'_> {
    fn drop(&mut self) {
        // SAFETY: constructed only after a successful read-only lock of this buffer.
        unsafe { CVPixelBufferUnlockBaseAddress(self.0, CVPixelBufferLockFlags::ReadOnly) };
    }
}

fn pixel_buffer_to_frame(
    buf: &CVPixelBuffer,
    display: &DisplayInfo,
    at: Timestamp,
) -> Result<Arc<RgbaFrame>> {
    let format = CVPixelBufferGetPixelFormatType(buf);
    if format != kCVPixelFormatType_32BGRA {
        return Err(backend_err(format!(
            "unexpected pixel format {format:#010x}"
        )));
    }
    // SAFETY: `buf` is a valid, retained pixel buffer.
    let rc = unsafe { CVPixelBufferLockBaseAddress(buf, CVPixelBufferLockFlags::ReadOnly) };
    if rc != kCVReturnSuccess {
        return Err(backend_err(format!(
            "CVPixelBufferLockBaseAddress failed: {rc}"
        )));
    }
    let _guard = BaseAddressLock(buf);
    let (w, h, stride) = (
        CVPixelBufferGetWidth(buf),
        CVPixelBufferGetHeight(buf),
        CVPixelBufferGetBytesPerRow(buf),
    );
    let base = CVPixelBufferGetBaseAddress(buf);
    if base.is_null() {
        return Err(backend_err("pixel buffer has no base address"));
    }
    let len = stride
        .checked_mul(h)
        .ok_or_else(|| backend_err("frame size overflow"))?;
    // SAFETY: the base address is locked for reading until `_guard` drops at the end of
    // this function, and a non-planar buffer spans `bytes_per_row * height` bytes.
    let src = unsafe { std::slice::from_raw_parts(base.cast::<u8>(), len) };
    let pixels = bgra_to_rgba_packed(src, w, h, stride)?;

    let width = u32::try_from(w).map_err(|_| backend_err("frame too wide"))?;
    let height = u32::try_from(h).map_err(|_| backend_err("frame too tall"))?;
    let spec = FrameSpec::packed(width, height, display.scale_factor, display.id, at);
    Ok(Arc::new(RgbaFrame::new(spec, pixels)?))
}

// ---------------------------------------------------------------------------
// Per-display stream
// ---------------------------------------------------------------------------

fn shareable_content() -> Result<Retained<SCShareableContent>> {
    let (tx, rx) = mpsc::sync_channel(1);
    let handler = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            // SAFETY: SCK passes either a valid content object or a valid error (or null);
            // retaining keeps them alive after the callback returns.
            let result = match unsafe { Retained::retain(content) } {
                Some(c) => Ok(SendBox(c)),
                // SAFETY: as above.
                None => Err(unsafe { Retained::retain(error) }.map_or_else(
                    || backend_err("SCShareableContent returned nothing"),
                    |e| ns_error(&e),
                )),
            };
            let _ = tx.send(result);
        },
    );
    // SAFETY: the block has the signature SCK expects and is kept alive by SCK until called.
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
    match rx.recv_timeout(SCK_TIMEOUT) {
        Ok(r) => r.map(|b| b.0),
        Err(_) => Err(backend_err("timed out waiting for SCShareableContent")),
    }
}

/// A filter for `display` that leaves out every window of this process, which is how
/// the HUD stays out of the model's screenshots regardless of `NSWindowSharingNone`
/// (which ScreenCaptureKit does not reliably honour on recent macOS).
///
/// # Errors
/// While the HUD is live, fails if ScreenCaptureKit does not list this process:
/// capturing would then include the HUD, so capture fails closed instead.
fn own_windows_filter(
    content: &SCShareableContent,
    display: &SCDisplay,
) -> Result<Retained<SCContentFilter>> {
    let pid = i32::try_from(std::process::id()).unwrap_or(-1);
    // SAFETY: plain getters on valid SCK objects.
    let own: Vec<Retained<SCRunningApplication>> = unsafe { content.applications() }
        .iter()
        .filter(|app| unsafe { app.processID() } == pid)
        .collect();
    if own.is_empty() && hud::is_live() {
        return Err(backend_err(
            "cannot exclude the HUD from capture: ScreenCaptureKit does not list vardoger's windows yet",
        ));
    }
    let apps = NSArray::from_retained_slice(&own);
    let no_windows = NSArray::<SCWindow>::new();
    // SAFETY: initializing a freshly allocated filter with valid arguments.
    Ok(unsafe {
        SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
            SCContentFilter::alloc(),
            display,
            &apps,
            &no_windows,
        )
    })
}

/// Run an SCK method that reports completion through an `NSError*` block, and wait.
fn wait_for_completion(start: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>)) -> Result<()> {
    let (tx, rx) = mpsc::sync_channel(1);
    let handler = RcBlock::new(move |error: *mut NSError| {
        // SAFETY: SCK passes a valid error or null.
        let err = unsafe { Retained::retain(error) }.map(|e| ns_error(&e));
        let _ = tx.send(err);
    });
    start(&handler);
    match rx.recv_timeout(SCK_TIMEOUT) {
        Ok(None) => Ok(()),
        Ok(Some(e)) => Err(e),
        Err(_) => Err(backend_err("timed out waiting for ScreenCaptureKit")),
    }
}

struct DisplayStream {
    info: DisplayInfo,
    /// The HUD generation this stream's filter was built for.
    hud_generation: u64,
    shared: Arc<Shared>,
    stream: SendBox<Retained<SCStream>>,
    // Kept alive for as long as the stream may call into them.
    _output: SendBox<Retained<StreamOutput>>,
    _queue: SendBox<DispatchRetained<DispatchQueue>>,
}

impl DisplayStream {
    fn start(info: DisplayInfo) -> Result<Self> {
        let content = shareable_content()?;
        // SAFETY: plain getters on a valid SCShareableContent / SCDisplay.
        let display = unsafe { content.displays() }
            .iter()
            .find(|d| unsafe { d.displayID() } == info.id.0)
            .ok_or(PlatformError::UnknownDisplay(info.id))?;

        // Read the HUD generation *before* listing content, so windows created after
        // this point trigger another rebuild rather than slipping past the filter.
        let hud_generation = hud::generation();
        let filter = own_windows_filter(&content, &display)?;

        let (pw, ph) = info.pixel_size();
        let config = {
            // SAFETY: setters on a freshly created configuration with in-range values;
            // `kCGColorSpaceSRGB` is an immutable framework constant.
            unsafe {
                let c = SCStreamConfiguration::new();
                c.setWidth(pw as usize);
                c.setHeight(ph as usize);
                c.setPixelFormat(kCVPixelFormatType_32BGRA);
                c.setMinimumFrameInterval(CMTime::new(1, MAX_FPS));
                c.setQueueDepth(QUEUE_DEPTH);
                c.setShowsCursor(true);
                c.setColorSpaceName(kCGColorSpaceSRGB);
                c
            }
        };

        let shared = Arc::new(Shared::default());
        let output = StreamOutput::new(Arc::clone(&shared));
        let queue = DispatchQueue::new("dev.vardoger.capture", None);
        let delegate = ProtocolObject::<dyn SCStreamDelegate>::from_ref(&*output);
        // SAFETY: initializing a freshly allocated stream with valid filter/config; the
        // delegate is retained by us (`_output`) for the stream's lifetime.
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                Some(delegate),
            )
        };
        // SAFETY: `output` implements SCStreamOutput and `queue` is a valid serial queue;
        // both outlive the stream (held in the returned struct).
        unsafe {
            stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
        }
        .map_err(|e| ns_error(&e))?;
        // SAFETY: starting a fully configured stream with a valid completion block.
        wait_for_completion(|done| unsafe {
            stream.startCaptureWithCompletionHandler(Some(done));
        })?;

        let this = Self {
            info,
            hud_generation,
            shared,
            stream: SendBox(stream),
            _output: SendBox(output),
            _queue: SendBox(queue),
        };
        this.wait_for_first_frame()?;
        Ok(this)
    }

    fn wait_for_first_frame(&self) -> Result<()> {
        let guard = lock(&self.shared.state);
        let (s, _) = self
            .shared
            .frame_ready
            .wait_timeout_while(guard, FIRST_FRAME_TIMEOUT, |s| {
                s.latest.is_none() && s.stopped.is_none()
            })
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(reason) = &s.stopped {
            return Err(backend_err(format!("capture stream stopped: {reason}")));
        }
        if s.latest.is_none() {
            return Err(backend_err("no frame from ScreenCaptureKit within 3 s"));
        }
        Ok(())
    }

    fn is_stopped(&self) -> bool {
        lock(&self.shared.state).stopped.is_some()
    }

    fn latest_frame(&self) -> Result<Arc<RgbaFrame>> {
        let (buf, at) = {
            let s = lock(&self.shared.state);
            if let Some(reason) = &s.stopped {
                return Err(backend_err(format!("capture stream stopped: {reason}")));
            }
            let buf = s
                .latest
                .as_ref()
                .ok_or_else(|| backend_err("no frame yet"))?
                .0
                .clone();
            (buf, s.received_at)
        };
        // The lock is released: SCK can keep delivering while we convert.
        pixel_buffer_to_frame(&buf, &self.info, at)
    }
}

impl Drop for DisplayStream {
    fn drop(&mut self) {
        // SAFETY: stopping a stream we own; no completion handler needed.
        unsafe { self.stream.0.stopCaptureWithCompletionHandler(None) };
    }
}

// ---------------------------------------------------------------------------
// Public capturer
// ---------------------------------------------------------------------------

/// ScreenCaptureKit-backed [`ScreenCapturer`]. Streams start lazily on the first
/// `capture` of each display (typically 50–200 ms) and are restarted if the system
/// stops them (e.g. display reconfiguration).
#[derive(Default)]
pub struct MacCapturer {
    streams: Mutex<HashMap<DisplayId, Arc<DisplayStream>>>,
}

impl std::fmt::Debug for MacCapturer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ids: Vec<DisplayId> = lock(&self.streams).keys().copied().collect();
        f.debug_struct("MacCapturer")
            .field("active_streams", &ids)
            .finish()
    }
}

impl MacCapturer {
    pub fn new() -> Self {
        Self::default()
    }

    fn stream_for(&self, id: DisplayId) -> Result<Arc<DisplayStream>> {
        let mut streams = lock(&self.streams);
        if let Some(s) = streams.get(&id) {
            // A stream built before the HUD's windows existed cannot exclude them:
            // restart it with a fresh filter (a new stream never delivers old frames).
            if !s.is_stopped() && s.hud_generation == hud::generation() {
                return Ok(Arc::clone(s));
            }
            streams.remove(&id);
        }
        let info = displays::display(id)?;
        let stream = Arc::new(DisplayStream::start(info)?);
        streams.insert(id, Arc::clone(&stream));
        Ok(stream)
    }
}

impl ScreenCapturer for MacCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>> {
        displays::displays()
    }

    fn windows(&self) -> Result<Vec<WindowInfo>> {
        super::window::windows()
    }

    fn capture(&self, display: DisplayId) -> Result<Arc<RgbaFrame>> {
        if permissions::screen_recording() != PermissionStatus::Granted {
            permissions::request_screen_recording_once();
            return Err(permission_err());
        }
        self.stream_for(display)?.latest_frame()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_bgra_with_padding_to_packed_rgba() {
        // 2x2 BGRA, stride 12 (4 bytes padding per row), last row unpadded.
        let src = [
            1, 2, 3, 4, 5, 6, 7, 8, 0xEE, 0xEE, 0xEE, 0xEE, //
            9, 10, 11, 12, 13, 14, 15, 16,
        ];
        let out = bgra_to_rgba_packed(&src, 2, 2, 12).unwrap();
        assert_eq!(
            &*out,
            &[3, 2, 1, 4, 7, 6, 5, 8, 11, 10, 9, 12, 15, 14, 13, 16]
        );
    }

    #[test]
    fn rejects_short_or_malformed_buffers() {
        assert!(bgra_to_rgba_packed(&[0; 15], 2, 2, 8).is_err());
        assert!(
            bgra_to_rgba_packed(&[0; 16], 2, 2, 4).is_err(),
            "stride < row bytes"
        );
        assert!(bgra_to_rgba_packed(&[], 0, 0, 0).is_err());
    }

    /// Needs Screen Recording permission for the app running the tests.
    /// Run with `cargo test -p vardoger-platform -- --ignored`.
    #[test]
    #[ignore = "requires Screen Recording permission and a logged-in display"]
    fn captures_the_main_display() {
        let capturer = MacCapturer::new();
        let main = capturer
            .displays()
            .unwrap()
            .into_iter()
            .find(|d| d.is_primary)
            .unwrap();
        let frame = capturer.capture(main.id).unwrap();
        assert_eq!((frame.width(), frame.height()), main.pixel_size());
        assert!(frame.is_packed());
        let again = capturer.capture(main.id).unwrap();
        assert!(
            !again.shares_buffer_with(&frame),
            "each capture owns a fresh buffer"
        );
    }
}
