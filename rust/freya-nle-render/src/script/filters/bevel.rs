//! ExEdit samples the two sides of an alpha contour, not a colour gradient.
//! Only colour changes, so neighbouring coverage can be read in place.

use super::{Pixmap, ScriptPixel, ScriptRasterError, ScriptYc, replace_color, straight_yc};

fn shade([y, cb, cr, a]: ScriptYc, change: i32) -> ScriptYc {
    let light = i32::from(y) + change;
    if change >= 0 || y <= 0 {
        return [light as i16, cb, cr, a];
    }
    let gain = (light.max(0) << 12) / i32::from(y);
    let [cb, cr] = [cb, cr].map(|v| ((i32::from(v) * gain) >> 12) as i16);
    [light.max(0) as i16, cb, cr, a]
}

pub(super) fn apply(
    image: &mut Pixmap,
    width: u32,
    height: u32,
    angle: i32,
    work: &mut usize,
) -> Result<(), ScriptRasterError> {
    let (w, h) = (image.width(), image.height());
    let radius = width.min(100).min(w.min(h) / 2);
    if radius == 0 || height == 0 {
        return Ok(());
    }
    let pixels = image.data_mut().as_chunks_mut::<4>().0;
    // The caller charged the base image. Each tap reads two more alpha bytes.
    *work = work
        .checked_sub(pixels.len() * 2 * radius as usize)
        .ok_or(ScriptRasterError::BufferBudget)?;
    let (sin, cos) = (f64::from(angle) * (-std::f64::consts::PI / 1800.0)).sin_cos();
    let step = [sin, cos].map(|v| (v * 65536.0) as i32);
    // Negate the integer offset, not the angle. The signed shift rounds
    // negative offsets down, so the two directions need not be symmetric.
    let mut offsets = [[0; 2]; 100];
    let offsets = &mut offsets[..radius as usize];
    for (i, offset) in offsets.iter_mut().enumerate() {
        *offset = step.map(|v| (v * (i as i32 + 1)) >> 16);
    }
    let scale = f64::from(height.min(300)) / (200.0 * f64::from(radius));
    for i in 0..pixels.len() {
        if pixels[i][3] == 0 {
            continue;
        }
        let (x, y) = (i as i32 % w as i32, i as i32 / w as i32);
        let alpha = |x: i32, y: i32| {
            if x as u32 >= w || y as u32 >= h {
                return 0;
            }
            let a = pixels[y as usize * w as usize + x as usize][3];
            i32::from(ScriptPixel::alpha_yc(a))
        };
        let mut diff = 0;
        for &[dx, dy] in offsets.iter() {
            diff += alpha(x + dx, y + dy) - alpha(x - dx, y - dy);
        }
        let change = (f64::from(diff) * scale) as i32;
        if change != 0 {
            let color = shade(straight_yc(pixels[i]), change);
            replace_color(&mut pixels[i], color);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_light_scales_chroma_while_highlights_keep_it() {
        let color = [2048, 513, -513, 1000];
        assert_eq!(shade(color, 1024), [3072, 513, -513, 1000]);
        assert_eq!(shade(color, -1024), [1024, 256, -257, 1000]);
        assert_eq!(shade(color, -3000), [0, 0, 0, 1000]);
    }

    #[test]
    fn bevel_clamps_to_half_the_short_side_and_charges_all_taps() {
        let mut image = Pixmap::new(7, 4).unwrap();
        image
            .data_mut()
            .as_chunks_mut::<4>()
            .0
            .fill([128, 128, 128, 255]);
        let mut work = 7 * 4 * 4;
        assert!(matches!(
            apply(&mut image, 100, 100, 0, &mut (work - 1)),
            Err(ScriptRasterError::BufferBudget)
        ));
        apply(&mut image, 100, 100, 0, &mut work).unwrap();
        assert_eq!(work, 0);
        for (row, expected) in image
            .pixels()
            .as_chunks::<7>()
            .0
            .iter()
            .zip([255, 192, 64, 0])
        {
            assert!(
                row.iter()
                    .all(|p| p.red().abs_diff(expected) <= 1 && p.alpha() == 255)
            );
        }
    }

    #[test]
    fn diagonal_bevel_uses_the_signed_shift_and_internal_alpha_edges() {
        let mut image = Pixmap::new(5, 5).unwrap();
        let p = image.data_mut().as_chunks_mut::<4>().0;
        p[12] = [64, 64, 64, 128];
        p[13] = [128, 128, 128, 255];
        let mut reversed = image.clone();
        // -45 degrees gives (0,0) on the first step, +45 gives (-1,0).
        apply(&mut image, 1, 100, -450, &mut 150).unwrap();
        assert_eq!(image, reversed);
        apply(&mut reversed, 1, 100, 450, &mut 150).unwrap();
        // Straight grey 128 has Y=2056. Subtracting 2048 leaves one
        // premultiplied byte at half coverage, not pure black.
        assert_eq!(reversed.data().as_chunks::<4>().0[12], [1, 1, 1, 128]);
        assert!(reversed.pixels()[13].red().abs_diff(192) <= 1);
        assert_eq!(reversed.pixels()[11].alpha(), 0);
    }
}
