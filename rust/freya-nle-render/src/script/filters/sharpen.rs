//! Classic unsharp mask. Blur straight YC with coverage weights, boost the
//! difference in premultiplied channels, and restore the original alpha.

use super::Pixmap;
use freya_nle_core::exo::{ScriptPixel, ScriptYc};

pub(super) fn scratch_bytes(w: usize, h: usize) -> usize {
    (w * h + w.max(h)) * size_of::<ScriptYc>()
}

fn straight([r, g, b, a]: [u8; 4]) -> ScriptYc {
    if a == 0 {
        return [0; 4];
    }
    let alpha = u32::from(a);
    let [r, g, b] = [r, g, b].map(|v| ((u32::from(v) * 255 + alpha / 2) / alpha) as u8);
    ScriptPixel::Rgba([r, g, b, a]).yc()
}

fn weighted([y, cb, cr, a]: ScriptYc) -> ScriptYc {
    let [y, cb, cr] = [y, cb, cr].map(|v| ((i32::from(v) * i32::from(a)) >> 12) as i16);
    [y, cb, cr, a]
}

// Each pass truncates back to a straight, signed 16-bit pixel. Dividing the
// coverage by the *in-bounds* count keeps an opaque edge opaque, even for
// sprites smaller than the nominal window.
fn box_line<'a>(line: &[ScriptYc], dest: impl Iterator<Item = &'a mut ScriptYc>, radius: usize) {
    let mut sum = [0_i32; 4];
    let mut end = 0;
    for (i, pixel) in dest.enumerate() {
        let start = i.saturating_sub(radius);
        if start > 0 {
            for (s, v) in sum.iter_mut().zip(line[start - 1]) {
                *s -= i32::from(v);
            }
        }
        while end < line.len().min(i + radius + 1) {
            for (s, v) in sum.iter_mut().zip(line[end]) {
                *s += i32::from(v);
            }
            end += 1;
        }
        let [y, cb, cr, alpha] = sum;
        let [y, cb, cr] = [y, cb, cr].map(|v| (v * 4096 / alpha.max(1)) as i16);
        *pixel = [y, cb, cr, (alpha / (end - start) as i32) as i16];
    }
}

fn sharpen(src: ScriptYc, blurred: ScriptYc, gain: i32) -> ScriptYc {
    let mut result = src.map(i32::from);
    let blurred = blurred.map(i32::from);
    let (a, b) = (result[3], blurred[3]);
    let overlap = (a * b) >> 12;
    if overlap == 0 {
        return src;
    }
    for c in 0..3 {
        let detail = (result[c] * a - blurred[c] * b) / overlap;
        result[c] += detail.wrapping_mul(gain) >> 12;
    }
    // As Y falls below black the classic callback fades chroma over 1024
    // units, rather than independently clipping the three colour channels.
    if result[0] < 0 {
        let fade = (1024 + result[0]).max(0);
        result[0] = 0;
        result[1] = (result[1] * fade) >> 10;
        result[2] = (result[2] * fade) >> 10;
    }
    result.map(|v| v as i16)
}

pub(super) fn apply(image: &mut Pixmap, strength: u32, radius: u32) {
    let (w, h) = (image.width() as usize, image.height() as usize);
    let pixels = image.data_mut().as_chunks_mut::<4>().0;
    let mut blurred: Vec<_> = pixels.iter().copied().map(straight).collect();
    let mut line = vec![[0; 4]; w.max(h)];
    for (r, vertical) in crate::effects::blur_passes([radius.min(100); 2]) {
        let (lines, len, stride, step) = if vertical { (w, h, w, 1) } else { (h, w, 1, w) };
        for i in 0..lines {
            let slice = &mut blurred[i * step..];
            for (v, &p) in line[..len].iter_mut().zip(slice.iter().step_by(stride)) {
                *v = weighted(p);
            }
            box_line(
                &line[..len],
                slice.iter_mut().step_by(stride).take(len),
                r as usize,
            );
        }
    }
    let gain = (strength.min(8000) * 4096 / 1000) as i32;
    for (p, b) in pixels.iter_mut().zip(blurred) {
        if p[3] == 0 {
            continue;
        }
        let src = straight(*p);
        let result = sharpen(src, b, gain);
        if src == result {
            continue;
        }
        let alpha = u32::from(p[3]);
        let rgba = ScriptPixel::Yc(result).rgba();
        for c in 0..3 {
            p[c] = ((u32::from(rgba[c]) * alpha + 127) / 255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::{ScriptRasterError, filters};
    use freya_nle_core::exo::ScriptFilter;

    #[test]
    fn sharpen_uses_the_larger_box_first_and_clips_at_both_edges() {
        let mut image = Pixmap::new(7, 1).unwrap();
        let src = [80, 90, 125, 160, 175, 180, 190].map(|x| [x, x, x, 255]);
        image.data_mut().copy_from_slice(src.as_flattened());
        apply(&mut image, 500, 3);
        let expected = [67, 79, 123, 167, 181, 183, 196].map(|x| [x, x, x, 255]);
        assert_eq!(image.data(), expected.as_flattened());
    }

    #[test]
    fn sharpen_normalizes_by_overlap_and_fades_chroma_below_black() {
        assert_eq!(
            sharpen([1225, 214, -186, 2056], [1758, -321, -78, 2393], 2048),
            [522, 716, -267, 2056]
        );
        assert_eq!(
            sharpen([256, 128, -96, 4096], [1024, 128, -96, 4096], 4096),
            [0, 64, -48, 4096]
        );
        assert_eq!(
            sharpen([256, 128, -96, 4096], [2048, 128, -96, 4096], 4096),
            [0, 0, 0, 4096]
        );
        let faint = [4000, 0, 0, 16];
        assert_eq!(sharpen(faint, [0, 0, 0, 16], 32768), faint);
    }

    #[test]
    fn sharpen_limits_scratch_and_preserves_alpha_on_tiny_images() {
        let mut image = Pixmap::new(2, 3).unwrap();
        let src = [0, 1, 64, 128, 200, 255].map(|a| [a, a / 2, a / 4, a]);
        image.data_mut().copy_from_slice(src.as_flattened());
        let filter = ScriptFilter::Sharpen {
            strength: 8000,
            radius: 100,
        };
        let mut work = 72;
        assert!(matches!(
            filters::apply(image.clone(), filter, (2, 3), 95, &mut work),
            Err(ScriptRasterError::BufferBudget)
        ));
        let dest = filters::apply(image, filter, (2, 3), 96, &mut work)
            .unwrap()
            .unwrap();
        assert_eq!(work, 0);
        for (p, s) in dest.data().as_chunks::<4>().0.iter().zip(src) {
            assert_eq!(p[3], s[3]);
            assert!(p[..3].iter().all(|&v| v <= p[3]));
        }
    }
}
