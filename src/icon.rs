//! The menu-bar icon, drawn in code.
//!
//! A template image: macOS uses only the alpha channel and recolours it, so
//! one asset looks right in light mode, dark mode, and when the menu bar is
//! dimmed. Drawing it as a signed-distance field keeps the edges clean at
//! 2x without shipping a PNG.

/// Pixels per point. The icon is 44px square and drawn at 22pt, which sits
/// correctly against the other menu-bar items.
const SCALE: f64 = 2.0;
const SIZE: u32 = 44;

/// A clipboard outline with three lines inside it — a clipboard that holds a
/// list, which is what this is.
fn coverage(px: f32, py: f32, size: f32) -> f32 {
    // Work in a 0..1 space, then scale distances back to pixels so the
    // antialiasing band is one pixel wide at any size.
    let x = px / size;
    let y = py / size;

    fn round_rect(x: f32, y: f32, cx: f32, cy: f32, half_w: f32, half_h: f32, radius: f32) -> f32 {
        let qx = (x - cx).abs() - (half_w - radius);
        let qy = (y - cy).abs() - (half_h - radius);
        let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
        outside + qx.max(qy).min(0.0) - radius
    }

    let body = round_rect(x, y, 0.5, 0.55, 0.30, 0.39, 0.085).abs() - 0.035;
    let clip_tab = round_rect(x, y, 0.5, 0.175, 0.105, 0.075, 0.045);
    let bar1 = round_rect(x, y, 0.5, 0.44, 0.155, 0.028, 0.028);
    let bar2 = round_rect(x, y, 0.5, 0.575, 0.155, 0.028, 0.028);
    let bar3 = round_rect(x, y, 0.5, 0.71, 0.155, 0.028, 0.028);

    // Union: the nearest of the shapes decides.
    let sd = body.min(clip_tab).min(bar1).min(bar2).min(bar3);
    // Convert the normalised distance to pixels, then fade across one pixel.
    let sd_px = sd * size;
    (0.5 - sd_px).clamp(0.0, 1.0)
}

pub fn rgba() -> Vec<u8> {
    let mut out = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for row in 0..SIZE {
        for col in 0..SIZE {
            let alpha = coverage(col as f32 + 0.5, row as f32 + 0.5, SIZE as f32);
            out.extend_from_slice(&[0, 0, 0, (alpha * 255.0).round() as u8]);
        }
    }
    out
}

pub fn tray_icon() -> Result<tray_icon::Icon, tray_icon::BadIcon> {
    tray_icon::Icon::from_rgba_with_scale(rgba(), SIZE, SIZE, SCALE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_buffer_is_the_right_shape() {
        assert_eq!(rgba().len(), (SIZE * SIZE * 4) as usize);
    }

    #[test]
    fn the_corners_are_transparent_and_the_middle_is_inked() {
        let data = rgba();
        let alpha = |col: u32, row: u32| data[((row * SIZE + col) * 4 + 3) as usize];
        assert_eq!(alpha(0, 0), 0);
        assert_eq!(alpha(SIZE - 1, 0), 0);
        assert_eq!(alpha(0, SIZE - 1), 0);
        // The clip tab is a solid block near the top centre.
        assert!(alpha(SIZE / 2, (SIZE as f32 * 0.175) as u32) > 200);
    }

    #[test]
    fn colour_channels_stay_zero_because_it_is_a_template_image() {
        let data = rgba();
        for pixel in data.chunks_exact(4) {
            assert_eq!(&pixel[0..3], &[0, 0, 0]);
        }
    }
}
