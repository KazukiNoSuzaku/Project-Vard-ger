//! Coordinates and identifiers.
//!
//! All [`Point`]s and [`Rect`]s are in **logical desktop coordinates**: the OS's
//! DPI-independent virtual-desktop space (points on macOS, DIPs on Windows). Mapping
//! from screenshot pixels to logical coordinates, and from logical to physical
//! pixels for injection, is the daemon's and backend's job respectively.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A point in logical desktop coordinates. May be negative on multi-monitor layouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Point {
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    /// Chebyshev (max-axis) distance, in logical pixels. Used for takeover deadbands.
    pub const fn chebyshev_distance(self, other: Self) -> u32 {
        let dx = self.x.abs_diff(other.x);
        let dy = self.y.abs_diff(other.y);
        if dx > dy { dx } else { dy }
    }
}

/// An axis-aligned rectangle in logical desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Rect {
    pub origin: Point,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            origin: Point::new(x, y),
            width,
            height,
        }
    }

    /// The centre point (rounded toward the origin).
    pub fn center(&self) -> Point {
        let half = |n: u32| i32::try_from(n / 2).unwrap_or(i32::MAX);
        Point::new(
            self.origin.x.saturating_add(half(self.width)),
            self.origin.y.saturating_add(half(self.height)),
        )
    }

    /// Whether `p` lies inside this rect (left/top inclusive, right/bottom exclusive).
    pub fn contains(&self, p: Point) -> bool {
        let (x0, y0) = (i64::from(self.origin.x), i64::from(self.origin.y));
        let (px, py) = (i64::from(p.x), i64::from(p.y));
        px >= x0 && py >= y0 && px < x0 + i64::from(self.width) && py < y0 + i64::from(self.height)
    }
}

/// Opaque, backend-assigned display identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DisplayId(pub u32);

/// Opaque, backend-assigned window identifier (HWND, `CGWindowID`, X11 window, ...).
///
/// Windows are always targeted by id, never by title: titles are ambiguous.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WindowId(pub u64);

impl fmt::Display for DisplayId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "display:{}", self.0)
    }
}

impl fmt::Display for WindowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "window:{:#x}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_center_is_inside() {
        let r = Rect::new(10, 20, 31, 10);
        assert_eq!(r.center(), Point::new(25, 25));
        assert!(r.contains(r.center()));
        assert_eq!(Rect::new(i32::MAX, 0, 10, 0).center().x, i32::MAX);
    }

    #[test]
    fn chebyshev_distance_uses_max_axis() {
        assert_eq!(Point::new(0, 0).chebyshev_distance(Point::new(3, -7)), 7);
        assert_eq!(
            Point::new(i32::MIN, 0).chebyshev_distance(Point::new(i32::MAX, 0)),
            u32::MAX
        );
    }

    #[test]
    fn rect_contains_is_half_open() {
        let r = Rect::new(-10, -10, 20, 20);
        assert!(r.contains(Point::new(-10, -10)));
        assert!(r.contains(Point::new(9, 9)));
        assert!(!r.contains(Point::new(10, 0)));
        assert!(!r.contains(Point::new(0, 10)));
        assert!(!Rect::new(0, 0, 0, 0).contains(Point::new(0, 0)));
    }

    #[test]
    fn rect_contains_does_not_overflow() {
        let r = Rect::new(i32::MAX, i32::MAX, u32::MAX, u32::MAX);
        assert!(r.contains(Point::new(i32::MAX, i32::MAX)));
    }
}
