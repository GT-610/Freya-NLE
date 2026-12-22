//! Classic figure masks are blurred in their own coordinate system, then
//! mapped onto the object. Only alpha is used, with 4096 denoting full coverage.

use super::{Pixmap, ScriptRasterError, alpha12, reduce_alpha};
use freya_nle_core::exo::{MAX_SCRIPT_DIMENSION, ScriptMask};
use std::f64::consts::{PI, TAU};

pub(super) fn apply(
    image: &mut Pixmap,
    mask: ScriptMask,
    screen: (u32, u32),
    available: usize,
    work: &mut usize,
) -> Result<(), ScriptRasterError> {
    let size = mask.figure_size();
    if size.contains(&0) {
        // The non-inverted case already has zero output dimensions.
        return Ok(());
    }
    let [w, h] = match mask.kind {
        1 | 2 => size,
        // Polygons are squeezed at placement, not at rasterization.
        3..=6 => [mask.size.min(4000); 2],
        _ => [screen.0, screen.1],
    }
    .map(|v| v as usize);
    let limit = MAX_SCRIPT_DIMENSION as usize;
    if w.min(h) == 0 || w.max(h) > limit {
        return Err(ScriptRasterError::InvalidDimensions);
    }
    let blur = (mask.blur.min(1000) as usize).min((limit - w.max(h)) / 2);
    let radii = [blur.div_ceil(2), blur / 2].map(|r| r.min(w.min(h) / 2));
    let pad = radii[0] + radii[1];
    let (width, height) = (w + 2 * pad, h + 2 * pad);
    let line = if pad == 0 { 0 } else { width.max(height) };
    let bytes = (width * height + line) * size_of::<u16>();
    if image.data().len() + bytes > available {
        return Err(ScriptRasterError::BufferBudget);
    }
    *work = work
        .checked_sub(image.data().len() + bytes)
        .ok_or(ScriptRasterError::BufferBudget)?;
    let mut alpha = vec![0; width * height];
    let edges = edges(mask.kind, w as i32);
    for (y, row) in alpha.chunks_exact_mut(width).skip(pad).take(h).enumerate() {
        let row = &mut row[pad..pad + w];
        if mask.kind == 1 {
            ellipse_row(row, y as i64, h as i64);
        } else if !edges.is_empty() {
            let dy = (2 * y + 1) as i32 - h as i32;
            for (x, a) in row.iter_mut().enumerate() {
                let dx = (2 * x + 1) as i32 - w as i32;
                let angle = f64::from(-dx).atan2(f64::from(dy)) + PI;
                let sector = (angle * edges.len() as f64 / TAU) as usize % edges.len();
                let [nx, ny, d] = edges[sector];
                *a = ((d - nx * dx - ny * dy) >> 6).clamp(0, 4096) as u16;
            }
        } else {
            row.fill(4096);
        }
    }
    let mut scratch = vec![0; line];
    for radius in radii.into_iter().filter(|r| *r > 0) {
        for x in 0..width {
            for (a, row) in scratch.iter_mut().zip(alpha.chunks_exact(width)) {
                *a = row[x];
            }
            box_filter(
                &scratch[..height],
                alpha[x..].iter_mut().step_by(width),
                radius,
            );
        }
        for row in alpha.chunks_exact_mut(width) {
            scratch[..width].copy_from_slice(row);
            box_filter(&scratch[..width], row.iter_mut(), radius);
        }
    }
    place(image, mask, &alpha, width, height);
    Ok(())
}

/// Evaluate the squared distance at pixel centres, truncating the coordinate
/// on the squeezed axis before squaring. The edge ramp is also aspect-dependent.
fn ellipse_row(row: &mut [u16], y: i64, h: i64) {
    let w = row.len() as i64;
    let d = w.max(h);
    let ramp = 8 * d * d / w * d / h;
    let dy = (2 * y + 1 - h) * d / h;
    for (x, a) in row.iter_mut().enumerate() {
        let dx = (2 * x as i64 + 1 - w) * d / w;
        *a = ((d * d - dx * dx - dy * dy) * 4096 / ramp).clamp(0, 4096) as u16;
    }
}

/// Each sector uses a single half-plane with a two-pixel edge ramp. For the
/// star, pairs of edges point back to the previous or next outer tip.
fn edges(kind: u8, size: i32) -> Vec<[i32; 3]> {
    let n = match kind {
        3 => 3,
        4 => 5,
        5 => 6,
        6 => 10,
        _ => return Vec::new(),
    };
    let step = TAU / n as f64;
    (0..n)
        .map(|i| {
            let (normal, tip) = if n == 10 {
                if i % 2 == 0 {
                    (i as f64 + 2.0, i)
                } else {
                    (i as f64 - 1.0, i + 1)
                }
            } else {
                (i as f64 + 0.5, i)
            };
            let (s, c) = (normal * step).sin_cos();
            let (nx, ny) = ((65536.0 * s) as i32, (-65536.0 * c) as i32);
            let (s, c) = (tip as f64 * step).sin_cos();
            let d = (s * f64::from(size * nx)) as i32 - (c * f64::from(size * ny)) as i32;
            [nx, ny, d + 131072]
        })
        .collect()
}

fn box_filter<'a>(input: &[u16], output: impl Iterator<Item = &'a mut u16>, r: usize) {
    let mut sum: u32 = input[..r].iter().copied().map(u32::from).sum();
    for (i, a) in output.enumerate() {
        if i + r < input.len() {
            sum += u32::from(input[i + r]);
        }
        if i > r {
            sum -= u32::from(input[i - r - 1]);
        }
        *a = (sum / (2 * r + 1) as u32) as u16;
    }
}

fn place(image: &mut Pixmap, mask: ScriptMask, alpha: &[u16], w: usize, h: usize) {
    let (iw, ih) = (image.width() as usize, image.height() as usize);
    let (cx, cy, sin, cos, sx, sy) = if mask.fit {
        // Fit maps the complete blurred raster to the source rectangle.
        (
            0.0,
            0.0,
            0.0,
            1.0,
            w as f64 / iw as f64,
            h as f64 / ih as f64,
        )
    } else {
        let [x, y] = mask
            .center
            .map(|v| f64::from(v.clamp(-40000, 40000) * 4096 / 10) / 4096.0);
        let turns = turns(mask.angle);
        let (s, c) = (f64::from(turns) * TAU / 65536.0).sin_cos();
        let aspect = if (3..=6).contains(&mask.kind) {
            f64::from(mask.aspect.clamp(-1000, 1000) * 65536 / 1000) / 65536.0
        } else {
            0.0
        };
        (
            x,
            y,
            s,
            c,
            1.0 / (1.0 - aspect.max(0.0)),
            1.0 / (1.0 + aspect.min(0.0)),
        )
    };
    for (y, row) in image
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .chunks_exact_mut(iw)
        .enumerate()
    {
        let dy = y as f64 - (ih - 1) as f64 * 0.5 - cy;
        for (x, p) in row.iter_mut().enumerate() {
            if p[3] == 0 {
                continue;
            }
            let dx = x as f64 - (iw - 1) as f64 * 0.5 - cx;
            let u = (cos * dx + sin * dy) * sx + (w - 1) as f64 * 0.5;
            let v = (cos * dy - sin * dx) * sy + (h - 1) as f64 * 0.5;
            let (u, v) = if mask.fit {
                (u.clamp(0.0, (w - 1) as f64), v.clamp(0.0, (h - 1) as f64))
            } else {
                (u, v)
            };
            let a = sample(alpha, w, h, u, v);
            let keep = if mask.invert { 4096 - a } else { a };
            reduce_alpha(p, (alpha12(p) * keep) >> 12);
        }
    }
}

/// A mask angle arrives in hundredths of a degree; a full turn is 16.16.
fn turns(angle: i32) -> i32 {
    // Widen first: 330 degrees is 33000 here, and 33000 * 65536 overflows i32.
    (i64::from(angle % 36000) * 65536 / 36000) as i32
}

fn sample(alpha: &[u16], w: usize, h: usize, u: f64, v: f64) -> u32 {
    if u <= -1.0 || v <= -1.0 || u >= w as f64 || v >= h as f64 {
        return 0;
    }
    let (x, y) = (u.floor() as i32, v.floor() as i32);
    let (fx, fy) = (u - f64::from(x), v - f64::from(y));
    let at = |x: i32, y: i32| {
        if (x as usize) < w && (y as usize) < h {
            f64::from(alpha[y as usize * w + x as usize])
        } else {
            0.0
        }
    };
    let row = |j| at(x, j) * (1.0 - fx) + at(x + 1, j) * fx;
    (row(y) * (1.0 - fy) + row(y + 1) * fy).round() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::filters;
    use freya_nle_core::exo::ScriptFilter;

    fn render(mask: ScriptMask, side: usize) -> Vec<[u8; 4]> {
        let mut image = Pixmap::new(side as u32, side as u32).unwrap();
        image
            .data_mut()
            .as_chunks_mut::<4>()
            .0
            .fill([128, 64, 0, 128]);
        apply(&mut image, mask, (4, 2), 1 << 20, &mut (1 << 20)).unwrap();
        image.data().as_chunks::<4>().0.to_vec()
    }

    #[test]
    fn shifted_mask_multiplies_translucent_pixels_by_coverage_or_its_complement() {
        let mask = ScriptMask {
            size: 4,
            center: [5, 0],
            ..Default::default()
        };
        let normal = render(mask, 8);
        let inverse = render(
            ScriptMask {
                invert: true,
                ..mask
            },
            8,
        );
        assert_eq!(normal[34], [64, 32, 0, 64]);
        assert_eq!(normal[35], [128, 64, 0, 128]);
        assert_eq!(normal[38], normal[34]);
        for (a, b) in normal.iter().zip(inverse) {
            assert_eq!(a[3] + b[3], 128);
        }
        let fit = ScriptMask {
            fit: true,
            center: [500, -500],
            angle: 4500,
            ..mask
        };
        assert_eq!(render(fit, 8), vec![[128, 64, 0, 128]; 64]);
    }

    #[test]
    fn mask_turns_keep_a_positive_angle_inside_32_bits() {
        assert_eq!(turns(9000), 16384);
        assert_eq!(turns(33000), 60074);
        assert_eq!(turns(-3000), -5461);
    }

    #[test]
    fn mask_rotates_the_squeezed_shape_and_preserves_polygon_tips() {
        let rect = ScriptMask {
            size: 12,
            aspect: 500,
            angle: 9000,
            center: [20, 0],
            ..Default::default()
        };
        let pixels = render(rect, 16);
        assert_eq!(pixels.iter().filter(|p| p[3] != 0).count(), 72);
        assert_eq!(pixels[5 * 16 + 4][3], 128);
        assert_eq!(pixels[4 * 16 + 4][3], 0);
        for kind in 3..=6 {
            let shape = render(
                ScriptMask {
                    size: 41,
                    kind,
                    ..Default::default()
                },
                41,
            );
            let a = |x: usize, y: usize| shape[y * 41 + x][3];
            assert_eq!(a(20, 20), 128);
            assert_eq!(a(0, 0), 0);
            assert!(a(20, 1) > 64, "type {kind}");
            assert_eq!(a(20, 39) > 64, kind == 5);
            assert_eq!(a(27, 11) == 0, kind == 6);
        }
    }

    #[test]
    fn mask_uses_classic_circle_ramp_and_two_padded_box_passes() {
        let mask = ScriptMask {
            kind: 1,
            size: 16,
            ..Default::default()
        };
        let circle = render(mask, 16);
        assert_eq!(circle[0][3], 0);
        assert_eq!(circle[8][3], 30); // (16² - 15² - 1²) / (8 * 16)
        assert_eq!(circle[8 * 16 + 8][3], 128);
        let square = render(
            ScriptMask {
                size: 6,
                blur: 2,
                ..Default::default()
            },
            12,
        );
        let row = &square[6 * 12..7 * 12];
        assert_eq!(
            row.iter().map(|p| p[3]).collect::<Vec<_>>(),
            [0, 14, 43, 85, 114, 128, 128, 114, 85, 43, 14, 0]
        );
    }

    #[test]
    fn mask_charges_the_padded_plane_and_scratch_line_before_allocation() {
        let image = Pixmap::new(2, 2).unwrap();
        let filter = ScriptFilter::Mask(ScriptMask {
            size: 4,
            blur: 1000,
            ..Default::default()
        });
        let cost = 16 + (12 * 12 + 12) * 2;
        for (available, mut work) in [(cost - 1, cost), (cost, cost - 1)] {
            assert!(matches!(
                filters::apply(image.clone(), filter, (1, 1), available, &mut work),
                Err(ScriptRasterError::BufferBudget)
            ));
        }
        let mut work = cost;
        filters::apply(image, filter, (1, 1), cost, &mut work).unwrap();
        assert_eq!(work, 0);
    }
}
