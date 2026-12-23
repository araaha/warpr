//! The pure parts of `--pick`: writing a colour out and placing the lens.

use crate::config::ColorFormat;

/// A colour as `--pick` hands it over.
pub fn format(format: ColorFormat, (r, g, b): (u8, u8, u8)) -> String {
    match format {
        ColorFormat::Hex => format!("#{r:02x}{g:02x}{b:02x}"),
        ColorFormat::Rgb => format!("rgb({r}, {g}, {b})"),
        ColorFormat::Hsl => {
            let [rf, gf, bf] = [r, g, b].map(|c| c as f64 / 255.0);
            let max = rf.max(gf).max(bf);
            let min = rf.min(gf).min(bf);
            let (d, l) = (max - min, (max + min) / 2.0);
            let (h, s) = if d == 0.0 {
                (0.0, 0.0)
            } else {
                let h = if max == rf {
                    ((gf - bf) / d).rem_euclid(6.0)
                } else if max == gf {
                    (bf - rf) / d + 2.0
                } else {
                    (rf - gf) / d + 4.0
                };
                (h * 60.0, d / (1.0 - (2.0 * l - 1.0).abs()))
            };
            format!(
                "hsl({}, {}%, {}%)",
                h.round() as u32 % 360,
                (s * 100.0).round(),
                (l * 100.0).round()
            )
        }
    }
}

/// Where the lens goes, in device pixels: a square of magnified pixels inside a border, with the
/// label under it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Lens {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// Device pixels per source pixel.
    pub zoom: i32,
}

/// Places the lens `gap` pixels from the `target` pixel, on screen and never over the target,
/// flipping sides near the edges. The zoom shrinks on a screen too small for it; `None` if even
/// then there is no room.
pub fn place(
    screen: (i32, i32),
    target: (i32, i32),
    pixels: i32,
    zoom: i32,
    border: i32,
    label: (i32, i32),
    gap: i32,
) -> Option<Lens> {
    // Along one axis: past the target, else before it, else wherever it fits (and then the other
    // axis has to keep clear of the target).
    let side = |t: i32, len: i32, limit: i32| {
        if t + 1 + gap + len <= limit {
            (t + 1 + gap, true)
        } else if t - gap - len >= 0 {
            (t - gap - len, true)
        } else {
            ((t - len / 2).clamp(0, limit - len), false)
        }
    };
    (1..=zoom).rev().find_map(|zoom| {
        let square = pixels * zoom + 2 * border;
        let (width, height) = (square.max(label.0), square + label.1);
        if width > screen.0 || height > screen.1 {
            return None;
        }
        let (x, clear_x) = side(target.0, width, screen.0);
        let (y, clear_y) = side(target.1, height, screen.1);
        (clear_x || clear_y).then_some(Lens {
            x,
            y,
            width,
            height,
            zoom,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_in_every_format() {
        let c = (0x83, 0xa5, 0x98);
        assert_eq!(format(ColorFormat::Hex, c), "#83a598");
        assert_eq!(format(ColorFormat::Rgb, c), "rgb(131, 165, 152)");
        assert_eq!(format(ColorFormat::Hsl, c), "hsl(157, 16%, 58%)");
        assert_eq!(format(ColorFormat::Hsl, (255, 0, 0)), "hsl(0, 100%, 50%)");
        assert_eq!(format(ColorFormat::Hsl, (0, 255, 0)), "hsl(120, 100%, 50%)");
        assert_eq!(format(ColorFormat::Hsl, (0, 0, 255)), "hsl(240, 100%, 50%)");
        assert_eq!(format(ColorFormat::Hsl, (255, 0, 1)), "hsl(0, 100%, 50%)");
        assert_eq!(
            format(ColorFormat::Hsl, (255, 255, 255)),
            "hsl(0, 0%, 100%)"
        );
        assert_eq!(format(ColorFormat::Hsl, (0, 0, 0)), "hsl(0, 0%, 0%)");
    }

    #[test]
    fn lens_stays_on_screen_and_off_the_target() {
        for screen in [(3840, 2160), (800, 600), (400, 300), (200, 500), (90, 60)] {
            let mut placed = 0;
            let steps = |len: i32| (0..len).step_by(7).chain([len - 1]);
            for tx in steps(screen.0) {
                for ty in steps(screen.1) {
                    let Some(l) = place(screen, (tx, ty), 15, 16, 2, (180, 40), 32) else {
                        continue;
                    };
                    placed += 1;
                    assert!(
                        l.x >= 0
                            && l.y >= 0
                            && l.x + l.width <= screen.0
                            && l.y + l.height <= screen.1,
                        "{screen:?} ({tx}, {ty}): {l:?}"
                    );
                    let covers =
                        (l.x..l.x + l.width).contains(&tx) && (l.y..l.y + l.height).contains(&ty);
                    assert!(!covers, "{screen:?} ({tx}, {ty}): {l:?}");
                }
            }
            assert_eq!(placed > 0, screen.0 >= 180, "{screen:?}");
        }
    }

    #[test]
    fn lens_flips_near_edges_and_shrinks() {
        let at = |t| place((1000, 1000), t, 15, 8, 1, (100, 30), 10).unwrap();
        let l = at((0, 0));
        assert_eq!((l.x, l.y, l.zoom), (11, 11, 8));
        let l = at((999, 999));
        assert_eq!((l.x + l.width, l.y + l.height), (989, 989));
        let small = place((200, 200), (100, 100), 15, 8, 1, (100, 30), 10).unwrap();
        assert!(small.zoom < 8);
    }
}
