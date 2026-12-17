//! Object-space radial blur. Each ray starts at the output pixel centre
//! and walks towards the origin. Outside samples still count towards alpha.

use super::{Pixmap, ScriptPixel, ScriptRasterError, ScriptYc, straight_yc, weighted_yc};
use freya_nle_core::exo::ScriptRadialBlur;

const ONE: i32 = 1 << 16;

/// Classic measures distance in eighths of a pixel. Above the cap it
/// rescales the already truncated count. Shorter rays are oversampled.
fn kernel(dx: i32, dy: i32, strength: i32, cap: i32) -> Option<(i32, i32, i32)> {
    let mut distance = (f64::from(dx * dx + dy * dy).sqrt() * 8.0) as i32;
    let mut count = distance * strength / 1000;
    if distance > cap {
        count = count * cap / distance;
        distance = cap;
    } else {
        let scale = match distance {
            0..=2 => 1,
            3..=4 => 2,
            5..=8 => 4,
            _ => 8,
        };
        distance *= scale;
        count *= scale;
    }
    if count < 2 || distance < 2 {
        return None;
    }
    Some((dx * ONE / distance, dy * ONE / distance, count))
}

/// Number of samples, including this one, before a 16.16 coordinate
/// enters the next pixel. A negative step includes the lower edge.
fn run(pos: i32, step: i32) -> i32 {
    let frac = pos & (ONE - 1);
    if step > 0 {
        (ONE - 1 - frac) / step + 1
    } else if step < 0 {
        frac / -step + 1
    } else {
        i32::MAX
    }
}

fn average([y, cb, cr, alpha]: [i32; 4], count: i32) -> [u8; 4] {
    if alpha == 0 {
        return [0; 4];
    }
    let [y, cb, cr] = [y, cb, cr].map(|v| (i64::from(v) * 4096 / i64::from(alpha)) as i16);
    let [r, g, b, a] = ScriptPixel::Yc([y, cb, cr, (alpha / count) as i16]).rgba();
    let [r, g, b] = [r, g, b].map(|v| ((u32::from(v) * u32::from(a) + 127) / 255) as u8);
    [r, g, b, a]
}

pub(super) fn apply(
    image: &Pixmap,
    dest: &mut Pixmap,
    blur: ScriptRadialBlur,
    work: &mut usize,
) -> Result<(), ScriptRasterError> {
    let (w, h) = (image.width() as i32, image.height() as i32);
    let [(left, _), (top, _)] = blur.margins(image.width(), image.height());
    let [ox, oy] = blur.center.map(|v| v.clamp(-2000, 2000));
    let (cx, cy) = (w / 2 + ox, h / 2 + oy);
    let strength = blur.strength.min(750) as i32;
    let extent = cx
        .abs()
        .max(cy.abs())
        .max((w - cx).abs())
        .max((h - cy).abs())
        .min((w * w + h * h).isqrt());
    let cap = extent * (1000 - strength) / 1000 + extent / 2;
    let src = image.data().as_chunks::<4>().0;
    let plane: Vec<ScriptYc> = src.iter().map(|&p| weighted_yc(straight_yc(p))).collect();
    let stride = dest.width() as usize;
    let pixels = dest.data_mut().as_chunks_mut::<4>().0;
    for (j, row) in pixels.chunks_exact_mut(stride).enumerate() {
        let y = j as i32 - top as i32;
        for (i, out) in row.iter_mut().enumerate() {
            let x = i as i32 - left as i32;
            let Some((dx, dy, count)) = kernel(cx - x, cy - y, strength, cap) else {
                if (0..w).contains(&x) && (0..h).contains(&y) {
                    *out = src[(y * w + x) as usize];
                }
                continue;
            };
            let (mut u, mut v) = (x * ONE + ONE / 2, y * ONE + ONE / 2);
            let mut sum = [0; 4];
            let mut remaining = count;
            while remaining > 0 {
                let (sx, sy) = (u >> 16, v >> 16);
                // Combine consecutive identical taps without rounding the
                // step again. Charge even transparent runs against the cap.
                let n = if dx.abs().max(dy.abs()) >= ONE {
                    1
                } else {
                    remaining.min(run(u, dx)).min(run(v, dy))
                };
                *work = work.checked_sub(4).ok_or(ScriptRasterError::BufferBudget)?;
                if (0..w).contains(&sx) && (0..h).contains(&sy) {
                    let pixel = plane[(sy * w + sx) as usize];
                    for c in 0..4 {
                        sum[c] += i32::from(pixel[c]) * n;
                    }
                }
                u += n * dx;
                v += n * dy;
                remaining -= n;
            }
            *out = average(sum, count);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::filters;
    use freya_nle_core::exo::ScriptFilter;

    fn filter(fixed: bool) -> ScriptFilter {
        ScriptFilter::RadialBlur(ScriptRadialBlur {
            strength: 500,
            center: [2, 0],
            fixed,
            screen: [32, 24],
        })
    }

    #[test]
    fn radial_blur_keeps_the_centre_and_counts_transparent_margins() {
        let mut src = Pixmap::new(8, 6).unwrap();
        let pixels = src.data_mut().as_chunks_mut::<4>().0;
        pixels.fill([255, 0, 0, 255]);
        pixels[3 * 8 + 6] = [11, 17, 22, 28];
        let render = |fixed| {
            filters::apply(src.clone(), filter(fixed), (32, 24), 2048, &mut 10_000)
                .unwrap()
                .unwrap()
        };
        let expanded = render(false);
        let fixed = render(true);
        let wide = expanded.data().as_chunks::<4>().0;
        let row = &wide[6 * 16..7 * 16];
        assert_eq!(row[12], [11, 17, 22, 28]);
        assert_eq!(
            row[..6].iter().map(|p| p[3]).collect::<Vec<_>>(),
            [0, 0, 0, 85, 85, 170]
        );
        assert_eq!(row[14], [85, 0, 0, 85]);
        assert_eq!(row[15], [0; 4]);
        let lines = fixed.data().as_chunks::<4>().0.as_chunks::<8>().0;
        for (j, line) in lines.iter().enumerate() {
            let start = (j + 3) * 16 + 6;
            assert_eq!(line, &wide[start..start + 8]);
        }
    }

    #[test]
    fn radial_blur_accumulates_signed_chroma_and_exact_subpixel_runs() {
        assert_eq!(kernel(0, 0, 500, 24), None);
        assert_eq!(kernel(3, 0, 500, 24), Some((1024, 0, 96)));
        assert_eq!(kernel(-4, 0, 500, 24), Some((-10922, 0, 12)));
        assert_eq!(kernel(2, 2, 200, 6), None);
        let mut src = Pixmap::new(48, 12).unwrap();
        let row = &mut src.data_mut().as_chunks_mut::<4>().0[6 * 48..7 * 48];
        row[23] = [255, 0, 0, 255];
        row[24] = [0, 0, 128, 128];
        let dst = filters::apply(src, filter(true), (32, 24), 16_000, &mut 100_000)
            .unwrap()
            .unwrap();
        let p = dst.data().as_chunks::<4>().0[6 * 48 + 23];
        // 32 red and 64 blue taps: alpha 128 maps to 2056, not 2048.
        // Their mean coverage is 2736; straight RGB is (127, 0, 128).
        assert_eq!(p, [85, 0, 86, 171]);
    }

    #[test]
    fn radial_blur_bounds_both_the_yc_plane_and_ray_work() {
        let src = Pixmap::new(8, 6).unwrap();
        let live = 8 * 6 * 12 + 16 * 12 * 4;
        let mut work = 10_000;
        assert!(matches!(
            filters::apply(src.clone(), filter(false), (32, 24), live - 1, &mut work),
            Err(ScriptRasterError::BufferBudget)
        ));
        assert_eq!(work, 10_000);
        let mut work = live - 8 * 6 * 4;
        assert!(matches!(
            filters::apply(src, filter(false), (32, 24), live, &mut work),
            Err(ScriptRasterError::BufferBudget)
        ));
    }
}
