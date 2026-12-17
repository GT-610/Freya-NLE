//! Classic ExEdit helpers registered on `_G`, not the editable `obj` table.

use super::motion::charge_source;
use luna_core::runtime::Value;
use luna_core::vm::{LuaError, Vm};

pub(super) fn install(vm: &mut Vm, frame: i32, duration: i32) -> Result<(), LuaError> {
    let clock = [Value::Int(frame.into()), Value::Int(duration.into())];
    for (name, callback) in [("RGB", color::<false> as _), ("HSV", color::<true> as _)] {
        let helper = vm.native_with(callback, Box::new(clock));
        vm.set_global(name, helper)?;
    }
    for name in ["OR", "AND", "XOR", "SHIFT"] {
        let op = Value::Str(vm.intern_str(name));
        let helper = vm.native_with(bitwise, Box::new([op]));
        vm.set_global(name, helper)?;
    }
    // ExEdit forwards this to OutputDebugString, not the rendered text or
    // stdout. There is no attached debugger in the render sandbox.
    let debug_print = vm.native(|_, _, _| Ok(0));
    vm.set_global("debug_print", debug_print)
}

/// Both luaL_checknumber and luaL_checkinteger accept numeric strings.
pub(super) fn number(
    vm: &mut Vm,
    function: u32,
    arguments: u32,
    index: u32,
) -> Result<f64, LuaError> {
    let number = match vm.nat_arg(function, arguments, index) {
        Value::Int(n) => Some(n as f64),
        Value::Float(n) => Some(n),
        Value::Str(s) => {
            charge_source(vm, s.as_bytes().len())?;
            luna_core::numeric::str2num(s.as_bytes(), false, false).map(|n| n.as_f64())
        }
        _ => None,
    };
    number.ok_or_else(|| {
        let message = format!("expected a number at argument {}", index + 1);
        LuaError(Value::Str(vm.intern_str(&message)))
    })
}

/// The bundled Lua 5.1 `luaL_checkinteger` uses a signed 32-bit x87 FISTP,
/// not a truncating C cast.
fn integer(vm: &mut Vm, function: u32, arguments: u32, index: u32) -> Result<i32, LuaError> {
    let n = number(vm, function, arguments, index)?.round_ties_even();
    Ok(
        if (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&n) {
            n as i32
        } else {
            i32::MIN
        },
    )
}

fn bitwise(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let a = integer(vm, function, arguments, 0)?;
    let b = integer(vm, function, arguments, 1)?;
    let Value::Str(op) = vm.nat_upval(function, 0) else {
        unreachable!("bitwise helper name")
    };
    // x86 SAR sign-extends, and both shifts use only the low five bits
    // of the magnitude, including for a shift of i32::MIN.
    let result = match op.as_bytes() {
        b"OR" => a | b,
        b"AND" => a & b,
        b"XOR" => a ^ b,
        b"SHIFT" if b < 0 => a.wrapping_shr(b.unsigned_abs()),
        b"SHIFT" => a.wrapping_shl(b as u32),
        _ => unreachable!("registered bitwise helper"),
    };
    Ok(vm.nat_return(function, &[Value::Int(result.into())]))
}

fn color<const HSV: bool>(vm: &mut Vm, function: u32, arguments: u32) -> Result<u32, LuaError> {
    let mut arg = |i| integer(vm, function, arguments, i);
    let first = arg(0)?;
    if arguments < 3 {
        let [_, r, g, b] = first.to_be_bytes();
        let rgb = [r, g, b].map(i32::from);
        let channels = if HSV { rgb_to_hsv(rgb) } else { rgb };
        return Ok(vm.nat_return(function, &channels.map(|n| Value::Int(n.into()))));
    }
    let mut channels = [first, arg(1)?, arg(2)?];
    if arguments >= 6 {
        let end = [arg(3)?, arg(4)?, arg(5)?];
        let (Value::Int(frame), Value::Int(duration)) =
            (vm.nat_upval(function, 0), vm.nat_upval(function, 1))
        else {
            unreachable!("host clock")
        };
        // Truncate the signed change, not the final channel. Hue takes the
        // supplied path (including full turns), not the shortest arc.
        for (start, end) in channels.iter_mut().zip(end) {
            let delta = i64::from(end.wrapping_sub(*start)) * frame / duration;
            *start = start.wrapping_add(delta as i32);
        }
    }
    let [r, g, b] = if HSV { hsv_to_rgb(channels) } else { channels };
    // RGB does not clamp or mask the inputs before combining them.
    let packed = (r << 16) | (g << 8) | b;
    Ok(vm.nat_return(function, &[Value::Int(packed.into())]))
}

// ExEdit uses 4096 units per 120 degrees and per 100 percent. Keep the
// intermediate quantization: the result can differ from floating-point HSV.
fn rgb_to_hsv([r, g, b]: [i32; 3]) -> [i32; 3] {
    let max = r.max(g).max(b);
    let range = max - r.min(g).min(b);
    let v = max * 4096 / 255;
    let (h, s) = if range == 0 {
        (0, 0)
    } else {
        let hue = if r == max {
            (g - b) * 2048 / range
        } else if g == max {
            4096 + (b - r) * 2048 / range
        } else {
            8192 + (r - g) * 2048 / range
        };
        (hue.rem_euclid(3 * 4096), range * 4096 / max)
    };
    [h * 120, s * 100, v * 100].map(|n| (n + 2048) >> 12)
}

fn hsv_to_rgb([h, s, v]: [i32; 3]) -> [i32; 3] {
    let h = (h.rem_euclid(360) * 4096 + 50) / 120;
    let [s, v] = [s, v].map(|n| ((n << 12) + 50) / 100);
    let phase = h % 4096 - 2048;
    // Oversaturation is used deliberately. Clip only after computing the
    // three channels, with the same 32-bit products as the original.
    let mut rgb = [phase.max(0), (-phase).max(0), 2048].map(|distance| {
        let attenuation = distance.wrapping_mul(s) >> 11;
        let level = (4096 - attenuation).wrapping_mul(v) >> 12;
        ((level * 255 + 2048) >> 12).clamp(0, 255)
    });
    rgb.rotate_right((h / 4096) as usize);
    rgb
}
