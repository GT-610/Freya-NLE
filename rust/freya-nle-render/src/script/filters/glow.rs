//! Classic object glow. Accumulate six successively wider blurs of the
//! extracted light, then add it to the original image exactly once.

use super::{Pixmap, ScriptPixel, ScriptYc, premultiplied_yc, straight_yc};
use freya_nle_core::exo::ScriptGlow;

#[derive(Clone, Copy, Default)]
struct Light {
    // Linear luma is integral after every pass. Nonzero diffusion speed
    // instead stores (1 + speed/1000)^(Y/16) - 1 and signed byte chroma.
    y: f32,
    chroma: [i16; 2],
}

pub(super) fn scratch_bytes(w: usize, h: usize) -> usize {
    (2 * w * h + w.max(h)) * size_of::<Light>()
}

fn radii(radius: u32) -> [usize; 6] {
    let ratio = (f64::from(radius.clamp(10, 2000)) / 2.0).powf(0.2);
    let mut r: f64 = 2.0;
    std::array::from_fn(|_| {
        let next = r.round() as usize;
        r *= ratio;
        next
    })
}

struct Extraction {
    gain: i32,
    threshold: i32,
    tint: Option<[i32; 3]>,
    exponent: f64,
}

impl Extraction {
    fn new(g: ScriptGlow) -> Self {
        let [_, r, green, b] = g.color.to_be_bytes();
        let [y, cb, cr, _] = ScriptPixel::Rgba([r, green, b, 255]).yc().map(i32::from);
        Self {
            gain: g.intensity.min(2000) as i32 * 4096 / 1000,
            threshold: g.threshold.min(2000) as i32 * 4096 / 1000,
            tint: (!g.no_color).then_some([y, cb, cr]),
            exponent: (f64::from(g.speed.min(60)) / 1000.0).ln_1p() / 16.0,
        }
    }

    fn extract(&self, src: ScriptYc) -> Light {
        let [y, cb, cr, a] = src.map(i32::from);
        let excess = ((y * a) >> 12) - self.threshold;
        if excess < 0 {
            return Light::default();
        }
        // Above 100%, the excess gain is a bias for qualifying pixels only.
        let strength =
            (((excess * self.gain.min(4096)) >> 12) + (self.gain - 4096).max(0)).min(4096);
        let [y, cb, cr] = self
            .tint
            .unwrap_or([4096, cb, cr])
            .map(|v| (v * strength) >> 12);
        if self.exponent == 0.0 {
            Light {
                y: y as f32,
                chroma: [cb as i16, cr as i16],
            }
        } else {
            Light {
                y: (f64::from(y) * self.exponent).exp_m1() as f32,
                chroma: [cb, cr].map(|v| ((v + 8) >> 4).clamp(-128, 127) as i16),
            }
        }
    }

    fn decode(&self, light: Light) -> [i32; 3] {
        let [cb, cr] = light.chroma.map(i32::from);
        if self.exponent == 0.0 {
            [light.y as i32, cb, cr]
        } else {
            let y = (f64::from(light.y).ln_1p() / self.exponent).round();
            [y as i32, cb * 16, cr * 16]
        }
    }
}

impl Light {
    fn accumulate<const EXP: bool>(&mut self, next: Self) {
        self.y += next.y;
        if EXP {
            for (dst, value) in self.chroma.iter_mut().zip(next.chroma) {
                *dst = (*dst + value).clamp(-128, 127);
            }
        } else {
            // Bleach overbright light towards white on every accumulation.
            let scale = (16384 - self.y as i32).clamp(0, 8192);
            self.y = self.y.min(8192.0);
            for (dst, value) in self.chroma.iter_mut().zip(next.chroma) {
                *dst = ((i32::from(*dst + value) * scale) >> 13) as i16;
            }
        }
    }
}

// Zero outside the plane, including on fixed-size objects: the denominator
// stays at the nominal window size even on the first and last scanlines.
fn blur_line<const EXP: bool>(input: &[Light], radius: usize, mut emit: impl FnMut(usize, Light)) {
    let count = (radius * 2 + 1) as i32;
    let mut y = 0.0_f64;
    let mut chroma = [0_i32; 2];
    let mut end = 0;
    for i in 0..input.len() {
        while end < input.len().min(i + radius + 1) {
            y += f64::from(input[end].y);
            for (s, v) in chroma.iter_mut().zip(input[end].chroma) {
                *s += i32::from(v);
            }
            end += 1;
        }
        if i > radius {
            let old = input[i - radius - 1];
            y -= f64::from(old.y);
            for (s, v) in chroma.iter_mut().zip(old.chroma) {
                *s -= i32::from(v);
            }
        }
        let mean = y / f64::from(count);
        emit(
            i,
            Light {
                y: if EXP {
                    mean.max(0.0) as f32
                } else {
                    mean.trunc() as f32
                },
                chroma: chroma.map(|v| {
                    let bias = if EXP { v.signum() * (count / 2) } else { 0 };
                    ((v + bias) / count) as i16
                }),
            },
        );
    }
}

fn diffuse<const EXP: bool>(plane: &mut [Light], w: usize, h: usize, radius: u32) -> Vec<Light> {
    let mut total = vec![Light::default(); plane.len()];
    let mut line = vec![Light::default(); w.max(h)];
    for r in radii(radius) {
        let [rx, ry] = [w, h].map(|n| r.min((n / 2).saturating_sub(1)));
        for x in 0..w {
            for (to, from) in line.iter_mut().zip(plane[x..].iter().step_by(w)) {
                *to = *from;
            }
            blur_line::<EXP>(&line[..h], ry, |y, p| plane[y * w + x] = p);
        }
        for (row, dst) in plane.chunks_exact_mut(w).zip(total.chunks_exact_mut(w)) {
            line[..w].copy_from_slice(row);
            blur_line::<EXP>(&line[..w], rx, |x, p| {
                row[x] = p;
                dst[x].accumulate::<EXP>(p);
            });
        }
    }
    total
}

fn composite(src: ScriptYc, light: [i32; 3]) -> ScriptYc {
    let mut out = src;
    let a = i32::from(src[3]);
    let coverage = (a + light[0]).min(4096);
    if coverage > 0 {
        for c in 0..3 {
            out[c] = ((i32::from(src[c]) * a + light[c] * 4096) / coverage) as i16;
        }
        out[3] = coverage as i16;
    }
    out
}

pub(super) fn apply(image: &mut Pixmap, g: ScriptGlow) {
    let (w, h) = (image.width() as usize, image.height() as usize);
    let extraction = Extraction::new(g);
    let pixels = image.data_mut().as_chunks_mut::<4>().0;
    let mut plane: Vec<_> = pixels
        .iter()
        .map(|&p| extraction.extract(straight_yc(p)))
        .collect();
    let total = if g.speed == 0 {
        diffuse::<false>(&mut plane, w, h, g.radius)
    } else {
        diffuse::<true>(&mut plane, w, h, g.radius)
    };
    for (pixel, light) in pixels.iter_mut().zip(total) {
        let light = extraction.decode(light);
        if light != [0; 3] {
            *pixel = premultiplied_yc(composite(straight_yc(*pixel), light));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::{ScriptRasterError, filters};
    use freya_nle_core::exo::ScriptFilter;

    #[test]
    fn glow_spreads_one_highlight_through_six_successive_windows() {
        assert_eq!(radii(10), [2, 3, 4, 5, 7, 10]);
        assert_eq!(radii(250), [2, 5, 14, 36, 95, 250]);
        assert_eq!(radii(2000), [2, 8, 32, 126, 502, 2000]);
        // Centre row of a 15x13 plane, including the window clipping on
        // each axis. These are YC values before conversion to 8-bit alpha.
        for (speed, expected) in [
            (0, [27, 37, 64, 93, 121, 310, 332, 334]),
            (10, [140, 187, 303, 410, 510, 1049, 1105, 1110]),
            (60, [2762, 2844, 2987, 3080, 3148, 3396, 3416, 3417]),
        ] {
            let g = ScriptGlow {
                threshold: 0,
                radius: 10,
                speed,
                fixed: true,
                ..Default::default()
            };
            let e = Extraction::new(g);
            let mut plane = vec![Light::default(); 15 * 13];
            plane[6 * 15 + 7] = e.extract([4096, 0, 0, 4096]);
            let total = if speed == 0 {
                diffuse::<false>(&mut plane, 15, 13, 10)
            } else {
                diffuse::<true>(&mut plane, 15, 13, 10)
            };
            for x in 0..15 {
                assert_eq!(e.decode(total[6 * 15 + x]), [expected[x.min(14 - x)], 0, 0]);
            }
        }
    }

    #[test]
    fn glow_threshold_uses_coverage_and_colour_requires_an_enabled_tint() {
        let g = ScriptGlow {
            intensity: 1500,
            threshold: 500,
            color: 0xff0000,
            ..Default::default()
        };
        let e = Extraction::new(g);
        assert_eq!(e.decode(e.extract([4096, -300, 400, 2047])), [0; 3]);
        assert_eq!(
            e.decode(e.extract([4096, -300, 400, 2048])),
            [2048, -150, 200]
        );
        let tint = Extraction::new(ScriptGlow {
            no_color: false,
            ..g
        });
        assert_eq!(
            tint.decode(tint.extract([4096, 0, 0, 4096])),
            [1225, -691, 2048]
        );
        let mut light = Light {
            y: 8192.0,
            chroma: [1000, -1000],
        };
        light.accumulate::<false>(Light {
            y: 4096.0,
            chroma: [200, -201],
        });
        assert_eq!(e.decode(light), [8192, 600, -601]);
        assert_eq!(
            composite([1024, 0, 0, 2048], [1024, 300, -300]),
            [2048, 400, -400, 3072]
        );
        assert_eq!(composite([0; 4], [512, 32, -32]), [4096, 256, -256, 512]);
    }

    #[test]
    fn glow_charges_reused_planes_once_but_all_twelve_passes() {
        let mut src = Pixmap::new(1, 8).unwrap();
        src.data_mut().as_chunks_mut::<4>().0.fill([12, 20, 33, 45]);
        let live = 8 * 4 + scratch_bytes(1, 8);
        let cost = 8 * 4 * 12;
        let run = |limit, work: &mut usize| {
            filters::apply(
                src.clone(),
                ScriptFilter::Glow(ScriptGlow {
                    fixed: true,
                    ..Default::default()
                }),
                (1, 8),
                limit,
                work,
            )
        };
        let mut work = cost;
        assert!(matches!(
            run(live - 1, &mut work),
            Err(ScriptRasterError::BufferBudget)
        ));
        assert!(matches!(
            run(live, &mut (cost - 1)),
            Err(ScriptRasterError::BufferBudget)
        ));
        assert_eq!(run(live, &mut work).unwrap().unwrap().data(), src.data());
        assert_eq!(work, 0);
    }
}
