//! Mapping between screenshot pixels (what the agent sees) and logical desktop points
//! (what the daemon takes).

use vardoger_core::{Action, DisplayId, Point, Rect};

/// The geometry of one observation: which display, where it is on the desktop, and
/// the size of the image the agent was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct View {
    pub display: DisplayId,
    /// Display bounds in logical desktop points.
    pub bounds: Rect,
    pub image_width: u32,
    pub image_height: u32,
}

/// `v * num / den`, rounded to nearest. Inputs are display-sized, so i64 cannot overflow.
fn scale(v: i64, num: u32, den: u32) -> i64 {
    let (num, den) = (i64::from(num), i64::from(den.max(1)));
    let p = v * num;
    if p >= 0 {
        (p + den / 2) / den
    } else {
        (p - den / 2) / den
    }
}

fn to_i32(v: i64) -> i32 {
    i32::try_from(v).unwrap_or(if v < 0 { i32::MIN } else { i32::MAX })
}

impl View {
    /// Map a screenshot pixel to a desktop point. Pixels outside the image are refused:
    /// they are almost always a misread of the screenshot.
    pub fn to_logical(self, p: Point) -> Result<Point, String> {
        let inside = |v: i32, max: u32| u32::try_from(v).is_ok_and(|v| v < max);
        if !inside(p.x, self.image_width) || !inside(p.y, self.image_height) {
            return Err(format!(
                "({}, {}) is outside the {}x{} screenshot",
                p.x, p.y, self.image_width, self.image_height
            ));
        }
        Ok(Point::new(
            to_i32(
                i64::from(self.bounds.origin.x)
                    + scale(i64::from(p.x), self.bounds.width, self.image_width),
            ),
            to_i32(
                i64::from(self.bounds.origin.y)
                    + scale(i64::from(p.y), self.bounds.height, self.image_height),
            ),
        ))
    }

    /// Map a desktop point to screenshot pixels (may fall outside the image).
    pub fn to_image(self, p: Point) -> Point {
        Point::new(
            to_i32(scale(
                i64::from(p.x) - i64::from(self.bounds.origin.x),
                self.image_width,
                self.bounds.width,
            )),
            to_i32(scale(
                i64::from(p.y) - i64::from(self.bounds.origin.y),
                self.image_height,
                self.bounds.height,
            )),
        )
    }

    pub fn rect_to_logical(self, r: Rect) -> Result<Rect, String> {
        let origin = self.to_logical(r.origin)?;
        let len = |v: u32, num: u32, den: u32| {
            u32::try_from(scale(i64::from(v), num, den)).unwrap_or(u32::MAX)
        };
        Ok(Rect {
            origin,
            width: len(r.width, self.bounds.width, self.image_width),
            height: len(r.height, self.bounds.height, self.image_height),
        })
    }

    pub fn rect_to_image(self, r: Rect) -> Rect {
        let len = |v: u32, num: u32, den: u32| {
            u32::try_from(scale(i64::from(v), num, den)).unwrap_or(u32::MAX)
        };
        Rect {
            origin: self.to_image(r.origin),
            width: len(r.width, self.image_width, self.bounds.width),
            height: len(r.height, self.image_height, self.bounds.height),
        }
    }
}

/// Apply `f` to every point an action targets.
pub fn map_points(
    action: Action,
    f: impl Fn(Point) -> Result<Point, String>,
) -> Result<Action, String> {
    Ok(match action {
        Action::Click {
            at,
            button,
            modifiers,
        } => Action::Click {
            at: f(at)?,
            button,
            modifiers,
        },
        Action::DoubleClick {
            at,
            button,
            modifiers,
        } => Action::DoubleClick {
            at: f(at)?,
            button,
            modifiers,
        },
        Action::Move {
            to,
            modifiers,
            duration_ms,
        } => Action::Move {
            to: f(to)?,
            modifiers,
            duration_ms,
        },
        Action::Scroll {
            at,
            dx,
            dy,
            modifiers,
        } => Action::Scroll {
            at: f(at)?,
            dx,
            dy,
            modifiers,
        },
        other @ (Action::Type { .. } | Action::KeyCombo { .. } | Action::FocusWindow { .. }) => {
            other
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1512x982-point display at (-1512, 0) shown as a 1568x1018 image.
    fn view() -> View {
        View {
            display: DisplayId(2),
            bounds: Rect::new(-1512, 0, 1512, 982),
            image_width: 1568,
            image_height: 1018,
        }
    }

    #[test]
    fn corners_map_to_display_edges() {
        let v = view();
        assert_eq!(
            v.to_logical(Point::new(0, 0)).unwrap(),
            Point::new(-1512, 0)
        );
        let far = v.to_logical(Point::new(1567, 1017)).unwrap();
        assert!(far.x < 0 && far.x >= -2, "{far:?}");
        assert!((980..982).contains(&far.y), "{far:?}");
    }

    #[test]
    fn round_trip_is_within_a_pixel() {
        let v = view();
        for p in [
            Point::new(10, 20),
            Point::new(784, 509),
            Point::new(1500, 1000),
        ] {
            let back = v.to_image(v.to_logical(p).unwrap());
            assert!(back.chebyshev_distance(p) <= 1, "{p:?} -> {back:?}");
        }
    }

    #[test]
    fn outside_the_image_is_refused() {
        let v = view();
        for p in [
            Point::new(-1, 5),
            Point::new(5, -1),
            Point::new(1568, 5),
            Point::new(5, 1018),
        ] {
            assert!(v.to_logical(p).is_err(), "{p:?}");
        }
    }

    #[test]
    fn identity_when_image_matches_points() {
        let v = View {
            display: DisplayId(1),
            bounds: Rect::new(0, 0, 640, 400),
            image_width: 640,
            image_height: 400,
        };
        assert_eq!(
            v.to_logical(Point::new(123, 45)).unwrap(),
            Point::new(123, 45)
        );
        assert_eq!(
            v.rect_to_logical(Rect::new(1, 2, 30, 40)).unwrap(),
            Rect::new(1, 2, 30, 40)
        );
    }

    #[test]
    fn map_points_touches_only_pointer_actions() {
        let shift = |p: Point| Ok(Point::new(p.x + 1, p.y + 1));
        let click: Action =
            serde_json::from_str(r#"{"action":"click","at":{"x":1,"y":2}}"#).unwrap();
        assert_eq!(
            map_points(click, shift).unwrap(),
            serde_json::from_str::<Action>(r#"{"action":"click","at":{"x":2,"y":3}}"#).unwrap()
        );
        let typed: Action = serde_json::from_str(r#"{"action":"type","text":"hi"}"#).unwrap();
        assert_eq!(map_points(typed.clone(), shift).unwrap(), typed);
    }
}
