//! Zero-copy screen frames.
//!
//! An [`RgbaFrame`] owns its pixels through an `Arc<[u8]>`. Cloning a frame only bumps
//! a reference count; the pixel buffer is never duplicated. Capture backends write
//! directly into the shared buffer, and downscaling/JPEG encoding read from it.

use std::fmt;
use std::sync::Arc;

use thiserror::Error;

use crate::geometry::DisplayId;
use crate::time::Timestamp;

/// Bytes per pixel (R, G, B, A).
pub const BYTES_PER_PIXEL: usize = 4;

/// Metadata describing the layout of an RGBA pixel buffer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameSpec {
    /// Width in physical pixels.
    pub width: u32,
    /// Height in physical pixels.
    pub height: u32,
    /// Bytes from the start of one row to the start of the next (`>= width * 4`).
    /// Backends such as DXGI hand out padded rows, so this is not assumed to be tight.
    pub stride: usize,
    /// Physical pixels per logical point (e.g. 2.0 on a Retina display).
    pub scale_factor: f64,
    /// Display the frame was captured from.
    pub display: DisplayId,
    /// When the frame was captured.
    pub captured_at: Timestamp,
}

impl FrameSpec {
    /// A tightly packed spec (`stride == width * 4`).
    pub fn packed(
        width: u32,
        height: u32,
        scale_factor: f64,
        display: DisplayId,
        captured_at: Timestamp,
    ) -> Self {
        Self {
            width,
            height,
            stride: width as usize * BYTES_PER_PIXEL,
            scale_factor,
            display,
            captured_at,
        }
    }

    /// Bytes of pixel data in one row, excluding padding.
    pub fn row_bytes(&self) -> usize {
        self.width as usize * BYTES_PER_PIXEL
    }

    /// Minimum buffer length that holds this layout (the last row needs no padding).
    ///
    /// # Errors
    /// Returns [`FrameError`] if the spec is degenerate or its size overflows `usize`.
    pub fn required_len(&self) -> Result<usize, FrameError> {
        if self.width == 0 || self.height == 0 {
            return Err(FrameError::EmptyDimensions {
                width: self.width,
                height: self.height,
            });
        }
        if !self.scale_factor.is_finite() || self.scale_factor <= 0.0 {
            return Err(FrameError::InvalidScaleFactor(self.scale_factor));
        }
        let row_bytes = (self.width as usize)
            .checked_mul(BYTES_PER_PIXEL)
            .ok_or(FrameError::Overflow)?;
        if self.stride < row_bytes {
            return Err(FrameError::StrideTooSmall {
                stride: self.stride,
                row_bytes,
            });
        }
        self.stride
            .checked_mul(self.height as usize - 1)
            .and_then(|n| n.checked_add(row_bytes))
            .ok_or(FrameError::Overflow)
    }
}

/// Errors constructing an [`RgbaFrame`].
#[derive(Debug, Clone, PartialEq, Error)]
pub enum FrameError {
    #[error("frame dimensions must be non-zero (got {width}x{height})")]
    EmptyDimensions { width: u32, height: u32 },
    #[error("scale factor must be finite and positive (got {0})")]
    InvalidScaleFactor(f64),
    #[error("stride {stride} is smaller than a row of pixels ({row_bytes} bytes)")]
    StrideTooSmall { stride: usize, row_bytes: usize },
    #[error("pixel buffer too short: need {required} bytes, got {actual}")]
    BufferTooShort { required: usize, actual: usize },
    #[error("frame size overflows usize")]
    Overflow,
}

/// A captured RGBA8 frame backed by a shared, immutable pixel buffer.
///
/// `Clone` is O(1) and shares the buffer. Pipelines should still pass frames as
/// `Arc<RgbaFrame>` so metadata is shared too.
#[derive(Clone)]
pub struct RgbaFrame {
    spec: FrameSpec,
    pixels: Arc<[u8]>,
}

impl RgbaFrame {
    /// Wrap an existing shared buffer. No pixel data is copied.
    ///
    /// # Errors
    /// Returns [`FrameError`] if the spec is invalid or the buffer is shorter than the
    /// layout requires.
    pub fn new(spec: FrameSpec, pixels: Arc<[u8]>) -> Result<Self, FrameError> {
        let required = spec.required_len()?;
        if pixels.len() < required {
            return Err(FrameError::BufferTooShort {
                required,
                actual: pixels.len(),
            });
        }
        Ok(Self { spec, pixels })
    }

    pub fn spec(&self) -> &FrameSpec {
        &self.spec
    }

    pub fn width(&self) -> u32 {
        self.spec.width
    }

    pub fn height(&self) -> u32 {
        self.spec.height
    }

    pub fn stride(&self) -> usize {
        self.spec.stride
    }

    pub fn scale_factor(&self) -> f64 {
        self.spec.scale_factor
    }

    pub fn display(&self) -> DisplayId {
        self.spec.display
    }

    pub fn captured_at(&self) -> Timestamp {
        self.spec.captured_at
    }

    /// Whether rows are tightly packed, so [`Self::pixels`] can be fed directly to
    /// encoders that expect contiguous RGBA.
    pub fn is_packed(&self) -> bool {
        self.spec.stride == self.spec.row_bytes()
    }

    /// The raw buffer, including any row padding.
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Another handle to the same buffer (reference-count bump, no copy).
    pub fn shared_pixels(&self) -> Arc<[u8]> {
        Arc::clone(&self.pixels)
    }

    /// Whether two frames share the same underlying pixel allocation.
    pub fn shares_buffer_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.pixels, &other.pixels)
    }

    /// Pixel bytes of row `y`, without padding.
    pub fn row(&self, y: u32) -> Option<&[u8]> {
        if y >= self.spec.height {
            return None;
        }
        let start = y as usize * self.spec.stride;
        self.pixels.get(start..start + self.spec.row_bytes())
    }

    /// The RGBA value at `(x, y)`.
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.spec.width {
            return None;
        }
        let i = x as usize * BYTES_PER_PIXEL;
        let px = self.row(y)?.get(i..i + BYTES_PER_PIXEL)?;
        Some([px[0], px[1], px[2], px[3]])
    }

    /// Iterator over rows, each without padding.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = &[u8]> + '_ {
        let row_bytes = self.spec.row_bytes();
        let stride = self.spec.stride;
        (0..self.spec.height as usize)
            .map(move |y| &self.pixels[y * stride..y * stride + row_bytes])
    }
}

impl fmt::Debug for RgbaFrame {
    // Never dump pixel data into logs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RgbaFrame")
            .field("spec", &self.spec)
            .field("buffer_len", &self.pixels.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(w: u32, h: u32) -> FrameSpec {
        FrameSpec::packed(w, h, 1.0, DisplayId(0), Timestamp::ZERO)
    }

    #[allow(clippy::cast_possible_truncation)] // test pattern wraps coordinates into u8 on purpose
    fn gradient(w: u32, h: u32) -> Arc<[u8]> {
        let mut v = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h {
            for x in 0..w {
                v.extend_from_slice(&[x as u8, y as u8, 7, 255]);
            }
        }
        v.into()
    }

    #[test]
    fn clone_shares_buffer() {
        let f = RgbaFrame::new(spec(4, 3), gradient(4, 3)).unwrap();
        let g = f.clone();
        assert!(f.shares_buffer_with(&g));
        assert!(Arc::ptr_eq(&f.shared_pixels(), &g.shared_pixels()));
        assert_eq!(Arc::strong_count(&f.shared_pixels()), 3); // f, g, and the temporary
    }

    #[test]
    fn new_does_not_copy_input_buffer() {
        let buf = gradient(2, 2);
        let f = RgbaFrame::new(spec(2, 2), Arc::clone(&buf)).unwrap();
        assert!(std::ptr::eq(f.pixels().as_ptr(), buf.as_ptr()));
    }

    #[test]
    fn pixel_access() {
        let f = RgbaFrame::new(spec(4, 3), gradient(4, 3)).unwrap();
        assert_eq!(f.pixel(3, 2), Some([3, 2, 7, 255]));
        assert_eq!(f.pixel(4, 0), None);
        assert_eq!(f.pixel(0, 3), None);
        assert_eq!(f.rows().len(), 3);
        assert!(f.is_packed());
    }

    #[test]
    fn padded_stride_is_respected() {
        // 2x2 frame with 4 bytes of padding per row; last row unpadded.
        let s = FrameSpec {
            stride: 12,
            ..spec(2, 2)
        };
        let buf: Arc<[u8]> = vec![
            1, 1, 1, 1, 2, 2, 2, 2, 0xEE, 0xEE, 0xEE, 0xEE, 3, 3, 3, 3, 4, 4, 4, 4,
        ]
        .into();
        let f = RgbaFrame::new(s, buf).unwrap();
        assert!(!f.is_packed());
        assert_eq!(f.row(1), Some(&[3, 3, 3, 3, 4, 4, 4, 4][..]));
        assert_eq!(f.pixel(1, 0), Some([2, 2, 2, 2]));
        assert!(f.rows().all(|r| r.len() == 8 && !r.contains(&0xEE)));
    }

    #[test]
    fn rejects_invalid_specs() {
        let ok = gradient(2, 2);
        assert!(matches!(
            RgbaFrame::new(spec(0, 2), ok.clone()),
            Err(FrameError::EmptyDimensions { .. })
        ));
        assert!(matches!(
            RgbaFrame::new(
                FrameSpec {
                    stride: 7,
                    ..spec(2, 2)
                },
                ok.clone()
            ),
            Err(FrameError::StrideTooSmall { .. })
        ));
        assert!(matches!(
            RgbaFrame::new(
                FrameSpec {
                    scale_factor: f64::NAN,
                    ..spec(2, 2)
                },
                ok.clone()
            ),
            Err(FrameError::InvalidScaleFactor(_))
        ));
        assert!(matches!(
            RgbaFrame::new(
                FrameSpec {
                    scale_factor: 0.0,
                    ..spec(2, 2)
                },
                ok.clone()
            ),
            Err(FrameError::InvalidScaleFactor(_))
        ));
        assert_eq!(
            RgbaFrame::new(spec(3, 2), ok).unwrap_err(),
            FrameError::BufferTooShort {
                required: 24,
                actual: 16
            }
        );
        assert_eq!(
            FrameSpec {
                stride: usize::MAX,
                ..spec(1, 3)
            }
            .required_len(),
            Err(FrameError::Overflow)
        );
    }

    #[test]
    fn debug_omits_pixels() {
        let f = RgbaFrame::new(spec(2, 2), gradient(2, 2)).unwrap();
        let s = format!("{f:?}");
        assert!(s.contains("buffer_len: 16"));
        assert!(!s.contains("255"));
    }
}
