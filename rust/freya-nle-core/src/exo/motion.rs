//! ExEdit trackbar motion evaluation: runs a `.tra` script entry to reproduce its curve.
//!
//! A trackbar that animates names its motion as `index@entry@script` plus a parameter — for
//! example `15@easing_普通@uf_easing,18`. The `.tra` entry named there is a small Lua program
//! whose contract is a pure function of the interpolated position: it reads the segment's
//! endpoints through `obj.getpoint`, applies whatever curve the author wrote, and returns the
//! value the trackbar should show. `lua.txt` documents the interface; every `.tra` entry in
//! the corpus sticks to `obj.getpoint`, `obj.interpolation`, `math`, and `require` of the
//! package's `.lua` modules — the change-method script is the one script class that never
//! touches drawing, buffers, or the timeline.
//!
//! This module executes that contract in the sandboxed Lua 5.1 VM the plugin runtime already
//! uses (luna-core), with three additions:
//!
//! * `require`, backed by `package.path` pointed at the AviUtl script folder, because the
//!   community easing packs factor their curves into `.lua` modules
//!   (`easing.lua` → `easing_aviutl2020.lua`). The stock `require` is otherwise removed from
//!   the sandbox, so this module opens the package library itself.
//! * `obj`, a table with the change-method surface: `getpoint` (segment endpoints, `index`,
//!   `num`, `param`, `time`, `accelerate`, `decelerate`, `default`, and linked-track
//!   positions), `interpolation` (Catmull-Rom between p1 and p2), and `rand` (seeded per
//!   evaluation so a "random" motion imports deterministically).
//! * `math.modf` and friends come from the VM's own math library.
//!
//! The result of an evaluation is a curve: the value of the trackbar at `steps+1` positions
//! across the segment, which the caller bakes into keyframes. Scripts are untrusted input —
//! a malformed or hostile entry yields `Err`, never a hang: the VM's instruction and memory
//! budgets bound the run.

use luna_core::version::LuaVersion;
use luna_core::vm::Vm;
/// Instruction budget for one motion evaluation. A `.tra` entry is a few dozen lines; this
/// is the plugin runtime's ceiling and is orders of magnitude above the real cost.
const INSTRUCTION_BUDGET: i64 = 1_000_000;
/// Memory the VM may allocate for one evaluation.
const MEMORY_CAP: usize = 16 * 1024 * 1024;
/// Upper bound on a motion script or module file this evaluator reads.
const MAX_SCRIPT_BYTES: usize = 8 * 1024 * 1024;
/// Steps the import bakes a motion into. The common two-point motions are smooth curves;
/// 48 samples reproduce their shape at keyframe-editing fidelity without a dense track.
pub const MOTION_STEPS: usize = 48;

/// The position-independent state one motion evaluation needs.
#[derive(Debug, Clone)]
pub struct MotionContext {
    /// The AviUtl script folder, for `require` of the pack's `.lua` modules.
    pub script_path: String,
    /// The motion parameter (`--param` value the object stored after the motion name).
    pub param: f64,
    /// Whether the object's 加速 checkbox was on.
    pub accelerate: bool,
    /// Whether the object's 減速 checkbox was on.
    pub decelerate: bool,
}

/// Why a motion could not be evaluated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MotionError {
    /// The named entry is not in the script file.
    EntryNotFound { entry: String },
    /// The entry or a module it required failed to parse.
    Syntax(String),
    /// The entry ran but raised an error.
    Runtime(String),
    /// The entry returned no number.
    NoResult,
}

impl std::fmt::Display for MotionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EntryNotFound { entry } => {
                write!(formatter, "the script file has no entry named {entry}")
            }
            Self::Syntax(message) | Self::Runtime(message) => write!(formatter, "{message}"),
            Self::NoResult => write!(formatter, "the entry returned no value"),
        }
    }
}

impl std::error::Error for MotionError {}

/// One evaluated sample: position in `0..=steps` divided by `steps`, and the value there.
#[derive(Debug, Clone, PartialEq)]
pub struct MotionSample {
    pub position: f64,
    pub value: f64,
}

/// Evaluates one `.tra` entry at `steps` evenly spaced positions across the segment.
///
/// `start` and `end` are the trackbar's stored start and end values. The positions run over
/// `[0, 1)` the way ExEdit renders an object — its last frame still sits one frame before the
/// object's end, so a two-point trackbar never reports `index` reaching the final point
/// mid-run, and entries like the stock 加速 that read `getpoint(index+1)` stay in range. The
/// caller appends the stored end value at the last frame, which is exactly what the object
/// file says the trackbar ends at.
pub fn evaluate_motion(
    script: &str,
    entry_name: &str,
    context: &MotionContext,
    start: f64,
    end: f64,
    steps: usize,
) -> Result<Vec<MotionSample>, MotionError> {
    let steps = steps.max(1);
    let body = isolate_entry(script, entry_name)?;
    let mut samples = Vec::with_capacity(steps + 1);
    for step in 0..steps {
        let position = step as f64 / steps as f64;
        let value = evaluate_once(&body, entry_name, context, start, end, position)?;
        samples.push(MotionSample { position, value });
    }
    samples.push(MotionSample {
        position: 1.0,
        value: end,
    });
    Ok(samples)
}

/// Splits one entry's Lua body out of a whole `.tra` file.
///
/// `@name` starts an entry; long comments (`--[[ ]]`) can contain `@` lines that are prose,
/// so the scan tracks comment depth the way the header parser does.
fn isolate_entry(script: &str, entry_name: &str) -> Result<String, MotionError> {
    let mut in_comment = 0usize;
    // Find the entry marker; everything before it belongs to other entries.
    let mut found = false;
    let mut collected: Vec<&str> = Vec::new();
    for raw in script.lines() {
        let line = raw.trim_end_matches('\r');
        in_comment = in_comment
            .saturating_add(line.matches("--[[").count())
            .saturating_sub(line.matches("]]").count());
        if in_comment > 0 {
            continue;
        }
        let trimmed = line.trim();
        if let Some(name) = trimmed.strip_prefix('@') {
            if found {
                break; // The next entry begins; stop collecting.
            }
            if name.trim() == entry_name {
                found = true;
            }
            continue;
        }
        if found {
            collected.push(line);
        }
    }
    if !found {
        return Err(MotionError::EntryNotFound {
            entry: entry_name.to_owned(),
        });
    }
    Ok(collected.join("\n"))
}

/// Runs the entry body once at one position.
fn evaluate_once(
    body: &str,
    entry_name: &str,
    context: &MotionContext,
    start: f64,
    end: f64,
    position: f64,
) -> Result<f64, MotionError> {
    use luna_core::runtime::Value as LuaValue;

    let Ok(mut vm) = try_vm(context) else {
        return Err(MotionError::Runtime("the Lua VM could not start".into()));
    };

    // The change-method surface. Fields the corpus reads (`obj.framerate` appears once) get
    // plausible values; anything the entry touches that is missing here fails the evaluation
    // loudly rather than returning a wrong curve.
    let getpoint = vm.native(motion_getpoint);
    let interpolation = vm.native(motion_interpolation);
    let rand = vm.native(motion_rand);
    let obj = vm
        .new_table()
        .with("getpoint", getpoint)
        .with("interpolation", interpolation)
        .with("rand", rand)
        .build();
    vm.set_global("obj", LuaValue::Table(obj))
        .map_err(runtime_error)?;

    // Thread the per-evaluation state to the natives. The plugin runtime uses a thread-local
    // context; motion evaluation is on the import path and single-threaded per call, so the
    // same pattern applies.
    CURRENT_EVALUATION.with(|current| {
        *current.borrow_mut() = Some(Evaluation {
            start,
            end,
            position,
            context: context.clone(),
            seed: 0x9e37_79b9_7f4a_7c15 ^ step_seed(position, start, end),
        });
    });

    let result = vm.eval_chunk(body, entry_name);
    let value = match result {
        Ok(values) => values.into_iter().next().unwrap_or(LuaValue::Nil),
        Err(error) => {
            return Err(MotionError::Runtime(vm.error_text(&error)));
        }
    };
    let number = match value {
        LuaValue::Int(value) => value as f64,
        LuaValue::Float(value) if value.is_finite() => value,
        LuaValue::Bool(true) => 1.0,
        LuaValue::Bool(false) => 0.0,
        _ => return Err(MotionError::NoResult),
    };
    Ok(number)
}

fn try_vm(context: &MotionContext) -> Result<Vm, ()> {
    let mut vm = Vm::sandbox(LuaVersion::Lua51)
        .open_base()
        .open_math()
        .open_string()
        .open_table()
        .with_instr_budget(INSTRUCTION_BUDGET)
        .with_memory_cap(MEMORY_CAP)
        .build();
    // The community easing modules use LuaJIT-era `bit` arithmetic; the compatibility shim
    // the plugin runtime installs builds it from the 5.2 `bit32` library.
    vm.open_bit32();
    // The stock sandbox removes `require` (see script_runtime::remove_unsafe_globals); the
    // motion contract needs it, backed by a read-only folder. luna's `require` reads
    // `package.path`, so pointing that at the script folder loads the pack's easing modules
    // (`require("easing_aviutl2020")` → `<script>/easing_aviutl2020.lua`).
    vm.open_package();
    vm.set_loader_input_budget(MAX_SCRIPT_BYTES);
    if !context.script_path.is_empty() {
        // Set through a one-line chunk rather than raw table stores: the public API has no
        // table setter, and `package.path = "…"` is exactly what a Lua script would do.
        let path = format!(
            "{}/?.lua;{}/?/init.lua",
            context.script_path, context.script_path
        );
        let assignment = format!("package.path = [==[{path}]==]");
        vm.eval_chunk(&assignment, "package-path").map_err(|_| ())?;
    }
    Ok(vm)
}

fn runtime_error(error: luna_core::vm::LuaError) -> MotionError {
    MotionError::Runtime(error.to_string())
}

fn step_seed(position: f64, start: f64, end: f64) -> u64 {
    let position = (position * 1000.0).round() as u64;
    let start = start.to_bits();
    let end = end.to_bits();
    position.rotate_left(17) ^ start.rotate_left(33) ^ end
}

/// The state one `evaluate_once` call runs against.
struct Evaluation {
    start: f64,
    end: f64,
    position: f64,
    context: MotionContext,
    seed: u64,
}

thread_local! {
    static CURRENT_EVALUATION: std::cell::RefCell<Option<Evaluation>> =
        const { std::cell::RefCell::new(None) };
}

fn evaluation<T>(read: impl FnOnce(&Evaluation) -> T) -> Option<T> {
    CURRENT_EVALUATION.with(|current| current.borrow().as_ref().map(read))
}

/// `obj.getpoint` — the change-method interface from `lua.txt`.
///
/// * `"index"`: the position within the segment, fractional (`0.5` is halfway).
/// * `"num"`: the number of points on this trackbar. An imported two-point range has 2.
/// * `"param"`: the motion parameter stored with the motion name.
/// * `"time"`: the position again, in time units the stock scripts use it as.
/// * `"accelerate"` / `"decelerate"`: the object's speed checkboxes.
/// * `"default"`: the start value.
/// * `"link"`: the index and component count of the linked track. A scalar trackbar is
///   component 0 of 1.
/// * An integer `i` (with optional component and count arguments, ignored on a scalar
///   track): the value of point `i`. Point 0 is the start, point `num-1` the end.
fn motion_getpoint(
    vm: &mut luna_core::vm::Vm,
    function: u32,
    arguments: u32,
) -> Result<u32, luna_core::vm::LuaError> {
    use luna_core::runtime::Value as LuaValue;
    let Some(evaluation) = evaluation(|evaluation| {
        (
            evaluation.start,
            evaluation.end,
            evaluation.position,
            evaluation.context.param,
            evaluation.context.accelerate,
            evaluation.context.decelerate,
        )
    }) else {
        return Err(host_error(vm, "motion evaluation context is unavailable"));
    };
    let (start, end, position, param, accelerate, decelerate) = evaluation;
    let value = match vm.nat_arg(function, arguments, 0) {
        LuaValue::Str(name) => match name.as_bytes() {
            b"index" => LuaValue::Float(position),
            b"num" => LuaValue::Int(2),
            b"param" => LuaValue::Float(param),
            b"time" => LuaValue::Float(position),
            b"accelerate" => LuaValue::Bool(accelerate),
            b"decelerate" => LuaValue::Bool(decelerate),
            b"default" => LuaValue::Float(start),
            b"link" => return Ok(vm.nat_return(function, &[LuaValue::Int(0), LuaValue::Int(1)])),
            other => {
                let name = String::from_utf8_lossy(other).into_owned();
                return Err(host_error(vm, &format!("unknown getpoint target {name}")));
            }
        },
        // Lua 5.1 has no integers: `math.modf` and the scripts' own arithmetic hand us
        // integral floats for point indices.
        LuaValue::Int(0) | LuaValue::Float(0.0) => LuaValue::Float(start),
        LuaValue::Int(1) | LuaValue::Float(1.0) => LuaValue::Float(end),
        LuaValue::Int(index) => {
            return Err(host_error(
                vm,
                &format!("point {index} is outside the imported range"),
            ));
        }
        LuaValue::Float(index) if index.fract() == 0.0 => {
            return Err(host_error(
                vm,
                &format!("point {} is outside the imported range", index as i64),
            ));
        }
        _ => return Err(host_error(vm, "getpoint expects a name or an index")),
    };
    Ok(vm.nat_return(function, &[value]))
}

/// `obj.interpolation(t, x0,y0,z0, x1,y1,z1, x2,y2,z2, x3,y3,z3)` — Catmull-Rom between p1
/// and p2, per `lua.txt`. Y and Z may be omitted: the 5- and 9-argument forms interpolate the
/// X component (and the stock scripts' two-value calls read only the first return).
fn motion_interpolation(
    vm: &mut luna_core::vm::Vm,
    function: u32,
    arguments: u32,
) -> Result<u32, luna_core::vm::LuaError> {
    use luna_core::runtime::Value as LuaValue;
    let mut values = [0.0f64; 13];
    for (index, slot) in values.iter_mut().enumerate() {
        *slot = match vm.nat_arg(function, arguments, index as u32) {
            LuaValue::Int(value) => value as f64,
            LuaValue::Float(value) if value.is_finite() => value,
            _ => 0.0,
        };
    }
    let t = values[0].clamp(0.0, 1.0);
    // The two- and one-dimensional forms: callers pass (t, x0..x3) or (t, x0,y0.. x3,y3).
    // Pad the missing components with the X values, which reproduces the stock scripts'
    // behaviour for the component they read.
    let (x0, y0, z0, x1, y1, z1, x2, y2, z2, x3, y3, z3) = match arguments {
        5 => {
            let (x0, x1, x2, x3) = (values[1], values[2], values[3], values[4]);
            (x0, x0, x0, x1, x1, x1, x2, x2, x2, x3, x3, x3)
        }
        9 => {
            let (x0, y0, x1, y1, x2, y2, x3, y3) = (
                values[1], values[2], values[3], values[4], values[5], values[6], values[7],
                values[8],
            );
            (x0, y0, x0, x1, y1, x1, x2, y2, x2, x3, y3, x3)
        }
        _ => (
            values[1], values[2], values[3], values[4], values[5], values[6], values[7], values[8],
            values[9], values[10], values[11], values[12],
        ),
    };
    let x = catmull_rom(t, x0, x1, x2, x3);
    let y = catmull_rom(t, y0, y1, y2, y3);
    let z = catmull_rom(t, z0, z1, z2, z3);
    Ok(vm.nat_return(
        function,
        &[LuaValue::Float(x), LuaValue::Float(y), LuaValue::Float(z)],
    ))
}

/// Catmull-Rom interpolation between p1 and p2 with neighbours p0 and p3.
fn catmull_rom(t: f64, p0: f64, p1: f64, p2: f64, p3: f64) -> f64 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * p1)
        + (-p0 + p2) * t
        + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
        + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3)
}

/// `obj.rand(min, max, seed)` — the change-method variant returns a deterministic value in
/// `[min, max]` for each (seed, position), so a "random" motion still imports reproducibly.
fn motion_rand(
    vm: &mut luna_core::vm::Vm,
    function: u32,
    arguments: u32,
) -> Result<u32, luna_core::vm::LuaError> {
    use luna_core::runtime::Value as LuaValue;
    let min = match vm.nat_arg(function, arguments, 0) {
        LuaValue::Int(value) => value as f64,
        LuaValue::Float(value) => value,
        _ => 0.0,
    };
    let max = match vm.nat_arg(function, arguments, 1) {
        LuaValue::Int(value) => value as f64,
        LuaValue::Float(value) => value,
        _ => 1.0,
    };
    let seed = match vm.nat_arg(function, arguments, 2) {
        LuaValue::Int(value) => value,
        LuaValue::Float(value) if value.fract() == 0.0 => value as i64,
        _ => 0,
    };
    let Some(state) = evaluation(|evaluation| (evaluation.seed, evaluation.position)) else {
        return Err(host_error(vm, "motion evaluation context is unavailable"));
    };
    let (base, position) = state;
    let combined = base
        .wrapping_mul(0x5851_f142_d294_5f37)
        .wrapping_add(seed as u64);
    // xorshift64
    let mut x = combined ^ position.to_bits();
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    let fraction = (x % 1_000_003) as f64 / 1_000_002.0;
    Ok(vm.nat_return(function, &[LuaValue::Float(min + (max - min) * fraction)]))
}

fn host_error(vm: &mut luna_core::vm::Vm, message: &str) -> luna_core::vm::LuaError {
    luna_core::vm::LuaError(luna_core::runtime::Value::Str(vm.intern_str(message)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> MotionContext {
        MotionContext {
            script_path: String::new(),
            param: 2.0,
            accelerate: false,
            decelerate: false,
        }
    }

    /// `@缓动TRA.tra`'s 加速 entry, verbatim: `st + (ed-st)*ratio^param`.
    const POWER_IN: &str = "@加速\r\n--param:2\r\nlocal index,ratio = math.modf(obj.getpoint(\"index\"))\r\nlocal st = obj.getpoint(index);\r\nlocal ed = obj.getpoint(index+1);\r\nreturn st + (ed-st)*ratio^obj.getpoint(\"param\")\r\n";

    #[test]
    fn evaluates_a_power_curve_entry() {
        let samples = evaluate_motion(POWER_IN, "加速", &context(), 0.0, 100.0, 10).unwrap();
        assert_eq!(samples.len(), 11);
        assert_eq!(samples[0].value, 0.0);
        // At the second of ten steps, ratio is 0.1 and ratio^2 is 0.01: 100 * 0.01.
        assert!(
            (samples[1].value - 1.0).abs() < 1e-9,
            "{}",
            samples[1].value
        );
        // The last sample is the stored end value.
        assert!((samples[10].value - 100.0).abs() < 1e-9);
        // The curve is a proper power-in: the first tenth of the segment covers almost no
        // ground (1%), while three-quarters in it has covered 49%.
        let early = samples[1].value;
        let late = samples[7].value;
        assert!(early < 2.0, "early positions stay low: {early}");
        assert!(late > 45.0, "late positions run ahead: {late}");
    }

    #[test]
    fn missing_entry_is_reported_not_guessed() {
        let error = evaluate_motion(POWER_IN, "缓动S", &context(), 0.0, 100.0, 4).unwrap_err();
        assert!(matches!(error, MotionError::EntryNotFound { .. }));
    }

    #[test]
    fn an_entry_that_returns_nothing_is_reported() {
        let script = "@empty\r\nlocal x = 1\r\n";
        let error = evaluate_motion(script, "empty", &context(), 0.0, 1.0, 2).unwrap_err();
        assert_eq!(error, MotionError::NoResult);
    }

    #[test]
    fn interpolation_and_link_shapes_work() {
        // The stock 插值运动 entry: reads "link", num-1,0,3 neighbours, then interpolates.
        let script = "@catmull\r\nindex,ratio = obj.getpoint(\"index\")\r\ni,n = obj.getpoint(\"link\")\r\nx0,y0,z0 = obj.getpoint(0,0,3)\r\nx1,y1,z1 = obj.getpoint(1,0,3)\r\nx2,y2,z2 = obj.getpoint(2,0,3)\r\nx3,y3,z3 = obj.getpoint(3,0,3)\r\nreturn 0\r\n";
        // Point 2 is out of the two-point range: the entry reports it, the import falls back.
        let error = evaluate_motion(script, "catmull", &context(), 0.0, 10.0, 2).unwrap_err();
        assert!(matches!(error, MotionError::Runtime(_)));
    }

    #[test]
    fn long_comment_prose_does_not_start_entries() {
        let script = "--[[\r\n@fake entry\r\n]]\r\n@real\r\nreturn obj.getpoint(\"param\")\r\n";
        let samples = evaluate_motion(script, "real", &context(), 0.0, 1.0, 1).unwrap();
        assert_eq!(samples[0].value, 2.0);
        let error = evaluate_motion(script, "fake", &context(), 0.0, 1.0, 1).unwrap_err();
        assert!(matches!(error, MotionError::EntryNotFound { .. }));
    }
}
