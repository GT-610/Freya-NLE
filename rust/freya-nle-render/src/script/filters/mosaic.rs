//! Classic mosaic puts a grid intersection at the object centre. Clipping a
//! block changes its sample count but never creates an extra tile edge.

use super::{Pixmap, ScriptYc, premultiplied_yc, straight_yc, weighted_yc};

fn blocks(length: usize, size: usize) -> impl Iterator<Item = (usize, usize)> {
    let offset = length / 2 % size;
    (offset..length + size)
        .step_by(size)
        .filter_map(move |end| {
            let start = end.saturating_sub(size);
            (end > 0 && start < length).then_some((start, end))
        })
}

fn average([y, cb, cr, a]: [i64; 4], count: usize) -> ScriptYc {
    if a == 0 {
        return [0; 4];
    }
    let [y, cb, cr] = [y, cb, cr].map(|v| (v * 4096 / a) as i16);
    [y, cb, cr, (a / count as i64) as i16]
}

pub(super) fn apply(image: &mut Pixmap, size: u32, tile: bool) {
    let (w, h) = (image.width() as usize, image.height() as usize);
    let size = size.min(2000) as usize;
    let pixels = image.data_mut().as_chunks_mut::<4>().0;
    for (top, bottom) in blocks(h, size) {
        for (left, right) in blocks(w, size) {
            let rows = top..bottom.min(h);
            let cols = left..right.min(w);
            let range = |j: usize| (j * w + left)..(j * w + cols.end);
            let mut sum = [0_i64; 4];
            for j in rows.clone() {
                for &p in &pixels[range(j)] {
                    for (s, v) in sum.iter_mut().zip(weighted_yc(straight_yc(p))) {
                        *s += i64::from(v);
                    }
                }
            }
            let yc @ [y, cb, cr, a] = average(sum, rows.len() * cols.len());
            let base = premultiplied_yc(yc);
            if !tile {
                for j in rows {
                    pixels[range(j)].fill(base);
                }
                continue;
            }
            let bright = premultiplied_yc([y + (y >> 2), cb, cr, a]);
            let dark = premultiplied_yc([y - (y >> 2), cb - (cb >> 2), cr - (cr >> 2), a]);
            for j in rows {
                for (i, pixel) in cols.clone().zip(&mut pixels[range(j)]) {
                    *pixel = if i + 1 == right || j + 1 == bottom {
                        dark
                    } else if i + size == right || j + size == bottom {
                        bright
                    } else {
                        base
                    };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mosaic_grid_keeps_partial_edges_and_oversized_blocks_centred() {
        assert_eq!(
            blocks(7, 2).collect::<Vec<_>>(),
            [(0, 1), (1, 3), (3, 5), (5, 7)]
        );
        assert_eq!(blocks(8, 4).collect::<Vec<_>>(), [(0, 4), (4, 8)]);
        assert_eq!(blocks(5, 12).collect::<Vec<_>>(), [(0, 2), (2, 14)]);
        let large = 2000 * 2000 * 4096_i64;
        assert_eq!(
            average([large, -large / 2, 0, large], 4_000_000),
            [4096, -2048, 0, 4096]
        );
    }

    #[test]
    fn mosaic_shades_only_true_edges_and_prioritizes_bottom_and_right() {
        let mut image = Pixmap::new(6, 6).unwrap();
        image
            .data_mut()
            .as_chunks_mut::<4>()
            .0
            .fill([128, 128, 128, 255]);
        apply(&mut image, 4, true);
        let red = |x: usize, y: usize| image.data()[(y * 6 + x) * 4];
        assert_eq!([red(0, 0), red(1, 1), red(5, 5)], [128; 3]);
        assert_eq!([red(2, 3), red(3, 2), red(2, 2)], [96; 3]);
        assert_eq!([red(3, 3), red(3, 5), red(5, 3)], [160; 3]);
    }
}
