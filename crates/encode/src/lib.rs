//! Downscale + JPEG-encode [`RgbaFrame`]s without copying their pixels.
//!
//! The encoder borrows the frame's shared buffer (`frame.pixels()`) directly:
//! - If the frame already fits within `max_edge_px`, the buffer goes straight to the
//!   JPEG encoder.
//! - Otherwise it is resized into a reusable scratch buffer owned by the
//!   [`JpegEncoder`], and that scratch buffer is encoded.
//!
//! In neither case is the full-resolution RGBA buffer cloned.

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use jpeg_encoder::{ColorType, Encoder};
use thiserror::Error;
use vardoger_core::{CaptureConfig, RgbaFrame};

/// The JPEG baseline format caps each dimension at 65535 pixels.
const JPEG_MAX_DIM: u32 = u16::MAX as u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeOptions {
    /// Longest edge of the output, in pixels. Frames already within it are not resized.
    pub max_edge_px: u32,
    /// JPEG quality, 1..=100.
    pub quality: u8,
}

impl From<&CaptureConfig> for EncodeOptions {
    fn from(c: &CaptureConfig) -> Self {
        Self {
            max_edge_px: c.max_edge_px,
            quality: c.jpeg_quality,
        }
    }
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self::from(&CaptureConfig::default())
    }
}

/// An encoded image plus the geometry needed to map its pixels back to the frame.
#[derive(Clone, PartialEq, Eq)]
pub struct EncodedJpeg {
    pub bytes: Vec<u8>,
    /// Output size in pixels.
    pub width: u32,
    pub height: u32,
    /// Size of the source frame in pixels.
    pub source_width: u32,
    pub source_height: u32,
}

impl EncodedJpeg {
    /// Whether the output was downscaled from the source frame.
    pub fn was_resized(&self) -> bool {
        (self.width, self.height) != (self.source_width, self.source_height)
    }
}

impl std::fmt::Debug for EncodedJpeg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncodedJpeg")
            .field("len", &self.bytes.len())
            .field("width", &self.width)
            .field("height", &self.height)
            .field("source_width", &self.source_width)
            .field("source_height", &self.source_height)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EncodeError {
    #[error("max_edge_px must be non-zero")]
    ZeroMaxEdge,
    #[error("quality {0} is out of range 1..=100")]
    InvalidQuality(u8),
    #[error(
        "frame rows are padded (stride {stride} != {row_bytes}); capturers must produce packed frames"
    )]
    UnpackedFrame { stride: usize, row_bytes: usize },
    #[error("output {width}x{height} exceeds the JPEG limit of 65535 per side")]
    TooLarge { width: u32, height: u32 },
    #[error("resize failed: {0}")]
    Resize(String),
    #[error("JPEG encoding failed: {0}")]
    Jpeg(String),
}

/// Output size that fits `(width, height)` within `max_edge` on its longest side,
/// preserving aspect ratio. Never upscales; never returns a zero dimension.
pub fn fit_within(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= max_edge || longest == 0 {
        return (width, height);
    }
    let scale = |v: u32| -> u32 {
        // Integer rounding of v * max_edge / longest. u64 cannot overflow here.
        let scaled =
            (u64::from(v) * u64::from(max_edge) + u64::from(longest) / 2) / u64::from(longest);
        u32::try_from(scaled).unwrap_or(u32::MAX).max(1)
    };
    (scale(width), scale(height))
}

/// A reusable encoder. Keeping one around reuses the resizer's internal buffers and the
/// downscale scratch buffer across frames.
pub struct JpegEncoder {
    options: EncodeOptions,
    resizer: Resizer,
    resize_options: ResizeOptions,
    scratch: Vec<u8>,
}

impl std::fmt::Debug for JpegEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JpegEncoder")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl JpegEncoder {
    /// # Errors
    /// [`EncodeError::ZeroMaxEdge`] or [`EncodeError::InvalidQuality`].
    pub fn new(options: EncodeOptions) -> Result<Self, EncodeError> {
        if options.max_edge_px == 0 {
            return Err(EncodeError::ZeroMaxEdge);
        }
        if !(1..=100).contains(&options.quality) {
            return Err(EncodeError::InvalidQuality(options.quality));
        }
        Ok(Self {
            options,
            resizer: Resizer::new(),
            // Screen captures are opaque, so skip alpha premultiplication (a full extra
            // pass). Bilinear is the best speed/legibility trade-off for UI text.
            resize_options: ResizeOptions::new()
                .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
                .use_alpha(false),
            scratch: Vec::new(),
        })
    }

    pub fn options(&self) -> EncodeOptions {
        self.options
    }

    /// Downscale (if needed) and encode `frame`. Borrows the frame's pixels; never
    /// copies the full-resolution buffer.
    ///
    /// # Errors
    /// [`EncodeError::UnpackedFrame`] for padded frames, [`EncodeError::TooLarge`] if the
    /// output exceeds JPEG limits, or a resize/encode failure.
    pub fn encode(&mut self, frame: &RgbaFrame) -> Result<EncodedJpeg, EncodeError> {
        if !frame.is_packed() {
            return Err(EncodeError::UnpackedFrame {
                stride: frame.stride(),
                row_bytes: frame.spec().row_bytes(),
            });
        }
        let (sw, sh) = (frame.width(), frame.height());
        let (dw, dh) = fit_within(sw, sh, self.options.max_edge_px);
        if dw > JPEG_MAX_DIM || dh > JPEG_MAX_DIM {
            return Err(EncodeError::TooLarge {
                width: dw,
                height: dh,
            });
        }

        let pixels: &[u8] = if (dw, dh) == (sw, sh) {
            frame.pixels()
        } else {
            let src = ImageRef::new(sw, sh, frame.pixels(), PixelType::U8x4)
                .map_err(|e| EncodeError::Resize(e.to_string()))?;
            let needed = dw as usize * dh as usize * 4;
            self.scratch.resize(needed, 0);
            let mut dst =
                Image::from_slice_u8(dw, dh, &mut self.scratch[..needed], PixelType::U8x4)
                    .map_err(|e| EncodeError::Resize(e.to_string()))?;
            self.resizer
                .resize(&src, &mut dst, &self.resize_options)
                .map_err(|e| EncodeError::Resize(e.to_string()))?;
            &self.scratch[..needed]
        };

        // Rough pre-size: screenshots typically compress to well under 1 byte/pixel.
        let mut bytes = Vec::with_capacity(dw as usize * dh as usize / 4);
        let (w16, h16) = (u16::try_from(dw), u16::try_from(dh));
        let (Ok(w16), Ok(h16)) = (w16, h16) else {
            return Err(EncodeError::TooLarge {
                width: dw,
                height: dh,
            });
        };
        Encoder::new(&mut bytes, self.options.quality)
            .encode(pixels, w16, h16, ColorType::Rgba)
            .map_err(|e| EncodeError::Jpeg(e.to_string()))?;

        Ok(EncodedJpeg {
            bytes,
            width: dw,
            height: dh,
            source_width: sw,
            source_height: sh,
        })
    }
}

/// Cheap structural check that `bytes` is a complete JPEG stream (SOI ... EOI) and
/// return its dimensions from the first SOF marker.
pub fn probe_jpeg(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[..2] != [0xFF, 0xD8] || bytes[bytes.len() - 2..] != [0xFF, 0xD9] {
        return None;
    }
    let mut i = 2;
    while i + 4 <= bytes.len() {
        if bytes[i] != 0xFF {
            return None;
        }
        let marker = bytes[i + 1];
        let len = usize::from(u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]));
        // SOF0..SOF15, excluding DHT (C4), JPG (C8), DAC (CC).
        if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let sof = bytes.get(i + 5..i + 9)?;
            let h = u32::from(u16::from_be_bytes([sof[0], sof[1]]));
            let w = u32::from(u16::from_be_bytes([sof[2], sof[3]]));
            return Some((w, h));
        }
        i += 2 + len;
    }
    None
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use vardoger_core::{DisplayId, FrameSpec, Timestamp};
    use zune_jpeg::JpegDecoder;

    use super::*;

    /// Left half red, right half blue, opaque.
    #[allow(clippy::cast_possible_truncation)]
    fn split_frame(w: u32, h: u32) -> RgbaFrame {
        let mut v = Vec::with_capacity(w as usize * h as usize * 4);
        for _ in 0..h {
            for x in 0..w {
                v.extend_from_slice(if x < w / 2 {
                    &[220, 20, 20, 255]
                } else {
                    &[20, 20, 220, 255]
                });
            }
        }
        RgbaFrame::new(
            FrameSpec::packed(w, h, 2.0, DisplayId(1), Timestamp::ZERO),
            v.into(),
        )
        .unwrap()
    }

    fn decode(bytes: &[u8]) -> (usize, usize, Vec<u8>) {
        let mut d = JpegDecoder::new(std::io::Cursor::new(bytes));
        let px = d.decode().unwrap();
        let (w, h) = d.dimensions().unwrap();
        (w, h, px)
    }

    fn close(a: u8, b: u8) -> bool {
        a.abs_diff(b) <= 24
    }

    #[test]
    fn fit_within_preserves_aspect_and_never_upscales() {
        assert_eq!(fit_within(2560, 1664, 1568), (1568, 1019));
        assert_eq!(fit_within(1664, 2560, 1568), (1019, 1568));
        assert_eq!(fit_within(1920, 1080, 1920), (1920, 1080));
        assert_eq!(fit_within(800, 600, 1568), (800, 600));
        assert_eq!(fit_within(10_000, 1, 100), (100, 1), "never zero");
        assert_eq!(fit_within(u32::MAX, u32::MAX, 256), (256, 256));
    }

    #[test]
    fn encodes_without_resize_when_within_limit() {
        let frame = split_frame(64, 32);
        let mut enc = JpegEncoder::new(EncodeOptions {
            max_edge_px: 64,
            quality: 90,
        })
        .unwrap();
        let out = enc.encode(&frame).unwrap();
        assert!(!out.was_resized());
        assert_eq!(probe_jpeg(&out.bytes), Some((64, 32)));
        let (w, h, px) = decode(&out.bytes);
        assert_eq!((w, h), (64, 32));
        // Decoded as RGB: sample the middle of each half.
        let at = |x: usize, y: usize| &px[(y * w + x) * 3..(y * w + x) * 3 + 3];
        assert!(
            close(at(8, 16)[0], 220) && close(at(8, 16)[2], 20),
            "left is red: {:?}",
            at(8, 16)
        );
        assert!(
            close(at(56, 16)[0], 20) && close(at(56, 16)[2], 220),
            "right is blue: {:?}",
            at(56, 16)
        );
    }

    #[test]
    fn downscales_to_max_edge_and_keeps_content() {
        let frame = split_frame(1280, 800);
        let mut enc = JpegEncoder::new(EncodeOptions {
            max_edge_px: 320,
            quality: 80,
        })
        .unwrap();
        let out = enc.encode(&frame).unwrap();
        assert!(out.was_resized());
        assert_eq!(
            (out.width, out.height, out.source_width, out.source_height),
            (320, 200, 1280, 800)
        );
        let (w, h, px) = decode(&out.bytes);
        assert_eq!((w, h), (320, 200));
        let at = |x: usize, y: usize| &px[(y * w + x) * 3..(y * w + x) * 3 + 3];
        assert!(close(at(40, 100)[0], 220), "{:?}", at(40, 100));
        assert!(close(at(280, 100)[2], 220), "{:?}", at(280, 100));
    }

    #[test]
    fn encoding_borrows_the_frame_buffer() {
        let frame = Arc::new(split_frame(640, 400));
        let buf = frame.shared_pixels();
        let before = Arc::strong_count(&buf);
        let mut enc = JpegEncoder::new(EncodeOptions {
            max_edge_px: 320,
            quality: 70,
        })
        .unwrap();
        enc.encode(&frame).unwrap();
        assert_eq!(
            Arc::strong_count(&buf),
            before,
            "encoder must not retain or clone the buffer"
        );
        assert!(std::ptr::eq(frame.pixels().as_ptr(), buf.as_ptr()));
    }

    #[test]
    fn encoder_is_reusable_across_sizes() {
        let mut enc = JpegEncoder::new(EncodeOptions {
            max_edge_px: 100,
            quality: 70,
        })
        .unwrap();
        assert_eq!(enc.encode(&split_frame(400, 200)).unwrap().width, 100);
        assert_eq!(enc.encode(&split_frame(50, 300)).unwrap().height, 100);
        assert_eq!(enc.encode(&split_frame(60, 40)).unwrap().width, 60);
    }

    #[test]
    fn rejects_padded_frames_and_bad_options() {
        let spec = FrameSpec {
            stride: 12,
            ..FrameSpec::packed(2, 2, 1.0, DisplayId(1), Timestamp::ZERO)
        };
        let frame = RgbaFrame::new(spec, vec![0u8; 20].into()).unwrap();
        let mut enc = JpegEncoder::new(EncodeOptions::default()).unwrap();
        assert!(matches!(
            enc.encode(&frame),
            Err(EncodeError::UnpackedFrame {
                stride: 12,
                row_bytes: 8
            })
        ));
        assert_eq!(
            JpegEncoder::new(EncodeOptions {
                max_edge_px: 0,
                quality: 80
            })
            .unwrap_err(),
            EncodeError::ZeroMaxEdge
        );
        assert_eq!(
            JpegEncoder::new(EncodeOptions {
                max_edge_px: 10,
                quality: 0
            })
            .unwrap_err(),
            EncodeError::InvalidQuality(0)
        );
    }

    #[test]
    fn probe_rejects_truncated_streams() {
        let out = JpegEncoder::new(EncodeOptions::default())
            .unwrap()
            .encode(&split_frame(16, 16))
            .unwrap();
        assert_eq!(probe_jpeg(&out.bytes), Some((16, 16)));
        assert_eq!(probe_jpeg(&out.bytes[..out.bytes.len() - 1]), None);
        assert_eq!(probe_jpeg(b"not a jpeg"), None);
        assert_eq!(probe_jpeg(&[]), None);
    }
}
