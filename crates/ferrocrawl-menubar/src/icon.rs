//! The icons, drawn from scratch: a hexagonal cell (iron's lattice, a web's mesh) with three
//! threads reaching its core. The core shows the state.

use crate::menu::Glyph;

/// Samples per pixel, per axis.
const SAMPLES: u32 = 4;

fn segment_distance(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
}

/// Whether the glyph covers a point. Coordinates run from -1 to 1, y pointing down.
fn covers(glyph: Glyph, x: f32, y: f32) -> bool {
    const APOTHEM: f32 = 0.74;
    const STROKE: f32 = 0.085;
    let hexagon = x.abs().max(x.abs() * 0.5 + y.abs() * 0.866) - APOTHEM;
    if hexagon.abs() <= STROKE {
        return true;
    }
    let radius = x.hypot(y);
    let threads = || {
        [(0.0, -0.8), (-0.69, 0.4), (0.69, 0.4)]
            .into_iter()
            .any(|from| {
                let to = (from.0 * 0.56, from.1 * 0.56);
                segment_distance((x, y), from, to) <= 0.075
            })
    };
    match glyph {
        Glyph::Running => radius <= 0.28 || threads(),
        Glyph::Stopped => (radius - 0.22).abs() <= 0.06 || threads(),
        Glyph::Busy => threads(),
        Glyph::Attention => {
            segment_distance((x, y), (0.0, -0.34), (0.0, 0.08)) <= 0.1 || x.hypot(y - 0.36) <= 0.11
        }
    }
}

/// How much of each pixel `inside` covers, from 0 to 255. Coordinates as in [`covers`].
fn coverage(size: u32, px: u32, py: u32, inside: impl Fn(f32, f32) -> bool) -> u8 {
    let scale = (size * SAMPLES) as f32;
    let mut hits = 0;
    for sy in 0..SAMPLES {
        for sx in 0..SAMPLES {
            let at = |p: u32, s: u32| ((p * SAMPLES + s) as f32 + 0.5) / scale * 2.0 - 1.0;
            hits += u32::from(inside(at(px, sx), at(py, sy)));
        }
    }
    u8::try_from(hits * 255 / (SAMPLES * SAMPLES)).unwrap_or(u8::MAX)
}

/// The status item's image: RGBA, black with transparency, so that macOS can use it as a
/// template and color it for light, dark and highlighted menu bars.
#[must_use]
pub fn status_item(glyph: Glyph, size: u32) -> Vec<u8> {
    let mut pixels = Vec::new();
    for y in 0..size {
        for x in 0..size {
            let alpha = coverage(size, x, y, |x, y| covers(glyph, x, y));
            pixels.extend([0, 0, 0, alpha]);
        }
    }
    pixels
}

/// The application icon: RGBA, the glyph in white on a rounded rust-colored square.
#[must_use]
pub fn application(size: u32) -> Vec<u8> {
    let tile = |x: f32, y: f32| {
        // A rounded square with the margin macOS icons have.
        let (qx, qy) = (x.abs() - 0.60, y.abs() - 0.60);
        qx.max(0.0).hypot(qy.max(0.0)) <= 0.22
    };
    let mut pixels = Vec::new();
    for y in 0..size {
        for x in 0..size {
            let alpha = coverage(size, x, y, tile);
            let white = u32::from(coverage(size, x, y, |x, y| {
                covers(Glyph::Running, x / 0.62, y / 0.62)
            }));
            let down = y * 255 / size;
            let blend = |top: u32, bottom: u32| {
                let base = (top * (255 - down) + bottom * down) / 255;
                u8::try_from((base * (255 - white) + 255 * white) / 255).unwrap_or(u8::MAX)
            };
            pixels.extend([blend(206, 122), blend(92, 40), blend(44, 24), alpha]);
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Glyph; 4] = [
        Glyph::Running,
        Glyph::Stopped,
        Glyph::Busy,
        Glyph::Attention,
    ];

    #[test]
    fn the_status_image_is_a_template() {
        for glyph in ALL {
            let pixels = status_item(glyph, 36);
            assert_eq!(pixels.len(), 36 * 36 * 4);
            assert!(
                pixels.chunks(4).all(|p| p[..3] == [0, 0, 0]),
                "only alpha varies"
            );
            let alpha: Vec<u8> = pixels.chunks(4).map(|p| p[3]).collect();
            assert!(alpha.contains(&0) && alpha.contains(&255));
            // Transparent corners, and soft edges.
            assert_eq!(alpha[0], 0);
            assert!(alpha.iter().any(|a| (1..255).contains(a)));
        }
    }

    #[test]
    fn every_state_looks_different() {
        for (i, a) in ALL.iter().enumerate() {
            for b in &ALL[i + 1..] {
                let (a, b) = (status_item(*a, 36), status_item(*b, 36));
                let different = a.chunks(4).zip(b.chunks(4)).filter(|(a, b)| a != b).count();
                assert!(different > 30, "{different}");
            }
        }
    }

    #[test]
    fn the_application_icon_is_opaque_inside_and_clear_outside() {
        let pixels = application(64);
        let at = |x: usize, y: usize| &pixels[(y * 64 + x) * 4..][..4];
        assert_eq!(at(0, 0)[3], 0);
        assert_eq!(at(32, 32), [255, 255, 255, 255]);
        assert_eq!(at(32, 10)[3], 255);
    }
}
