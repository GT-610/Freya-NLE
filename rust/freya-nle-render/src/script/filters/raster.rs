//! Classic object raster: each scanline integrates the displacement interval
//! between its two neighbours, including transparent samples outside the image.

use super::Pixmap;
use std::f64::consts::TAU;

pub(super) fn apply(
    image: &Pixmap,
    dest: &mut Pixmap,
    height: u32,
    speed: i32,
    time: f64,
    vertical: bool,
    random: bool,
) {
    let (w, h) = (image.width() as usize, image.height() as usize);
    let (lines, length, expanded, stride) = if vertical {
        (w, h, dest.height() as usize, w)
    } else {
        (h, w, dest.width() as usize, 1)
    };
    let amplitude = ((expanded - length) / 2) as i32;
    // Truncate the travelling phase *after* adding the integer origin.
    let travel = time * f64::from(speed) * f64::from(height) * 0.01;
    let phase = (travel - (lines / 2) as f64) as i64 as i32;
    let displacement = |i| offset(i, phase, height as i32, amplitude, random);
    let mut prev = displacement(-1);
    let mut current = displacement(0);
    let src = image.data().as_chunks::<4>().0;
    let dst = dest.data_mut().as_chunks_mut::<4>().0;
    for line in 0..lines {
        let next = displacement(line as i32 + 1);
        // At output coordinate zero both ends are nonpositive, so start
        // empty and slide one pixel at a time regardless of the amplitude.
        let left = (amplitude - prev.min(next)) as usize;
        let right = (amplitude - prev.max(next)) as usize;
        let count = (left - right + 1) as u32;
        (prev, current) = (current, next);
        let from = if vertical { line } else { line * length };
        let to = if vertical { line } else { line * expanded };
        let mut sum = [0u32; 4];
        for i in 0..expanded {
            let enter = i.wrapping_sub(right);
            let leave = i.wrapping_sub(left + 1);
            if enter < length {
                let p = src[from + enter * stride];
                for c in 0..4 {
                    sum[c] += u32::from(p[c]);
                }
            }
            if leave < length {
                let p = src[from + leave * stride];
                for c in 0..4 {
                    sum[c] -= u32::from(p[c]);
                }
            }
            dst[to + i * stride] = sum.map(|v| ((v + count / 2) / count) as u8);
        }
    }
}

fn offset(line: i32, phase: i32, period: i32, amplitude: i32, random: bool) -> i32 {
    // Classic adds 0.5 then truncates towards zero, even on negative lobes.
    let wave = |x: i32, size: i32| {
        ((f64::from(x) * TAU / f64::from(period)).sin() * f64::from(size) + 0.5) as i32
    };
    if !random {
        return wave(line.wrapping_add(phase), amplitude);
    }
    // Three harmonics at each of three phase speeds. Only the amplitude
    // changes between cycles, so sampling out of order needs no RNG state.
    let mut sum = 0;
    for octave in 0..3 {
        for (shift, seed) in [0, 7, 13].into_iter().enumerate() {
            let x = line.wrapping_add(phase >> shift) << octave;
            let limit = 65536 >> (octave + shift);
            let size = (sample(x / period, seed + octave as u32) * (limit + 1)) >> 16;
            sum += wave(x, size as i32);
        }
    }
    sum * amplitude / 200_704 // 65536 * (1 + 1/2 + 1/4)^2
}

// Unlike obj.rand, this mixer uses unsigned shifts, remainder and a 16-bit
// result. A named Lua call uses the standalone raster descriptor (seed zero).
fn sample(cycle: i32, seed: u32) -> u32 {
    let mix = |v: u32| v ^ (v << 7) ^ (v >> 2);
    let state = seed.wrapping_add(mix(cycle as u32));
    let value = mix((state.wrapping_mul(73) ^ 0x137b_d137)
        .wrapping_add(state)
        .wrapping_add(state % 0x1c2d));
    (value ^ (value >> 16)) & 0xffff
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_follow_signed_phase_and_random_amplitude_envelopes() {
        let offsets = |phase, period, amplitude, random| {
            std::array::from_fn::<_, 10, _>(|i| {
                offset(i as i32 - 1, phase, period, amplitude, random)
            })
        };
        assert_eq!(offsets(-4, 8, 4, false), [3, 0, -2, -3, -2, 0, 3, 4, 3, 0]);
        assert_eq!(
            offsets(-4, 9, 100, true),
            [-25, -14, -15, 5, 11, 16, 19, 3, -9, -20]
        );
        assert_eq!(
            offsets(5, 9, 100, true),
            [8, 26, 17, 4, -10, -12, -4, -11, -10, -1]
        );
    }

    #[test]
    fn travel_uses_signed_hundredths_and_truncates_after_centering() {
        let mut src = Pixmap::new(1, 9).unwrap();
        src.data_mut().fill(255);
        let render = |speed, time| {
            let mut dst = Pixmap::new(9, 9).unwrap();
            apply(&src, &mut dst, 8, speed, time, false, false);
            dst
        };
        let still = render(0, 0.0);
        // -4 + 0.5 truncates to -3, while -4 - 0.5 truncates to -4.
        let forward = render(25, 0.25);
        assert_eq!(&forward.data()[..8 * 36], &still.data()[36..]);
        assert_eq!(render(-25, 0.25).data(), still.data());
        assert_eq!(render(-100, 1.0).data(), still.data());
    }

    #[test]
    fn averages_premultiplied_samples_across_both_neighbours_on_either_axis() {
        for vertical in [false, true] {
            let size = |length| if vertical { (8, length) } else { (length, 8) };
            let (w, h) = size(1);
            let mut src = Pixmap::new(w, h).unwrap();
            src.data_mut()
                .as_chunks_mut::<4>()
                .0
                .fill([120, 60, 0, 180]);
            let (w, h) = size(9);
            let mut dst = Pixmap::new(w, h).unwrap();
            apply(&src, &mut dst, 8, 0, 0.0, vertical, false);
            for (line, (start, end)) in [
                (1, 6),
                (4, 7),
                (6, 6),
                (4, 7),
                (1, 6),
                (0, 4),
                (1, 1),
                (0, 4),
            ]
            .into_iter()
            .enumerate()
            {
                for i in 0..9 {
                    let index = if vertical { i * 8 + line } else { line * 9 + i };
                    let expected = if (start..=end).contains(&i) {
                        [120, 60, 0, 180].map(|v| v / (end - start + 1) as u8)
                    } else {
                        [0; 4]
                    };
                    assert_eq!(
                        dst.data().as_chunks::<4>().0[index],
                        expected,
                        "{vertical}: {line}, {i}"
                    );
                }
            }
        }
    }
}
