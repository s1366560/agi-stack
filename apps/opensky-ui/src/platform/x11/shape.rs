//! XShape rounded-rectangle input-mask scanline generator ensuring surrounding
//! transparent pixels outside the Floating Pill, Quick Panel, and Approval Card
//! pass clicks directly through to underlying desktop windows.

use x11rb::protocol::xproto::Rectangle;

/// Generates coalesced horizontal XShape scanline rectangles matching the exact
/// pixel-center silhouette of a rounded rectangle `(width, height, radius_px)`.
pub fn rounded_rect_scanlines(width: u32, height: u32, radius_px: f32) -> Vec<Rectangle> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let w = width.min(u32::from(u16::MAX));
    let h = height.min(u32::from(u16::MAX));
    let r = radius_px.clamp(0.0, (w as f32) * 0.5).min((h as f32) * 0.5);

    if r < 1.0 {
        return vec![Rectangle {
            x: 0,
            y: 0,
            width: w as u16,
            height: h as u16,
        }];
    }

    let r_sq = r * r;
    let mut rects: Vec<Rectangle> = Vec::with_capacity(h as usize);

    for y in 0..h {
        let py = y as f32 + 0.5;
        let dy = if py < r {
            r - py
        } else if py > (h as f32) - r {
            py - ((h as f32) - r)
        } else {
            0.0
        };
        if dy > r {
            continue;
        }
        let inset = if dy == 0.0 {
            0_u32
        } else {
            let dx = (r_sq - dy * dy).max(0.0).sqrt();
            (r - dx - 0.5).max(0.0).ceil() as u32
        };
        if inset.saturating_mul(2) >= w {
            continue;
        }
        let rx = inset as i16;
        let rw = (w - inset * 2) as u16;
        let ry = y as i16;

        if let Some(prev) = rects.last_mut() {
            if prev.x == rx
                && prev.width == rw
                && i32::from(prev.y) + i32::from(prev.height) == i32::from(ry)
            {
                prev.height = prev.height.saturating_add(1);
                continue;
            }
        }
        rects.push(Rectangle {
            x: rx,
            y: ry,
            width: rw,
            height: 1,
        });
    }

    rects
}

/// Returns `true` if pixel coordinate `(x, y)` lies inside any rectangle in
/// `rects`.
#[cfg(test)]
pub fn scanlines_contain_point(rects: &[Rectangle], x: i32, y: i32) -> bool {
    rects.iter().any(|r| {
        let rx = i32::from(r.x);
        let ry = i32::from(r.y);
        let rw = i32::from(r.width);
        let rh = i32::from(r.height);
        x >= rx && x < rx + rw && y >= ry && y < ry + rh
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_rect_scanlines_cover_pill_and_exclude_corners() {
        let width = 440_u32;
        let height = 48_u32;
        let radius = 24.0_f32;
        let rects = rounded_rect_scanlines(width, height, radius);
        assert!(!rects.is_empty(), "scanlines must cover the pill interior");

        // All four extreme bounding-box corners must be excluded for click-through.
        for (cx, cy) in [
            (0, 0),
            (width as i32 - 1, 0),
            (0, height as i32 - 1),
            (width as i32 - 1, height as i32 - 1),
        ] {
            assert!(
                !scanlines_contain_point(&rects, cx, cy),
                "corner ({cx}, {cy}) must not capture clicks"
            );
        }

        // Pill interior and horizontal middle band must be fully covered.
        assert!(scanlines_contain_point(&rects, 0, (height / 2) as i32));
        assert!(scanlines_contain_point(
            &rects,
            width as i32 - 1,
            (height / 2) as i32
        ));
        assert!(scanlines_contain_point(
            &rects,
            (width / 2) as i32,
            (height / 2) as i32
        ));
        assert!(scanlines_contain_point(&rects, (width / 2) as i32, 0));
        assert!(scanlines_contain_point(
            &rects,
            (width / 2) as i32,
            height as i32 - 1
        ));
    }

    #[test]
    fn zero_radius_coalesces_into_single_rectangle() {
        let rects = rounded_rect_scanlines(100, 40, 0.0);
        assert_eq!(rects.len(), 1);
        assert_eq!(
            (rects[0].x, rects[0].y, rects[0].width, rects[0].height),
            (0, 0, 100, 40)
        );
    }
}
