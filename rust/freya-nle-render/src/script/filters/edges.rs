//! Classic edge extraction: unnormalized Prewitt gradients of premultiplied
//! YC or alpha. The output is a solid tint masked by the original coverage.

use super::{Pixmap, ScriptPixel, ScriptYc, straight_yc, weighted_yc};

pub(super) fn scratch_bytes(w: u32, h: u32) -> usize {
    if w.min(h) < 3 {
        0
    } else {
        3 * w as usize * size_of::<ScriptYc>()
    }
}

fn sample(pixel: [u8; 4], alpha_only: bool) -> ScriptYc {
    if alpha_only {
        return [0, 0, 0, ScriptPixel::alpha_yc(pixel[3])];
    }
    weighted_yc(straight_yc(pixel))
}

fn magnitude(rows: &[&[ScriptYc]; 3], x: usize, channel: usize) -> i32 {
    let v = |y: usize, x: usize| i32::from(rows[y][x][channel]);
    let dx = v(0, x + 1) + v(1, x + 1) + v(2, x + 1) - v(0, x - 1) - v(1, x - 1) - v(2, x - 1);
    let dy = v(2, x - 1) + v(2, x) + v(2, x + 1) - v(0, x - 1) - v(0, x) - v(0, x + 1);
    (dx * dx + dy * dy).isqrt()
}

pub(super) fn apply(
    image: &mut Pixmap,
    gain: i32,
    threshold: i32,
    luma: bool,
    alpha: bool,
    color: u32,
) {
    let (w, h) = (image.width() as usize, image.height() as usize);
    let pixels = image.data_mut().as_chunks_mut::<4>().0;
    if w.min(h) < 3 || gain == 0 {
        pixels.fill([0; 4]);
        return;
    }
    let [_, r, g, b] = color.to_be_bytes();
    // The first checkbox takes precedence; clearing both includes chroma.
    let alpha_only = alpha && !luma;
    let channels: &[usize] = if luma {
        &[0]
    } else if alpha {
        &[3]
    } else {
        &[0, 1, 2]
    };
    let mut rows: [Vec<ScriptYc>; 3] = std::array::from_fn(|_| vec![[0; 4]; w]);
    // Keep three original rows alive while overwriting the middle row. The
    // outer frame has no complete neighbourhood and is always transparent.
    for y in 0..h {
        rows.rotate_left(1);
        for (dst, &p) in rows[2].iter_mut().zip(&pixels[y * w..(y + 1) * w]) {
            *dst = sample(p, alpha_only);
        }
        if y < 2 {
            continue;
        }
        let out = &mut pixels[(y - 1) * w..y * w];
        out.fill([0; 4]);
        let input = rows.each_ref().map(Vec::as_slice);
        for x in 1..w - 1 {
            let a = i32::from(input[1][x][3]);
            if a == 0 {
                continue;
            }
            let gradient: i32 = channels.iter().map(|&c| magnitude(&input, x, c)).sum();
            let mask = (((i64::from(gradient) - i64::from(threshold)) * i64::from(gain)) >> 12)
                .clamp(0, 4096) as i32;
            let coverage = ((mask * a) >> 12) as i16;
            let byte = ScriptPixel::Yc([0, 0, 0, coverage]).rgba()[3];
            let [r, g, b] = [r, g, b].map(|v| ((u32::from(v) * u32::from(byte) + 127) / 255) as u8);
            out[x] = [r, g, b, byte];
        }
    }
    pixels[..w].fill([0; 4]);
    pixels[(h - 1) * w..].fill([0; 4]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::{ScriptRasterError, filters};
    use freya_nle_core::exo::ScriptFilter;

    fn split(left: [u8; 4], right: [u8; 4]) -> Pixmap {
        let mut image = Pixmap::new(6, 5).unwrap();
        for row in image
            .data_mut()
            .as_chunks_mut::<4>()
            .0
            .as_chunks_mut::<6>()
            .0
        {
            row[..3].fill(left);
            row[3..].fill(right);
        }
        image
    }

    #[test]
    fn edge_channels_select_chroma_or_coverage_without_extending_the_source() {
        let mut colors = split([255, 0, 0, 255], [0, 130, 0, 255]);
        for (luma, alpha) in [(true, false), (false, true), (true, true)] {
            let mut uniform = colors.clone();
            apply(&mut uniform, 4096, 4, luma, alpha, 0xffffff);
            assert!(uniform.data().iter().all(|&v| v == 0));
        }
        apply(&mut colors, 4096, 4, false, false, 0x80ff00);
        for (i, p) in colors.data().as_chunks::<4>().0.iter().enumerate() {
            let edge = (1..4).contains(&(i / 6)) && (2..4).contains(&(i % 6));
            assert_eq!(*p, if edge { [128, 255, 0, 255] } else { [0; 4] });
        }
        let mut opacity = split([0; 4], [0, 0, 0, 128]);
        let mut both = opacity.clone();
        apply(&mut both, 4096, 0, true, true, 0xffffff);
        assert!(both.data().iter().all(|&v| v == 0));
        apply(&mut opacity, 4096, 0, false, true, 0xffffff);
        assert_eq!(opacity.pixels()[14].alpha(), 0);
        assert_eq!(opacity.pixels()[15].alpha(), 128);
    }

    #[test]
    fn edge_threshold_precedes_gain_and_uses_weighted_neighbours() {
        let mut image = split([0, 0, 0, 255], [128; 4]);
        // Three half-opaque white neighbours: (3*2056-4096)/2 = 1036.
        apply(&mut image, 2048, 4096, true, false, 0x00ff00);
        let pixels = image.data().as_chunks::<4>().0;
        assert_eq!(pixels[14], [0, 65, 0, 65]);
        assert_eq!(pixels[15], [0, 33, 0, 33]);
        let mut flat = split([255; 4], [255; 4]);
        apply(&mut flat, 4096, -2048, true, false, 0xffffff);
        assert_eq!(flat.pixels()[14].alpha(), 128);
        assert_eq!(flat.pixels()[0].alpha(), 0);
    }

    #[test]
    fn edge_ring_budget_and_incomplete_windows_are_bounded() {
        let filter = ScriptFilter::EdgeDetection {
            gain: 4096,
            threshold: 0,
            luma: true,
            alpha: false,
            color: 0xffffff,
        };
        let image = split([0; 4], [255; 4]);
        let mut work = 144;
        assert!(matches!(
            filters::apply(image.clone(), filter, (6, 5), 263, &mut work),
            Err(ScriptRasterError::BufferBudget)
        ));
        filters::apply(image, filter, (6, 5), 264, &mut work).unwrap();
        assert_eq!(work, 0);
        for (w, h) in [(1, 1), (2, 6), (6, 2)] {
            let mut tiny = Pixmap::new(w, h).unwrap();
            tiny.data_mut().fill(255);
            apply(&mut tiny, 4096, -4096, true, false, 0xffffff);
            assert!(tiny.data().iter().all(|&v| v == 0));
        }
    }
}
