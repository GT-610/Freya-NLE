//! Classic polar projection. The source wraps horizontally around the disc;
//! radial samples beyond either end of the image are transparent.

use super::{Pixmap, ScriptRasterError};
use std::f64::consts::{PI, TAU};

// The original uses a three-decimal pixel diagonal, not sqrt(2).
const DIAGONAL: f64 = 1414.0 / 1000.0;

pub(super) fn project(
    image: &Pixmap,
    dest: &mut Pixmap,
    inner: u32,
    angle: i32,
    spiral: i32,
    work: &mut usize,
) -> Result<(), ScriptRasterError> {
    let src = image.data().as_chunks::<4>().0;
    let (w, h) = (image.width(), image.height());
    let side = dest.width() as usize;
    let radius = (side / 2) as f64;
    let radial = f64::from(h + inner) * 256.0 / radius;
    let angular = f64::from(w) * 256.0 / TAU;
    // Add whole turns for negative spirals before truncation, so the wrapped
    // start stays on the same side of a fractional source coordinate.
    let rotation = 3.5 * PI + f64::from(angle.rem_euclid(3600)) * TAU / 3600.0
        - f64::from(spiral.min(0) / 100) * TAU;
    let twist = f64::from(spiral) * TAU / (100.0 * (radius - f64::from(inner)));
    let spread = (twist.abs() * angular * 2.0 * DIAGONAL).min(f64::from(w) * 256.0);
    let pixels = dest.data_mut().as_chunks_mut::<4>().0;
    for (y, row) in pixels.chunks_exact_mut(side).enumerate() {
        let dy = y as f64 - radius;
        for (x, p) in row.iter_mut().enumerate() {
            let dx = x as f64 - radius;
            let d = (dx * dx + dy * dy).sqrt();
            let v = (d * radial) as i32 - (inner as i32 * 256);
            if v <= -256 || v >= h as i32 * 256 {
                continue;
            }
            // A texel near the centre subtends a much wider arc. Even when
            // the footprint is narrower than a pixel, keep its half-offset
            // for the bilinear branch. Coordinates have 8 fractional bits.
            let span = (angular * DIAGONAL / d.max(1.0) + spread) as i32;
            let phase = rotation + (radius - d) * twist - dy.atan2(dx);
            let u = (phase * angular) as i32 - span / 2;
            let extent = if span <= 257 { 256 } else { span };
            let taps = ((u & 255) + extent + 255) >> 8;
            if taps > 2 {
                *work = work
                    .checked_sub((taps as usize - 2) * 8)
                    .ok_or(ScriptRasterError::BufferBudget)?;
            }
            let mut sum = [0_u64; 4];
            for (sy, weight) in [(v >> 8, 256 - (v & 255)), ((v >> 8) + 1, v & 255)] {
                if sy < 0 || sy >= h as i32 || weight == 0 {
                    continue;
                }
                let start = sy as usize * w as usize;
                let line = &src[start..start + w as usize];
                let mut sx = (u >> 8).rem_euclid(w as i32) as usize;
                let mut fraction = u & 255;
                let mut left = extent;
                while left > 0 {
                    let take = left.min(256 - fraction);
                    let area = (take * weight) as u64;
                    for (total, channel) in sum.iter_mut().zip(line[sx]) {
                        *total += u64::from(channel) * area;
                    }
                    left -= take;
                    fraction = 0;
                    sx += 1;
                    if sx == line.len() {
                        sx = 0;
                    }
                }
            }
            let area = extent as u64 * 256;
            *p = sum.map(|v| ((v + area / 2) / area) as u8);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::filters::apply;
    use freya_nle_core::exo::ScriptFilter;

    fn polar(inner: u32, angle: i32, spiral: i32) -> ScriptFilter {
        ScriptFilter::Polar {
            inner,
            scale: 1000,
            angle,
            spiral,
        }
    }

    #[test]
    fn polar_wraps_the_seam_and_integrates_the_wider_centre_arc() {
        let mut src = Pixmap::new(16, 16).unwrap();
        for row in src.data_mut().as_chunks_mut::<64>().0 {
            row[..4].copy_from_slice(&[128, 0, 0, 128]);
            row[60..].copy_from_slice(&[0, 0, 255, 255]);
        }
        let render = |angle, spiral| {
            apply(
                src.clone(),
                polar(0, angle, spiral),
                (16, 16),
                4096,
                &mut 100_000,
            )
            .unwrap()
            .unwrap()
        };
        let disc = render(0, 0);
        let pixel =
            |image: &Pixmap, x: usize, y: usize| image.data().as_chunks::<4>().0[y * 20 + x];
        // At d=8 the last and first columns get weights 57 and 199.
        assert_eq!(pixel(&disc, 10, 2), [100, 0, 57, 156]);
        // At d=1 the arc spans 921/256 columns, including two full texels.
        assert_eq!(pixel(&disc, 10, 9), [36, 0, 71, 106]);
        assert_eq!(pixel(&disc, 10, 0), [0; 4]);
        assert_eq!(pixel(&disc, 2, 10), [0; 4]);
        assert_eq!(pixel(&render(900, 0), 18, 10), pixel(&disc, 10, 2));
        assert_eq!(pixel(&render(-900, 0), 2, 10), pixel(&disc, 10, 2));
        // Half a turn across the radius moves the seam by a quarter turn
        // halfway out. Its larger footprint still averages across the wrap.
        let clockwise = render(0, 50);
        assert_eq!(pixel(&clockwise, 5, 10), [0; 4]);
        assert!(pixel(&clockwise, 15, 10)[3] > 100);
        assert_eq!(pixel(&clockwise, 15, 10), pixel(&render(0, -50), 5, 10));
    }

    #[test]
    fn polar_bounds_radial_coverage_allocation_and_sampling_work() {
        let mut src = Pixmap::new(16, 16).unwrap();
        src.data_mut().fill(255);
        let filter = polar(2, 0, 0);
        let mut bytes = 24 * 24 * 4;
        let live = bytes + src.data().len();
        let mut work = 100_000;
        assert!(matches!(
            apply(src.clone(), filter, (16, 16), live - 1, &mut work),
            Err(ScriptRasterError::BufferBudget)
        ));
        assert_eq!(work, 100_000);
        assert!(matches!(
            apply(src.clone(), polar(2, 0, 800), (16, 16), live, &mut bytes),
            Err(ScriptRasterError::BufferBudget)
        ));
        let annulus = apply(src, filter, (16, 16), live, &mut work)
            .unwrap()
            .unwrap();
        let alpha = |x| annulus.pixel(x, 12).unwrap().alpha();
        assert_eq!(
            (alpha(12), alpha(13), alpha(14), alpha(23)),
            (0, 128, 255, 255)
        );
        // Off the axis, d=sqrt(137) maps to row 15 + 142/256, so the
        // second sample is outside the source image.
        assert_eq!(annulus.pixel(23, 16).unwrap().alpha(), 114);
        let tiny = Pixmap::new(1, 2).unwrap();
        let out = apply(tiny.clone(), filter, (1, 2), 8, &mut 0)
            .unwrap()
            .unwrap();
        assert_eq!(out, tiny);
    }
}
