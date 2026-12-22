//! Display enumeration via CoreGraphics. Needs no permissions.

use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayIsBuiltin,
    CGDisplayIsMain, CGDisplayMode, CGError, CGGetActiveDisplayList,
};
use vardoger_core::{DisplayId, Rect};

use super::BACKEND;
use crate::{DisplayInfo, PlatformError, Result};

const MAX_DISPLAYS: u32 = 32;

fn active_display_ids() -> Result<Vec<CGDirectDisplayID>> {
    let mut ids = [0 as CGDirectDisplayID; MAX_DISPLAYS as usize];
    let mut count = 0u32;
    // SAFETY: `ids` has room for MAX_DISPLAYS entries and `count` is a valid u32.
    let err = unsafe { CGGetActiveDisplayList(MAX_DISPLAYS, ids.as_mut_ptr(), &raw mut count) };
    if err != CGError::Success {
        return Err(PlatformError::Backend {
            backend: BACKEND,
            message: format!("CGGetActiveDisplayList failed: {}", err.0),
        });
    }
    Ok(ids[..count.min(MAX_DISPLAYS) as usize].to_vec())
}

// CoreGraphics reports geometry as f64 points; display coordinates are far inside
// i32/u32 range, so rounding casts are exact enough.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn info_for(id: CGDirectDisplayID) -> DisplayInfo {
    let b = CGDisplayBounds(id);
    let bounds = Rect::new(
        b.origin.x.round() as i32,
        b.origin.y.round() as i32,
        b.size.width.round().max(0.0) as u32,
        b.size.height.round().max(0.0) as u32,
    );
    let mode = CGDisplayCopyDisplayMode(id);
    let points_w = CGDisplayMode::width(mode.as_deref());
    let pixels_w = CGDisplayMode::pixel_width(mode.as_deref());
    // Backing-store pixels per point (2.0 on Retina, including "scaled" modes).
    #[allow(clippy::cast_precision_loss)]
    let scale_factor = if points_w > 0 && pixels_w > 0 {
        pixels_w as f64 / points_w as f64
    } else {
        1.0
    };

    let name = if CGDisplayIsBuiltin(id) {
        "Built-in Display".to_owned()
    } else {
        format!("Display {id}")
    };
    DisplayInfo {
        id: DisplayId(id),
        name,
        bounds,
        scale_factor,
        is_primary: CGDisplayIsMain(id),
    }
}

pub fn displays() -> Result<Vec<DisplayInfo>> {
    Ok(active_display_ids()?.into_iter().map(info_for).collect())
}

pub fn display(id: DisplayId) -> Result<DisplayInfo> {
    if active_display_ids()?.contains(&id.0) {
        Ok(info_for(id.0))
    } else {
        Err(PlatformError::UnknownDisplay(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerates_at_least_one_display_with_sane_geometry() {
        let all = displays().unwrap();
        assert!(
            !all.is_empty(),
            "a Mac running tests has at least one active display"
        );
        assert_eq!(all.iter().filter(|d| d.is_primary).count(), 1, "{all:?}");
        for d in &all {
            assert!(d.bounds.width > 0 && d.bounds.height > 0, "{d:?}");
            assert!(d.scale_factor >= 1.0 && d.scale_factor <= 4.0, "{d:?}");
            assert_eq!(display(d.id).unwrap(), *d);
        }
        assert_eq!(
            display(DisplayId(u32::MAX)).unwrap_err(),
            PlatformError::UnknownDisplay(DisplayId(u32::MAX))
        );
    }
}
