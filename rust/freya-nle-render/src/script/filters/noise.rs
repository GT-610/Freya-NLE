//! ExEdit's six object noise types. The field is fixed across clips; a seed
//! translates its three coordinates rather than restarting a random stream.

use super::{Pixmap, alpha12, reduce_alpha};
use freya_nle_core::exo::{ScriptNoise, exedit_random_step};
use std::f64::consts::{PI, TAU};
use std::sync::LazyLock;

static WEIGHTS: LazyLock<[i32; 256]> = LazyLock::new(|| {
    std::array::from_fn(|i| ((1.0 + (i as f64 * PI / 256.0).cos()) * 2048.0) as i32)
});

/// Smooth a toroidal 256² lattice with the separable [1, 2, 1] kernel.
/// Normalize only after both axes, retaining the original signed truncation.
static FIELD: LazyLock<Vec<i16>> = LazyLock::new(|| {
    let mut state = 0x1234_5678;
    let mut field: Vec<_> = (0..65536)
        .map(|_| {
            state = exedit_random_step(state);
            state & 0xffffff
        })
        .collect();
    let mut line = [0; 256];
    for (stride, pitch) in [(1, 256), (256, 1)] {
        for i in 0..256 {
            let start = i * pitch;
            for (j, v) in line.iter_mut().enumerate() {
                *v = field[start + j * stride];
            }
            for j in 0..256 {
                field[start + j * stride] =
                    line[(j + 255) & 255] + 2 * line[j] + line[(j + 1) & 255];
            }
        }
    }
    let min = *field.iter().min().unwrap();
    let range = i64::from(*field.iter().max().unwrap() - min);
    field
        .into_iter()
        .map(|v| (i64::from(v - min) * 4096 / range - 2048) as i16)
        .collect()
});

/// X and Z have cosine weights; Y deliberately interpolates linearly. The
/// raw grid hashes unwrapped indices instead of looking up the smooth tile.
fn grid([x, y, z]: [i32; 3], at: impl Fn(i32, i32) -> i32) -> i32 {
    let weight = |v: i32| WEIGHTS[(v & 255) as usize];
    let mix = |a: i32, b: i32, w: i32| b + (((a - b) * w) >> 12);
    let plane = |k: i32| {
        let x0 = (x >> 8) + k * 79;
        let y0 = (y >> 8) + k * 79;
        let row = |j| {
            let a = at(x0, j);
            if x & 255 == 0 {
                a
            } else {
                mix(a, at(x0 + 1, j), weight(x))
            }
        };
        let a = row(y0);
        if y & 255 == 0 {
            a
        } else {
            a + (((row(y0 + 1) - a) * (y & 255)) >> 8)
        }
    };
    let a = plane(z >> 8);
    if z & 255 == 0 {
        a
    } else {
        mix(a, plane((z >> 8) + 1), weight(z))
    }
}

fn sample(kind: u8, mut point: [i32; 3]) -> i32 {
    if kind == 3 {
        point[2] = point[2].wrapping_mul(10);
        return grid(point, |x, y| {
            let n = exedit_random_step(x.wrapping_add(y << 8));
            (n ^ (n / 17)) & 4095
        });
    }
    let field = &*FIELD;
    let x = point[0];
    let mut sum = 0;
    for _ in 0..6 {
        let value = grid(point, |x, y| {
            i32::from(field[(((y & 255) << 8) | (x & 255)) as usize])
        });
        sum = (sum >> 1)
            + if matches!(kind, 1 | 2 | 4) {
                value.abs()
            } else {
                value
            };
        point = [
            (point[0] >> 1) + 7,
            (point[1] >> 1) + 17,
            (point[2] >> 1) + 31,
        ];
    }
    match kind {
        1 => 4096 - 2 * sum,
        2 => 2 * sum,
        4 => {
            let phase = f64::from(2048 - sum) + f64::from(x) / 16.0;
            2048 + (2048.0 * (phase * PI / 1024.0).sin()) as i32
        }
        5 => 2048 + (2048.0 * (TAU * (f64::from(sum) * TAU / 1024.0).sin()).sin()) as i32,
        _ => 2048 + sum,
    }
}

fn modulate(input: i32, value: i32, strength: i32) -> i32 {
    if strength <= 4096 {
        let change = ((value - 4096) * input) >> 12;
        input + ((change * strength) >> 12)
    } else {
        (((value * input) >> 12) * (8192 - strength)) >> 12
    }
}

pub(super) fn apply(image: &mut Pixmap, noise: ScriptNoise) {
    let mut origin = noise.offset;
    if noise.seed != 0 {
        for (i, v) in origin.iter_mut().enumerate() {
            let index = (noise.seed as u16).wrapping_add(i as u16) as usize;
            *v = v.wrapping_add(i32::from(FIELD[index]) << 8);
        }
    }
    let [dx, dy] = noise.step.map(|step| step.clamp(0, 25600));
    let (w, h) = (image.width() as i32, image.height() as i32);
    let x0 = origin[0].wrapping_sub(w * dx / 2);
    let y0 = origin[1].wrapping_sub(h * dy / 2);
    let threshold = noise.threshold.clamp(0, 4095);
    let gain = (1 << 24) / (4096 - threshold);
    let strength = noise.strength.clamp(0, 8192);
    for (y, row) in image
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .chunks_exact_mut(w as usize)
        .enumerate()
    {
        let v = y0.wrapping_add(y as i32 * dy);
        for (x, p) in row.iter_mut().enumerate() {
            if p[3] == 0 {
                continue;
            }
            let u = x0.wrapping_add(x as i32 * dx);
            let raw = (sample(noise.kind, [u, v, origin[2]]) - threshold).max(0);
            // The unfiltered fourth type subtracts the threshold without
            // stretching the remaining range back to white.
            let value = if noise.kind == 3 {
                raw
            } else {
                ((i64::from(raw) * i64::from(gain)) >> 12).min(4096) as i32
            };
            if noise.luma {
                // A change in Y shifts all three channels by the same amount,
                // leaving chroma and alpha intact until the RGB gamut clips.
                let [r, g, b, a] = p.map(i32::from);
                let luma = ((r * 4898 + g * 9617 + b * 1869) + 2 * a) / (4 * a);
                let loss = ((luma - modulate(luma, value, strength)) * a + 2048) >> 12;
                for c in &mut p[..3] {
                    *c = c.saturating_sub(loss as u8);
                }
            } else {
                let a = modulate(alpha12(p) as i32, value, strength);
                reduce_alpha(p, a as u32);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::{ScriptRasterError, filters};
    use freya_nle_core::exo::ScriptFilter;

    #[test]
    fn noise_matches_signed_lattice_samples_and_all_six_types() {
        assert_eq!(&FIELD[..5], &[-222, -261, 242, 779, 18]);
        assert_eq!(&FIELD[65533..], &[1002, 578, 628]);
        for (point, expected) in [
            ([0, 0, 0], [1757, 3516, 580, 3407, 457, 2342]),
            ([-115, 945, 80], [1740, 3482, 614, 804, 366, 2686]),
            ([128, 512, 25], [1735, 3472, 624, 993, 404, 2808]),
            ([-32768, 15179, 24576], [682, 1108, 2988, 2929, 4079, 3592]),
        ] {
            assert_eq!(std::array::from_fn(|i| sample(i as u8, point)), expected);
        }
    }

    #[test]
    fn noise_strength_switches_from_mixing_to_attenuation() {
        let render = |luma, strength, threshold| {
            let mut image = Pixmap::new(2, 2).unwrap();
            image
                .data_mut()
                .as_chunks_mut::<4>()
                .0
                .fill([128, 96, 64, 128]);
            apply(
                &mut image,
                ScriptNoise {
                    kind: 3,
                    luma,
                    strength,
                    threshold,
                    ..Default::default()
                },
            );
            image.data().as_chunks::<4>().0[3]
        };
        assert_eq!(render(false, 4096, 0), [106, 80, 53, 106]);
        assert_eq!(render(true, 4096, 0), [111, 79, 47, 128]);
        assert_eq!(render(false, 2048, 4095), [64, 48, 32, 64]);
        assert_eq!(render(false, 6144, 0), [53, 40, 27, 53]);
        assert_eq!(render(false, 8192, 0), [0; 4]);
        assert_eq!(render(true, 8192, 0), [26, 0, 0, 128]);
    }

    #[test]
    fn noise_budgets_octaves_and_wraps_seed_offsets_without_mutating_the_field() {
        let mut image = Pixmap::new(3, 2).unwrap();
        image.data_mut().fill(255);
        let n = ScriptNoise {
            seed: -1,
            step: [256, 0],
            ..Default::default()
        };
        let cost = image.data().len() * 6;
        let run = |n, mut work| {
            filters::apply(image.clone(), ScriptFilter::Noise(n), (3, 2), 24, &mut work)
        };
        assert!(matches!(
            run(n, cost - 1),
            Err(ScriptRasterError::BufferBudget)
        ));
        let actual = run(n, cost).unwrap().unwrap();
        let translated = ScriptNoise {
            seed: 0,
            offset: [628 << 8, -222 << 8, -261 << 8],
            ..n
        };
        assert_eq!(
            actual.data(),
            run(translated, cost).unwrap().unwrap().data()
        );
        assert_eq!(actual.data(), run(n, cost).unwrap().unwrap().data());
        assert_eq!(actual.data()[..12], actual.data()[12..]);
    }
}
