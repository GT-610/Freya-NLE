//! Bounded Lua 5.1 evaluation of two-point ExEdit track motions.
//!
//! Scripts see the stored values in AviUtl units and are sampled at integer source
//! frames. Timeline-, scene-, and linked-track-dependent APIs are not emulated with
//! fabricated values: an unsupported call lets the importer fall back instead.

use super::encoding::TextEncoding;
use super::globals::RandomStream;
use luna_core::runtime::Value;
use luna_core::version::LuaVersion;
use luna_core::vm::{LuaError, Vm};
use std::borrow::Cow;
use std::cell::Cell;
use std::fs::File;
use std::io::Read;
use std::path::Path;

const INSTRUCTIONS_PER_SAMPLE: i64 = 100_000;
const MEMORY_CAP: usize = 16 * 1024 * 1024;
const MAX_LUA_BYTES: usize = 256 * 1024;
const MAX_MODULE_BYTES: u64 = 256 * 1024;
const MAX_SAMPLES: i32 = 49;

/// Shared across all motion tracks in one import, including failed evaluations.
#[derive(Debug)]
pub struct MotionBudget {
    samples: Cell<usize>,
    instructions: Cell<i64>,
}

impl Default for MotionBudget {
    fn default() -> Self {
        Self {
            samples: Cell::new(4096),
            instructions: Cell::new(8_000_000),
        }
    }
}

impl MotionBudget {
    fn start_sample(&self) -> Result<i64, MotionError> {
        let samples = self.samples.get();
        let instructions = self.instructions.get().min(INSTRUCTIONS_PER_SAMPLE);
        if samples == 0 || instructions <= 0 {
            return Err(MotionError::Budget);
        }
        self.samples.set(samples - 1);
        Ok(instructions)
    }

    fn finish_sample(&self, spent: i64) {
        self.instructions.set(self.instructions.get() - spent);
    }
}

/// Source data for a scalar, two-point motion. Destination unit conversion belongs
/// after Lua evaluation, as scripts may use the absolute endpoint values.
#[derive(Debug)]
pub struct MotionContext<'a> {
    /// Search the selected script's directory first, then the package's script root.
    pub module_dir: Option<&'a Path>,
    pub module_root: Option<&'a Path>,
    /// Breaks ties between legacy code pages for non-UTF-8 modules.
    pub module_encoding: Option<TextEncoding>,
    pub param: Option<f64>,
    pub start: f64,
    pub end: f64,
    pub duration: i32,
    pub fps: f64,
    /// False for position/other tracks whose siblings cannot be supplied faithfully.
    pub scalar: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MotionError {
    Budget,
    InvalidInput,
    Runtime(String),
    NoResult,
}

impl std::fmt::Display for MotionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Budget => formatter.write_str("motion evaluation exceeded its work budget"),
            Self::InvalidInput => formatter.write_str("invalid or oversized motion input"),
            Self::Runtime(message) => formatter.write_str(message),
            Self::NoResult => formatter.write_str("the motion did not return a finite number"),
        }
    }
}

impl std::error::Error for MotionError {}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MotionSample {
    pub frame: i32,
    pub value: f64,
}

/// Samples every visible frame for short objects, and at most 49 distinct frames for
/// longer objects. The stored end value defines the segment, but is not a sample:
/// e.g. a repeating motion need not be anywhere near that value on its last frame.
pub fn evaluate_motion(
    body: &str,
    context: &MotionContext<'_>,
    budget: &MotionBudget,
) -> Result<Vec<MotionSample>, MotionError> {
    if body.len() > MAX_LUA_BYTES
        || context.duration < 1
        || !context.fps.is_finite()
        || context.fps <= 0.0
        || !context.start.is_finite()
        || !context.end.is_finite()
    {
        return Err(MotionError::InvalidInput);
    }
    let directories = [context.module_dir, context.module_root]
        .map(|directory| directory.and_then(|path| path.canonicalize().ok()));
    let [local, root] = directories.each_ref().map(Option::as_deref);
    let search = [local, root.filter(|&root| Some(root) != local)];
    let count = context.duration.min(MAX_SAMPLES);
    let last_frame = i64::from(context.duration - 1);
    let intervals = i64::from((count - 1).max(1));
    let random = RandomStream::default();
    (0..count)
        .map(|index| {
            let frame = ((i64::from(index) * last_frame + intervals / 2) / intervals) as i32;
            let allowance = budget.start_sample()?;
            let mut vm = Vm::sandbox(LuaVersion::Lua51)
                .open_base()
                .open_math()
                .open_string()
                .open_table()
                .with_instr_budget(allowance)
                .with_memory_cap(MEMORY_CAP)
                .build();
            vm.set_jit_enabled(false);
            vm.set_loader_input_budget(MAX_LUA_BYTES);
            let result = evaluate_frame(&mut vm, body, context, search, frame, random.clone());
            let left = vm.instr_budget_remaining().unwrap_or(0);
            budget.finish_sample(allowance - left.max(0));
            if left <= 0 {
                return Err(MotionError::Budget);
            }
            result.map(|value| MotionSample { frame, value })
        })
        .collect()
}

/// Do not use luna's package library: its live `package.path` allows unrestricted
/// file reads, and its loader byte limit applies only after those reads. Share
/// the per-VM cache with Lua, never the native search paths or a DLL loader.
const MODULE_LOADER: &str = r#"
    local read_module, type, error = _read_motion_module, type, error
    _read_motion_module, load, loadstring, print, collectgarbage = nil, nil, nil, nil, nil
    -- The VM disarms its instruction budget when exhausted. Never catch errors.
    pcall, xpcall, newproxy, getfenv, setfenv = nil, nil, nil, nil, nil
    math.random, math.randomseed = _exedit_random, _exedit_randomseed
    _exedit_random, _exedit_randomseed = nil, nil
    local loaded = { _G = _G, math = math, string = string, table = table }
    local preload = {}
    local loading, requests = {}, 0
    package = { loaded = loaded, preload = preload, path = '', cpath = '' }
    loaded.package = package
    local function resolve(name)
        if type(name) ~= 'string' then error('expected a Lua module name') end
        if loaded[name] then return true, loaded[name] end
        if loading[name] then error('recursive Lua module load') end
        requests = requests + 1
        if requests > 8 then error('too many Lua module loads') end
        local loader, reason = preload[name]
        if loader == nil then loader, reason = read_module(name) end
        if loader == nil then return false, reason end
        loading[name] = true
        loaded[name] = nil
        local value = loader(name)
        if value == nil then
            value = loaded[name]
            if value == nil then value = true end
        end
        loading[name], loaded[name] = nil, value
        return true, value
    end
    local function required(name)
        local ok, value = resolve(name)
        if not ok then error(value, 0) end
        return value
    end
    require = required
    -- Draw scripts probe for optional modules with pcall(require, name).
    -- Only lookup misses are recoverable, not errors from executing a module.
    if _allow_module_probes then
        _allow_module_probes = nil
        function pcall(fn, name)
            if fn ~= required then error('unsupported:pcall', 0) end
            return resolve(name)
        end
        -- Some drawing modules probe for optional settings and use their
        -- built-in curves if opening the file fails. No path is ever looked
        -- up, including in the module directories, and no handle is created.
        io = { open = function(path)
            if type(path) ~= 'string' and type(path) ~= 'number' then
                error('io.open expects a file name')
            end
            return nil, 'Permission denied', 13
        end }
        loaded.io = io
    end
    -- A module may cache require or pcall. Switch their shared upvalues,
    -- not just the globals, and discard the previous entry's failed loads.
    local probe, pkg = pcall, package
    return function(reader)
        read_module, loading, requests = reader, {}, 0
        require, pcall, package = required, probe, pkg
    end
"#;

pub(super) fn module_reader(
    vm: &mut Vm,
    search: [Option<&Path>; 2],
    encoding: Option<TextEncoding>,
) -> Value {
    let search = search.map(|directory| {
        directory
            .and_then(Path::to_str)
            .map_or(Value::Nil, |path| Value::Str(vm.intern_str(path)))
    });
    let [local, root] = search;
    let code_page = encoding
        .and_then(TextEncoding::legacy_code_page)
        .map_or(Value::Nil, Value::Int);
    vm.native_with(read_module, Box::new([local, root, code_page]))
}

/// Bootstrap a fresh VM once. Only the host receives the entry-switch closure.
pub(super) fn install_module_loader(
    vm: &mut Vm,
    loader: Value,
    allow_probes: bool,
) -> Result<Value, LuaError> {
    vm.set_global("_read_motion_module", loader)?;
    if allow_probes {
        vm.set_global("_allow_module_probes", true)?;
    }
    let values = vm.eval_chunk(MODULE_LOADER, "ExEdit module setup")?;
    Ok(values[0])
}

fn evaluate_frame(
    vm: &mut Vm,
    body: &str,
    context: &MotionContext<'_>,
    search: [Option<&Path>; 2],
    frame: i32,
    random: RandomStream,
) -> Result<f64, MotionError> {
    super::globals::install(vm, frame, context.duration, random)
        .map_err(|error| MotionError::Runtime(vm.error_text(&error)))?;
    let reader = module_reader(vm, search, context.module_encoding);
    install_module_loader(vm, reader, false)
        .map_err(|error| MotionError::Runtime(vm.error_text(&error)))?;

    let getpoint = vm.native_with(
        getpoint,
        Box::new([
            Value::Float(context.start),
            Value::Float(context.end),
            Value::Float(f64::from(frame) / f64::from(context.duration)),
            Value::Float(f64::from(frame) / context.fps),
            Value::Float(f64::from(context.duration) / context.fps),
            context.param.map_or(Value::Nil, Value::Float),
            Value::Bool(context.scalar),
        ]),
    );
    let interpolation = vm.native(interpolation);
    let obj = vm
        .new_table()
        .with("getpoint", getpoint)
        .with("interpolation", interpolation)
        .with("framerate", Value::Float(context.fps))
        .build();
    vm.set_global("obj", Value::Table(obj))
        .map_err(|error| MotionError::Runtime(vm.error_text(&error)))?;
    charge_source(vm, body.len()).map_err(|error| MotionError::Runtime(vm.error_text(&error)))?;
    let result = vm
        .eval_chunk(body, "ExEdit motion entry")
        .map_err(|error| MotionError::Runtime(vm.error_text(&error)))?;
    numeric(result.first().copied().unwrap_or(Value::Nil)).ok_or(MotionError::NoResult)
}

/// Reads a required AviUtl Lua module from the script's own directory or the package's
/// script root, the two roots ExEdit's own `package.path` template searches. Shared with
/// the custom-object runtime, which resolves modules under the same rules.
fn read_module(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let Value::Str(name) = vm.nat_arg(function, arguments, 0) else {
        return Err(host_error(vm, "expected a Lua module name"));
    };
    let Some(name) = std::str::from_utf8(name.as_bytes()).ok().filter(|name| {
        name.len() <= 128
            && name.split('.').all(|component| {
                !component.is_empty()
                    && component
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
            })
    }) else {
        return Err(host_error(vm, "invalid AviUtl module name"));
    };
    // Source I/O and compilation are native work: charge them to the same budget
    // as Lua dispatch. This also limits repeated loads over a large object file.
    charge_source(vm, 4096)?;
    let limit = MAX_MODULE_BYTES.min(vm.instr_budget_remaining().unwrap_or(0).max(0) as u64 * 8);
    let preferred_encoding = match vm.nat_upval(function, 2) {
        Value::Int(code_page) => TextEncoding::from_legacy_code_page(code_page),
        _ => None,
    };
    let relative = name.split('.').collect::<std::path::PathBuf>();
    for index in 0..2 {
        let Value::Str(root) = vm.nat_upval(function, index) else {
            continue;
        };
        let root = Path::new(std::str::from_utf8(root.as_bytes()).expect("UTF-8 module root"));
        let base = root.join(&relative);
        for candidate in [base.with_extension("lua"), base.join("init.lua")] {
            let Ok(path) = candidate.canonicalize() else {
                continue;
            };
            if !path.starts_with(root)
                || !path
                    .metadata()
                    .is_ok_and(|meta| meta.is_file() && meta.len() <= limit)
            {
                continue;
            }
            let Ok(file) = File::open(path) else {
                continue;
            };
            let mut bytes = Vec::new();
            if !file.metadata().is_ok_and(|meta| meta.is_file())
                || file.take(limit + 1).read_to_end(&mut bytes).is_err()
                || bytes.len() as u64 > limit
            {
                continue;
            }
            charge_source(vm, bytes.len())?;
            let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
            // Entry bodies have already been decoded. Normalize module source too so
            // text keys and names agree across a classic entry and its dependencies.
            let source = match std::str::from_utf8(bytes) {
                Ok(text) => Cow::Borrowed(text),
                Err(_) => {
                    Cow::Owned(TextEncoding::detect_legacy(bytes, preferred_encoding).decode(bytes))
                }
            };
            let chunk = vm
                .load(source.as_bytes(), name.as_bytes())
                .map_err(|error| host_error(vm, &error.to_string()))?;
            return Ok(vm.nat_return(function, &[Value::Closure(chunk)]));
        }
    }
    let reason = vm.intern_str(&format!(
        "AviUtl Lua module '{name}' not available in the module directory"
    ));
    Ok(vm.nat_return(function, &[Value::Nil, Value::Str(reason)]))
}

/// Charges Lua source bytes to the VM's instruction budget, so compilation and repeated
/// loads cannot exceed the caller's work allowance.
pub(super) fn charge_source(vm: &mut Vm, bytes: usize) -> Result<(), LuaError> {
    let remaining = vm.instr_budget_remaining().unwrap_or(0) - bytes.div_ceil(8) as i64;
    vm.set_instr_budget(Some(remaining.max(0)));
    if remaining <= 0 {
        return Err(host_error(
            vm,
            "motion evaluation exceeded its source budget",
        ));
    }
    Ok(())
}

fn getpoint(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let option = vm.nat_arg(function, arguments, 1);
    let component_count = vm.nat_arg(function, arguments, 2);
    let value = match vm.nat_arg(function, arguments, 0) {
        Value::Str(name) => match name.as_bytes() {
            b"index" => vm.nat_upval(function, 2),
            b"num" => Value::Int(2),
            b"param" => match vm.nat_upval(function, 5) {
                Value::Nil => return Err(host_error(vm, "missing motion parameter")),
                value => value,
            },
            b"time" => match option {
                Value::Nil => vm.nat_upval(function, 3),
                _ if numeric(option) == Some(0.0) => Value::Float(0.0),
                _ if numeric(option) == Some(1.0) => vm.nat_upval(function, 4),
                _ => {
                    return Err(host_error(
                        vm,
                        "motion point time is outside the imported range",
                    ));
                }
            },
            b"link" if matches!(vm.nat_upval(function, 6), Value::Bool(true)) => {
                return Ok(vm.nat_return(function, &[Value::Int(0), Value::Int(1)]));
            }
            _ => {
                return Err(host_error(
                    vm,
                    "unsupported getpoint target for an imported motion",
                ));
            }
        },
        point => {
            if !(option.is_nil() || numeric(option) == Some(0.0))
                || !(component_count.is_nil() || numeric(component_count) == Some(1.0))
            {
                return Err(host_error(vm, "linked motion components are unavailable"));
            }
            let index = match numeric(point) {
                Some(0.0) => 0,
                Some(1.0) => 1,
                _ => return Err(host_error(vm, "motion point is outside the imported range")),
            };
            vm.nat_upval(function, index)
        }
    };
    Ok(vm.nat_return(function, &[value]))
}

fn numeric(value: Value) -> Option<f64> {
    match value {
        Value::Int(value) => Some(value as f64),
        Value::Float(value) if value.is_finite() => Some(value),
        _ => None,
    }
}

/// `obj.interpolation(t, p0, p1, p2, p3)` with one to three components per point.
pub(super) fn interpolation(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    // The overload is selected by thresholds. Scripts can pass extra values
    // (for example, from an unparenthesized multiple return).
    let width = match arguments {
        13.. => 3,
        9.. => 2,
        _ => 1,
    };
    let mut read = |index| {
        let n = super::globals::number(vm, function, arguments, index)?;
        if n.is_finite() {
            Ok(n)
        } else {
            Err(host_error(vm, "non-finite interpolation argument"))
        }
    };
    let t = read(0)?;
    let mut points = [[0.0; 3]; 4];
    for (i, component) in points.iter_mut().flat_map(|p| &mut p[..width]).enumerate() {
        *component = read(1 + i as u32)?;
    }
    let result = interpolate(t, points);
    if !result.iter().all(|n| n.is_finite()) {
        return Err(host_error(vm, "non-finite interpolation result"));
    }
    Ok(vm.nat_return(function, &result.map(Value::Float)[..width]))
}

/// ExEdit uses a cubic Bézier with handles weighted by adjacent 3D chord
/// lengths. Keep t unclamped: direction scripts look one frame past t=1.
fn interpolate(t: f64, points: [[f64; 3]; 4]) -> [f64; 3] {
    let delta = [0, 1, 2].map(|i| [0, 1, 2].map(|j| points[i + 1][j] - points[i][j]));
    let lengths = delta.map(|[x, y, z]| (x * x + y * y + z * z).sqrt());
    if lengths[1] == 0.0 {
        return points[1];
    }
    let s = 1.0 - t;
    [0, 1, 2].map(|axis| {
        let handle = |i: usize| {
            (lengths[i] * delta[i + 1][axis] + lengths[i + 1] * delta[i][axis])
                / (2.0 * (lengths[i] + lengths[i + 1]))
        };
        let a = points[1][axis];
        let b = points[2][axis];
        s * s * (s * a + 3.0 * t * (a + handle(0))) + t * t * (t * b + 3.0 * s * (b - handle(1)))
    })
}

fn host_error(vm: &mut Vm, message: &str) -> LuaError {
    LuaError(Value::Str(vm.intern_str(message)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> MotionContext<'static> {
        MotionContext {
            module_dir: None,
            module_root: None,
            module_encoding: None,
            param: Some(2.0),
            start: 0.0,
            end: 100.0,
            duration: 10,
            fps: 20.0,
            scalar: true,
        }
    }

    #[test]
    fn samples_source_positions_and_times_without_inserting_an_end_value() {
        let body = r#"
            local i, t = math.modf(obj.getpoint('index'))
            assert(obj.getpoint('time', 1) == 0.5)
            assert(obj.getpoint('time') == t * 0.5)
            return obj.getpoint(i) + (obj.getpoint(i + 1) - obj.getpoint(i)) * t^obj.getpoint('param')
        "#;
        let samples = evaluate_motion(body, &context(), &MotionBudget::default()).unwrap();
        assert_eq!(
            samples.iter().map(|s| s.frame).collect::<Vec<_>>(),
            (0..10).collect::<Vec<_>>()
        );
        assert_eq!(samples[5].value, 25.0);
        assert_eq!(samples[9].value, 81.0);
    }

    #[test]
    fn missing_context_and_nonnumeric_results_fail_instead_of_inventing_values() {
        for body in [
            "return obj.getpoint(0, 1)",
            "return obj.getpoint('accelerate')",
            "return obj.getpoint('default')",
            "return true",
            "return 0/0",
        ] {
            assert!(
                evaluate_motion(body, &context(), &MotionBudget::default()).is_err(),
                "{body}"
            );
        }
        let samples = evaluate_motion(
            "return obj.interpolation(0.5, -1, 0, 1, 2)",
            &context(),
            &MotionBudget::default(),
        )
        .unwrap();
        assert_eq!(samples[0].value, 0.5);
    }

    #[test]
    fn scalar_motion_handles_depend_on_the_neighbouring_chords() {
        let samples = evaluate_motion(
            "return obj.interpolation(obj.getpoint('index'), -1,0,3,9)",
            &context(),
            &MotionBudget::default(),
        )
        .unwrap();
        // The two inner handles are 0.75 and 1, not Catmull-Rom tangents.
        assert_eq!(samples[5].value, 1.03125);
    }

    #[test]
    fn motion_colors_share_the_drawing_scripts_object_clock() {
        let samples = evaluate_motion(
            "local r,g,b=RGB(HSV(0,100,100,240,100,100)); return g",
            &context(),
            &MotionBudget::default(),
        )
        .unwrap();
        assert_eq!(samples[0].value, 0.0);
        assert_eq!(samples[5].value, 255.0);
        assert_eq!(samples[9].value, 102.0);
    }

    #[test]
    fn motion_random_stream_advances_across_samples_but_not_imports() {
        let sample = || {
            evaluate_motion(
                "return math.random(0,32766)",
                &context(),
                &MotionBudget::default(),
            )
            .unwrap()
        };
        let values = sample();
        assert_eq!(values, sample());
        assert_eq!(
            values.iter().take(4).map(|s| s.value).collect::<Vec<_>>(),
            [41.0, 18467.0, 6334.0, 26500.0]
        );
    }

    #[test]
    fn motion_modules_have_a_fresh_cache_for_each_sample() {
        let samples = evaluate_motion(
            "assert(not package.loaded.helper and not _read_motion_module and not _allow_module_probes); \
             package.preload.helper=function() return { value=obj.getpoint('time') } end; \
             local h=require('helper'); assert(package.loaded.helper==h); return h.value",
            &context(),
            &MotionBudget::default(),
        ).unwrap();
        assert_eq!(samples[5].value, 0.25);
    }

    #[test]
    fn the_budget_error_is_not_catchable_by_motion_scripts() {
        let context = MotionContext {
            duration: 1,
            ..context()
        };
        let body = "assert(not pcall and not xpcall and not newproxy and not load and not loadstring)\nreturn 1";
        let samples = evaluate_motion(body, &context, &MotionBudget::default()).unwrap();
        assert_eq!(
            samples,
            [MotionSample {
                frame: 0,
                value: 1.0
            }]
        );
    }

    #[test]
    fn budget_is_shared_and_a_failed_sample_is_charged() {
        let budget = MotionBudget {
            samples: Cell::new(2),
            instructions: Cell::new(1000),
        };
        assert_eq!(
            evaluate_motion("while true do end", &context(), &budget),
            Err(MotionError::Budget)
        );
        assert_eq!(budget.samples.get(), 1);
        assert!(budget.instructions.get() <= 0);
        assert_eq!(
            evaluate_motion("return 1", &context(), &budget),
            Err(MotionError::Budget)
        );
    }
}
