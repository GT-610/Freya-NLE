//! Classic `getaudio` works on just one video frame of signed mono PCM.
//! Fourier and spectrum share the same unwindowed 2,048-point transform,
//! but differ in how they combine multiple blocks and map frequencies.

use super::{
    Arc, LuaError, LuaUserdata, Path, Rc, Value, Vm, field, host_error, host_state,
    local_media_path, need_media, number_arg, table_set,
};
use std::cell::{Cell, RefCell};
use std::sync::OnceLock;

const N: usize = 2048;
const BINS: usize = N / 2;
const BANDS: usize = 512;
pub(super) const REQUEST: &str = "needs-audio";

/// A single host mix block. Share the analysis between scripts, pixel retries
/// and band counts, but never expose the host's storage as a Lua table.
#[derive(Debug)]
pub struct ScriptAudio {
    rate: u32,
    mono: Vec<i16>,
    analysis: OnceLock<Analysis>,
}

#[derive(Debug)]
struct Analysis {
    fourier: Vec<i16>,
    bands: Vec<i16>,
}

impl ScriptAudio {
    /// Enough for one second even at 192 kHz, bounded independently of Lua.
    pub const MAX_SAMPLES: usize = 262_144;

    /// Take the difference between adjacent absolute sample boundaries. A
    /// rounded fixed block length drifts when frame rate does not divide rate.
    pub fn sample_window(frame: i32, fps: f64, rate: u32) -> Option<(i64, usize)> {
        if frame < 0 || !fps.is_finite() || fps <= 0.0 || !(1..=192_000).contains(&rate) {
            return None;
        }
        let boundary = |f: f64| (f * f64::from(rate) / fps).floor();
        let start = boundary(f64::from(frame));
        let count = boundary(f64::from(frame) + 1.0) - start;
        (0.0..=Self::MAX_SAMPLES as f64)
            .contains(&count)
            .then_some((start as i64, count as usize))
    }

    pub fn from_stereo(rate: u32, samples: &[f32]) -> Option<Self> {
        let (frames, extra) = samples.as_chunks::<2>();
        if rate == 0 || !extra.is_empty() || frames.len() > Self::MAX_SAMPLES {
            return None;
        }
        // Quantize each channel before averaging, truncating odd negative
        // sums towards zero, as in the classic two-channel callback.
        let pcm = |x: f32| i32::from((x * 32768.0).round() as i16);
        let mono = frames
            .iter()
            .map(|&[l, r]| ((pcm(l) + pcm(r)) / 2) as i16)
            .collect();
        Some(Self {
            rate,
            mono,
            analysis: OnceLock::new(),
        })
    }

    fn analyze(&self) -> &Analysis {
        self.analysis.get_or_init(|| {
            let mut fourier = vec![0; BINS];
            let mut peaks = vec![0; BANDS];
            for start in (0..self.mono.len()).step_by(N) {
                let mut power = block_power(&self.mono, start);
                // Fourier returns the last block, not a peak hold.
                if start + N >= self.mono.len() {
                    for (out, energy) in fourier.iter_mut().zip(&power) {
                        *out = (energy.sqrt() * 48.0) as i16;
                    }
                }
                accumulate_bands(&mut power, &mut peaks);
            }
            Analysis {
                fourier,
                bands: smooth(&peaks, 1, 0),
            }
        })
    }
}

/// Repeat short frames and wrap the last partial block to the beginning of
/// this same frame. Bin 0 is DC; the Nyquist bin is not returned.
fn block_power(mono: &[i16], start: usize) -> Vec<f64> {
    static ROOTS: OnceLock<Vec<(f64, f64)>> = OnceLock::new();
    let roots = ROOTS.get_or_init(|| {
        (0..BINS)
            .map(|i| (std::f64::consts::TAU * i as f64 / N as f64).sin_cos())
            .collect()
    });
    let mut data = vec![(0.0, 0.0); N];
    for i in 0..N {
        let reversed = i.reverse_bits() >> (usize::BITS - N.ilog2());
        data[reversed].0 = f64::from(mono[(start + i) % mono.len()]) / 32768.0;
    }
    for stage in 1..=N.ilog2() {
        let width = 1 << stage;
        for block in data.chunks_exact_mut(width) {
            let (left, right) = block.split_at_mut(width / 2);
            for (k, (a, b)) in left.iter_mut().zip(right).enumerate() {
                let (s, c) = roots[k * (N / width)];
                let re = b.0 * c - b.1 * s;
                let im = b.0 * s + b.1 * c;
                *b = (a.0 - re, a.1 - im);
                *a = (a.0 + re, a.1 + im);
            }
        }
    }
    data[..BINS].iter().map(|&(x, y)| x * x + y * y).collect()
}

fn accumulate_bands(power: &mut [f64], peaks: &mut [i16]) {
    // Fill single-bin troughs in the low half only, using the original
    // neighbours. The classic spectrum starts at bin 2, not DC.
    let mut previous = power[0];
    for i in 1..BANDS - 1 {
        let current = power[i];
        power[i] = current.max(previous.min(power[i + 1]));
        previous = current;
    }
    static EDGES: OnceLock<Vec<f64>> = OnceLock::new();
    let edges = EDGES.get_or_init(|| {
        (0..=BANDS)
            .map(|i| {
                let t = i as f64 / BANDS as f64;
                2.0 * 384.0_f64.powf(t) + 256.0 * t.powi(9)
            })
            .collect()
    });
    for (peak, edge) in peaks.iter_mut().zip(edges.windows(2)) {
        let (lo, hi) = (edge[0], edge[1]);
        let i = lo as usize;
        let energy = if hi - lo < 1.0 {
            // Narrow bands interpolate at their left edge, even across a bin boundary.
            (power[i] * (1.0 - lo.fract()) + power[i + 1] * lo.fract()) * (hi - lo)
        } else {
            (i..hi.ceil() as usize)
                .map(|j| power[j] * (hi.min((j + 1) as f64) - lo.max(j as f64)))
                .sum()
        };
        *peak = (*peak).max(((energy.sqrt() * 48.0) as i32 - 64).clamp(0, 32767) as i16);
    }
}

/// Integer triangular filter, renormalized where the kernel meets an edge.
fn smooth(input: &[i16], radius: usize, falloff: usize) -> Vec<i16> {
    (0..input.len())
        .map(|i| {
            let mut sum = 0;
            let mut total = 0;
            let start = i.saturating_sub(radius);
            let end = (i + radius + 1).min(input.len());
            for (j, &level) in input.iter().enumerate().take(end).skip(start) {
                let weight = (radius + 1) * 256 - i.abs_diff(j) * (256 + falloff);
                total += weight;
                sum += weight * level as usize;
            }
            (sum / total) as i16
        })
        .collect()
}

impl Analysis {
    fn spectrum(&self, size: usize) -> Vec<i16> {
        let mut result = vec![0; size];
        if size <= BANDS {
            for (i, &v) in self.bands.iter().enumerate() {
                // The rounded final index can be one past the requested range.
                if let Some(level) = result.get_mut((i * size + BANDS / 2) / BANDS) {
                    *level = (*level).max(v);
                }
            }
        } else {
            for (i, out) in result.iter_mut().enumerate() {
                let (j, r) = (i * BANDS / size, i * BANDS % size);
                let next = self.bands.get(j + 1).copied().unwrap_or(0);
                *out = ((self.bands[j] as usize * (size - r) + next as usize * r) / size) as i16;
            }
        }
        match size {
            0..16 => result,
            16..128 => smooth(&result, 1, 256 - size * 2),
            _ => smooth(&result, size / 128, 0),
        }
    }
}

/// A shared analysis can already be warm from another object. Charge its
/// first use once per layer budget, regardless of evaluation order or retries.
#[derive(Debug, Clone)]
pub(super) struct Block {
    audio: Arc<ScriptAudio>,
    charged: Rc<Cell<bool>>,
}
impl LuaUserdata for Block {}

impl Block {
    pub(super) fn new(audio: Arc<ScriptAudio>) -> Self {
        Self {
            audio,
            charged: Rc::default(),
        }
    }
}

#[derive(Debug)]
struct FileBlock {
    path: String,
    frame: i32,
    fps: f64,
    block: Option<Block>,
}

#[derive(Debug, Clone)]
pub(super) struct Files {
    decode: fn(&Path, i32, f64) -> Option<ScriptAudio>,
    entries: Rc<RefCell<Vec<FileBlock>>>,
}
impl LuaUserdata for Files {}

impl Files {
    pub(super) fn new(decode: fn(&Path, i32, f64) -> Option<ScriptAudio>) -> Self {
        Self {
            decode,
            entries: Rc::default(),
        }
    }

    fn read(
        &self,
        vm: &mut Vm,
        path: String,
        frame: i32,
        fps: f64,
    ) -> Result<Option<Block>, LuaError> {
        let mut entries = self.entries.borrow_mut();
        if let Some(entry) = entries
            .iter()
            .find(|e| e.path == path && e.frame == frame && e.fps == fps)
        {
            return Ok(entry.block.clone());
        }
        // Including failed opens, at most eight decodes or 4 MiB of mono
        // samples per layer. A pixel retry keeps the original file snapshot.
        if entries.len() >= 8 {
            return Err(host_error(vm, "audio file load budget exceeded"));
        }
        let block = (self.decode)(Path::new(&path), frame, fps)
            .map(Arc::new)
            .map(Block::new);
        entries.push(FileBlock {
            path,
            frame,
            fps,
            block: block.clone(),
        });
        Ok(block)
    }
}

pub(super) fn getaudio(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let Value::Str(file) = vm.nat_arg(function, arguments, 1) else {
        return Ok(0);
    };
    let Value::Str(kind) = vm.nat_arg(function, arguments, 2) else {
        return Ok(0);
    };
    let kind = kind.as_bytes();
    let size = if arguments < 4 {
        4096
    } else {
        super::super::globals::lua_integer(
            number_arg(vm, function, arguments, 3).unwrap_or_default(),
        )
    };
    if size < 1 {
        return Ok(0);
    }
    let state = host_state(vm, function)?;
    let block = if file.as_bytes() == b"audiobuffer" {
        let Value::Userdata(mix) = field(vm, state, "audio") else {
            super::set_table_field(vm, state, "needs_audio", Value::Bool(true))?;
            return Err(host_error(vm, REQUEST));
        };
        mix.downcast::<Block>().expect("host audio").clone()
    } else {
        let Some(path) = local_media_path(vm, state, file.as_bytes())? else {
            return Ok(0);
        };
        let Value::Userdata(files) = field(vm, state, "audio_files") else {
            return Err(need_media(vm, state));
        };
        let (Value::Int(frame), Value::Float(fps)) =
            (vm.nat_upval(function, 1), vm.nat_upval(function, 2))
        else {
            unreachable!()
        };
        let files = files.downcast::<Files>().expect("host audio decoder");
        let Some(block) = files.read(vm, path, frame as i32, fps)? else {
            return Ok(0);
        };
        block
    };
    let audio = &block.audio;
    let size = size as usize;
    let count = match kind {
        b"fourier" => BINS,
        b"spectrum" => size.min(BINS),
        _ => size.min(audio.mono.len()),
    };
    // Bound both the actual FFT work and repeated table fills, including
    // calls that reuse the analysis instead of allocating a new table.
    let blocks = if matches!(kind, b"fourier" | b"spectrum") && !block.charged.replace(true) {
        audio.mono.len().div_ceil(N)
    } else {
        0
    };
    // Even one output band scans all 512 source bands. Larger spectra
    // also run the triangular filter, at most 17 taps per output value.
    let spectrum_work = if kind == b"spectrum" {
        BANDS + count * (count / 128 * 2 + 1)
    } else {
        0
    };
    let remaining = vm.instr_budget_remaining().unwrap_or(0)
        - (count * 8 + blocks * N * 8 + spectrum_work) as i64;
    vm.set_instr_budget(Some(remaining.max(0)));
    if remaining <= 0 {
        return Err(host_error(vm, "audio work budget exceeded"));
    }
    let bands;
    let values = match kind {
        b"fourier" => audio.analyze().fourier.as_slice(),
        b"spectrum" => {
            bands = audio.analyze().spectrum(count);
            &bands
        }
        _ => &audio.mono[..count],
    };
    let target = vm.nat_arg(function, arguments, 0);
    let table = match target {
        Value::Table(t) => t,
        Value::Nil => vm.new_table().build(),
        _ => return Err(host_error(vm, "obj.getaudio expects a table or nil")),
    };
    for (index, &value) in values.iter().enumerate() {
        table_set(
            vm,
            table,
            Value::Int(index as i64 + 1),
            Value::Int(value.into()),
        )?;
    }
    let result = [
        Value::Int(count as i64),
        Value::Int(audio.rate.into()),
        Value::Table(table),
    ];
    Ok(vm.nat_return(function, &result[..if target.is_nil() { 3 } else { 2 }]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_frame_windows_are_contiguous_and_bounded() {
        let fps = 30_000.0 / 1001.0;
        let mut first = 0;
        for frame in 0..30_000 {
            let (start, count) = ScriptAudio::sample_window(frame, fps, 48_000).unwrap();
            assert_eq!(start, first);
            assert!(matches!(count, 1601 | 1602));
            first += count as i64;
        }
        assert_eq!(first, 48_000 * 1001);
        assert!(ScriptAudio::sample_window(0, 0.1, 48_000).is_none());
        assert!(ScriptAudio::sample_window(0, f64::NAN, 48_000).is_none());
        assert!(ScriptAudio::sample_window(0, 30., 0).is_none());
    }

    #[test]
    fn fourier_keeps_the_last_block_but_spectrum_holds_peaks() {
        let mut samples = [0., 0., 0.5, 0.5, 0., 0., -0.5, -0.5].repeat(N / 4);
        samples.resize(N * 4, 1.0);
        let frame = ScriptAudio::from_stereo(48_000, &samples).unwrap();
        let analysis = frame.analyze();
        assert_eq!(analysis.fourier[0], 32767);
        assert!(analysis.fourier[1..].iter().all(|v| *v == 0));
        assert_eq!(analysis.bands[458..461], [6128, 12256, 6128]);
        assert_eq!(analysis.spectrum(10), [0, 0, 0, 0, 0, 0, 0, 0, 0, 12256]);
    }

    #[test]
    fn narrow_bands_interpolate_low_frequencies_and_suppress_dc() {
        let mut power = vec![0.; BINS];
        power[0] = 1e6;
        let mut peaks = vec![0; BANDS];
        accumulate_bands(&mut power, &mut peaks);
        assert!(peaks.iter().all(|v| *v == 0));
        power[8] = 512. * 512.;
        accumulate_bands(&mut power, &mut peaks);
        assert_eq!(peaks[118..121], [6945, 7345, 7224]);
    }

    #[test]
    fn rejects_malformed_or_oversized_input_before_allocating_mono() {
        assert!(ScriptAudio::from_stereo(0, &[]).is_none());
        assert!(ScriptAudio::from_stereo(48_000, &[0.]).is_none());
        assert!(
            ScriptAudio::from_stereo(48_000, &vec![0.; (ScriptAudio::MAX_SAMPLES + 1) * 2])
                .is_none()
        );
    }
}
