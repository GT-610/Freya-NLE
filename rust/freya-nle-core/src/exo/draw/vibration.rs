//! The object version of vibration adds 20.12 offsets to the draw state.
//! It never moves pixels within the current image.

use crate::exo::exedit_oscillator_step;
use std::f64::consts::PI;

pub(super) struct Vibration {
    amplitude: [i32; 3],
    period: i32,
    random: bool,
    complex: bool,
}

impl Default for Vibration {
    fn default() -> Self {
        Self {
            amplitude: [10, 10, 0],
            period: 1,
            random: true,
            complex: false,
        }
    }
}

impl Vibration {
    pub(super) fn set(&mut self, name: &str, value: f64) -> bool {
        let value = value.round_ties_even() as i32;
        match name {
            "X" | "x" => self.amplitude[0] = value.clamp(-500, 500),
            "Y" | "y" => self.amplitude[1] = value.clamp(-500, 500),
            "Z" | "z" => self.amplitude[2] = value.clamp(-500, 500),
            "周期" | "period" | "speed" => self.period = value.clamp(1, 100),
            "强度随机变化" | "強さをランダムにする" | "random" => {
                self.random = value != 0
            }
            "复杂振动" | "複雑に振動" | "complex" => self.complex = value != 0,
            // The twitch preset passes this unused key. The CN descriptor
            // matches only 复杂振动 for its second checkbox.
            "反复振动" => (),
            _ => return false,
        }
        true
    }

    pub(super) fn offsets(&self, frame: i32) -> [i32; 3] {
        let mut total = [0; 3];
        let mut period = self.period;
        let mut octave = 0u32;
        while period > 0 {
            let cycle = frame / period;
            let phase = PI * f64::from(frame % period) / f64::from(period)
                + if cycle & 1 == 0 { 0.0 } else { PI };
            // Only the random one-frame oscillator switches to cosine.
            let wave = if self.random && period == 1 {
                phase.cos()
            } else {
                phase.sin()
            };
            let mut gains = [4096; 3];
            if self.random {
                // Named effects use a standalone descriptor and index zero.
                // Reseed on every half-wave, independently of both Lua RNGs.
                let mut state = octave * 0xdf3;
                let mix = (cycle ^ (cycle << 7) ^ (cycle >> 2)) as u32;
                for _ in 0..=cycle % 7 {
                    state = exedit_oscillator_step(state.wrapping_add(mix));
                }
                for gain in &mut gains {
                    state = exedit_oscillator_step(state);
                    *gain = ((state ^ (state >> 16)) & 4095) as i32;
                }
            }
            for axis in 0..3 {
                // Truncate each harmonic separately before the signed shift.
                let delta = (f64::from(self.amplitude[axis] * gains[axis]) * wave) as i32;
                total[axis] += delta >> octave;
            }
            if !self.complex {
                break;
            }
            period /= 2;
            octave += 1;
        }
        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_axes_restart_each_half_wave_and_each_octave() {
        let mut v = Vibration::default();
        assert_eq!(v.offsets(0), [5010, 29760, 0]);
        assert_eq!(v.offsets(1), [-7880, -27500, 0]);
        v.amplitude = [11, -5, 3];
        v.period = 6;
        assert_eq!(v.offsets(3), [5511, -14880, 9540]);
        assert_eq!(v.offsets(9), [-8668, 13750, -11565]);
        assert_eq!(v.offsets(6), [0; 3]);
        v.complex = true;
        assert_eq!(v.offsets(6), [9303, -2769, 1169]);
        assert_eq!(v.offsets(23), [-32452, 13567, -4397]);
        assert_eq!(v.offsets(3), [2095, -14474, 9227]);
        v.random = false;
        v.period = 1;
        assert_eq!(v.offsets(1), [0; 3]);
    }
}
